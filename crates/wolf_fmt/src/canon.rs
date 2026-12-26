//! Normalized-tree comparison for the safety net and round-trip tests.
//!
//! The formatter may never change program meaning. Only syntactic
//! equivalences belong in this comparison. Region value and lexical region
//! blocks are distinct: one identifier mention does not prove that the data
//! allocated through an `in` block dies with the block.

use wolf_ast::{Child, GreenNode, SyntaxKind as K};

/// A comparable tree shape: kinds and token texts, trivia and spans
/// erased, with the formatter's syntax-directed canonicalizations
/// applied to *both* sides so `parse(fmt(s))` and `parse(s)` meet in
/// the middle (the round-trip modulus).
#[derive(PartialEq, Eq, Debug, Clone)]
pub enum NTree {
    Node(K, Vec<NTree>),
    Tok(K, Vec<u8>),
}

/// Normalize a parse tree for round-trip comparison.
pub fn normalize(root: &GreenNode, src: &[u8]) -> NTree {
    norm_node(root, src)
}

fn norm_node(n: &GreenNode, src: &[u8]) -> NTree {
    // Redundant-paren erasure, recursively: `((y))` lifts to `y`.
    if n.kind == K::ParenExpr
        && let Some(inner) = n.nodes().next()
    {
        return norm_node(inner, src);
    }
    let mut kids: Vec<NTree> = Vec::new();
    for c in &n.children {
        match c {
            Child::Token(t) => match t.kind {
                // Terminators and separators are layout, not shape.
                K::Term | K::Comma | K::Eof => {}
                // A `then` is the if's FORM, not its shape ([gram.expr.if]):
                // dropped before `{`, and the bare form normalizes to the
                // braced one below.
                K::ThenKw => {}
                _ => kids.push(NTree::Tok(t.kind, t.text(src).to_vec())),
            },
            Child::Node(m) => kids.push(norm_node(m, src)),
        }
    }

    // A bare `if … then` branch ↔ `{ expr }`: the width fallback lays
    // the bare form braced (`[gram.fmt.if]`), and the bare block the
    // parser builds has the block's shape without its delimiters.
    if n.kind == K::Block && n.child_token(K::LBrace).is_none() {
        kids.insert(0, NTree::Tok(K::LBrace, b"{".to_vec()));
        kids.push(NTree::Tok(K::RBrace, b"}".to_vec()));
    }

    // `else if` ↔ `else { if }`: normalize the collapsed spelling to
    // the block spelling.
    if n.kind == K::IfExpr
        && let Some(last) = kids.last()
        && matches!(last, NTree::Node(K::IfExpr, _))
    {
        let inner = kids.pop().unwrap();
        kids.push(NTree::Node(
            K::Block,
            vec![
                NTree::Tok(K::LBrace, b"{".to_vec()),
                NTree::Node(K::ExprStmt, vec![inner]),
                NTree::Tok(K::RBrace, b"}".to_vec()),
            ],
        ));
    }

    // Top level: imports sort to the front (`[gram.fmt.imports]`).
    if n.kind == K::SourceFile {
        let mut uses: Vec<NTree> = Vec::new();
        let mut imports: Vec<NTree> = Vec::new();
        let mut rest: Vec<NTree> = Vec::new();
        for k in kids {
            match &k {
                NTree::Node(K::UseDecl, _) => uses.push(k),
                NTree::Node(K::ImportCDecl, _) => imports.push(k),
                _ => rest.push(k),
            }
        }
        let key = |t: &NTree| -> (u8, String) {
            let text = flat_text(t);
            let std = text.starts_with("use std.") || text == "use std";
            (u8::from(!std), text)
        };
        uses.sort_by_key(|a| key(a));
        imports.sort_by_key(flat_text);
        let mut all = uses;
        all.append(&mut imports);
        all.append(&mut rest);
        kids = all;
    }

    NTree::Node(n.kind, kids)
}

fn flat_text(t: &NTree) -> String {
    fn walk(t: &NTree, out: &mut Vec<u8>) {
        match t {
            NTree::Tok(_, text) => {
                if !out.is_empty() {
                    out.push(b' ');
                }
                out.extend_from_slice(text);
            }
            NTree::Node(_, kids) => {
                for k in kids {
                    walk(k, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(t, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// The comment multiset of a source text (trailing whitespace
/// trimmed) — round-trip asserts no comment is lost or duplicated.
pub fn comment_multiset(file: wolf_span::FileId, src: &[u8]) -> Vec<Vec<u8>> {
    let lexed = wolf_lex::lex(file, src);
    let mut out: Vec<Vec<u8>> = Vec::new();
    for t in &lexed.tokens {
        for tr in t.leading.iter().chain(t.trailing.iter()) {
            if matches!(
                tr.kind,
                wolf_lex::TriviaKind::LineComment
                    | wolf_lex::TriviaKind::DocComment
                    | wolf_lex::TriviaKind::InnerDocComment
                    // The `#!` line is not prose, but losing it turns an
                    // executable script into a file the kernel refuses:
                    // the round-trip self-check counts it too (s53).
                    | wolf_lex::TriviaKind::Shebang
            ) {
                let bytes = &src[tr.span.lo as usize..tr.span.hi as usize];
                let mut b = bytes.to_vec();
                while matches!(b.last(), Some(b' ' | b'\t' | b'\r')) {
                    b.pop();
                }
                out.push(b);
            }
        }
    }
    out.sort();
    out
}
