//! Partitioning Codegen Units for Incremental Compilation
//! ======================================================
//!
//! The task of this module is to take the complete set of monomorphizations of
//! a crate and produce a set of codegen units from it, where a codegen unit
//! is a named set of (mono-item, linkage) pairs. That is, this module
//! decides which monomorphization appears in which codegen units with which
//! linkage. The following paragraphs describe some of the background on the
//! partitioning scheme.
//!
//! The most important opportunity for saving on compilation time with
//! incremental compilation is to avoid re-codegenning and re-optimizing code.
//! Since the unit of codegen and optimization for LLVM is "modules" or, how
//! we call them "codegen units", the particulars of how much time can be saved
//! by incremental compilation are tightly linked to how the output program is
//! partitioned into these codegen units prior to passing it to LLVM --
//! especially because we have to treat codegen units as opaque entities once
//! they are created: There is no way for us to incrementally update an existing
//! LLVM module and so we have to build any such module from scratch if it was
//! affected by some change in the source code.
//!
//! From that point of view it would make sense to maximize the number of
//! codegen units by, for example, putting each function into its own module.
//! That way only those modules would have to be re-compiled that were actually
//! affected by some change, minimizing the number of functions that could have
//! been re-used but just happened to be located in a module that is
//! re-compiled.
//!
//! However, since LLVM optimization does not work across module boundaries,
//! using such a highly granular partitioning would lead to very slow runtime
//! code since it would effectively prohibit inlining and other inter-procedure
//! optimizations. We want to avoid that as much as possible.
//!
//! Thus we end up with a trade-off: The bigger the codegen units, the better
//! LLVM's optimizer can do its work, but also the smaller the compilation time
//! reduction we get from incremental compilation.
//!
//! Ideally, we would create a partitioning such that there are few big codegen
//! units with few interdependencies between them. For now though, we use the
//! following heuristic to determine the partitioning:
//!
//! - There are two codegen units for every source-level module:
//! - One for "stable", that is non-generic, code
//! - One for more "volatile" code, i.e., monomorphized instances of functions
//!   defined in that module
//!
//! In order to see why this heuristic makes sense, let's take a look at when a
//! codegen unit can get invalidated:
//!
//! 1. The most straightforward case is when the BODY of a function or global
//! changes. Then any codegen unit containing the code for that item has to be
//! re-compiled. Note that this includes all codegen units where the function
//! has been inlined.
//!
//! 2. The next case is when the SIGNATURE of a function or global changes. In
//! this case, all codegen units containing a REFERENCE to that item have to be
//! re-compiled. This is a superset of case 1.
//!
//! 3. The final and most subtle case is when a REFERENCE to a generic function
//! is added or removed somewhere. Even though the definition of the function
//! might be unchanged, a new REFERENCE might introduce a new monomorphized
//! instance of this function which has to be placed and compiled somewhere.
//! Conversely, when removing a REFERENCE, it might have been the last one with
//! that particular set of generic arguments and thus we have to remove it.
//!
//! From the above we see that just using one codegen unit per source-level
//! module is not such a good idea, since just adding a REFERENCE to some
//! generic item somewhere else would invalidate everything within the module
//! containing the generic item. The heuristic above reduces this detrimental
//! side-effect of references a little by at least not touching the non-generic
//! code of the module.
//!
//! A Note on Inlining
//! ------------------
//! As briefly mentioned above, in order for LLVM to be able to inline a
//! function call, the body of the function has to be available in the LLVM
//! module where the call is made. This has a few consequences for partitioning:
//!
//! - The partitioning algorithm has to take care of placing functions into all
//!   codegen units where they should be available for inlining. It also has to
//!   decide on the correct linkage for these functions.
//!
//! - The partitioning algorithm has to know which functions are likely to get
//!   inlined, so it can distribute function instantiations accordingly. Since
//!   there is no way of knowing for sure which functions LLVM will decide to
//!   inline in the end, we apply a heuristic here: Only functions marked with
//!   `#[inline]` are considered for inlining by the partitioner. The current
//!   implementation will not try to determine if a function is likely to be
//!   inlined by looking at the functions definition.
//!
//! Note though that as a side-effect of creating a codegen units per
//! source-level module, functions from the same module will be available for
//! inlining, even when they are not marked `#[inline]`.

use std::cmp;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::hash::Hash;
use std::io::Write;
use std::path::{Path, PathBuf};

use rustc_attr_ir::lang_items::LangItem;
use rustc_attr_ir::{InlineAttr, Linkage};
use rustc_data_structures::either::Either;
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::{FxIndexMap, FxIndexSet, IndexEntry};
use rustc_data_structures::stable_hash::{StableHasher, ToStableHashKey};
use rustc_data_structures::sync::par_join;
use rustc_data_structures::unord::{UnordMap, UnordSet};
use rustc_hir::def::DefKind;
use rustc_hir::def_id::{DefId, DefIdSet, LOCAL_CRATE};
use rustc_hir::definitions::DefPathDataName;
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags;
use rustc_middle::middle::exported_symbols::{SymbolExportInfo, SymbolExportLevel};
use rustc_middle::mir::StatementKind;
use rustc_middle::mono::{
    CodegenUnit, CodegenUnitNameBuilder, InstantiationMode, MonoItem, MonoItemData,
    MonoItemPartitions, Visibility,
};
use rustc_middle::ty::print::{characteristic_def_id_of_type, with_no_trimmed_paths};
use rustc_middle::ty::{self, InstanceKind, ShimKind, TyCtxt};
use rustc_middle::util::Providers;
use rustc_session::CodegenUnits;
use rustc_session::config::{DebugInfo, DumpMonoStatsFormat, Lto, OptLevel, SwitchWithOptPath};
use rustc_span::{Symbol, bug, sym};
use rustc_structures::CrateType;
use rustc_target::spec::{Arch, Os, SymbolVisibility};
use tracing::debug;

use crate::collector::{self, UsageMap};
use crate::diagnostics::{CouldntDumpMonoStats, SymbolAlreadyDefined};
use crate::graph_checks::target_specific_checks;

struct PartitioningCx<'a, 'tcx> {
    tcx: TyCtxt<'tcx>,
    usage_map: &'a UsageMap<'tcx>,
    local_copies: UnordSet<MonoItem<'tcx>>,
    group_instances: bool,
}

struct PlacedMonoItems<'tcx> {
    /// The codegen units, sorted by name to make things deterministic.
    codegen_units: Vec<CodegenUnit<'tcx>>,

    internalization_candidates: UnordSet<MonoItem<'tcx>>,

    // A reference to a unit-local symbol can break if either end changes
    // units. Keep the entire crate's placement, merge and split policy.
    requires_ordinary_placement: bool,
}

// The output CGUs are sorted by name.
fn partition<'tcx, I>(
    tcx: TyCtxt<'tcx>,
    mono_items: I,
    usage_map: &UsageMap<'tcx>,
) -> Vec<CodegenUnit<'tcx>>
where
    I: Iterator<Item = MonoItem<'tcx>> + Clone,
{
    let _prof_timer = tcx.prof.generic_activity("cgu_partitioning");

    // Instantiation mode depends on the item, regardless of who calls it.
    let local_copies = mono_items
        .clone()
        .filter(|item| item.instantiation_mode(tcx) == InstantiationMode::LocalCopy)
        .collect();
    let mut cx = PartitioningCx { tcx, usage_map, local_copies, group_instances: false };

    // Place all mono items into a codegen unit. `place_mono_items` is
    // responsible for initializing the CGU size estimates.
    let PlacedMonoItems {
        mut codegen_units,
        internalization_candidates,
        requires_ordinary_placement,
    } = {
        let _prof_timer = tcx.prof.generic_activity("cgu_partitioning_place_items");
        // Measure the ordinary placement first. Moving upstream instances to local
        // types can itself change the number and size of the units we would split.
        let mut placed = place_mono_items(&cx, mono_items.clone());
        if tcx.sess.ohm_group_incremental_instances()
            && !placed.requires_ordinary_placement
            && exceeds_ordinary_budget(&placed.codegen_units)
        {
            drop(placed);
            cx.group_instances = true;
            placed = place_mono_items(&cx, mono_items);
        }

        debug_dump(tcx, "PLACE", &placed.codegen_units);

        placed
    };
    let cx = &cx;

    // Merge until we don't exceed the max CGU count.
    // `merge_codegen_units` is responsible for updating the CGU size
    // estimates.
    {
        let _prof_timer = tcx.prof.generic_activity("cgu_partitioning_merge_cgus");
        merge_codegen_units(cx, &mut codegen_units);
        debug_dump(tcx, "MERGE", &codegen_units);
    }

    if tcx.sess.opts.unstable_opts.ohm_split_large_cgus
        && matches!(tcx.sess.opts.optimize, OptLevel::No | OptLevel::Less)
        && tcx.sess.opts.incremental.is_some()
    {
        let _prof_timer = tcx.prof.generic_activity("cgu_partitioning_split_large_cgus");
        split_large_codegen_units(cx, &mut codegen_units);
        if tcx.sess.ohm_group_incremental_instances()
            && !cx.group_instances
            && !requires_ordinary_placement
        {
            split_argument_families(cx, &mut codegen_units);
        }
        debug_dump(tcx, "SPLIT", &codegen_units);
    }

    // Make as many symbols "internal" as possible, so LLVM has more freedom to
    // optimize.
    if !tcx.sess.link_dead_code() {
        let _prof_timer = tcx.prof.generic_activity("cgu_partitioning_internalize_symbols");
        internalize_symbols(cx, &mut codegen_units, internalization_candidates);

        debug_dump(tcx, "INTERNALIZE", &codegen_units);
    }

    // Mark one CGU for dead code, if necessary.
    if tcx.sess.instrument_coverage() {
        mark_code_coverage_dead_code_cgu(&mut codegen_units);
    }

    // Ensure CGUs are sorted by name, so that we get deterministic results.
    if !codegen_units.is_sorted_by(|a, b| a.name().as_str() <= b.name().as_str()) {
        let mut names = String::new();
        for cgu in codegen_units.iter() {
            names += &format!("- {}\n", cgu.name());
        }
        bug!("unsorted CGUs:\n{names}");
    }

    if tcx.sess.opts.unstable_opts.ohm_incremental_mono_partitions {
        // Inlined-item discovery follows the collector's diagnostic order, but the partition's
        // structural result must not change when identical call-graph edges are reordered.
        tcx.with_stable_hashing_context(|mut hcx| {
            for cgu in &mut codegen_units {
                cgu.items_mut().sort_by_cached_key(|item, _| item.to_stable_hash_key(&mut hcx));
            }
        });
    }

    codegen_units
}

/// With LLVM optimizations enabled, spreading instances across their callers
/// can duplicate helpers across codegen units and increase rebuild work.
fn place_by_user(tcx: TyCtxt<'_>) -> bool {
    tcx.sess.opts.incremental.is_some()
        && tcx.sess.opts.unstable_opts.ohm_caller_local_cgus
        && tcx.sess.opts.optimize == OptLevel::No
}

fn place_mono_items<'tcx, I>(cx: &PartitioningCx<'_, 'tcx>, mono_items: I) -> PlacedMonoItems<'tcx>
where
    I: Iterator<Item = MonoItem<'tcx>>,
{
    let mut codegen_units = UnordMap::default();
    let is_incremental_build = cx.tcx.sess.opts.incremental.is_some();
    let place_by_user = place_by_user(cx.tcx);
    let mut internalization_candidates = UnordSet::default();
    let mut requires_ordinary_placement = false;

    // Determine if monomorphizations instantiated in this crate will be made
    // available to downstream crates. This depends on whether we are in
    // share-generics mode and whether the current crate can even have
    // downstream crates.
    let can_export_generics = cx.tcx.local_crate_exports_generics();
    let always_export_generics = can_export_generics && cx.tcx.sess.opts.share_generics();

    let cgu_name_builder = &mut CodegenUnitNameBuilder::new(cx.tcx);
    let cgu_name_cache = &mut UnordMap::default();

    for mono_item in mono_items {
        // Handle only root (GloballyShared) items directly here. Inlined (LocalCopy) items
        // are handled at the bottom of the loop based on reachability, with one exception.
        // The #[lang = "start"] item is the program entrypoint, so there are no calls to it in MIR.
        // So even if its mode is LocalCopy, we need to treat it like a root.
        if cx.local_copies.contains(&mono_item) {
            continue;
        }

        let characteristic_def_id = if place_by_user {
            caller_local_def_id(cx, mono_item)
        } else {
            characteristic_def_id_of_mono_item(cx, mono_item)
        };
        // When specializations follow a local definition, editing that definition
        // often changes both. Keep them in the same unit.
        let is_volatile = is_incremental_build
            && mono_item.is_generic_fn()
            && !(place_by_user && characteristic_def_id.is_some_and(|def_id| def_id.is_local()));

        let (cgu_name, partition_key) = match characteristic_def_id {
            Some(def_id) => compute_codegen_unit_name(
                cx.tcx,
                cgu_name_builder,
                def_id,
                is_volatile,
                cgu_name_cache,
            ),
            None => fallback_cgu_name(cx.tcx, cgu_name_builder),
        };

        let cgu = codegen_units.entry(cgu_name).or_insert_with(|| {
            let mut cgu = CodegenUnit::new(cgu_name);
            cgu.set_partition_key(partition_key);
            cgu
        });

        requires_ordinary_placement |= matches!(mono_item, MonoItem::GlobalAsm(_));
        let mut can_be_internalized = true;
        let (linkage, visibility) = mono_item_linkage_and_visibility(
            cx.tcx,
            &mono_item,
            &mut can_be_internalized,
            &mut requires_ordinary_placement,
            can_export_generics,
            always_export_generics,
        );

        if visibility == Visibility::Hidden && can_be_internalized {
            internalization_candidates.insert(mono_item);
        }
        let size_estimate = mono_item.size_estimate(cx.tcx);

        cgu.items_mut()
            .insert(mono_item, MonoItemData { inlined: false, linkage, visibility, size_estimate });

        // Get all inlined items that are reachable from `mono_item` without
        // going via another root item. This includes drop-glue, functions from
        // external crates, and local functions the definition of which is
        // marked with `#[inline]`.
        place_inlined(cx, cgu, mono_item, &|copy| MonoItemData {
            inlined: true,
            linkage: Linkage::Internal,
            visibility: Visibility::Default,
            size_estimate: copy.size_estimate(cx.tcx),
        });
    }

    // Always ensure we have at least one CGU; otherwise, if we have a
    // crate with just types (for example), we could wind up with no CGU.
    if codegen_units.is_empty() {
        let (cgu_name, partition_key) = fallback_cgu_name(cx.tcx, cgu_name_builder);
        let mut cgu = CodegenUnit::new(cgu_name);
        cgu.set_partition_key(partition_key);
        codegen_units.insert(cgu_name, cgu);
    }

    let mut codegen_units: Vec<_> = cx.tcx.with_stable_hashing_context(|mut hcx| {
        codegen_units.into_items().map(|(_, cgu)| cgu).collect_sorted(&mut hcx, true)
    });

    for cgu in codegen_units.iter_mut() {
        cgu.compute_size_estimate();
    }

    PlacedMonoItems { codegen_units, internalization_candidates, requires_ordinary_placement }
}

/// Insert each private copy once in depth-first order. A copy already in
/// this unit has had its children placed, or is on the current DFS path.
fn place_inlined<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    cgu: &mut CodegenUnit<'tcx>,
    item: MonoItem<'tcx>,
    data: &impl Fn(MonoItem<'tcx>) -> MonoItemData,
) {
    if cx.local_copies.is_empty() {
        return;
    }

    // Collection can start at many items, so this walk can be much deeper
    // than the collector's call stack. Save only unfinished sibling lists.
    let mut pending = Vec::new();
    let mut children = cx.usage_map.used_items(item);
    loop {
        while let Some(copy) = children.next() {
            if cx.local_copies.contains(&copy)
                && let IndexEntry::Vacant(entry) = cgu.items_mut().entry(copy)
            {
                entry.insert(data(copy));
                let next = cx.usage_map.used_items(copy);
                if next.len() != 0 {
                    if children.len() != 0 {
                        pending.push(children);
                    }
                    children = next;
                }
            }
        }
        let Some(tail) = pending.pop() else { break };
        children = tail;
    }
}

const ORDINARY_BUDGET: usize = 512;
const TARGET_SIZE: usize = 16_384;
const DEFAULT_LIMIT: usize = 8;

/// Estimate how many slots the ordinary size splits would request before
/// merging. A unit with only one root cannot use any extra slots.
fn exceeds_ordinary_budget(cgus: &[CodegenUnit<'_>]) -> bool {
    let mut demand = cgus.len();
    if demand > ORDINARY_BUDGET {
        return true;
    }
    for cgu in cgus {
        let size = cgu.size_estimate();
        if size < 2 * TARGET_SIZE || !can_split_codegen_unit(cgu) {
            continue;
        }
        let count = size.div_ceil(TARGET_SIZE).next_power_of_two().min(DEFAULT_LIMIT);
        let roots = cgu.items().values().filter(|data| !data.inlined).take(count).count();
        demand += roots.saturating_sub(1);
        if demand > ORDINARY_BUDGET {
            return true;
        }
    }
    false
}

fn cgu_budget(tcx: TyCtxt<'_>, grouped: bool) -> usize {
    if !grouped && tcx.sess.ohm_group_incremental_instances() {
        ORDINARY_BUDGET
    } else {
        tcx.sess.codegen_units().as_usize()
    }
}

fn split_large_codegen_units<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    codegen_units: &mut Vec<CodegenUnit<'tcx>>,
) {
    let sess = cx.tcx.sess;
    let clustered = cx.group_instances;
    let budget = cgu_budget(cx.tcx, clustered);
    let split_limit = sess
        .opts
        .unstable_opts
        .ohm_cgu_split_limit
        .map_or(if clustered { 32 } else { DEFAULT_LIMIT }, |limit| limit.get());
    let mut remaining = budget - codegen_units.len();
    let mut size_shards = Vec::new();
    let place_by_user = place_by_user(cx.tcx);
    let mut owner_hashes = UnordMap::default();
    codegen_units.sort_by(|a, b| a.partition_key().as_str().cmp(b.partition_key().as_str()));
    for source in std::mem::take(codegen_units) {
        // Keep the destructor and shim unit together for inlining and alias
        // folding. Spend the finer split budget on volatile specializations.
        let key = source.partition_key();
        let target_size = if clustered && key.as_str().ends_with(".volatile") {
            TARGET_SIZE / 2
        } else {
            TARGET_SIZE
        };
        if remaining == 0
            || (clustered && key.as_str().ends_with("-fallback.cgu"))
            || source.size_estimate() < 2 * target_size
            || !can_split_codegen_unit(&source)
        {
            codegen_units.push(source);
            continue;
        }

        let roots: Vec<_> = source.items().iter().filter(|(_, data)| !data.inlined).collect();
        let count = source
            .size_estimate()
            .div_ceil(target_size)
            .next_power_of_two()
            .min(split_limit)
            .min(remaining + 1)
            .min(roots.len());
        if count <= 1 {
            codegen_units.push(source);
            continue;
        }

        let mut shards: Vec<_> = (0..count)
            .map(|index| {
                let name = format!("{}-ohm-split-{index}", source.name());
                let key = Symbol::intern(&format!("{}-ohm-split-{index}", source.partition_key()));
                new_split_codegen_unit(cx.tcx, &name, key)
            })
            .collect();

        for (&item, &data) in roots {
            let owner = if clustered {
                split_owner(cx, &source, item)
            } else if place_by_user {
                // Keep instances with the same owner together, including closures
                // in the enclosing body. Hash its path once per partitioning pass.
                let mut owner = caller_local_def_id(cx, item).unwrap_or_else(|| item.def_id());
                while cx.tcx.def_kind(owner) == DefKind::Closure {
                    owner = cx.tcx.parent(owner);
                }
                Some(owner)
            } else {
                None
            };
            let hash = if let Some(owner) = owner {
                *owner_hashes.entry(owner).or_insert_with(|| {
                    let mut hasher = StableHasher::new();
                    cx.tcx.def_path(owner).to_string_no_crate_verbose().hash(&mut hasher);
                    let hash: Fingerprint = hasher.finish();
                    hash.to_smaller_hash().as_u64()
                })
            } else {
                // DefPathHash and interned types carry the compiler version. The fully qualified
                // instance text retains generic arguments without that artifact namespace.
                let mut hasher = StableHasher::new();
                with_no_trimmed_paths!(item.to_string()).hash(&mut hasher);
                let hash: Fingerprint = hasher.finish();
                hash.to_smaller_hash().as_u64()
            };
            let shard = &mut shards[(hash % count as u64) as usize];
            place_split_root(cx, shard, source.items(), item, data);
        }

        shards.retain(|cgu| !cgu.items().is_empty());
        if shards.len() <= 1 {
            codegen_units.push(source);
            continue;
        }
        remaining -= shards.len() - 1;
        for shard in &mut shards {
            shard.compute_size_estimate();
        }
        size_shards.extend(shards);
    }
    // An oversized unit already split by size keeps its original shard limit. Only
    // unsplit units can spend the remaining slots on derived receivers.
    let unsplit = codegen_units.len();
    codegen_units.append(&mut size_shards);
    if remaining > 0 && split_limit > 1 {
        split_derived_impls(cx, codegen_units, unsplit, remaining, split_limit);
    }
    // Spend only spare slots so existing non-shim partitions keep their budget.
    if clustered && budget > codegen_units.len() {
        let slots = budget - codegen_units.len() + 1;
        if let Some(index) = codegen_units.iter().position(|unit| {
            unit.partition_key().as_str().ends_with("-fallback.cgu")
                && unit.size_estimate() >= 2 * TARGET_SIZE
                && can_split_codegen_unit(unit)
        }) {
            split_shim_components(cx, codegen_units, index, slots);
        }
    }
    if clustered && budget > codegen_units.len() {
        split_closure_families(cx, codegen_units, budget);
        split_static_data(cx, codegen_units, budget);
    }
    codegen_units.sort_by(|a, b| a.name().as_str().cmp(b.name().as_str()));
}

/// Keep edits to data from invalidating a large unit's code. For example,
/// a registry can define many static descriptors alongside the functions that
/// register or use them. If other units also use a descriptor, we already pay
/// for an external symbol. Moving a descriptor without any outgoing edges
/// neither pulls in private copies nor exposes symbols used by its initializer.
fn split_static_data<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    units: &mut Vec<CodegenUnit<'tcx>>,
    budget: usize,
) {
    const MIN_STATICS: usize = 64;
    const MIN_CODE: usize = TARGET_SIZE / 4;

    let mut records = Vec::new();
    for index in 0..units.len() {
        if units.len() >= budget {
            break;
        }
        let source = &mut units[index];
        if source.items().len() <= MIN_STATICS || source.size_estimate() < MIN_CODE {
            continue;
        }

        records.clear();
        for &item in source.items().keys() {
            if matches!(item, MonoItem::Static(_))
                && cx.usage_map.used_items(item).len() == 0
                && cx.usage_map.get_user_items(item).iter().any(|u| !source.items().contains_key(u))
            {
                records.push(item);
            }
        }
        if records.len() < MIN_STATICS || !can_split_codegen_unit(source) {
            continue;
        }
        let code_size = source
            .items()
            .iter()
            .filter(|(item, _)| matches!(item, MonoItem::Fn(_)))
            .map(|(_, data)| data.size_estimate)
            .sum::<usize>();
        if code_size < MIN_CODE {
            continue;
        }

        let name = format!("{}.ohm_data", source.name());
        let key = Symbol::intern(&format!("{}.ohm_data", source.partition_key()));
        let mut data = new_split_codegen_unit(cx.tcx, &name, key);
        for &item in &records {
            let entry = source.items_mut().swap_remove(&item).unwrap();
            data.items_mut().insert(item, entry);
        }
        source.compute_size_estimate();
        data.compute_size_estimate();
        units.push(data);
    }
}

/// One generic impl can dominate its owner bucket when many callers supply
/// distinct closures. Split disconnected groups by the enclosing caller.
fn split_closure_families<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    units: &mut Vec<CodegenUnit<'tcx>>,
    budget: usize,
) {
    const MIN_CLOSURES: usize = 64;
    units.sort_by(|a, b| a.partition_key().as_str().cmp(b.partition_key().as_str()));
    for index in (0..units.len()).rev() {
        if units.len() >= budget {
            break;
        }
        let source = &units[index];
        if source.items().len() < MIN_CLOSURES || source.size_estimate() < TARGET_SIZE / 2 {
            continue;
        }
        let closure = |item| {
            let MonoItem::Fn(instance) = item else {
                return None;
            };
            let InstanceKind::Item(id) = instance.def else {
                return None;
            };
            if !id.is_local() {
                return None;
            }
            instance.args.iter().take(8).find_map(|arg| {
                let ty::GenericArgKind::Type(t) = arg.kind() else {
                    return None;
                };
                match *t.kind() {
                    ty::Closure(id, _) | ty::CoroutineClosure(id, _) if id.is_local() => Some(id),
                    _ => None,
                }
            })
        };
        let count = source
            .items()
            .iter()
            .filter(|(item, data)| !data.inlined && closure(**item).is_some())
            .take(MIN_CLOSURES)
            .count();
        if count < MIN_CLOSURES || !can_split_codegen_unit(source) {
            continue;
        }
        let roots = component_roots(cx, source);
        let mut anchors = vec![None; source.items().len()];
        for &(component, item, _) in &roots {
            if let Some(mut owner) = closure(item) {
                while cx.tcx.def_kind(owner) == DefKind::Closure {
                    owner = cx.tcx.parent(owner);
                }
                let hash = family_hash(cx.tcx, owner);
                anchors[component] =
                    Some(anchors[component].map_or(hash, |old| cmp::min(old, hash)));
            }
        }
        let extra = (budget - units.len()).min(4);
        split_components(cx, units, index, roots, "closures", |id| {
            anchors[id].map_or(0, |hash| 1 + hash as usize % extra)
        });
    }
}

/// Ordinary placement keeps many upstream specializations in their defining
/// module. An edit introducing a new type can then invalidate unrelated
/// specializations. Isolate disconnected families within larger units, using
/// only slots left after ordinary placement, merging and splitting.
fn split_argument_families<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    units: &mut Vec<CodegenUnit<'tcx>>,
) {
    const MIN_SIZE: usize = TARGET_SIZE / 2;
    let budget = cx.tcx.sess.codegen_units().as_usize();
    if !units.iter().any(|unit| unit.size_estimate() >= MIN_SIZE) {
        return;
    }

    // Prefer a stable order if we exhaust the budget. Walking backwards
    // means swap_remove never moves a unit still awaiting consideration.
    units.sort_by(|a, b| a.partition_key().as_str().cmp(b.partition_key().as_str()));
    let mut hashes = UnordMap::default();
    for index in (0..units.len()).rev() {
        if units.len() >= budget {
            break;
        }
        let source = &units[index];
        if source.size_estimate() < MIN_SIZE || !can_split_codegen_unit(source) {
            continue;
        }
        let roots = component_roots(cx, source);
        let mut anchors = vec![None; source.items().len()];
        for &(id, item, _) in &roots {
            if let Some(owner) = argument_family(item) {
                let hash = *hashes.entry(owner).or_insert_with(|| family_hash(cx.tcx, owner));
                // Prefer a local type even when another root only names upstream
                // types. The minimum is independent of root iteration order.
                let key = (!owner.is_local(), hash);
                anchors[id] = Some(anchors[id].map_or(key, |old| cmp::min(old, key)));
            }
        }
        // Keep unanchored components together, and bound duplication of
        // private copies by using at most three additional units.
        let extra = (budget - units.len()).min(3);
        split_components(cx, units, index, roots, "families", |id| {
            anchors[id].map_or(0, |(_, hash)| 1 + hash as usize % extra)
        });
    }
    units.sort_by(|a, b| a.name().as_str().cmp(b.name().as_str()));
}

/// Prefer a local ADT, closure or coroutine, including one inside a container.
/// Otherwise use the first such argument from outside the definition's crate.
/// This is a placement hint; avoid traversing arbitrarily complex types.
fn argument_family(item: MonoItem<'_>) -> Option<DefId> {
    let MonoItem::Fn(instance) = item else { return None };
    let mut fallback = None;
    for arg in instance.args.iter().flat_map(|arg| arg.walk()).take(24) {
        let ty::GenericArgKind::Type(t) = arg.kind() else { continue };
        let id = match *t.kind() {
            ty::Adt(def, _) => def.did(),
            ty::Closure(id, _) | ty::CoroutineClosure(id, _) | ty::Coroutine(id, _) => id,
            _ => continue,
        };
        if id.is_local() {
            return Some(id);
        }
        if id.krate != item.def_id().krate {
            fallback.get_or_insert(id);
        }
    }
    fallback
}

fn family_hash(tcx: TyCtxt<'_>, owner: DefId) -> u64 {
    let mut hasher = StableHasher::new();
    tcx.def_path(owner).to_string_no_crate_verbose().hash(&mut hasher);
    let hash: Fingerprint = hasher.finish();
    hash.to_smaller_hash().as_u64()
}

fn split_shim_components<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    units: &mut Vec<CodegenUnit<'tcx>>,
    index: usize,
    slots: usize,
) {
    // Similar-sized destructor trees often fold together. Bin by root count,
    // independent of traversal order and the size of unrelated components.
    let roots = component_roots(cx, &units[index]);
    let mut counts = vec![0usize; units[index].items().len()];
    for &(id, _, _) in &roots {
        counts[id] += 1;
    }
    // Reserve up to 16 size classes. Spend at most 32 further slots on
    // types defined inside items, e.g. a state struct local to a function.
    // These tend to change along with the enclosing item. Keep large
    // components in their size classes to preserve folding opportunities.
    let classes = slots.min(16);
    let extra = (slots - classes).min(32);
    let mut anchors = vec![None; counts.len()];
    if extra > 0 {
        let mut hashes = UnordMap::default();
        for &(id, item, _) in &roots {
            if counts[id] >= 128 {
                continue;
            }
            let MonoItem::Fn(instance) = item else { continue };
            for arg in instance.args.iter().flat_map(|arg| arg.walk()).take(24) {
                let ty::GenericArgKind::Type(t) = arg.kind() else { continue };
                let ty::Adt(def, _) = *t.kind() else { continue };
                let owner = def.did();
                if !owner.is_local() {
                    continue;
                }
                let hash = *hashes.entry(owner).or_insert_with(|| {
                    (cx.tcx.def_kind(cx.tcx.parent(owner)) != DefKind::Mod)
                        .then(|| family_hash(cx.tcx, owner))
                });
                if let Some(hash) = hash {
                    // Use the same anchor regardless of root iteration order.
                    anchors[id] = Some(anchors[id].map_or(hash, |old| cmp::min(old, hash)));
                }
            }
        }
    }
    split_components(cx, units, index, roots, "shims", |id| match anchors[id] {
        Some(hash) => classes + hash as usize % extra,
        None => (counts[id].ilog2() as usize).min(classes - 1),
    });
}

/// Identify disconnected groups of roots without cutting an internal call edge.
/// Trace backwards from every root, uniting it with callers in the same unit.
/// This reaches private copies only when they lead back to a root. Other private
/// copies can appear in multiple shards without losing an inlining opportunity.
fn component_roots<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    source: &CodegenUnit<'tcx>,
) -> Vec<(usize, MonoItem<'tcx>, MonoItemData)> {
    let items = source.items();
    let mut components = rustc_data_structures::union_find::UnionFind::<usize>::new(items.len());
    let mut seen = vec![false; items.len()];
    let mut pending = Vec::new();
    for (i, (&item, data)) in items.iter().enumerate() {
        if !data.inlined {
            seen[i] = true;
            pending.push((i, item));
        }
    }
    while let Some((i, item)) = pending.pop() {
        for user in cx.usage_map.get_user_items(item) {
            let Some(j) = items.get_index_of(user) else { continue };
            components.unify(i, j);
            if !seen[j] {
                seen[j] = true;
                pending.push((j, *user));
            }
        }
    }

    items
        .iter()
        .enumerate()
        .filter(|(_, (_, data))| !data.inlined)
        .map(|(i, (&item, &data))| (components.find(i), item, data))
        .collect()
}

fn split_components<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    units: &mut Vec<CodegenUnit<'tcx>>,
    index: usize,
    roots: Vec<(usize, MonoItem<'tcx>, MonoItemData)>,
    label: &str,
    bucket_for: impl Fn(usize) -> usize,
) {
    let Some((first, _, _)) = roots.first() else { return };
    if roots.iter().all(|(id, _, _)| bucket_for(*id) == bucket_for(*first)) {
        return;
    }
    let source = &units[index];
    let items = source.items();
    let mut shards = FxIndexMap::default();
    for (component, item, data) in roots {
        let bucket = bucket_for(component);
        let shard = shards.entry(bucket).or_insert_with(|| {
            let name = format!("{}-ohm-{label}-{bucket}", source.name());
            let key = Symbol::intern(&format!("{}-ohm-{label}-{bucket}", source.partition_key()));
            new_split_codegen_unit(cx.tcx, &name, key)
        });
        place_split_root(cx, shard, items, item, data);
    }
    units.swap_remove(index);
    units.extend(shards.into_values().map(|mut shard| {
        shard.compute_size_estimate();
        shard
    }));
}

/// Follow a private chain of callers in this unit so a helper can still be
/// optimized with its caller. Bound the walk for cycles and deep chains.
/// Methods in an impl and instances over the same local type often change
/// together. Use that shared definition when choosing their shard.
fn split_owner<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    source: &CodegenUnit<'tcx>,
    mut item: MonoItem<'tcx>,
) -> Option<DefId> {
    for _ in 0..16 {
        let [user] = cx.usage_map.get_user_items(item) else { break };
        if !source.items().contains_key(user) || *user == item {
            break;
        }
        item = *user;
    }
    let MonoItem::Fn(instance) = item else { return None };
    if let InstanceKind::Item(id) = instance.def
        && id.is_local()
    {
        if let Some((parent, DefKind::Impl { .. })) = cx.tcx.assoc_parent(id) {
            return Some(parent);
        }
        return Some(id);
    }
    instance.args.iter().flat_map(|argument| argument.walk()).find_map(|argument| {
        let ty::GenericArgKind::Type(ty) = argument.kind() else { return None };
        let id = match *ty.kind() {
            ty::Adt(def, _) => def.did(),
            ty::FnDef(id, _)
            | ty::Closure(id, _)
            | ty::CoroutineClosure(id, _)
            | ty::Coroutine(id, _)
            | ty::CoroutineWitness(id, _) => id,
            _ => return None,
        };
        id.is_local().then_some(id)
    })
}

fn can_split_codegen_unit(cgu: &CodegenUnit<'_>) -> bool {
    !cgu.items().iter().any(|(item, data)| {
        matches!(item, MonoItem::GlobalAsm(_))
            || (!data.inlined
                && matches!(data.linkage, Linkage::Internal | Linkage::AvailableExternally))
    })
}

fn new_split_codegen_unit<'tcx>(
    tcx: TyCtxt<'tcx>,
    name: &str,
    partition_key: Symbol,
) -> CodegenUnit<'tcx> {
    let name = if tcx.sess.opts.unstable_opts.human_readable_cgu_names {
        Symbol::intern(&CodegenUnit::shorten_name(name))
    } else {
        Symbol::intern(&CodegenUnit::mangle_name(name))
    };
    let mut cgu = CodegenUnit::new(name);
    cgu.set_partition_key(partition_key);
    cgu.set_symbol_name(Symbol::intern(&rustc_symbol_mangling::mangle_cgu(
        tcx,
        LOCAL_CRATE,
        Either::Right(name.as_str()),
    )));
    cgu
}

/// Move a root and all private copies reachable without crossing another root.
fn place_split_root<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    cgu: &mut CodegenUnit<'tcx>,
    original: &FxIndexMap<MonoItem<'tcx>, MonoItemData>,
    item: MonoItem<'tcx>,
    data: MonoItemData,
) {
    cgu.items_mut().insert(item, data);
    place_inlined(cx, cgu, item, &|copy| original[&copy]);
}

/// Keep an unoptimized macro helper together unless we can isolate its
/// token-processing code. Shared libraries must import proc_macro directly to
/// opt into grouping with the default codegen unit count.
fn group_macro_helper(tcx: TyCtxt<'_>) -> bool {
    let sess = tcx.sess;
    let opts = &sess.opts;
    let explicit = matches!(sess.codegen_units(), CodegenUnits::User(2))
        && opts.debuginfo == DebugInfo::None
        && opts.unstable_opts.llvm_module_flag.iter().any(|(name, value, behavior)| {
            name == "ohm.proc-macro-helper" && *value == 1 && behavior == "max"
        });
    let shared = matches!(sess.codegen_units(), CodegenUnits::Default(n) if n > 1)
        && matches!(opts.debuginfo, DebugInfo::None | DebugInfo::LineTablesOnly)
        && opts.unstable_opts.ohm_shared_stages
        && opts.unstable_opts.public_api_hash
        && opts.unstable_opts.ohm_check_relink_inputs
        && sess.sanitizers().is_empty()
        && !opts.unstable_opts.debuginfo_for_profiling
        && opts.unstable_opts.llvm_module_flag.is_empty()
        && opts.cg.llvm_args.is_empty();
    (explicit || shared)
        && opts.incremental.is_none()
        && tcx.crate_types() == [CrateType::Rlib]
        && sess.target.arch == Arch::X86_64
        && sess.target.os == Os::Linux
        && opts.optimize == OptLevel::No
        && sess.lto() == Lto::No
        && !opts.cg.linker_plugin_lto.enabled()
        && !opts.cg.no_prepopulate_passes
        && opts.cg.passes.is_empty()
        && !opts.cg.profile_generate.enabled()
        && opts.cg.profile_use.is_none()
        && opts.cg.profile_sample_use.is_none()
        && !sess.instrument_coverage()
        && opts.unstable_opts.llvm_plugins.is_empty()
        && opts.unstable_opts.autodiff.is_empty()
        && opts.unstable_opts.codegen_backend.is_none()
        && (explicit
            || tcx.crates(()).iter().any(|&krate| {
                tcx.crate_name(krate) == sym::proc_macro
                    && tcx.extern_crate(krate).is_some_and(|e| e.is_direct())
            }))
}

/// Group functions that exchange tokens or text with their nearby callees. LLVM
/// still decides whether to optimize each CGU from its actual proc_macro imports.
/// This avoids running the more expensive pipeline on a whole syntax library.
fn split_macro_helper<'tcx>(cx: &PartitioningCx<'_, 'tcx>, cgus: &mut Vec<CodegenUnit<'tcx>>) {
    let [source] = cgus.as_slice() else { return };
    // For small helpers the extra unit limits inlining and duplicates private copies.
    if source.items().len() < 2048 || !can_split_codegen_unit(source) {
        return;
    }
    let tcx = cx.tcx;
    let Some(&proc_macro) = tcx.crates(()).iter().find(|&&n| tcx.crate_name(n) == sym::proc_macro)
    else {
        return;
    };

    let mut token_items = FxIndexSet::default();
    for &item in source.items().keys() {
        let MonoItem::Fn(instance) = item else { continue };
        let body = tcx.instance_mir(instance.def);
        // The first local is the return value, followed by the arguments.
        let exchanges_tokens = body.local_decls.iter().take(1 + body.arg_count).any(|decl| {
            let ty = instance.instantiate_mir_and_normalize_erasing_regions(
                tcx,
                ty::TypingEnv::fully_monomorphized(),
                ty::EarlyBinder::bind(tcx, decl.ty),
            );
            ty.walk().filter_map(|arg| arg.as_type()).any(|ty| match ty.kind() {
                ty::Str | ty::Char => true,
                ty::Slice(elem) => *elem == tcx.types.u8,
                ty::Adt(def, _) => {
                    def.did().krate == proc_macro || tcx.is_lang_item(def.did(), LangItem::String)
                }
                _ => false,
            })
        });
        if exchanges_tokens {
            token_items.insert(item);
        }
    }

    // Include short chains of wrappers without pulling in entire recursive parsers.
    let mut start = 0;
    for _ in 0..3 {
        let end = token_items.len();
        for i in start..end {
            let item = token_items[i];
            token_items.extend(cx.usage_map.used_items(item));
        }
        start = end;
    }

    // Non-incremental CGUs receive numeric names after merging.
    let mut tokens = CodegenUnit::new(source.name());
    let mut rest = CodegenUnit::new(source.name());
    for (&item, &data) in source.items().iter().filter(|(_, data)| !data.inlined) {
        let cgu = if token_items.contains(&item) { &mut tokens } else { &mut rest };
        place_split_root(cx, cgu, source.items(), item, data);
    }
    if tokens.items().is_empty() || rest.items().is_empty() {
        return;
    }
    tokens.compute_size_estimate();
    rest.compute_size_estimate();
    cgus[0] = rest;
    cgus.push(tokens);
}

/// Recognize nongeneric methods generated by a derive for a concrete local ADT.
fn derived_impl_owner<'tcx>(tcx: TyCtxt<'tcx>, item: MonoItem<'tcx>) -> Option<DefId> {
    let MonoItem::Fn(instance) = item else { return None };
    let InstanceKind::Item(method) = instance.def else { return None };
    if !method.is_local() || !instance.args.is_empty() {
        return None;
    }
    let (impl_id, DefKind::Impl { of_trait: true }) = tcx.assoc_parent(method)? else {
        return None;
    };
    if !tcx.is_automatically_derived(impl_id) {
        return None;
    }
    let self_ty = tcx.instantiate_and_normalize_erasing_regions(
        instance.args,
        ty::TypingEnv::fully_monomorphized(),
        tcx.type_of(impl_id),
    );
    let adt = self_ty.ty_adt_def()?;
    adt.did().is_local().then_some(adt.did())
}

/// Spend spare slots on sizeable derived impls for distinct types that share a module.
/// Rank the total root MIR size for each receiver across the crate, keeping at least
/// one root in the original CGU. A receiver keeps its name when other impls are added.
fn split_derived_impls<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    cgus: &mut Vec<CodegenUnit<'tcx>>,
    unsplit: usize,
    mut remaining: usize,
    split_limit: usize,
) {
    struct Group<'tcx> {
        source: usize,
        owner: DefId,
        size: usize,
        roots: Vec<MonoItem<'tcx>>,
    }

    let mut groups = Vec::new();
    let mut roots_remaining = vec![0; cgus.len()];
    let mut root_size = 0;
    for (source, cgu) in cgus.iter().enumerate() {
        let can_split = source < unsplit && can_split_codegen_unit(cgu);
        let mut owners = FxIndexMap::default();
        for (&item, data) in cgu.items().iter().filter(|(_, data)| !data.inlined) {
            roots_remaining[source] += 1;
            root_size += data.size_estimate;
            if can_split
                && data.linkage == Linkage::External
                && let Some(owner) = derived_impl_owner(cx.tcx, item)
            {
                let group = owners.entry(owner).or_insert_with(|| Group {
                    source,
                    owner,
                    size: 0,
                    roots: Vec::new(),
                });
                group.size += data.size_estimate;
                group.roots.push(item);
            }
        }
        if owners.len() > 1 {
            groups.extend(owners.into_values());
        }
    }

    let average = root_size.div_ceil(cgus.len() + remaining);
    groups.retain(|group| group.size >= average && group.size != 0);
    groups.sort_by_cached_key(|group| {
        (
            std::cmp::Reverse(group.size),
            group.source,
            cx.tcx.def_path(group.owner).to_string_no_crate_verbose(),
        )
    });
    let mut selected = FxIndexMap::<usize, Vec<_>>::default();
    for group in groups {
        if roots_remaining[group.source] <= group.roots.len() {
            continue;
        }
        let receiver_shards = selected.entry(group.source).or_default();
        if receiver_shards.len() + 1 >= split_limit {
            continue;
        }
        roots_remaining[group.source] -= group.roots.len();
        receiver_shards.push(group);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }

    for (source, groups) in selected {
        let previous = &mut cgus[source];
        let mut placements = FxIndexMap::default();
        let mut shards = Vec::with_capacity(groups.len());
        for (index, group) in groups.into_iter().enumerate() {
            let owner = cx.tcx.def_path_hash(group.owner).local_hash().as_u64();
            let name = format!("{}-ohm-derived-{owner:016x}", previous.name());
            let key = Symbol::intern(&format!(
                "{}-ohm-derived-{}",
                previous.partition_key(),
                cx.tcx.def_path(group.owner).to_string_no_crate_verbose(),
            ));
            shards.push(new_split_codegen_unit(cx.tcx, &name, key));
            placements.extend(group.roots.into_iter().map(|item| (item, index)));
        }
        let original = std::mem::take(previous.items_mut());
        for (&item, &data) in original.iter().filter(|(_, data)| !data.inlined) {
            let cgu = match placements.get(&item) {
                Some(&index) => &mut shards[index],
                None => &mut *previous,
            };
            place_split_root(cx, cgu, &original, item, data);
        }
        previous.compute_size_estimate();
        for cgu in &mut shards {
            cgu.compute_size_estimate();
        }
        cgus.extend(shards);
    }
}

// This function requires the CGUs to be sorted by name on input, and ensures
// they are sorted by name on return, for deterministic behaviour.
fn merge_codegen_units<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    codegen_units: &mut Vec<CodegenUnit<'tcx>>,
) {
    assert!(cx.tcx.sess.codegen_units().as_usize() >= 1);

    // A sorted order here ensures merging is deterministic.
    assert!(codegen_units.is_sorted_by(|a, b| a.name().as_str() <= b.name().as_str()));

    // This map keeps track of what got merged into what.
    let mut cgu_contents: UnordMap<Symbol, Vec<Symbol>> =
        codegen_units.iter().map(|cgu| (cgu.name(), vec![cgu.name()])).collect();

    // If N is the maximum number of CGUs, and the CGUs are sorted from largest
    // to smallest, we repeatedly find which CGU in codegen_units[N..] has the
    // greatest overlap of inlined items with codegen_units[N-1], merge that
    // CGU into codegen_units[N-1], then re-sort by size and repeat.
    //
    // We use inlined item overlap to guide this merging because it minimizes
    // duplication of inlined items, which makes LLVM be faster and generate
    // better and smaller machine code.
    //
    // Why merge into codegen_units[N-1]? We want CGUs to have similar sizes,
    // which means we don't want codegen_units[0..N] (the already big ones)
    // getting any bigger, if we can avoid it. When we have more than N CGUs
    // then at least one of the biggest N will have to grow. codegen_units[N-1]
    // is the smallest of those, and so has the most room to grow.
    let macro_helper = group_macro_helper(cx.tcx);
    let max_codegen_units = if macro_helper { 1 } else { cgu_budget(cx.tcx, cx.group_instances) };
    if cx.tcx.sess.opts.incremental.is_some()
        && cx.tcx.sess.opts.unstable_opts.ohm_stable_cgu_merging
        && codegen_units.len() > max_codegen_units
    {
        // Size-based merging can reshuffle every bucket when one function grows. Assign each
        // source-level module independently so edits cannot move unrelated modules between CGUs.
        let mut buckets: Vec<Option<CodegenUnit<'tcx>>> =
            std::iter::repeat_with(|| None).take(max_codegen_units).collect();

        codegen_units.sort_by(|a, b| a.partition_key().as_str().cmp(b.partition_key().as_str()));
        for mut source in std::mem::take(codegen_units) {
            let mut hasher = StableHasher::new();
            source.partition_key().as_str().hash(&mut hasher);
            let hash: Fingerprint = hasher.finish();
            let bucket = (hash.to_smaller_hash().as_u64() % max_codegen_units as u64) as usize;

            if let Some(destination) = &mut buckets[bucket] {
                destination.items_mut().append(source.items_mut());
                destination.compute_size_estimate();

                let mut consumed_names = cgu_contents.remove(&source.name()).unwrap();
                cgu_contents.get_mut(&destination.name()).unwrap().append(&mut consumed_names);
            } else {
                buckets[bucket] = Some(source);
            }
        }

        codegen_units.extend(buckets.into_iter().flatten());
    }

    let use_block_counts = cx.tcx.sess.opts.incremental.is_none()
        && max_codegen_units > 1
        && codegen_units.len() > max_codegen_units;
    if use_block_counts {
        // Use MIR blocks to balance backend work, including the cost of duplicated inline bodies.
        // These estimates are local to the main merge loop and are restored below.
        for cgu in codegen_units.iter_mut() {
            for (item, data) in cgu.items_mut() {
                data.size_estimate = match item {
                    MonoItem::Fn(instance) => cx.tcx.instance_mir(instance.def).basic_blocks.len(),
                    MonoItem::Static(_) | MonoItem::GlobalAsm(_) => 1,
                };
            }
            cgu.compute_size_estimate();
        }
    }

    while codegen_units.len() > max_codegen_units {
        // Sort small CGUs to the back.
        codegen_units.sort_by_key(|cgu| cmp::Reverse(cgu.size_estimate()));

        let cgu_dst = &codegen_units[max_codegen_units - 1];

        // Find the CGU that overlaps the most with `cgu_dst`. In the case of a
        // tie, favour the earlier (bigger) CGU.
        let mut max_overlap = 0;
        let mut max_overlap_i = max_codegen_units;
        for (i, cgu_src) in codegen_units.iter().enumerate().skip(max_codegen_units) {
            if cgu_src.size_estimate() <= max_overlap {
                // None of the remaining overlaps can exceed `max_overlap`, so
                // stop looking.
                break;
            }

            let overlap = compute_inlined_overlap(cgu_dst, cgu_src);
            if overlap > max_overlap {
                max_overlap = overlap;
                max_overlap_i = i;
            }
        }

        let mut cgu_src = codegen_units.swap_remove(max_overlap_i);
        let cgu_dst = &mut codegen_units[max_codegen_units - 1];

        // Move the items from `cgu_src` to `cgu_dst`. Some of them may be
        // duplicate inlined items, in which case the destination CGU is
        // unaffected. Recalculate size estimates afterwards.
        cgu_dst.items_mut().append(cgu_src.items_mut());
        cgu_dst.compute_size_estimate();

        // Record that `cgu_dst` now contains all the stuff that was in
        // `cgu_src` before.
        let mut consumed_cgu_names = cgu_contents.remove(&cgu_src.name()).unwrap();
        cgu_contents.get_mut(&cgu_dst.name()).unwrap().append(&mut consumed_cgu_names);
    }

    if use_block_counts {
        // Keep the minimum-size policy and later consumers in their original statement units.
        for cgu in codegen_units.iter_mut() {
            for (item, data) in cgu.items_mut() {
                data.size_estimate = item.size_estimate(cx.tcx);
            }
            cgu.compute_size_estimate();
        }
    }

    // Having multiple CGUs can drastically speed up compilation. But for
    // non-incremental builds, tiny CGUs slow down compilation *and* result in
    // worse generated code. So we don't allow CGUs smaller than this (unless
    // there is just one CGU, of course). Note that CGU sizes of 100,000+ are
    // common in larger programs, so this isn't all that large.
    const NON_INCR_MIN_CGU_SIZE: usize = 1800;

    // Repeatedly merge the two smallest codegen units as long as: it's a
    // non-incremental build, and the user didn't specify a CGU count, and
    // there are multiple CGUs, and some are below the minimum size.
    //
    // The "didn't specify a CGU count" condition is because when an explicit
    // count is requested we observe it as closely as possible. For example,
    // the `compiler_builtins` crate sets `codegen-units = 10000` and it's
    // critical they aren't merged. Also, some tests use explicit small values
    // and likewise won't work if small CGUs are merged.
    while cx.tcx.sess.opts.incremental.is_none()
        && matches!(cx.tcx.sess.codegen_units(), CodegenUnits::Default(_))
        && codegen_units.len() > 1
        && codegen_units.iter().any(|cgu| cgu.size_estimate() < NON_INCR_MIN_CGU_SIZE)
    {
        // Sort small cgus to the back.
        codegen_units.sort_by_key(|cgu| cmp::Reverse(cgu.size_estimate()));

        let mut smallest = codegen_units.pop().unwrap();
        let second_smallest = codegen_units.last_mut().unwrap();

        // Move the items from `smallest` to `second_smallest`. Some of them
        // may be duplicate inlined items, in which case the destination CGU is
        // unaffected. Recalculate size estimates afterwards.
        second_smallest.items_mut().append(smallest.items_mut());
        second_smallest.compute_size_estimate();

        // Don't update `cgu_contents`, that's only for incremental builds.
    }

    if macro_helper {
        split_macro_helper(cx, codegen_units);
    }
    let cgu_name_builder = &mut CodegenUnitNameBuilder::new(cx.tcx);

    // Rename the newly merged CGUs.
    if cx.tcx.sess.opts.incremental.is_some() {
        // If we are doing incremental compilation, we want CGU names to
        // reflect the path of the source level module they correspond to.
        // For CGUs that contain the code of multiple modules because of the
        // merging done above, we use a concatenation of the names of all
        // contained CGUs.
        let new_cgu_names = UnordMap::from(
            cgu_contents
                .items()
                // This `filter` makes sure we only update the name of CGUs that
                // were actually modified by merging.
                .filter(|(_, cgu_contents)| cgu_contents.len() > 1)
                .map(|(current_cgu_name, cgu_contents)| {
                    let mut cgu_contents: Vec<&str> =
                        cgu_contents.iter().map(|s| s.as_str()).collect();

                    // Sort the names, so things are deterministic and easy to
                    // predict. We are sorting primitive `&str`s here so we can
                    // use unstable sort.
                    cgu_contents.sort_unstable();

                    (*current_cgu_name, cgu_contents.join("--"))
                }),
        );

        for cgu in codegen_units.iter_mut() {
            if let Some(new_cgu_name) = new_cgu_names.get(&cgu.name()) {
                let new_cgu_name = if cx.tcx.sess.opts.unstable_opts.human_readable_cgu_names {
                    Symbol::intern(&CodegenUnit::shorten_name(new_cgu_name))
                } else {
                    // If we don't require CGU names to be human-readable,
                    // we use a fixed length hash of the composite CGU name
                    // instead.
                    Symbol::intern(&CodegenUnit::mangle_name(new_cgu_name))
                };
                cgu.set_name(new_cgu_name);
            }

            // Assign symbol name to each CGU units.
            cgu.set_symbol_name(Symbol::intern(&rustc_symbol_mangling::mangle_cgu(
                cx.tcx,
                LOCAL_CRATE,
                Either::Right(cgu.name().as_str()),
            )));
        }

        // A sorted order here ensures what follows can be deterministic.
        codegen_units.sort_by(|a, b| a.name().as_str().cmp(b.name().as_str()));
    } else {
        // When compiling non-incrementally, we rename the CGUS so they have
        // identical names except for the numeric suffix, something like
        // `regex.f10ba03eb5ec7975-cgu.N`, where `N` varies.
        //
        // It is useful for debugging and profiling purposes if the resulting
        // CGUs are sorted by name *and* reverse sorted by size. (CGU 0 is the
        // biggest, CGU 1 is the second biggest, etc.)
        //
        // So first we reverse sort by size. Then we generate the names with
        // zero-padded suffixes, which means they are automatically sorted by
        // names. The numeric suffix width depends on the number of CGUs, which
        // is always greater than zero:
        // - [1,9]     CGUs: `0`, `1`, `2`, ...
        // - [10,99]   CGUs: `00`, `01`, `02`, ...
        // - [100,999] CGUs: `000`, `001`, `002`, ...
        // - etc.
        //
        // If we didn't zero-pad the sorted-by-name order would be `XYZ-cgu.0`,
        // `XYZ-cgu.1`, `XYZ-cgu.10`, `XYZ-cgu.11`, ..., `XYZ-cgu.2`, etc.
        codegen_units.sort_by_key(|cgu| cmp::Reverse(cgu.size_estimate()));
        let num_digits = codegen_units.len().ilog10() as usize + 1;
        for (index, cgu) in codegen_units.iter_mut().enumerate() {
            // Note: `WorkItem::short_description` depends on this name ending
            // with `-cgu.` followed by a numeric suffix. Please keep it in
            // sync with this code.
            let suffix = format!("{index:0num_digits$}");
            let numbered_codegen_unit_name =
                cgu_name_builder.build_cgu_name_no_mangle(LOCAL_CRATE, &["cgu"], Some(suffix));
            cgu.set_name(numbered_codegen_unit_name);

            cgu.set_symbol_name(Symbol::intern(&rustc_symbol_mangling::mangle_cgu(
                cx.tcx,
                LOCAL_CRATE,
                Either::Left(index.try_into().unwrap()),
            )));
        }
    }
}

/// Compute the combined size of all inlined items that appear in both `cgu1`
/// and `cgu2`.
fn compute_inlined_overlap<'tcx>(cgu1: &CodegenUnit<'tcx>, cgu2: &CodegenUnit<'tcx>) -> usize {
    // Either order works. We pick the one that involves iterating over fewer
    // items.
    let (src_cgu, dst_cgu) =
        if cgu1.items().len() <= cgu2.items().len() { (cgu1, cgu2) } else { (cgu2, cgu1) };

    let mut overlap = 0;
    for (item, data) in src_cgu.items().iter() {
        if data.inlined && dst_cgu.items().contains_key(item) {
            overlap += data.size_estimate;
        }
    }
    overlap
}

fn internalize_symbols<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    codegen_units: &mut [CodegenUnit<'tcx>],
    internalization_candidates: UnordSet<MonoItem<'tcx>>,
) {
    /// For symbol internalization, we need to know whether a symbol/mono-item
    /// is used from outside the codegen unit it is defined in. This type is
    /// used to keep track of that.
    #[derive(Clone, PartialEq, Eq, Debug)]
    enum MonoItemPlacement {
        SingleCgu(Symbol),
        MultipleCgus,
    }

    let mut mono_item_placements = UnordMap::default();
    let single_codegen_unit = codegen_units.len() == 1;

    if !single_codegen_unit {
        for cgu in codegen_units.iter() {
            for item in cgu.items().keys() {
                // If there is more than one codegen unit, we need to keep track
                // in which codegen units each monomorphization is placed.
                match mono_item_placements.entry(*item) {
                    Entry::Occupied(e) => {
                        let placement = e.into_mut();
                        debug_assert!(match *placement {
                            MonoItemPlacement::SingleCgu(cgu_name) => cgu_name != cgu.name(),
                            MonoItemPlacement::MultipleCgus => true,
                        });
                        *placement = MonoItemPlacement::MultipleCgus;
                    }
                    Entry::Vacant(e) => {
                        e.insert(MonoItemPlacement::SingleCgu(cgu.name()));
                    }
                }
            }
        }
    }

    // For each internalization candidates in each codegen unit, check if it is
    // used from outside its defining codegen unit.
    for cgu in codegen_units {
        let home_cgu = MonoItemPlacement::SingleCgu(cgu.name());

        for (item, data) in cgu.items_mut() {
            if !internalization_candidates.contains(item) {
                // This item is no candidate for internalizing, so skip it.
                continue;
            }

            if !single_codegen_unit {
                debug_assert_eq!(mono_item_placements[item], home_cgu);

                if cx
                    .usage_map
                    .get_user_items(*item)
                    .iter()
                    .filter_map(|user_item| {
                        // Some user mono items might not have been
                        // instantiated. We can safely ignore those.
                        mono_item_placements.get(user_item)
                    })
                    .any(|placement| *placement != home_cgu)
                {
                    // Found a user from another CGU, so skip to the next item
                    // without marking this one as internal.
                    continue;
                }
            }

            // When LTO inlines the caller of a naked function, it will attempt but fail to make the
            // naked function symbol visible. To ensure that LTO works correctly, do not default
            // naked functions to internal linkage and default visibility.
            if let MonoItem::Fn(instance) = item {
                let flags = cx.tcx.codegen_instance_attrs(instance.def).flags;
                if flags.contains(CodegenFnAttrFlags::NAKED) {
                    continue;
                }
            }

            // If we got here, we did not find any uses from other CGUs, so
            // it's fine to make this monomorphization internal.
            data.linkage = Linkage::Internal;
            data.visibility = Visibility::Default;
        }
    }
}

fn mark_code_coverage_dead_code_cgu<'tcx>(codegen_units: &mut [CodegenUnit<'tcx>]) {
    assert!(!codegen_units.is_empty());

    // Find the smallest CGU that has exported symbols and put the dead
    // function stubs in that CGU. We look for exported symbols to increase
    // the likelihood the linker won't throw away the dead functions.
    // FIXME(#92165): In order to truly resolve this, we need to make sure
    // the object file (CGU) containing the dead function stubs is included
    // in the final binary. This will probably require forcing these
    // function symbols to be included via `-u` or `/include` linker args.
    let dead_code_cgu = codegen_units
        .iter_mut()
        .filter(|cgu| cgu.items().iter().any(|(_, data)| data.linkage == Linkage::External))
        .min_by_key(|cgu| cgu.size_estimate());

    // If there are no CGUs that have externally linked items, then we just
    // pick the first CGU as a fallback.
    let dead_code_cgu = if let Some(cgu) = dead_code_cgu { cgu } else { &mut codegen_units[0] };

    dead_code_cgu.make_code_coverage_dead_code_cgu();
}

/// Find a locally defined callable, including one nested in a generic argument.
fn local_callable_in_args(instance: ty::Instance<'_>) -> Option<DefId> {
    instance.args.iter().flat_map(|argument| argument.walk()).find_map(|argument| {
        let ty::GenericArgKind::Type(ty) = argument.kind() else {
            return None;
        };
        let local_def_id = match *ty.kind() {
            ty::FnDef(def_id, _)
            | ty::Closure(def_id, _)
            | ty::CoroutineClosure(def_id, _)
            | ty::Coroutine(def_id, _)
            | ty::CoroutineWitness(def_id, _) => def_id,
            _ => return None,
        };
        local_def_id.is_local().then_some(local_def_id)
    })
}

/// The local body that can change this instance's code or layout. For example,
/// dropping a task containing a future depends on the future's definition.
fn local_codegen_owner(mono_item: MonoItem<'_>) -> Option<DefId> {
    let MonoItem::Fn(instance) = mono_item else { return None };
    if let InstanceKind::Item(def_id) = instance.def
        && def_id.is_local()
    {
        return Some(def_id);
    }
    local_callable_in_args(instance)
}

/// Select the module for an item in an unoptimized caller-local build.
fn caller_local_def_id<'tcx>(cx: &PartitioningCx<'_, 'tcx>, item: MonoItem<'tcx>) -> Option<DefId> {
    if let Some(def_id) = local_codegen_owner(item) {
        return Some(def_id);
    }

    // A binary can instantiate a large tree of library functions under one local
    // caller. Keep instances without a local body in their ordinary modules, so
    // editing one library function can reuse the objects containing its callers.
    if cx.tcx.crate_types() == [CrateType::Executable] {
        return characteristic_def_id_of_mono_item(cx, item);
    }

    // A body edit can add or remove a chain of upstream instantiations.
    // Group these by their sole user, bounding the walk in case of a cycle.
    let mut owner = item;
    for _ in 0..16 {
        if !owner.is_generic_fn() {
            break;
        }
        let [user] = cx.usage_map.get_user_items(owner) else { break };
        owner = *user;
    }
    if owner != item
        && let Some(def_id) = local_codegen_owner(owner)
    {
        return Some(def_id);
    }
    characteristic_def_id_of_mono_item(cx, owner)
}

fn characteristic_def_id_of_mono_item<'tcx>(
    cx: &PartitioningCx<'_, 'tcx>,
    mono_item: MonoItem<'tcx>,
) -> Option<DefId> {
    let tcx = cx.tcx;
    match mono_item {
        MonoItem::Fn(instance) => {
            let def_id = match instance.def {
                ty::InstanceKind::Item(def) => def,
                ty::InstanceKind::Intrinsic(..)
                | ty::InstanceKind::LlvmIntrinsic(..)
                | ty::InstanceKind::Virtual(..)
                | ty::InstanceKind::Shim(ty::ShimKind::VTable(..))
                | ty::InstanceKind::Shim(ty::ShimKind::Reify(..))
                | ty::InstanceKind::Shim(ty::ShimKind::FnPtr(..))
                | ty::InstanceKind::Shim(ty::ShimKind::ClosureOnce { .. })
                | ty::InstanceKind::Shim(ty::ShimKind::ConstructCoroutineInClosure { .. })
                | ty::InstanceKind::Shim(ty::ShimKind::DropGlue(..))
                | ty::InstanceKind::Shim(ty::ShimKind::Clone(..))
                | ty::InstanceKind::Shim(ty::ShimKind::ThreadLocal(..))
                | ty::InstanceKind::Shim(ty::ShimKind::FnPtrAsPtr(..))
                | ty::InstanceKind::Shim(ty::ShimKind::FnPtrFromPtr(..))
                | ty::InstanceKind::Shim(ty::ShimKind::FutureDropPoll(..))
                | ty::InstanceKind::Shim(ty::ShimKind::AsyncDropGlue(..))
                | ty::InstanceKind::Shim(ty::ShimKind::AsyncDropGlueCtor(..)) => return None,
            };

            let assoc_parent = tcx.assoc_parent(def_id);
            if let Some((impl_def_id, DefKind::Impl { of_trait: true })) = assoc_parent
                && tcx.sess.opts.incremental.is_some()
                && tcx.is_lang_item(tcx.impl_trait_id(impl_def_id), LangItem::Drop)
            {
                // Put `Drop::drop` into the same cgu as `drop_glue`, since drop glue is its only
                // caller. This also applies to upstream generic destructors with local arguments.
                return None;
            }

            if tcx.sess.opts.unstable_opts.ohm_caller_local_cgus
                && tcx.sess.opts.incremental.is_some()
                && !def_id.is_local()
                && mono_item.is_generic_fn()
                && let Some(local_def_id) = local_callable_in_args(instance)
            {
                // Specializations containing a local callable change with that callable, not
                // with unrelated instantiations from the upstream generic's defining module.
                return Some(local_def_id);
            }

            // Instances parameterized directly by a local type often change
            // with that type. Give them the same module as its definition.
            if cx.group_instances
                && !def_id.is_local()
                && mono_item.is_generic_fn()
                && let Some(owner) = instance.args.types().find_map(|t| {
                    let ty::Adt(def, _) = t.kind() else { return None };
                    def.did().is_local().then_some(def.did())
                })
            {
                return Some(owner);
            }

            // If this is a method, we want to put it into the same module as
            // its self-type. If the self-type does not provide a characteristic
            // DefId, we use the location of the impl after all.

            if let Some((_, DefKind::Trait)) = assoc_parent {
                let self_ty = instance.args.type_at(0);
                // This is a default implementation of a trait method.
                return characteristic_def_id_of_type(self_ty).or(Some(def_id));
            }

            if let Some((impl_def_id, DefKind::Impl { .. })) = assoc_parent {
                // This is a method within an impl, find out what the self-type is:
                let impl_self_ty = tcx.instantiate_and_normalize_erasing_regions(
                    instance.args,
                    ty::TypingEnv::fully_monomorphized(),
                    tcx.type_of(impl_def_id),
                );
                if let Some(def_id) = characteristic_def_id_of_type(impl_self_ty) {
                    return Some(def_id);
                }
            }

            Some(def_id)
        }
        MonoItem::Static(def_id) => Some(def_id),
        MonoItem::GlobalAsm(item_id) => Some(item_id.owner_id.to_def_id()),
    }
}

fn compute_codegen_unit_name(
    tcx: TyCtxt<'_>,
    name_builder: &mut CodegenUnitNameBuilder<'_>,
    def_id: DefId,
    volatile: bool,
    cache: &mut CguNameCache,
) -> (Symbol, Symbol) {
    // Find the innermost module that is not nested within a function.
    let mut current_def_id = def_id;
    let mut cgu_def_id = None;
    // Walk backwards from the item we want to find the module for.
    loop {
        if current_def_id.is_crate_root() {
            if cgu_def_id.is_none() {
                // If we have not found a module yet, take the crate root.
                cgu_def_id = Some(def_id.krate.as_def_id());
            }
            break;
        } else if tcx.def_kind(current_def_id) == DefKind::Mod {
            if cgu_def_id.is_none() {
                cgu_def_id = Some(current_def_id);
            }
        } else {
            // If we encounter something that is not a module, throw away
            // any module that we've found so far because we now know that
            // it is nested within something else.
            cgu_def_id = None;
        }

        current_def_id = tcx.parent(current_def_id);
    }

    let cgu_def_id = cgu_def_id.unwrap();

    *cache.entry((cgu_def_id, volatile)).or_insert_with(|| {
        let def_path = tcx.def_path(cgu_def_id);

        let components = def_path.data.iter().map(|part| match part.data.name() {
            DefPathDataName::Named(name) => name,
            DefPathDataName::Anon { .. } => unreachable!(),
        });

        let volatile_suffix = volatile.then_some("volatile");

        let name = name_builder.build_cgu_name(def_path.krate, components.clone(), volatile_suffix);
        let mut partition_key = tcx.crate_name(def_path.krate).to_string();
        for component in components {
            write!(partition_key, "-{component}").unwrap();
        }
        if volatile {
            partition_key.push_str(".volatile");
        }
        (name, Symbol::intern(&partition_key))
    })
}

// Anything we can't find a proper codegen unit for goes into this.
fn fallback_cgu_name(
    tcx: TyCtxt<'_>,
    name_builder: &mut CodegenUnitNameBuilder<'_>,
) -> (Symbol, Symbol) {
    (
        name_builder.build_cgu_name(LOCAL_CRATE, &["fallback"], Some("cgu")),
        Symbol::intern(&format!("{}-fallback.cgu", tcx.crate_name(LOCAL_CRATE))),
    )
}

fn mono_item_linkage_and_visibility<'tcx>(
    tcx: TyCtxt<'tcx>,
    mono_item: &MonoItem<'tcx>,
    can_be_internalized: &mut bool,
    requires_ordinary_placement: &mut bool,
    can_export_generics: bool,
    always_export_generics: bool,
) -> (Linkage, Visibility) {
    if let Some(explicit_linkage) = mono_item.explicit_linkage(tcx) {
        *requires_ordinary_placement = true;
        return (explicit_linkage, Visibility::Default);
    }
    let vis = mono_item_visibility(
        tcx,
        mono_item,
        can_be_internalized,
        can_export_generics,
        always_export_generics,
    );
    (Linkage::External, vis)
}

type CguNameCache = UnordMap<(DefId, bool), (Symbol, Symbol)>;

fn static_visibility<'tcx>(
    tcx: TyCtxt<'tcx>,
    can_be_internalized: &mut bool,
    def_id: DefId,
) -> Visibility {
    if tcx.is_reachable_non_generic(def_id) {
        *can_be_internalized = false;
        default_visibility(tcx, def_id, false)
    } else {
        if tcx.def_kind(def_id).has_codegen_attrs() {
            // Prevent EII and `rustc_std_internal_symbol` statics being internalized.
            let attrs = tcx.codegen_fn_attrs(def_id);
            if attrs.flags.intersects(
                CodegenFnAttrFlags::RUSTC_STD_INTERNAL_SYMBOL
                    | CodegenFnAttrFlags::EXTERNALLY_IMPLEMENTABLE_ITEM,
            ) {
                *can_be_internalized = false;
            }
        }

        Visibility::Hidden
    }
}

fn mono_item_visibility<'tcx>(
    tcx: TyCtxt<'tcx>,
    mono_item: &MonoItem<'tcx>,
    can_be_internalized: &mut bool,
    can_export_generics: bool,
    always_export_generics: bool,
) -> Visibility {
    let instance = match mono_item {
        // This is pretty complicated; see below.
        MonoItem::Fn(instance) => instance,

        // Misc handling for generics and such, but otherwise:
        MonoItem::Static(def_id) => return static_visibility(tcx, can_be_internalized, *def_id),
        MonoItem::GlobalAsm(item_id) => {
            return static_visibility(tcx, can_be_internalized, item_id.owner_id.to_def_id());
        }
    };

    let def_id = match instance.def {
        InstanceKind::Item(def_id)
        | InstanceKind::Shim(ShimKind::DropGlue(def_id, Some(_)))
        | InstanceKind::Shim(ShimKind::FutureDropPoll(def_id, _, _))
        | InstanceKind::Shim(ShimKind::AsyncDropGlue(def_id, _))
        | InstanceKind::Shim(ShimKind::AsyncDropGlueCtor(def_id, _)) => def_id,

        // We match the visibility of statics here
        InstanceKind::Shim(ShimKind::ThreadLocal(def_id)) => {
            return static_visibility(tcx, can_be_internalized, def_id);
        }

        // These are all compiler glue and such, never exported, always hidden.
        InstanceKind::Shim(ShimKind::VTable(..))
        | InstanceKind::Shim(ShimKind::Reify(..))
        | InstanceKind::Shim(ShimKind::FnPtr(..))
        | InstanceKind::Virtual(..)
        | InstanceKind::Intrinsic(..)
        | InstanceKind::LlvmIntrinsic(..)
        | InstanceKind::Shim(ShimKind::ClosureOnce { .. })
        | InstanceKind::Shim(ShimKind::ConstructCoroutineInClosure { .. })
        | InstanceKind::Shim(ShimKind::DropGlue(..))
        | InstanceKind::Shim(ShimKind::Clone(..))
        | InstanceKind::Shim(ShimKind::FnPtrAsPtr(..))
        | InstanceKind::Shim(ShimKind::FnPtrFromPtr(..)) => return Visibility::Hidden,
    };

    let attrs = tcx.codegen_fn_attrs(def_id);
    if attrs.flags.intersects(CodegenFnAttrFlags::OFFLOAD_KERNEL) {
        *can_be_internalized = false;
        return default_visibility(
            tcx,
            def_id,
            instance.args.non_erasable_generics().next().is_some(),
        );
    }

    // Both the `start_fn` lang item and `main` itself should not be exported,
    // so we give them with `Hidden` visibility but these symbols are
    // only referenced from the actual `main` symbol which we unfortunately
    // don't know anything about during partitioning/collection. As a result we
    // forcibly keep this symbol out of the `internalization_candidates` set.
    //
    // FIXME: eventually we don't want to always force this symbol to have
    //        hidden visibility, it should indeed be a candidate for
    //        internalization, but we have to understand that it's referenced
    //        from the `main` symbol we'll generate later.
    //
    //        This may be fixable with a new `InstanceKind` perhaps? Unsure!
    if tcx.is_entrypoint(def_id) {
        *can_be_internalized = false;
        return Visibility::Hidden;
    }

    let is_generic = instance.args.non_erasable_generics().next().is_some();

    // Upstream `DefId` instances get different handling than local ones.
    let Some(def_id) = def_id.as_local() else {
        return if is_generic
            && (always_export_generics
                || (can_export_generics
                    && tcx.codegen_fn_attrs(def_id).inline == InlineAttr::Never))
        {
            // If it is an upstream monomorphization and we export generics, we must make
            // it available to downstream crates.
            *can_be_internalized = false;
            default_visibility(tcx, def_id, true)
        } else {
            Visibility::Hidden
        };
    };

    if is_generic {
        if always_export_generics
            || (can_export_generics && tcx.codegen_fn_attrs(def_id).inline == InlineAttr::Never)
        {
            if tcx.is_unreachable_local_definition(def_id) {
                // This instance cannot be used from another crate.
                Visibility::Hidden
            } else {
                // This instance might be useful in a downstream crate.
                *can_be_internalized = false;
                default_visibility(tcx, def_id.to_def_id(), true)
            }
        } else {
            // We are not exporting generics or the definition is not reachable
            // for downstream crates, we can internalize its instantiations.
            Visibility::Hidden
        }
    } else {
        // If this isn't a generic function then we mark this a `Default` if
        // this is a reachable item, meaning that it's a symbol other crates may
        // use when they link to us.
        if tcx.is_reachable_non_generic(def_id.to_def_id()) {
            *can_be_internalized = false;
            debug_assert!(!is_generic);
            return default_visibility(tcx, def_id.to_def_id(), false);
        }

        // If this isn't reachable then we're gonna tag this with `Hidden`
        // visibility. In some situations though we'll want to prevent this
        // symbol from being internalized.
        //
        // There's three categories of items here:
        //
        // * First is weak lang items. These are basically mechanisms for
        //   libcore to forward-reference symbols defined later in crates like
        //   the standard library or `#[panic_handler]` definitions. The
        //   definition of these weak lang items needs to be referenceable by
        //   libcore, so we're no longer a candidate for internalization.
        //   Removal of these functions can't be done by LLVM but rather must be
        //   done by the linker as it's a non-local decision.
        //
        // * Second is "std internal symbols". Currently this is primarily used
        //   for allocator symbols. Allocators are a little weird in their
        //   implementation, but the idea is that the compiler, at the last
        //   minute, defines an allocator with an injected object file. The
        //   `alloc` crate references these symbols (`__rust_alloc`) and the
        //   definition doesn't get hooked up until a linked crate artifact is
        //   generated.
        //
        //   The symbols synthesized by the compiler (`__rust_alloc`) are thin
        //   veneers around the actual implementation, some other symbol which
        //   implements the same ABI. These symbols (things like `__rg_alloc`,
        //   `__rdl_alloc`, `__rde_alloc`, etc), are all tagged with "std
        //   internal symbols".
        //
        //   The std-internal symbols here **should not show up in a dll as an
        //   exported interface**, so they return `false` from
        //   `is_reachable_non_generic` above and we'll give them `Hidden`
        //   visibility below. Like the weak lang items, though, we can't let
        //   LLVM internalize them as this decision is left up to the linker to
        //   omit them, so prevent them from being internalized.
        //
        // * Externally implementable items. They work (in this case) pretty much the same as
        //   RUSTC_STD_INTERNAL_SYMBOL in that their implementation is also chosen later in
        //   the compilation process and we can't let them be internalized and they can't
        //   show up as an external interface.
        let attrs = tcx.codegen_fn_attrs(def_id);
        if attrs.flags.intersects(
            CodegenFnAttrFlags::RUSTC_STD_INTERNAL_SYMBOL
                | CodegenFnAttrFlags::EXTERNALLY_IMPLEMENTABLE_ITEM,
        ) {
            *can_be_internalized = false;
        }

        Visibility::Hidden
    }
}

fn default_visibility(tcx: TyCtxt<'_>, id: DefId, is_generic: bool) -> Visibility {
    // Fast-path to avoid expensive query call below
    if tcx.sess.default_visibility() == SymbolVisibility::Interposable {
        return Visibility::Default;
    }

    let export_level = if is_generic {
        // Generic functions never have export-level C.
        SymbolExportLevel::Rust
    } else {
        if tcx.sess.opts.unstable_opts.public_api_hash {
            if tcx.is_reachable_non_generic_with_export_level_c(id) {
                SymbolExportLevel::C
            } else {
                SymbolExportLevel::Rust
            }
        } else {
            match tcx.reachable_non_generics(id.krate).get(&id) {
                Some(SymbolExportInfo { level: SymbolExportLevel::C, .. }) => SymbolExportLevel::C,
                _ => SymbolExportLevel::Rust,
            }
        }
    };

    match export_level {
        // C-export level items remain at `Default` to allow C code to
        // access and interpose them.
        SymbolExportLevel::C => Visibility::Default,

        // For all other symbols, `default_visibility` determines which visibility to use.
        SymbolExportLevel::Rust => tcx.sess.default_visibility().into(),
    }
}

fn debug_dump<'a, 'tcx: 'a>(tcx: TyCtxt<'tcx>, label: &str, cgus: &[CodegenUnit<'tcx>]) {
    let dump = move || {
        use std::fmt::Write;

        let mut num_cgus = 0;
        let mut all_cgu_sizes = Vec::new();

        // Note: every unique root item is placed exactly once, so the number
        // of unique root items always equals the number of placed root items.
        //
        // Also, unreached inlined items won't be counted here. This is fine.

        let mut inlined_items = UnordSet::default();

        let mut root_items = 0;
        let mut unique_inlined_items = 0;
        let mut placed_inlined_items = 0;

        let mut root_size = 0;
        let mut unique_inlined_size = 0;
        let mut placed_inlined_size = 0;

        for cgu in cgus.iter() {
            num_cgus += 1;
            all_cgu_sizes.push(cgu.size_estimate());

            for (item, data) in cgu.items() {
                if !data.inlined {
                    root_items += 1;
                    root_size += data.size_estimate;
                } else {
                    if inlined_items.insert(item) {
                        unique_inlined_items += 1;
                        unique_inlined_size += data.size_estimate;
                    }
                    placed_inlined_items += 1;
                    placed_inlined_size += data.size_estimate;
                }
            }
        }

        all_cgu_sizes.sort_unstable_by_key(|&n| cmp::Reverse(n));

        let unique_items = root_items + unique_inlined_items;
        let placed_items = root_items + placed_inlined_items;
        let items_ratio = placed_items as f64 / unique_items as f64;

        let unique_size = root_size + unique_inlined_size;
        let placed_size = root_size + placed_inlined_size;
        let size_ratio = placed_size as f64 / unique_size as f64;

        let mean_cgu_size = placed_size as f64 / num_cgus as f64;

        assert_eq!(placed_size, all_cgu_sizes.iter().sum::<usize>());

        let s = &mut String::new();
        let _ = writeln!(s, "{label}");
        let _ = writeln!(
            s,
            "- unique items: {unique_items} ({root_items} root + {unique_inlined_items} inlined), \
               unique size: {unique_size} ({root_size} root + {unique_inlined_size} inlined)\n\
             - placed items: {placed_items} ({root_items} root + {placed_inlined_items} inlined), \
               placed size: {placed_size} ({root_size} root + {placed_inlined_size} inlined)\n\
             - placed/unique items ratio: {items_ratio:.2}, \
               placed/unique size ratio: {size_ratio:.2}\n\
             - CGUs: {num_cgus}, mean size: {mean_cgu_size:.1}, sizes: {}",
            list(&all_cgu_sizes),
        );
        let _ = writeln!(s);

        for (i, cgu) in cgus.iter().enumerate() {
            let name = cgu.name();
            let size = cgu.size_estimate();
            let num_items = cgu.items().len();
            let mean_size = size as f64 / num_items as f64;

            let mut placed_item_sizes: Vec<_> =
                cgu.items().values().map(|data| data.size_estimate).collect();
            placed_item_sizes.sort_unstable_by_key(|&n| cmp::Reverse(n));
            let sizes = list(&placed_item_sizes);

            let _ = writeln!(s, "- CGU[{i}]");
            let _ = writeln!(s, "  - {name}, size: {size}");
            let _ =
                writeln!(s, "  - items: {num_items}, mean size: {mean_size:.1}, sizes: {sizes}",);

            for (item, data) in cgu.items_in_deterministic_order(tcx) {
                let linkage = data.linkage;
                let symbol_name = item.symbol_name(tcx).name;
                let symbol_hash_start = symbol_name.rfind('h');
                let symbol_hash = symbol_hash_start.map_or("<no hash>", |i| &symbol_name[i..]);
                let kind = if !data.inlined { "root" } else { "inlined" };
                let size = data.size_estimate;
                let _ = with_no_trimmed_paths!(writeln!(
                    s,
                    "  - {item} [{linkage:?}] [{symbol_hash}] ({kind}, size: {size})"
                ));
            }

            let _ = writeln!(s);
        }

        return std::mem::take(s);

        // Converts a slice to a string, capturing repetitions to save space.
        // E.g. `[4, 4, 4, 3, 2, 1, 1, 1, 1, 1]` -> "[4 (x3), 3, 2, 1 (x5)]".
        fn list(ns: &[usize]) -> String {
            let mut v = Vec::new();
            if ns.is_empty() {
                return "[]".to_string();
            }

            let mut elem = |curr, curr_count| {
                if curr_count == 1 {
                    v.push(format!("{curr}"));
                } else {
                    v.push(format!("{curr} (x{curr_count})"));
                }
            };

            let mut curr = ns[0];
            let mut curr_count = 1;

            for &n in &ns[1..] {
                if n != curr {
                    elem(curr, curr_count);
                    curr = n;
                    curr_count = 1;
                } else {
                    curr_count += 1;
                }
            }
            elem(curr, curr_count);

            format!("[{}]", v.join(", "))
        }
    };

    debug!("{}", dump());
}

#[inline(never)] // give this a place in the profiler
fn assert_symbols_are_distinct<'tcx>(tcx: TyCtxt<'tcx>, mono_items: &[MonoItem<'tcx>]) {
    let _prof_timer = tcx.prof.generic_activity("assert_symbols_are_distinct");

    let mut seen = UnordSet::with_capacity(mono_items.len());
    if mono_items.iter().all(|item| seen.insert(item.symbol_name(tcx))) {
        return;
    }

    // Pick the same conflict and diagnostic spans regardless of traversal order.
    let mut symbols: Vec<_> = mono_items.iter().map(|item| (item, item.symbol_name(tcx))).collect();
    symbols.sort_by_key(|sym| sym.1);

    for &[(mono_item1, ref sym1), (mono_item2, ref sym2)] in symbols.array_windows() {
        if sym1 == sym2 {
            let span1 = mono_item1.local_span(tcx);
            let span2 = mono_item2.local_span(tcx);

            // Deterministically select one of the spans for error reporting
            let span = match (span1, span2) {
                (Some(span1), Some(span2)) => {
                    Some(if span1.lo().0 > span2.lo().0 { span1 } else { span2 })
                }
                (span1, span2) => span1.or(span2),
            };

            tcx.dcx().emit_fatal(SymbolAlreadyDefined { span, symbol: sym1.to_string() });
        }
    }
}

fn collect_and_partition_mono_items(tcx: TyCtxt<'_>, (): ()) -> MonoItemPartitions<'_> {
    let (items, usage_map) = collector::collect_crate_mono_items(tcx);
    // Perform checks that need to operate on the entire mono item graph
    target_specific_checks(tcx, &items, &usage_map);

    // If there was an error during collection (e.g. from one of the constants we evaluated),
    // then we stop here. This way codegen does not have to worry about failing constants.
    // (codegen relies on this and ICEs will happen if this is violated.)
    tcx.dcx().abort_if_errors();

    let (codegen_units, _) = tcx.sess.time("partition_and_assert_distinct_symbols", || {
        par_join(
            || {
                let mut codegen_units = partition(tcx, items.iter().copied(), &usage_map);
                codegen_units[0].make_primary();
                &*tcx.arena.alloc_from_iter(codegen_units)
            },
            || assert_symbols_are_distinct(tcx, &items),
        )
    });

    let mono_items: DefIdSet = items
        .iter()
        .filter_map(|mono_item| match *mono_item {
            MonoItem::Fn(ref instance) => Some(instance.def_id()),
            MonoItem::Static(def_id) => Some(def_id),
            _ => None,
        })
        .collect();

    // Output monomorphization stats per def_id
    if let SwitchWithOptPath::Enabled(ref path) = tcx.sess.opts.unstable_opts.dump_mono_stats
        && let Err(err) =
            dump_mono_items_stats(tcx, codegen_units, path, tcx.crate_name(LOCAL_CRATE))
    {
        tcx.dcx().emit_fatal(CouldntDumpMonoStats { error: err.to_string() });
    }

    if tcx.sess.opts.unstable_opts.print_mono_items {
        let mut item_to_cgus: UnordMap<_, Vec<_>> = Default::default();

        for cgu in codegen_units {
            for (&mono_item, &data) in cgu.items() {
                item_to_cgus.entry(mono_item).or_default().push((cgu.name(), data.linkage));
            }
        }

        let mut item_keys: Vec<_> = items
            .iter()
            .map(|i| {
                let mut output = with_no_trimmed_paths!(i.to_string());
                output.push_str(" @@");
                let mut empty = Vec::new();
                let cgus = item_to_cgus.get_mut(i).unwrap_or(&mut empty);
                cgus.sort_by_key(|(name, _)| *name);
                cgus.dedup();
                for &(ref cgu_name, linkage) in cgus.iter() {
                    output.push(' ');
                    output.push_str(cgu_name.as_str());

                    let linkage_abbrev = match linkage {
                        Linkage::External => "External",
                        Linkage::AvailableExternally => "Available",
                        Linkage::LinkOnceAny => "OnceAny",
                        Linkage::LinkOnceODR => "OnceODR",
                        Linkage::WeakAny => "WeakAny",
                        Linkage::WeakODR => "WeakODR",
                        Linkage::Internal => "Internal",
                        Linkage::ExternalWeak => "ExternalWeak",
                        Linkage::Common => "Common",
                    };

                    output.push('[');
                    output.push_str(linkage_abbrev);
                    output.push(']');
                }
                output
            })
            .collect();

        item_keys.sort();

        for item in item_keys {
            println!("MONO_ITEM {item}");
        }
    }

    MonoItemPartitions { all_mono_items: tcx.arena.alloc(mono_items), codegen_units }
}

/// Outputs stats about instantiation counts and estimated size, per `MonoItem`'s
/// def, to a file in the given output directory.
fn dump_mono_items_stats<'tcx>(
    tcx: TyCtxt<'tcx>,
    codegen_units: &[CodegenUnit<'tcx>],
    output_directory: &Option<PathBuf>,
    crate_name: Symbol,
) -> Result<(), Box<dyn std::error::Error>> {
    let output_directory = if let Some(directory) = output_directory {
        fs::create_dir_all(directory)?;
        directory
    } else {
        Path::new(".")
    };

    let format = tcx.sess.opts.unstable_opts.dump_mono_stats_format;
    let ext = format.extension();
    let filename = format!("{crate_name}.mono_items.{ext}");
    let output_path = output_directory.join(&filename);
    let mut file = File::create_buffered(&output_path)?;

    // Gather instantiated mono items grouped by def_id
    let mut items_per_def_id: FxIndexMap<_, Vec<_>> = Default::default();
    for cgu in codegen_units {
        cgu.items()
            .keys()
            // Avoid variable-sized compiler-generated shims
            .filter(|mono_item| mono_item.is_user_defined())
            .for_each(|mono_item| {
                items_per_def_id.entry(mono_item.def_id()).or_default().push(mono_item);
            });
    }

    #[derive(serde::Serialize)]
    struct MonoItem {
        name: String,
        instantiation_count: usize,
        size_estimate: usize,
        total_estimate: usize,
    }

    // Output stats sorted by total instantiated size, from heaviest to lightest
    let mut stats: Vec<_> = items_per_def_id
        .into_iter()
        .map(|(def_id, items)| {
            let name = with_no_trimmed_paths!(tcx.def_path_str(def_id));
            let instantiation_count = items.len();
            let size_estimate = items[0].size_estimate(tcx);
            let total_estimate = instantiation_count * size_estimate;
            MonoItem { name, instantiation_count, size_estimate, total_estimate }
        })
        .collect();
    stats.sort_unstable_by_key(|item| cmp::Reverse(item.total_estimate));

    if !stats.is_empty() {
        match format {
            DumpMonoStatsFormat::Json => serde_json::to_writer(file, &stats)?,
            DumpMonoStatsFormat::Markdown => {
                writeln!(
                    file,
                    "| Item | Instantiation count | Estimated Cost Per Instantiation | Total Estimated Cost |"
                )?;
                writeln!(file, "| --- | ---: | ---: | ---: |")?;

                for MonoItem { name, instantiation_count, size_estimate, total_estimate } in stats {
                    writeln!(
                        file,
                        "| `{name}` | {instantiation_count} | {size_estimate} | {total_estimate} |"
                    )?;
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn provide(providers: &mut Providers) {
    providers.queries.collect_and_partition_mono_items = |tcx, ()| {
        let partitions = if tcx.dep_graph.is_fully_enabled()
            && (tcx.sess.opts.unstable_opts.public_api_hash
                || tcx.sess.opts.unstable_opts.ohm_incremental_mono_partitions)
            && !tcx.sess.opts.unstable_opts.print_mono_items
            && !tcx.sess.opts.unstable_opts.dump_mono_stats.enabled()
            && !tcx.sess.opts.unstable_opts.profile_closures
            && !tcx.sess.opts.unstable_opts.print_type_sizes
        {
            crate::prepare_incremental_monomorphization(tcx);
            tcx.dcx().abort_if_errors();
            tcx.incremental_mono_item_partitions(())
        } else {
            collect_and_partition_mono_items(tcx, ())
        };

        if tcx.prof.enabled() {
            // Record CGU size estimates even when the partitions were loaded from disk.
            for cgu in partitions.codegen_units {
                tcx.prof.artifact_size(
                    "codegen_unit_size_estimate",
                    cgu.name().as_str(),
                    cgu.size_estimate() as u64,
                );
            }
        }

        partitions
    };
    providers.queries.incremental_mono_item_partitions = |tcx, ()| {
        // Codegen-unit options are deliberately excluded from the incremental session hash.
        // Track them separately so later green checks revalidate them before reusing partitions.
        let _ = tcx.mono_item_partitioning_config(());
        collect_and_partition_mono_items(tcx, ())
    };
    providers.queries.mono_item_partitioning_config = |tcx, ()| match tcx.sess.codegen_units() {
        CodegenUnits::User(count) => (count, true),
        CodegenUnits::Default(count) => (count, false),
    };

    providers.queries.is_codegened_item =
        |tcx, def_id| tcx.collect_and_partition_mono_items(()).all_mono_items.contains(&def_id);

    providers.queries.codegen_unit = |tcx, name| {
        tcx.collect_and_partition_mono_items(())
            .codegen_units
            .iter()
            .find(|cgu| cgu.name() == name)
            .unwrap_or_else(|| panic!("failed to find cgu with name {name:?}"))
    };

    providers.queries.size_estimate = |tcx, def| {
        match def {
            // "Normal" functions size estimate: the number of
            // statements, plus one for the terminator.
            InstanceKind::Item(..)
            | InstanceKind::Shim(ShimKind::DropGlue(..))
            | InstanceKind::Shim(ShimKind::AsyncDropGlueCtor(..)) => {
                let mir = tcx.instance_mir(def);
                mir.basic_blocks
                    .iter()
                    .map(|bb| {
                        bb.statements
                            .iter()
                            .filter_map(|stmt| match stmt.kind {
                                StatementKind::StorageLive(_) | StatementKind::StorageDead(_) => {
                                    None
                                }
                                _ => Some(stmt),
                            })
                            .count()
                            + 1
                    })
                    .sum()
            }
            // Other compiler-generated shims size estimate: 1
            _ => 1,
        }
    };

    collector::provide(providers);
}
