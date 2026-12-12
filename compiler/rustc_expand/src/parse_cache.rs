//! Reuse the parser's input to expansion for an unchanged out-of-line module.
//!
//! Cache the parser output before expansion resolves any names or applies
//! user macros. Source spans are relative to this file, and attribute IDs
//! are relative to the range allocated by this parse. On a hit, restore
//! those ranges and the lexer/parser's contributions to the session.
//!
//! The query depends on the source hash. Also check the inputs stored in
//! the payload because a module declaration can acquire attributes without
//! editing the file, and multiple declarations can load the same file.

use std::path::Path;

use rustc_ast::visit::Visitor;
use rustc_ast::{
    self as ast, AttrKind, AttrVec, Attribute, Expr, ExprKind, Item, ItemKind, ModKind, ModSpans,
};
use rustc_data_structures::fx::FxIndexSet;
use rustc_errors::Diag;
use rustc_parse::{load_source_file, parse_module_from_source_file};
use rustc_serialize::opaque::mem_encoder::MemEncoder;
use rustc_serialize::opaque::{MAGIC_END_BYTES, MemDecoder};
use rustc_serialize::{Decodable, Decoder, Encodable, Encoder};
use rustc_session::Session;
use rustc_session::parse::ModuleParseEffects;
use rustc_span::def_id::{CrateNum, DefId, DefIndex};
use rustc_span::edition::Edition;
use rustc_span::{
    AttrId, BlobDecoder, BytePos, ByteSymbol, ExpnId, Ident, SourceFile, SourceFileHash, Span,
    SpanDecoder, SpanEncoder, Symbol, SyntaxContext, sym,
};
use thin_vec::ThinVec;

/// rustc_expand_queries provides the query-backed implementation.
pub enum ModuleCacheOp<'a> {
    Load(&'a mut dyn FnMut(&[u8])),
    Save(Vec<u8>),
}

type ModuleCacheHook = fn(rustc_span::StableSourceFileId, ModuleCacheOp<'_>);
pub static MODULE_CACHE: rustc_data_structures::AtomicRef<ModuleCacheHook> =
    rustc_data_structures::AtomicRef::new(&((|_, _| {}) as ModuleCacheHook));

// Amortize the per-file query and the symbol dictionary.
const MIN_FILE_BYTES: u32 = 1024;
// Both encoding and decoding recurse through boxed AST nodes and their children.
const MAX_NESTING: usize = 256;

// A short span uses one word. Keep two tag values for wide and dummy spans.
const OFFSET_BITS: u32 = 24;
const OFFSET_MASK: u32 = (1 << OFFSET_BITS) - 1;
const WIDE_SPAN: u32 = u32::MAX - 1;
const DUMMY_SPAN: u32 = u32::MAX;

// Token streams of nested annotated items can overlap. Bound the amount
// materialized by the source size, checking before each lazy stream.
fn snapshot_limit(file: &SourceFile) -> usize {
    (file.normalized_source_len.0 as usize).saturating_mul(16)
}

type Module = (AttrVec, ThinVec<Box<Item>>, ModSpans);

#[derive(Clone, Copy, PartialEq, rustc_macros::Encodable, rustc_macros::Decodable)]
struct Inputs {
    source: SourceFileHash,
    // Keep the format tag next to the edition so older readers also reject
    // snapshots containing the new expression variant before decoding the AST.
    format_and_edition: u8,
    keyword_lint_inert: bool,
    test_bodies_inert: bool,
}

pub(super) fn parse<'s>(
    sess: &'s Session,
    path: &Path,
    span: Span,
    lint_store: Option<&dyn crate::base::LintStoreExpand>,
    outer_docs_only: bool,
    lint_items: &mut Option<Vec<u32>>,
) -> Result<Module, Diag<'s>> {
    let keyword_lint_only = lint_store.is_some_and(|store| store.keyword_lints_only());
    let file = load_source_file(&sess.psess, path, Some(span));
    let parse = || {
        // Literal-only initializers contain no keywords. Preserve tokens for custom
        // pre-expansion lints, attributes and AST inspection. Incremental
        // sessions may reuse the syntax under a different configuration.
        let cfg = (keyword_lint_only
            && outer_docs_only
            && sess.opts.pretty.is_none()
            && sess.opts.incremental.is_none())
        .then_some(&sess.config);
        parse_module_from_source_file(&sess.psess, file.clone(), cfg)
    };
    if sess.opts.incremental.is_none()
        || !sess.opts.unstable_opts.ohm_shared_stages
        || file.normalized_source_len.0 < MIN_FILE_BYTES
    {
        return parse();
    }
    let keyword_lint_inert = keyword_lint_only && sess.edition() == Edition::Edition2024;
    let string_tables = keyword_lint_inert
        && outer_docs_only
        && sess.opts.pretty.is_none()
        && lint_store.is_some_and(|store| store.string_table_lints_inert());
    let inputs = Inputs {
        // Use the byte checksum in both stages, even if codegen needs
        // a separate source hash for debug info.
        source: file.input_hash(),
        format_and_edition: sess.edition() as u8 | if string_tables { STRING_TABLES } else { 0 },
        keyword_lint_inert,
        test_bodies_inert: keyword_lint_inert
            && outer_docs_only
            && !sess.config.contains(&(sym::test, None)),
    };
    let mut saved = None;
    (*MODULE_CACHE)(
        file.stable_id,
        ModuleCacheOp::Load(&mut |bytes| {
            saved = load(sess, file.start_pos, inputs, bytes);
        }),
    );
    if let Some((module, selected)) = saved {
        tracing::info!(target: "ohm_module_syntax", "reused parsed module {}", path.display());
        *lint_items = selected;
        return Ok(module);
    }

    let first_attr = sess.psess.attr_id_generator.reserve_ids(0);
    let (module, effects) = ModuleParseEffects::capture(&sess.psess, parse);
    let mut module = module?;
    let next_attr = sess.psess.attr_id_generator.reserve_ids(0);
    if let Some(effects) = effects
        && let Some(bytes) = snapshot(&file, inputs, first_attr..next_attr, &mut module, &effects)
    {
        (*MODULE_CACHE)(file.stable_id, ModuleCacheOp::Save(bytes));
    }
    Ok(module)
}

fn load(
    sess: &Session,
    start: BytePos,
    inputs: Inputs,
    bytes: &[u8],
) -> Option<(Module, Option<Vec<u32>>)> {
    let mut data = MemDecoder::new(bytes, 0).ok()?;
    if Inputs::decode(&mut data) != inputs {
        return None;
    }
    let nattrs = data.read_u32();
    let symbols_pos = u32::from_le_bytes(data.read_raw_bytes(4).try_into().unwrap()) as usize;
    let mut table = data.split_at(symbols_pos);
    let count = table.read_usize();
    let symbols = (0..count)
        .map(|_| match table.read_u32() {
            0 => Symbol::intern(table.read_str()),
            index => Symbol::new(index - 1),
        })
        .collect();
    let attr_base = sess.psess.attr_id_generator.reserve_ids(nattrs);
    let mut read = ModuleDecoder { data, start, symbols, attr_base };
    let effects = ModuleParseEffects::decode(&mut read);
    let selected = Option::<Vec<u32>>::decode(&mut read);
    let module = Module::decode(&mut read);
    assert_eq!(read.position(), symbols_pos);
    effects.replay(&sess.psess);
    Some((module, selected))
}

/// The built-in pre-expansion pass checks keywords from older editions.
/// Its lint-level builder also visits explicit lint attributes.
struct NeedsLintVisit(bool);

impl<'a> Visitor<'a> for NeedsLintVisit {
    fn visit_attribute(&mut self, attr: &'a Attribute) {
        self.0 |= rustc_lint_defs::Level::from_opt_symbol(attr.name()).is_some();
        rustc_ast::visit::walk_attribute(self, attr);
    }
    fn visit_ident(&mut self, id: &'a Ident) {
        self.0 |= !id.span.ctxt().is_root();
    }
}

fn is_test_only(item: &Item) -> bool {
    let attr = match &item.attrs[..] {
        [cfg] => cfg,
        [cfg, test]
            if matches!(item.kind, ItemKind::Fn(_))
                && test.has_name(sym::test)
                && test.is_word() =>
        {
            cfg
        }
        _ => return false,
    };
    attr.has_name(sym::cfg)
        && attr.meta_item_list().is_some_and(
            |args| matches!(&args[..], [name] if name.is_word() && name.has_name(sym::test)),
        )
}

const STRING_TABLES: u8 = 0x80;

/// Store a generated string table as two contiguous vectors. No token is
/// skipped by the parser. In particular, escape diagnostics and source-map
/// effects have already been recorded before packing starts.
fn pack_string_table(item: &mut Item) -> Option<()> {
    let ItemKind::Static(s) = &mut item.kind else { return None };
    if !item.attrs.is_empty() || item.tokens.is_some() {
        return None;
    }
    let init = s.expr.as_deref_mut()?;
    if !init.attrs.is_empty() || init.tokens.is_some() {
        return None;
    }
    let array = match init {
        Expr {
            kind: ExprKind::AddrOf(ast::BorrowKind::Ref, ast::Mutability::Not, inner), ..
        } => inner.as_mut(),
        other => other,
    };
    let ExprKind::Array(items) = &array.kind else { return None };
    if items.len() < 128 || !array.attrs.is_empty() || array.tokens.is_some() {
        return None;
    }
    let ExprKind::Tup(first) = &items[0].kind else { return None };
    let width = first.len();
    if !(1..=16).contains(&width) {
        return None;
    }
    let mut rows = ThinVec::with_capacity(items.len());
    let mut fields = ThinVec::with_capacity(items.len().checked_mul(width)?);
    for row in items {
        let ExprKind::Tup(values) = &row.kind else { return None };
        if !row.attrs.is_empty() || row.tokens.is_some() || values.len() != width {
            return None;
        }
        rows.push(row.span);
        for value in values {
            let ExprKind::Lit(token) = value.kind else { return None };
            if !value.attrs.is_empty()
                || value.tokens.is_some()
                || token.kind != ast::token::Str
                || token.suffix.is_some()
            {
                return None;
            }
            let ast::LitKind::Str(symbol, ast::StrStyle::Cooked) =
                ast::LitKind::from_token_lit(token).ok()?
            else {
                return None;
            };
            fields.push(rustc_span::respan(value.span, symbol));
        }
    }
    array.kind = ExprKind::StringTable { rows, fields };
    Some(())
}

/// Encode the syntax and effects first, then the per-file symbol dictionary.
fn snapshot(
    file: &SourceFile,
    inputs: Inputs,
    attrs: std::ops::Range<u32>,
    module: &mut Module,
    effects: &ModuleParseEffects,
) -> Option<Vec<u8>> {
    let mut data = MemEncoder::new();
    inputs.encode(&mut data);
    data.emit_u32(attrs.end - attrs.start);
    let table_pos = data.position();
    data.emit_raw_bytes(&[0; 4]);
    let mut encoder =
        ModuleEncoder { data, symbols: FxIndexSet::default(), attrs, file, depth: 0, valid: true };
    effects.encode(&mut encoder);
    enum OmittedBody {
        Module(ThinVec<Box<Item>>),
        Function(Box<rustc_ast::Block>),
    }
    let mut omitted = Vec::new();
    let selected = inputs.keyword_lint_inert.then(|| {
        // An attribute on either side of `mod name;` could expose the
        // tokens of the entire module to a procedural macro. Only prune
        // when both sets of attributes consist solely of doc comments.
        let elide_tests = inputs.test_bodies_inert
            && module.0.iter().all(|a| matches!(a.kind, AttrKind::DocComment(..)));
        let pack_tables = inputs.format_and_edition & STRING_TABLES != 0
            && module.0.iter().all(|a| matches!(a.kind, AttrKind::DocComment(..)));
        let mut indices = Vec::new();
        for (i, item) in module.1.iter_mut().enumerate() {
            if pack_tables && pack_string_table(item).is_some() {
                tracing::info!(target: "ohm_module_syntax", "packed literal string table");
            }
            let mut needs_lint = NeedsLintVisit(false);
            needs_lint.visit_item(item);
            if needs_lint.0 {
                indices.push(i as u32);
            } else if elide_tests && is_test_only(item) {
                // Keep the attributes and declaration for cfg processing, including
                // check-cfg. The parser has already checked the omitted body.
                let body = match &mut item.kind {
                    ItemKind::Mod(_, _, ModKind::Loaded(items, ..)) => {
                        OmittedBody::Module(std::mem::take(items))
                    }
                    ItemKind::Fn(function) => {
                        let Some(body) = function.body.take() else { continue };
                        OmittedBody::Function(body)
                    }
                    _ => continue,
                };
                omitted.push((i, body, item.tokens.take()));
            }
        }
        indices
    });
    selected.encode(&mut encoder);
    module.encode(&mut encoder);
    // Only test bodies are omitted. Restore those on a miss.
    for (i, body, tokens) in omitted {
        let item = &mut module.1[i];
        match (&mut item.kind, body) {
            (ItemKind::Mod(_, _, ModKind::Loaded(items, ..)), OmittedBody::Module(children)) => {
                *items = children;
            }
            (ItemKind::Fn(function), OmittedBody::Function(body)) => function.body = Some(body),
            _ => unreachable!(),
        }
        item.tokens = tokens;
    }
    if !encoder.valid {
        return None;
    }
    let mut data = encoder.data;
    let symbols_pos = u32::try_from(data.position()).ok()?;
    data.data[table_pos..table_pos + 4].copy_from_slice(&symbols_pos.to_le_bytes());
    data.emit_usize(encoder.symbols.len());
    for symbol in encoder.symbols {
        if Symbol::is_predefined(symbol.as_u32()) {
            data.emit_u32(symbol.as_u32() + 1);
        } else {
            data.emit_u32(0);
            data.emit_str(symbol.as_str());
        }
    }
    data.emit_raw_bytes(MAGIC_END_BYTES);
    (data.position() <= snapshot_limit(file)).then(|| data.finish())
}

struct ModuleEncoder<'a> {
    data: MemEncoder,
    symbols: FxIndexSet<Symbol>,
    attrs: std::ops::Range<u32>,
    file: &'a SourceFile,
    depth: usize,
    valid: bool,
}

struct ModuleDecoder<'a> {
    data: MemDecoder<'a>,
    symbols: Vec<Symbol>,
    start: BytePos,
    attr_base: u32,
}

// Forward primitive operations to the ordinary in-memory codec.
macro_rules! codecs {
    ($($ty:ty => $emit:ident, $read:ident;)*) => {
        impl Encoder for ModuleEncoder<'_> {
            #[inline]
            fn encode_nested<T: ?Sized + Encodable<Self>>(&mut self, value: &T) {
                if self.depth >= MAX_NESTING {
                    self.valid = false;
                    return;
                }
                self.depth += 1;
                value.encode(self);
                self.depth -= 1;
            }

            fn emit_raw_bytes(&mut self, bytes: &[u8]) { self.data.emit_raw_bytes(bytes); }
            $(#[inline] fn $emit(&mut self, value: $ty) { self.data.$emit(value); })*
        }
        impl Decoder for ModuleDecoder<'_> {
            #[inline] fn read_raw_bytes(&mut self, n: usize) -> &[u8] { self.data.read_raw_bytes(n) }
            fn position(&self) -> usize { self.data.position() }
            fn peek_byte(&self) -> u8 { self.data.peek_byte() }
            $(#[inline] fn $read(&mut self) -> $ty { self.data.$read() })*
        }
    }
}
codecs! {
    u8 => emit_u8, read_u8;
    u16 => emit_u16, read_u16;
    u32 => emit_u32, read_u32;
    u64 => emit_u64, read_u64;
    u128 => emit_u128, read_u128;
    usize => emit_usize, read_usize;
    i16 => emit_i16, read_i16;
    i32 => emit_i32, read_i32;
    i64 => emit_i64, read_i64;
    i128 => emit_i128, read_i128;
    isize => emit_isize, read_isize;
}

/// A parsed source file can refer only to its own spans and attributes.
/// Reject a snapshot if it contains a reference requiring any other table.
impl SpanEncoder for ModuleEncoder<'_> {
    fn should_encode_attr_tokens(&mut self) -> bool {
        self.valid &= self.data.position() <= snapshot_limit(self.file);
        self.valid
    }

    #[inline]
    fn encode_node_id(&mut self, id: u32) {
        // Expansion assigns IDs after parsing. Abandon this snapshot if
        // restoring the dummy ID would change any node.
        self.valid &= id == rustc_ast::DUMMY_NODE_ID.as_u32();
    }

    fn encode_attr_id(&mut self, id: AttrId) {
        if self.attrs.contains(&id.as_u32()) {
            self.emit_u32(id.as_u32() - self.attrs.start);
        } else {
            self.valid = false;
        }
    }

    fn encode_span(&mut self, span: Span) {
        let span = span.data_untracked();
        if !span.ctxt.is_root() || span.parent.is_some() {
            self.valid = false;
            return;
        }
        if span.is_dummy() {
            self.emit_raw_bytes(&DUMMY_SPAN.to_le_bytes());
        } else if self.file.contains(span.lo) && self.file.contains(span.hi) {
            let start = (span.lo - self.file.start_pos).0;
            let len = (span.hi - span.lo).0;
            if start <= OFFSET_MASK && len < 255 {
                self.emit_raw_bytes(&((len << OFFSET_BITS) | start).to_le_bytes());
            } else {
                self.emit_raw_bytes(&WIDE_SPAN.to_le_bytes());
                self.emit_u32(start);
                self.emit_u32(len);
            }
        } else {
            self.valid = false;
        }
    }
    fn encode_symbol(&mut self, symbol: Symbol) {
        let idx = self.symbols.insert_full(symbol).0;
        self.emit_u32(idx as u32);
    }
    fn encode_byte_symbol(&mut self, symbol: ByteSymbol) {
        self.emit_byte_str(symbol.as_byte_str());
    }
    fn encode_expn_id(&mut self, _: ExpnId) {
        self.valid = false;
    }
    fn encode_syntax_context(&mut self, _: SyntaxContext) {
        self.valid = false;
    }
    fn encode_def_index(&mut self, _: DefIndex) {
        self.valid = false;
    }
    fn encode_crate_num(&mut self, _: CrateNum) {
        self.valid = false;
    }
    fn encode_def_id(&mut self, _: DefId) {
        self.valid = false;
    }
}

impl BlobDecoder for ModuleDecoder<'_> {
    #[inline]
    fn decode_symbol(&mut self) -> Symbol {
        let idx = self.read_u32();
        self.symbols[idx as usize]
    }
    fn decode_byte_symbol(&mut self) -> ByteSymbol {
        ByteSymbol::intern(self.read_byte_str())
    }
    fn decode_def_index(&mut self) -> DefIndex {
        unreachable!()
    }
}
impl SpanDecoder for ModuleDecoder<'_> {
    #[inline]
    fn decode_node_id(&mut self) -> u32 {
        rustc_ast::DUMMY_NODE_ID.as_u32()
    }

    #[inline]
    fn decode_span(&mut self) -> Span {
        let word = u32::from_le_bytes(self.read_raw_bytes(4).try_into().unwrap());
        let (start, len) = if word < WIDE_SPAN {
            (word & OFFSET_MASK, word >> OFFSET_BITS)
        } else if word == WIDE_SPAN {
            (self.read_u32(), self.read_u32())
        } else {
            return rustc_span::DUMMY_SP;
        };
        let lo = self.start + BytePos(start);
        Span::new(lo, lo + BytePos(len), SyntaxContext::root(), None)
    }
    fn decode_attr_id(&mut self) -> AttrId {
        AttrId::from_u32(self.attr_base + self.read_u32())
    }
    fn decode_expn_id(&mut self) -> ExpnId {
        unreachable!()
    }
    fn decode_syntax_context(&mut self) -> SyntaxContext {
        unreachable!()
    }
    fn decode_crate_num(&mut self) -> CrateNum {
        unreachable!()
    }
    fn decode_def_id(&mut self) -> DefId {
        unreachable!()
    }
}
