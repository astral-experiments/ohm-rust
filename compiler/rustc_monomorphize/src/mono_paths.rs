//! Recover opaque instance keys without collecting the whole crate.
//!
//! Each first visit records a path from a collection root, identified by edge ordinals.
//! These are hints, not serialized instances or a second dependency graph. To refresh a
//! blocked input we walk *current* edges from a *current* root. In particular, the mere
//! existence of an old instance doesn't justify evaluating its possibly failing constants.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use rustc_data_structures::fx::FxHashMap;
use rustc_data_structures::sync::Lock;
use rustc_middle::dep_graph::{DepKind, DepNode};
use rustc_middle::mono::{CollectionMode, MonoItem, MonoItemPartitions};
use rustc_middle::query::QueryCache;
use rustc_middle::ty::TyCtxt;
use rustc_span::{Spanned, dummy_spanned};

const FILE: &str = "ohm-mono-paths.bin";
const MENTIONED: u32 = 1 << 31;
// Bound the optional cache (12 MiB) and work spent before falling back to normal collection.
const MAX_ROWS: usize = 1 << 20;
const MAX_VISITS: usize = 4096;
const MAX_SIBLINGS: usize = 1024;
type Row = [u8; 12]; // dep-graph slot, parent row, ordinal with the collection mode in bit 31.
type Edges<'tcx> = (&'tcx [Spanned<MonoItem<'tcx>>], &'tcx [Spanned<MonoItem<'tcx>>]);

pub(super) const ROOT: u32 = u32::MAX;
pub(super) struct Recorder(Option<Lock<Vec<Row>>>);

impl Recorder {
    pub(super) fn new(tcx: TyCtxt<'_>) -> Self {
        let enabled = tcx.dep_graph.is_fully_enabled()
            && tcx.sess.opts.unstable_opts.ohm_incremental_mono_partitions;
        Self(enabled.then(Default::default))
    }

    pub(super) fn record<'tcx>(
        &self,
        tcx: TyCtxt<'tcx>,
        item: MonoItem<'tcx>,
        mode: CollectionMode,
        parent: Option<u32>,
        ordinal: usize,
    ) -> Option<u32> {
        let rows = self.0.as_ref()?;
        let parent = parent?;
        if ordinal >= MENTIONED as usize {
            return None;
        }
        let tables = &tcx.query_system.query_vtables;
        let slot = match item {
            MonoItem::Fn(instance) => tables.items_of_instance.cache.lookup(&(instance, mode))?.1,
            // A used static reads def_kind before descending through its initializer.
            MonoItem::Static(id) if mode == CollectionMode::UsedItems => {
                tables.def_kind.cache.lookup(&id)?.1
            }
            _ => return None,
        };
        let mut ordinal = ordinal as u32;
        if mode == CollectionMode::MentionedItems {
            ordinal |= MENTIONED;
        }
        let mut row = [0; 12];
        row[..4].copy_from_slice(&slot.as_u32().to_le_bytes());
        row[4..8].copy_from_slice(&parent.to_le_bytes());
        row[8..].copy_from_slice(&ordinal.to_le_bytes());
        let mut rows = rows.lock();
        let index = rows.len();
        if index >= MAX_ROWS {
            return None;
        }
        rows.push(row);
        Some(index as u32)
    }

    pub(super) fn save(self, tcx: TyCtxt<'_>) {
        if let Some(rows) = self.0
            && let Some(session) = &tcx.incr_comp_session
            && let Ok(mut file) = File::create_new(session.new_session_directory.join(FILE))
        {
            let _ = file.write_all(rows.into_inner().as_flattened());
        }
    }
}

pub(super) fn partitions<'tcx>(tcx: TyCtxt<'tcx>) -> MonoItemPartitions<'tcx> {
    let Some(session) = &tcx.incr_comp_session else {
        return tcx.incremental_mono_item_partitions(());
    };
    let Some(old) = &session.old_session_directory else {
        return tcx.incremental_mono_item_partitions(());
    };
    let path = old.join(FILE);
    let mut hints = None;
    let keep = tcx.sess.opts.unstable_opts.ohm_incremental_mono_partitions
        && tcx.codegen_output_mode(()).0
        && path.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
        && tcx
            .dep_graph
            .refresh_partition_inputs(tcx, |slot| {
                if hints.is_none() {
                    hints = Some(Hints::read(&path)?);
                }
                hints.as_mut()?.refresh(tcx, slot)
            })
            .is_some();
    drop(hints);
    // A newly failing constant need not change the edge fingerprint. Let collection
    // report the remaining diagnostics and stop before codegen touches the constant.
    if tcx.dcx().has_errors().is_some() {
        return super::partitioning::collect_and_partition_mono_items(tcx, ());
    }
    let result = tcx.incremental_mono_item_partitions(());
    if keep {
        // If collection actually ran it wrote a fresh file, which takes precedence.
        let _ = fs::hard_link(path, session.new_session_directory.join(FILE));
    }
    result
}

struct Hints<'tcx> {
    rows: Vec<u8>,
    by_slot: FxHashMap<u32, u32>,
    verified: FxHashMap<u32, Edges<'tcx>>,
}

fn word(row: &Row, start: usize) -> u32 {
    u32::from_le_bytes(row[start..start + 4].try_into().unwrap())
}

impl<'tcx> Hints<'tcx> {
    fn read(path: &Path) -> Option<Self> {
        let mut rows = Vec::new();
        File::open(path).ok()?.take((MAX_ROWS * 12) as u64).read_to_end(&mut rows).ok()?;
        let by_slot = rows
            .as_chunks::<12>()
            .0
            .iter()
            .enumerate()
            .map(|(i, row)| (word(row, 0), i as u32))
            .collect();
        Some(Self { rows, by_slot, verified: FxHashMap::default() })
    }

    fn refresh(&mut self, tcx: TyCtxt<'tcx>, slot: u32) -> Option<()> {
        let tip = *self.by_slot.get(&slot)?;
        let rows = self.rows.as_chunks::<12>().0;
        let mut pending = Vec::new();
        let mut index = tip;
        while index != ROOT && !self.verified.contains_key(&index) {
            if self.verified.len() + pending.len() >= MAX_VISITS {
                return None;
            }
            pending.push(index);
            let parent = word(rows.get(index as usize)?, 4);
            if parent != ROOT && parent >= index {
                return None;
            }
            index = parent;
        }
        for index in pending.into_iter().rev() {
            let row = &rows[index as usize];
            let (slot, parent, tag) = (word(row, 0), word(row, 4), word(row, 8));
            let ordinal = (tag & !MENTIONED) as usize;
            let mode = if tag & MENTIONED != 0 {
                CollectionMode::MentionedItems
            } else {
                CollectionMode::UsedItems
            };
            let key = |item| match item {
                MonoItem::Fn(instance) => {
                    Some(DepNode::construct(tcx, DepKind::items_of_instance, &(instance, mode)))
                }
                MonoItem::Static(id) if mode == CollectionMode::UsedItems => {
                    Some(DepNode::construct(tcx, DepKind::def_kind, &id))
                }
                _ => None,
            };
            let matching = |item: Spanned<MonoItem<'tcx>>| {
                let node = key(item.node)?;
                (tcx.dep_graph.previous_node_slot(&node) == Some(slot)).then_some((item, node))
            };
            let (item, node) = if parent == ROOT {
                if mode != CollectionMode::UsedItems {
                    return None;
                }
                matching(dummy_spanned(*tcx.collect_mono_item_roots(()).get(ordinal)?))?
            } else {
                let &(used, mentioned) = self.verified.get(&parent)?;
                let items = if mode == CollectionMode::UsedItems { used } else { mentioned };
                // The edge fingerprint allows reordering, but not changing the collection mode.
                items
                    .get(ordinal)
                    .copied()
                    .and_then(matching)
                    .or_else(|| items.iter().take(MAX_SIBLINGS).copied().find_map(matching))?
            };
            if index != tip && !tcx.dep_graph.is_green(&node) {
                return None;
            }
            let edges = match item.node {
                MonoItem::Fn(instance) => {
                    let edges = super::force_incremental_monomorphization_items(
                        tcx,
                        Spanned { node: instance, span: item.span },
                        mode,
                    )
                    .ok()?;
                    if tcx.dcx().has_errors().is_some() || !tcx.dep_graph.is_green(&node) {
                        return None;
                    }
                    if index == tip
                        && mode == CollectionMode::UsedItems
                        && !super::refresh_incremental_monomorphization_attributes(tcx, instance)
                    {
                        return None;
                    }
                    edges
                }
                MonoItem::Static(id) => {
                    (super::collector::used_by_static(tcx, id, item.span), &[][..])
                }
                MonoItem::GlobalAsm(_) => return None,
            };
            self.verified.insert(index, edges);
        }
        Some(())
    }
}
