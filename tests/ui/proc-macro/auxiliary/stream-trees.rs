extern crate proc_macro;

use proc_macro::{Delimiter, Group, Literal, Punct, Spacing, TokenStream, TokenTree};

#[proc_macro]
pub fn build(input: TokenStream) -> TokenStream {
    let mut stream: TokenStream = TokenTree::Punct(Punct::new('=', Spacing::Joint)).into();
    let original = stream.clone();
    let rhs = TokenTree::Group(Group::new(Delimiter::Parenthesis, input));

    // Glue to the existing stream, split a negative literal, and transfer a group
    // with its own stream handle. Leave the original stream untouched.
    stream.extend([
        TokenTree::Punct(Punct::new('>', Spacing::Alone)),
        TokenTree::Literal(Literal::i32_unsuffixed(-2)),
        TokenTree::Punct(Punct::new('+', Spacing::Alone)),
        rhs,
    ]);
    assert_eq!(original.to_string(), "=");

    let mut arm: TokenStream = "_".parse().unwrap();
    arm.extend([stream]);
    let mut expr: TokenStream = "match 0".parse().unwrap();
    expr.extend([TokenTree::Group(Group::new(Delimiter::Brace, arm))]);
    expr
}

#[proc_macro]
pub fn many(_: TokenStream) -> TokenStream {
    let mut streams = (0..512)
        .map(|i| TokenStream::from(TokenTree::Literal(Literal::u32_unsuffixed(i))))
        .collect::<Vec<_>>();
    for i in 0..512 {
        let stream = std::mem::take(&mut streams[(i * 17) % 512]);
        assert_eq!(stream.clone().to_string(), ((i * 17) % 512).to_string());
        assert_eq!(stream.into_iter().count(), 1);
    }
    TokenStream::new()
}
