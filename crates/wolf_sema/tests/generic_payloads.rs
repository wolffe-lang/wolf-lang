//! wolf-lang#1512 (`[conc.chan.type]`): `channel[T](n)` in a generic body
//! asks nothing there and everything of the call that picks `T`. Each row
//! reads where the refusal points: the call, and the channel it reaches.

use wolf_diag::Severity;
use wolf_sema::{
    AliasTable, MemoryLoader, Typecheck, resolve_package_with, typecheck_package_with,
};

fn check(src: &str) -> Typecheck {
    let mut ml = MemoryLoader::new("generic_payloads");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics.is_empty(),
        "inputs resolve clean: {:?}",
        res.diagnostics
    );
    typecheck_package_with(&res.package, true)
}

/// (type, source of the call, source of the channel) for every error, each
/// of which must be E1102.
fn refusals(src: &str) -> Vec<(String, String, String)> {
    let tc = check(src);
    assert!(tc.not_yet.is_empty(), "not-yet: {:?}\n{src}", tc.not_yet);
    let text = |s: wolf_span::Span| src[s.lo as usize..s.hi as usize].to_string();
    tc.diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| {
            assert_eq!(d.code.as_str(), "E1102", "{d:?}\n{src}");
            let shown = d
                .message
                .strip_suffix(" cannot be sent through a channel")
                .unwrap_or_else(|| panic!("E1102's own words: {d:?}"));
            let made = d.secondary.first().map(|s| text(s.span));
            (
                shown.to_string(),
                text(d.primary.span),
                made.unwrap_or_default(),
            )
        })
        .collect()
}

/// One refusal. A number nothing in the body decides is `i32`
/// (`[type.numlit.default]`), so `[1]` is refused as `List[i32]`.
fn one(shown: &str, call: &str, made: &str) -> Vec<(String, String, String)> {
    vec![(shown.to_string(), call.to_string(), made.to_string())]
}

const MK: &str = "fn mk[T](take x: T) -> channel[T] {\n    channel[T](1)\n}\n\n";
const PAIR: &str = "fn pair[T](take x: T) -> channel[(int, T)] {\n    channel[(int, T)](1)\n}\n\n";
const BOX: &str = "struct Box[T] {\n    v: T,\n}\n\n";

/// `main` that makes a channel by `call` and closes it.
fn with_main(decls: &str, call: &str) -> String {
    format!("{decls}fn main() {{\n    let ch = {call}\n    ch.close()\n}}\n")
}

#[test]
fn the_refusal_names_the_type_the_call_and_the_channel() {
    let src = with_main(MK, "mk(take [1])");
    let want = one("`List[i32]`", "mk(take [1])", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
}

#[test]
fn a_sendable_type_is_accepted() {
    for value in ["1", "\"s\"", "true", "(1, \"s\")"] {
        let src = with_main(MK, &format!("mk(take {value})"));
        assert_eq!(refusals(&src), vec![], "{src}");
    }
}

#[test]
fn every_call_between_is_followed() {
    let decls = format!(
        "{MK}fn two[U](take x: U) -> channel[U] {{\n    mk(take x)\n}}\n\n\
         fn three[V](take x: V) -> channel[V] {{\n    two(take x)\n}}\n\n"
    );
    let src = with_main(&decls, "three(take [1])");
    let want = one("`List[i32]`", "three(take [1])", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = with_main(&decls, "three(take 1)");
    assert_eq!(refusals(&src), vec![], "{src}");
}

/// Two channels in the callee are one mistake; two calls are two.
#[test]
fn a_call_is_refused_once_for_a_type() {
    let decls = "fn both[T](x: T) -> int {\n    let a = channel[T](1)\n    \
                 let b = channel[(int, T)](1)\n    a.close()\n    b.close()\n    1\n}\n\n";
    let src = format!("{decls}fn main() {{\n    let n = both([1])\n    print(\"{{n}}\")\n}}\n");
    let want = one("`List[i32]`", "both([1])", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = format!(
        "{decls}fn main() {{\n    let n = both([1]) + both([\"s\"])\n    print(\"{{n}}\")\n}}\n"
    );
    let got = refusals(&src);
    let calls: Vec<&str> = got.iter().map(|(_, call, _)| call.as_str()).collect();
    assert_eq!(calls, ["both([1])", "both([\"s\"])"], "{src}");
}

/// `[conc.chan.payload]`: a region is a whole payload or none.
#[test]
fn a_region_is_sent_alone_and_never_inside() {
    let main = |mk: &str| {
        format!(
            "fn main() {{\n    let r = region()\n    let ch = {mk}(take r)\n    ch.close()\n}}\n"
        )
    };
    let src = format!("{MK}{}", main("mk"));
    assert_eq!(refusals(&src), vec![], "{src}");
    let src = format!("{PAIR}{}", main("pair"));
    let want = one("`region`", "pair(take r)", "channel[(int, T)](1)");
    assert_eq!(refusals(&src), want, "{src}");
}

#[test]
fn a_struct_answers_for_its_fields() {
    let decls = format!("{BOX}{MK}");
    let src = with_main(&decls, "mk(take Box { v: [1] })");
    let want = one(
        "`Box[List[i32]]`",
        "mk(take Box { v: [1] })",
        "channel[T](1)",
    );
    assert_eq!(refusals(&src), want, "{src}");
    let src = with_main(&decls, "mk(take Box { v: Box { v: 1 } })");
    assert_eq!(refusals(&src), vec![], "{src}");
}

#[test]
fn an_enum_answers_for_every_variant() {
    let decls = format!("enum Load {{\n    Full(List[int]),\n    Empty,\n}}\n\n{MK}");
    let src = with_main(&decls, "mk(take Load.Empty)");
    let want = one("`Load`", "mk(take Load.Empty)", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
}

/// The parameter belongs to the impl, not to the method.
#[test]
fn a_generic_impl_s_method_is_followed() {
    let decls = format!(
        "{BOX}impl[T] Box[T] {{\n    fn open(self) -> channel[T] {{\n        \
         channel[T](1)\n    }}\n}}\n\n"
    );
    let main = |value: &str| {
        format!(
            "{decls}fn main() {{\n    let b = Box {{ v: {value} }}\n    let ch = b.open()\n    \
             ch.close()\n}}\n"
        )
    };
    let src = main("[1]");
    let want = one("`List[i32]`", "b.open()", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = main("1");
    assert_eq!(refusals(&src), vec![], "{src}");
}

const QUEUE: &str = "trait Queue {\n    fn open(self) -> int {\n        \
                     let ch = channel[Self](1)\n        ch.close()\n        1\n    }\n}\n\n\
                     struct Bag {\n    xs: List[int],\n}\n\n";
const OWN: &str = "impl Queue for Bag {\n    fn open(self) -> int {\n        2\n    }\n}\n\n";
const DEFAULT: &str = "impl Queue for Bag {}\n\n";

/// The body that runs answers: the trait's default makes the channel, and an
/// impl's own method need not.
#[test]
fn a_trait_call_answers_for_the_body_it_selects() {
    let main = "fn go[Q: Queue](q: Q) -> int {\n    q.open()\n}\n\n\
                fn main() {\n    let b = Bag { xs: [1] }\n    print(\"{go(b)}\")\n}\n";
    let src = format!("{QUEUE}{DEFAULT}{main}");
    let want = one("`Bag`", "go(b)", "channel[Self](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = format!("{QUEUE}{OWN}{main}");
    assert_eq!(refusals(&src), vec![], "{src}");
}

/// The callee's own parameter sits inside a pair that a trait call carries.
/// The refusal names the type the caller picked.
#[test]
fn a_pair_a_trait_call_carries_is_answered_by_the_caller() {
    let decls = "trait Maker {\n    fn make[T](self, take x: T) -> channel[T]\n}\n\n\
                 struct One {\n    n: int,\n}\n\n\
                 impl Maker for One {\n    fn make[T](self, take x: T) -> channel[T] {\n        \
                 channel[T](1)\n    }\n}\n\n\
                 fn go[M: Maker, U](m: M, take x: U) -> int {\n    \
                 let ch = m.make(take (1, x))\n    ch.close()\n    1\n}\n\n";
    let main = |value: &str| {
        format!("{decls}fn main() {{\n    print(\"{{go(One {{ n: 1 }}, take {value})}}\")\n}}\n")
    };
    let src = main("[1]");
    let want = one("`List[i32]`", "go(One { n: 1 }, take [1])", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = main("2");
    assert_eq!(refusals(&src), vec![], "{src}");
}

#[test]
fn a_dyn_cast_answers_for_the_body_it_selects() {
    let main = "fn main() {\n    let b = Bag { xs: [1] }\n    let q = b as dyn Queue\n    \
                print(\"{q.open()}\")\n}\n";
    let src = format!("{QUEUE}{DEFAULT}{main}");
    let want = one("`Bag`", "b as dyn Queue", "channel[Self](1)");
    assert_eq!(refusals(&src), want, "{src}");
    let src = format!("{QUEUE}{OWN}{main}");
    assert_eq!(refusals(&src), vec![], "{src}");
}

/// A function that calls itself with a bigger type asks a finite number of
/// questions.
#[test]
fn a_type_that_grows_at_every_call_ends() {
    let decls = format!(
        "{BOX}fn grow[T](n: int, x: T) -> int {{\n    if n == 0 {{\n        return 0\n    }}\n    \
         let ch = channel[T](1)\n    ch.close()\n    grow(n - 1, Box {{ v: x }})\n}}\n\n"
    );
    let main =
        |value: &str| format!("{decls}fn main() {{\n    print(\"{{grow(2, {value})}}\")\n}}\n");
    let src = main("1");
    assert_eq!(refusals(&src), vec![], "{src}");
    let src = main("[1]");
    let want = one("`List[i32]`", "grow(2, [1])", "channel[T](1)");
    assert_eq!(refusals(&src), want, "{src}");
}

/// More nominal layers than the pass keeps by name are still answered.
#[test]
fn a_deep_type_is_answered_for_what_it_holds() {
    let deep = |inner: &str| (0..12).fold(inner.to_string(), |v, _| format!("Box {{ v: {v} }}"));
    let decls = format!("{BOX}{MK}");
    let src = with_main(&decls, &format!("mk(take {})", deep("1")));
    assert_eq!(refusals(&src), vec![], "{src}");
    let src = with_main(&decls, &format!("mk(take {})", deep("[1]")));
    assert_eq!(refusals(&src).len(), 1, "{src}");
}

/// The constructor written out is refused by itself, once, as before.
#[test]
fn a_constructor_written_out_is_refused_where_it_stands() {
    let src = "fn main() {\n    let ch = channel[List[int]](1)\n    ch.close()\n}\n";
    assert_eq!(refusals(src), one("`List[int]`", "List[int]", ""), "{src}");
}

#[test]
fn a_byte_list_is_pointed_to_the_working_example() {
    let src = with_main(MK, "mk(take \"sample\".bytes())");
    let tc = check(&src);
    let d = tc.diagnostics.first().expect("one refusal");
    assert!(
        d.notes.iter().any(|n| n.contains("chan_bytes_after_join")),
        "{d:?}"
    );
}
