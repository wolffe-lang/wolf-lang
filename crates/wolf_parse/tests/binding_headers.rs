//! Scoped binding headers retain source-backed declarations and precise refusals.

mod util;

use wolf_ast::{GreenNode, IfExpr, SyntaxKind, WhileExpr};

fn fixture(name: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let promoted = root.join("corpus/grammar").join(format!("{name}.lu"));
    let path = if promoted.exists() {
        promoted
    } else {
        root.join("spec/pending/binding-headers")
            .join(format!("{name}.lu"))
    };
    std::fs::read_to_string(path).expect("header fixture")
}

fn clean(src: &str) -> GreenNode {
    let parsed = util::parse(src);
    assert!(
        parsed.diagnostics.is_empty(),
        "{}",
        util::render_diags(&parsed)
    );
    parsed.root
}

fn first(node: &GreenNode, kind: SyntaxKind) -> Option<&GreenNode> {
    if node.kind == kind {
        return Some(node);
    }
    node.nodes().find_map(|n| first(n, kind))
}

macro_rules! accepted {
    ($($name:ident),* $(,)?) => {$(
        #[test]
        fn $name() {
            clean(&fixture(stringify!($name)));
        }
    )*};
}

accepted!(
    if_let_chain,
    if_var,
    if_shadow_destructure,
    if_errors,
    while_rebind,
    while_header_jumps,
    refuse_after_chain,
);

fn refusal(src: &str, site: usize, message: &str) {
    let parsed = util::parse(src);
    assert_eq!(
        parsed.diagnostics.len(),
        1,
        "{}",
        util::render_diags(&parsed)
    );
    let d = &parsed.diagnostics[0];
    assert_eq!(d.code.as_str(), "E0201");
    assert_eq!(
        d.span().lo as usize,
        site,
        "{}",
        util::render_diags(&parsed)
    );
    assert!(
        d.message.contains(message),
        "{}",
        util::render_diags(&parsed)
    );
    assert!(
        d.notes
            .iter()
            .any(|n| n.contains("if let") && n.contains(';'))
    );
}

#[test]
fn refuse_two_binders() {
    let src = fixture("refuse_two_binders");
    refusal(&src, src.find("y =").unwrap(), "one binder");
}

#[test]
fn refuse_missing_semicolon() {
    let src = fixture("refuse_missing_semicolon");
    refusal(&src, src.find("1\n").unwrap() + 1, "literal `;`");
}

#[test]
fn refuse_bare_then() {
    let src = fixture("refuse_bare_then");
    refusal(&src, src.find("then x").unwrap() + 5, "braced");
}

#[test]
fn header_struct_and_handler_init() {
    let src = "fn f() { if let p = Point { x: read() else 0 }; p.x > 0 then { p.x } else { 0 } }\n";
    let root = clean(src);
    let node = first(&root, SyntaxKind::IfExpr).unwrap();
    let declaration = node
        .child_node(SyntaxKind::LetDecl)
        .expect("source declaration");
    assert!(first(declaration, SyntaxKind::StructLit).is_some());
    assert!(first(declaration, SyntaxKind::ElseExpr).is_some());
    let expr = IfExpr::cast(node).unwrap();
    assert_eq!(expr.condition().unwrap().kind, SyntaxKind::BinExpr);
    assert!(!expr.is_bare());
    assert!(expr.else_branch().is_some());
}

#[test]
fn header_while_ast_roles() {
    let root = clean("fn f() { while var (x, y): (int, int) = pair(); x < y { x += 1 } }\n");
    let node = first(&root, SyntaxKind::WhileExpr).unwrap();
    assert!(node.child_node(SyntaxKind::VarDecl).is_some());
    let expr = WhileExpr::cast(node).unwrap();
    assert_eq!(expr.condition().unwrap().kind, SyntaxKind::BinExpr);
    assert!(expr.body().is_some());
}

#[test]
fn header_nested_shadow() {
    clean(
        "fn f() { let x = 1; if let x = x + 1; x > 0 { x } else if let x = x + 2; x > 1 { x } else { x }; x }\n",
    );
}

#[test]
fn header_bare_else_if_without_binding() {
    clean("fn f() { if let x = read(); x > 0 { x } else if x == 0 then x else 1 }\n");
}

#[test]
fn refuse_repeated_declaration() {
    let src = include_str!("fixtures/binding_headers/repeated.lu");
    refusal(src, src.find("var y").unwrap(), "one binder");
}
