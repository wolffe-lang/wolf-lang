//! Header spelling, comments, and source-tree meaning survive formatting.

#[test]
fn header_format_roundtrip() {
    for source in [
        "fn f() { if let x=next(); x>0 then { x } else if x<0 { -x } else {0} }\n",
        "fn f() { while var (x,y)=pair(); x<y { x+=1 } }\n",
        "fn f() { if let x = {\n// initializer\nnext()\n}; // separator\nx > 0 {\n// body\nx\n} else {0} }\n",
        "fn f() { if let p=Point { x:next() else 0 }; p.x>0 { p.x } else { 0 } }\n",
    ] {
        let outcome = wolf_fmt::format_text(source.as_bytes());
        assert!(!outcome.partial, "partial: {source}");
        assert!(!outcome.fell_back, "fallback: {source}");
        let once = String::from_utf8(outcome.text).unwrap();
        assert!(once.contains(';'), "lost required separator: {once}");
        assert!(!once.contains("then"), "optional then retained: {once}");
        let twice = wolf_fmt::format_text(once.as_bytes());
        assert!(!twice.partial && !twice.fell_back);
        assert_eq!(twice.text, once.as_bytes(), "not idempotent: {once}");
    }
}

#[test]
fn header_format_refusals() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for name in [
        "corpus/grammar/refuse_bare_then.lu",
        "corpus/grammar/refuse_missing_semicolon.lu",
        "corpus/grammar/refuse_two_binders.lu",
        "crates/wolf_parse/tests/fixtures/binding_headers/repeated.lu",
    ] {
        let source = std::fs::read(root.join(name)).unwrap();
        let once = wolf_fmt::format_text(&source);
        assert!(once.partial, "refused header became valid: {name}");
        assert!(!once.fell_back, "refused header fallback: {name}");
        let twice = wolf_fmt::format_text(&once.text);
        assert!(
            twice.partial && !twice.fell_back,
            "refusal lost on second pass: {name}"
        );
        assert_eq!(
            once.text, twice.text,
            "refused header not idempotent: {name}"
        );
    }
}
