use std::any::Any;
use std::hash::Hash;
use std::mem;
use std::sync::Arc;

use rustc_attr_ir::Deprecation;
use rustc_crate_store::{CrateStore, ExternCrate};
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::FxHashMap;
use rustc_data_structures::stable_hash::StableHasher;
use rustc_hir::def::{CtorKind, DefKind};
use rustc_hir::def_id::{CrateNum, DefId, DefIdMap, LOCAL_CRATE};
use rustc_hir::definitions::{DefKey, DefPath, DefPathHash};
use rustc_middle::arena::ArenaAllocatable;
use rustc_middle::middle::exported_symbols::{ExportedSymbol, SymbolExportLevel};
use rustc_middle::middle::resolve::{AmbigModChild, ModChild};
use rustc_middle::middle::stability::DeprecationEntry;
use rustc_middle::queries::ExternProviders;
use rustc_middle::query::LocalCrate;
use rustc_middle::ty::trait_def::UpstreamTraitImpls;
use rustc_middle::ty::{self, TyCtxt, TypeVisitable};
use rustc_middle::util::Providers;
use rustc_serialize::Decoder;
use rustc_session::StableCrateId;
use rustc_session::config::Lto;
use rustc_span::def_id::ModId;
use rustc_span::hygiene::ExpnId;
use rustc_span::{Span, Symbol, bug, kw};
use rustc_structures::CrateType;

use super::{Decodable, DecodeIterator};
use crate::creader::{CStore, LoadedMacro};
use crate::rmeta::AttrFlags;
use crate::rmeta::table::IsDefault;
use crate::{eii, foreign_modules, native_libs};

trait ProcessQueryValue<'tcx, T> {
    fn process_decoded(self, _tcx: TyCtxt<'tcx>, _err: impl Fn() -> !) -> T;
}

impl<T> ProcessQueryValue<'_, T> for T {
    #[inline(always)]
    fn process_decoded(self, _tcx: TyCtxt<'_>, _err: impl Fn() -> !) -> T {
        self
    }
}

// The `TypeVisitable` bound here is merely for `EarlyBinder`'s rigidness check.
impl<'tcx, T: TypeVisitable<TyCtxt<'tcx>>> ProcessQueryValue<'tcx, ty::EarlyBinder<'tcx, T>> for T {
    #[inline(always)]
    fn process_decoded(self, _tcx: TyCtxt<'_>, _err: impl Fn() -> !) -> ty::EarlyBinder<'tcx, T> {
        ty::EarlyBinder::bind_no_rigid_aliases(self)
    }
}

impl<T> ProcessQueryValue<'_, T> for Option<T> {
    #[inline(always)]
    fn process_decoded(self, _tcx: TyCtxt<'_>, err: impl Fn() -> !) -> T {
        if let Some(value) = self { value } else { err() }
    }
}

impl<'tcx, T: ArenaAllocatable<'tcx>> ProcessQueryValue<'tcx, &'tcx T> for Option<T> {
    #[inline(always)]
    fn process_decoded(self, tcx: TyCtxt<'tcx>, err: impl Fn() -> !) -> &'tcx T {
        if let Some(value) = self { tcx.arena.alloc(value) } else { err() }
    }
}

impl<T, E> ProcessQueryValue<'_, Result<Option<T>, E>> for Option<T> {
    #[inline(always)]
    fn process_decoded(self, _tcx: TyCtxt<'_>, _err: impl Fn() -> !) -> Result<Option<T>, E> {
        Ok(self)
    }
}

impl<'tcx, D: Decoder, T: Copy + Decodable<D>> ProcessQueryValue<'tcx, &'tcx [T]>
    for Option<DecodeIterator<T, D>>
{
    #[inline(always)]
    fn process_decoded(self, tcx: TyCtxt<'tcx>, err: impl Fn() -> !) -> &'tcx [T] {
        if let Some(iter) = self { tcx.arena.alloc_from_iter(iter) } else { err() }
    }
}

impl<'tcx, D: Decoder, T: Copy + Decodable<D>> ProcessQueryValue<'tcx, Option<&'tcx [T]>>
    for Option<DecodeIterator<T, D>>
{
    #[inline(always)]
    fn process_decoded(self, tcx: TyCtxt<'tcx>, _err: impl Fn() -> !) -> Option<&'tcx [T]> {
        if let Some(iter) = self { Some(&*tcx.arena.alloc_from_iter(iter)) } else { None }
    }
}

impl ProcessQueryValue<'_, Option<DeprecationEntry>> for Option<Deprecation> {
    #[inline(always)]
    fn process_decoded(self, _tcx: TyCtxt<'_>, _err: impl Fn() -> !) -> Option<DeprecationEntry> {
        self.map(DeprecationEntry::external)
    }
}

macro_rules! provide_one {
    ($tcx:ident, $def_id:ident, $other:ident, $cdata:ident, $store:ident, $name:ident => { table }) => {
        provide_one! {
            $tcx, $def_id, $other, $cdata, $store, $name => {
                $cdata
                    .root
                    .tables
                    .$name
                    .get($cdata, $def_id.index)
                    .map(|lazy| lazy.decode(($cdata, $tcx)))
                    .process_decoded($tcx, || panic!("{:?} does not have a {:?}", $def_id, stringify!($name)))
            }
        }
    };
    ($tcx:ident, $def_id:ident, $other:ident, $cdata:ident, $store:ident, $name:ident => { table_defaulted_array }) => {
        provide_one! {
            $tcx, $def_id, $other, $cdata, $store, $name => {
                let lazy = $cdata.root.tables.$name.get($cdata, $def_id.index);
                let value = if lazy.is_default() {
                    &[] as &[_]
                } else {
                    $tcx.arena.alloc_from_iter(lazy.decode(($cdata, $tcx)))
                };
                value.process_decoded($tcx, || panic!("{:?} does not have a {:?}", $def_id, stringify!($name)))
            }
        }
    };
    ($tcx:ident, $def_id:ident, $other:ident, $cdata:ident, $store:ident, $name:ident => { table_direct }) => {
        provide_one! {
            $tcx, $def_id, $other, $cdata, $store, $name => {
                // We don't decode `table_direct`, since it's not a Lazy, but an actual value
                $cdata
                    .root
                    .tables
                    .$name
                    .get($cdata, $def_id.index)
                    .process_decoded($tcx, || panic!("{:?} does not have a {:?}", $def_id, stringify!($name)))
            }
        }
    };
    ($tcx:ident, $def_id:ident, $other:ident, $cdata:ident, $store:ident, $name:ident => $compute:block) => {
        fn $name<'tcx>(
            $tcx: TyCtxt<'tcx>,
            def_id_arg: rustc_middle::queries::$name::Key<'tcx>,
        ) -> rustc_middle::queries::$name::ProvidedValue<'tcx> {
            let _prof_timer =
                $tcx.prof.generic_activity(concat!("metadata_decode_entry_", stringify!($name)));

            #[allow(unused_variables)]
            let ($def_id, $other) = def_id_arg.into_args();
            assert!(!$def_id.is_local());

            use rustc_middle::dep_graph::DepKind;
            let reads_metadata_input = match DepKind::$name {
                DepKind::public_api_hash | DepKind::crate_hash
                | DepKind::external_metadata_input_hash => false,
                DepKind::def_span | DepKind::def_ident_span
                | DepKind::mir_coroutine_runtime_info | DepKind::mir_coroutine_witnesses
                    if $tcx.dep_graph.is_fully_enabled()
                        && CStore::from_tcx($tcx).has_public_api_hash($def_id.krate) =>
                {
                    // The public check hash can stay stable when a declaration or
                    // coroutine location moves. Readers must revalidate the original
                    // spans, including when a check and a build share query results.
                    $tcx.ensure_ok().external_definition_span_input($def_id.krate);
                    false
                }
                DepKind::exported_non_generic_symbols => {
                    // Non-generic symbols are only consumed during linking and remain outside
                    // the public API hash.
                    $tcx.ensure_ok().crate_hash($def_id.krate);
                    false
                }
                _ => {
                    $tcx.ensure_ok().external_metadata_input_hash($def_id.krate);
                    true
                }
            };

            // The input hash provider may itself acquire the crate store during import resolution.
            let $store = CStore::from_tcx($tcx);
            let $cdata = $store.get_crate_data($def_id.krate);
            if reads_metadata_input && $cdata.forward_whole_crate_reads {
                $tcx.dep_graph.mark_whole_crate_read($tcx);
            }
            $compute
        }
    };
}

macro_rules! provide {
    ($tcx:ident, $def_id:ident, $other:ident, $cdata:ident, $store:ident,
      $($name:ident => { $($compute:tt)* })*) => {
        fn provide_extern(providers: &mut ExternProviders) {
            $(provide_one! {
                $tcx, $def_id, $other, $cdata, $store, $name => { $($compute)* }
            })*

            *providers = ExternProviders {
                $($name,)*
                ..*providers
            };
        }
    }
}

// small trait to work around different signature queries all being defined via
// the macro above.
trait IntoArgs {
    type This;
    type Other;
    fn into_args(self) -> (Self::This, Self::Other);
}

impl IntoArgs for DefId {
    type This = DefId;
    type Other = ();
    fn into_args(self) -> (DefId, ()) {
        (self, ())
    }
}

impl IntoArgs for ModId {
    type This = DefId;
    type Other = ();
    fn into_args(self) -> (DefId, ()) {
        (self.to_def_id(), ())
    }
}

impl IntoArgs for ExpnId {
    type This = ExpnId;
    type Other = ();
    fn into_args(self) -> (ExpnId, ()) {
        (self, ())
    }
}

impl IntoArgs for CrateNum {
    type This = DefId;
    type Other = ();
    fn into_args(self) -> (DefId, ()) {
        (self.as_def_id(), ())
    }
}

impl IntoArgs for (CrateNum, DefId) {
    type This = DefId;
    type Other = DefId;
    fn into_args(self) -> (DefId, DefId) {
        (self.0.as_def_id(), self.1)
    }
}

impl<'tcx> IntoArgs for ty::InstanceKind<'tcx> {
    type This = DefId;
    type Other = ();
    fn into_args(self) -> (DefId, ()) {
        (self.def_id(), ())
    }
}

provide! { tcx, def_id, other, cdata, cstore,
    explicit_item_bounds => { table_defaulted_array }
    explicit_item_self_bounds => { table_defaulted_array }
    explicit_clauses_of => { table }
    generics_of => {
        let wire = cdata.root.tables.generics_of.get(cdata, def_id.index).unwrap();
        wire.decode((cdata, tcx)).into_query(def_id)
    }
    late_bound_regions_span => {
        let wire = cdata.root.tables.generics_of.get(cdata, def_id.index).unwrap();
        wire.decode((cdata, tcx)).late_bound_region_source
    }
    inferred_outlives_of => { table_defaulted_array }
    explicit_super_clauses_of => { table_defaulted_array }
    explicit_implied_clauses_of => { table_defaulted_array }
    type_of => { table }
    type_alias_is_checked => { table_direct }
    variances_of => { table }
    fn_sig => { table }
    codegen_fn_attrs => { table }
    impl_trait_header => { table }
    impl_is_fully_generic_for_reflection => { table_direct }
    const_param_default => { table }
    object_lifetime_default => { table }
    thir_abstract_const => { table }
    optimized_mir => { table }
    mir_for_ctfe => { table }
    trivial_const => { table }
    closure_saved_names_of_captured_variables => { table }
    mir_coroutine_witnesses => { table }
    mir_coroutine_runtime_info => { table }
    promoted_mir => { table }
    def_span => { table }
    def_ident_span => { table }
    lookup_stability => { table }
    lookup_const_stability => { table }
    lookup_default_body_stability => { table }
    lookup_deprecation_entry => { table }
    params_in_repr => { table }
    def_kind => { cdata.def_kind(def_id.index) }
    impl_parent => { table }
    defaultness => { table_direct }
    constness => { table_direct }
    const_conditions => { table }
    explicit_implied_const_bounds => { table_defaulted_array }
    coerce_unsized_info => {
        Ok(cdata
            .root
            .tables
            .coerce_unsized_info
            .get(cdata, def_id.index)
            .map(|lazy| lazy.decode((cdata, tcx)))
            .process_decoded(tcx, || panic!("{def_id:?} does not have coerce_unsized_info")))
    }
    mir_const_qualif => { table }
    rendered_const => { table }
    rendered_precise_capturing_args => { table }
    asyncness => { table_direct }
    fn_arg_idents => { table }
    coroutine_kind => { table_direct }
    coroutine_for_closure => { table }
    coroutine_by_move_body_def_id => { table }
    eval_static_initializer => {
        Ok(cdata
            .root
            .tables
            .eval_static_initializer
            .get(cdata, def_id.index)
            .map(|lazy| lazy.decode((cdata, tcx)))
            .unwrap_or_else(|| panic!("{def_id:?} does not have eval_static_initializer")))
    }
    trait_def => { table }
    deduced_param_attrs => {
        // FIXME: `deduced_param_attrs` has some sketchy encoding settings,
        // where we don't encode unless we're optimizing, doing codegen,
        // and not incremental (see `encoder.rs`). I don't think this is right!
        cdata
            .root
            .tables
            .deduced_param_attrs
            .get(cdata, def_id.index)
            .map(|lazy| {
                &*tcx.arena.alloc_from_iter(lazy.decode((cdata, tcx)))
            })
            .unwrap_or_default()
    }
    opaque_ty_origin => { table }
    assumed_wf_types_for_rpitit => { table }
    collect_return_position_impl_trait_in_trait_tys => {
        Ok(cdata
            .root
            .tables
            .collect_return_position_impl_trait_in_trait_tys
            .get(cdata, def_id.index)
            .map(|lazy| lazy.decode((cdata, tcx)))
            .process_decoded(tcx, || panic!("{def_id:?} does not have collect_return_position_impl_trait_in_trait_tys")))
    }

    associated_types_for_impl_traits_in_trait_or_impl => { table }

    visibility => { cdata.get_visibility(tcx, def_id.index) }
    adt_def => { cdata.get_adt_def(tcx, def_id.index) }
    adt_destructor => { table }
    adt_async_destructor => { table }
    associated_item_def_ids => {
        tcx.arena.alloc_from_iter(cdata.get_associated_item_or_field_def_ids(tcx, def_id.index))
    }
    fields_have_root_context => {
        cdata.get_associated_item_or_field_def_ids(tcx, def_id.index)
            .all(|field| cdata.name_ctxt(tcx, field.index).is_some_and(|ctxt| ctxt.is_root()))
    }
    associated_item => { cdata.get_associated_item(tcx, def_id.index) }
    inherent_impls => { cdata.get_inherent_implementations_for_type(tcx, def_id.index) }
    attrs_for_def => { tcx.arena.alloc_from_iter(cdata.get_item_attrs(tcx, def_id.index)) }
    is_mir_available => { cdata.is_item_mir_available(def_id.index) }
    cross_crate_inlinable => { table_direct }

    dylib_dependency_formats => { cdata.get_dylib_dependency_formats(tcx) }
    is_private_dep => { cdata.private_dep }
    is_panic_runtime => { cdata.root.panic_runtime }
    is_compiler_builtins => { cdata.root.compiler_builtins }

    // FIXME: to be replaced with externally_implementable_items below
    has_global_allocator => { cdata.root.has_global_allocator }
    // FIXME: to be replaced with externally_implementable_items below
    has_alloc_error_handler => { cdata.root.has_alloc_error_handler }
    // FIXME: to be replaced with externally_implementable_items below
    has_panic_handler => { cdata.root.has_panic_handler }

    externally_implementable_items => {
        cdata.get_externally_implementable_items(tcx)
            .map(|(decl_did, (decl, impls))| (
                decl_did,
                (decl, impls.into_iter().collect())
            )).collect()
    }

    is_profiler_runtime => { cdata.root.profiler_runtime }
    required_panic_strategy => { cdata.root.required_panic_strategy }
    panic_in_drop_strategy => { cdata.root.panic_in_drop_strategy }
    extern_crate => { cdata.extern_crate.map(|c| &*tcx.arena.alloc(c)) }
    is_no_builtins => { cdata.root.no_builtins }
    symbol_mangling_version => { cdata.root.symbol_mangling_version }
    specialization_enabled_in => { cdata.root.specialization_enabled_in }
    reachable_non_generics => {
        assert!(!cdata.root.public_api_hash_opt_enabled, "reachable_non_generics is not available from rmetas where public_api_hash is enabled!");
        let reachable_non_generics = tcx
            .exported_non_generic_symbols(cdata.cnum)
            .iter()
            .filter_map(|&(exported_symbol, export_info)| {
                if let ExportedSymbol::NonGeneric(def_id) = exported_symbol {
                    Some((def_id, export_info))
                } else {
                    None
                }
            })
            .collect();

        reachable_non_generics
    }
    is_reachable_non_generic => {
        if cdata.root.public_api_hash_opt_enabled {
            cdata.root.tables.is_reachable_non_generic.get(cdata, def_id.index)
        } else {
            tcx.reachable_non_generics(def_id.krate).contains_key(&def_id)
        }
    }
    is_reachable_non_generic_with_export_level_c => {
        if cdata.root.public_api_hash_opt_enabled {
            cdata.root.tables.is_reachable_non_generic_with_export_level_c.get(cdata, def_id.index)
        } else {
            tcx.reachable_non_generics(def_id.krate)
                .get(&def_id)
                .is_some_and(|info| info.level == SymbolExportLevel::C)
        }
    }
    native_libraries => { cdata.get_native_libraries(tcx).collect() }
    foreign_modules => { cdata.get_foreign_modules(tcx).map(|m| (m.def_id, m)).collect() }
    crate_hash => {
        assert!(
            !tcx.sess.opts.unstable_opts.public_api_hash
            || !cdata.root.public_api_hash_opt_enabled
            || will_have_link_step(tcx),
            "Calling the crate_hash query for dependencies outside of proc-macro crates is unsound!"
        );
        cdata.private_hash()
    }
    public_api_hash => {
        tracing::debug!("public api hash: {} {}", cdata.name(), cdata.public_hash());
        cdata.public_hash()
    }
    external_metadata_input_hash => {
        let crate_types = tcx.crate_types();
        let rust_dylib =
            crate_types.iter().any(|ct| matches!(ct, CrateType::Dylib | CrateType::Sdylib));
        // Cross-crate LTO uses the highest export threshold of all requested outputs.
        let mixed_rust_lto = crate_types.len() > 1
            && crate_types.contains(&CrateType::Rlib)
            && matches!(tcx.sess.lto(), Lto::Thin | Lto::Fat);
        let hash = if (rust_dylib || mixed_rust_lto) && tcx.codegen_output_mode(()).1 {
            cdata.private_hash()
        } else {
            cdata.public_hash()
        };
        // The supplier's metadata describes canonical paths. Decoding can
        // resolve those paths to different incremental keys when several
        // versions compete for the same alternate identity. Revalidate the
        // decoded queries when any binding in this supplier's map changes.
        if !tcx.uses_incremental_keys() {
            return hash;
        }
        let aliases = tcx.untracked().suppliers.read();
        let mut bindings = cdata.dependencies().filter_map(|cnum| {
            let alias = aliases.get(cnum)?;
            Some((aliases.canonical(cnum).as_u64(), alias.id.as_u64()))
        }).peekable();
        if bindings.peek().is_none() {
            return hash;
        }
        let mut hasher = StableHasher::new();
        hash.as_fingerprint().hash(&mut hasher);
        for binding in bindings {
            binding.hash(&mut hasher);
        }
        rustc_data_structures::svh::Svh::new(hasher.finish())
    }
    crate_host_hash => { cdata.host_hash }
    crate_name => { cdata.root.header.name }
    num_extern_def_ids => { cdata.num_def_ids() }

    extra_filename => { tcx.arena.alloc_str(&cdata.extra_filename) }

    traits => { tcx.arena.alloc_from_iter(cdata.get_traits(tcx)) }
    trait_impls_in_crate => {
        // Decodes all trait impls in the crate (for rustdoc).
        tcx.arena.alloc_from_iter(cdata.trait_impls.iter().flat_map(|group| {
            group.impls.decode((cdata, tcx)).map(move |(index, _)| cdata.local_def_id(index))
        }))
    }
    implementations_of_trait => { cdata.get_implementations_of_trait(tcx, &cstore, other) }

    crate_dep_kind => { cdata.dep_kind }
    module_children => {
        tcx.arena.alloc_from_iter(cdata.get_module_children(tcx, def_id.index))
    }
    lib_features => { cdata.get_lib_features(tcx) }
    stability_implications => {
        cdata.get_stability_implications(tcx).iter().copied().collect()
    }
    stripped_cfg_items => { cdata.get_stripped_cfg_items(tcx, cdata.cnum) }
    intrinsic_raw => { cdata.get_intrinsic(tcx, def_id.index) }
    defined_lang_items => { cdata.get_lang_items(tcx) }
    diagnostic_items => { cdata.get_diagnostic_items(tcx) }
    canonical_symbols => { cdata.get_canonical_symbols(tcx) }
    fake_doc_items => { cdata.get_fake_doc_items(tcx) }
    missing_lang_items => { cdata.get_missing_lang_items(tcx) }

    missing_extern_crate_item => {
        matches!(cdata.extern_crate, Some(extern_crate) if !extern_crate.is_direct())
    }

    used_crate_source => { Arc::clone(&cdata.source) }
    debugger_visualizers => { cdata.get_debugger_visualizers(tcx) }

    exportable_items => {
        assert!(!cdata.root.public_api_hash_opt_enabled, "exportable_items is not available from rmetas where public_api_hash is enabled!");
        tcx.arena.alloc_from_iter(cdata.get_exportable_items(tcx))
    }
    is_exportable => {
        if cdata.root.public_api_hash_opt_enabled {
            cdata.root.tables.is_exportable.get(cdata, def_id.index)
        } else {
            tcx.exportable_items(def_id.krate).contains(&def_id)
        }
    }
    stable_order_of_exportable_impls => {
        tcx.arena.alloc(cdata.get_stable_order_of_exportable_impls(tcx).collect())
    }
    exported_non_generic_symbols => { cdata.exported_non_generic_symbols(tcx) }
    exported_generic_symbols => { cdata.exported_generic_symbols(tcx) }
    has_generic_symbols_for_c_linker => { cdata.root.has_generic_symbols_for_c_linker }

    crate_extern_paths => {
        tcx.arena.alloc_from_iter(cdata.source().paths().map(|p| tcx.arena.alloc_path(p)))
    }
    expn_that_defined => { cdata.get_expn_that_defined(tcx, def_id.index) }
    default_field => { cdata.get_default_field(tcx, def_id.index) }
    is_doc_hidden => { cdata.get_attr_flags(def_id.index).contains(AttrFlags::IS_DOC_HIDDEN) }
    doc_link_resolutions => { tcx.arena.alloc(cdata.get_doc_link_resolutions(tcx, def_id.index)) }
    doc_link_traits_in_scope => {
        tcx.arena.alloc_from_iter(cdata.get_doc_link_traits_in_scope(tcx, def_id.index))
    }
    anon_const_kind => { table }
    const_of_item => { table }
    args_known_to_outlive_alias_params => { table }
    extern_def_check_hash => {
        cdata.root.rdr_hashes.check_items()?.local.get(cdata, def_id.index)
    }
    extern_global_check_hash => {
        cdata.root.rdr_hashes.check_items().map(|items| items.public_global_hash)
    }
    extern_def_public_hash => {
        if let Some(rdr_hashes) = cdata.root.rdr_hashes.as_ref() {
            rdr_hashes
                .local
                .get(cdata, def_id.index)
                .unwrap_or_else(|| bug!("Trying to read public hash of definition {def_id:?}, categorized as private!"))
        } else {
            Fingerprint::from_le_bytes(cdata.public_hash().as_u128().to_le_bytes())
        }
    }
    extern_expn_public_hash => {
        if let Some(rdr_hashes) = cdata.root.rdr_hashes.as_ref() {
            rdr_hashes
                .expn
                .get(cdata, def_id.local_id)
                .unwrap_or_else(|| bug!("Trying to read public hash of expansion {def_id:?}, categorized as private!"))
        } else {
            Fingerprint::from_le_bytes(cdata.public_hash().as_u128().to_le_bytes())
        }
    }
    public_global_hash => {
        if let Some(rdr_hashes) = cdata.root.rdr_hashes.as_ref() {
            rdr_hashes.public_global_hash
        } else {
            Fingerprint::from_le_bytes(cdata.public_hash().as_u128().to_le_bytes())
        }
    }
}

pub(in crate::rmeta) fn provide(providers: &mut Providers) {
    provide_cstore_hooks(providers);
    providers.queries = rustc_middle::query::Providers {
        allocator_kind: |tcx, ()| CStore::from_tcx(tcx).allocator_kind(),
        alloc_error_handler_kind: |tcx, ()| CStore::from_tcx(tcx).alloc_error_handler_kind(),
        is_private_dep: |_tcx, LocalCrate| false,
        native_library: |tcx, id| {
            tcx.native_libraries(id.krate)
                .iter()
                .filter(|lib| native_libs::relevant_lib(tcx.sess, lib))
                .find(|lib| {
                    let Some(fm_id) = lib.foreign_module else {
                        return false;
                    };
                    let map = tcx.foreign_modules(id.krate);
                    map.get(&fm_id)
                        .expect("failed to find foreign module")
                        .foreign_items
                        .contains(&id)
                })
        },
        native_libraries: native_libs::collect,
        foreign_modules: foreign_modules::collect,
        externally_implementable_items: eii::collect,

        // Returns a map from a sufficiently visible external item (i.e., an
        // external item that is visible from at least one local module) to a
        // sufficiently visible parent (considering modules that re-export the
        // external item to be parents).
        visible_parent_map: |tcx, ()| {
            use std::collections::hash_map::Entry;
            use std::collections::vec_deque::VecDeque;

            let mut visible_parent_map: DefIdMap<DefId> = Default::default();
            // This is a secondary visible_parent_map, storing the DefId of
            // parents that re-export the child as `_`, module parents
            // which are `#[doc(hidden)]`, or `use` items that are themselves
            // `#[doc(hidden)]`. Since we prefer paths that don't do this,
            // merge this map at the end, only if we're missing keys from
            // the former.
            // This is a rudimentary check that does not catch all cases,
            // just the easiest.
            let mut fallback_map: FxHashMap<DefId, DefId> = Default::default();

            // Issue 46112: We want the map to prefer the shortest
            // paths when reporting the path to an item. Therefore we
            // build up the map via a breadth-first search (BFS),
            // which naturally yields minimal-length paths.
            //
            // Note that it needs to be a BFS over the whole forest of
            // crates, not just each individual crate; otherwise you
            // only get paths that are locally minimal with respect to
            // whatever crate we happened to encounter first in this
            // traversal, but not globally minimal across all crates.
            let bfs_queue = &mut VecDeque::new();

            for &cnum in tcx.crates(()) {
                // Ignore crates without a corresponding local `extern crate` item.
                if tcx.missing_extern_crate_item(cnum) {
                    continue;
                }

                bfs_queue.push_back(cnum.as_def_id());
            }

            let mut add_child = |bfs_queue: &mut VecDeque<_>, child: &ModChild, parent: DefId| {
                if !child.vis.is_public() {
                    return;
                }

                if let Some(def_id) = child.res.opt_def_id() {
                    let mut fallback = false;

                    if child.ident.name == kw::Underscore {
                        fallback = true;
                    }

                    if tcx.is_doc_hidden(parent) {
                        fallback = true;
                    }

                    // If the re-export itself is `#[doc(hidden)]`, deprioritize it.
                    // See PR #99698 for the case where the *parent* is doc-hidden.
                    if child
                        .reexport_chain
                        .first()
                        .and_then(|r| r.id())
                        .is_some_and(|id| tcx.is_doc_hidden(id))
                    {
                        fallback = true;
                    }

                    match visible_parent_map.entry(def_id) {
                        Entry::Occupied(mut entry) => {
                            if !fallback {
                                // If `child` is defined in crate `cnum`, ensure
                                // that it is mapped to a parent in `cnum`.
                                if def_id.is_local() && entry.get().is_local() {
                                    entry.insert(parent);
                                }
                            }
                        }
                        Entry::Vacant(entry) => {
                            if !fallback {
                                entry.insert(parent);
                            }

                            // Make sure that we have not already explored this child
                            // through a previous fallback entry further up the BFS,
                            // in which case we do not want to put it back into the BFS queue,
                            // nor record a new fallback parent.
                            if fallback_map.contains_key(&def_id) {
                                return;
                            }

                            if fallback {
                                // We do all of the same steps to fallback entries as to
                                // preferred entries, except for recording them in a separate map.
                                // It is important to not return early in the fallback cases to
                                // ensure that we extend the BFS to the children of fallback items.
                                fallback_map.insert(def_id, parent);
                            }

                            if child.res.module_like_def_id().is_some() {
                                bfs_queue.push_back(def_id);
                            }
                        }
                    }
                }
            };

            while let Some(def) = bfs_queue.pop_front() {
                for child in tcx.module_children(def).iter() {
                    add_child(bfs_queue, child, def);
                }
            }

            // Fill in any missing entries with the less preferable path.
            // If this path re-exports the child as `_`, we still use this
            // path in a diagnostic that suggests importing `::*`.
            // We must extend the fallback map with items from the visible parent map
            // as the extend call overrides existing entries from the latter map,
            // which we prefer over fallback entries.
            // FIXME: The Unord* APIs lack an efficient way of merging
            //        the values of one map for only the missing keys of the other map,
            //        which is required to merge the fallback map into the visible parent map.
            //        In the meantime, use an "ordered" map internally for fallback entries.
            #[allow(rustc::potential_query_instability)]
            for (child, parent) in fallback_map {
                visible_parent_map.entry(child).or_insert(parent);
            }

            visible_parent_map
        },

        dependency_formats: |tcx, ()| Arc::new(crate::dependency_format::calculate(tcx)),
        has_global_allocator: |tcx, LocalCrate| CStore::from_tcx(tcx).has_global_allocator(),
        has_alloc_error_handler: |tcx, LocalCrate| CStore::from_tcx(tcx).has_alloc_error_handler(),
        postorder_cnums: |tcx, ()| {
            tcx.arena.alloc_from_iter(
                CStore::from_tcx(tcx).crate_dependencies_in_postorder(LOCAL_CRATE).into_iter(),
            )
        },
        crates: |tcx, ()| {
            // The loaded-crate list is now frozen in the query cache; stop
            // mutating the cstore and stable crate id map from here on.
            tcx.untracked().freeze_cstore();
            tcx.arena.alloc_from_iter(CStore::from_tcx(tcx).iter_crate_data().map(|(cnum, _)| cnum))
        },
        upstream_trait_impls_inventory: |tcx, ()| {
            let crates = tcx.crates(());
            // `crates` enumerates the occupied slots in ascending order.
            let slots = crates.last().map_or(0, |cnum| cnum.as_usize() + 1);
            let hashes = tcx
                .arena
                .alloc_index_slice_from_iter(std::iter::repeat_n(Fingerprint::ZERO, slots));
            let cstore = CStore::from_tcx(tcx);
            for &cnum in crates {
                let cdata = cstore.get_crate_data(cnum);
                let mut hasher = StableHasher::new();
                cdata.root.stable_crate_id.hash(&mut hasher);
                cdata.trait_impls_key_hash(&cstore).hash(&mut hasher);
                hashes[cnum] = hasher.finish();
            }
            hashes
        },
        upstream_trait_impls_key_hash: |tcx, trait_id| {
            let hashes = tcx.upstream_trait_impls_inventory(());
            let trait_hash = tcx.def_path_hash(trait_id);
            let store = CStore::from_tcx(tcx);
            let directory =
                store.trait_impls.get_or_init(|| super::TraitImplDirectory::new(&store));
            let mut hasher = StableHasher::new();
            directory.visit(trait_hash, None, |post| {
                hashes[post.supplier].hash(&mut hasher);
            });
            hasher.finish()
        },
        used_crates: |tcx, ()| {
            // The loaded-crate list is now frozen in the query cache; stop
            // mutating the cstore and stable crate id map from here on.
            tcx.untracked().freeze_cstore();
            tcx.arena.alloc_from_iter(
                CStore::from_tcx(tcx)
                    .iter_crate_data()
                    .filter_map(|(cnum, data)| data.used().then_some(cnum)),
            )
        },
        duplicate_crate_names: |tcx, c: CrateNum| {
            let name = tcx.crate_name(c);
            tcx.arena.alloc_from_iter(
                tcx.crates(())
                    .into_iter()
                    .filter(|k| tcx.crate_name(**k) == name && **k != c)
                    .map(|c| *c),
            )
        },
        ..providers.queries
    };
    provide_extern(&mut providers.extern_queries);
    providers.extern_queries.external_definition_span_input = |tcx, cnum| {
        let input = tcx.external_metadata_input_hash(cnum);
        let full = CStore::from_tcx(tcx).get_crate_data(cnum).private_hash();
        let mut hasher = StableHasher::new();
        (input, full).hash(&mut hasher);
        hasher.finish()
    };
    providers.extern_queries.external_incoherent_impls_input = |tcx, cnum| {
        let has_impls =
            CStore::from_tcx(tcx).get_crate_data(cnum).root.incoherent_impls.num_elems != 0;
        has_impls.then(|| tcx.external_metadata_input_hash(cnum))
    };
}

impl CStore {
    /// Whether a consumer of this crate can be reused after a private source edit.
    pub fn has_public_api_hash(&self, cnum: CrateNum) -> bool {
        self.get_crate_data(cnum).root.public_api_hash_opt_enabled
    }

    /// Whether any imported crate admits downstream reuse by its public hash.
    pub fn has_public_api_hash_dependencies(&self) -> bool {
        self.iter_crate_data().any(|(_, data)| data.root.public_api_hash_opt_enabled)
    }

    pub fn ctor_untracked(&self, tcx: TyCtxt<'_>, def: DefId) -> Option<(CtorKind, DefId)> {
        self.get_crate_data(def.krate).get_ctor(tcx, def.index)
    }

    pub fn load_macro_untracked(&self, tcx: TyCtxt<'_>, id: DefId) -> LoadedMacro {
        let sess = tcx.sess;
        let _prof_timer = sess.prof.generic_activity("metadata_load_macro");

        let cdata = self.get_crate_data(id.krate);
        if cdata.root.is_proc_macro_crate() {
            LoadedMacro::ProcMacro(cdata.load_proc_macro(tcx, id.index))
        } else {
            LoadedMacro::MacroDef {
                def: cdata.get_macro(tcx, id.index),
                ident: cdata.item_ident(tcx, id.index),
                attrs: cdata.get_item_attrs(tcx, id.index).collect(),
                span: cdata.get_span(tcx, id.index),
                edition: cdata.root.edition,
            }
        }
    }

    pub fn def_span_untracked(&self, tcx: TyCtxt<'_>, def_id: DefId) -> Span {
        self.get_crate_data(def_id.krate).get_span(tcx, def_id.index)
    }

    pub fn def_kind_untracked(&self, def: DefId) -> DefKind {
        self.get_crate_data(def.krate).def_kind(def.index)
    }

    pub fn expn_that_defined_untracked(&self, tcx: TyCtxt<'_>, def_id: DefId) -> ExpnId {
        self.get_crate_data(def_id.krate).get_expn_that_defined(tcx, def_id.index)
    }

    /// Stream the same bindings as the arena-allocated `module_children`
    /// query. Only for name resolution, which runs every session.
    pub fn module_children_untracked(
        &self,
        tcx: TyCtxt<'_>,
        def_id: DefId,
    ) -> impl Iterator<Item = ModChild> {
        tcx.dep_graph.assert_eval_always();
        self.get_crate_data(def_id.krate).get_module_children(tcx, def_id.index)
    }

    /// Bindings omitted from the public API hash, for failed path lookups.
    pub fn private_module_children_untracked(
        &self,
        tcx: TyCtxt<'_>,
        def_id: DefId,
    ) -> impl Iterator<Item = ModChild> {
        use rustc_middle::middle::resolve::Reexport;

        use crate::rmeta::PrivateChild;

        gen move {
            let cdata = self.get_crate_data(def_id.krate);
            let children = cdata.root.tables.private_module_children.get(cdata, def_id.index);
            for child in children.decode((cdata, tcx)) {
                match child {
                    PrivateChild::Item(index) => yield cdata.get_mod_child(tcx, index),
                    PrivateChild::Import(child) => yield child,
                    PrivateChild::Glob { source, import, vis, members } => {
                        let data = self.get_crate_data(source.krate);
                        for (i, mut child) in
                            data.get_module_children(tcx, source.index).enumerate()
                        {
                            if members.contains(i) {
                                child.reexport_chain.insert(0, Reexport::Glob(import));
                                child.vis = vis;
                                yield child;
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn ambig_module_children_untracked(
        &self,
        tcx: TyCtxt<'_>,
        def_id: DefId,
    ) -> impl Iterator<Item = AmbigModChild> {
        self.get_crate_data(def_id.krate).get_ambig_module_children(tcx, def_id.index)
    }

    /// Only public-facing way to traverse all the definitions in a non-local crate.
    /// Critically useful for this third-party project: <https://github.com/hacspec/hacspec>.
    /// See <https://github.com/rust-lang/rust/pull/85889> for context.
    pub fn num_def_ids_untracked(&self, cnum: CrateNum) -> usize {
        self.get_crate_data(cnum).num_def_ids()
    }

    pub fn get_proc_macro_quoted_span_untracked(
        &self,
        tcx: TyCtxt<'_>,
        cnum: CrateNum,
        id: usize,
    ) -> Span {
        self.get_crate_data(cnum).get_proc_macro_quoted_span(tcx, id)
    }

    pub fn set_used_recursively(&mut self, cnum: CrateNum) {
        if !self.get_crate_data(cnum).used {
            self.mark_used(cnum);
        }
    }

    fn mark_used(&mut self, cnum: CrateNum) {
        let cdata = self.get_crate_data_mut(cnum);
        cdata.used = true;
        let cnum_map = mem::take(&mut cdata.cnum_map);
        for &dep_cnum in cnum_map.iter() {
            if !self.get_crate_data(dep_cnum).used {
                self.mark_used(dep_cnum);
            }
        }
        self.get_crate_data_mut(cnum).cnum_map = cnum_map;
    }

    /// Track how an extern crate has been loaded. Called after resolving an import in the local crate.
    ///
    /// * the `name` is for [`Self::set_resolved_extern_crate_name`] saving `--extern name=`
    /// * `extern_crate` is for diagnostics
    pub(crate) fn update_extern_crate(
        &mut self,
        cnum: CrateNum,
        name: Symbol,
        extern_crate: ExternCrate,
    ) {
        debug_assert_eq!(
            extern_crate.dependency_of, LOCAL_CRATE,
            "this function should not be called on transitive dependencies"
        );
        self.set_resolved_extern_crate_name(name, cnum);
        if self.get_crate_data_mut(cnum).update_extern_crate_diagnostics(extern_crate) {
            self.propagate_extern_crate_diagnostics(cnum, extern_crate);
        }
    }

    /// Propagate a better diagnostic location to dependencies in discovery order.
    fn propagate_extern_crate_diagnostics(&mut self, cnum: CrateNum, extern_crate: ExternCrate) {
        let inherited = ExternCrate { dependency_of: cnum, ..extern_crate };
        let cnum_map = mem::take(&mut self.get_crate_data_mut(cnum).cnum_map);
        for &dep_cnum in cnum_map.iter() {
            // The same crate can occur in many transitive lists. Only
            // recurse through a crate if its preferred location changed.
            if self.get_crate_data_mut(dep_cnum).update_extern_crate_diagnostics(inherited) {
                self.propagate_extern_crate_diagnostics(dep_cnum, inherited);
            }
        }
        self.get_crate_data_mut(cnum).cnum_map = cnum_map;
    }
}

impl CrateStore for CStore {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn untracked_as_any(&mut self) -> &mut dyn Any {
        self
    }

    fn crate_name(&self, cnum: CrateNum) -> Symbol {
        self.get_crate_data(cnum).root.header.name
    }

    fn stable_crate_id(&self, cnum: CrateNum) -> StableCrateId {
        self.get_crate_data(cnum).root.stable_crate_id
    }

    /// Returns the `DefKey` for a given `DefId`. This indicates the
    /// parent `DefId` as well as some idea of what kind of data the
    /// `DefId` refers to.
    fn def_key(&self, def: DefId) -> DefKey {
        self.get_crate_data(def.krate).def_key(def.index)
    }

    fn def_path(&self, def: DefId) -> DefPath {
        self.get_crate_data(def.krate).def_path(def.index)
    }

    fn def_path_hash(&self, def: DefId) -> DefPathHash {
        self.get_crate_data(def.krate).def_path_hash(def.index)
    }
}

fn provide_cstore_hooks(providers: &mut Providers) {
    providers.hooks.indexed_generic_export_untracked = |tcx, cnum, ordinal| {
        CStore::from_tcx(tcx).get_crate_data(cnum).indexed_generic_export(tcx, ordinal)
    };
    providers.hooks.append_external_incoherent_impls = |tcx, cnum, simp, impls| {
        if tcx.dep_graph.is_fully_enabled() && tcx.external_incoherent_impls_input(cnum).is_none() {
            return;
        }
        let cstore = CStore::from_tcx(tcx);
        let cdata = cstore.get_crate_data(cnum);
        let by_receiver = cdata.incoherent_impls.get_or_init(|| {
            cdata
                .root
                .incoherent_impls
                .decode((cdata, tcx))
                .map(|group| (group.self_ty.decode((cdata, tcx)), group.impls))
                .collect()
        });
        if let Some(indices) = by_receiver.get(&simp) {
            impls.extend(indices.decode((cdata, tcx)).map(|index| cdata.local_def_id(index)));
        }
    };
    providers.hooks.for_each_trait_impl_supplier_untracked = |tcx, trait_hash, receiver, visit| {
        let store = CStore::from_tcx(tcx);
        let directory = store.trait_impls.get_or_init(|| super::TraitImplDirectory::new(&store));
        let owner =
            receiver.and_then(|r| r.by_index).and_then(|ty| ty.def()).map(|(krate, _)| krate);
        directory.visit(trait_hash, owner, |post| {
            let data = store.get_crate_data(post.supplier);
            let result =
                data.trait_impls_for_lookup(tcx, &data.trait_impls[post.group as usize], receiver);
            if !matches!(result, UpstreamTraitImpls::Absent) {
                visit(post.supplier, result);
            }
        });
    };
    providers.hooks.def_path_hash_to_def_id_extern = |tcx, hash, stable_crate_id| {
        // If this is a DefPathHash from an upstream crate, let the CrateStore map
        // it to a DefId.
        let cstore = CStore::from_tcx(tcx);
        let cnum = *tcx.untracked().stable_crate_ids.read().get(&stable_crate_id)?;
        if cnum == LOCAL_CRATE {
            return None;
        }
        let def_index = cstore.get_crate_data(cnum).def_path_hash_to_def_index(hash)?;
        Some(DefId { krate: cnum, index: def_index })
    };

    providers.hooks.expn_hash_to_expn_id = |tcx, cnum, index_guess, hash| {
        let cstore = CStore::from_tcx(tcx);
        cstore.get_crate_data(cnum).expn_hash_to_expn_id(tcx, index_guess, hash)
    };
    providers.hooks.import_source_files = |tcx, cnum| {
        let cstore = CStore::from_tcx(tcx);
        let cdata = cstore.get_crate_data(cnum);
        for file_index in 0..cdata.root.source_map.size() {
            cdata.imported_source_file(tcx, file_index as u32);
        }
    };
}

fn will_have_link_step(tcx: TyCtxt<'_>) -> bool {
    if !tcx.codegen_output_mode(()).1 {
        return false;
    }
    tcx.crate_types().iter().any(|ct| {
        matches!(
            ct,
            CrateType::Executable
                | CrateType::Dylib
                | CrateType::Sdylib
                | CrateType::Cdylib
                | CrateType::StaticLib
                | CrateType::ProcMacro
        )
    })
}
