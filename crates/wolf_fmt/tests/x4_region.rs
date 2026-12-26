//! Formatting preserves the written region lifetime form.

fn fmt(src: &str) -> String {
    let out = wolf_fmt::format_text(src.as_bytes());
    assert!(!out.fell_back, "self-check fell back for {src:?}");
    assert!(!out.partial, "unexpected syntax errors in {src:?}");
    String::from_utf8(out.text).unwrap()
}

#[track_caller]
fn check(src: &str, want: &str) {
    let got = fmt(src);
    assert_eq!(got, want, "\n== got ==\n{got}\n== want ==\n{want}");
    assert_eq!(fmt(&got), got, "not idempotent");
}

#[test]
fn region_value_forms_are_preserved() {
    for src in [
        "fn main() {\n    let r = region()\n    let v = in r {\n        build()\n    }\n    v\n}\n",
        "fn main() {\n    let r = region(rc)\n    let v = in r {\n        build()\n    }\n    v\n}\n",
        "fn main() {\n    let r = region(pool(Node))\n    let sum = in r {\n        work()\n    }\n    sum\n}\n",
        "fn main() {\n    let r = region()\n    in r {\n        work()\n    }\n    0\n}\n",
    ] {
        check(src, src);
    }
}

#[test]
fn frozen_region_is_untouched() {
    // corpus/regions.lu shape: `freeze r` after the `in` block.
    check(
        "fn main() {\n    let r = region(rc)\n    let config = in r {\n        build_config()\n    }\n    let frozen = freeze r\n    0\n}\n",
        "fn main() {\n    let r = region(rc)\n    let config = in r {\n        build_config()\n    }\n    let frozen = freeze r\n    0\n}\n",
    );
}

#[test]
fn sent_region_is_untouched() {
    check(
        "fn main() {\n    let r = region()\n    let data = in r {\n        build_batch()\n    }\n    results.send(move r)\n    0\n}\n",
        "fn main() {\n    let r = region()\n    let data = in r {\n        build_batch()\n    }\n    results.send(move r)\n    0\n}\n",
    );
}

#[test]
fn returned_region_is_untouched() {
    check(
        "fn make() -> region {\n    let r = region()\n    let v = in r {\n        seed()\n    }\n    r\n}\n",
        "fn make() -> region {\n    let r = region()\n    let v = in r {\n        seed()\n    }\n    r\n}\n",
    );
}

#[test]
fn re_entered_region_is_untouched() {
    check(
        "fn main() {\n    let r = region()\n    let a = in r {\n        one()\n    }\n    let b = in r {\n        two()\n    }\n    0\n}\n",
        "fn main() {\n    let r = region()\n    let a = in r {\n        one()\n    }\n    let b = in r {\n        two()\n    }\n    0\n}\n",
    );
}

#[test]
fn merely_mentioned_region_is_untouched() {
    check(
        "fn main() {\n    let r = region()\n    let v = in r {\n        build()\n    }\n    inspect(r)\n    0\n}\n",
        "fn main() {\n    let r = region()\n    let v = in r {\n        build()\n    }\n    inspect(r)\n    0\n}\n",
    );
}

#[test]
fn in_block_not_immediately_following_is_untouched() {
    check(
        "fn main() {\n    let r = region()\n    other()\n    let v = in r {\n        build()\n    }\n    0\n}\n",
        "fn main() {\n    let r = region()\n    other()\n    let v = in r {\n        build()\n    }\n    0\n}\n",
    );
}

#[test]
fn in_block_inside_a_closure_is_untouched() {
    // The closure could run later or many times; moving region
    // creation into it is not meaning-preserving.
    check(
        "fn main() {\n    let r = region()\n    let f = fn() in r {\n        build()\n    }\n    0\n}\n",
        "fn main() {\n    let r = region()\n    let f = fn() in r {\n        build()\n    }\n    0\n}\n",
    );
}

#[test]
fn annotated_or_commented_lets_are_untouched() {
    check(
        "fn main() {\n    let r: region = region()\n    let v = in r {\n        build()\n    }\n    0\n}\n",
        "fn main() {\n    let r: region = region()\n    let v = in r {\n        build()\n    }\n    0\n}\n",
    );
    check(
        "fn main() {\n    let r = region() // the arena\n    let v = in r {\n        build()\n    }\n    0\n}\n",
        "fn main() {\n    let r = region() // the arena\n    let v = in r {\n        build()\n    }\n    0\n}\n",
    );
}

#[test]
fn round_trip_guard_distinguishes_the_two_lifetimes() {
    let value = "fn f() {\n    let r = region()\n    let xs = in r { build() }\n    xs\n}\n";
    let lexical = "fn f() {\n    let xs = region r { build() }\n    xs\n}\n";
    assert_ne!(parse_norm(value), parse_norm(lexical));
    check(lexical, lexical);
}

fn parse_norm(src: &str) -> wolf_fmt::NTree {
    let mut sm = wolf_span::SourceMap::new();
    let f = sm.intern(std::path::Path::new("x4.lu"));
    let parse = wolf_parse::parse_file(f, src.as_bytes());
    wolf_fmt::normalize(&parse.root, src.as_bytes())
}
