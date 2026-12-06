//! Header bindings use the same editor identities as ordinary locals.

use wolf_query::{QueryHost, RenameOutcome, SemKind};

#[test]
fn header_lsp_scope() {
    let source = "fn f() -> int {\n    let outer = 7\n    if let outer = outer + 1; outer > 0 {\n        let _ = outer\n    } else if outer == 0 {\n        let _ = outer\n    } else {\n        let _ = outer\n    }\n    while var turn = outer; turn < 0 { turn += 1 }\n    outer\n}\n";
    let dir = std::env::temp_dir().join(format!("wolf_header_query_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.lu");
    std::fs::write(&path, source).unwrap();
    let host = QueryHost::new();
    let snap = host.snapshot();
    let at = |s: &str| source.find(s).unwrap() as u32;
    let outer = at("outer = 7");
    let header = at("outer = outer");
    let initializer = at("outer + 1");
    let condition = at("outer > 0");
    let after = source.rfind("outer").unwrap() as u32;
    let def = |offset| {
        snap.definition(&path, offset)
            .unwrap()
            .expect("definition")
            .span
            .lo
    };
    assert_eq!(def(initializer), outer);
    assert_eq!(def(condition), header);
    assert_eq!(def(at("outer == 0")), header);
    assert_eq!(def(after), outer);
    let refs = snap.references(&path, header, true).unwrap().unwrap();
    assert_eq!(refs.len(), 6, "{refs:?}");
    assert!(
        refs.iter()
            .all(|r| r.span.lo != initializer && r.span.lo != after)
    );
    let RenameOutcome::Edits(edits) = snap.rename(&path, header, "scoped").unwrap().unwrap() else {
        panic!("rename refused")
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].edits.len(), refs.len());
    assert!(
        edits[0]
            .edits
            .iter()
            .all(|(sp, _)| sp.lo != initializer && sp.lo != after)
    );
    assert_eq!(snap.type_at(&path, condition).unwrap().unwrap().text, "int");
    let completions = |offset| snap.completions(&path, offset).unwrap().unwrap();
    assert!(completions(condition).iter().any(|c| c.label == "outer"));
    assert!(
        completions(at("turn < 0"))
            .iter()
            .any(|c| c.label == "turn")
    );
    assert!(!completions(after).iter().any(|c| c.label == "turn"));
    let tokens = snap.semantic_tokens(&path).unwrap().unwrap();
    for (offset, readonly) in [
        (header, true),
        (condition, true),
        (at("turn = outer"), false),
        (at("turn < 0"), false),
    ] {
        let token = tokens
            .iter()
            .find(|t| t.span.lo == offset)
            .expect("semantic token");
        assert_eq!(token.kind, SemKind::Variable);
        assert_eq!(token.readonly, readonly);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
