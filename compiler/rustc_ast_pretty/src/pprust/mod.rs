#[cfg(test)]
mod tests;

pub mod state;
use std::borrow::Cow;

use rustc_ast as ast;
use rustc_ast::token::{Token, TokenKind};
use rustc_ast::tokenstream::{TokenStream, TokenTree};
pub use state::{
    AnnNode, Comments, PpAnn, PrintState, State, print_crate, print_crate_as_interface,
};

/// Print the token kind precisely, without converting `$crate` into its respective crate name.
pub fn token_kind_to_string(tok: &TokenKind) -> Cow<'static, str> {
    State::new().token_kind_to_string(tok)
}

/// Print the token precisely, without converting `$crate` into its respective crate name.
pub fn token_to_string(token: &Token) -> Cow<'static, str> {
    State::new().token_to_string(token)
}

pub fn ty_to_string(ty: &ast::Ty) -> String {
    State::new().ty_to_string(ty)
}

pub fn bounds_to_string(bounds: &[ast::GenericBound]) -> String {
    State::new().bounds_to_string(bounds)
}

pub fn where_bound_predicate_to_string(where_bound_predicate: &ast::WhereBoundPredicate) -> String {
    State::new().where_bound_predicate_to_string(where_bound_predicate)
}

/// # Panics
///
/// Panics if `pat.kind` is `PatKind::Missing`.
pub fn pat_to_string(pat: &ast::Pat) -> String {
    State::new().pat_to_string(pat)
}

pub fn expr_to_string(e: &ast::Expr) -> String {
    State::new().expr_to_string(e)
}

pub fn tt_to_string(tt: &TokenTree) -> String {
    State::new().tt_to_string(tt)
}

pub fn tts_to_string(tokens: &TokenStream) -> String {
    short_path_to_string(tokens).unwrap_or_else(|| State::new().tts_to_string(tokens))
}

/// Format simple paths in a single allocation. With alternating identifiers and
/// path separators, only `Alone` spacing inserts a break. Stay within the
/// printer's margin so those breaks are always spaces.
fn short_path_to_string(tokens: &TokenStream) -> Option<String> {
    use rustc_ast::token::IdentKind;
    use rustc_ast::tokenstream::Spacing;

    let margin = crate::pp::MARGIN as usize;
    if tokens.len() > margin {
        return None;
    }
    let mut output = String::new();
    let mut space = false;
    // Even-length paths begin with `::`.
    let mut ident = tokens.len() % 2 == 1;
    for tree in tokens.iter() {
        let TokenTree::Token(token, spacing) = tree else { return None };
        let word = match &token.kind {
            TokenKind::Ident(name, IdentKind::Normal) if ident => name.as_str(),
            TokenKind::PathSep if !ident => "::",
            _ => return None,
        };
        if output.len() + usize::from(space) + word.len() > margin {
            return None;
        }
        if output.is_empty() && tokens.len() > 1 {
            output.reserve(margin);
        }
        if space {
            output.push(' ');
        }
        output.push_str(word);
        ident = !ident;
        space = *spacing == Spacing::Alone;
    }
    Some(output)
}

pub fn item_to_string(i: &ast::Item) -> String {
    State::new().item_to_string(i)
}

pub fn assoc_item_to_string(i: &ast::AssocItem) -> String {
    State::new().assoc_item_to_string(i)
}

pub fn foreign_item_to_string(i: &ast::ForeignItem) -> String {
    State::new().foreign_item_to_string(i)
}

pub fn stmt_to_string(s: &ast::Stmt) -> String {
    State::new().stmt_to_string(s)
}

pub fn path_to_string(p: &ast::Path) -> String {
    State::new().path_to_string(p)
}

pub fn path_segment_to_string(p: &ast::PathSegment) -> String {
    State::new().path_segment_to_string(p)
}

pub fn vis_to_string(v: &ast::Visibility) -> String {
    State::new().vis_to_string(v)
}

pub fn impl_restriction_to_string(r: &ast::ImplRestriction) -> String {
    State::new().impl_restriction_to_string(r)
}

pub fn mut_restriction_to_string(r: &ast::MutRestriction) -> String {
    State::new().mut_restriction_to_string(r)
}

pub fn meta_list_item_to_string(li: &ast::MetaItemInner) -> String {
    State::new().meta_list_item_to_string(li)
}

pub fn attribute_to_string(attr: &ast::Attribute) -> String {
    State::new().attribute_to_string(attr)
}

pub fn to_string(f: impl FnOnce(&mut State<'_>)) -> String {
    State::to_string(f)
}

pub fn crate_to_string_for_macros(krate: &ast::Crate) -> String {
    State::to_string(|s| {
        s.print_inner_attributes(&krate.attrs);
        for item in &krate.items {
            s.print_item(item);
        }
    })
}
