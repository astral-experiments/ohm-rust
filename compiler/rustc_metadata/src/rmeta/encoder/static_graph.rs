//! Reuse one immutable string table in a full-hash library check.
//!
//! Only plain memory supported by specialized_encode_alloc_id is relocatable.
//! Within that memory CtfeProvenance encodes absolute allocation indices, never
//! byte positions, function instances, types or DefIds. A fresh table entry and
//! a rebased allocation index therefore suffice when the indices have not changed.
//! Keep the original query dependency and all bytes consumed by downstream CTFE.
use rustc_middle::query::QueryCache;

use super::*;

const MAGIC: &[u8] = b"ohm-static-graph-v2\0";
const MIN_ALLOCS: usize = 256;
const MAX_ALLOCS: usize = 1 << 20;
const MAX_BYTES: u64 = 64 << 20;

// The directory checksums the entire rmeta. Do not scan a large
// unrelated payload just to reuse a small graph.
fn metadata_limit(graph_len: usize) -> u64 {
    (graph_len as u64).saturating_mul(8).clamp(1 << 20, MAX_BYTES)
}

/// Require the simple literal shape before attempting any replay. The final
/// graph is checked separately before it can be reused by another session.
pub(super) fn eligible(tcx: TyCtxt<'_>, id: LocalDefId) -> bool {
    let opts = &tcx.sess.opts;
    if tcx.codegen_output_mode(()).0
        || tcx.crate_types() != [CrateType::Rlib]
        || tcx.is_sdylib_interface_build()
        || !opts.output_types.contains_key(&OutputType::Metadata)
        || !opts.unstable_opts.metadata_crate_hash
        || opts.unstable_opts.always_encode_mir
        || opts.unstable_opts.validate_mir
        || opts.unstable_opts.incremental_verify_ich
        || opts.unstable_opts.meta_stats
        || tcx.local_visibility(id).is_public()
        || tcx.codegen_fn_attrs(id.to_def_id()).contains_extern_indicator()
    {
        return false;
    }
    let Some(body) = tcx.hir_maybe_body_owned_by(id) else { return false };
    let array = match body.value.kind {
        hir::ExprKind::AddrOf(hir::BorrowKind::Ref, hir::Mutability::Not, inner) => inner,
        _ => body.value,
    };
    let hir::ExprKind::Array(rows) = array.kind else { return false };
    rows.len() >= 128 && rows.iter().all(|row| {
        let hir::ExprKind::Tup(fields) = row.kind else { return false };
        !fields.is_empty() && fields.iter().all(|expr| {
            matches!(expr.kind, hir::ExprKind::Lit(lit) if matches!(lit.node, rustc_ast::LitKind::Str(..)))
        })
    })
}

// Both public- and full-hash checks can record the graph. Only full-hash
// checks reuse it, since public hashing requires the ordinary table visit.
pub(super) struct Graph {
    key: Fingerprint,
    value: Fingerprint,
    start: usize,
    end: usize,
    offsets: Vec<u32>,
}

fn digest(directory: &[u8], metadata: &[u8]) -> [u8; 16] {
    let mut hash = XxHash3_128::new();
    hash.write(&(directory.len() as u64).to_le_bytes());
    hash.write(directory);
    hash.write(metadata);
    hash.finish_128().to_le_bytes()
}

fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() == len as usize).then_some(bytes)
}

impl Graph {
    /// Include any earlier interpreter roots in the key, in index order.
    /// Restrict them to immutable scalar storage. No root may introduce further
    /// allocations or need relocation of DefIds, spans, or types.
    pub(super) fn candidate(
        tcx: TyCtxt<'_>,
        id: DefId,
        allocs: &FxIndexSet<interpret::AllocId>,
    ) -> Option<(DefId, Fingerprint, usize)> {
        if allocs.len() > 16 {
            return None;
        }
        let key = tcx.with_stable_hashing_context(|mut hcx| {
            let mut hash = StableHasher::new();
            rustc_version(tcx.sess.cfg_version).hash(&mut hash);
            tcx.def_path_hash(id).0.hash(&mut hash);
            allocs.len().hash(&mut hash);
            for &alloc_id in allocs {
                let interpret::GlobalAlloc::Memory(value) = tcx.global_alloc(alloc_id) else {
                    return None;
                };
                let alloc = value.inner();
                if alloc.len() > 4096
                    || alloc.mutability.is_mut()
                    || !alloc.provenance().ptrs().is_empty()
                {
                    return None;
                }
                alloc.stable_hash(&mut hcx, &mut hash);
            }
            Some(hash.finish())
        })?;
        Some((id, key, allocs.len()))
    }

    pub(super) fn capture(
        tcx: TyCtxt<'_>,
        (id, key, prefix): (DefId, Fingerprint, usize),
        start: usize,
        end: usize,
        allocs: &FxIndexSet<interpret::AllocId>,
        positions: &[u64],
    ) -> Option<Self> {
        if !(MIN_ALLOCS..=MAX_ALLOCS).contains(&positions.len()) || end as u64 > MAX_BYTES {
            return None;
        }
        // Keep both sets of allocations disjoint. No static pointer may target
        // an earlier allocation and no leaf could later deduplicate with one.
        let mut earlier = FxHashSet::default();
        let mut layouts = FxHashSet::default();
        for &aid in allocs.iter().take(prefix) {
            let interpret::GlobalAlloc::Memory(data) = tcx.global_alloc(aid) else {
                return None;
            };
            earlier.insert(aid);
            layouts.insert((data.inner().align, data.inner().len()));
        }
        let independent = |data: interpret::ConstAllocation<'_>| {
            earlier.is_empty()
                || data
                    .inner()
                    .provenance()
                    .ptrs()
                    .iter()
                    .all(|(_, p)| !earlier.contains(&p.alloc_id()))
        };
        let result = tcx.eval_static_initializer(id);
        let root = result.ok()?;
        if root.inner().mutability.is_mut() || !independent(root) {
            return None;
        }
        for &aid in allocs.iter().skip(prefix) {
            let interpret::GlobalAlloc::Memory(data) = tcx.global_alloc(aid) else {
                return None;
            };
            if data.inner().mutability.is_mut()
                || !independent(data)
                || layouts.contains(&(data.inner().align, data.inner().len()))
            {
                return None;
            }
        }
        let offsets = positions.iter().map(|&p| (p as usize - start) as u32).collect();
        // Bind the graph to the exact query result. A stale directory and
        // matching metadata from a different green session must not suffice.
        let value = tcx.with_incremental_hashing_context(|mut hcx| {
            rustc_middle::dep_graph::hash_result(&mut hcx, &result)
        });
        Some(Self { key, value, start, end, offsets })
    }

    pub(super) fn save(&self, tcx: TyCtxt<'_>, metadata: &[u8]) -> Option<()> {
        let session = EncodedMetadata::manifest_path(
            tcx.incr_comp_session,
            EncodedMetadata::STATIC_GRAPH_EXTENSION,
        )?;
        if metadata.len() as u64 > metadata_limit(self.end - self.start) {
            return None;
        }
        let mut directory = Vec::with_capacity(48 + MAGIC.len() + self.offsets.len() * 4);
        directory.extend_from_slice(MAGIC);
        directory.extend_from_slice(&self.key.to_le_bytes());
        directory.extend_from_slice(&self.value.to_le_bytes());
        directory.extend_from_slice(&(self.start as u64).to_le_bytes());
        directory.extend_from_slice(&(self.end as u64).to_le_bytes());
        for &off in &self.offsets {
            directory.extend_from_slice(&off.to_le_bytes());
        }
        let tag = digest(&directory, metadata);
        let mut file =
            tempfile::Builder::new().prefix(".ohm-static-").tempfile_in(session.parent()?).ok()?;
        file.write_all(&tag).ok()?;
        file.write_all(&directory).ok()?;
        file.flush().ok()?;
        file.persist(session).ok()?;
        Some(())
    }

    pub(super) fn replay(
        tcx: TyCtxt<'_>,
        (id, expected_key, _): (DefId, Fingerprint, usize),
        position: usize,
        emit: impl FnOnce(&[u8]),
    ) -> Option<(Self, Vec<u64>)> {
        let node = DepNode::construct(tcx, DepKind::eval_static_initializer, &id);
        // Do not load an old graph if this initializer has changed. The query
        // edge must be present in the metadata task even on a replay.
        if !tcx.dep_graph.is_green(&node)
            || tcx.query_system.query_vtables.eval_static_initializer.cache.lookup(&id).is_some()
        {
            return None;
        }
        let (old, _) = tcx.dep_graph.try_mark_green(tcx, &node)?;
        let value = tcx.dep_graph.data()?.prev_value_fingerprint_of(old);
        if value == Fingerprint::ZERO {
            return None;
        }
        tcx.ensure_ok().eval_static_initializer(id);
        let session = tcx.incr_comp_session?.old_session_directory.as_ref()?;
        let previous = |name, extension: &str| {
            let product =
                tcx.dep_graph.previous_work_product(&WorkProductId::from_cgu_name(name))?;
            let file = product.saved_files.get(extension)?;
            if product.cgu_name != name || *file != format!("{name}.{extension}") {
                return None;
            }
            Some(session.join(file))
        };
        let directory = read(
            &previous(
                EncodedMetadata::PREFIX_WORK_PRODUCT_NAME,
                EncodedMetadata::STATIC_GRAPH_EXTENSION,
            )?,
            128 + MAX_ALLOCS as u64 * 4,
        )?;
        let (tag, bytes) = directory.split_first_chunk::<16>()?;
        let (key, rest) = bytes.strip_prefix(MAGIC)?.split_first_chunk::<16>()?;
        let key = Fingerprint::from_le_bytes(*key);
        let (saved, rest) = rest.split_first_chunk::<16>()?;
        if key != expected_key || Fingerprint::from_le_bytes(*saved) != value {
            return None;
        }
        let (start, rest) = rest.split_first_chunk::<8>()?;
        let (end, rest) = rest.split_first_chunk::<8>()?;
        let start = usize::try_from(u64::from_le_bytes(*start)).ok()?;
        let end = usize::try_from(u64::from_le_bytes(*end)).ok()?;
        if start < VERSION_OFFSET || position == 0 || position as u64 > MAX_BYTES {
            return None;
        }
        let metadata = read(
            &previous(
                WorkProduct::METADATA_WORKPRODUCT_CGU_NAME,
                OutputType::Metadata.extension(),
            )?,
            metadata_limit(end.checked_sub(start)?),
        )?;
        if !metadata.starts_with(METADATA_HEADER) || digest(bytes, &metadata) != *tag {
            return None;
        }
        let data = metadata.get(start..end)?;
        let (words, extra) = rest.as_chunks::<4>();
        if !extra.is_empty() || !(MIN_ALLOCS..=MAX_ALLOCS).contains(&words.len()) {
            return None;
        }
        let mut offsets = Vec::with_capacity(words.len());
        let mut positions = Vec::with_capacity(words.len());
        let mut old_index = MemEncoder::new();
        let mut prev = 0;
        for &word in words {
            let off = u32::from_le_bytes(word);
            if off <= prev || off as usize >= data.len() {
                return None;
            }
            (start as u64 + u64::from(off)).encode(&mut old_index);
            offsets.push(off);
            positions.push(position.checked_add(off as usize)? as u64);
            prev = off;
        }
        // The original absolute u64 offsets must immediately follow the graph.
        if !metadata.get(end..)?.starts_with(&old_index.finish()) {
            return None;
        }
        let end = position.checked_add(data.len())?;
        if end as u64 > MAX_BYTES {
            return None;
        }
        let graph = Self { key, value, start: position, end, offsets };
        // Nothing is written until every fallible check has succeeded.
        emit(data);
        Some((graph, positions))
    }
}
