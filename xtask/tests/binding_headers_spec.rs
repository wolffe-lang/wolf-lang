//! The shared header and logical-operator contract is executable corpus, not pending prose.

#[test]
fn header_spec_contract() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let grammar = std::fs::read_to_string(root.join("spec/01-grammar.md")).unwrap();
    let types = std::fs::read_to_string(root.join("spec/10-types.md")).unwrap();
    let memory = std::fs::read_to_string(root.join("spec/02-memory-model.md")).unwrap();
    assert!(types.contains("[type.bool.logic]"));
    let prose = types.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(prose.contains("Both operands are statically checked"));
    assert!(memory.contains("[type.bool.logic]"));
    assert!(!grammar.contains("staged outside the gated"));
    let ebnf = std::fs::read_to_string(root.join("spec/grammar.ebnf")).unwrap();
    assert!(ebnf.contains("binding_header ::= ('let' | 'var') binder ';'"));
    for name in [
        "if_let_chain",
        "if_var",
        "if_shadow_destructure",
        "if_errors",
        "while_rebind",
        "while_header_jumps",
        "refuse_two_binders",
        "refuse_missing_semicolon",
        "refuse_bare_then",
        "refuse_after_chain",
    ] {
        let source =
            std::fs::read_to_string(root.join(format!("corpus/grammar/{name}.lu"))).unwrap();
        assert!(source.contains("//! conforms: gram.expr.if.head"), "{name}");
        assert!(!source.contains("//! Pending"), "{name}");
        assert!(
            !root
                .join(format!("spec/pending/binding-headers/{name}.lu"))
                .exists()
        );
    }
    let anchors: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("spec/anchors.json")).unwrap())
            .unwrap();
    assert!(anchors.to_string().contains("type.bool.logic"));
}
