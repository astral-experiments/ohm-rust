// ignore-tidy-file-filelength

use core::default::Default;
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::fs::File;
use std::hash::Hash;
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZero;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rustc_attr_ir::{AttributeKind, EncodeCrossCrate, find_attr};
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::{FxHashSet, FxIndexMap, FxIndexSet};
use rustc_data_structures::memmap::{Mmap, MmapMut};
use rustc_data_structures::owned_slice::slice_owned;
use rustc_data_structures::stable_hash::{StableHash, StableHasher};
use rustc_data_structures::sync::{par_for_each_in, par_join};
use rustc_data_structures::temp_dir::MaybeTempDir;
use rustc_data_structures::thousands::usize_with_underscores;
use rustc_hashes::Hash64;
use rustc_hir as hir;
use rustc_hir::def_id::{CRATE_DEF_ID, LOCAL_CRATE, LocalDefId, LocalDefIdSet};
use rustc_hir::definitions::DefPathData;
use rustc_hir_pretty::id_to_string;
use rustc_index::IndexVec;
use rustc_middle::dep_graph::{DepKind, DepNode, WorkProduct, WorkProductId};
use rustc_middle::hir::map::compute_hir_hash;
use rustc_middle::ich::StableHashState;
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags;
use rustc_middle::middle::dependency_format::Linkage;
use rustc_middle::middle::exported_symbols::SymbolExportLevel;
use rustc_middle::middle::privacy::{EffectiveVisibilities, Level as VisibilityLevel};
use rustc_middle::middle::resolve::ModChild;
use rustc_middle::mir::interpret;
use rustc_middle::query::Providers;
use rustc_middle::traits::specialization_graph;
use rustc_middle::ty::codec::TyEncoder;
use rustc_middle::ty::fast_reject::{self, TreatParams};
use rustc_middle::ty::trait_def::trait_impl_receiver_kind;
use rustc_middle::ty::{AssocContainer, PredicateKind, TypeVisitableExt, Visibility};
use rustc_serialize::opaque::FileEncoder;
use rustc_serialize::opaque::mem_encoder::MemEncoder;
use rustc_serialize::{Decodable, Decoder, Encodable, Encoder};
use rustc_session::IncrCompSession;
use rustc_session::config::mitigation_coverage::DeniedPartialMitigation;
use rustc_session::config::{OptLevel, OutputType, TargetModifier};
use rustc_span::def_id::{CRATE_MOD_ID, VisibilityDefId};
use rustc_span::hygiene::HygieneEncodeContext;
use rustc_span::{
    ByteSymbol, ExternalSource, FileName, SourceFile, Span, SpanData, SpanEncoder,
    StableSourceFileId, Symbol, SyntaxContext, bug, span_bug, sym,
};
use rustc_structures::CrateType;
use tracing::{debug, info, instrument, trace};
use twox_hash::XxHash3_128;

use self::metadata_prefix::{
    DependencyHashMode, MetadataPrefixManifest, MetadataPrefixManifestBuilder,
    hash_definition_span, hash_macro_token_spans, metadata_fingerprint, relocate_metadata_table,
    source_file_layout_fingerprint, visit_source_macro_spans,
};
use self::public_api_hasher::{
    HashableCrateHeader, HashableCrateRoot, Hashed, NoneIfHashed, PublicApiHasher,
    PublicApiHashingContext,
};
use crate::diagnostics::{FailCreateFileEncoder, FailWriteFile};
use crate::eii::EiiMapEncodedKeyValue;
use crate::rmeta::encoder::public_api_hasher::{
    Node, PublicApiHashState, ReachabilityGraphBuilder, RecordMode, Unhashed,
};
use crate::rmeta::*;

pub(crate) mod early;
mod metadata_prefix;
pub(super) mod public_api_hasher;
mod static_graph;

/// Stable hashes an iterator while encoding it as a LazyArray.
///
/// The two forms it accepts are
/// ```text
/// hashed_lazy_array!(self, hashed_iterator, hcx)
/// ```
/// and
/// ```text
/// hashed_lazy_array!(self, hashed_iterator, hcx, map)
/// ```
/// `map` maps from hashed value returned from hashed_iterator to the encoded value. This is
/// mostly used to map `LocalDefId`-s to `DefIndex` in the encoded values.
macro_rules! hashed_lazy_array {
    ($self:ident, $values:expr, $hcx:ident, $encode_map:expr) => {{
        {
            let mut hasher = PublicApiHasher::default();
            let array = $self.lazy_array($values.into_iter().map(|v| {
                hasher.digest(&v, $hcx);
                $encode_map(v)
            }));
            Hashed { value: array, hash: hasher.finish($hcx) }
        }
    }};
    ($self:ident, $values:expr, $hcx:ident) => {
        hashed_lazy_array!($self, $values, $hcx, |v| v)
    };
    ($self:ident, $values:expr, $hcx:ident,) => {
        hashed_lazy_array!($self, $values, $hcx, |v| v)
    };
}

/// Selects the legacy `DefIndex` metadata format or the stable `DefPathHash` and reachability-graph
/// format used by public API hashing.
pub(super) trait MetadataEncoder<'tcx>: Sized + Default {
    type EncodedDefIndex: for<'a> Encodable<EncodeContext<'a, 'tcx, Self>>;
    /// Encode stable definition identities and the matching metadata tables.
    const PUBLIC_API_FORMAT: bool;
    /// Build the per-item reachability graph to distinguish private changes.
    const HASH_PUBLIC_API: bool = Self::PUBLIC_API_FORMAT;
    fn encoded_def_index(tcx: TyCtxt<'_>, def_id: DefId) -> Self::EncodedDefIndex;
    fn into_raw_def_id(tcx: TyCtxt<'_>, def_id: DefId) -> RawDefId;
    fn public_api_hasher<'h>(hcx: StableHashState<'h>) -> impl PublicApiHashState<'h>;
    fn encode_trait_directory(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        groups: Vec<(TraitImpls<Self::EncodedDefIndex>, u32)>,
        shapes: StableHasher,
    ) -> EncodedTraitImpls;
    fn encode_trait_impls<'h>(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        trait_impls_map: &FxIndexMap<DefId, Vec<(LocalDefId, Option<SimplifiedType>)>>,
        hcx: &mut impl PublicApiHashState<'h>,
        policy: PrivateImpls,
    ) -> GraphHashed<EncodedTraitImpls> {
        // we must encode extern traits as root nodes, as their DefId-s can be acquired from other
        // crates. However, this is not the case for local traits. Those should can only be accessed
        // if their DefId-s can be reached through the reachability graph we are building for this
        // crate
        for (trait_id, _) in trait_impls_map {
            if !trait_id.is_local() {
                ecx.record_encoded_index(*trait_id);
            }
        }
        let tcx = ecx.tcx;
        // Both the producing slot and stable identity matter when the same input is rebound.
        let slot_and_hash = |id: DefId| (id.krate.as_u32(), tcx.def_path_hash(id));
        let mut shapes = StableHasher::new();
        if Self::PUBLIC_API_FORMAT {
            trait_impls_map.len().hash(&mut shapes);
        }
        let groups = trait_impls_map
            .iter()
            .map(|(&trait_id, impls)| {
                let mut kinds = 0;
                let mut local_nominals = true;
                if Self::PUBLIC_API_FORMAT {
                    slot_and_hash(trait_id).hash(&mut shapes);
                    impls.len().hash(&mut shapes);
                }
                let rows = {
                    let private_impls = policy != PrivateImpls::None
                        && !trait_id.is_local()
                        && !tcx.trait_is_auto(trait_id);
                    let mut hasher = PublicApiHasher::default();
                    let array = ecx.lazy_array_with(impls, |ecx, &(id, simplified_ty)| {
                        if Self::PUBLIC_API_FORMAT {
                            kinds |= trait_impl_receiver_kind(simplified_ty);
                            let receiver = simplified_ty.map(|ty| {
                                ty.map_def(|id| {
                                    local_nominals &= id.is_local();
                                    slot_and_hash(id)
                                })
                            });
                            receiver.hash(&mut shapes);
                        }
                        // Selection can enumerate all candidates, even without a known self type.
                        hasher.digest(&(id, simplified_ty), hcx);
                        let owner = if private_impls
                            && let Some((self_id, header)) =
                                private_trait_impl(tcx, id, simplified_ty, policy)
                        {
                            // Keep every candidate's full header visible to selection and coherence.
                            hasher.digest(header, hcx);
                            // The destination of `From<Private>` can be obtained independently.
                            if let Some(SimplifiedType::Adt(outer)) = simplified_ty
                                && !outer.is_local()
                            {
                                ecx.with_record_mode(RecordMode::From(trait_id.into()), |ecx| {
                                    ecx.record_encoded_index(outer)
                                });
                            }
                            ecx.spec_encoder_data.retain_public_hash(self_id.into());
                            self_id
                        } else {
                            trait_id
                        };
                        ecx.with_record_mode(RecordMode::From(owner.into()), |ecx| {
                            (id.local_def_index, simplified_ty).encode(ecx);
                        });
                    });
                    let hash = hasher.finish(hcx).unwrap_or(Fingerprint::ZERO);
                    hcx.add_node_hash(&trait_id.into(), hash);
                    array
                };
                if Self::PUBLIC_API_FORMAT && local_nominals {
                    kinds |= LOCAL_NOMINAL_RECEIVERS;
                }
                let key = (trait_id.krate.as_u32(), Self::encoded_def_index(tcx, trait_id));
                (TraitImpls { trait_id: key, impls: rows }, kinds)
            })
            .collect();
        GraphHashed(Self::encode_trait_directory(ecx, groups, shapes))
    }

    fn crate_hashes<'h>(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        hcx: &mut impl PublicApiHashState<'h>,
        root: &mut HashableCrateRoot,
    ) -> (Option<Svh>, PublicHashes);

    fn record_encoded_index(&mut self, _node: Node<'tcx>);
    fn retain_public_hash(&mut self, _node: Node<'tcx>) {}

    /// Encodes nested metadata while applying the given reachability recording policy.
    #[inline(always)]
    fn with_record_mode<'a, F, T>(
        ecx: &mut EncodeContext<'a, 'tcx, Self>,
        mode: RecordMode<'tcx>,
        f: F,
    ) -> T
    where
        F: FnOnce(&mut EncodeContext<'a, 'tcx, Self>) -> T,
    {
        ecx.spec_encoder_data.push_record_mode(mode);
        let res = f(ecx);
        ecx.spec_encoder_data.pop_record_mode();
        res
    }

    fn push_record_mode(&mut self, mode: RecordMode<'tcx>);
    fn pop_record_mode(&mut self);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PrivateImpls {
    None,
    BuiltinDerives,
    AllEligible(VisibilityLevel),
}

/// Selects which private implementation payloads can be reached exclusively through their owner.
fn private_impl_policy(tcx: TyCtxt<'_>) -> PrivateImpls {
    if (tcx.codegen_output_mode(()).0
        && (tcx.sess.opts.incremental.is_none() || tcx.crate_types() != [CrateType::Rlib]))
        || tcx.sess.opts.unstable_opts.always_encode_mir
        || tcx.sess.opts.actually_rustdoc
    {
        return PrivateImpls::None;
    }
    let items = tcx.hir_crate_items(());
    let visibility = tcx.effective_visibilities(());
    let mut exported_macros = false;
    for item in items.free_items() {
        let id = item.owner_id.def_id;
        if matches!(tcx.def_kind(id), DefKind::Macro(_)) && visibility.public_at_level(id).is_some()
        {
            // A source-written macro_rules has call-site item privacy. Generated tokens or
            // definition-site hygiene can reference additional private items.
            if !tcx.codegen_output_mode(()).0
                || !tcx.hir_expect_item(id).expect_macro().1.macro_rules
                || find_attr!(tcx, id, RustcMacroTransparency(..) | AllowInternalUnstable(..))
                || !visit_source_macro_spans(tcx, id, |_| {})
            {
                return PrivateImpls::None;
            }
            exported_macros = true;
        }
    }
    // Privacy marks the hidden types of all defined RPITs, async functions and TAITs
    // reachable through impl Trait. Checks can use the ordinary reachability level
    // when every opaque is returned by a private function outside a trait.
    let only_private_rpits = !exported_macros && items.opaques().all(|id| {
        matches!(tcx.hir_node_by_def_id(id).expect_opaque_ty().origin,
            hir::OpaqueTyOrigin::FnReturn { parent, in_trait_or_impl: None }
                if !visibility.is_public_at_level(parent, VisibilityLevel::ReachableThroughImplTrait))
    });
    match (tcx.codegen_output_mode(()).0, only_private_rpits) {
        (true, false) => PrivateImpls::BuiltinDerives,
        (false, true) => PrivateImpls::AllEligible(VisibilityLevel::Reachable),
        _ => PrivateImpls::AllEligible(VisibilityLevel::ReachableThroughImplTrait),
    }
}

/// Finds the private nominal type that a downstream caller must acquire to use this impl.
/// Its full header remains attached to the trait for candidate selection and coherence.
fn private_trait_impl<'tcx>(
    tcx: TyCtxt<'tcx>,
    id: LocalDefId,
    ty: Option<SimplifiedType>,
    policy: PrivateImpls,
) -> Option<(DefId, ty::ImplTraitHeader<'tcx>)> {
    let SimplifiedType::Adt(self_id) = ty? else { return None };
    if policy == PrivateImpls::BuiltinDerives
        && !(self_id.is_local()
            && tcx.def_kind(self_id) == DefKind::Enum
            && tcx.generics_of(self_id).count() == 0
            && tcx.is_builtin_derived(id.into()))
    {
        return None;
    }
    let native = tcx.codegen_output_mode(()).0;
    let visibility = tcx.effective_visibilities(());
    let level = match policy {
        PrivateImpls::AllEligible(level) => level,
        PrivateImpls::BuiltinDerives => VisibilityLevel::ReachableThroughImplTrait,
        PrivateImpls::None => return None,
    };
    let visible = |id| visibility.is_public_at_level(id, level);
    let header = tcx.impl_trait_header(id);
    let owner = if let Some(self_id) = self_id.as_local() {
        if visible(id) {
            return None;
        }
        self_id
    } else if native {
        private_from_input(tcx, id, header)?
    } else {
        return None;
    };
    if visible(owner)
        || tcx
            .generics_of(id)
            .own_params
            .iter()
            .any(|p| !matches!(p.kind, ty::GenericParamDefKind::Lifetime))
        || tcx.defaultness(id).is_default()
        || !tcx.explicit_clauses_of(id).clauses.is_empty()
    {
        return None;
    }
    (header.polarity == ty::ImplPolarity::Positive && header.constness == hir::Constness::NotConst)
        .then_some((owner.into(), header))
}

/// Unlike traits with associated types, the sole operation of `From<Private>` consumes
/// a source value. Keep all other trait arguments and externally inlinable conversions rooted.
fn private_from_input<'tcx>(
    tcx: TyCtxt<'tcx>,
    id: LocalDefId,
    header: ty::ImplTraitHeader<'tcx>,
) -> Option<LocalDefId> {
    let trait_ref = header.trait_ref.instantiate_identity().skip_norm_wip();
    let from = tcx.lang_items().from_fn()?;
    if tcx.parent(from) != trait_ref.def_id
        || tcx.associated_item_def_ids(trait_ref.def_id) != [from]
        || trait_ref.args.len() != 2
        || !matches!(trait_ref.self_ty().kind(), ty::Adt(_, args) if args.is_empty())
    {
        return None;
    }
    let ty::Adt(input, args) = *trait_ref.args.type_at(1).kind() else { return None };
    let local = input.did().as_local()?;
    let &[method] = tcx.associated_item_def_ids(id) else { return None };
    let attrs = tcx.codegen_fn_attrs(method);
    (args.is_empty()
        && !tcx.local_visibility(local).is_public()
        && tcx.def_kind(method) == DefKind::AssocFn
        && !tcx.cross_crate_inlinable(method.expect_local())
        && !tcx.is_const_fn(method)
        && !attrs.contains_extern_indicator()
        && !attrs.flags.contains(CodegenFnAttrFlags::TRACK_CALLER))
    .then_some(local)
}

/// Such a block cannot supply an accessible inherent item. References from exported MIR
/// still reach exactly the methods it uses and retain their individual metadata hashes.
fn private_inherent_impl(
    tcx: TyCtxt<'_>,
    impl_id: DefId,
    reachable: Option<&LocalDefIdSet>,
    public_receiver: bool,
) -> bool {
    tcx.associated_item_def_ids(impl_id).iter().all(|&id| {
        let local = id.expect_local();
        tcx.def_kind(id) == DefKind::AssocFn
            && !tcx.local_visibility(local).is_public()
            && !tcx
                .effective_visibilities(())
                .is_public_at_level(local, VisibilityLevel::ReachableThroughImplTrait)
            && reachable.is_none_or(|set| !set.contains(&local))
            && !tcx.is_const_fn(id)
            && !tcx.codegen_fn_attrs(id).contains_extern_indicator()
            // The signature of an async method names the opaque future. Its output
            // type lives in a separate predicate that downstream lints can inspect.
            && (!public_receiver || !tcx.fn_sig(id).skip_binder().output().has_opaque_types())
    })
}

#[derive(Default)]
struct DefPathHashDefIdEncoder<'tcx, const HASH: bool = true> {
    reachability_graph_builder: ReachabilityGraphBuilder<'tcx>,
}
impl<'tcx, const HASH: bool> MetadataEncoder<'tcx> for DefPathHashDefIdEncoder<'tcx, HASH> {
    /// The encoding of the DefIndex in DefId-s in the metadata. All DefId-s should use this
    /// encoding, but it is not necessary to encode LocalDefId-s with this encoding.
    type EncodedDefIndex = Hash64;
    const PUBLIC_API_FORMAT: bool = true;
    const HASH_PUBLIC_API: bool = HASH;
    fn encode_trait_directory(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        groups: Vec<(TraitImpls<Hash64>, u32)>,
        shapes: StableHasher,
    ) -> EncodedTraitImpls {
        let groups = ecx.lazy_array_with(groups, |ecx, (group, receiver_kinds)| {
            TraitImplsWithReceiverKinds { group, receiver_kinds }.encode(ecx);
        });
        EncodedTraitImpls::ReceiverShapes { groups, fingerprint: shapes.finish() }
    }

    fn encoded_def_index(tcx: TyCtxt<'_>, def_id: DefId) -> Self::EncodedDefIndex {
        tcx.def_path_hash(def_id).local_hash()
    }
    fn into_raw_def_id(tcx: TyCtxt<'_>, def_id: DefId) -> RawDefId {
        RawDefId {
            krate: def_id.krate.as_u32(),
            index: Self::encoded_def_index(tcx, def_id).as_u64(),
        }
    }
    fn public_api_hasher<'h>(hcx: StableHashState<'h>) -> impl PublicApiHashState<'h> {
        PublicApiHashingContext::<HASH>::new(hcx)
    }

    fn crate_hashes<'h>(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        hcx: &mut impl PublicApiHashState<'h>,
        root: &mut HashableCrateRoot,
    ) -> (Option<Svh>, PublicHashes) {
        if HASH {
            public_api_hasher::crate_hashes(ecx, hcx, root)
        } else {
            (None, PublicHashes::None)
        }
    }

    #[inline]
    fn record_encoded_index(&mut self, node: Node<'tcx>) {
        if HASH {
            self.reachability_graph_builder.record(node);
        }
    }

    #[inline]
    fn retain_public_hash(&mut self, node: Node<'tcx>) {
        if HASH {
            self.reachability_graph_builder.retain_public_hash(node);
        }
    }

    fn push_record_mode(&mut self, mode: RecordMode<'tcx>) {
        if HASH {
            self.reachability_graph_builder.push_record_mode(mode);
        }
    }

    #[inline]
    fn pop_record_mode(&mut self) {
        if HASH {
            self.reachability_graph_builder.pop_record_mode();
        }
    }
}

#[derive(Default)]
struct DefIndexDefIdEncoder;
impl<'tcx> MetadataEncoder<'tcx> for DefIndexDefIdEncoder {
    type EncodedDefIndex = DefIndex;

    const PUBLIC_API_FORMAT: bool = false;
    fn encode_trait_directory(
        ecx: &mut EncodeContext<'_, 'tcx, Self>,
        groups: Vec<(TraitImpls<DefIndex>, u32)>,
        _: StableHasher,
    ) -> EncodedTraitImpls {
        EncodedTraitImpls::DefIndex(
            ecx.lazy_array_with(groups, |ecx, (group, _)| group.encode(ecx)),
        )
    }

    #[inline(always)]
    fn encoded_def_index(_tcx: TyCtxt<'_>, def_id: DefId) -> Self::EncodedDefIndex {
        def_id.index
    }

    #[inline(always)]
    fn into_raw_def_id(tcx: TyCtxt<'_>, def_id: DefId) -> RawDefId {
        RawDefId {
            krate: def_id.krate.as_u32(),
            index: Self::encoded_def_index(tcx, def_id).as_u32() as u64,
        }
    }

    #[inline(always)]
    fn public_api_hasher<'h>(hcx: StableHashState<'h>) -> impl PublicApiHashState<'h> {
        PublicApiHashingContext::<false>::new(hcx)
    }
    fn crate_hashes<'h>(
        _ecx: &mut EncodeContext<'_, 'tcx, Self>,
        _hcx: &mut impl PublicApiHashState<'h>,
        _root: &mut HashableCrateRoot,
    ) -> (Option<Svh>, PublicHashes) {
        (None, PublicHashes::None)
    }
    #[inline(always)]
    fn record_encoded_index(&mut self, _node: Node<'tcx>) {}
    #[inline(always)]
    fn push_record_mode(&mut self, _mode: RecordMode<'tcx>) {}
    #[inline(always)]
    fn pop_record_mode(&mut self) {}
}

pub(super) struct EncodeContext<'a, 'tcx, M: MetadataEncoder<'tcx>> {
    opaque: FileEncoder<'a>,
    metadata_hasher: Arc<Mutex<XxHash3_128>>,
    tcx: TyCtxt<'tcx>,
    feat: &'tcx rustc_feature::Features,
    tables: TableBuilders,

    lazy_state: LazyState,
    span_shorthands: FxHashMap<Span, usize>,
    type_shorthands: FxHashMap<Ty<'tcx>, usize>,
    predicate_shorthands: FxHashMap<ty::PredicateKind<'tcx>, usize>,

    interpret_allocs: FxIndexSet<interpret::AllocId>,
    static_graph: Option<static_graph::Graph>,

    // This is used to speed up Span encoding.
    // The `usize` is an index into the `MonotonicVec`
    // that stores the `SourceFile`
    source_file_cache: (Arc<SourceFile>, usize),
    // The indices (into the `SourceMap`'s `MonotonicVec`)
    // of all of the `SourceFiles` that we need to serialize.
    // When we serialize a `Span`, we insert the index of its
    // `SourceFile` into the `FxIndexSet`.
    // The order inside the `FxIndexSet` is used as on-disk
    // order of `SourceFiles`, and encoded inside `Span`s.
    required_source_files: Option<FxIndexSet<usize>>,
    hash_declaration_text: bool,
    dual_check: bool,
    check_deps: Option<Fingerprint>,
    exact_locations: IndexVec<LocalDefId, Fingerprint>,
    // Only spans in the row currently being encoded can be omitted from its graph edges.
    declaration_spans: FxHashSet<Span>,
    native_line_shapes: Option<FxHashMap<(StableSourceFileId, usize), Fingerprint>>,
    metadata_prefix_manifest: Option<MetadataPrefixManifestBuilder>,
    is_proc_macro: bool,
    hygiene_ctxt: Rc<RefCell<HygieneEncodeContext>>,
    // Used for both `Symbol`s and `ByteSymbol`s.
    symbol_index_table: FxHashMap<u32, usize>,
    generic_export_positions: Vec<[u8; 4]>,
    spec_encoder_data: M,
    early_bodies: Option<FxHashSet<LocalDefId>>,
}

/// If the current crate is a proc-macro, returns early with `LazyArray::default()`.
/// This is useful for skipping the encoding of things that aren't needed
/// for proc-macro crates.
macro_rules! empty_proc_macro {
    ($self:ident) => {
        if $self.is_proc_macro {
            return Default::default();
        }
    };
}

macro_rules! encoder_methods {
    ($($name:ident($ty:ty);)*) => {
        $(fn $name(&mut self, value: $ty) {
            self.opaque.$name(value)
        })*
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> Encoder for EncodeContext<'a, 'tcx, M> {
    encoder_methods! {
        emit_usize(usize);
        emit_u128(u128);
        emit_u64(u64);
        emit_u32(u32);
        emit_u16(u16);
        emit_u8(u8);

        emit_isize(isize);
        emit_i128(i128);
        emit_i64(i64);
        emit_i32(i32);
        emit_i16(i16);

        emit_raw_bytes(&[u8]);
    }
}

impl<'a, 'tcx, T, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>> for LazyValue<T> {
    fn encode(&self, e: &mut EncodeContext<'a, 'tcx, M>) {
        e.emit_lazy_distance(self.position);
    }
}

impl<'a, 'tcx, T, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>> for LazyArray<T> {
    fn encode(&self, e: &mut EncodeContext<'a, 'tcx, M>) {
        e.emit_usize(self.num_elems);
        if self.num_elems > 0 {
            e.emit_lazy_distance(self.position)
        }
    }
}

impl<'a, 'tcx, I, T, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>>
    for LazyTable<I, T>
{
    fn encode(&self, e: &mut EncodeContext<'a, 'tcx, M>) {
        e.emit_usize(self.width);
        e.emit_usize(self.len);
        e.emit_lazy_distance(self.position);
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>> for ExpnIndex {
    fn encode(&self, s: &mut EncodeContext<'a, 'tcx, M>) {
        s.emit_u32(self.as_u32());
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> SpanEncoder for EncodeContext<'a, 'tcx, M> {
    fn encode_crate_num(&mut self, crate_num: CrateNum) {
        if crate_num != LOCAL_CRATE && self.is_proc_macro {
            panic!("Attempted to encode non-local CrateNum {crate_num:?} for proc-macro crate");
        }
        self.emit_u32(crate_num.as_u32());
    }

    fn encode_def_index(&mut self, def_index: DefIndex) {
        // This is treated as if we are encoding a LocalDefId for now
        self.emit_u32(def_index.as_u32());
        self.record_encoded_index(def_index);
    }

    fn encode_def_id(&mut self, def_id: DefId) {
        def_id.krate.encode(self);
        M::encoded_def_index(self.tcx, def_id).encode(self);
        self.record_encoded_index(def_id)
    }

    fn encode_visibility_def_id(&mut self, def_id: VisibilityDefId) {
        // we don't record VisibilityDefId-s with `record_encoded_index` into the publicly reachable
        // graph, as it cannot be used to query more data. Only to check visibility from other DefId-s

        def_id.0.krate.encode(self);
        M::encoded_def_index(self.tcx, def_id.0).encode(self);
    }

    fn encode_syntax_context(&mut self, syntax_context: SyntaxContext) {
        let idx = self.hygiene_ctxt.borrow_mut().get_syntax_ctxt_encoding_index(syntax_context);
        idx.encode(self);
        self.record_encoded_index(syntax_context);
    }

    fn encode_expn_id(&mut self, expn_id: ExpnId) {
        if expn_id.krate == LOCAL_CRATE {
            // We will only write details for local expansions. Non-local expansions will fetch
            // data from the corresponding crate's metadata.
            // FIXME(#43047) FIXME(#74731) We may eventually want to avoid relying on external
            // metadata from proc-macro crates.
            self.hygiene_ctxt.borrow_mut().schedule_expn_data_for_encoding(expn_id);
        }
        expn_id.krate.encode(self);
        if expn_id.krate != LOCAL_CRATE {
            if let Some(builder) = &self.metadata_prefix_manifest
                && matches!(builder.dependency_hashes, DependencyHashMode::Native(_))
            {
                self.tcx.ensure_ok().public_api_hash(expn_id.krate);
            }
            // Index zero is reserved for the local root expansion. The old index is a lookup
            // hint because the owning crate can change its expansion order without changing MIR.
            0_u32.encode(self);
            expn_id.local_id.encode(self);
            expn_id.expn_hash().encode(self);
        } else {
            expn_id.local_id.encode(self);
        }
        self.record_encoded_index(expn_id);
    }

    fn encode_span(&mut self, span: Span) {
        let record = !(self.hash_declaration_text || self.dual_check)
            || !self.declaration_spans.contains(&span);
        match self.span_shorthands.entry(span) {
            Entry::Occupied(o) => {
                // If an offset is smaller than the absolute position, we encode with the offset.
                // This saves space since smaller numbers encode in less bits.
                let last_location = *o.get();
                if record {
                    self.record_encoded_index(span);
                }
                // This cannot underflow. Metadata is written with increasing position(), so any
                // previously saved offset must be smaller than the current position.
                let offset = self.opaque.position() - last_location;
                if offset < last_location {
                    let needed = bytes_needed(offset);
                    SpanTag::indirect(true, needed as u8).encode(self);
                    self.opaque.write_with(|dest| {
                        *dest = offset.to_le_bytes();
                        needed
                    });
                } else {
                    let needed = bytes_needed(last_location);
                    SpanTag::indirect(false, needed as u8).encode(self);
                    self.opaque.write_with(|dest| {
                        *dest = last_location.to_le_bytes();
                        needed
                    });
                }
            }
            Entry::Vacant(v) => {
                let position = self.opaque.position();
                v.insert(position);
                // Even if this reference is suppressed, later shorthands can reach
                // the same span and depend on its context and native location.
                let mode = if record {
                    RecordMode::Nested(span.into())
                } else {
                    RecordMode::From(span.into())
                };
                self.with_record_mode(mode, |this| {
                    span.data().encode(this);
                    this.record_native_metadata_location(span);
                });
            }
        }
    }

    fn encode_symbol(&mut self, sym: Symbol) {
        self.encode_symbol_or_byte_symbol(sym.as_u32(), |this| this.emit_str(sym.as_str()));
    }

    fn encode_byte_symbol(&mut self, byte_sym: ByteSymbol) {
        self.encode_symbol_or_byte_symbol(byte_sym.as_u32(), |this| {
            this.emit_byte_str(byte_sym.as_byte_str())
        });
    }
}

fn bytes_needed(n: usize) -> usize {
    (usize::BITS - n.leading_zeros()).div_ceil(u8::BITS) as usize
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>> for SpanData {
    fn encode(&self, s: &mut EncodeContext<'a, 'tcx, M>) {
        // Don't serialize any `SyntaxContext`s from a proc-macro crate,
        // since we don't load proc-macro dependencies during serialization.
        // This means that any hygiene information from macros used *within*
        // a proc-macro crate (e.g. invoking a macro that expands to a proc-macro
        // definition) will be lost.
        //
        // This can show up in two ways:
        //
        // 1. Any hygiene information associated with identifier of
        // a proc macro (e.g. `#[proc_macro] pub fn $name`) will be lost.
        // Since proc-macros can only be invoked from a different crate,
        // real code should never need to care about this.
        //
        // 2. Using `Span::def_site` or `Span::mixed_site` will not
        // include any hygiene information associated with the definition
        // site. This means that a proc-macro cannot emit a `$crate`
        // identifier which resolves to one of its dependencies,
        // which also should never come up in practice.
        //
        // Additionally, this affects `Span::parent`, and any other
        // span inspection APIs that would otherwise allow traversing
        // the `SyntaxContexts` associated with a span.
        //
        // None of these user-visible effects should result in any
        // cross-crate inconsistencies (getting one behavior in the same
        // crate, and a different behavior in another crate) due to the
        // limited surface that proc-macros can expose.
        //
        // IMPORTANT: If this is ever changed, be sure to update
        // `rustc_span::hygiene::raw_encode_expn_id` to handle
        // encoding `ExpnData` for proc-macro crates.
        let ctxt = if s.is_proc_macro { SyntaxContext::root() } else { self.ctxt };

        if self.is_dummy() {
            let tag = SpanTag::new(SpanKind::Partial, ctxt, 0);
            tag.encode(s);
            if tag.context().is_none() {
                ctxt.encode(s);
            } else {
                s.record_encoded_index(ctxt);
            }
            return;
        }

        // The Span infrastructure should make sure that this invariant holds:
        debug_assert!(self.lo <= self.hi);

        s.update_source_file(self.lo);
        let (ref source_file, source_file_index) = s.source_file_cache;
        debug_assert!(source_file.contains(self.lo));

        if !source_file.contains(self.hi) {
            // Unfortunately, macro expansion still sometimes generates Spans
            // that malformed in this way.
            let tag = SpanTag::new(SpanKind::Partial, ctxt, 0);
            tag.encode(s);
            if tag.context().is_none() {
                ctxt.encode(s);
            } else {
                s.record_encoded_index(ctxt);
            }
            return;
        }

        // There are two possible cases here:
        // 1. This span comes from a 'foreign' crate - e.g. some crate upstream of the
        // crate we are writing metadata for. When the metadata for *this* crate gets
        // deserialized, the deserializer will need to know which crate it originally came
        // from. We use `TAG_VALID_SPAN_FOREIGN` to indicate that a `CrateNum` should
        // be deserialized after the rest of the span data, which tells the deserializer
        // which crate contains the source map information.
        // 2. This span comes from our own crate. No special handling is needed - we just
        // write `TAG_VALID_SPAN_LOCAL` to let the deserializer know that it should use
        // our own source map information.
        //
        // If we're a proc-macro crate, we always treat this as a local `Span`.
        // In `encode_source_map`, we serialize foreign `SourceFile`s into our metadata
        // if we're a proc-macro crate.
        // This allows us to avoid loading the dependencies of proc-macro crates: all of
        // the information we need to decode `Span`s is stored in the proc-macro crate.
        let (kind, metadata_index) = if source_file.is_imported() && !s.is_proc_macro {
            // To simplify deserialization, we 'rebase' this span onto the crate it originally came
            // from (the crate that 'owns' the file it references. These rebased 'lo' and 'hi'
            // values are relative to the source map information for the 'foreign' crate whose
            // CrateNum we write into the metadata. This allows `imported_source_files` to binary
            // search through the 'foreign' crate's source map information, using the
            // deserialized 'lo' and 'hi' values directly.
            //
            // All of this logic ensures that the final result of deserialization is a 'normal'
            // Span that can be used without any additional trouble.
            let metadata_index = {
                // Introduce a new scope so that we drop the 'read()' temporary
                match &*source_file.external_src.read() {
                    ExternalSource::Foreign { metadata_index, .. } => *metadata_index,
                    src => panic!("Unexpected external source {src:?}"),
                }
            };

            if let Some(builder) = &mut s.metadata_prefix_manifest {
                builder.dependency_hashes.record_source(source_file);
            }
            (SpanKind::Foreign, metadata_index)
        } else {
            // Record the fact that we need to encode the data for this `SourceFile`
            let source_files =
                s.required_source_files.as_mut().expect("Already encoded SourceMap!");
            let (metadata_index, _) = source_files.insert_full(source_file_index);
            let metadata_index: u32 =
                metadata_index.try_into().expect("cannot export more than U32_MAX files");

            (SpanKind::Local, metadata_index)
        };

        // Encode the start position relative to the file start, so we profit more from the
        // variable-length integer encoding.
        // IMPORTANT: if this is ever changed, the public api span hashing must be updated. It
        // currently uses the `hash_spans_as_parentless` option to make sure spans are hashed not
        // relative to their parent, but relative to their file.
        let lo = self.lo - source_file.start_pos;

        // Encode length which is usually less than span.hi and profits more
        // from the variable-length integer encoding that we use.
        let len = self.hi - self.lo;

        let tag = SpanTag::new(kind, ctxt, len.0 as usize);
        tag.encode(s);
        if tag.context().is_none() {
            ctxt.encode(s);
        } else {
            s.record_encoded_index(ctxt);
        }
        lo.encode(s);
        if tag.length().is_none() {
            len.encode(s);
        }

        // Encode the index of the `SourceFile` for the span, in order to make decoding faster.
        metadata_index.encode(s);

        if kind == SpanKind::Foreign {
            // This needs to be two lines to avoid holding the `s.source_file_cache`
            // while calling `cnum.encode(s)`
            let cnum = s.source_file_cache.0.cnum;
            cnum.encode(s);
        }
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> Encodable<EncodeContext<'a, 'tcx, M>> for [u8] {
    fn encode(&self, e: &mut EncodeContext<'a, 'tcx, M>) {
        Encoder::emit_usize(e, self.len());
        e.emit_raw_bytes(self);
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> TyEncoder<'tcx> for EncodeContext<'a, 'tcx, M> {
    const CLEAR_CROSS_CRATE: bool = true;

    fn position(&self) -> usize {
        self.opaque.position()
    }

    fn type_encode_begin(&mut self, ty: Ty<'tcx>) {
        self.spec_encoder_data.push_record_mode(RecordMode::Nested(Node::Ty(ty)));
    }

    fn type_encode_end(&mut self) {
        self.spec_encoder_data.pop_record_mode();
    }

    fn type_shorthands(&mut self) -> &mut FxHashMap<Ty<'tcx>, usize> {
        &mut self.type_shorthands
    }

    fn predicate_shorthands(&mut self) -> &mut FxHashMap<ty::PredicateKind<'tcx>, usize> {
        &mut self.predicate_shorthands
    }

    fn predicate_encode_begin(&mut self, pred: PredicateKind<'tcx>) {
        self.spec_encoder_data.push_record_mode(RecordMode::Nested(Node::Predicate(pred)));
    }

    fn predicate_encode_end(&mut self) {
        self.spec_encoder_data.pop_record_mode();
    }

    fn encode_alloc_id(&mut self, alloc_id: &rustc_middle::mir::interpret::AllocId) {
        let (index, _) = self.interpret_allocs.insert_full(*alloc_id);

        index.encode(self);
        self.record_encoded_index(*alloc_id);
    }
}

// Shorthand for `$self.$tables.$table.set_some($def_id.index, $self.lazy($value))`, which would
// normally need extra variables to avoid errors about multiple mutable borrows.
macro_rules! record {
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident) => {{
        {
            let value = $value;
            record!($self.$tables.$table[$def_id] <- value, $hcx, value, RecordMode::From)
        }
    }};
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, RecordMode::$mode:tt ) => {{
        {
            let value = $value;
            record!($self.$tables.$table[$def_id] <- value, $hcx, value, RecordMode::$mode)
        }
    }};
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $hashed_value:expr ) => {{
        record!($self.$tables.$table[$def_id] <- $value, $hcx, $hashed_value, RecordMode::From)
    }};
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $hashed_value:expr, $record_mode:expr) => {{
        {
            let lazy = $self.with_record_mode($record_mode(Node::DefId($def_id)), |this|
                this.lazy($value)
            );
            $self.$tables.$table.set_some_hashed(
                $def_id.index,
                lazy,
                ($def_id, $hashed_value),
                $hcx,
            );
        }
    }};
}

// Shorthand for `$self.$tables.$table.set_some($def_id.index, $self.lazy_array($value))`, which would
// normally need extra variables to avoid errors about multiple mutable borrows.
macro_rules! record_array {
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident) => {
        record_array!($self.$tables.$table[$def_id] <- $value, $hcx, |v| v, RecordMode::From)
    };
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $encode_map:expr) => {
        record_array!($self.$tables.$table[$def_id] <- $value, $hcx, $encode_map, RecordMode::From)
    };
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $encode_map:expr, $record_mode:expr) => {{
        {
            let value = $value;
            let mut hasher = $self.$tables.$table.iter_hasher();
            let lazy = $self.with_record_mode($record_mode(Node::DefId($def_id)), |this|
                this.lazy_array(hasher.inspect_digest(value, $hcx).map($encode_map))
            );
            $self.$tables.$table.set_some_hashed(
                $def_id.index,
                lazy,
                ($def_id, hasher.finish()),
                $hcx,
            );
        }
    }};
}

macro_rules! record_defaulted_array {
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident) => {
        record_defaulted_array!($self.$tables.$table[$def_id] <- $value, $hcx, |v| v, RecordMode::From)
    };
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $encode_map:expr) => {
        record_defaulted_array!($self.$tables.$table[$def_id] <- $value, $hcx, $encode_map, RecordMode::From)
    };
    ($self:ident.$tables:ident.$table:ident[$def_id:expr] <- $value:expr, $hcx:ident, $encode_map:expr, $record_mode:expr) => {{
        {
            let value = $value;
            let mut hasher = $self.$tables.$table.iter_hasher();
            let lazy = $self.with_record_mode($record_mode(Node::DefId($def_id)), |this|
                this.lazy_array(hasher.inspect_digest(value, $hcx).map($encode_map))
            );
            $self.$tables.$table.set_hashed(
                $def_id.index,
                lazy,
                ($def_id, hasher.finish()),
                $hcx,
            );
        }
    }};
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> EncodeContext<'a, 'tcx, M> {
    /// Select the source file for both location encoding and declaration hashing.
    #[inline]
    fn update_source_file(&mut self, pos: rustc_span::BytePos) {
        if !self.source_file_cache.0.contains(pos) {
            let source_map = self.tcx.sess.source_map();
            let index = source_map.lookup_source_file_idx(pos);
            self.source_file_cache = (Arc::clone(&source_map.files()[index]), index);
        }
    }

    #[inline]
    pub(super) fn write_with<const N: usize>(
        &mut self,
        visitor: impl FnOnce(&mut [u8; N]) -> usize,
    ) {
        self.opaque.write_with(visitor);
    }

    fn with_record_mode<F, T>(&mut self, mode: RecordMode<'tcx>, f: F) -> T
    where
        F: FnOnce(&mut Self) -> T,
    {
        M::with_record_mode(self, mode, f)
    }

    #[inline]
    fn record_raw_def_id(&mut self, def_id: DefId) -> RawDefId {
        self.record_encoded_index(def_id);
        M::into_raw_def_id(self.tcx, def_id)
    }

    #[inline]
    fn record_encoded_index(&mut self, index: impl Into<Node<'tcx>>) {
        self.spec_encoder_data.record_encoded_index(index.into());
    }

    fn emit_lazy_distance(&mut self, position: NonZero<usize>) {
        let pos = position.get();
        let distance = match self.lazy_state {
            LazyState::NoNode => bug!("emit_lazy_distance: outside of a metadata node"),
            LazyState::NodeStart(start) => {
                let start = start.get();
                assert!(pos <= start);
                start - pos
            }
            LazyState::Previous(last_pos) => {
                assert!(
                    last_pos <= position,
                    "make sure that the calls to `lazy*` \
                     are in the same order as the metadata fields",
                );
                position.get() - last_pos.get()
            }
        };
        self.lazy_state = LazyState::Previous(NonZero::new(pos).unwrap());
        self.emit_usize(distance);
    }

    fn lazy<T: ParameterizedOverTcx, B: Borrow<T::Value<'tcx>>>(&mut self, value: B) -> LazyValue<T>
    where
        T::Value<'tcx>: Encodable<Self>,
    {
        self.lazy_encoded_as(value.borrow())
    }

    fn lazy_encoded_as<T, V: Encodable<Self>>(&mut self, value: &V) -> LazyValue<T> {
        let pos = NonZero::new(self.position()).unwrap();

        assert_eq!(self.lazy_state, LazyState::NoNode);
        self.lazy_state = LazyState::NodeStart(pos);
        value.encode(self);
        self.lazy_state = LazyState::NoNode;

        assert!(pos.get() <= self.position());

        LazyValue::from_position(pos)
    }

    fn lazy_array<T: ParameterizedOverTcx, I: IntoIterator<Item = B>, B: Borrow<T::Value<'tcx>>>(
        &mut self,
        values: I,
    ) -> LazyArray<T>
    where
        T::Value<'tcx>: Encodable<Self>,
    {
        self.lazy_array_with(values, |ecx, value| value.borrow().encode(ecx))
    }

    fn lazy_array_with<T, I: IntoIterator>(
        &mut self,
        values: I,
        mut encode: impl FnMut(&mut Self, I::Item),
    ) -> LazyArray<T> {
        let pos = NonZero::new(self.position()).unwrap();

        assert_eq!(self.lazy_state, LazyState::NoNode);
        self.lazy_state = LazyState::NodeStart(pos);
        let len = values.into_iter().map(|value| encode(self, value)).count();
        self.lazy_state = LazyState::NoNode;

        assert!(pos.get() <= self.position());

        LazyArray::from_position_and_num_elems(pos, len)
    }

    fn encode_symbol_or_byte_symbol(
        &mut self,
        index: u32,
        emit_str_or_byte_str: impl Fn(&mut Self),
    ) {
        // if symbol/byte symbol is predefined, emit tag and symbol index
        if Symbol::is_predefined(index) {
            self.opaque.emit_u8(SYMBOL_PREDEFINED);
            self.opaque.emit_u32(index);
        } else {
            // otherwise write it as string or as offset to it
            match self.symbol_index_table.entry(index) {
                Entry::Vacant(o) => {
                    self.opaque.emit_u8(SYMBOL_STR);
                    let pos = self.opaque.position();
                    o.insert(pos);
                    emit_str_or_byte_str(self);
                }
                Entry::Occupied(o) => {
                    let x = *o.get();
                    self.emit_u8(SYMBOL_OFFSET);
                    self.emit_usize(x);
                }
            }
        }
    }

    fn encode_def_path_table(&mut self) {
        let definitions = if self.early_bodies.is_some() {
            self.tcx.definitions_after_interfaces()
        } else {
            self.tcx.definitions()
        };
        self.with_record_mode(RecordMode::None, |this| {
            if this.is_proc_macro {
                for def_id in std::iter::once(CRATE_DEF_ID)
                    .chain(this.tcx.resolutions(()).proc_macros.iter().copied())
                {
                    let def_key = this.lazy(definitions.def_key(def_id));
                    let def_path_hash = definitions.def_path_hash(def_id);
                    this.tables.def_keys.set_some_unhashed(def_id.local_def_index, def_key);
                    this.tables
                        .def_path_hashes
                        .set_unhashed(def_id.local_def_index, def_path_hash.local_hash().as_u64());
                }
            } else {
                for (def_index, def_key, def_path_hash) in
                    definitions.enumerated_keys_and_path_hashes()
                {
                    let def_key = this.lazy(def_key);
                    this.tables.def_keys.set_some_unhashed(def_index, def_key);
                    this.tables
                        .def_path_hashes
                        .set_unhashed(def_index, def_path_hash.local_hash().as_u64());
                }
            }
        });
    }

    fn encode_def_path_hash_map(&mut self) -> Unhashed<LazyValue<DefPathHashMapRef<'static>>> {
        let value = self
            .lazy(DefPathHashMapRef::BorrowedFromTcx(self.tcx.def_path_hash_to_def_index_map()));
        Unhashed(value)
    }

    fn encode_source_map(
        &mut self,
    ) -> (GraphHashed<LazyTable<u32, Option<LazyValue<SourceFile>>>>, FxIndexSet<usize>) {
        let source_map_position = self.position();
        if let Some(builder) = &mut self.metadata_prefix_manifest {
            // Prefix reuse starts with a fresh encoder. Emit the suffix with
            // the same symbol shorthands in a full encoding, even when the
            // crate name also occurred earlier as an item or dependency.
            self.symbol_index_table = FxHashMap::default();
            builder.manifest.prefix_position = source_map_position;
            builder.manifest.source_files.clear();
        }
        let source_map = self.tcx.sess.source_map();
        let all_source_files = source_map.files();

        // By replacing the `Option` with `None`, we ensure that we can't
        // accidentally serialize any more `Span`s after the source map encoding
        // is done.
        let required_source_files = self.required_source_files.take().unwrap();

        let mut adapted = TableBuilder::<RDRHashNone<_>, _, _>::default();

        let local_crate_stable_id = self.tcx.stable_crate_id(LOCAL_CRATE);

        // Only serialize `SourceFile`s that were used during the encoding of a `Span`.
        //
        // The order in which we encode source files is important here: the on-disk format for
        // `Span` contains the index of the corresponding `SourceFile`.
        for (on_disk_index, &source_file_index) in required_source_files.iter().enumerate() {
            let source_file = &all_source_files[source_file_index];
            // Don't serialize imported `SourceFile`s, unless we're in a proc-macro crate.
            assert!(!source_file.is_imported() || self.is_proc_macro);

            // At export time we expand all source file paths to absolute paths because
            // downstream compilation sessions can have a different compiler working
            // directory, so relative paths from this or any other upstream crate
            // won't be valid anymore.
            //
            // At this point we also erase the actual on-disk path and only keep
            // the remapped version -- as is necessary for reproducible builds.
            let mut adapted_source_file = (**source_file).clone();

            match source_file.name {
                FileName::Real(ref original_file_name) => {
                    let mut adapted_file_name = original_file_name.clone();
                    if source_file.name.has_worktree_source_path() {
                        let _ =
                            self.tcx.env_var_os(sym::ohm_worktree_source_paths.as_str().as_ref());
                    }
                    adapted_file_name.update_for_crate_metadata();
                    adapted_source_file.name = FileName::Real(adapted_file_name);
                }
                _ => {
                    // expanded code, not from a file
                }
            };

            // We're serializing this `SourceFile` into our crate metadata,
            // so mark it as coming from this crate.
            // This also ensures that we don't try to deserialize the
            // `CrateNum` for a proc-macro dependency - since proc macro
            // dependencies aren't loaded when we deserialize a proc-macro,
            // trying to remap the `CrateNum` would fail.
            if self.is_proc_macro {
                adapted_source_file.cnum = LOCAL_CRATE;
            }

            // Update the `StableSourceFileId` to make sure it incorporates the
            // id of the current crate. This way it will be unique within the
            // crate graph during downstream compilation sessions.
            adapted_source_file.stable_id = StableSourceFileId::from_filename_for_export(
                &adapted_source_file.name,
                local_crate_stable_id,
            );

            let on_disk_index: u32 =
                on_disk_index.try_into().expect("cannot export more than U32_MAX files");
            adapted.set_some_unhashed(on_disk_index, self.lazy(&adapted_source_file));
            if let Some(builder) = &mut self.metadata_prefix_manifest {
                builder.dependency_hashes.record_source(source_file);
                let layout = source_file_layout_fingerprint(self.tcx, source_file);
                builder.manifest.source_files.push((source_file.stable_id, layout));
            }
        }

        (adapted.encode(self), required_source_files)
    }

    /// Finish the private SVH at the boundary between the hashed root and the filename trailer.
    fn finish_crate_hash(&mut self) -> Svh {
        // By default the crate hash (SVH) is derived from the encoded metadata bytes. With
        // `-Z metadata-crate-hash=no` we instead store the legacy HIR-based hash, which the
        // `crate_hash` query computes directly without consulting `local_crate_hash`.
        let hash = if self.tcx.sess.opts.unstable_opts.metadata_crate_hash {
            self.opaque.flush();
            Svh::new(Fingerprint::from_le_bytes(
                self.metadata_hasher.lock().unwrap().finish_128().to_le_bytes(),
            ))
        } else {
            self.tcx.crate_hash(LOCAL_CRATE)
        };
        self.tcx.untracked().local_crate_hash.set(hash).expect("local_crate_hash set twice");
        hash
    }

    fn encode_unhashed_crate_root(&mut self) -> usize {
        // Indexed by dependency `CrateNum`, matching the numbering `encode_crate_deps` uses.
        // Slot 0 (`LOCAL_CRATE`) is filler; this crate's own value is `extra_filename`.
        let deps = if self.is_proc_macro { &[][..] } else { self.tcx.crates(()) };
        // Preserve the encoding of (String, IndexVec<CrateNum, String>).
        let root = self.position();
        self.emit_str(&self.tcx.sess.opts.cg.extra_filename);
        self.emit_usize(1 + deps.len());
        self.emit_str("");
        for (i, &cnum) in deps.iter().enumerate() {
            assert_eq!(i + 1, cnum.as_usize());
            self.emit_str(self.tcx.extra_filename(cnum));
        }

        // Place these private tables after the unhashed root, where older readers
        // stop decoding. The consumer derives the effective layout seed from
        // the canonical path, which requires the default producer seed.
        if !self.is_proc_macro
            && self.tcx.sess.opts.unstable_opts.layout_seed.is_none()
            && let Some((id, prefix, tail, indices)) =
                self.tcx.untracked().definitions.freeze().exported_incremental_paths()
        {
            self.emit_raw_bytes(super::INCREMENTAL_PATHS);
            id.encode(self);
            self.emit_usize(prefix.len() + tail.len());
            self.emit_raw_bytes(prefix);
            self.emit_raw_bytes(tail);
            DefPathHashMapRef::BorrowedFromTcx(indices).encode(self);
        }
        if !self.generic_export_positions.is_empty() {
            self.emit_raw_bytes(super::GENERIC_EXPORT_INDEX);
            let positions = std::mem::take(&mut self.generic_export_positions);
            self.emit_raw_bytes(positions.as_flattened());
        }
        root
    }

    fn encode_crate_root<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> (LazyValue<CrateRoot>, usize, CrateHashes) {
        assert_eq!(M::HASH_PUBLIC_API, hcx.enabled());

        let tcx = self.tcx;
        let mut stats: Vec<(&'static str, usize)> = Vec::with_capacity(32);

        macro_rules! stat {
            ($label:literal, $f:expr) => {{
                let orig_pos = self.position();
                let res = $f();
                stats.push(($label, self.position() - orig_pos));
                res
            }};
        }

        // We have already encoded some things. Get their combined size from the current position.
        stats.push(("preamble", self.position()));

        if let Some(builder) = &mut self.metadata_prefix_manifest
            && dependency_hash_refresh_allowed(tcx)
            && MetadataPrefixManifest::clear_for_dependency_hashes(tcx.incr_comp_session)
        {
            builder.dependency_hashes = DependencyHashMode::refreshable(tcx);
        }

        let externally_implementable_items = stat!("externally-implementable-items", || self
            .encode_externally_implementable_items(hcx));

        let (crate_deps, dylib_dependency_formats) = stat!("dep", || (
            self.encode_crate_deps(hcx),
            self.encode_dylib_dependency_formats(hcx)
        ));

        let lib_features = stat!("lib-features", || self.encode_lib_features(hcx));

        let stability_implications =
            stat!("stability-implications", || self.encode_stability_implications(hcx));

        let (lang_items, lang_items_missing) = stat!("lang-items", || {
            (self.encode_lang_items(hcx), self.encode_lang_items_missing(hcx))
        });

        let stripped_cfg_items = stat!("stripped-cfg-items", || self.encode_stripped_cfg_items());

        let diagnostic_items = stat!("diagnostic-items", || self.encode_diagnostic_items(hcx));

        let canonical_symbols = stat!("canonical-symbols", || self.encode_canonical_symbols(hcx));

        let fake_doc_items = stat!("fake-doc-items", || self.encode_fake_doc_items(hcx));

        let native_libraries = stat!("native-libs", || self.encode_native_libraries(hcx));

        let foreign_modules = stat!("foreign-modules", || self.encode_foreign_modules(hcx));

        _ = stat!("def-path-table", || self.encode_def_path_table());

        // Encode the def IDs of traits, for rustdoc and diagnostics.
        let traits = stat!("traits", || self.encode_traits(hcx));

        // Encode the def IDs of impls, for coherence checking.
        let policy = if M::PUBLIC_API_FORMAT && !self.is_proc_macro {
            private_impl_policy(self.tcx)
        } else {
            PrivateImpls::None
        };
        let impls = stat!("impls", || self.encode_impls(hcx, policy));

        let incoherent_impls = stat!("incoherent-impls", || self.encode_incoherent_impls(hcx));

        _ = stat!("mir", || self.encode_mir(hcx));

        let pending = stat!("def-ids", || self.encode_def_ids(hcx, policy));

        let interpret_alloc_index = stat!("interpret-alloc-index", || {
            // At this point all other sources of allocations, including cross-crate
            // CTFE MIR and other statics, have registered their AllocIds. Only a
            // short prefix of independent interpreter memory can precede this graph.
            let candidate = pending
                .and_then(|id| static_graph::Graph::candidate(tcx, id, &self.interpret_allocs));
            let start = self.position();
            if !M::HASH_PUBLIC_API
                && let Some(input @ (id, _, _)) = candidate
                && let Some((graph, positions)) =
                    static_graph::Graph::replay(tcx, input, start, |data| self.emit_raw_bytes(data))
            {
                info!(target: "ohm_metadata_reuse", ?id, "reusing a static allocation graph");
                let root = LazyValue::from_position(NonZero::new(start).unwrap());
                self.tables.eval_static_initializer.set(id.index, Some(root));
                self.static_graph = Some(graph);
                return GraphHashed(self.lazy_array(positions));
            }
            if let Some(id) = pending {
                self.encode_static_initializer(id, hcx);
            }
            let mut interpret_alloc_index = Vec::new();
            let mut n = 0;
            trace!("beginning to encode alloc ids");
            loop {
                let new_n = self.interpret_allocs.len();
                // if we have found new ids, serialize those, too
                if n == new_n {
                    // otherwise, abort
                    break;
                }
                trace!("encoding {} further alloc ids", new_n - n);
                for idx in n..new_n {
                    let id = self.interpret_allocs[idx];
                    let pos = self.position() as u64;
                    interpret_alloc_index.push(pos);
                    self.with_record_mode(RecordMode::From(id.into()), |this| {
                        interpret::specialized_encode_alloc_id(this, tcx, id);
                    });
                }
                n = new_n;
            }
            if let Some(input) = candidate {
                self.static_graph = static_graph::Graph::capture(
                    tcx,
                    input,
                    start,
                    self.position(),
                    &self.interpret_allocs,
                    &interpret_alloc_index,
                );
            }
            GraphHashed(self.lazy_array(interpret_alloc_index))
        });

        // Encode the proc macro data. This affects `tables`, so we need to do this before we
        // encode the tables. This overwrites def_keys, so it must happen after
        // encode_def_path_table.
        let proc_macro_data = stat!("proc-macro-data", || self.encode_proc_macros(hcx));

        let debugger_visualizers =
            stat!("debugger-visualizers", || self.encode_debugger_visualizers(hcx));

        let exportable_items = stat!("exportable-items", || self.encode_exportable_items(hcx));

        let stable_order_of_exportable_impls =
            stat!("exportable-items", || self.encode_stable_order_of_exportable_impls(hcx));

        // Encode exported symbols info. This is prefetched in `encode_metadata`.
        let (exported_non_generic_symbols, exported_generic_symbols) =
            stat!("exported-symbols", || (
                self.encode_exported_symbols(tcx.exported_non_generic_symbols(LOCAL_CRATE)),
                self.encode_exported_generic_symbols(
                    tcx.exported_generic_symbols(LOCAL_CRATE),
                    hcx,
                ),
            ));

        let has_generic_symbols_for_c_linker =
            proc_macro_data.is_none() && tcx.has_generic_symbols_for_c_linker(LOCAL_CRATE);

        if M::PUBLIC_API_FORMAT {
            for (symbol, info) in tcx.exported_non_generic_symbols(LOCAL_CRATE) {
                // An extern item implementation exports the symbol for its declaration,
                // which can belong to a dependency. These tables index local definitions.
                let ExportedSymbol::NonGeneric(id) = symbol else { continue };
                let Some(def_id) = id.as_local() else { continue };
                if matches!(info, SymbolExportInfo { level: SymbolExportLevel::C, .. }) {
                    self.tables
                        .is_reachable_non_generic_with_export_level_c
                        .set_local_hashed(def_id, true, hcx);
                }
                self.tables.is_reachable_non_generic.set_local_hashed(def_id, true, hcx);
            }
        }

        let tables = stat!("tables", || std::mem::take(&mut self.tables).encode(self));

        // Encode the hygiene data.
        // IMPORTANT: this *must* be the last thing that we encode (other than `SourceMap`). The
        // process of encoding other items (e.g. `optimized_mir`) may cause us to load data from
        // the incremental cache. If this causes us to deserialize a `Span`, then we may load
        // additional `SyntaxContext`s into the global `HygieneData`. Therefore, we need to encode
        // the hygiene data last to ensure that we encode any `SyntaxContext`s that might be used.
        let (syntax_contexts, expn_data, expn_hashes) =
            stat!("hygiene", || self.encode_hygiene(hcx));

        let def_path_hash_map = stat!("def-path-hash-map", || self.encode_def_path_hash_map());

        // Encode source_map. This needs to be done last, because encoding `Span`s tells us which
        // `SourceFiles` we actually need to encode.
        let (source_map, source_files) = stat!("source-map", || self.encode_source_map());
        let target_modifiers = stat!("target-modifiers", || self.encode_target_modifiers(hcx));
        let denied_partial_mitigations = stat!("denied-partial-mitigations", || self
            .encode_enabled_denied_partial_mitigations(hcx));

        let attrs = tcx.hir_krate_attrs();
        let crate_root = HashableCrateRoot {
            header: HashableCrateHeader {
                name: tcx.crate_name(LOCAL_CRATE),
                triple: tcx.sess.opts.target_triple.clone(),
                is_proc_macro_crate: proc_macro_data.is_some(),
                is_stub: false,
            },
            extra_filename: tcx.sess.opts.cg.extra_filename.clone(),
            stable_crate_id: tcx.def_path_hash(LOCAL_CRATE.as_def_id()).stable_crate_id(),
            required_panic_strategy: if self.early_bodies.is_some() {
                None
            } else {
                tcx.required_panic_strategy(LOCAL_CRATE)
            },
            panic_in_drop_strategy: tcx.sess.opts.unstable_opts.panic_in_drop,
            edition: tcx.sess.edition(),
            has_global_allocator: tcx.has_global_allocator(LOCAL_CRATE),
            has_alloc_error_handler: tcx.has_alloc_error_handler(LOCAL_CRATE),
            has_panic_handler: tcx.has_panic_handler(LOCAL_CRATE),
            has_default_lib_allocator: find_attr!(attrs, DefaultLibAllocator),
            externally_implementable_items,
            proc_macro_data: NoneIfHashed { value: proc_macro_data },
            debugger_visualizers,
            compiler_builtins: find_attr!(attrs, CompilerBuiltins),
            needs_allocator: find_attr!(attrs, NeedsAllocator),
            needs_panic_runtime: find_attr!(attrs, NeedsPanicRuntime),
            no_builtins: find_attr!(attrs, NoBuiltins),
            panic_runtime: find_attr!(attrs, PanicRuntime),
            profiler_runtime: find_attr!(attrs, ProfilerRuntime),
            symbol_mangling_version: tcx.sess.opts.get_symbol_mangling_version(),

            crate_deps,
            dylib_dependency_formats,
            lib_features,
            stability_implications,
            lang_items,
            diagnostic_items,
            canonical_symbols,
            fake_doc_items,
            lang_items_missing,
            stripped_cfg_items,
            native_libraries,
            foreign_modules,
            source_map,
            target_modifiers,
            denied_partial_mitigations,
            traits,
            impls,
            incoherent_impls,
            exportable_items,
            stable_order_of_exportable_impls,
            exported_non_generic_symbols,
            exported_generic_symbols,
            has_generic_symbols_for_c_linker,
            interpret_alloc_index,
            tables,
            syntax_contexts,
            expn_data,
            expn_hashes,
            def_path_hash_map,
            specialization_enabled_in: tcx.specialization_enabled_in(LOCAL_CRATE),
            public_api_hash_opt_enabled: M::PUBLIC_API_FORMAT,
        };
        let (crate_root, public_hash) =
            stat!("public hashes", || crate_root.into_crate_root(self, hcx));

        let root = stat!("final", || { self.lazy(crate_root) });

        let hash = self.finish_crate_hash();
        let unhashed = stat!("final", || self.encode_unhashed_crate_root());

        let total_bytes = self.position();

        let computed_total_bytes: usize = stats.iter().map(|(_, size)| size).sum();
        assert_eq!(total_bytes, computed_total_bytes);

        if tcx.sess.opts.unstable_opts.meta_stats {
            use std::fmt::Write;

            self.opaque.flush();

            // Rewind and re-read all the metadata to count the zero bytes we wrote.
            let pos_before_rewind = self.opaque.file().stream_position().unwrap();
            let mut zero_bytes = 0;
            self.opaque.file().rewind().unwrap();
            let file = std::io::BufReader::new(self.opaque.file());
            for e in file.bytes() {
                if e.unwrap() == 0 {
                    zero_bytes += 1;
                }
            }
            assert_eq!(self.opaque.file().stream_position().unwrap(), pos_before_rewind);

            stats.sort_by_key(|&(_, usize)| usize);
            stats.reverse(); // bigger items first

            let prefix = "meta-stats";
            let perc = |bytes| (bytes * 100) as f64 / total_bytes as f64;

            let section_w = 23;
            let size_w = 10;
            let banner_w = 64;

            // We write all the text into a string and print it with a single
            // `eprint!`. This is an attempt to minimize interleaved text if multiple
            // rustc processes are printing macro-stats at the same time (e.g. with
            // `RUSTFLAGS='-Zmeta-stats' cargo build`). It still doesn't guarantee
            // non-interleaving, though.
            let mut s = String::new();
            _ = writeln!(s, "{prefix} {}", "=".repeat(banner_w));
            _ = writeln!(s, "{prefix} METADATA STATS: {}", tcx.crate_name(LOCAL_CRATE));
            _ = writeln!(s, "{prefix} {:<section_w$}{:>size_w$}", "Section", "Size");
            _ = writeln!(s, "{prefix} {}", "-".repeat(banner_w));
            for (label, size) in stats {
                _ = writeln!(
                    s,
                    "{prefix} {:<section_w$}{:>size_w$} ({:4.1}%)",
                    label,
                    usize_with_underscores(size),
                    perc(size)
                );
            }
            _ = writeln!(s, "{prefix} {}", "-".repeat(banner_w));
            _ = writeln!(
                s,
                "{prefix} {:<section_w$}{:>size_w$} (of which {:.1}% are zero bytes)",
                "Total",
                usize_with_underscores(total_bytes),
                perc(zero_bytes)
            );
            _ = writeln!(s, "{prefix} {}", "=".repeat(banner_w));
            eprint!("{s}");
        }

        // Green marking stops at the first red edge. Record all fields that the prefix must
        // preserve before the inputs whose bytes or source maps can be refreshed.
        if M::PUBLIC_API_FORMAT
            && tcx.dep_graph.is_fully_enabled()
            && tcx.sess.opts.unstable_opts.metadata_crate_hash
        {
            let _ = tcx.ohm_metadata_input_hashes(());
        }
        track_metadata_source_files(tcx, source_files);
        (
            root,
            unhashed,
            CrateHashes { private_hash: hash, public_hash: public_hash.unwrap_or(hash) },
        )
    }
}

struct AnalyzeAttrState {
    is_exported: bool,
    is_doc_hidden: bool,
}

enum DeclarationHash {
    Text(Fingerprint),
    DocContinuation,
}

/// Returns whether an attribute needs to be recorded in metadata, that is, if it's usable and
/// useful in downstream crates. Local-only attributes are an obvious example, but some
/// rustdoc-specific attributes can equally be of use while documenting the current crate only.
///
/// Removing these superfluous attributes speeds up compilation by making the metadata smaller.
///
/// Note: the `is_exported` parameter is used to cache whether the given `DefId` has a public
/// visibility: this is a piece of data that can be computed once per defid, and not once per
/// attribute. Some attributes would only be usable downstream if they are public.
#[inline]
fn analyze_attr(attr: &rustc_attr_ir::Attribute, state: &mut AnalyzeAttrState) -> bool {
    let mut should_encode = false;
    if let rustc_attr_ir::Attribute::Parsed(p) = attr
        && p.encode_cross_crate() == EncodeCrossCrate::No
    {
        // Attributes not marked encode-cross-crate don't need to be encoded for downstream crates.
    } else if let Some(name) = attr.name()
        && [sym::warn, sym::allow, sym::expect, sym::forbid, sym::deny].contains(&name)
    {
        // Lint attributes don't need to be encoded for downstream crates.
        // FIXME remove this when #152369 is re-merged
    } else if let rustc_attr_ir::Attribute::Parsed(AttributeKind::DocComment { .. }) = attr {
        // We keep all doc comments reachable to rustdoc because they might be "imported" into
        // downstream crates if they use `#[doc(inline)]` to copy an item's documentation into
        // their own.
        if state.is_exported {
            should_encode = true;
        }
    } else if let rustc_attr_ir::Attribute::Parsed(AttributeKind::Doc(d)) = attr {
        should_encode = true;
        if d.hidden.is_some() {
            state.is_doc_hidden = true;
        }
    } else {
        should_encode = true;
    }
    should_encode
}

/// Trivial const arguments have definition IDs but no cross-crate metadata entries.
fn should_encode_local_definition(tcx: TyCtxt<'_>, def_id: LocalDefId, def_kind: DefKind) -> bool {
    if def_kind != DefKind::AnonConst {
        return true;
    }

    !matches!(
        tcx.hir_node_by_def_id(def_id),
        hir::Node::ConstArg(_)
            | hir::Node::Infer(hir::InferArg { kind: hir::InferArgKind::Const, .. })
    )
}

/// Reconstructs the exact definition and identifier locations copied from previous metadata.
fn metadata_definition_span_fingerprint(tcx: TyCtxt<'_>) -> Option<(usize, Fingerprint)> {
    let mut count = 0;
    let mut hasher = StableHasher::new();
    let early_bodies = early::enabled(tcx).then(|| early::interface_bodies(tcx));
    let macro_artifacts = tcx.sess.opts.unstable_opts.ohm_metadata_macro_reuse;

    for local_id in metadata_definitions(tcx, early_bodies.as_ref()) {
        let def_kind = tcx.def_kind(local_id);
        if !should_encode_local_definition(tcx, local_id, def_kind) || !should_encode_span(def_kind)
        {
            continue;
        }

        let def_id = local_id.to_def_id();
        hash_definition_span(
            tcx,
            def_id,
            Some(tcx.def_span(local_id)),
            false,
            &mut count,
            &mut hasher,
        );
        hash_definition_span(
            tcx,
            def_id,
            tcx.def_ident_span(def_id),
            true,
            &mut count,
            &mut hasher,
        );
        if macro_artifacts
            && matches!(def_kind, DefKind::Macro(_))
            && tcx.effective_visibilities(()).is_exported(local_id)
            && !hash_macro_token_spans(tcx, local_id, &mut count, &mut hasher)
        {
            return None;
        }
    }

    Some((count, hasher.finish()))
}

fn metadata_definitions(
    tcx: TyCtxt<'_>,
    early_bodies: Option<&FxHashSet<LocalDefId>>,
) -> Vec<LocalDefId> {
    let mut definitions: Vec<_> = if early_bodies.is_some() {
        tcx.iter_local_def_id_after_interfaces().collect()
    } else {
        tcx.iter_local_def_id().collect()
    };
    if let Some(bodies) = early_bodies {
        definitions.retain(|&local_id| {
            early::enclosing_body(tcx, local_id).is_none_or(|body| bodies.contains(&body))
        });
    }
    definitions
}

fn should_encode_span(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Mod
        | DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Trait
        | DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::TraitAlias
        | DefKind::AssocTy
        | DefKind::TyParam
        | DefKind::ConstParam
        | DefKind::LifetimeParam
        | DefKind::Fn
        | DefKind::Const
        | DefKind::Static { .. }
        | DefKind::Ctor(..)
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::Macro(_)
        | DefKind::ExternCrate
        | DefKind::Use
        | DefKind::AnonConst
        | DefKind::OpaqueTy
        | DefKind::Field
        | DefKind::Impl { .. }
        | DefKind::Closure
        | DefKind::SyntheticCoroutineBody => true,
        DefKind::ForeignMod | DefKind::GlobalAsm | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_attrs(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Mod
        | DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Trait
        | DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::TraitAlias
        | DefKind::AssocTy
        | DefKind::Fn
        | DefKind::Const
        | DefKind::Static { nested: false, .. }
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::Macro(_)
        | DefKind::Field
        | DefKind::ConstParam
        | DefKind::Impl { .. } => true,
        // Encoding attrs for `Use` items allows `#[doc(hidden)]` on re-exports
        // to be read cross-crate, which is needed for diagnostic path selection
        // in `visible_parent_map`. See #153477.
        DefKind::Use => true,
        // Tools may want to be able to detect their tool lints on
        // closures from upstream crates, too. This is used by
        // https://github.com/model-checking/kani and is not a performance
        // or maintenance issue for us.
        DefKind::Closure => true,
        DefKind::SyntheticCoroutineBody => false,
        DefKind::TyParam
        | DefKind::Ctor(..)
        | DefKind::ExternCrate
        | DefKind::ForeignMod
        | DefKind::AnonConst
        | DefKind::OpaqueTy
        | DefKind::LifetimeParam
        | DefKind::Static { nested: true, .. }
        | DefKind::GlobalAsm
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_expn_that_defined(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Mod
        | DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Trait
        | DefKind::Impl { .. } => true,
        DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::TraitAlias
        | DefKind::AssocTy
        | DefKind::TyParam
        | DefKind::Fn
        | DefKind::Const
        | DefKind::ConstParam
        | DefKind::Static { .. }
        | DefKind::Ctor(..)
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::Macro(_)
        | DefKind::ExternCrate
        | DefKind::Use
        | DefKind::ForeignMod
        | DefKind::AnonConst
        | DefKind::OpaqueTy
        | DefKind::Field
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::Closure
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_visibility(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Mod
        | DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Trait
        | DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::TraitAlias
        | DefKind::AssocTy
        | DefKind::Fn
        | DefKind::Const
        | DefKind::Static { nested: false, .. }
        | DefKind::Ctor(..)
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::Macro(..)
        | DefKind::Field => true,
        DefKind::Use
        | DefKind::ForeignMod
        | DefKind::TyParam
        | DefKind::ConstParam
        | DefKind::LifetimeParam
        | DefKind::AnonConst
        | DefKind::Static { nested: true, .. }
        | DefKind::OpaqueTy
        | DefKind::GlobalAsm
        | DefKind::Impl { .. }
        | DefKind::Closure
        | DefKind::ExternCrate
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_stability(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Mod
        | DefKind::Ctor(..)
        | DefKind::Variant
        | DefKind::Field
        | DefKind::Struct
        | DefKind::AssocTy
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::TyParam
        | DefKind::ConstParam
        | DefKind::Static { .. }
        | DefKind::Const
        | DefKind::Fn
        | DefKind::ForeignMod
        | DefKind::TyAlias
        | DefKind::OpaqueTy
        | DefKind::Enum
        | DefKind::Union
        | DefKind::Impl { .. }
        | DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Macro(..)
        | DefKind::ForeignTy => true,
        DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::AnonConst
        | DefKind::GlobalAsm
        | DefKind::Closure
        | DefKind::ExternCrate
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

/// Whether we should encode MIR. Return a pair, resp. for CTFE and for LLVM.
///
/// Computing, optimizing and encoding the MIR is a relatively expensive operation.
/// We want to avoid this work when not required. Therefore:
/// - we only compute `mir_for_ctfe` on items with const-eval semantics;
/// - we skip `optimized_mir` for check runs.
/// - we only encode `optimized_mir` that could be generated in other crates, that is, a code that
///   is either generic or has inline hint, and is reachable from the other crates (contained
///   in reachable set).
///
/// Note: Reachable set describes definitions that might be generated or referenced from other
/// crates and it can be used to limit optimized MIR that needs to be encoded. On the other hand,
/// the reachable set doesn't have much to say about which definitions might be evaluated at compile
/// time in other crates, so it cannot be used to omit CTFE MIR. For example, `f` below is
/// unreachable and yet it can be evaluated in other crates:
///
/// ```
/// const fn f() -> usize { 0 }
/// pub struct S { pub a: [usize; f()] }
/// ```
fn should_encode_mir(
    tcx: TyCtxt<'_>,
    reachable_set: &LocalDefIdSet,
    def_id: LocalDefId,
) -> (bool, bool) {
    let encode_coroutine_mir =
        tcx.codegen_output_mode(()).0 || tcx.sess.opts.unstable_opts.always_encode_mir;
    match tcx.def_kind(def_id) {
        // instance_mir uses mir_for_ctfe rather than optimized_mir for constructors
        DefKind::Ctor(_, _) => (true, false),
        // Constants
        DefKind::AnonConst | DefKind::AssocConst | DefKind::Const => (true, false),
        // Coroutine layout and drop kind are encoded separately. Their executable
        // bodies are only needed for codegen, MIR output, or explicit MIR export.
        DefKind::Closure if tcx.is_coroutine(def_id.to_def_id()) => (false, encode_coroutine_mir),
        DefKind::SyntheticCoroutineBody => (false, encode_coroutine_mir),
        // Full-fledged functions + closures
        DefKind::AssocFn | DefKind::Fn | DefKind::Closure => {
            let opt = tcx.sess.opts.unstable_opts.always_encode_mir
                || (tcx.codegen_output_mode(()).0
                    && reachable_set.contains(&def_id)
                    && (tcx.generics_of(def_id).requires_monomorphization(tcx)
                        || tcx.cross_crate_inlinable(def_id)));
            // Comptime fns do not have optimized MIR at all.
            let opt =
                opt && !matches!(tcx.constness(def_id), hir::Constness::Const { always: true });
            // The function has a `const` modifier or is in a `const trait`.
            let is_const_fn = tcx.is_const_fn(def_id.to_def_id());
            (is_const_fn, opt)
        }
        // The others don't have MIR.
        _ => (false, false),
    }
}

fn should_encode_variances<'tcx>(tcx: TyCtxt<'tcx>, def_id: DefId, def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::OpaqueTy
        | DefKind::Fn
        | DefKind::Ctor(..)
        | DefKind::AssocFn => true,
        DefKind::AssocTy => {
            // Only encode variances for RPITITs (for traits)
            matches!(tcx.opt_rpitit_info(def_id), Some(ty::ImplTraitInTraitData::Trait { .. }))
        }
        DefKind::Mod
        | DefKind::Variant
        | DefKind::Field
        | DefKind::AssocConst
        | DefKind::TyParam
        | DefKind::ConstParam
        | DefKind::Static { .. }
        | DefKind::Const
        | DefKind::ForeignMod
        | DefKind::TyAlias
        | DefKind::Impl { .. }
        | DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Macro(..)
        | DefKind::ForeignTy
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::AnonConst
        | DefKind::GlobalAsm
        | DefKind::Closure
        | DefKind::ExternCrate
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_generics(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Trait
        | DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::TraitAlias
        | DefKind::AssocTy
        | DefKind::Fn
        | DefKind::Const
        | DefKind::Static { .. }
        | DefKind::Ctor(..)
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::AnonConst
        | DefKind::OpaqueTy
        | DefKind::Impl { .. }
        | DefKind::Field
        | DefKind::TyParam
        | DefKind::Closure
        | DefKind::SyntheticCoroutineBody => true,
        DefKind::Mod
        | DefKind::ForeignMod
        | DefKind::ConstParam
        | DefKind::Macro(..)
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::ExternCrate
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_type(tcx: TyCtxt<'_>, def_id: LocalDefId, def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Ctor(..)
        | DefKind::Field
        | DefKind::Fn
        | DefKind::Const
        | DefKind::Static { nested: false, .. }
        | DefKind::TyAlias
        | DefKind::ForeignTy
        | DefKind::Impl { .. }
        | DefKind::AssocFn
        | DefKind::AssocConst
        | DefKind::Closure
        | DefKind::ConstParam
        | DefKind::AnonConst
        | DefKind::SyntheticCoroutineBody => true,

        DefKind::OpaqueTy => {
            let origin = tcx.local_opaque_ty_origin(def_id);
            if let hir::OpaqueTyOrigin::FnReturn { parent, .. }
            | hir::OpaqueTyOrigin::AsyncFn { parent, .. } = origin
                && let hir::Node::TraitItem(trait_item) = tcx.hir_node_by_def_id(parent)
                && let (_, hir::TraitFn::Required(..)) = trait_item.expect_fn()
            {
                false
            } else {
                true
            }
        }

        DefKind::AssocTy => {
            let assoc_item = tcx.associated_item(def_id);
            match assoc_item.container {
                ty::AssocContainer::InherentImpl | ty::AssocContainer::TraitImpl(_) => true,
                ty::AssocContainer::Trait => assoc_item.defaultness(tcx).has_value(),
            }
        }
        DefKind::TyParam => {
            let hir::Node::GenericParam(param) = tcx.hir_node_by_def_id(def_id) else { bug!() };
            let hir::GenericParamKind::Type { default, .. } = param.kind else { bug!() };
            default.is_some()
        }

        DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Mod
        | DefKind::ForeignMod
        | DefKind::Macro(..)
        | DefKind::Static { nested: true, .. }
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::ExternCrate
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_fn_sig(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Fn | DefKind::AssocFn | DefKind::Ctor(_, CtorKind::Fn) => true,

        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Field
        | DefKind::Const
        | DefKind::Static { .. }
        | DefKind::Ctor(..)
        | DefKind::TyAlias
        | DefKind::OpaqueTy
        | DefKind::ForeignTy
        | DefKind::Impl { .. }
        | DefKind::AssocConst
        | DefKind::Closure
        | DefKind::ConstParam
        | DefKind::AnonConst
        | DefKind::AssocTy
        | DefKind::TyParam
        | DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Mod
        | DefKind::ForeignMod
        | DefKind::Macro(..)
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::ExternCrate
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_constness(def_kind: DefKind) -> bool {
    match def_kind {
        DefKind::Fn
        | DefKind::AssocFn
        | DefKind::Closure
        | DefKind::Ctor(_, CtorKind::Fn)
        | DefKind::Impl { of_trait: false } => true,

        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Field
        | DefKind::Const
        | DefKind::AssocConst
        | DefKind::AnonConst
        | DefKind::Static { .. }
        | DefKind::TyAlias
        | DefKind::OpaqueTy
        | DefKind::Impl { .. }
        | DefKind::ForeignTy
        | DefKind::ConstParam
        | DefKind::AssocTy
        | DefKind::TyParam
        | DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Mod
        | DefKind::ForeignMod
        | DefKind::Macro(..)
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::ExternCrate
        | DefKind::Ctor(_, CtorKind::Const)
        | DefKind::Variant
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

fn should_encode_const(def_kind: DefKind) -> bool {
    match def_kind {
        // FIXME(mgca): should we remove Const and AssocConst here?
        DefKind::Const | DefKind::AssocConst | DefKind::AnonConst => true,

        DefKind::Struct
        | DefKind::Union
        | DefKind::Enum
        | DefKind::Variant
        | DefKind::Ctor(..)
        | DefKind::Field
        | DefKind::Fn
        | DefKind::Static { .. }
        | DefKind::TyAlias
        | DefKind::OpaqueTy
        | DefKind::ForeignTy
        | DefKind::Impl { .. }
        | DefKind::AssocFn
        | DefKind::Closure
        | DefKind::ConstParam
        | DefKind::AssocTy
        | DefKind::TyParam
        | DefKind::Trait
        | DefKind::TraitAlias
        | DefKind::Mod
        | DefKind::ForeignMod
        | DefKind::Macro(..)
        | DefKind::Use
        | DefKind::LifetimeParam
        | DefKind::GlobalAsm
        | DefKind::ExternCrate
        | DefKind::SyntheticCoroutineBody
        | DefKind::TestBinderConstraints => false,
    }
}

impl<'a, 'tcx, M: MetadataEncoder<'tcx>> EncodeContext<'a, 'tcx, M> {
    /// Opaque macros can resolve names in their defining module, including through
    /// nested macros whose imports are private even to the outer macro.
    fn remove_private_children(&self) -> bool {
        M::PUBLIC_API_FORMAT && !self.tcx.resolutions(()).has_opaque_macros
    }

    /// Encode local items by index. Share the source metadata for bindings
    /// imported unchanged by a glob from another crate.
    fn encode_private_children(
        &mut self,
        def_id: LocalDefId,
        children: impl Iterator<Item = &'tcx ModChild>,
    ) {
        use rustc_middle::middle::resolve::Reexport;

        let mut records = Vec::new();
        let mut globs = FxIndexMap::default();
        for child in children {
            if child.reexport_chain.is_empty() {
                records.push(PrivateChild::Item(child.res.def_id().index));
                continue;
            }
            if let Some(&Reexport::Glob(import)) = child.reexport_chain.first() {
                let group = globs.entry((import, child.vis)).or_insert_with(|| {
                    let tree = match self.tcx.hir_node_by_def_id(import.as_local()?) {
                        hir::Node::Item(hir::Item { kind: hir::ItemKind::Use(tree), .. }) => tree,
                        hir::Node::NestedUseTree(tree) => tree,
                        _ => return None,
                    };
                    let source = tree.prefix.res.type_ns?.opt_def_id()?;
                    if source.is_local() {
                        return None;
                    }
                    let children = self.tcx.module_children(source);
                    let indices = children
                        .iter()
                        .enumerate()
                        .map(|(i, c)| ((c.ident.name, c.ident.span, c.res), i))
                        .collect::<FxHashMap<_, _>>();
                    Some((source, indices, DenseBitSet::new_empty(children.len())))
                });
                if let Some((_, indices, members)) = group
                    && let Some(&i) = indices.get(&(child.ident.name, child.ident.span, child.res))
                {
                    members.insert(i);
                    continue;
                }
            }
            records.push(PrivateChild::Import(child));
        }
        for ((import, vis), group) in globs {
            if let Some((source, _, members)) = group
                && !members.is_empty()
            {
                records.push(PrivateChild::Glob { import, source, vis, members });
            }
        }
        let omitted = self.with_record_mode(RecordMode::None, |ecx| {
            ecx.lazy_array_with(records, |ecx, child| child.encode(ecx))
        });
        self.tables.private_module_children.set_unhashed(def_id.local_def_index, omitted);
    }

    /// Encode children used only for privacy diagnostics outside the public API graph.
    /// Return the remaining children for ordinary name resolution.
    fn partition_module_children(
        &mut self,
        def_id: LocalDefId,
    ) -> impl Iterator<Item = &'tcx ModChild> + use<'tcx, M> + Clone {
        let effective_visibilities = self.tcx.effective_visibilities(());
        let remove_private_children = self.remove_private_children();
        // A public binding in an exported module can be used by its own name,
        // even when an intermediate import (e.g. an extern crate) is private.
        let exported_module = effective_visibilities.is_exported(def_id);
        let is_public = move |child: &&ModChild| {
            !remove_private_children
                || (exported_module && child.vis.is_public())
                // `#[macro_use] extern crate` looks up even private macros at the root.
                || (def_id == CRATE_DEF_ID && child.res.macro_kinds().is_some())
                || is_reachable_mod_child(effective_visibilities, child)
        };
        let children = self.tcx.module_children_local(def_id);
        if remove_private_children {
            self.encode_private_children(def_id, children.iter().filter(|c| !is_public(c)));
        }
        children.iter().filter(is_public)
    }

    /// For a source-written built-in derive, a generated declaration can keep the
    /// expansion's local identity when its enclosing item moves. The local hash
    /// includes the macro definition, call site and expansion disambiguator.
    /// Use it only in the terminal check's declaration fields. Spans in MIR and
    /// macro tokens still reach the complete expansion through the regular graph.
    fn is_source_builtin_derive(&self, id: ExpnId) -> bool {
        use rustc_span::hygiene::{ExpnKind, MacroKind};

        if !self.hash_declaration_text || id == ExpnId::root() || id.as_local().is_none() {
            return false;
        }
        let data = id.expn_data();
        if !data.call_site.ctxt().is_root() || !data.def_site.ctxt().is_root() {
            return false;
        }
        match data.kind {
            // The original item comes from the attribute. Each generated impl
            // comes from the corresponding derive invocation within it.
            ExpnKind::Macro(MacroKind::Attr, sym::derive) if data.parent == ExpnId::root() => {}
            ExpnKind::Macro(MacroKind::Derive, _) => {
                let parent = data.parent.expn_data();
                if parent.parent != ExpnId::root()
                    || !matches!(parent.kind, ExpnKind::Macro(MacroKind::Attr, sym::derive))
                    || !parent.call_site.ctxt().is_root()
                {
                    return false;
                }
            }
            _ => return false,
        }
        let Some(def_id) = data.macro_def_id else { return false };
        !def_id.is_local() && find_attr!(self.tcx, def_id, RustcBuiltinMacro { .. })
    }

    fn derive_context_hash(&self, ctxt: SyntaxContext) -> Option<Fingerprint> {
        if !self.hash_declaration_text || ctxt.is_root() {
            return None;
        }
        // SyntaxContext::stable_hash includes the outer mark and its transparency.
        // A single mark is the complete context of a source-written derive.
        let mut parent = ctxt;
        let id = parent.remove_mark();
        if !parent.is_root() || !self.is_source_builtin_derive(id) {
            return None;
        }
        Some(self.tcx.with_stable_hashing_context(|mut hcx| {
            let mut hash = StableHasher::new();
            ctxt.stable_hash(&mut hcx, &mut hash);
            hash.finish()
        }))
    }

    /// A terminal binary check can keep its success if only the locations of ordinary
    /// declaration tokens moved. Keep their spelling and file identity in its freshness key,
    /// and retain the exact spans in metadata for compiler queries and diagnostics.
    fn declaration_text(&mut self, span: Span) -> Option<Fingerprint> {
        if span.is_dummy() {
            return None;
        }
        let data = span.data();
        self.update_source_file(data.lo);
        let file = &self.source_file_cache.0;
        if !file.contains(data.hi) {
            return None;
        }
        let lo = file.relative_position(data.lo).0;
        let hi = file.relative_position(data.hi).0;
        let text = file.src.as_ref()?.get(lo as usize..hi as usize)?;
        let mut hasher = StableHasher::new();
        file.stable_id.hash(&mut hasher);
        text.hash(&mut hasher);
        if !data.ctxt.is_root() {
            self.derive_context_hash(data.ctxt)?.hash(&mut hasher);
        }
        if let Some(builder) = &mut self.metadata_prefix_manifest {
            builder.protect_source_range(file.stable_id, lo, hi, || {
                Some(metadata_fingerprint(text.as_bytes()))
            });
        }
        Some(hasher.finish())
    }

    /// Store the exact coordinates and text of ordinary identifiers and doc comments
    /// separately. Both graphs still use the original span for every other purpose.
    fn ordinary_declaration(
        &mut self,
        id: DefId,
        span: Span,
        attr: Option<(usize, &rustc_attr_ir::Attribute)>,
    ) -> Option<Fingerprint> {
        if !self.hash_declaration_text && !(self.dual_check && span.ctxt().is_root()) {
            return None;
        }
        let text = self.declaration_text(span)?;
        if self.dual_check {
            let location = self.tcx.with_stable_hashing_context(|hcx| {
                let mut hcx = hcx.hash_spans_as_parentless();
                let mut hasher = StableHasher::new();
                // Attribute content can differ from the source of a macro-provided span.
                // Bind both to the owner, even for doc continuations omitted by the hint.
                (id, span, attr).stable_hash(&mut hcx, &mut hasher);
                text.hash(&mut hasher);
                hasher.finish::<Fingerprint>()
            });
            let row =
                self.exact_locations.ensure_contains_elem(id.expect_local(), || Fingerprint::ZERO);
            *row = row.combine(location);
        }
        Some(text)
    }

    /// Record a declaration location whose text replaces its coordinates in this row.
    fn record_declaration_span(&mut self, span: Span) -> Option<Fingerprint> {
        if !self.hash_declaration_text {
            return None;
        }
        let text = self.declaration_text(span)?;
        self.declaration_spans.insert(span);
        Some(text)
    }

    /// `location` identifies a single diagnostic location in the encoded value.
    fn encode_declaration_array<'h, T, U>(
        &mut self,
        def_id: DefId,
        values: impl IntoIterator<Item = &'tcx T>,
        mut location: impl FnMut(&mut Self, &T) -> Option<DeclarationHash>,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> (LazyArray<U>, Fingerprint)
    where
        T: Encodable<Self> + StableHash + 'tcx,
        U: ParameterizedOverTcx<Value<'tcx> = T>,
    {
        let mut hasher = StableHasher::new();
        let encoded = self.with_record_mode(RecordMode::From(def_id.into()), |this| {
            this.lazy_array_with(values, |this, value| {
                match location(this, value) {
                    Some(DeclarationHash::Text(text)) => {
                        hcx.hcx_mut().while_hashing_spans(false, |cx| {
                            value.stable_hash(cx, &mut hasher);
                        });
                        text.hash(&mut hasher);
                    }
                    Some(DeclarationHash::DocContinuation) => {}
                    None if hcx.enabled() => value.stable_hash(hcx.hcx_mut(), &mut hasher),
                    None => {}
                }
                value.encode(this);
                this.declaration_spans.clear();
            })
        });
        (encoded, hasher.finish())
    }

    /// A cfg trace keeps locations for both the attribute and its nested predicates.
    /// For terminal checks, identify those predicates by their positions in the attribute.
    fn record_cfg_trace(
        &mut self,
        entries: &[(rustc_attr_ir::CfgEntry, Span)],
    ) -> Option<Fingerprint> {
        use rustc_attr_ir::CfgEntry;

        fn record(
            entry: &CfgEntry,
            attr: Span,
            spans: &mut FxHashSet<Span>,
            hash: &mut StableHasher,
        ) -> Option<()> {
            let span = entry.span();
            if span.is_dummy() || !span.ctxt().is_root() || !attr.contains(span) {
                return None;
            }
            (span.lo() - attr.lo()).0.hash(hash);
            (span.hi() - attr.lo()).0.hash(hash);
            spans.insert(span);
            match entry {
                CfgEntry::All(subs, _) | CfgEntry::Any(subs, _) => {
                    for sub in subs {
                        record(sub, attr, spans, hash)?;
                    }
                }
                CfgEntry::Not(sub, _) => record(sub, attr, spans, hash)?,
                CfgEntry::Bool(..) | CfgEntry::NameValue { .. } | CfgEntry::Version(..) => {}
            }
            Some(())
        }

        let mut hash = StableHasher::new();
        for (entry, span) in entries {
            if !span.ctxt().is_root() {
                return None;
            }
            self.record_declaration_span(*span)?.hash(&mut hash);
            record(entry, *span, &mut self.declaration_spans, &mut hash)?;
        }
        Some(hash.finish())
    }

    fn encode_attrs<'h>(&mut self, def_id: LocalDefId, hcx: &mut impl PublicApiHashState<'h>) {
        let tcx = self.tcx;
        let mut state = AnalyzeAttrState {
            is_exported: tcx.effective_visibilities(()).is_exported(def_id),
            is_doc_hidden: false,
        };
        // Function items are always HIR owners. Avoid depending on their entire bodies merely to
        // identify the owner of the separately tracked attribute map.
        let hir_id = if matches!(tcx.def_kind(def_id), DefKind::Fn | DefKind::AssocFn) {
            hir::HirId::make_owner(def_id)
        } else {
            tcx.local_def_id_to_hir_id(def_id)
        };
        let attr_iter = tcx.hir_attrs(hir_id).iter().filter(|attr| analyze_attr(*attr, &mut state));

        let id = def_id.to_def_id();
        let mut previous_line_doc = false;
        let mut ordinal = 0;
        let (attrs, digest) = self.encode_declaration_array(
            id,
            attr_iter,
            |ecx, attr| {
                ordinal += 1;
                let continuation = std::mem::take(&mut previous_line_doc);
                match attr {
                    rustc_attr_ir::Attribute::Parsed(AttributeKind::CfgTrace(entries))
                        if ecx.hash_declaration_text =>
                    {
                        let text = ecx.record_cfg_trace(entries);
                        if text.is_none() {
                            // Fall back to recording exact locations for the entire row.
                            ecx.declaration_spans.clear();
                        }
                        text.map(DeclarationHash::Text)
                    }
                    rustc_attr_ir::Attribute::Parsed(AttributeKind::DocComment {
                        span,
                        kind,
                        style,
                        ..
                    }) if kind.is_sugared() => {
                        let text = ecx.ordinary_declaration(id, *span, Some((ordinal, attr)))?;
                        ecx.declaration_spans.insert(*span);
                        // Only the terminal hint can treat a run of /// lines as one
                        // comment. Keep its first line, and encode every line for readers.
                        previous_line_doc = kind.comment_kind()
                            == rustc_ast::token::CommentKind::Line
                            && *style == rustc_ast::AttrStyle::Outer
                            && span.ctxt().is_root();
                        if continuation && previous_line_doc {
                            Some(DeclarationHash::DocContinuation)
                        } else {
                            Some(DeclarationHash::Text(text))
                        }
                    }
                    // The built-in Clone derive can emit a hidden TrivialClone impl. The
                    // synthesized attribute and its argument share a source location and
                    // context but need not have the same local span parent.
                    rustc_attr_ir::Attribute::Parsed(AttributeKind::Doc(doc))
                        if ecx.hash_declaration_text && doc.first_span.from_expansion() =>
                    {
                        use rustc_span::hygiene::{ExpnKind, MacroKind};

                        // The derive copies no user-written doc attributes onto the impl.
                        // `record_declaration_span` also requires a source-written built-in.
                        let hidden = doc.hidden?;
                        if !matches!(tcx.def_kind(id), DefKind::Impl { .. })
                            || !matches!(
                                doc.first_span.ctxt().outer_expn_data().kind,
                                ExpnKind::Macro(MacroKind::Derive, sym::Clone)
                            )
                            || hidden.with_parent(None) != doc.first_span.with_parent(None)
                        {
                            return None;
                        }
                        let text = ecx.record_declaration_span(doc.first_span)?;
                        ecx.declaration_spans.insert(hidden);
                        Some(DeclarationHash::Text(text))
                    }
                    _ => None,
                }
            },
            hcx,
        );
        self.tables.attributes.set_some_hashed(id.index, attrs, (id, digest), hcx);

        let mut attr_flags = AttrFlags::empty();
        if state.is_doc_hidden {
            attr_flags |= AttrFlags::IS_DOC_HIDDEN;
        }
        self.tables.attr_flags.set_hashed(
            def_id.local_def_index,
            attr_flags,
            (def_id, attr_flags.bits()),
            hcx,
        );
    }

    /// A foreign span stores a producer-local source table index and relative byte range. Either
    /// can move while the text inside the span stays the same.
    fn record_native_metadata_location(&mut self, span: Span) {
        if self.native_line_shapes.is_none() || span.is_dummy() {
            return;
        }
        let span = span.data();
        self.update_source_file(span.lo);
        let (ref file, file_index) = self.source_file_cache;
        if !file.contains(span.hi) {
            return; // A partial span carries only its syntax context.
        }
        let index = if file.is_imported() {
            let external = file.external_src.read();
            let ExternalSource::Foreign { metadata_index, .. } = &*external else { unreachable!() };
            *metadata_index
        } else {
            self.required_source_files.as_ref().unwrap().get_index_of(&file_index).unwrap() as u32
        };
        self.record_encoded_index(Node::NativeLocation(span.lo.0, span.hi.0, index));
    }

    /// Hash each distinct native location only after the graph drops unreachable nodes.
    /// The lookup key omits syntax context and parent, just like the location fingerprint.
    fn normalize_location(&mut self, node: Node<'tcx>) -> Node<'tcx> {
        let Node::NativeLocation(lo, hi, index) = node else {
            return node;
        };
        let lo = rustc_span::BytePos(lo);
        let hi = rustc_span::BytePos(hi);
        self.update_source_file(lo);
        let file = &self.source_file_cache.0;
        let line_shapes = self.native_line_shapes.as_mut().unwrap();
        let mut hasher = StableHasher::new();
        file.stable_id.hash(&mut hasher);
        index.hash(&mut hasher);
        if file.is_imported() || metadata_prefix::native_location_uses_checksum(self.tcx) {
            // Imported text may be absent. Native debug formats can also embed a whole-file checksum.
            file.src_hash.hash_bytes().hash(&mut hasher);
        }
        for pos in [lo, hi] {
            let pos = file.relative_position(pos);
            pos.0.hash(&mut hasher);
            let line = file.lookup_line(pos);
            line.hash(&mut hasher);
            if let Some(line) = line {
                file.lines()[line].0.hash(&mut hasher);
                if !file.is_imported() {
                    let shape = line_shapes.entry((file.stable_id, line)).or_insert_with(|| {
                        let mut shape = StableHasher::new();
                        if let Some(text) = file.get_line(line) {
                            // Ordinary ASCII occupies one byte, character and display column.
                            // Describe exceptional characters once, even on very long lines.
                            for (offset, ch) in text.char_indices() {
                                if !ch.is_ascii() || ch.is_ascii_control() {
                                    (offset, ch).hash(&mut shape);
                                }
                            }
                        }
                        shape.finish()
                    });
                    shape.hash(&mut hasher);
                }
            }
        }
        Node::MetadataLocation(hasher.finish())
    }

    fn encode_diagnostic_span(
        &mut self,
        def_id: DefId,
        span: Span,
        hash_location: bool,
    ) -> LazyValue<Span> {
        // Definition spans are used for diagnostics and source locations, but their syntax
        // context can also participate in hygienic name lookup through `def_ident_span`.
        let ctxt = if self.is_proc_macro { SyntaxContext::root() } else { span.ctxt() };
        self.with_record_mode(RecordMode::From(def_id.into()), |this| {
            if let Some(hash) = this.derive_context_hash(ctxt) {
                this.record_encoded_index(Node::MetadataLocation(hash));
            } else {
                this.record_encoded_index(ctxt);
            }
            // Reification shims use a tracked function's definition span as an observable
            // `Location::caller()`, so this source location is not merely diagnostic.
            if hash_location {
                this.record_encoded_index(span.shrink_to_lo());
            }
        });

        let encoded = self.with_record_mode(RecordMode::None, |this| this.lazy(span));
        if self.native_line_shapes.is_some() {
            self.with_record_mode(RecordMode::From(def_id.into()), |this| {
                this.record_native_metadata_location(span);
            });
        }
        encoded
    }

    fn encode_static_initializer<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        match self.tcx.eval_static_initializer(def_id) {
            Ok(data) => {
                record!(self.tables.eval_static_initializer[def_id] <- data, hcx)
            }
            Err(err) => match err {
                interpret::ErrorHandled::Reported(_, _) => {
                    self.tcx.dcx().delayed_bug(format!(
                        "eval_static_initializer returned an error in metadata emission"
                    ));
                }
                interpret::ErrorHandled::TooGeneric(span) => {
                    span_bug!(span, "generic static???");
                }
            },
        };
    }

    fn encode_def_ids<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
        policy: PrivateImpls,
    ) -> Option<DefId> {
        self.encode_info_for_mod(CRATE_DEF_ID, hcx);

        // Proc-macro crates only export proc-macro items, which are looked
        // up using `proc_macro_data`
        if self.is_proc_macro {
            return None;
        }

        let tcx = self.tcx;
        let mut pending = None;
        for local_id in metadata_definitions(tcx, self.early_bodies.as_ref()) {
            let def_id = local_id.to_def_id();
            let def_kind = tcx.def_kind(local_id);
            self.tables.def_kind.set_some_local_hashed(local_id, def_kind, hcx);

            if !should_encode_local_definition(tcx, local_id, def_kind) {
                continue;
            }

            if def_kind == DefKind::Field
                && let hir::Node::Field(field) = tcx.hir_node_by_def_id(local_id)
                && let Some(anon) = field.default
            {
                record!(self.tables.default_fields[def_id] <- anon.def_id.to_def_id(), hcx);
            }

            if should_encode_span(def_kind) {
                let def_span = tcx.def_span(local_id);
                let hash_location = def_kind.has_codegen_attrs()
                    && tcx
                        .codegen_fn_attrs(def_id)
                        .flags
                        .contains(CodegenFnAttrFlags::TRACK_CALLER);
                if let Some(builder) = &mut self.metadata_prefix_manifest {
                    builder.capture_definition_span(tcx, def_id, Some(def_span), false);
                }
                let def_span = self.encode_diagnostic_span(def_id, def_span, hash_location);
                self.tables.def_span.set_some_unhashed(def_id.index, def_span);
            }
            if should_encode_attrs(def_kind) {
                self.encode_attrs(local_id, hcx);
            }
            if should_encode_expn_that_defined(def_kind) {
                let expn = self.tcx.expn_that_defined(def_id);
                if self.is_source_builtin_derive(expn) {
                    // This table identifies the expansion for name resolution.
                    let key = expn.expn_hash();
                    record!(self.tables.expn_that_defined[def_id] <- expn, hcx, key, |_| RecordMode::None);
                } else {
                    record!(self.tables.expn_that_defined[def_id] <- expn, hcx);
                }
            }
            if should_encode_span(def_kind) {
                let ident_span = tcx.def_ident_span(def_id);
                if let Some(builder) = &mut self.metadata_prefix_manifest {
                    builder.capture_definition_span(tcx, def_id, ident_span, true);
                }
                if let Some(ident_span) = ident_span {
                    let encoded = self.encode_diagnostic_span(def_id, ident_span, false);
                    if let Some(text) = self.ordinary_declaration(def_id, ident_span, None) {
                        self.tables.def_ident_span.set_some_hashed(
                            def_id.index,
                            encoded,
                            (def_id, text),
                            hcx,
                        );
                    } else {
                        self.tables.def_ident_span.set_some_hashed(
                            def_id.index,
                            encoded,
                            (def_id, ident_span),
                            hcx,
                        );
                    }
                }
            }
            if def_kind.has_codegen_attrs() {
                record!(self.tables.codegen_fn_attrs[def_id] <- self.tcx.codegen_fn_attrs(def_id), hcx);
            }
            if should_encode_visibility(def_kind) {
                let vis = tcx.local_visibility(local_id);
                // Accessibility depends on the restricted module's identity. Hash that identity
                // and write the usual local index without pulling the module's contents into it.
                record!(self.tables.visibility[def_id] <- vis.map_id(|mod_id| mod_id.to_local_def_id().local_def_index), hcx, vis, |_| RecordMode::None);
            }
            if should_encode_stability(def_kind) {
                self.encode_stability(def_id, hcx);
                self.encode_const_stability(def_id, hcx);
                self.encode_default_body_stability(def_id, hcx);
                self.encode_deprecation(def_id, hcx);
            }
            if should_encode_variances(tcx, def_id, def_kind) {
                let v = self.tcx.variances_of(def_id);
                record_array!(self.tables.variances_of[def_id] <- v, hcx);
            }
            if should_encode_fn_sig(def_kind) {
                record!(self.tables.fn_sig[def_id] <- tcx.fn_sig(def_id), hcx);
            }
            if should_encode_generics(def_kind) {
                let g = tcx.generics_of(def_id);
                let location = g.late_bound_regions_span(tcx);
                let text = location.and_then(|span| self.record_declaration_span(span));
                let wire = g.for_metadata(location);
                let lazy = self.with_record_mode(RecordMode::From(Node::DefId(def_id)), |ecx| {
                    ecx.lazy_encoded_as(&wire)
                });
                self.declaration_spans.clear();
                if let Some(text) = text {
                    self.tables.generics_of.set_some_hashed(
                        def_id.index,
                        lazy,
                        (def_id, g, text),
                        hcx,
                    );
                } else {
                    self.tables.generics_of.set_some_hashed(
                        def_id.index,
                        lazy,
                        (def_id, &wire),
                        hcx,
                    );
                }
                let clauses = self.tcx.explicit_clauses_of(def_id);
                if self.hash_declaration_text && !clauses.clauses.is_empty() {
                    let mut hasher = StableHasher::new();
                    clauses.parent.stable_hash(hcx.hcx_mut(), &mut hasher);
                    for (clause, span) in clauses.clauses {
                        clause.stable_hash(hcx.hcx_mut(), &mut hasher);
                        if let Some(text) = self.record_declaration_span(*span) {
                            text.hash(&mut hasher);
                        } else {
                            span.stable_hash(hcx.hcx_mut(), &mut hasher);
                        }
                    }
                    let digest: Fingerprint = hasher.finish();
                    record!(self.tables.explicit_clauses_of[def_id] <- clauses, hcx, digest);
                    self.declaration_spans.clear();
                } else {
                    record!(self.tables.explicit_clauses_of[def_id] <- clauses, hcx);
                }
                let inferred_outlives = if def_kind.may_have_inferred_outlives() {
                    tcx.inferred_outlives_of(def_id)
                } else {
                    &[]
                };
                record_defaulted_array!(self.tables.inferred_outlives_of[def_id] <- inferred_outlives, hcx);

                for param in &g.own_params {
                    if let ty::GenericParamDefKind::Const { has_default: true, .. } = param.kind {
                        let default = self.tcx.const_param_default(param.def_id);
                        record!(self.tables.const_param_default[param.def_id] <- default, hcx);
                    }
                }
            }
            if tcx.is_conditionally_const(def_id) {
                record!(self.tables.const_conditions[def_id] <- self.tcx.const_conditions(def_id), hcx);
            }
            if should_encode_type(tcx, local_id, def_kind) {
                record!(self.tables.type_of[def_id] <- self.tcx.type_of(def_id), hcx);
            }
            if should_encode_constness(def_kind) {
                let constness = self.tcx.constness(def_id);
                self.tables.constness.set_local_hashed(def_id.expect_local(), constness, hcx);
            }
            if let DefKind::Fn | DefKind::AssocFn = def_kind {
                let asyncness = tcx.asyncness(def_id);
                self.tables.asyncness.set_local_hashed(def_id.expect_local(), asyncness, hcx);
                let (args, digest) = self.encode_declaration_array(
                    def_id,
                    tcx.fn_arg_idents(def_id),
                    |ecx, arg| ecx.record_declaration_span((*arg)?.span).map(DeclarationHash::Text),
                    hcx,
                );
                self.tables.fn_arg_idents.set_some_hashed(
                    def_id.index,
                    args,
                    (def_id, digest),
                    hcx,
                );
            }
            if let Some(name) = tcx.intrinsic(def_id) {
                record!(self.tables.intrinsic[def_id] <- name, hcx);
            }
            if let DefKind::TyParam | DefKind::Trait = def_kind {
                let default = self.tcx.object_lifetime_default(def_id);
                record!(self.tables.object_lifetime_default[def_id] <- default, hcx);
            }
            if let DefKind::Trait | DefKind::TraitAlias = def_kind {
                record!(self.tables.trait_def[def_id] <- self.tcx.trait_def(def_id), hcx);
                let (bounds, digest) = self.encode_declaration_array(
                    def_id,
                    tcx.explicit_super_clauses_of(def_id).skip_binder(),
                    |ecx, (_, span)| ecx.record_declaration_span(*span).map(DeclarationHash::Text),
                    hcx,
                );
                self.tables.explicit_super_clauses_of.set_hashed(
                    def_id.index,
                    bounds,
                    (def_id, digest),
                    hcx,
                );
                let (bounds, digest) = self.encode_declaration_array(
                    def_id,
                    tcx.explicit_implied_clauses_of(def_id).skip_binder(),
                    |ecx, (_, span)| ecx.record_declaration_span(*span).map(DeclarationHash::Text),
                    hcx,
                );
                self.tables.explicit_implied_clauses_of.set_hashed(
                    def_id.index,
                    bounds,
                    (def_id, digest),
                    hcx,
                );
            }
            if let DefKind::Trait = def_kind {
                // Resolution enumerates every member when checking an impl, even
                // when the trait itself was found through a privacy error.
                let module_children = tcx.module_children_local(local_id).iter();
                record_array!(self.tables.module_children_non_reexports[def_id] <-
                    module_children.map(|child| child.res.def_id()), hcx,
                    |def_id| def_id.index);
                if self.tcx.is_const_trait(def_id) {
                    record_defaulted_array!(self.tables.explicit_implied_const_bounds[def_id]
                        <- self.tcx.explicit_implied_const_bounds(def_id).skip_binder(), hcx);
                }
            }
            if let DefKind::Trait | DefKind::Impl { .. } = def_kind {
                let associated_item_def_ids = self.tcx.associated_item_def_ids(def_id);
                record_array!(self.tables.associated_item_or_field_def_ids[def_id] <-
                    associated_item_def_ids.iter(), hcx, |&def_id| {
                        assert!(def_id.is_local());
                        def_id.index
                    }
                );
                for &def_id in associated_item_def_ids {
                    self.encode_info_for_assoc_item(def_id, hcx);
                }
            }
            if let DefKind::Closure | DefKind::SyntheticCoroutineBody = def_kind
                && let Some(coroutine_kind) = self.tcx.coroutine_kind(def_id)
            {
                self.tables.coroutine_kind.set_local_hashed(
                    def_id.expect_local(),
                    Some(coroutine_kind),
                    hcx,
                )
            }
            if def_kind == DefKind::Closure
                && tcx.type_of(def_id).skip_binder().is_coroutine_closure()
            {
                let coroutine_for_closure = self.tcx.coroutine_for_closure(def_id);
                let raw_id = self.record_raw_def_id(coroutine_for_closure);
                self.tables.coroutine_for_closure.set_some_hashed(
                    def_id.index,
                    raw_id,
                    (def_id, coroutine_for_closure),
                    hcx,
                );

                // If this async closure has a by-move body, record it too.
                if tcx.needs_coroutine_by_move_body_def_id(coroutine_for_closure) {
                    let raw_id = self.record_raw_def_id(
                        self.tcx.coroutine_by_move_body_def_id(coroutine_for_closure),
                    );
                    self.tables.coroutine_by_move_body_def_id.set_some_hashed(
                        coroutine_for_closure.index,
                        raw_id,
                        (
                            coroutine_for_closure,
                            self.tcx.coroutine_by_move_body_def_id(coroutine_for_closure),
                        ),
                        hcx,
                    );
                }
            }
            if let DefKind::Static { nested, mutability, .. } = def_kind
                && !tcx.is_foreign_item(def_id)
            {
                if M::PUBLIC_API_FORMAT
                    && !nested
                    && mutability == hir::Mutability::Not
                    && pending.is_none()
                    && tcx.dep_graph.is_fully_enabled()
                    && static_graph::eligible(tcx, local_id)
                {
                    pending = Some(def_id);
                } else {
                    self.encode_static_initializer(def_id, hcx);
                }
            }
            if let DefKind::Enum | DefKind::Struct | DefKind::Union = def_kind {
                self.encode_info_for_adt(local_id, hcx);
            }
            if let DefKind::Mod = def_kind {
                self.encode_info_for_mod(local_id, hcx);
            }
            if let DefKind::Macro(_) = def_kind {
                // Downstream procedural macros can observe each exported token's exact location.
                // Reuse requires both unchanged body text and separately validated token spans.
                if tcx.effective_visibilities(()).is_exported(local_id)
                    && let Some(builder) = &mut self.metadata_prefix_manifest
                    && (!tcx.sess.opts.unstable_opts.ohm_metadata_macro_reuse
                        || !builder.capture_macro_tokens(tcx, local_id))
                {
                    self.metadata_prefix_manifest = None;
                }
                self.encode_info_for_macro(local_id, hcx);
            }
            if let DefKind::TyAlias = def_kind {
                self.tables.type_alias_is_checked.set_local_hashed(
                    def_id.expect_local(),
                    self.tcx.type_alias_is_checked(def_id),
                    hcx,
                );
                if self.tcx.type_alias_is_checked(def_id) {
                    record!(self.tables.args_known_to_outlive_alias_params[def_id] <- tcx.args_known_to_outlive_alias_params(def_id), hcx);
                }
            }
            if let DefKind::OpaqueTy = def_kind {
                self.encode_explicit_item_bounds(def_id, hcx);
                self.encode_explicit_item_self_bounds(def_id, hcx);
                record!(self.tables.opaque_ty_origin[def_id] <- self.tcx.opaque_ty_origin(def_id), hcx);
                self.encode_precise_capturing_args(def_id, hcx);
                if tcx.is_conditionally_const(def_id) {
                    record_defaulted_array!(self.tables.explicit_implied_const_bounds[def_id]
                        <- tcx.explicit_implied_const_bounds(def_id).skip_binder(), hcx);
                }
                record!(self.tables.args_known_to_outlive_alias_params[def_id] <- tcx.args_known_to_outlive_alias_params(def_id), hcx);
            }
            if let DefKind::AssocTy = def_kind {
                let assoc_item = tcx.associated_item(def_id);
                match assoc_item.container {
                    ty::AssocContainer::Trait => {
                        record!(self.tables.args_known_to_outlive_alias_params[def_id] <- tcx.args_known_to_outlive_alias_params(def_id), hcx);
                    }
                    ty::AssocContainer::InherentImpl => {
                        record!(self.tables.args_known_to_outlive_alias_params[def_id] <- tcx.args_known_to_outlive_alias_params(def_id), hcx);
                    }
                    ty::AssocContainer::TraitImpl(_) => {}
                }
            }
            if let DefKind::AnonConst = def_kind {
                record!(self.tables.anon_const_kind[def_id] <- self.tcx.anon_const_kind(def_id), hcx);
            }
            if let DefKind::Const | DefKind::AssocConst = def_kind {
                record!(self.tables.const_of_item[def_id] <- self.tcx.const_of_item(def_id), hcx);
            }
            if tcx.impl_method_has_trait_impl_trait_tys(def_id)
                && let Ok(table) = self.tcx.collect_return_position_impl_trait_in_trait_tys(def_id)
            {
                record!(self.tables.collect_return_position_impl_trait_in_trait_tys[def_id] <- table, hcx);
            }
            if let DefKind::Impl { .. } | DefKind::Trait = def_kind {
                let table = tcx.associated_types_for_impl_traits_in_trait_or_impl(def_id);
                record!(self.tables.associated_types_for_impl_traits_in_trait_or_impl[def_id] <- table, hcx);
            }
        }

        if let Some(builder) = &mut self.metadata_prefix_manifest {
            builder.manifest.definition_span_fingerprint =
                builder.definition_span_hasher.clone().finish();
        }

        let native = tcx.codegen_output_mode(()).0;
        let isolate_private_impls = matches!(policy, PrivateImpls::AllEligible(_));
        let reachable = (isolate_private_impls && native).then(|| tcx.reachable_set(()));
        for (def_id, impls) in &tcx.crate_inherent_impls(()).0.inherent_impls {
            let adt = def_id.to_def_id();
            let private_adt = isolate_private_impls
                && !tcx.local_visibility(adt.expect_local()).is_public()
                && !tcx.effective_visibilities(()).is_public_at_level(
                    adt.expect_local(),
                    VisibilityLevel::ReachableThroughImplTrait,
                );
            let check_private_methods = isolate_private_impls && M::HASH_PUBLIC_API && !native;
            if private_adt || check_private_methods {
                let mut shallow = Vec::new();
                let mut hasher = self.tables.inherent_impls.iter_hasher();
                let lazy = self.lazy_array_with(
                    hasher.inspect_digest(impls.iter(), hcx),
                    |this, &impl_id| {
                        // The table and its ordered list hash include every impl independently of
                        // which payload edges a consumer can observe.
                        let mode = if (private_adt || tcx.generics_of(impl_id).count() == 0)
                            && private_inherent_impl(tcx, impl_id, reachable, !private_adt)
                        {
                            if !private_adt {
                                shallow.push(impl_id);
                            }
                            this.spec_encoder_data.retain_public_hash(impl_id.into());
                            RecordMode::None
                        } else {
                            RecordMode::From(adt.into())
                        };
                        this.with_record_mode(mode, |ecx| impl_id.index.encode(ecx));
                    },
                );
                self.tables.inherent_impls.set_hashed(adt.index, lazy, (adt, hasher.finish()), hcx);
                // A public type can have blocks containing only inaccessible
                // helpers. Lookup and lints still see their declarations. Hash
                // those payloads here without traversing the helpers' private
                // types. References from other metadata (e.g. a public function
                // pointer constant) still reach the complete per-item graphs.
                if !shallow.is_empty() {
                    let (_, hashes) = hcx.hcx_with_def_id_hashes();
                    let mut declarations = StableHasher::new();
                    for id in shallow {
                        tcx.def_path_hash(id).hash(&mut declarations);
                        hashes.local_payload(id.expect_local()).hash(&mut declarations);
                        for method in tcx.associated_item_def_ids(id) {
                            hashes.local_payload(method.expect_local()).hash(&mut declarations);
                        }
                    }
                    hcx.add_node_hash(&adt.into(), declarations.finish());
                }
                continue;
            }
            record_defaulted_array!(self.tables.inherent_impls[def_id.to_def_id()] <- impls.iter(), hcx, |def_id| {
                assert!(def_id.is_local());
                def_id.index
            });
        }

        for (def_id, res_map) in &tcx.resolutions(()).doc_link_resolutions {
            record!(self.tables.doc_link_resolutions[def_id.to_def_id()] <- res_map, hcx);
        }

        for (def_id, traits) in &tcx.resolutions(()).doc_link_traits_in_scope {
            record_array!(self.tables.doc_link_traits_in_scope[def_id.to_def_id()] <- traits, hcx);
        }
        pending
    }

    fn encode_externally_implementable_items<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<EiiMapEncodedKeyValue>> {
        empty_proc_macro!(self);
        let externally_implementable_items = self.tcx.externally_implementable_items(LOCAL_CRATE);

        hashed_lazy_array!(
            self,
            externally_implementable_items.iter().map(|(foreign_item, (decl, impls))| {
                (
                    *foreign_item,
                    (decl.clone(), impls.iter().map(|(impl_did, i)| (*impl_did, *i)).collect()),
                )
            },),
            hcx
        )
    }

    #[instrument(level = "trace", skip(self, hcx))]
    fn encode_info_for_adt<'h>(
        &mut self,
        local_def_id: LocalDefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        let def_id = local_def_id.to_def_id();
        let tcx = self.tcx;
        let adt_def = tcx.adt_def(def_id);
        record!(self.tables.repr_options[def_id] <- adt_def.repr_for_layout(tcx), hcx);

        let params_in_repr = self.tcx.params_in_repr(def_id);
        record!(self.tables.params_in_repr[def_id] <- params_in_repr, hcx);

        if adt_def.is_enum() {
            let module_children = tcx.module_children_local(local_def_id);
            record_array!(self.tables.module_children_non_reexports[def_id] <-
                module_children.iter().map(|child| child.res.def_id()), hcx, |def_id| def_id.index);
        } else {
            // For non-enum, there is only one variant, and its def_id is the adt's.
            debug_assert_eq!(adt_def.variants().len(), 1);
            debug_assert_eq!(adt_def.non_enum_variant().def_id, def_id);
            // Therefore, the loop over variants will encode its fields as the adt's children.
        }

        for (idx, variant) in adt_def.variants().iter_enumerated() {
            let data = VariantData {
                discr: variant.discr,
                idx,
                ctor: variant.ctor.map(|(kind, def_id)| (kind, def_id.index)),
                is_non_exhaustive: variant.is_field_list_non_exhaustive(),
            };
            record!(
                self.tables.variant_data[variant.def_id] <- data,
                hcx,
                (idx, variant.discr, variant.ctor, variant.is_field_list_non_exhaustive())
            );

            record_array!(self.tables.associated_item_or_field_def_ids[variant.def_id] <- variant.fields.iter().map(|f| {
                assert!(f.did.is_local());
                f.did
            }), hcx, |def_id| def_id.index);

            for field in &variant.fields {
                self.tables.safety.set_local_hashed(field.did.expect_local(), field.safety, hcx);
                record!(self.tables.mut_restriction[field.did] <- field.mut_restriction, hcx);
            }

            if let Some((CtorKind::Fn, ctor_def_id)) = variant.ctor {
                let fn_sig = tcx.fn_sig(ctor_def_id);
                // FIXME only encode signature for ctor_def_id
                record!(self.tables.fn_sig[variant.def_id] <- fn_sig, hcx);
            }
        }

        if let Some(destructor) = tcx.adt_destructor(local_def_id) {
            record!(self.tables.adt_destructor[def_id] <- destructor, hcx);
        }

        if let Some(destructor) = tcx.adt_async_destructor(local_def_id) {
            record!(self.tables.adt_async_destructor[def_id] <- destructor, hcx);
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_info_for_mod<'h>(
        &mut self,
        local_def_id: LocalDefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        let tcx = self.tcx;
        let def_id = local_def_id.to_def_id();

        // If we are encoding a proc-macro crates, `encode_info_for_mod` will
        // only ever get called for the crate root. We still want to encode
        // the crate root for consistency with other crates (some of the resolver
        // code uses it). However, we skip encoding anything relating to child
        // items - we encode information about proc-macros later on.
        if self.is_proc_macro {
            // Encode this here because we don't do it in encode_def_ids.
            record!(self.tables.expn_that_defined[def_id] <- tcx.expn_that_defined(local_def_id), hcx);
        } else {
            let module_children = self.partition_module_children(local_def_id);

            record_array!(self.tables.module_children_non_reexports[def_id] <-
                module_children.clone().filter(|child| child.reexport_chain.is_empty())
                    .map(|child| child.res.def_id()), hcx, |def_id| def_id.index
            );

            record_defaulted_array!(self.tables.module_children_reexports[def_id] <-
                module_children.filter(|child| !child.reexport_chain.is_empty()), hcx
            );

            // An ambiguously glob-imported trait can still supply a method downstream.
            // Preserve the binding and its ambiguity together for lookup and linting.
            let ambig_module_children = tcx
                .resolutions(())
                .ambig_module_children
                .get(&local_def_id)
                .map_or_default(|v| &v[..]);
            record_defaulted_array!(self.tables.ambig_module_children[def_id] <-
                ambig_module_children, hcx);
        }
    }

    fn encode_explicit_item_bounds<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        debug!("EncodeContext::encode_explicit_item_bounds({:?})", def_id);
        let bounds = self.tcx.explicit_item_bounds(def_id).skip_binder();
        record_defaulted_array!(self.tables.explicit_item_bounds[def_id] <- bounds, hcx);
    }

    fn encode_explicit_item_self_bounds<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        debug!("EncodeContext::encode_explicit_item_self_bounds({:?})", def_id);
        let bounds = self.tcx.explicit_item_self_bounds(def_id).skip_binder();
        record_defaulted_array!(self.tables.explicit_item_self_bounds[def_id] <- bounds, hcx);
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_info_for_assoc_item<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        let tcx = self.tcx;
        let item = tcx.associated_item(def_id);

        if matches!(item.container, AssocContainer::Trait | AssocContainer::TraitImpl(_)) {
            self.tables.defaultness.set_local_hashed(
                def_id.expect_local(),
                item.defaultness(tcx),
                hcx,
            );
        }

        record!(self.tables.assoc_container[def_id] <- item.container, hcx);

        if let AssocContainer::Trait = item.container
            && item.is_type()
        {
            self.encode_explicit_item_bounds(def_id, hcx);
            self.encode_explicit_item_self_bounds(def_id, hcx);
            if tcx.is_conditionally_const(def_id) {
                record_defaulted_array!(self.tables.explicit_implied_const_bounds[def_id]
                    <- self.tcx.explicit_implied_const_bounds(def_id).skip_binder(), hcx);
            }
        }
        if let ty::AssocKind::Type { data: ty::AssocTypeData::Rpitit(rpitit_info) } = item.kind {
            record!(self.tables.opt_rpitit_info[def_id] <- rpitit_info, hcx);
            if matches!(rpitit_info, ty::ImplTraitInTraitData::Trait { .. }) {
                record_array!(
                    self.tables.assumed_wf_types_for_rpitit[def_id]
                        <- self.tcx.assumed_wf_types_for_rpitit(def_id), hcx
                );
                self.encode_precise_capturing_args(def_id, hcx);
            }
        }
    }

    fn encode_precise_capturing_args<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        let Some(precise_capturing_args) = self.tcx.rendered_precise_capturing_args(def_id) else {
            return;
        };

        record_array!(self.tables.rendered_precise_capturing_args[def_id] <- precise_capturing_args, hcx);
    }

    /// Keep the full coroutine layout on disk. For metadata-only checks, the generated
    /// future's start column and the closing brace are diagnostic locations. The actual
    /// suspension point remains in the variant table with its original span and hygiene.
    fn check_coroutine_layout_hash<'h>(
        &mut self,
        layout: &mir::CoroutineLayout<'tcx>,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Fingerprint {
        use rustc_middle::ty::CoroutineArgsExt;
        use rustc_span::DesugaringKind;

        let mut hash = StableHasher::new();
        let cx = hcx.hcx_mut();
        let mir::CoroutineLayout {
            field_tys,
            variant_fields,
            variant_source_info,
            storage_conflicts,
        } = layout;
        field_tys.len().hash(&mut hash);
        for field in field_tys {
            let span = field.source_info.span;
            if !span.ctxt().is_root()
                && span.is_desugaring(DesugaringKind::Await)
                && span.ctxt().outer_expn_data().call_site.ctxt().is_root()
                && let Some(text) = self.declaration_text(span.with_ctxt(SyntaxContext::root()))
            {
                // The temporary spans the entire operand and `.await`. Retain the spelling,
                // file and endpoint, even when the expression starts at a different column.
                self.declaration_spans.insert(span);
                let mut projected = field.clone();
                projected.source_info.span = span.shrink_to_hi().with_ctxt(SyntaxContext::root());
                (true, text, projected).stable_hash(cx, &mut hash);
            } else {
                (false, field).stable_hash(cx, &mut hash);
            }
        }
        variant_fields.stable_hash(cx, &mut hash);
        variant_source_info.len().hash(&mut hash);
        for (variant, source) in variant_source_info.iter_enumerated() {
            // These two empty states use the end of the body for debug information.
            if matches!(
                variant.as_usize(),
                ty::CoroutineArgs::RETURNED | ty::CoroutineArgs::POISONED
            ) && variant_fields[variant].is_empty()
                && source.span.is_empty()
            {
                self.declaration_spans.insert(source.span);
                (true, source.scope).stable_hash(cx, &mut hash);
            } else {
                (false, source).stable_hash(cx, &mut hash);
            }
        }
        storage_conflicts.stable_hash(cx, &mut hash);
        hash.finish()
    }

    fn encode_mir<'h>(&mut self, hcx: &mut impl PublicApiHashState<'h>) {
        if self.is_proc_macro {
            return;
        }

        let tcx = self.tcx;
        let empty = LocalDefIdSet::default();
        let reachable_set =
            if tcx.codegen_output_mode(()).0 { tcx.reachable_set(()) } else { &empty };

        let keys_and_jobs: Vec<_> = tcx
            .mir_keys(())
            .iter()
            .filter_map(|&def_id| {
                if self.early_bodies.as_ref().is_some_and(|bodies| {
                    early::enclosing_body(tcx, def_id).is_some_and(|body| !bodies.contains(&body))
                }) {
                    return None;
                }
                let (encode_const, encode_opt) = should_encode_mir(tcx, reachable_set, def_id);
                let encode_coroutine = matches!(
                    tcx.def_kind(def_id),
                    DefKind::Closure | DefKind::SyntheticCoroutineBody
                ) && tcx.is_coroutine(def_id.to_def_id());
                if encode_const || encode_opt || encode_coroutine {
                    Some((def_id, encode_const, encode_opt, encode_coroutine))
                } else {
                    None
                }
            })
            .collect();
        for (def_id, encode_const, encode_opt, encode_coroutine) in keys_and_jobs {
            debug_assert!(encode_const || encode_opt || encode_coroutine);

            debug!("EntryBuilder::encode_mir({:?})", def_id);
            if encode_opt {
                record!(self.tables.optimized_mir[def_id.to_def_id()] <- tcx.optimized_mir(def_id), hcx);
            }
            if encode_opt || encode_coroutine {
                self.tables.cross_crate_inlinable.set_local_hashed(
                    def_id,
                    self.tcx.cross_crate_inlinable(def_id),
                    hcx,
                );
                record!(self.tables.closure_saved_names_of_captured_variables[def_id.to_def_id()]
                    <- tcx.closure_saved_names_of_captured_variables(def_id), hcx);
            }
            let mut is_trivial = false;
            if encode_const {
                if let Some((val, ty)) = metadata_const(tcx, def_id) {
                    is_trivial = true;
                    record!(self.tables.trivial_const[def_id.to_def_id()] <- (val, ty), hcx);
                } else {
                    is_trivial = false;
                    let body = tcx.mir_for_ctfe(def_id);
                    // `build_adt_ctor` synthesizes one aggregate assignment followed by a
                    // return. Both use the declaration span. The constructor makes no calls
                    // that could observe its location during constant evaluation.
                    if self.hash_declaration_text
                        && matches!(tcx.def_kind(def_id), DefKind::Ctor(..))
                        && let Some(text) = self.record_declaration_span(body.span)
                    {
                        let mut hasher = StableHasher::new();
                        hcx.hcx_mut().while_hashing_spans(false, |cx| {
                            body.stable_hash(cx, &mut hasher);
                        });
                        let digest: Fingerprint = hasher.finish();
                        let id = def_id.to_def_id();
                        record!(self.tables.mir_for_ctfe[id] <- body, hcx, (digest, text));
                        self.declaration_spans.clear();
                    } else {
                        record!(self.tables.mir_for_ctfe[def_id.to_def_id()] <- body, hcx);
                    }
                }

                // FIXME(generic_const_exprs): this feels wrong to have in `encode_mir`
                let abstract_const = tcx.thir_abstract_const(def_id);
                if let Ok(Some(abstract_const)) = abstract_const {
                    record!(self.tables.thir_abstract_const[def_id.to_def_id()] <- abstract_const, hcx);
                }

                if should_encode_const(tcx.def_kind(def_id)) {
                    let qualifs = tcx.mir_const_qualif(def_id);
                    record!(self.tables.mir_const_qualif[def_id.to_def_id()] <- qualifs, hcx);
                    let body = tcx.hir_maybe_body_owned_by(def_id);
                    if let Some(body) = body {
                        if !body.value.span.from_expansion()
                            && let Some(builder) = &mut self.metadata_prefix_manifest
                            && !builder.capture_protected_span(tcx, body.value.span)
                        {
                            self.metadata_prefix_manifest = None;
                        }
                        let const_data = rendered_const(self.tcx, &body, def_id);
                        record!(self.tables.rendered_const[def_id.to_def_id()] <- &const_data, hcx);
                    }
                }
            }
            if !is_trivial {
                record!(self.tables.promoted_mir[def_id.to_def_id()] <- tcx.promoted_mir(def_id), hcx);
            }

            if encode_coroutine && let Some(info) = tcx.mir_coroutine_runtime_info(def_id) {
                if self.dual_check || self.hash_declaration_text {
                    let mir::CoroutineRuntimeInfo { layout, has_async_drop } = info;
                    let layout = self.check_coroutine_layout_hash(layout, hcx);
                    record!(self.tables.mir_coroutine_runtime_info[def_id.to_def_id()] <- info, hcx, (layout, has_async_drop));
                    self.declaration_spans.clear();
                } else {
                    record!(self.tables.mir_coroutine_runtime_info[def_id.to_def_id()] <- info, hcx);
                }
            }

            if encode_coroutine && let Some(witnesses) = tcx.mir_coroutine_witnesses(def_id) {
                if self.dual_check || self.hash_declaration_text {
                    let layout = self.check_coroutine_layout_hash(witnesses, hcx);
                    record!(self.tables.mir_coroutine_witnesses[def_id.to_def_id()] <- witnesses, hcx, layout);
                    self.declaration_spans.clear();
                } else {
                    record!(self.tables.mir_coroutine_witnesses[def_id.to_def_id()] <- witnesses, hcx);
                }
            }
        }

        // Encode all the deduced parameter attributes for everything that has MIR, even for items
        // that can't be inlined. But don't if we aren't optimizing in non-incremental mode, to
        // save the query traffic.
        if tcx.codegen_output_mode(()).0
            && tcx.sess.opts.optimize != OptLevel::No
            && tcx.sess.opts.incremental.is_none()
        {
            for &local_def_id in tcx.mir_keys(()) {
                if let DefKind::AssocFn | DefKind::Fn = tcx.def_kind(local_def_id) {
                    record_array!(self.tables.deduced_param_attrs[local_def_id.to_def_id()] <-
                        self.tcx.deduced_param_attrs(local_def_id.to_def_id()), hcx);
                }
            }
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_stability<'h>(&mut self, def_id: DefId, hcx: &mut impl PublicApiHashState<'h>) {
        // The query lookup can take a measurable amount of time in crates with many items. Check if
        // the stability attributes are even enabled before using their queries.
        if self.feat.staged_api() || self.tcx.sess.opts.unstable_opts.force_unstable_if_unmarked {
            if let Some(stab) = self.tcx.lookup_stability(def_id) {
                record!(self.tables.lookup_stability[def_id] <- stab, hcx)
            }
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_const_stability<'h>(&mut self, def_id: DefId, hcx: &mut impl PublicApiHashState<'h>) {
        // The query lookup can take a measurable amount of time in crates with many items. Check if
        // the stability attributes are even enabled before using their queries.
        if self.feat.staged_api() || self.tcx.sess.opts.unstable_opts.force_unstable_if_unmarked {
            if let Some(stab) = self.tcx.lookup_const_stability(def_id) {
                record!(self.tables.lookup_const_stability[def_id] <- stab, hcx)
            }
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_default_body_stability<'h>(
        &mut self,
        def_id: DefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        // The query lookup can take a measurable amount of time in crates with many items. Check if
        // the stability attributes are even enabled before using their queries.
        if self.feat.staged_api() || self.tcx.sess.opts.unstable_opts.force_unstable_if_unmarked {
            if let Some(stab) = self.tcx.lookup_default_body_stability(def_id) {
                record!(self.tables.lookup_default_body_stability[def_id] <- stab, hcx)
            }
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_deprecation<'h>(&mut self, def_id: DefId, hcx: &mut impl PublicApiHashState<'h>) {
        if let Some(depr) = self.tcx.lookup_deprecation(def_id) {
            record!(self.tables.lookup_deprecation_entry[def_id] <- depr, hcx);
        }
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_info_for_macro<'h>(
        &mut self,
        def_id: LocalDefId,
        hcx: &mut impl PublicApiHashState<'h>,
    ) {
        let tcx = self.tcx;

        let (_, macro_def, _) = tcx.hir_expect_item(def_id).expect_macro();
        self.tables.is_macro_rules.set_local_hashed(def_id, macro_def.macro_rules, hcx);
        record!(self.tables.macro_definition[def_id.to_def_id()] <- &*macro_def.body, hcx);
        // A reexported macro can resolve `$crate::path` in a downstream crate.
        // Its tokens alone do not record the definitions that path can name.
        self.with_record_mode(RecordMode::From(def_id.into()), |ecx| {
            ecx.record_encoded_index(CRATE_DEF_ID);
        });
    }

    fn encode_native_libraries<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<NativeLib>> {
        empty_proc_macro!(self);
        let used_libraries = self.tcx.native_libraries(LOCAL_CRATE);
        hashed_lazy_array!(self, used_libraries, hcx)
    }

    fn encode_foreign_modules<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<ForeignModule>> {
        empty_proc_macro!(self);
        let foreign_modules = self.tcx.foreign_modules(LOCAL_CRATE);
        hashed_lazy_array!(self, foreign_modules.iter().map(|(_, m)| m), hcx)
    }

    fn encode_hygiene<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> (GraphHashed<SyntaxContextTable>, GraphHashed<ExpnDataTable>, GraphHashed<ExpnHashTable>)
    {
        let mut syntax_contexts: TableBuilder<RDRHashAll<_>, _, _> = Default::default();
        let mut expn_data_table: TableBuilder<RDRHashAll<_>, _, _> = Default::default();
        let mut expn_hash_table: TableBuilder<RDRHashNone<_>, _, _> = Default::default();
        let hcx = RefCell::new(hcx);

        HygieneEncodeContext::encode(
            &Rc::clone(&self.hygiene_ctxt),
            &mut (&mut *self, &mut syntax_contexts, &mut expn_data_table, &mut expn_hash_table),
            |(this, syntax_contexts, _, _), index, ctxt, ctxt_data| {
                this.with_record_mode(RecordMode::From(ctxt.into()), |this| {
                    syntax_contexts.set_some_hashed(
                        (index, ctxt),
                        this.lazy(ctxt_data),
                        ctxt_data,
                        *hcx.borrow_mut(),
                    );
                });
            },
            |(this, _, expn_data_table, expn_hash_table), index, expn_data, mut hash| {
                if let Some(index) = index.as_local() {
                    let expn_data = expn_data.expect("local expn");
                    if hcx.borrow().enabled() {
                        hash = expn_data.metadata_hash(hash, hcx.borrow_mut().hcx_mut());
                    }
                    this.with_record_mode(RecordMode::From(index.into()), |this| {
                        expn_data_table.set_some_hashed(
                            index,
                            this.lazy(expn_data),
                            index,
                            *hcx.borrow_mut(),
                        );

                        // don't need to hash it since it is already included with `expn_data_table`
                        expn_hash_table.set_some_unhashed(index.as_raw(), this.lazy(hash));
                    });
                }
            },
        );

        (syntax_contexts.encode(self), expn_data_table.encode(self), expn_hash_table.encode(self))
    }

    fn encode_proc_macros<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Option<ProcMacroData> {
        let is_proc_macro = self.tcx.crate_types().contains(&CrateType::ProcMacro);
        if is_proc_macro {
            let tcx = self.tcx;
            let proc_macro_decls_static = tcx.proc_macro_decls_static(()).unwrap().local_def_index;
            let stability = tcx.lookup_stability(CRATE_DEF_ID);
            for (i, span) in self.tcx.sess.proc_macro_quoted_spans() {
                let encoded_span = self.lazy(span);
                self.tables.proc_macro_quoted_spans.set_some_unhashed(i, encoded_span);
            }

            self.tables.def_kind.set_some_local_hashed(CRATE_DEF_ID, DefKind::Mod, hcx);
            let def_span = self.encode_diagnostic_span(
                LOCAL_CRATE.as_def_id(),
                tcx.def_span(LOCAL_CRATE.as_def_id()),
                false,
            );
            self.tables.def_span.set_some_unhashed(CRATE_DEF_ID.local_def_index, def_span);
            self.encode_attrs(LOCAL_CRATE.as_def_id().expect_local(), hcx);
            let vis = tcx.local_visibility(CRATE_DEF_ID);
            record!(self.tables.visibility[LOCAL_CRATE.as_def_id()] <- vis.map_id(|mod_id| mod_id.to_local_def_id().local_def_index), hcx, vis);
            if let Some(stability) = stability {
                record!(self.tables.lookup_stability[LOCAL_CRATE.as_def_id()] <- stability, hcx);
            }
            self.encode_deprecation(LOCAL_CRATE.as_def_id(), hcx);
            if let Some(res_map) = tcx.resolutions(()).doc_link_resolutions.get(&CRATE_MOD_ID) {
                record!(self.tables.doc_link_resolutions[LOCAL_CRATE.as_def_id()] <- res_map, hcx);
            }
            if let Some(traits) = tcx.resolutions(()).doc_link_traits_in_scope.get(&CRATE_MOD_ID) {
                record_array!(self.tables.doc_link_traits_in_scope[LOCAL_CRATE.as_def_id()] <- traits, hcx);
            }

            let mut macros = vec![];

            // Normally, this information is encoded when we walk the items
            // defined in this crate. However, we skip doing that for proc-macro crates,
            // so we manually encode just the information that we need
            for &proc_macro in &tcx.resolutions(()).proc_macros {
                let id = proc_macro;
                let proc_macro = tcx.local_def_id_to_hir_id(proc_macro);
                let mut name = tcx.hir_name(proc_macro);
                let span = tcx.hir_span(proc_macro);
                // Proc-macros may have attributes like `#[allow_internal_unstable]`,
                // so downstream crates need access to them.
                let attrs = tcx.hir_attrs(proc_macro);
                let (macro_kind, kind) = if find_attr!(attrs, ProcMacro) {
                    (MacroKind::Bang, ProcMacroKind::Bang { name: name.as_str().to_owned() })
                } else if find_attr!(attrs, ProcMacroAttribute) {
                    (MacroKind::Attr, ProcMacroKind::Attr { name: name.as_str().to_owned() })
                } else if let Some((trait_name, helper_attrs)) = find_attr!(attrs,
                    ProcMacroDerive { trait_name, helper_attrs } => (trait_name, helper_attrs))
                {
                    name = *trait_name;
                    (
                        MacroKind::Derive,
                        ProcMacroKind::CustomDerive {
                            trait_name: name.as_str().to_owned(),
                            attributes: helper_attrs
                                .iter()
                                .map(|attr| attr.as_str().to_owned())
                                .collect(),
                        },
                    )
                } else {
                    bug!("Unknown proc-macro type for item {:?}", id);
                };

                macros.push((id.local_def_index, self.lazy(kind)));

                let mut def_key = self.tcx.hir_def_key(id);
                def_key.disambiguated_data.data = DefPathData::MacroNs(name);

                let def_id = id.to_def_id();
                self.tables.def_kind.set_some_local_hashed(
                    def_id.expect_local(),
                    DefKind::Macro(macro_kind.into()),
                    hcx,
                );
                self.tables.proc_macro.set_some_local_hashed(
                    def_id.expect_local(),
                    macro_kind,
                    hcx,
                );
                self.encode_attrs(id, hcx);
                record!(self.tables.def_keys[def_id] <- def_key, hcx, def_id);
                let diagnostic_span = self.encode_diagnostic_span(def_id, span, false);
                self.tables.def_ident_span.set_some_hashed(
                    def_id.index,
                    diagnostic_span,
                    (def_id, span),
                    hcx,
                );
                self.tables.def_span.set_some_unhashed(def_id.index, diagnostic_span);
                record!(self.tables.visibility[def_id] <- Visibility::Public, hcx, Visibility::<DefId>::Public);
                if let Some(stability) = stability {
                    record!(self.tables.lookup_stability[def_id] <- stability, hcx);
                }
            }

            let macros = self.lazy_array(macros);

            Some(ProcMacroData { proc_macro_decls_static, stability, macros })
        } else {
            None
        }
    }

    fn encode_debugger_visualizers<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<DebuggerVisualizerFile>> {
        empty_proc_macro!(self);

        hashed_lazy_array!(
            self,
            self.tcx
                .debugger_visualizers(LOCAL_CRATE)
                .iter()
                // Erase the path since it may contain privacy sensitive data
                // that we don't want to end up in crate metadata.
                // The path is only needed for the local crate because of
                // `--emit dep-info`.
                .map(DebuggerVisualizerFile::path_erased),
            hcx,
        )
    }

    fn encode_crate_deps<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<CrateDep>> {
        empty_proc_macro!(self);

        let refreshes_dependency_hashes =
            self.metadata_prefix_manifest.as_ref().is_some_and(|builder| {
                !matches!(builder.dependency_hashes, DependencyHashMode::Tracked)
            });
        let tcx = self.tcx;
        let deps = crate_deps(tcx, refreshes_dependency_hashes, self.hash_declaration_text)
            .collect::<Vec<_>>();

        {
            // Sanity-check the crate numbers
            let mut expected_cnum = 1;
            for &(n, _, _) in &deps {
                assert_eq!(n, CrateNum::new(expected_cnum));
                expected_cnum += 1;
            }
        }

        // We're just going to write a list of crate 'name-hash-version's, with
        // the assumption that they are numbered 1 to n.
        // FIXME (#2166): This is not nearly enough to support correct versioning
        // but is enough to get transitive crate dependencies working.
        let mut hasher = PublicApiHasher::default();
        let mut check_hasher = self.dual_check.then(PublicApiHasher::default);
        let array = self.lazy_array(deps.into_iter().map(|(cnum, dep, global)| {
            let CrateDep { name, hash: _, host_hash, kind, is_private } = &dep;
            // Both graphs cover every dependency's implicit roots here. Individual
            // definitions contribute only where the current graph reaches them.
            let mut digest = |hasher: &mut PublicApiHasher, global: Fingerprint| {
                hasher.digest(cnum, hcx);
                hasher.digest(name, hcx);
                hasher.digest(global, hcx);
                hasher.digest(host_hash, hcx);
                hasher.digest(kind, hcx);
                hasher.digest(is_private, hcx);
            };
            digest(&mut hasher, global);
            if let Some(check) = &mut check_hasher {
                digest(check, tcx.extern_global_check_hash(cnum).unwrap_or(global));
            }
            dep
        }));
        self.check_deps = check_hasher.and_then(|check| check.finish(hcx));
        Hashed { value: array, hash: hasher.finish(hcx) }
    }

    fn encode_target_modifiers<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<TargetModifier>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        hashed_lazy_array!(self, tcx.sess.opts.gather_target_modifiers(), hcx)
    }

    fn encode_enabled_denied_partial_mitigations<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<DeniedPartialMitigation>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        hashed_lazy_array!(self, tcx.sess.gather_enabled_denied_partial_mitigations(), hcx)
    }

    fn encode_lib_features<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(Symbol, FeatureStability)>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        let lib_features = tcx.lib_features(LOCAL_CRATE);
        hashed_lazy_array!(self, lib_features.to_sorted_vec(), hcx)
    }

    fn encode_stability_implications<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(Symbol, Symbol)>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        let implications = tcx.stability_implications(LOCAL_CRATE);
        let sorted = implications.to_sorted_stable_ord();
        hashed_lazy_array!(self, sorted.into_iter().map(|(k, v)| (*k, *v)), hcx)
    }

    fn encode_canonical_symbols<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(Symbol, DefIndex)>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        let canonical_symbols = &tcx.canonical_symbols(LOCAL_CRATE);
        hashed_lazy_array!(
            self,
            canonical_symbols.iter().map(|cs| (cs.symbol, cs.def_id)),
            hcx,
            |(symbol, def_id): (Symbol, DefId)| (symbol, def_id.index)
        )
    }

    fn encode_fake_doc_items<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<DefIndex>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        hashed_lazy_array!(
            self,
            tcx.fake_doc_items(LOCAL_CRATE).iter().copied(),
            hcx,
            |id: DefId| id.index
        )
    }

    fn encode_diagnostic_items<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(Symbol, DefIndex)>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        let diagnostic_items = &tcx.diagnostic_items(LOCAL_CRATE).name_to_id;
        hashed_lazy_array!(
            self,
            diagnostic_items.iter().map(|(name, id)| (*name, *id)),
            hcx,
            |(name, def_id): (Symbol, DefId)| (name, def_id.index)
        )
    }

    fn encode_lang_items<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(DefIndex, LangItem)>> {
        empty_proc_macro!(self);
        let lang_items = self.tcx.lang_items().iter();
        hashed_lazy_array!(
            self,
            lang_items.filter(|(_lang_item, def_id)| { def_id.is_local() }),
            hcx,
            |(lang_item, id): (LangItem, DefId)| (id.index, lang_item)
        )
    }

    fn encode_lang_items_missing<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<LangItem>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        hashed_lazy_array!(self, &tcx.lang_items().missing, hcx)
    }

    fn encode_stripped_cfg_items(&mut self) -> Unhashed<LazyArray<StrippedCfgItem<DefIndex>>> {
        self.with_record_mode(RecordMode::None, |ecx| {
            Unhashed(
                ecx.lazy_array(
                    ecx.tcx
                        .stripped_cfg_items(LOCAL_CRATE)
                        .iter()
                        .map(|item| item.clone().map_scope_id(|def_id| def_id.index)),
                ),
            )
        })
    }

    fn encode_traits<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<DefIndex>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;
        let visibilities = M::PUBLIC_API_FORMAT.then(|| tcx.effective_visibilities(()));
        let traits = tcx
            .traits(LOCAL_CRATE)
            .iter()
            .copied()
            .filter(|id| visibilities.is_none_or(|vis| vis.is_reachable(id.expect_local())));
        hashed_lazy_array!(self, traits, hcx, |id: DefId| id.index)
    }

    /// Encodes an index, mapping each trait to its (local) implementations.
    #[instrument(level = "debug", skip(self, hcx, policy))]
    fn encode_impls<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
        policy: PrivateImpls,
    ) -> GraphHashed<EncodedTraitImpls> {
        if self.is_proc_macro {
            let mut shapes = StableHasher::new();
            0usize.hash(&mut shapes);
            return GraphHashed(M::encode_trait_directory(self, Vec::new(), shapes));
        }

        let tcx = self.tcx;
        let mut trait_impls_map: FxIndexMap<DefId, Vec<(LocalDefId, Option<SimplifiedType>)>> =
            FxIndexMap::default();

        for id in tcx.hir_free_items() {
            let DefKind::Impl { of_trait } = tcx.def_kind(id.owner_id) else {
                continue;
            };
            let def_id = id.owner_id.to_def_id();

            if of_trait {
                let header = tcx.impl_trait_header(def_id);
                record!(self.tables.impl_trait_header[def_id] <- header, hcx);

                self.tables.impl_is_fully_generic_for_reflection.set_local_hashed(
                    def_id.expect_local(),
                    tcx.impl_is_fully_generic_for_reflection(def_id),
                    hcx,
                );

                self.tables.defaultness.set_local_hashed(
                    def_id.expect_local(),
                    tcx.defaultness(def_id),
                    hcx,
                );

                let trait_ref = header.trait_ref.instantiate_identity().skip_norm_wip();
                let simplified_self_ty = fast_reject::simplify_type(
                    self.tcx,
                    trait_ref.self_ty(),
                    TreatParams::InstantiateWithInfer,
                );
                trait_impls_map
                    .entry(trait_ref.def_id)
                    .or_default()
                    .push((id.owner_id.def_id, simplified_self_ty));

                let trait_def = tcx.trait_def(trait_ref.def_id);
                if let Ok(mut an) = trait_def.ancestors(tcx, def_id)
                    && let Some(specialization_graph::Node::Impl(parent)) = an.nth(1)
                {
                    let raw_id = self.record_raw_def_id(parent);
                    self.tables.impl_parent.set_some_hashed(
                        def_id.index,
                        raw_id,
                        (def_id, parent),
                        hcx,
                    );
                }

                // if this is an impl of `CoerceUnsized`, create its
                // "unsized info", else just store None
                if tcx.is_lang_item(trait_ref.def_id, LangItem::CoerceUnsized) {
                    let coerce_unsized_info = tcx.coerce_unsized_info(def_id).unwrap();
                    record!(self.tables.coerce_unsized_info[def_id] <- coerce_unsized_info, hcx);
                }
            }
        }

        M::encode_trait_impls(self, &trait_impls_map, hcx, policy)
    }

    #[instrument(level = "debug", skip(self, hcx))]
    fn encode_incoherent_impls<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<IncoherentImpls>> {
        empty_proc_macro!(self);
        let tcx = self.tcx;

        let mut hasher = PublicApiHasher::default();
        let all_impls: Vec<_> = tcx
            .crate_inherent_impls(())
            .0
            .incoherent_impls
            .iter()
            .map(|(&simp, impls)| IncoherentImpls {
                self_ty: self.lazy({
                    hasher.digest(simp, hcx);
                    simp
                }),
                impls: self.lazy_array({
                    hasher.digest(impls, hcx);
                    impls.iter().map(|def_id| def_id.local_def_index)
                }),
            })
            .collect();

        Hashed { value: self.lazy_array(&all_impls), hash: hasher.finish(hcx) }
    }

    fn encode_exportable_items<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> GraphHashed<LazyArray<DefIndex>> {
        empty_proc_macro!(self);
        if M::PUBLIC_API_FORMAT {
            for def_id in self.tcx.exportable_items(LOCAL_CRATE) {
                self.tables.is_exportable.set_local_hashed(def_id.expect_local(), true, hcx);
            }
            GraphHashed(Default::default())
        } else {
            GraphHashed(self.lazy_array(
                self.tcx.exportable_items(LOCAL_CRATE).iter().map(|def_id| def_id.index),
            ))
        }
    }

    fn encode_stable_order_of_exportable_impls<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(DefIndex, usize)>> {
        empty_proc_macro!(self);
        let stable_order_of_exportable_impls =
            self.tcx.stable_order_of_exportable_impls(LOCAL_CRATE);
        hashed_lazy_array!(
            self,
            stable_order_of_exportable_impls.iter().map(|(id, idx)| (*id, *idx)),
            hcx,
            |(def_id, idx): (DefId, usize)| (def_id.index, idx)
        )
    }

    // Encodes all symbols exported from this crate into the metadata.
    //
    // This pass is seeded off the reachability list calculated in the
    // middle::reachable module but filters out items that either don't have a
    // symbol associated with them (they weren't translated) or if they're an FFI
    // definition (as that's not defined in this crate).
    fn encode_exported_symbols(
        &mut self,
        exported_symbols: &[(ExportedSymbol<'tcx>, SymbolExportInfo)],
    ) -> Unhashed<LazyArray<(ExportedSymbol<'static>, SymbolExportInfo)>> {
        empty_proc_macro!(self);

        Unhashed(self.lazy_array_with(exported_symbols, |ecx, entry| {
            if entry.1.is_relevant_for_c_linker() {
                entry.encode(ecx);
            } else {
                ecx.with_record_mode(RecordMode::None, |ecx| entry.encode(ecx));
            }
        }))
    }

    fn encode_exported_generic_symbols<'h>(
        &mut self,
        exported_symbols: &[(ExportedSymbol<'tcx>, SymbolExportInfo)],
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<(ExportedSymbol<'static>, SymbolExportInfo)>> {
        empty_proc_macro!(self);

        self.with_record_mode(RecordMode::None, |this| {
            // Keep the original stream, type shorthands and hashes intact. Save positions
            // for large tables so a green consumer can cheaply read one newly needed row.
            if exported_symbols.len() < 256 {
                return hashed_lazy_array!(this, exported_symbols.iter(), hcx);
            }
            let mut positions = Vec::with_capacity(exported_symbols.len());
            let mut hasher = PublicApiHasher::default();
            let value = this.lazy_array_with(exported_symbols, |ecx, symbol| {
                hasher.digest(&symbol, hcx);
                if let LazyState::NodeStart(_) = ecx.lazy_state
                    && let Ok(pos) = u32::try_from(ecx.position())
                {
                    positions.push(pos.to_le_bytes());
                }
                symbol.encode(ecx);
            });
            // Index only arrays whose entries can each be decoded independently
            // from the original NodeStart state.
            if positions.len() == exported_symbols.len() {
                this.generic_export_positions = positions;
            }
            Hashed { value, hash: hasher.finish(hcx) }
        })
    }

    fn encode_dylib_dependency_formats<'h>(
        &mut self,
        hcx: &mut impl PublicApiHashState<'h>,
    ) -> Hashed<LazyArray<Option<LinkagePreference>>> {
        empty_proc_macro!(self);
        let arr = dylib_dependency_formats(self.tcx).into_iter().flatten();
        hashed_lazy_array!(self, arr.map(|(_id, slot)| slot), hcx)
    }
}

/// Free, monomorphic constants are evaluated during analysis. For a large literal
/// table, use that result in check metadata so a green query need not load and
/// re-encode the much larger CTFE body. Leave local MIR and evaluation unchanged.
fn metadata_const<'tcx>(
    tcx: TyCtxt<'tcx>,
    def_id: LocalDefId,
) -> Option<(rustc_middle::mir::ConstValue, Ty<'tcx>)> {
    if let Some(value) = tcx.trivial_const(def_id) {
        return Some(value);
    }
    if tcx.def_kind(def_id) != DefKind::Const
        || tcx.codegen_output_mode(()).0
        || tcx.crate_types() != [CrateType::Rlib]
        || tcx.is_sdylib_interface_build()
        || !tcx.sess.opts.output_types.contains_key(&OutputType::Metadata)
        || tcx.sess.opts.unstable_opts.always_encode_mir
        || tcx.sess.opts.unstable_opts.validate_mir
    {
        return None;
    }

    let hir::ExprKind::Array(rows) = tcx.hir_maybe_body_owned_by(def_id)?.value.kind else {
        return None;
    };
    // Amortize the eligibility check and allocation encoding over many literals.
    if rows.len() < 128
        || tcx.generics_of(def_id).count() != 0
        || tcx.const_of_item(def_id).is_some()
    {
        return None;
    }

    fn leaf(ty: Ty<'_>) -> bool {
        match ty.kind() {
            ty::Bool | ty::Char | ty::Int(_) | ty::Uint(_) => true,
            ty::Ref(_, referent, hir::Mutability::Not) => {
                matches!(referent.kind(), ty::Str)
                    || matches!(referent.kind(), ty::Slice(byte) if matches!(byte.kind(), ty::Uint(ty::UintTy::U8)))
            }
            _ => false,
        }
    }

    let ty = tcx.type_of(def_id).instantiate_identity().skip_norm_wip();
    let ty::Array(row, _) = *ty.kind() else { return None };
    let supported = match row.kind() {
        ty::Tuple(fields) => fields.iter().all(leaf),
        // Bare string tables already have a compact MIR representation.
        ty::Ref(_, t, _) if t.is_str() => false,
        _ => leaf(row),
    };
    // Admit only literals and flat tuples. Do not replace operations with
    // observable evaluation or omit any promoted bodies.
    if !supported
        || !rows.iter().all(|row| match row.kind {
            hir::ExprKind::Lit(_) => true,
            hir::ExprKind::Tup(fields) => {
                fields.iter().all(|field| matches!(field.kind, hir::ExprKind::Lit(_)))
            }
            _ => false,
        })
        || !tcx.promoted_mir(def_id).is_empty()
    {
        return None;
    }
    Some((tcx.const_eval_poly(def_id.to_def_id()).ok()?, ty))
}

/// Used to prefetch queries which will be needed later by metadata encoding.
/// Only a subset of the queries are actually prefetched to keep this code smaller.
fn prefetch_mir(tcx: TyCtxt<'_>) {
    if !tcx.codegen_output_mode(()).0 {
        // We won't emit MIR, so don't prefetch it.
        return;
    }

    let reachable_set = tcx.reachable_set(());
    par_for_each_in(tcx.mir_keys(()), |&&def_id| {
        if tcx.is_trivial_const(def_id) {
            return;
        }
        let (encode_const, encode_opt) = should_encode_mir(tcx, reachable_set, def_id);

        if encode_const {
            tcx.ensure_done().mir_for_ctfe(def_id);
        }
        if encode_opt {
            tcx.ensure_done().optimized_mir(def_id);
        }
        if encode_opt || encode_const {
            tcx.ensure_done().promoted_mir(def_id);
        }
    })
}

// NOTE(eddyb) The following comment was preserved for posterity, even
// though it's no longer relevant as EBML (which uses nested & tagged
// "documents") was replaced with a scheme that can't go out of bounds.
//
// And here we run into yet another obscure archive bug: in which metadata
// loaded from archives may have trailing garbage bytes. Awhile back one of
// our tests was failing sporadically on the macOS 64-bit builders (both nopt
// and opt) by having ebml generate an out-of-bounds panic when looking at
// metadata.
//
// Upon investigation it turned out that the metadata file inside of an rlib
// (and ar archive) was being corrupted. Some compilations would generate a
// metadata file which would end in a few extra bytes, while other
// compilations would not have these extra bytes appended to the end. These
// extra bytes were interpreted by ebml as an extra tag, so they ended up
// being interpreted causing the out-of-bounds.
//
// The root cause of why these extra bytes were appearing was never
// discovered, and in the meantime the solution we're employing is to insert
// the length of the metadata to the start of the metadata. Later on this
// will allow us to slice the metadata to the precise length that we just
// generated regardless of trailing bytes that end up in it.

#[derive(Default)]
pub struct EncodedMetadata {
    // The declaration order matters because `full_metadata` should be dropped
    // before `_temp_dir`.
    full_metadata: Option<Mmap>,
    // This is an optional stub metadata containing only the crate header.
    // The header should be very small, so we load it directly into memory.
    stub_metadata: Option<Vec<u8>>,
    // The path containing the metadata, to record as work product.
    path: Option<Box<Path>>,
    // We need to carry MaybeTempDir to avoid deleting the temporary
    // directory while accessing the Mmap.
    _temp_dir: Option<MaybeTempDir>,
}

impl EncodedMetadata {
    /// The independently optional work-product containing the prefix-reuse manifest.
    pub const PREFIX_WORK_PRODUCT_NAME: &'static str =
        WorkProduct::METADATA_PREFIX_WORKPRODUCT_CGU_NAME;

    /// Optional work-product describing the reusable metadata prefix.
    pub const PREFIX_MANIFEST_EXTENSION: &'static str = "ohm-prefix-v3";

    const STATIC_GRAPH_EXTENSION: &'static str = "ohm-static-graph-v1";

    /// Optional directories describing independent regions of the same rmeta.
    pub const MANIFEST_EXTENSIONS: [&'static str; 2] =
        [Self::PREFIX_MANIFEST_EXTENSION, Self::STATIC_GRAPH_EXTENSION];

    /// Stores the sidecar in the incremental session so output-tempdir cleanup cannot remove it.
    pub fn prefix_manifest_path(incr_comp_session: Option<&IncrCompSession>) -> Option<PathBuf> {
        Self::manifest_path(incr_comp_session, Self::PREFIX_MANIFEST_EXTENSION)
    }

    pub fn manifest_path(
        incr_comp_session: Option<&IncrCompSession>,
        extension: &str,
    ) -> Option<PathBuf> {
        let session_directory = &incr_comp_session?.new_session_directory;
        Some(session_directory.join(format!("{}.{extension}", Self::PREFIX_WORK_PRODUCT_NAME)))
    }

    #[inline]
    pub fn from_path(
        path: PathBuf,
        stub_path: Option<PathBuf>,
        temp_dir: Option<MaybeTempDir>,
    ) -> std::io::Result<Self> {
        let file = std::fs::File::open(&path)?;
        let file_metadata = file.metadata()?;
        if file_metadata.len() == 0 {
            return Ok(Self {
                full_metadata: None,
                stub_metadata: None,
                path: None,
                _temp_dir: None,
            });
        }
        let full_mmap = unsafe { Some(Mmap::map(file)?) };

        let stub =
            if let Some(stub_path) = stub_path { Some(std::fs::read(stub_path)?) } else { None };

        Ok(Self {
            full_metadata: full_mmap,
            stub_metadata: stub,
            path: Some(path.into()),
            _temp_dir: temp_dir,
        })
    }

    #[inline]
    pub fn full(&self) -> &[u8] {
        &self.full_metadata.as_deref().unwrap_or_default()
    }

    #[inline]
    pub fn stub_or_full(&self) -> &[u8] {
        self.stub_metadata.as_deref().unwrap_or(self.full())
    }

    #[inline]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl<S: Encoder> Encodable<S> for EncodedMetadata {
    fn encode(&self, s: &mut S) {
        self.stub_metadata.encode(s);

        let slice = self.full();
        slice.encode(s)
    }
}

impl<D: Decoder> Decodable<D> for EncodedMetadata {
    fn decode(d: &mut D) -> Self {
        let stub = <Option<Vec<u8>>>::decode(d);

        let len = d.read_usize();
        let full_metadata = if len > 0 {
            let mut mmap = MmapMut::map_anon(len).unwrap();
            mmap.copy_from_slice(d.read_raw_bytes(len));
            Some(mmap.make_read_only().unwrap())
        } else {
            None
        };

        Self { full_metadata, stub_metadata: stub, path: None, _temp_dir: None }
    }
}

fn encode_crate_root<'tcx, 'h, M: MetadataEncoder<'tcx>>(
    tcx: TyCtxt<'tcx>,
    path: &Path,
    hcx: StableHashState<'h>,
    hashes: &mut Option<CrateHashes>,
) {
    with_encode_metadata_header::<M>(tcx, path, |ecx| {
        // Encode all the entries and extra information in the crate,
        // culminating in the `CrateRoot` which points to all of it.
        let (root, unhashed, crate_hashes) = ecx.encode_crate_root(&mut M::public_api_hasher(hcx));
        *hashes = Some(crate_hashes);

        // Flush buffer to ensure backing file has the correct size.
        ecx.opaque.flush();
        // Record metadata size for self-profiling
        tcx.prof.artifact_size(
            "crate_metadata",
            "crate_metadata",
            ecx.opaque.file().metadata().unwrap().len(),
        );

        (root.position.get(), unhashed, crate_hashes.public_hash)
    });
}

/// Records the checksums serialized in the source map after the dependencies of the item prefix.
fn track_metadata_source_files(tcx: TyCtxt<'_>, source_files: FxIndexSet<usize>) {
    if tcx.dep_graph.is_fully_enabled() {
        for index in source_files {
            let id = tcx.sess.source_map().files()[index].stable_id;
            let _ = tcx.metadata_source_file_hash(id);
        }
    }
}

/// Refreshes the natively encoded metadata suffix while reusing unchanged item bytes.
fn try_reuse_metadata_prefix(
    tcx: TyCtxt<'_>,
    path: &Path,
    ref_path: Option<&Path>,
    metadata_dep_node: DepNode,
) -> Option<()> {
    if ref_path.is_some()
        || !tcx.sess.opts.unstable_opts.public_api_hash
        || tcx.sess.opts.unstable_opts.incremental_ignore_spans
        || tcx.sess.opts.unstable_opts.meta_stats
        || tcx.crate_types().contains(&CrateType::ProcMacro)
        || !tcx.dep_graph.is_fully_enabled()
    {
        return None;
    }

    let work_product =
        tcx.dep_graph.previous_work_product(&WorkProductId::from_cgu_name("metadata"))?;
    let session_directory = tcx.incr_comp_session?.old_session_directory.as_ref()?;
    let metadata_path = session_directory.join(work_product.saved_files.get("rmeta")?);
    let prefix_work_product = tcx.dep_graph.previous_work_product(
        &WorkProductId::from_cgu_name(EncodedMetadata::PREFIX_WORK_PRODUCT_NAME),
    )?;
    let manifest_path = session_directory
        .join(prefix_work_product.saved_files.get(EncodedMetadata::PREFIX_MANIFEST_EXTENSION)?);
    let changed_dep_node = if tcx.sess.opts.unstable_opts.metadata_crate_hash {
        DepNode::construct(tcx, DepKind::ohm_metadata_input_hashes, &())
    } else {
        DepNode::construct(tcx, DepKind::crate_hash, &LOCAL_CRATE)
    };
    let native = native_hash_mode(tcx);
    let dependencies = tcx.dep_graph.previous_dependencies_except_red(
        &metadata_dep_node,
        &changed_dep_node,
        |kind, suffix| {
            kind == DepKind::metadata_source_file_hash
                || (native
                    && suffix
                    && matches!(
                        kind,
                        DepKind::extern_def_public_hash | DepKind::public_global_hash
                    ))
        },
    )?;
    let permitted = if dependency_hash_refresh_allowed(tcx) {
        DependencyHashMode::refreshable(tcx)
    } else {
        DependencyHashMode::Tracked
    };
    let (manifest, dependency_hashes) = MetadataPrefixManifest::load(&manifest_path, permitted)?;
    let file = File::open(metadata_path).ok()?;
    // SAFETY: The previous work-product remains immutable; replacement metadata is written to a
    // freshly created inode and atomically renamed only after encoding completes.
    let previous_metadata = unsafe { Mmap::map(file).ok()? };
    let mut validation_files = metadata_prefix::ValidationFiles::default();
    if manifest.metadata_len != previous_metadata.len()
        || manifest.metadata_fingerprint != metadata_fingerprint(&previous_metadata)
        || manifest.stable_crate_id != tcx.stable_crate_id(LOCAL_CRATE).as_u64()
        || manifest.prefix_position < VERSION_OFFSET
        || manifest.prefix_position > previous_metadata.len()
        // A native dependency refresh may supply detached files for this check.
        || (!native && manifest.protected_spans.iter().any(|span| !span.unchanged(tcx, &validation_files)))
    {
        return None;
    }

    let source_files = tcx.sess.source_map().files();
    let mut required_source_files = FxIndexSet::default();
    for (source_file_id, previous_layout) in &manifest.source_files {
        let (index, source_file) = source_files
            .iter()
            .enumerate()
            .find(|(_, source_file)| source_file.stable_id == *source_file_id)?;
        if source_file.is_imported()
            || source_file_layout_fingerprint(tcx, source_file) != *previous_layout
            || !required_source_files.insert(index)
        {
            return None;
        }
    }
    drop(source_files);

    let mut metadata = MetadataBlob::new(slice_owned(previous_metadata, Deref::deref)).ok()?;
    metadata.check_compatibility(tcx.sess.cfg_version, || false).ok()?;
    let version = rustc_version(tcx.sess.cfg_version);
    // Reuse prefixes only from our own writer, even if an older input is readable.
    if metadata.encoded_compiler_version() != version {
        return None;
    }
    let mut version_encoder = MemEncoder::new();
    version.encode(&mut version_encoder);
    let preamble = VERSION_OFFSET + version_encoder.position();
    if manifest.prefix_position < preamble {
        return None;
    }
    let mut previous_root = metadata.get_root();
    let public_hash = metadata.get_crate_hashes().public_hash;
    let unhashed = metadata.get_root_unhashed();
    let (_, export_positions) = unhashed.dep_extra_filenames.incremental_tables();
    if !previous_root.public_api_hash_opt_enabled
        || previous_root.source_map.len != manifest.source_files.len()
        || unhashed.extra_filename != tcx.sess.opts.cg.extra_filename
        || !previous_root
            .decode_target_modifiers(&metadata)
            .eq(tcx.sess.opts.gather_target_modifiers())
        || !previous_root
            .decode_denied_partial_mitigations(&metadata)
            .eq(tcx.sess.gather_enabled_denied_partial_mitigations())
    {
        return None;
    }
    let mut updated_hashes = Vec::new();
    let mut changed = FxHashSet::default();
    if previous_root.crate_deps.num_elems != tcx.crates(()).len() {
        return None;
    }
    let mut checked_end = preamble;
    for ((mut previous, pos), (cnum, current, _)) in
        previous_root.crate_deps_with_hash_positions(&metadata).zip(crate_deps(tcx, false, false))
    {
        let end = pos.checked_add(size_of::<u128>())?;
        if pos < checked_end || end > manifest.prefix_position {
            return None;
        }
        let old_svh = previous.hash;
        if metadata.get(pos..end)? != old_svh.as_u128().to_le_bytes().as_slice() {
            return None;
        }
        checked_end = end;
        if old_svh != current.hash {
            if native {
                changed.insert(cnum);
            }
            previous.hash = current.hash;
            updated_hashes.push((pos, current.hash.as_u128().to_le_bytes()));
        }
        if previous != current {
            return None;
        }
    }
    if (!updated_hashes.is_empty()
        && !dependency_hashes.can_refresh(tcx, &changed, &mut validation_files))
        || (native
            && manifest.protected_spans.iter().any(|span| !span.unchanged(tcx, &validation_files)))
    {
        return None;
    }
    let is_terminal = matches!(previous_root.rdr_hashes, PublicHashes::TerminalCheck(_));
    let check_range = if let Some(items) = previous_root.rdr_hashes.check_items() {
        let ranges = items.local.encoded_range(&metadata)?;
        if ranges.start < manifest.prefix_position {
            return None;
        }
        Some(ranges)
    } else {
        None
    };
    let table_ranges = match &previous_root.rdr_hashes {
        PublicHashes::None => return None,
        PublicHashes::TerminalCheck(_) => None,
        PublicHashes::Items(items) | PublicHashes::CheckedItems(items, _) => {
            Some((items.local.encoded_range(&metadata)?, items.expn.encoded_range(&metadata)?))
        }
    };
    if table_ranges.as_ref().is_some_and(|(local, expn)| {
        local.start < manifest.prefix_position || expn.start < manifest.prefix_position
    }) {
        return None;
    }

    let (definition_span_count, definition_span_fingerprint) =
        metadata_definition_span_fingerprint(tcx)?;
    if manifest.definition_span_count != definition_span_count
        || manifest.definition_span_fingerprint != definition_span_fingerprint
    {
        return None;
    }
    let replay = if native {
        let DependencyHashMode::Native(inputs) = &dependency_hashes else {
            return None;
        };
        let PublicHashes::Items(items) = &previous_root.rdr_hashes else {
            return None;
        };
        Some(public_api_hasher::replay_hashes(tcx, &inputs.recipe, items)?)
    } else {
        None
    };
    let output_directory = path.parent()?;
    let temporary_file = tempfile::Builder::new()
        .prefix(".ohm-metadata-prefix-")
        .tempfile_in(output_directory)
        .ok()?;
    let prefix_position = manifest.prefix_position;
    // The export array is in the verified prefix, so copying it preserves the
    // byte positions in its optional index. The index itself follows the root.
    let mut export_index = None;
    if let Some(start) = export_positions {
        let exports = previous_root.exported_generic_symbols;
        let bytes = metadata.get(start.get()..)?.get(..exports.num_elems.checked_mul(4)?)?;
        let valid = exports.position.get()..prefix_position;
        let (positions, _) = bytes.as_chunks::<4>();
        if !positions.iter().all(|pos| valid.contains(&(u32::from_le_bytes(*pos) as usize))) {
            return None;
        }
        export_index = Some(bytes);
    }
    let mut refreshed_source_files = FxIndexSet::default();
    with_encode_metadata_header::<DefPathHashDefIdEncoder<'_>>(tcx, temporary_file.path(), |ecx| {
        let preamble = ecx.position();
        let mut start = preamble;
        for (pos, bytes) in updated_hashes {
            ecx.emit_raw_bytes(&metadata[start..pos]);
            ecx.emit_raw_bytes(&bytes);
            start = pos + bytes.len();
        }
        ecx.emit_raw_bytes(&metadata[start..prefix_position]);
        ecx.required_source_files = Some(required_source_files);
        ecx.metadata_prefix_manifest = Some(MetadataPrefixManifestBuilder {
            manifest,
            dependency_hashes,
            protected_span_keys: FxHashSet::default(),
            definition_span_hasher: StableHasher::new(),
        });

        let (source_map, source_files) = ecx.encode_source_map();
        previous_root.source_map = source_map.0;
        refreshed_source_files = source_files;
        tcx.with_stable_hashing_context(|hcx| {
            let mut hcx = DefPathHashDefIdEncoder::<true>::public_api_hasher(hcx);
            previous_root.target_modifiers = ecx.encode_target_modifiers(&mut hcx).value;
            previous_root.denied_partial_mitigations =
                ecx.encode_enabled_denied_partial_mitigations(&mut hcx).value;
        });
        if let Some(hashes) = &replay {
            previous_root.rdr_hashes = PublicHashes::Items(hashes.items.encode(ecx, hashes.global));
        } else if let PublicHashes::Items(items) | PublicHashes::CheckedItems(items, _) =
            &mut previous_root.rdr_hashes
        {
            let (local, expn) = table_ranges.unwrap();
            items.local = relocate_metadata_table(ecx, &metadata, items.local, local);
            items.expn = relocate_metadata_table(ecx, &metadata, items.expn, expn);
        }
        if let PublicHashes::CheckedItems(_, items) = &mut previous_root.rdr_hashes {
            items.local =
                relocate_metadata_table(ecx, &metadata, items.local, check_range.unwrap());
        }
        let root: LazyValue<CrateRoot> = ecx.lazy(previous_root);
        ecx.finish_crate_hash();
        let unhashed = ecx.encode_unhashed_crate_root();
        if let Some(bytes) = export_index {
            ecx.emit_raw_bytes(super::GENERIC_EXPORT_INDEX);
            ecx.emit_raw_bytes(bytes);
        }
        // Terminal metadata uses its exact private hash for rustc readers. Refresh that
        // identity even when just the source map changed and the Cargo key survived.
        let public_hash = if is_terminal {
            *tcx.untracked().local_crate_hash.get().unwrap()
        } else {
            replay.as_ref().map_or(public_hash, |hashes| hashes.public)
        };
        (root.position.get(), unhashed, public_hash)
    });
    temporary_file
        .persist(path)
        .unwrap_or_else(|failure| tcx.dcx().emit_fatal(FailWriteFile { path, err: failure.error }));

    // Keep the original dependency closure and ordering, including the current private hash.
    tcx.dep_graph.with_task(
        metadata_dep_node,
        tcx,
        || {
            for dependency in dependencies {
                if let Some(dependency) = dependency {
                    tcx.dep_graph.read_index(dependency);
                } else if tcx.sess.opts.unstable_opts.metadata_crate_hash {
                    let _ = tcx.ohm_metadata_input_hashes(());
                    if let Some(hashes) = &replay {
                        for &id in &hashes.externs {
                            tcx.ensure_ok().extern_def_public_hash(id);
                        }
                        for &krate in tcx.crates(()) {
                            tcx.ensure_ok().public_global_hash(krate);
                        }
                    }
                } else {
                    let _ = tcx.crate_hash(LOCAL_CRATE);
                }
            }
            track_metadata_source_files(tcx, refreshed_source_files);
        },
        None,
    );
    if let Ok(metadata) = std::fs::metadata(path) {
        tcx.prof.artifact_size("crate_metadata", "crate_metadata", metadata.len());
    }
    info!(target: "ohm_metadata_reuse", "reused metadata item prefix with a freshly encoded source map");
    Some(())
}

#[instrument(level = "trace", skip(tcx))]
pub fn encode_metadata(tcx: TyCtxt<'_>, path: &Path, ref_path: Option<&Path>) {
    // Since encoding metadata is not in a query, and nothing is cached,
    // there's no need to do dep-graph tracking for any of it.
    tcx.dep_graph.assert_ignored();

    let _prof_timer = tcx.prof.verbose_generic_activity("generate_crate_metadata");

    let dep_node = tcx.metadata_dep_node();

    // A green metadata work product includes both hashes needed to regenerate its stub.
    if tcx.dep_graph.is_fully_enabled()
        && let incr_comp_session = tcx.incr_comp_session.unwrap()
        && let Some(old_incr_comp_session_dir) = &incr_comp_session.old_session_directory
        && let work_product_id =
            WorkProductId::from_cgu_name(WorkProduct::METADATA_WORKPRODUCT_CGU_NAME)
        && let Some(work_product) = tcx.dep_graph.previous_work_product(&work_product_id)
        && tcx.dep_graph.try_mark_green(tcx, &dep_node).is_some()
    {
        let saved_path = &work_product.saved_files[OutputType::Metadata.extension()];
        let source_file_in_incr_dir = &old_incr_comp_session_dir.join(saved_path);
        debug!("copying preexisting metadata from {source_file_in_incr_dir:?} to {path:?}");
        match rustc_fs_util::link_or_copy(&source_file_in_incr_dir, path) {
            Ok(_) => {}
            Err(err) => tcx.dcx().emit_fatal(FailCreateFileEncoder { err }),
        };

        if let Some(prefix) = tcx.dep_graph.previous_work_product(&WorkProductId::from_cgu_name(
            EncodedMetadata::PREFIX_WORK_PRODUCT_NAME,
        )) {
            for extension in EncodedMetadata::MANIFEST_EXTENSIONS {
                if let Some(saved) = prefix.saved_files.get(extension)
                    && let Some(next) =
                        EncodedMetadata::manifest_path(Some(incr_comp_session), extension)
                    && let Err(error) =
                        rustc_fs_util::link_or_copy(old_incr_comp_session_dir.join(saved), next)
                {
                    debug!(target: "ohm_metadata_reuse", ?error, "could not retain optional manifest");
                }
            }
        }

        // Read the SVH from the old metadata header.
        let file = std::fs::File::open(&source_file_in_incr_dir).unwrap();
        let mmap = unsafe { Mmap::map(file) }.unwrap();
        let owned = slice_owned(mmap, Deref::deref);
        let blob = MetadataBlob::new(owned);
        let hashes = blob.expect("file already created").get_crate_hashes();
        let hash = hashes.private_hash;
        tcx.untracked().local_crate_hash.set(hash).expect("local_crate_hash set twice");

        // Generate the metadata stub manually, as that is a small file compared to full metadata.
        if let Some(ref_path) = ref_path {
            let _prof_timer = tcx.prof.verbose_generic_activity("generate_crate_metadata_stub");

            with_encode_metadata_header::<DefIndexDefIdEncoder>(tcx, ref_path, |ecx| {
                let header: LazyValue<CrateHeader> = ecx.lazy(CrateHeader {
                    name: tcx.crate_name(LOCAL_CRATE),
                    triple: tcx.sess.opts.target_triple.clone(),
                    is_proc_macro_crate: false,
                    is_stub: true,
                });
                (header.position.get(), 0, hashes.public_hash)
            })
        }

        return;
    };

    if try_reuse_metadata_prefix(tcx, path, ref_path, dep_node).is_some() {
        return;
    }

    let encode = || encode_fresh_metadata(tcx, path, ref_path, dep_node);
    if let Some(threads) = tcx.sess.opts.jobs.frontend {
        let prefetch_exports = || {
            let _ = tcx.exported_non_generic_symbols(LOCAL_CRATE);
            let _ = tcx.exported_generic_symbols(LOCAL_CRATE);
        };
        if threads.get() > 1 && tcx.sess.opts.output_types.should_codegen() {
            // Start encoding once MIR is ready. The encoder waits for exported symbols on demand.
            let _timer = tcx.prof.verbose_generic_activity("metadata_export_prefetch_overlap");
            par_join(
                || {
                    prefetch_mir(tcx);
                    encode();
                },
                prefetch_exports,
            );
            return;
        }
        par_join(|| prefetch_mir(tcx), prefetch_exports);
    }
    encode();
}

fn encode_fresh_metadata(tcx: TyCtxt<'_>, path: &Path, ref_path: Option<&Path>, dep_node: DepNode) {
    let mut hashes = None;

    // Perform metadata encoding inside a task, so the dep-graph can check if any encoded
    // information changes, and maybe reuse the work product.
    tcx.dep_graph.with_task(
        dep_node,
        tcx,
        || {
            tcx.with_stable_hashing_context(|hcx| {
                let is_proc_macro = tcx.crate_types().contains(&CrateType::ProcMacro);
                let opts = &tcx.sess.opts.unstable_opts;
                if !opts.public_api_hash || is_proc_macro {
                    encode_crate_root::<DefIndexDefIdEncoder>(tcx, path, hcx, &mut hashes);
                } else if opts.metadata_crate_hash
                    && (opts.ohm_prefer_full_crate_hash || tcx.is_capped_library_check())
                {
                    // Cargo checks registry libraries without incremental state and caps their
                    // lints. A new package version also changes its identity, so distinguishing
                    // individual item changes rarely recovers work. For editable crates with
                    // these options the full hash may invalidate more consumers.
                    // Keep stable DefPathHash references and dependency public SVHs. The byte
                    // digest covers the encoded metadata, including those SVHs. Readers use it
                    // for all items when the reachability hashes are absent. Either representation
                    // is valid, so this untracked hint also accepts a green work product or prefix.
                    encode_crate_root::<DefPathHashDefIdEncoder<'_, false>>(
                        tcx,
                        path,
                        hcx,
                        &mut hashes,
                    );
                } else {
                    encode_crate_root::<DefPathHashDefIdEncoder<'_>>(tcx, path, hcx, &mut hashes);
                }
            })
        },
        None,
    );

    // Generate the metadata stub manually, as that is a small file compared to full metadata.
    if let Some(ref_path) = ref_path {
        let _prof_timer = tcx.prof.verbose_generic_activity("generate_crate_metadata_stub");

        with_encode_metadata_header::<DefIndexDefIdEncoder>(tcx, ref_path, |ecx| {
            let header: LazyValue<CrateHeader> = ecx.lazy(CrateHeader {
                name: tcx.crate_name(LOCAL_CRATE),
                triple: tcx.sess.opts.target_triple.clone(),
                is_proc_macro_crate: false,
                is_stub: true,
            });
            (header.position.get(), 0, hashes.expect("metadata was encoded").public_hash)
        })
    }
}

/// A metadata-only rlib has no native code whose identity depends on private HIR.
/// The metadata digest already includes everything exported, including MIR for const eval.
/// Retain private source and environment edits in the SVH without hashing every HIR owner.
fn hash_check_inputs(tcx: TyCtxt<'_>) -> Fingerprint {
    tcx.with_stable_hashing_context(|mut hcx| {
        // File registration and environment reads can occur in different orders.
        let mut hash = Fingerprint::ZERO;
        for file in tcx.sess.source_map().files().iter().filter(|f| !f.is_imported()) {
            let mut hasher = StableHasher::new();
            (0u8, file.stable_id, file.src_hash).stable_hash(&mut hcx, &mut hasher);
            hash = hash.combine_commutative(hasher.finish());
        }
        for input in tcx.sess.env_depinfo.borrow().iter() {
            let mut hasher = StableHasher::new();
            (1u8, *input).stable_hash(&mut hcx, &mut hasher);
            hash = hash.combine_commutative(hasher.finish());
        }
        hash
    })
}

fn with_encode_metadata_header<'tcx, M: MetadataEncoder<'tcx>>(
    tcx: TyCtxt<'tcx>,
    path: &Path,
    f: impl FnOnce(&mut EncodeContext<'_, 'tcx, M>) -> (usize, usize, Svh),
) {
    // By default the crate hash (SVH) is computed from the bytes of the encoded metadata,
    // Under `-Z metadata-crate-hash=no` the SVH comes from the legacy `crate_hash` query instead and
    // this hasher is never consulted, so we skip seeding it and feeding metadata bytes into it.
    let metadata_crate_hash = tcx.sess.opts.unstable_opts.metadata_crate_hash;
    // The SVH is an XXH3-128 digest of the encoded metadata bytes. XXH3 is a fast, non-cryptographic
    // hash; that is sufficient here because the SVH is only a change detector, is never keyed
    // secretly (it must be reproducible), and compiling a crate already runs its build scripts and
    // proc-macros, so the crate author is trusted regardless.
    let metadata_hasher = Arc::new(Mutex::new(XxHash3_128::new()));
    if metadata_crate_hash {
        // Fold in inputs that are not part of the encoded metadata bytes, reduced to a single
        // fingerprint via the stable hasher and then mixed into the byte digest.
        let body_hash = if M::PUBLIC_API_FORMAT && tcx.dep_graph.is_fully_enabled() {
            // Record this dependency last. The prefix proof needs the encoder's other inputs
            // checked before a private HIR edit stops normal green marking.
            tcx.dep_graph.with_ignore(|| tcx.ohm_metadata_input_hashes(()).0)
        } else if tcx.is_capped_library_check() {
            hash_check_inputs(tcx)
        } else {
            compute_hir_hash(tcx)
        };
        let supplement: Fingerprint = tcx.with_stable_hashing_context(|mut hcx| {
            let mut hasher = StableHasher::new();
            // Add dep_tracking_hash to ensure the SVH changes when any tracked flag changes.
            tcx.sess.opts.dep_tracking_hash(true).stable_hash(&mut hcx, &mut hasher);
            // Cover bodies and other inputs absent from the metadata bytes.
            body_hash.stable_hash(&mut hcx, &mut hasher);
            hasher.finish()
        });
        metadata_hasher.lock().unwrap().write(&supplement.to_le_bytes());
    }

    // Feed every flushed byte into `metadata_hasher` so the SVH covers the entire encoded metadata.
    let mut flush_strategy = {
        let metadata_hasher = Arc::clone(&metadata_hasher);
        move |bytes: &[u8]| metadata_hasher.lock().unwrap().write(bytes)
    };

    let mut encoder = if metadata_crate_hash {
        FileEncoder::with_flush_strategy(path, &mut flush_strategy)
    } else {
        FileEncoder::new(path)
    }
    .unwrap_or_else(|err| tcx.dcx().emit_fatal(FailCreateFileEncoder { err }));
    encoder.emit_raw_bytes(METADATA_HEADER);

    // Will be filled with the root position after encoding everything.
    encoder.emit_raw_bytes(&0u64.to_le_bytes());

    // Same with unhashed_position.
    encoder.emit_raw_bytes(&0u64.to_le_bytes());

    // Same with crate_hash.
    encoder.emit_raw_bytes(&Fingerprint::ZERO.to_le_bytes());
    encoder.emit_raw_bytes(&Fingerprint::ZERO.to_le_bytes());

    let source_map_files = tcx.sess.source_map().files();
    let source_file_cache = (Arc::clone(&source_map_files[0]), 0);
    let required_source_files = Some(FxIndexSet::default());
    drop(source_map_files);

    let mut ecx = EncodeContext {
        opaque: encoder,
        metadata_hasher: Arc::clone(&metadata_hasher),
        tcx,
        feat: tcx.features(),
        tables: Default::default(),
        lazy_state: LazyState::NoNode,
        span_shorthands: Default::default(),
        type_shorthands: Default::default(),
        predicate_shorthands: Default::default(),
        source_file_cache,
        interpret_allocs: Default::default(),
        static_graph: None,
        required_source_files,
        dual_check: M::HASH_PUBLIC_API
            && tcx.dep_graph.is_fully_enabled()
            && !tcx.sess.opts.unstable_opts.ohm_terminal_check_hash
            && tcx.sess.opts.unstable_opts.metadata_crate_hash
            && !tcx.codegen_output_mode(()).0
            && !tcx.sess.opts.unstable_opts.incremental_ignore_spans,
        exact_locations: Default::default(),
        check_deps: None,
        hash_declaration_text: M::HASH_PUBLIC_API
            && tcx.sess.opts.unstable_opts.ohm_terminal_check_hash
            && tcx.sess.opts.unstable_opts.metadata_crate_hash
            && !tcx.codegen_output_mode(()).0,
        declaration_spans: FxHashSet::default(),
        native_line_shapes: (M::HASH_PUBLIC_API
            && tcx.sess.opts.incremental.is_some()
            && tcx.crate_types().iter().any(|ty| ty.has_metadata())
            && tcx.codegen_output_mode(()).0)
            .then(FxHashMap::default),
        metadata_prefix_manifest: (M::HASH_PUBLIC_API && tcx.dep_graph.is_fully_enabled())
            .then(|| MetadataPrefixManifestBuilder::new(tcx)),
        is_proc_macro: tcx.crate_types().contains(&CrateType::ProcMacro),
        hygiene_ctxt: Default::default(),
        symbol_index_table: Default::default(),
        generic_export_positions: Vec::new(),
        spec_encoder_data: Default::default(),
        early_bodies: early::enabled(tcx).then(|| early::interface_bodies(tcx)),
    };

    // Encode the rustc version string in a predictable location.
    rustc_version(tcx.sess.cfg_version).encode(&mut ecx);

    let (root_position, unhashed_position, public_hash) = f(&mut ecx);

    // Make sure we report any errors from writing to the file.
    // If we forget this, compilation can succeed with an incomplete rmeta file,
    // causing an ICE when the rmeta file is read by another compilation.
    if let Err((path, err)) = ecx.opaque.finish() {
        tcx.dcx().emit_fatal(FailWriteFile { path: &path, err });
    }

    let mut file = ecx.opaque.file();
    // We will return to this position after writing the root position and crate hash.
    let pos_before_seek = file.stream_position().unwrap();

    if let Err(err) = encode_root_position(file, root_position) {
        tcx.dcx().emit_fatal(FailWriteFile { path: ecx.opaque.path(), err });
    }

    if let Err(err) = encode_unhashed_position(file, unhashed_position) {
        tcx.dcx().emit_fatal(FailWriteFile { path: ecx.opaque.path(), err });
    }

    let hash = tcx
        .untracked()
        .local_crate_hash
        .get()
        .copied()
        .expect("local_crate_hash set during encoding");
    if let Err(err) = encode_crate_hashes(file, hash, public_hash) {
        tcx.dcx().emit_fatal(FailWriteFile { path: ecx.opaque.path(), err });
    }

    if let Err(err) = file.seek(SeekFrom::Start(pos_before_seek)) {
        tcx.dcx().emit_fatal(FailWriteFile { path: ecx.opaque.path(), err });
    }

    if (ecx.static_graph.is_some() || ecx.metadata_prefix_manifest.is_some())
        && let Ok(file) = File::open(path)
        // SAFETY: Encoding and root-pointer patching are complete; this invocation owns the
        // metadata output and the mapping is dropped before any later atomic rename.
        && let Ok(metadata) = unsafe { Mmap::map(file) }
    {
        if let Some(graph) = ecx.static_graph.take() {
            let _ = graph.save(tcx, &metadata);
        }
        if let Some(mut builder) = ecx.metadata_prefix_manifest.take() {
            builder.manifest.metadata_len = metadata.len();
            builder.manifest.metadata_fingerprint = metadata_fingerprint(&metadata);
            if let Err(error) =
                builder.manifest.save(tcx.incr_comp_session, &builder.dependency_hashes)
            {
                debug!(target: "ohm_metadata_reuse", ?error, "could not persist metadata prefix manifest");
            }
        }
    }
}

fn encode_root_position(mut file: &File, pos: usize) -> Result<(), std::io::Error> {
    file.seek(SeekFrom::Start(ROOT_POS_OFFSET as u64))?;
    file.write_all(&pos.to_le_bytes())?;
    Ok(())
}

fn encode_unhashed_position(mut file: &File, pos: usize) -> Result<(), std::io::Error> {
    file.seek(SeekFrom::Start(UNHASHED_POS_OFFSET as u64))?;
    file.write_all(&pos.to_le_bytes())?;
    Ok(())
}

fn encode_crate_hashes(mut file: &File, hash: Svh, public_hash: Svh) -> Result<(), std::io::Error> {
    file.seek(SeekFrom::Start(CRATE_HASH_OFFSET as u64))?;
    file.write_all(&hash.as_fingerprint().to_le_bytes())?;
    file.write_all(&public_hash.as_fingerprint().to_le_bytes())?;
    Ok(())
}

pub(crate) fn provide(providers: &mut Providers) {
    *providers = Providers {
        doc_link_resolutions: |tcx, def_id| {
            tcx.resolutions(())
                .doc_link_resolutions
                .get(&def_id)
                .unwrap_or_else(|| span_bug!(tcx.def_span(def_id), "no resolutions for a doc link"))
        },
        doc_link_traits_in_scope: |tcx, def_id| {
            tcx.resolutions(()).doc_link_traits_in_scope.get(&def_id).unwrap_or_else(|| {
                span_bug!(tcx.def_span(def_id), "no traits in scope for a doc link")
            })
        },

        ..*providers
    }
}

/// Build a textual representation of an unevaluated constant expression.
///
/// If the const expression is too complex, an underscore `_` is returned.
/// For const arguments, it's `{ _ }` to be precise.
/// This means that the output is not necessarily valid Rust code.
///
/// Currently, only
///
/// * literals (optionally with a leading `-`)
/// * unit `()`
/// * blocks (`{ … }`) around simple expressions and
/// * paths without arguments
///
/// are considered simple enough. Simple blocks are included since they are
/// necessary to disambiguate unit from the unit type.
/// This list might get extended in the future.
///
/// Without this censoring, in a lot of cases the output would get too large
/// and verbose. Consider `match` expressions, blocks and deeply nested ADTs.
/// Further, private and `doc(hidden)` fields of structs would get leaked
/// since HIR datatypes like the `body` parameter do not contain enough
/// semantic information for this function to be able to hide them –
/// at least not without significant performance overhead.
///
/// Whenever possible, prefer to evaluate the constant first and try to
/// use a different method for pretty-printing. Ideally this function
/// should only ever be used as a fallback.
pub fn rendered_const<'tcx>(tcx: TyCtxt<'tcx>, body: &hir::Body<'_>, def_id: LocalDefId) -> String {
    let value = body.value;

    #[derive(PartialEq, Eq)]
    enum Classification {
        Literal,
        Simple,
        Complex,
    }

    use Classification::*;

    fn classify(expr: &hir::Expr<'_>) -> Classification {
        match &expr.kind {
            hir::ExprKind::Unary(hir::UnOp::Neg, expr) => {
                if matches!(expr.kind, hir::ExprKind::Lit(_)) { Literal } else { Complex }
            }
            hir::ExprKind::Lit(_) => Literal,
            hir::ExprKind::Tup([]) => Simple,
            hir::ExprKind::Block(hir::Block { stmts: [], expr: Some(expr), .. }, _) => {
                if classify(expr) == Complex { Complex } else { Simple }
            }
            // Paths with a self-type or arguments are too “complex” following our measure since
            // they may leak private fields of structs (with feature `adt_const_params`).
            // Consider: `<Self as Trait<{ Struct { private: () } }>>::CONSTANT`.
            // Paths without arguments are definitely harmless though.
            hir::ExprKind::Path(hir::QPath::Resolved(_, hir::Path { segments, .. })) => {
                if segments.iter().all(|segment| segment.args.is_none()) { Simple } else { Complex }
            }
            // FIXME: Claiming that those kinds of QPaths are simple is probably not true if the Ty
            //        contains const arguments. Is there a *concise* way to check for this?
            hir::ExprKind::Path(hir::QPath::TypeRelative(..)) => Simple,
            _ => Complex,
        }
    }

    match classify(value) {
        // For non-macro literals, we avoid invoking the pretty-printer and use the source snippet
        // instead to preserve certain stylistic choices the user likely made for the sake of
        // legibility, like:
        //
        // * hexadecimal notation
        // * underscores
        // * character escapes
        //
        // FIXME: This passes through `-/*spacer*/0` verbatim.
        Literal
            if !value.span.from_expansion()
                && let Ok(snippet) = tcx.sess.source_map().span_to_snippet(value.span) =>
        {
            snippet
        }

        // Otherwise we prefer pretty-printing to get rid of extraneous whitespace, comments and
        // other formatting artifacts.
        Literal | Simple => id_to_string(&tcx, body.id().hir_id),

        // FIXME: Omit the curly braces if the enclosing expression is an array literal
        //        with a repeated element (an `ExprKind::Repeat`) as in such case it
        //        would not actually need any disambiguation.
        Complex => {
            if tcx.def_kind(def_id) == DefKind::AnonConst {
                "{ _ }".to_owned()
            } else {
                "_".to_owned()
            }
        }
    }
}

fn dependency_hash_refresh_allowed(tcx: TyCtxt<'_>) -> bool {
    tcx.dep_graph.is_fully_enabled()
        && tcx.sess.opts.unstable_opts.public_api_hash
        && !tcx.sess.opts.unstable_opts.incremental_ignore_spans
        && !tcx.sess.opts.unstable_opts.meta_stats
        && tcx.sess.opts.unstable_opts.embed_metadata
        && (!tcx.sess.opts.output_types.should_codegen()
            || tcx.sess.opts.unstable_opts.metadata_crate_hash)
        && !tcx.crate_types().contains(&CrateType::ProcMacro)
}

/// Native prefix reuse reads upstream public hashes after all inputs to the retained bytes.
fn native_hash_mode(tcx: TyCtxt<'_>) -> bool {
    tcx.sess.opts.output_types.should_codegen() && dependency_hash_refresh_allowed(tcx)
}

fn crate_deps(
    tcx: TyCtxt<'_>,
    refreshes_dependency_hashes: bool,
    terminal: bool,
) -> impl Iterator<Item = (CrateNum, CrateDep, Fingerprint)> + '_ {
    let native = native_hash_mode(tcx);
    tcx.crates(()).iter().map(move |&cnum| {
        let dep = CrateDep {
            name: tcx.crate_name(cnum),
            // Ordinary metadata encodes raw foreign DefIndices and must bind to the
            // exact producer. RDR metadata resolves foreign DefIds by DefPathHash.
            hash: if refreshes_dependency_hashes {
                // This serialized field is separately refreshed. The metadata input hash covers all upstream
                // identities and public SVHs, including changes to dependencies with no item reads.
                tcx.dep_graph.with_ignore(|| tcx.public_api_hash(cnum))
            } else if tcx.sess.opts.unstable_opts.public_api_hash {
                tcx.public_api_hash(cnum)
            } else {
                tcx.crate_hash(cnum)
            },
            host_hash: tcx.crate_host_hash(cnum),
            kind: tcx.crate_dep_kind(cnum),
            is_private: tcx.is_private_dep(cnum),
        };
        // Native hashes include the ordered globals in `combine_global`.
        let global = if native {
            Fingerprint::ZERO
        } else if terminal {
            tcx.extern_global_check_hash(cnum).unwrap_or_else(|| tcx.public_global_hash(cnum))
        } else {
            tcx.public_global_hash(cnum)
        };
        (cnum, dep, global)
    })
}

fn dylib_dependency_formats(
    tcx: TyCtxt<'_>,
) -> Option<impl Iterator<Item = (CrateNum, Option<LinkagePreference>)>> {
    let formats = tcx.dependency_formats(());
    formats.get(&CrateType::Dylib).map(|arr| {
        arr.iter().enumerate().skip(1 /* skip LOCAL_CRATE */).map(|(i, slot)| {
            (
                CrateNum::new(i),
                match *slot {
                    Linkage::NotLinked | Linkage::IncludedFromDylib => None,

                    Linkage::Dynamic => Some(LinkagePreference::RequireDynamic),
                    Linkage::Static => Some(LinkagePreference::RequireStatic),
                },
            )
        })
    })
}

#[inline(always)]
fn is_reachable_mod_child(
    effective_visibilities: &EffectiveVisibilities,
    child: &ModChild,
) -> bool {
    if child.reexport_chain.is_empty() {
        effective_visibilities.is_reachable(child.res.def_id().expect_local())
    } else {
        child.vis.is_public()
            && child.reexport_chain.iter().all(|reexport| {
                reexport.id().is_none_or(|id| {
                    !id.is_local() || effective_visibilities.is_reachable(id.expect_local())
                })
            })
    }
}
