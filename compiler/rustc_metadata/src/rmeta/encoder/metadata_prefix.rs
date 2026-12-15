//! Persistence and validation for reusable metadata prefixes.

use std::fs::File;
use std::hash::Hash;
use std::io::{Read, Seek, Write};
use std::num::NonZero;
use std::ops::Range;
use std::path::Path;

use rustc_ast::token::{Delimiter, TokenKind};
use rustc_ast::tokenstream::TokenTree;
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::{FxHashMap, FxHashSet, FxIndexMap};
use rustc_data_structures::memmap::Mmap;
use rustc_data_structures::stable_hash::{StableHash, StableHasher};
use rustc_hir::def_id::{CrateNum, DefId, LOCAL_CRATE, LocalDefId};
use rustc_macros::{Decodable, Encodable};
use rustc_middle::ty::TyCtxt;
use rustc_middle::ty::codec::TyEncoder;
use rustc_serialize::{Decodable, Decoder, Encodable, Encoder, opaque};
use rustc_session::IncrCompSession;
use rustc_span::{BytePos, ExternalSource, SourceFile, Span, StableSourceFileId, SyntaxContext};

use super::{DefPathHashDefIdEncoder, EncodeContext, EncodedMetadata};
use crate::rmeta::LazyTable;
use crate::rmeta::table::FixedSizeEncoding;

/// Conditions at the fresh native encoding that produced the retained item bytes.
#[derive(Encodable, Decodable)]
pub(super) struct NativePrefixInputs {
    crate_identity: Fingerprint,
    sources: FxIndexMap<StableSourceFileId, NativeSource>,
    pub(super) recipe: Vec<u8>,
}

/// Use the crate number and source table index as hints only. Validation still
/// requires the current stable ID, source hash, crate number and metadata index.
#[derive(PartialEq, Eq, Encodable, Decodable)]
struct NativeSource {
    hash: Fingerprint,
    cnum: u32,
    index: u32,
}

impl NativePrefixInputs {
    /// Only the upstream SVHs may change. Preserve the HIR supplement and the mapping
    /// from serialized crate numbers to stable producer identities.
    fn crate_identity(tcx: TyCtxt<'_>) -> Fingerprint {
        let mut hasher = StableHasher::new();
        tcx.dep_graph.with_ignore(|| tcx.ohm_metadata_input_hashes(()).0).hash(&mut hasher);
        for &cnum in tcx.crates(()) {
            tcx.stable_crate_id(cnum).as_u64().hash(&mut hasher);
        }
        hasher.finish()
    }

    fn unchanged(
        &self,
        tcx: TyCtxt<'_>,
        changed: &FxHashSet<CrateNum>,
        detached: &mut ValidationFiles,
    ) -> bool {
        let sm = tcx.sess.source_map();
        self.crate_identity == Self::crate_identity(tcx)
            && self.sources.iter().all(|(&id, old)| {
                if let Some(file) = sm.source_file_by_stable_id(id) {
                    return file.stable_id == id && Self::native_source(&file) == *old;
                }
                // A green query can leave a foreign source file unloaded. Look up
                // just that slot without registering it. Require the supplier's public
                // hash to match in addition to the exact source and slot checks below.
                let Some(&cnum) = tcx.crates(()).iter().find(|cnum| cnum.as_u32() == old.cnum)
                else {
                    return false;
                };
                if changed.contains(&cnum) {
                    return false;
                }
                let Some(file) = crate::creader::CStore::from_tcx(tcx)
                    .get_crate_data(cnum)
                    .prefix_source_file(tcx, old.index, id)
                else {
                    return false;
                };
                if Self::native_source(&file) != *old {
                    return false;
                }
                detached.insert(id, file);
                true
            })
    }

    /// Native item hashes depend on display columns and may include DWARF checksums.
    /// Foreign locations also retain a source-table index in the producer's metadata.
    fn native_source(file: &SourceFile) -> NativeSource {
        let mut hasher = StableHasher::new();
        file.src_hash.hash(&mut hasher);
        let index =
            if let ExternalSource::Foreign { metadata_index, .. } = &*file.external_src.read() {
                *metadata_index
            } else {
                0
            };
        NativeSource { hash: hasher.finish(), cnum: file.cnum.as_u32(), index }
    }
}

pub(super) enum DependencyHashMode {
    Tracked,
    Check,
    Native(NativePrefixInputs),
}

impl DependencyHashMode {
    pub(super) fn refreshable(tcx: TyCtxt<'_>) -> Self {
        if tcx.sess.opts.output_types.should_codegen() {
            Self::Native(NativePrefixInputs {
                crate_identity: NativePrefixInputs::crate_identity(tcx),
                sources: FxIndexMap::default(),
                recipe: Vec::new(),
            })
        } else {
            Self::Check
        }
    }

    fn magic(&self) -> &'static [u8] {
        match self {
            Self::Tracked => b"ohm-metadata-prefix-v3\0",
            Self::Check => b"ohm-metadata-prefix-v4\0",
            Self::Native(_) => b"ohm-metadata-prefix-v7\0",
        }
    }

    pub(super) fn record_source(&mut self, file: &SourceFile) {
        if let Self::Native(inputs) = self {
            // `ohm_metadata_input_hashes` already tracks the supplier's public hash.
            // Reading it here too would stop green marking before the refreshable
            // inputs, even when the imported file and its metadata index are unchanged.
            // Keep the original file fingerprint across local-only refreshes so
            // `can_refresh` can validate it when a supplier changes.
            inputs
                .sources
                .entry(file.stable_id)
                .or_insert_with(|| NativePrefixInputs::native_source(file));
        }
    }

    pub(super) fn can_refresh(
        &self,
        tcx: TyCtxt<'_>,
        changed: &FxHashSet<CrateNum>,
        detached: &mut ValidationFiles,
    ) -> bool {
        match self {
            Self::Tracked => false,
            Self::Check => true,
            Self::Native(inputs) => inputs.unchanged(tcx, changed, detached),
        }
    }
}

pub(super) type ValidationFiles = FxHashMap<StableSourceFileId, SourceFile>;

#[derive(Encodable, Decodable)]
pub(super) struct MetadataProtectedSpan {
    source_file_id: StableSourceFileId,
    start: u32,
    end: u32,
    fingerprint: Option<Fingerprint>,
}

#[derive(Encodable, Decodable)]
pub(super) struct MetadataPrefixManifest {
    pub(super) stable_crate_id: u64,
    pub(super) prefix_position: usize,
    pub(super) metadata_len: usize,
    pub(super) metadata_fingerprint: Fingerprint,
    pub(super) source_files: Vec<(StableSourceFileId, Fingerprint)>,
    pub(super) protected_spans: Vec<MetadataProtectedSpan>,
    pub(super) definition_span_count: usize,
    pub(super) definition_span_fingerprint: Fingerprint,
}

pub(super) struct MetadataPrefixManifestBuilder {
    pub(super) dependency_hashes: DependencyHashMode,
    pub(super) manifest: MetadataPrefixManifest,
    pub(super) protected_span_keys: FxHashSet<(StableSourceFileId, u32, u32)>,
    pub(super) definition_span_hasher: StableHasher,
}

pub(super) fn metadata_fingerprint(bytes: &[u8]) -> Fingerprint {
    let mut hasher = StableHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

// A refreshable prefix may omit dependency-hash reads from the graph. Protect this capability
// together with the payload. Released v3 manifests use the original payload-only hash.
fn manifest_fingerprint(payload: &[u8], mode: &DependencyHashMode) -> Fingerprint {
    if matches!(mode, DependencyHashMode::Tracked) {
        return metadata_fingerprint(payload);
    }
    let mut hasher = StableHasher::new();
    (mode.magic(), payload).hash(&mut hasher);
    hasher.finish()
}

/// Copies a suffix table whose complete encoding was validated before opening the output file.
pub(super) fn relocate_metadata_table<'tcx, I, T: FixedSizeEncoding>(
    ecx: &mut EncodeContext<'_, 'tcx, DefPathHashDefIdEncoder<'tcx>>,
    metadata: &[u8],
    table: LazyTable<I, T>,
    range: Range<usize>,
) -> LazyTable<I, T> {
    let position = NonZero::new(ecx.position()).expect("metadata preamble is nonempty");
    ecx.emit_raw_bytes(&metadata[range]);
    LazyTable::from_position_and_encoded_size(position, table.width, table.len)
}

pub(super) fn native_location_uses_checksum(tcx: TyCtxt<'_>) -> bool {
    tcx.sess.dwarf_version() >= 5
        || tcx.sess.target.is_like_msvc
        || tcx.sess.opts.unstable_opts.embed_source
}

pub(super) fn source_file_layout_fingerprint(
    tcx: TyCtxt<'_>,
    source_file: &SourceFile,
) -> Fingerprint {
    let mut hasher = StableHasher::new();
    // Local-only edits can refresh the source map without checking dependency hashes.
    // Preserve the inputs to native location fingerprints in the retained item data.
    if tcx.sess.opts.output_types.should_codegen() {
        if native_location_uses_checksum(tcx) {
            source_file.src_hash.hash(&mut hasher);
        } else if let Some(src) = &source_file.src {
            // Line starts below account for newlines. Byte offsets alone miss changes
            // to display columns, e.g. replacing a space with a tab before a span.
            const BLOCK: usize = 32;
            let ordinary = |byte| matches!(byte, b' '..=b'~' | b'\n');
            for (i, bytes) in src.as_bytes().chunks(BLOCK).enumerate() {
                // Counting over a fixed-size block lets LLVM vectorize the common case.
                if let Some(block) = bytes.first_chunk::<BLOCK>()
                    && block.iter().filter(|&&b| ordinary(b)).count() == BLOCK
                {
                    continue;
                }
                for (j, &byte) in bytes.iter().enumerate() {
                    if !ordinary(byte) {
                        (i * BLOCK + j, byte).hash(&mut hasher);
                    }
                }
            }
            src.len().hash(&mut hasher);
        }
    }
    source_file.name.hash(&mut hasher);
    source_file.stable_id.hash(&mut hasher);
    source_file.normalized_source_len.hash(&mut hasher);
    source_file.unnormalized_source_len.hash(&mut hasher);
    source_file.lines().hash(&mut hasher);
    source_file.multibyte_chars.len().hash(&mut hasher);
    for character in &source_file.multibyte_chars {
        character.pos.hash(&mut hasher);
        character.bytes.hash(&mut hasher);
    }
    source_file.normalized_pos.len().hash(&mut hasher);
    for position in &source_file.normalized_pos {
        position.pos.hash(&mut hasher);
        position.diff.hash(&mut hasher);
    }
    source_file.src_hash.kind.hash(&mut hasher);
    source_file.checksum_hash.map(|hash| hash.kind).hash(&mut hasher);
    source_file.cnum.as_u32().hash(&mut hasher);
    hasher.finish()
}

impl MetadataProtectedSpan {
    fn from_span(tcx: TyCtxt<'_>, span: Span) -> Option<Self> {
        let data = span.data();
        let source_file = tcx.sess.source_map().lookup_source_file(data.lo);
        let start = data.lo.0.checked_sub(source_file.start_pos.0)?;
        let end = data.hi.0.checked_sub(source_file.start_pos.0)?;
        // Use bytes because proc-macro subspans can split a UTF-8 character.
        let fingerprint = if let Some(src) = &source_file.src {
            src.as_bytes().get(start as usize..end as usize).map(metadata_fingerprint)
        } else {
            // Unavailable imported sources contribute no text to the public hash. Preserve
            // that state too, since a source becoming available changes the public hash.
            tcx.sess
                .source_map()
                .span_to_source(span, |source, start, end| {
                    Ok(metadata_fingerprint(&source.as_bytes()[start..end]))
                })
                .ok()
        };
        Some(Self { source_file_id: source_file.stable_id, start, end, fingerprint })
    }

    pub(super) fn unchanged(&self, tcx: TyCtxt<'_>, detached: &ValidationFiles) -> bool {
        let Some(source_file) = tcx.sess.source_map().source_file_by_stable_id(self.source_file_id)
        else {
            let Some(file) = detached.get(&self.source_file_id) else { return false };
            if self.start > self.end || self.end > file.normalized_source_len.0 {
                return false;
            }
            // File-relative offsets are independent of session byte positions.
            // As in fresh capture, source availability itself is part of the guard.
            tcx.sess.source_map().ensure_source_file_source_present(file);
            return file.external_src.read().get_source().map(|src| {
                metadata_fingerprint(&src.as_bytes()[self.start as usize..self.end as usize])
            }) == self.fingerprint;
        };
        let Some(start) = source_file.start_pos.0.checked_add(self.start) else {
            return false;
        };
        let Some(end) = source_file.start_pos.0.checked_add(self.end) else {
            return false;
        };
        let span = Span::new(BytePos(start), BytePos(end), SyntaxContext::root(), None);
        let fingerprint = tcx
            .sess
            .source_map()
            .span_to_source(span, |source, start, end| {
                Ok(metadata_fingerprint(&source.as_bytes()[start..end]))
            })
            .ok();
        fingerprint == self.fingerprint
    }
}

/// Hash every exact location retained in a copied definition or identifier span.
///
/// Stable query fingerprints intentionally truncate source columns, so query greenness alone
/// does not establish that these downstream-observable locations are unchanged.
pub(super) fn hash_definition_span(
    tcx: TyCtxt<'_>,
    def_id: DefId,
    span: Option<Span>,
    is_identifier: bool,
    count: &mut usize,
    hasher: &mut StableHasher,
) {
    tcx.def_path_hash(def_id).hash(hasher);
    is_identifier.hash(hasher);
    *count += 1;

    let Some(span) = span else {
        0_u8.hash(hasher);
        return;
    };
    if span.ctxt().is_root() {
        0_u8.hash(hasher);
    } else {
        1_u8.hash(hasher);
        tcx.with_stable_hashing_context(|mut hcx| span.ctxt().stable_hash(&mut hcx, hasher));
    }
    if span.is_dummy() {
        1_u8.hash(hasher);
        return;
    }

    let data = span.data();
    let source_file = tcx.sess.source_map().lookup_source_file(data.lo);
    if !source_file.contains(data.hi) {
        // Malformed cross-file spans are encoded as partial spans without a location.
        2_u8.hash(hasher);
        return;
    }

    (if source_file.is_imported() { 3_u8 } else { 4_u8 }).hash(hasher);
    source_file.stable_id.hash(hasher);
    (data.lo.0 - source_file.start_pos.0).hash(hasher);
    (data.hi.0 - source_file.start_pos.0).hash(hasher);
}

/// Validates exact downstream-observable locations in a source-written macro body.
/// Generated tokens or contexts require fresh metadata rather than prefix reuse.
pub(super) fn hash_macro_token_spans(
    tcx: TyCtxt<'_>,
    def_id: LocalDefId,
    count: &mut usize,
    hasher: &mut StableHasher,
) -> bool {
    visit_source_macro_spans(tcx, def_id, |span| {
        hash_definition_span(tcx, def_id.to_def_id(), Some(span), false, count, hasher);
    })
}

/// Visits the original, unexpanded tokens of a source-written macro definition.
pub(super) fn visit_source_macro_spans(
    tcx: TyCtxt<'_>,
    def_id: LocalDefId,
    mut visit: impl FnMut(Span),
) -> bool {
    if tcx.expn_that_defined(def_id) != rustc_span::ExpnId::root() {
        return false;
    }
    let (_, macro_def, _) = tcx.hir_expect_item(def_id).expect_macro();
    let definition = macro_def.body.dspan.entire();
    if definition.is_dummy() || !definition.ctxt().is_root() {
        return false;
    }
    let source_file = tcx.sess.source_map().lookup_source_file(definition.lo());
    if source_file.is_imported() || !source_file.contains(definition.hi()) {
        return false;
    }
    let mut hash_span = |span: Span| {
        if span.is_dummy()
            || !span.ctxt().is_root()
            || span.lo() < definition.lo()
            || span.hi() > definition.hi()
        {
            return false;
        }
        visit(span);
        true
    };
    if !hash_span(macro_def.body.dspan.open) || !hash_span(macro_def.body.dspan.close) {
        return false;
    }
    let mut streams = vec![&macro_def.body.tokens];
    while let Some(stream) = streams.pop() {
        for tree in stream.iter() {
            match tree {
                TokenTree::Token(token, _) => {
                    if matches!(token.kind, TokenKind::NtIdent(..) | TokenKind::NtLifetime(..))
                        || !hash_span(token.span)
                    {
                        return false;
                    }
                }
                TokenTree::Delimited(span, _, delimiter, tokens) => {
                    if matches!(delimiter, Delimiter::Invisible(_))
                        || !hash_span(span.open)
                        || !hash_span(span.close)
                    {
                        return false;
                    }
                    streams.push(tokens);
                }
            }
        }
    }
    true
}

impl MetadataPrefixManifestBuilder {
    pub(super) fn new(tcx: TyCtxt<'_>) -> Self {
        Self {
            manifest: MetadataPrefixManifest {
                stable_crate_id: tcx.stable_crate_id(LOCAL_CRATE).as_u64(),
                prefix_position: 0,
                metadata_len: 0,
                metadata_fingerprint: Fingerprint::ZERO,
                source_files: Vec::new(),
                protected_spans: Vec::new(),
                definition_span_count: 0,
                definition_span_fingerprint: Fingerprint::ZERO,
            },
            dependency_hashes: DependencyHashMode::Tracked,
            protected_span_keys: FxHashSet::default(),
            definition_span_hasher: StableHasher::new(),
        }
    }

    pub(super) fn capture_definition_span(
        &mut self,
        tcx: TyCtxt<'_>,
        def_id: DefId,
        span: Option<Span>,
        is_identifier: bool,
    ) {
        hash_definition_span(
            tcx,
            def_id,
            span,
            is_identifier,
            &mut self.manifest.definition_span_count,
            &mut self.definition_span_hasher,
        );
    }

    pub(super) fn capture_macro_tokens(&mut self, tcx: TyCtxt<'_>, def_id: LocalDefId) -> bool {
        let (_, macro_def, _) = tcx.hir_expect_item(def_id).expect_macro();
        hash_macro_token_spans(
            tcx,
            def_id,
            &mut self.manifest.definition_span_count,
            &mut self.definition_span_hasher,
        ) && self.capture_protected_span(tcx, macro_def.body.dspan.entire())
    }

    pub(super) fn capture_protected_span(&mut self, tcx: TyCtxt<'_>, span: Span) -> bool {
        if span.is_dummy() {
            return true;
        }
        let Some(range) = MetadataProtectedSpan::from_span(tcx, span) else {
            return false;
        };
        self.protect_source_range(range.source_file_id, range.start, range.end, || {
            range.fingerprint
        });
        true
    }

    /// Source text bypasses query tracking. Preserve the same bytes in the prefix guard
    /// that contribute to the span's reachability-graph fingerprint.
    pub(super) fn hash_reachable_span(
        tcx: TyCtxt<'_>,
        span: Span,
        prefix: &mut Option<Self>,
    ) -> Option<Fingerprint> {
        let Some(range) = MetadataProtectedSpan::from_span(tcx, span) else {
            *prefix = None;
            return None;
        };
        if let Some(builder) = prefix
            && !span.is_dummy()
        {
            builder.protect_source_range(range.source_file_id, range.start, range.end, || {
                range.fingerprint
            });
        }
        range.fingerprint
    }

    /// Remember the exact text of a range the first time it contributes to the public hash.
    pub(super) fn protect_source_range(
        &mut self,
        source_file_id: StableSourceFileId,
        start: u32,
        end: u32,
        fingerprint: impl FnOnce() -> Option<Fingerprint>,
    ) {
        if self.protected_span_keys.insert((source_file_id, start, end)) {
            self.manifest.protected_spans.push(MetadataProtectedSpan {
                source_file_id,
                start,
                end,
                fingerprint: fingerprint(),
            });
        }
    }
}

impl MetadataPrefixManifest {
    /// Validates the infallible decoder's wire format before allowing it to allocate or decode.
    fn validate_payload(payload: &[u8], mode: &DependencyHashMode) -> Option<()> {
        fn read_unsigned(bytes: &mut &[u8], bits: u32) -> Option<u64> {
            let mut value = 0_u64;
            for index in 0..bits.div_ceil(7) as usize {
                let (&byte, remaining) = bytes.split_first()?;
                *bytes = remaining;

                let digit = u64::from(byte & 0x7f);
                let shift = index * 7;
                let remaining_bits = bits.checked_sub(shift as u32)?;
                if remaining_bits < 7 && digit >= 1_u64 << remaining_bits {
                    return None;
                }
                value |= digit << shift;

                if byte & 0x80 == 0 {
                    return (index == 0 || digit != 0).then_some(value);
                }
            }
            None
        }

        fn skip(bytes: &mut &[u8], length: usize) -> Option<()> {
            *bytes = bytes.get(length..)?;
            Some(())
        }

        let mut bytes = payload.strip_suffix(opaque::MAGIC_END_BYTES)?;
        if matches!(mode, DependencyHashMode::Native(_)) {
            skip(&mut bytes, 16)?;
            let count = usize::try_from(read_unsigned(&mut bytes, usize::BITS)?).ok()?;
            for _ in 0..count {
                skip(&mut bytes, 32)?;
                read_unsigned(&mut bytes, u32::BITS)?;
                read_unsigned(&mut bytes, u32::BITS)?;
            }
            let len = usize::try_from(read_unsigned(&mut bytes, usize::BITS)?).ok()?;
            skip(&mut bytes, len)?;
        }
        read_unsigned(&mut bytes, u64::BITS)?;
        read_unsigned(&mut bytes, usize::BITS)?;
        read_unsigned(&mut bytes, usize::BITS)?;
        skip(&mut bytes, 16)?;

        let source_files = usize::try_from(read_unsigned(&mut bytes, usize::BITS)?).ok()?;
        if source_files > bytes.len() / 32 {
            return None;
        }
        skip(&mut bytes, source_files.checked_mul(32)?)?;

        let protected_spans = usize::try_from(read_unsigned(&mut bytes, usize::BITS)?).ok()?;
        if protected_spans > bytes.len() / 19 {
            return None;
        }
        for _ in 0..protected_spans {
            skip(&mut bytes, 16)?;
            read_unsigned(&mut bytes, u32::BITS)?;
            read_unsigned(&mut bytes, u32::BITS)?;
            let (&discriminant, remaining) = bytes.split_first()?;
            bytes = remaining;
            match discriminant {
                0 => {}
                1 => skip(&mut bytes, 16)?,
                _ => return None,
            }
        }

        read_unsigned(&mut bytes, usize::BITS)?;
        skip(&mut bytes, 16)?;

        bytes.is_empty().then_some(())
    }

    pub(super) fn load(
        path: &Path,
        permitted: DependencyHashMode,
    ) -> Option<(Self, DependencyHashMode)> {
        const MAX_MANIFEST_SIZE: u64 = 16 * 1024 * 1024;

        let file = File::open(path).ok()?;
        if file.metadata().ok()?.len() > MAX_MANIFEST_SIZE {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(MAX_MANIFEST_SIZE + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > MAX_MANIFEST_SIZE as usize {
            return None;
        }
        let (payload, mut mode) = if let Some(payload) = bytes.strip_prefix(permitted.magic()) {
            (payload, permitted)
        } else {
            (bytes.strip_prefix(DependencyHashMode::Tracked.magic())?, DependencyHashMode::Tracked)
        };
        let (expected_fingerprint, payload) = payload.split_first_chunk::<16>()?;
        if manifest_fingerprint(payload, &mode) != Fingerprint::from_le_bytes(*expected_fingerprint)
        {
            return None;
        }
        Self::validate_payload(payload, &mode)?;
        let mut decoder = opaque::MemDecoder::new(payload, 0).ok()?;
        if let DependencyHashMode::Native(sources) = &mut mode {
            *sources = Decodable::decode(&mut decoder);
        }
        let manifest = Self::decode(&mut decoder);
        (decoder.position() + opaque::MAGIC_END_BYTES.len() == payload.len())
            .then_some((manifest, mode))
    }

    /// A fresh encoder which delegates dependency SVHs must never leave behind a usable v3
    /// manifest if the new optional manifest cannot subsequently be written.
    pub(super) fn clear_for_dependency_hashes(incr_comp_session: Option<&IncrCompSession>) -> bool {
        let Some(path) = EncodedMetadata::prefix_manifest_path(incr_comp_session) else {
            return false;
        };
        match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    }

    pub(super) fn save(
        &self,
        incr_comp_session: Option<&IncrCompSession>,
        mode: &DependencyHashMode,
    ) -> std::io::Result<()> {
        let magic = mode.magic();
        let Some(path) = EncodedMetadata::prefix_manifest_path(incr_comp_session) else {
            return Ok(());
        };
        let Some(directory) = path.parent() else {
            return Ok(());
        };

        // Session files can be inherited through hard links; replace the inode atomically.
        let temporary_file =
            tempfile::Builder::new().prefix(".ohm-metadata-prefix-").tempfile_in(directory)?;
        let mut encoder = opaque::FileEncoder::new(temporary_file.path())?;
        encoder.emit_raw_bytes(magic);
        encoder.emit_raw_bytes(&[0; 16]);
        if let DependencyHashMode::Native(sources) = mode {
            sources.encode(&mut encoder);
        }
        self.encode(&mut encoder);
        if let Err((_, error)) = encoder.finish() {
            return Err(error);
        }

        let fingerprint = {
            let file = File::open(temporary_file.path())?;
            // SAFETY: This private temporary file has finished encoding and is not mutated while
            // its read-only mapping is alive.
            let manifest = unsafe { Mmap::map(file)? };
            manifest_fingerprint(&manifest[magic.len() + 16..], mode)
        };
        let mut file = File::options().write(true).open(temporary_file.path())?;
        file.seek(std::io::SeekFrom::Start(magic.len() as u64))?;
        file.write_all(&fingerprint.to_le_bytes())?;
        file.flush()?;
        temporary_file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}
