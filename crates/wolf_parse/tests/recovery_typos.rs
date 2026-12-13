//! Single-token replacements from the nightly blast-radius sweep.

mod util;

use std::ops::Range;
use wolf_ast::{GreenNode, SyntaxKind as K};

/// Match the sweep's padding so both the diagnostic and the surviving
/// statements have the same byte offsets as in the nightly inputs.
fn replay(src: &str, edit: Range<usize>, old: &str, new: &str, message: &str) -> GreenNode {
    assert_eq!(&src[edit.clone()], old);
    let mut src = src.to_owned();
    let lo = (edit.start + 1) as u32;
    src.replace_range(edit, &format!(" {new} "));
    let parse = util::parse(&src);
    assert_eq!(parse.diagnostics.len(), 1, "{}", util::render_diags(&parse));
    let d = &parse.diagnostics[0];
    assert_eq!(d.code.as_str(), "E0201");
    assert_eq!(d.span().lo..d.span().hi, lo..lo + new.len() as u32);
    assert_eq!(d.message, message);
    parse.root
}

fn at(node: &GreenNode, kind: K, lo: u32) -> Option<&GreenNode> {
    if node.kind == kind && node.span.lo == lo {
        return Some(node);
    }
    node.nodes().find_map(|n| at(n, kind, lo))
}

#[test]
fn set_times_fd() {
    let root = replay(
        include_str!("../../../corpus/fs/set_times_fd.lu"),
        361..366,
        "false",
        ",",
        "expected an expression",
    );
    let var = at(&root, K::VarDecl, 342).unwrap();
    assert!(var.child_node(K::Binder).is_none());
    at(&root, K::ExprStmt, 369).expect("the next line's call is a statement");
}

#[test]
fn for_binding_store_map() {
    let root = replay(
        include_str!("../../../corpus/memory/for_binding_store_map.lu"),
        458..460,
        "in",
        "match",
        "expected `in` in the for loop",
    );
    let loop_expr = at(&root, K::ForExpr, 452).unwrap();
    let body = loop_expr
        .child_node(K::Block)
        .expect("the loop owns the body");
    body.child_node(K::AssignStmt).expect("the map store");
}

#[test]
fn connect_within_invalid() {
    let root = replay(
        include_str!("../../../corpus/net/connect_within_invalid.lu"),
        784..787,
        "tag",
        ",",
        "expected an expression",
    );
    let binding = at(&root, K::LetDecl, 776).unwrap();
    assert!(binding.child_node(K::Binder).is_none());
    at(&root, K::ExprStmt, 819).expect("the following print");
}

#[test]
fn keeps_destructuring_binder() {
    let parse = util::parse("let a = ,\n    (x, y): (int, int) = pair\n");
    assert_eq!(parse.diagnostics.len(), 1, "{}", util::render_diags(&parse));
    let decl = parse
        .root
        .nodes()
        .find_map(wolf_ast::LetDecl::cast)
        .unwrap();
    let binders = decl.binders();
    assert_eq!(binders.len(), 2);
    assert_eq!(binders[1].pattern.unwrap().kind, K::TuplePat);
    assert!(binders[1].ty.is_some() && binders[1].init.is_some());
}
