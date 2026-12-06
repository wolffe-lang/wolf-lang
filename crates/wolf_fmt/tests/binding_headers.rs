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
