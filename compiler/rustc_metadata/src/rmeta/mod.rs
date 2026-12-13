use std::marker::PhantomData;
use std::mem::size_of;
use std::num::NonZero;

use decoder::LazyDecoder;
pub(crate) use decoder::{
    CrateMetadata, CrateNumMap, MetadataBlob, TargetModifiers, TraitImplDirectory,
};
use def_path_hash_map::DefPathHashMapRef;
use encoder::EncodeContext;
pub(crate) use encoder::early::prepare as prepare_early_metadata;
pub use encoder::{EncodedMetadata, encode_metadata, rendered_const};
pub(crate) use parameterized::ParameterizedOverTcx;
use rustc_abi::{FieldIdx, ReprOptions, VariantIdx};
use rustc_ast as ast;
use rustc_attr_ir::lang_items::LangItem;
use rustc_attr_ir::{Stability, StrippedCfgItem};
use rustc_crate_store::{CrateDepKind, ForeignModule, LinkagePreference, NativeLib};
use rustc_data_structures::fingerprint::Fingerprint;
use rustc_data_structures::fx::FxHashMap;
use rustc_data_structures::svh::Svh;
use rustc_hashes::Hash64;
use rustc_hir as hir;
use rustc_hir::PreciseCapturingArgKind;
use rustc_hir::def::{CtorKind, DefKind, MacroKinds};
use rustc_hir::def_id::{CrateNum, DefId, DefIdMap, DefIndex, DefPathHash, StableCrateId};
use rustc_hir::definitions::DefKey;
use rustc_index::IndexVec;
use rustc_index::bit_set::DenseBitSet;
use rustc_macros::{
    BlobDecodable, Decodable, Encodable, LazyDecodable, MetadataEncodable, TyDecodable, TyEncodable,
};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs;
use rustc_middle::middle::debugger_visualizer::DebuggerVisualizerFile;
use rustc_middle::middle::deduced_param_attrs::DeducedParamAttrs;
use rustc_middle::middle::exported_symbols::{ExportedSymbol, SymbolExportInfo};
use rustc_middle::middle::lib_features::FeatureStability;
use rustc_middle::middle::resolve::{AmbigModChild, DocLinkResMap, ModChild};
use rustc_middle::middle::resolve_bound_vars::ObjectLifetimeDefault;
use rustc_middle::mir;
use rustc_middle::mir::ConstValue;
use rustc_middle::ty::fast_reject::SimplifiedType;
use rustc_middle::ty::{self, Ty, TyCtxt};
use rustc_middle::util::Providers;
use rustc_session::config::mitigation_coverage::DeniedPartialMitigation;
use rustc_session::config::{SymbolManglingVersion, TargetModifier};
use rustc_span::edition::Edition;
use rustc_span::hygiene::{ExpnIndex, MacroKind, SyntaxContextKey};
use rustc_span::{self, ExpnData, ExpnHash, ExpnId, Ident, Span, Symbol};
use rustc_target::spec::{PanicStrategy, TargetTuple};
use table::TableBuilder;

use crate::eii::EiiMapEncodedKeyValue;
use crate::rmeta::encoder::MetadataEncoder;
use crate::rmeta::encoder::public_api_hasher::{
    GraphHashed, PublicHashes, RDRHashAll, RDRHashDocLinks, RDRHashNone,
};

mod decoder;
mod def_path_hash_map;
mod encoder;
mod parameterized;
mod table;

/// Older SDK source maps predate physical caller paths and use the same scope byte.
const COMPATIBLE_SYSROOT_EPOCHS: [u32; 4] = [3, 4, 5, 6];
// Epoch 6 includes implicit roots in dependency global hashes.
// Epoch 7 adds optional check-only item hashes alongside exact hashes.
const OHM_METADATA_EPOCH: u32 = 7;

pub(crate) fn rustc_version(cfg_version: &'static str) -> String {
    format!("rustc {cfg_version} (Ohm metadata {OHM_METADATA_EPOCH})")
}

/// Metadata encoding version.
/// N.B., increment this if you change the format of metadata such that
/// the rustc version can't be found to compare with `rustc_version()`.
const METADATA_VERSION: u8 = 12;

/// Metadata header which includes `METADATA_VERSION`.
///
/// This header is followed by the `CrateRoot` and `CrateRootUnhashed` positions
/// which represent the hashed and unhashed metadata contents respectively, the
/// private and public crate hashes, and the rustc version string. See the offset constants
/// below for the exact layout.
pub const METADATA_HEADER: &[u8] = &[b'r', b'u', b's', b't', 0, 0, 0, METADATA_VERSION];

/// Fixed-size fields encoded immediately after `METADATA_HEADER`, in order:
/// `CrateRoot` position (u64), `CrateRootUnhashed` position (u64), private and public crate hashes
/// (each a `Fingerprint`/SVH), then the variable-length rustc version string.
const ROOT_POS_OFFSET: usize = METADATA_HEADER.len();
const ROOT_POS_LEN: usize = size_of::<u64>();
const UNHASHED_POS_OFFSET: usize = ROOT_POS_OFFSET + ROOT_POS_LEN;
const UNHASHED_POS_LEN: usize = size_of::<u64>();
const CRATE_HASH_OFFSET: usize = UNHASHED_POS_OFFSET + UNHASHED_POS_LEN;
const CRATE_HASH_LEN: usize = size_of::<Fingerprint>();
const PUBLIC_CRATE_HASH_OFFSET: usize = CRATE_HASH_OFFSET + CRATE_HASH_LEN;
const VERSION_OFFSET: usize = PUBLIC_CRATE_HASH_OFFSET + CRATE_HASH_LEN;

/// A value of type T referred to by its absolute position
/// in the metadata, and which can be decoded lazily.
///
/// Metadata is effective a tree, encoded in post-order,
/// and with the root's position written next to the header.
/// That means every single `LazyValue` points to some previous
/// location in the metadata and is part of a larger node.
///
/// The first `LazyValue` in a node is encoded as the backwards
/// distance from the position where the containing node
/// starts and where the `LazyValue` points to, while the rest
/// use the forward distance from the previous `LazyValue`.
/// Distances start at 1, as 0-byte nodes are invalid.
/// Also invalid are nodes being referred in a different
/// order than they were encoded in.
#[must_use]
struct LazyValue<T> {
    position: NonZero<usize>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> LazyValue<T> {
    fn from_position(position: NonZero<usize>) -> LazyValue<T> {
        LazyValue { position, _marker: PhantomData }
    }
}

/// A list of lazily-decoded values.
///
/// Unlike `LazyValue<Vec<T>>`, the length is encoded next to the
/// position, not at the position, which means that the length
/// doesn't need to be known before encoding all the elements.
///
/// If the length is 0, no position is encoded, but otherwise,
/// the encoding is that of `LazyArray`, with the distinction that
/// the minimal distance the length of the sequence, i.e.
/// it's assumed there's no 0-byte element in the sequence.
struct LazyArray<T> {
    position: NonZero<usize>,
    num_elems: usize,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Default for LazyArray<T> {
    fn default() -> LazyArray<T> {
        LazyArray::from_position_and_num_elems(NonZero::new(1).unwrap(), 0)
    }
}

impl<T> LazyArray<T> {
    fn from_position_and_num_elems(position: NonZero<usize>, num_elems: usize) -> LazyArray<T> {
        LazyArray { position, num_elems, _marker: PhantomData }
    }
}

/// A list of lazily-decoded values, with the added capability of random access.
///
/// Random-access table (i.e. offering constant-time `get`/`set`), similar to
/// `LazyArray<T>`, but without requiring encoding or decoding all the values
/// eagerly and in-order.
struct LazyTable<I, T> {
    position: NonZero<usize>,
    /// The encoded size of the elements of a table is selected at runtime to drop
    /// trailing zeroes. This is the number of bytes used for each table element.
    /// Bit 7 selects a sparse bitmap index followed by the nonzero elements.
    width: usize,
    /// How many elements are in the table.
    len: usize,
    _marker: PhantomData<fn(I) -> T>,
}

impl<I, T> LazyTable<I, T> {
    fn from_position_and_encoded_size(
        position: NonZero<usize>,
        width: usize,
        len: usize,
    ) -> LazyTable<I, T>
    where
        T: table::FixedSizeEncoding,
    {
        let table = LazyTable { position, width, len, _marker: PhantomData };
        assert!(table.checked_layout().is_some(), "invalid metadata table layout");
        table
    }
}

impl<T> Copy for LazyValue<T> {}
impl<T> Clone for LazyValue<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for LazyArray<T> {}
impl<T> Clone for LazyArray<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I, T> Copy for LazyTable<I, T> {}
impl<I, T> Clone for LazyTable<I, T> {
    fn clone(&self) -> Self {
        *self
    }
}

/// Encoding / decoding state for `Lazy`s (`LazyValue`, `LazyArray`, and `LazyTable`).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum LazyState {
    /// Outside of a metadata node.
    NoNode,

    /// Inside a metadata node, and before any `Lazy`s.
    /// The position is that of the node itself.
    NodeStart(NonZero<usize>),

    /// Inside a metadata node, with a previous `Lazy`s.
    /// The position is where that previous `Lazy` would start.
    Previous(NonZero<usize>),
}

type SyntaxContextTable = LazyTable<u32, Option<LazyValue<SyntaxContextKey>>>;
type ExpnDataTable = LazyTable<ExpnIndex, Option<LazyValue<ExpnData>>>;
type ExpnHashTable = LazyTable<ExpnIndex, Option<LazyValue<ExpnHash>>>;

#[derive(MetadataEncodable, LazyDecodable)]
pub(crate) struct ProcMacroData {
    proc_macro_decls_static: DefIndex,
    stability: Option<Stability>,
    macros: LazyArray<(DefIndex, LazyValue<ProcMacroKind>)>,
}

#[derive(MetadataEncodable, LazyDecodable)]
pub enum ProcMacroKind {
    CustomDerive { trait_name: String, attributes: Vec<String> },
    Attr { name: String },
    Bang { name: String },
}

/// Serialized crate metadata.
///
/// This contains just enough information to determine if we should load the `CrateRoot` or not.
/// Prefer [`CrateRoot`] whenever possible to avoid ICEs when using `omit-git-hash` locally.
/// See #76720 for more details.
///
/// If you do modify this struct, also bump the [`METADATA_VERSION`] constant.
#[derive(MetadataEncodable, BlobDecodable)]
pub(crate) struct CrateHeader {
    pub(crate) triple: TargetTuple,
    pub(crate) name: Symbol,
    /// Whether this is the header for a proc-macro crate.
    ///
    /// This is separate from [`ProcMacroData`] to avoid having to update [`METADATA_VERSION`] every
    /// time ProcMacroData changes.
    pub(crate) is_proc_macro_crate: bool,
    /// Whether this crate metadata section is just a stub.
    /// Stubs do not contain the full metadata (it will be typically stored
    /// in a separate rmeta file).
    ///
    /// This is used inside rlibs and dylibs when using `-Zembed-metadata=no`.
    pub(crate) is_stub: bool,
}

/// Serialized `.rmeta` data for a crate.
///
/// When compiling a proc-macro crate, we encode many of
/// the `LazyArray<T>` fields as `Lazy::empty()`. This serves two purposes:
///
/// 1. We avoid performing unnecessary work. Proc-macro crates can only
/// export proc-macros functions, which are compiled into a shared library.
/// As a result, a large amount of the information we normally store
/// (e.g. optimized MIR) is unneeded by downstream crates.
/// 2. We avoid serializing invalid `CrateNum`s. When we deserialize
/// a proc-macro crate, we don't load any of its dependencies (since we
/// just need to invoke a native function from the shared library).
/// This means that any foreign `CrateNum`s that we serialize cannot be
/// deserialized, since we will not know how to map them into the current
/// compilation session. If we were to serialize a proc-macro crate like
/// a normal crate, much of what we serialized would be unusable in addition
/// to being unused.
#[derive(MetadataEncodable, LazyDecodable)]
pub(crate) struct CrateRoot {
    /// A header used to detect if this is the right crate to load.
    header: CrateHeader,

    stable_crate_id: StableCrateId,
    required_panic_strategy: Option<PanicStrategy>,
    panic_in_drop_strategy: PanicStrategy,
    edition: Edition,
    has_global_allocator: bool,
    has_alloc_error_handler: bool,
    has_panic_handler: bool,
    has_default_lib_allocator: bool,
    externally_implementable_items: LazyArray<EiiMapEncodedKeyValue>,

    crate_deps: LazyArray<CrateDep>,
    dylib_dependency_formats: LazyArray<Option<LinkagePreference>>,
    lib_features: LazyArray<(Symbol, FeatureStability)>,
    stability_implications: LazyArray<(Symbol, Symbol)>,
    lang_items: LazyArray<(DefIndex, LangItem)>,
    lang_items_missing: LazyArray<LangItem>,
    stripped_cfg_items: LazyArray<StrippedCfgItem<DefIndex>>,
    diagnostic_items: LazyArray<(Symbol, DefIndex)>,
    canonical_symbols: LazyArray<(Symbol, DefIndex)>,
    fake_doc_items: LazyArray<DefIndex>,
    native_libraries: LazyArray<NativeLib>,
    foreign_modules: LazyArray<ForeignModule>,
    traits: LazyArray<DefIndex>,
    impls: EncodedTraitImpls,
    incoherent_impls: LazyArray<IncoherentImpls>,
    interpret_alloc_index: LazyArray<u64>,
    proc_macro_data: Option<ProcMacroData>,

    debugger_visualizers: LazyArray<DebuggerVisualizerFile>,

    exportable_items: LazyArray<DefIndex>,
    stable_order_of_exportable_impls: LazyArray<(DefIndex, usize)>,
    exported_non_generic_symbols: LazyArray<(ExportedSymbol<'static>, SymbolExportInfo)>,
    exported_generic_symbols: LazyArray<(ExportedSymbol<'static>, SymbolExportInfo)>,
    has_generic_symbols_for_c_linker: bool,

    tables: LazyTables,

    syntax_contexts: SyntaxContextTable,
    expn_data: ExpnDataTable,
    expn_hashes: ExpnHashTable,

    def_path_hash_map: LazyValue<DefPathHashMapRef<'static>>,

    source_map: LazyTable<u32, Option<LazyValue<rustc_span::SourceFile>>>,
    target_modifiers: LazyArray<TargetModifier>,
    denied_partial_mitigations: LazyArray<DeniedPartialMitigation>,

    compiler_builtins: bool,
    needs_allocator: bool,
    needs_panic_runtime: bool,
    no_builtins: bool,
    panic_runtime: bool,
    profiler_runtime: bool,
    symbol_mangling_version: SymbolManglingVersion,

    specialization_enabled_in: bool,
    public_api_hash_opt_enabled: bool,
    rdr_hashes: PublicHashes,
}

/// The full and public crate hashes stored in the metadata header.
///
/// Both fields equal the legacy `crate_hash` when `-Zpublic-api-hash` is disabled.
#[derive(MetadataEncodable, BlobDecodable, Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) struct CrateHashes {
    /// Hash of the crate contents, including private items. For proc macros this includes the
    /// private hashes of all dependencies. When `public-api-hash` is enabled, for other crate
    /// types than proc macro, it only includes the public hash of dependencies. This is only
    /// readable by queries in downstream dependencies if the crate querying is a proc macro.
    pub(crate) private_hash: Svh,
    /// Hash of downstream-observable reachable metadata plus graph-independent global metadata.
    /// This is the same as `private_hash` if the `public-api-hash` option is disabled.
    ///
    /// The public hash contains `StableCrateId`, so two crates in the dependency graph should not
    /// have the same public hash just because they have the same "public API". This is asserted
    /// while loading: if two crates have the same public hash but different private hashes, the
    /// resolver reports that there are multiple candidates available for a crate and compilation
    /// aborts.
    pub(crate) public_hash: Svh,
}

const GENERIC_EXPORT_INDEX: &[u8] = b"ohm-exports-1";
const INCREMENTAL_PATHS: &[u8] = b"ohm-paths-1";

/// A separate struct for extra metadata that must be encoded *after*
/// the main crate hash is finalized.
#[derive(MetadataEncodable, LazyDecodable)]
pub(crate) struct CrateRootUnhashed {
    pub(crate) extra_filename: String,

    /// The `-C extra-filename` of each dependency, indexed by the `CrateNum` they had in *this*
    /// crate's encoding. The `LOCAL_CRATE` slot is unused filler so that dependency `CrateNum`s
    /// can index this directly; this crate's own value is `extra_filename` above.
    pub(crate) dep_extra_filenames: DepExtraFilenames,
}

/// The loader consumes suffixes in crate-number order during registration.
/// Keep the bytes together and release the entire table after resolving the dependencies.
pub(crate) struct DepExtraFilenames {
    offsets: Vec<usize>,
    bytes: String,
}

impl DepExtraFilenames {
    fn new(len: usize) -> Self {
        let mut offsets = Vec::with_capacity(len + 1);
        offsets.push(0);
        Self { offsets, bytes: String::new() }
    }

    fn push(&mut self, suffix: &str) {
        if self.bytes.is_empty() && !suffix.is_empty() {
            // Cargo usually gives every dependency a suffix of the same length.
            self.bytes.reserve(suffix.len().min(17) * self.offsets.capacity());
        }
        self.bytes.push_str(suffix);
        self.offsets.push(self.bytes.len());
    }

    pub(crate) fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &str> {
        self.offsets.windows(2).map(|pair| &self.bytes[pair[0]..pair[1]])
    }
}

// Preserve the encoding of IndexVec<CrateNum, String>.
impl<E: rustc_serialize::Encoder> rustc_serialize::Encodable<E> for DepExtraFilenames {
    fn encode(&self, e: &mut E) {
        e.emit_usize(self.len());
        for suffix in self.iter() {
            e.emit_str(suffix);
        }
    }
}

impl<D: rustc_serialize::Decoder> rustc_serialize::Decodable<D> for DepExtraFilenames {
    fn decode(d: &mut D) -> Self {
        let len = d.read_usize();
        let mut table = Self::new(len);
        for _ in 0..len {
            table.push(d.read_str());
        }
        table
    }
}

/// On-disk representation of `DefId`.
/// This creates a type-safe way to enforce that we remap the CrateNum between the on-disk
/// representation and the compilation session.
///
/// `index` stores a raw [`DefIndex`] in legacy metadata and the crate-local half of a
/// `DefPathHash` when public API hashing is enabled. Decoding selects the representation using
/// `CrateRoot::public_api_hash_opt_enabled`.
#[derive(Copy, Clone)]
pub(crate) struct RawDefId {
    krate: u32,
    index: u64,
}

impl RawDefId {
    /// This exists so that `provide_one!` is happy
    fn decode(self, meta: (&CrateMetadata, TyCtxt<'_>)) -> DefId {
        let (cdata, tcx) = meta;
        let krate = CrateNum::from_u32(self.krate);
        let krate = cdata.map_encoded_cnum_to_current(krate);

        let index = if cdata.root.public_api_hash_opt_enabled {
            let hash = Hash64::new(self.index);
            cdata.hash_to_def_index(krate, hash, tcx)
        } else {
            DefIndex::from_u32(self.index.try_into().unwrap())
        };
        DefId { krate, index }
    }
}

/// A binding available only when reporting a privacy error.
#[derive(TyEncodable, TyDecodable)]
enum PrivateChild<Binding = ModChild> {
    Item(DefIndex),
    Import(Binding),
    // A glob may bring in thousands of names (e.g. core::arch::x86_64).
    // Refer to the selected entries in the source module's hashed child list.
    Glob {
        import: DefId,
        source: DefId,
        vis: ty::Visibility<rustc_span::def_id::ModId>,
        members: DenseBitSet<usize>,
    },
}

/// A dependency record, as stored in the hashed [`CrateRoot`].
///
/// Note the absence of the dependency's `-C extra-filename`: it lives in
/// [`CrateRootUnhashed::dep_extra_filenames`] instead, deliberately outside the hash.
#[derive(Encodable, BlobDecodable, PartialEq)]
pub(crate) struct CrateDep {
    pub name: Symbol,
    /// The dependency hash required by the writer's DefId encoding: public for RDR, full for raw indices.
    pub hash: Svh,
    pub host_hash: Option<Svh>,
    pub kind: CrateDepKind,
    pub is_private: bool,
}

#[derive(MetadataEncodable, LazyDecodable, Default)]
struct TraitImpls<DefIndexRepr> {
    trait_id: (u32, DefIndexRepr),
    impls: LazyArray<(DefIndex, Option<SimplifiedType>)>,
}

// Every nominal receiver in this group names a definition in the producing crate.
const LOCAL_NOMINAL_RECEIVERS: u32 = 1 << 31;

#[derive(MetadataEncodable, LazyDecodable)]
struct TraitImplsWithReceiverKinds {
    group: TraitImpls<Hash64>,
    receiver_kinds: u32,
}

#[derive(MetadataEncodable, LazyDecodable)]
enum EncodedTraitImpls {
    DefIndex(LazyArray<TraitImpls<DefIndex>>),
    DefPathHash(LazyArray<TraitImpls<Hash64>>),
    ReceiverShapes { groups: LazyArray<TraitImplsWithReceiverKinds>, fingerprint: Fingerprint },
}

#[derive(MetadataEncodable, LazyDecodable)]
pub(crate) struct IncoherentImpls {
    self_ty: LazyValue<SimplifiedType>,
    impls: LazyArray<DefIndex>,
}

/// Define `LazyTables` and `TableBuilders` at the same time.
macro_rules! define_tables {
    (
        - defaulted: $($name1:ident: Table<$HASH1:ident, $IDX1:ty, $T1:ty>,)+
        - optional: $($name2:ident: Table<$HASH2:ident, $IDX2:ty, $T2:ty>,)+
    ) => {
        #[derive(MetadataEncodable, LazyDecodable)]
        pub(crate) struct LazyTables {
            $($name1: LazyTable<$IDX1, $T1>,)+
            $($name2: LazyTable<$IDX2, Option<$T2>>,)+
        }

        #[derive(Default)]
        struct TableBuilders {
            $($name1: TableBuilder<$HASH1<$IDX1>, $IDX1, $T1>,)+
            $($name2: TableBuilder<$HASH2<$IDX2>, $IDX2, Option<$T2>>,)+
        }

        impl TableBuilders {
            fn encode<'tcx, M: MetadataEncoder<'tcx>>(
                &self,
                buf: &mut EncodeContext<'_, 'tcx, M>,
            ) -> GraphHashed<LazyTables>
            {
                let tables = LazyTables {
                    $($name1: self.$name1.encode(buf).0,)+
                    $($name2: self.$name2.encode(buf).0,)+
                };
                GraphHashed(tables)
            }
        }
    }
}

// When adding a new field, use `RDRHashAll` as the hasher and include a `// FIXME do we need to
// hash this comment?` to note that it wasn't reviewed for public API hashing. The docs of
// `HashableCrateRoot` contain more information about public API hashing.
define_tables! {
- defaulted:
    intrinsic: Table<RDRHashAll, DefIndex, Option<LazyValue<ty::IntrinsicDef>>>,
    is_macro_rules: Table<RDRHashAll, DefIndex, bool>,
    type_alias_is_checked: Table<RDRHashAll, DefIndex, bool>,
    attr_flags: Table<RDRHashAll, DefIndex, AttrFlags>,
    // The u64 is the crate-local part of the DefPathHash. All hashes in this crate have the same
    // StableCrateId, so we omit encoding those into the table.
    //
    // Note also that this table is fully populated (no gaps) as every DefIndex should have a
    // corresponding DefPathHash.
    def_path_hashes: Table<RDRHashNone, DefIndex, u64>,
    explicit_item_bounds: Table<RDRHashAll, DefIndex, LazyArray<(ty::Clause<'static>, Span)>>,
    explicit_item_self_bounds: Table<RDRHashAll, DefIndex, LazyArray<(ty::Clause<'static>, Span)>>,
    inferred_outlives_of: Table<RDRHashAll, DefIndex, LazyArray<(ty::Clause<'static>, Span)>>,
    explicit_super_clauses_of: Table<RDRHashAll, DefIndex, LazyArray<(ty::Clause<'static>, Span)>>,
    explicit_implied_clauses_of: Table<RDRHashAll, DefIndex, LazyArray<(ty::Clause<'static>, Span)>>,
    explicit_implied_const_bounds: Table<RDRHashAll, DefIndex, LazyArray<(ty::PolyTraitRef<'static>, Span)>>,
    inherent_impls: Table<RDRHashAll, DefIndex, LazyArray<DefIndex>>,
    opt_rpitit_info: Table<RDRHashAll, DefIndex, Option<LazyValue<ty::ImplTraitInTraitData>>>,
    // Reexported names are not associated with individual `DefId`s,
    // e.g. a glob import can introduce a lot of names, all with the same `DefId`.
    // That's why the encoded list needs to contain `ModChild` structures describing all the names
    // individually instead of `DefId`s.
    module_children_reexports: Table<RDRHashAll, DefIndex, LazyArray<ModChild>>,
    private_module_children: Table<RDRHashNone, DefIndex, LazyArray<PrivateChild>>,
    ambig_module_children: Table<RDRHashAll, DefIndex, LazyArray<AmbigModChild>>,
    cross_crate_inlinable: Table<RDRHashAll, DefIndex, bool>,
    asyncness: Table<RDRHashAll, DefIndex, ty::Asyncness>,
    constness: Table<RDRHashAll, DefIndex, hir::Constness>,
    safety: Table<RDRHashAll, DefIndex, hir::Safety>,
    defaultness: Table<RDRHashAll, DefIndex, hir::Defaultness>,
    // New upstream metadata participates conservatively in public API hashing.
    impl_is_fully_generic_for_reflection: Table<RDRHashAll, DefIndex, bool>,
    is_exportable: Table<RDRHashAll, DefIndex, bool>,
    is_reachable_non_generic: Table<RDRHashAll, DefIndex, bool>,
    is_reachable_non_generic_with_export_level_c: Table<RDRHashAll, DefIndex, bool>,

- optional:
    attributes: Table<RDRHashAll, DefIndex, LazyArray<rustc_attr_ir::Attribute>>,
    // For non-reexported names in a module every name is associated with a separate `DefId`,
    // so we can take their names, visibilities etc from other encoded tables.
    module_children_non_reexports: Table<RDRHashAll, DefIndex, LazyArray<DefIndex>>,
    associated_item_or_field_def_ids: Table<RDRHashAll, DefIndex, LazyArray<DefIndex>>,
    def_kind: Table<RDRHashAll, DefIndex, DefKind>,
    visibility: Table<RDRHashAll, DefIndex, LazyValue<ty::Visibility<DefIndex>>>,
    def_span: Table<RDRHashNone, DefIndex, LazyValue<Span>>,
    // The downstream module_children query reconstructs and hashes each non-reexported Ident
    // from this span, even when compiling metadata without codegen.
    def_ident_span: Table<RDRHashAll, DefIndex, LazyValue<Span>>,
    lookup_stability: Table<RDRHashAll, DefIndex, LazyValue<Stability>>,
    lookup_const_stability: Table<RDRHashAll, DefIndex, LazyValue<rustc_attr_ir::ConstStability>>,
    lookup_default_body_stability: Table<RDRHashAll, DefIndex, LazyValue<rustc_attr_ir::DefaultBodyStability>>,
    lookup_deprecation_entry: Table<RDRHashAll, DefIndex, LazyValue<rustc_attr_ir::Deprecation>>,
    explicit_clauses_of: Table<RDRHashAll, DefIndex, LazyValue<ty::GenericClauses<'static>>>,
    generics_of: Table<RDRHashAll, DefIndex, LazyValue<ty::MetadataGenerics>>,
    type_of: Table<RDRHashAll, DefIndex, LazyValue<ty::EarlyBinder<'static, Ty<'static>>>>,
    variances_of: Table<RDRHashAll, DefIndex, LazyArray<ty::Variance>>,
    fn_sig: Table<RDRHashAll, DefIndex, LazyValue<ty::EarlyBinder<'static, ty::PolyFnSig<'static>>>>,
    codegen_fn_attrs: Table<RDRHashAll, DefIndex, LazyValue<CodegenFnAttrs>>,
    impl_trait_header: Table<RDRHashAll, DefIndex, LazyValue<ty::ImplTraitHeader<'static>>>,
    const_param_default: Table<RDRHashAll, DefIndex, LazyValue<ty::EarlyBinder<'static, rustc_middle::ty::Const<'static>>>>,
    object_lifetime_default: Table<RDRHashAll, DefIndex, LazyValue<ObjectLifetimeDefault>>,
    optimized_mir: Table<RDRHashAll, DefIndex, LazyValue<mir::Body<'static>>>,
    mir_for_ctfe: Table<RDRHashAll, DefIndex, LazyValue<mir::Body<'static>>>,
    trivial_const: Table<RDRHashAll, DefIndex, LazyValue<(ConstValue, Ty<'static>)>>,
    closure_saved_names_of_captured_variables: Table<RDRHashAll, DefIndex, LazyValue<IndexVec<FieldIdx, Symbol>>>,
    mir_coroutine_witnesses: Table<RDRHashAll, DefIndex, LazyValue<mir::CoroutineLayout<'static>>>,
    mir_coroutine_runtime_info: Table<RDRHashAll, DefIndex, LazyValue<mir::CoroutineRuntimeInfo<'static>>>,
    promoted_mir: Table<RDRHashAll, DefIndex, LazyValue<IndexVec<mir::Promoted, mir::Body<'static>>>>,
    thir_abstract_const: Table<RDRHashAll, DefIndex, LazyValue<ty::EarlyBinder<'static, ty::Const<'static>>>>,
    impl_parent: Table<RDRHashAll, DefIndex, RawDefId>,
    const_conditions: Table<RDRHashAll, DefIndex, LazyValue<ty::ConstConditions<'static>>>,
    // FIXME(eddyb) perhaps compute this on the fly if cheap enough?
    coerce_unsized_info: Table<RDRHashAll, DefIndex, LazyValue<ty::adjustment::CoerceUnsizedInfo>>,
    mir_const_qualif: Table<RDRHashAll, DefIndex, LazyValue<mir::ConstQualifs>>,
    rendered_const: Table<RDRHashAll, DefIndex, LazyValue<String>>,
    rendered_precise_capturing_args: Table<RDRHashAll, DefIndex, LazyArray<PreciseCapturingArgKind<Symbol, Symbol>>>,
    fn_arg_idents: Table<RDRHashAll, DefIndex, LazyArray<Option<Ident>>>,
    coroutine_kind: Table<RDRHashAll, DefIndex, hir::CoroutineKind>,
    coroutine_for_closure: Table<RDRHashAll, DefIndex, RawDefId>,
    adt_destructor: Table<RDRHashAll, DefIndex, LazyValue<ty::Destructor>>,
    adt_async_destructor: Table<RDRHashAll, DefIndex, LazyValue<ty::AsyncDestructor>>,
    coroutine_by_move_body_def_id: Table<RDRHashAll, DefIndex, RawDefId>,
    eval_static_initializer: Table<RDRHashAll, DefIndex, LazyValue<mir::interpret::ConstAllocation<'static>>>,
    trait_def: Table<RDRHashAll, DefIndex, LazyValue<ty::TraitDef>>,
    expn_that_defined: Table<RDRHashAll, DefIndex, LazyValue<ExpnId>>,
    default_fields: Table<RDRHashAll, DefIndex, LazyValue<DefId>>,
    params_in_repr: Table<RDRHashAll, DefIndex, LazyValue<DenseBitSet<u32>>>,
    repr_options: Table<RDRHashAll, DefIndex, LazyValue<ReprOptions>>,
    // `def_keys` and `def_path_hashes` represent a lazy version of a
    // `DefPathTable`. This allows us to avoid deserializing an entire
    // `DefPathTable` up front, since we may only ever use a few
    // definitions from any given crate.
    def_keys: Table<RDRHashNone, DefIndex, LazyValue<DefKey>>,
    proc_macro_quoted_spans: Table<RDRHashNone, usize, LazyValue<Span>>,
    variant_data: Table<RDRHashAll, DefIndex, LazyValue<VariantData>>,
    assoc_container: Table<RDRHashAll, DefIndex, LazyValue<ty::AssocContainer>>,
    macro_definition: Table<RDRHashAll, DefIndex, LazyValue<ast::DelimArgs>>,
    deduced_param_attrs: Table<RDRHashAll, DefIndex, LazyArray<DeducedParamAttrs>>,
    collect_return_position_impl_trait_in_trait_tys: Table<RDRHashAll, DefIndex, LazyValue<DefIdMap<ty::EarlyBinder<'static, Ty<'static>>>>>,
    doc_link_resolutions: Table<RDRHashDocLinks, DefIndex, LazyValue<DocLinkResMap>>,
    doc_link_traits_in_scope: Table<RDRHashDocLinks, DefIndex, LazyArray<DefId>>,
    assumed_wf_types_for_rpitit: Table<RDRHashAll, DefIndex, LazyArray<(Ty<'static>, Span)>>,
    opaque_ty_origin: Table<RDRHashAll, DefIndex, LazyValue<hir::OpaqueTyOrigin<DefId>>>,
    anon_const_kind: Table<RDRHashAll, DefIndex, LazyValue<ty::AnonConstKind>>,
    const_of_item: Table<RDRHashAll, DefIndex, LazyValue<Option<ty::EarlyBinder<'static, ty::Const<'static>>>>>,
    associated_types_for_impl_traits_in_trait_or_impl: Table<RDRHashAll, DefIndex, LazyValue<DefIdMap<Vec<DefId>>>>,
    // New upstream metadata participates conservatively in public API hashing.
    live_args_for_alias_from_outlives_bounds: Table<RDRHashAll, DefIndex, LazyValue<DenseBitSet<u32>>>,
    // New upstream metadata participates conservatively in public API hashing.
    args_known_to_outlive_alias_params: Table<RDRHashAll, DefIndex, LazyValue<Vec<(usize, DenseBitSet<u32>)>>>,
    // New upstream metadata participates conservatively in public API hashing.
    mut_restriction: Table<RDRHashAll, DefIndex, LazyValue<ty::RestrictionKind>>,
    proc_macro: Table<RDRHashAll, DefIndex, MacroKind>,
}

#[derive(TyEncodable, TyDecodable)]
struct VariantData {
    idx: VariantIdx,
    discr: ty::VariantDiscr,
    /// If this is unit or tuple-variant/struct, then this is the index of the ctor id.
    ctor: Option<(CtorKind, DefIndex)>,
    is_non_exhaustive: bool,
}

bitflags::bitflags! {
    #[derive(Default, Clone, Copy)]
    pub struct AttrFlags: u8 {
        const IS_DOC_HIDDEN = 1 << 0;
    }
}

/// A span tag byte encodes a bunch of data, so that we can cut out a few extra bytes from span
/// encodings (which are very common, for example, libcore has ~650,000 unique spans and over 1.1
/// million references to prior-written spans).
///
/// The byte format is split into several parts:
///
/// [ a a a a a c d d ]
///
/// `a` bits represent the span length. We have 5 bits, so we can store lengths up to 30 inline, with
/// an all-1s pattern representing that the length is stored separately.
///
/// `c` represents whether the span context is zero (and then it is not stored as a separate varint)
/// for direct span encodings, and whether the offset is absolute or relative otherwise (zero for
/// absolute).
///
/// d bits represent the kind of span we are storing (local, foreign, partial, indirect).
#[derive(Encodable, Decodable, Copy, Clone)]
struct SpanTag(u8);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum SpanKind {
    Local = 0b00,
    Foreign = 0b01,
    Partial = 0b10,
    // Indicates the actual span contents are elsewhere.
    // If this is the kind, then the span context bit represents whether it is a relative or
    // absolute offset.
    Indirect = 0b11,
}

impl SpanTag {
    fn new(kind: SpanKind, context: rustc_span::SyntaxContext, length: usize) -> SpanTag {
        let mut data = 0u8;
        data |= kind as u8;
        if context.is_root() {
            data |= 0b100;
        }
        let all_1s_len = (0xffu8 << 3) >> 3;
        // strictly less than - all 1s pattern is a sentinel for storage being out of band.
        if length < all_1s_len as usize {
            data |= (length as u8) << 3;
        } else {
            data |= all_1s_len << 3;
        }

        SpanTag(data)
    }

    fn indirect(relative: bool, length_bytes: u8) -> SpanTag {
        let mut tag = SpanTag(SpanKind::Indirect as u8);
        if relative {
            tag.0 |= 0b100;
        }
        assert!(length_bytes <= 8);
        tag.0 |= length_bytes << 3;
        tag
    }

    fn kind(self) -> SpanKind {
        let masked = self.0 & 0b11;
        match masked {
            0b00 => SpanKind::Local,
            0b01 => SpanKind::Foreign,
            0b10 => SpanKind::Partial,
            0b11 => SpanKind::Indirect,
            _ => unreachable!(),
        }
    }

    fn is_relative_offset(self) -> bool {
        debug_assert_eq!(self.kind(), SpanKind::Indirect);
        self.0 & 0b100 != 0
    }

    fn context(self) -> Option<rustc_span::SyntaxContext> {
        if self.0 & 0b100 != 0 { Some(rustc_span::SyntaxContext::root()) } else { None }
    }

    fn length(self) -> Option<rustc_span::BytePos> {
        let all_1s_len = (0xffu8 << 3) >> 3;
        let len = self.0 >> 3;
        if len != all_1s_len { Some(rustc_span::BytePos(u32::from(len))) } else { None }
    }
}

// Tags for encoding Symbol's
const SYMBOL_STR: u8 = 0;
const SYMBOL_OFFSET: u8 = 1;
const SYMBOL_PREDEFINED: u8 = 2;

pub fn provide(providers: &mut Providers) {
    encoder::provide(&mut providers.queries);
    decoder::provide(providers);
}
