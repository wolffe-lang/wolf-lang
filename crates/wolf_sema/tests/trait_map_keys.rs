//! The closed Map key rule follows the implementation a trait call
//! selects. A default body's `Map[Self, _]` binds the caller's type at
//! the call, the operator or the `as dyn` cast that selected it; an
//! override that builds no Map adds nothing, whichever spelling reached it.

use wolf_sema::{
    AliasTable, MemoryLoader, Typecheck, resolve_package_with, typecheck_package_with,
};

fn check(src: &str) -> Typecheck {
    let mut ml = MemoryLoader::new("trait_map_keys");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics.is_empty(),
        "inputs resolve clean: {:?}",
        res.diagnostics
    );
    typecheck_package_with(&res.package, true)
}

/// (headline, source under the primary span) for every diagnostic, each
/// of which must be E0418.
fn refusals(src: &str) -> Vec<(String, String)> {
    let tc = check(src);
    assert!(tc.not_yet.is_empty(), "not-yet: {:?}\n{src}", tc.not_yet);
    tc.diagnostics
        .iter()
        .map(|d| {
            assert_eq!(d.code.as_str(), "E0418", "{d:?}\n{src}");
            let s = d.primary.span;
            (
                d.message.clone(),
                src[s.lo as usize..s.hi as usize].to_string(),
            )
        })
        .collect()
}

fn key_refused_at(site: &str) -> Vec<(String, String)> {
    vec![("`Key` cannot be a `Map` key".to_string(), site.to_string())]
}

const EQ: &str = "trait Eq {\n    fn eq(self, other: Self) -> bool {\n        \
                  let entries = Map[Self, bool]()\n        entries.len == 0\n    }\n}\n\n\
                  struct Key { value: f64 }\n\n";
const EQ_DEFAULT: &str = "impl Eq for Key {}\n\n";
const EQ_OVERRIDE: &str = "impl Eq for Key {\n    fn eq(self, other: Self) -> bool { true }\n}\n\n";

/// Every spelling that reaches `Eq.eq` for a `Key`, and the text a
/// refusal of the default points at.
const SPELLINGS: &[(&str, &str)] = &[
    (
        "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value == value}\")\n}\n",
        "value == value",
    ),
    (
        "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value != value}\")\n}\n",
        "value != value",
    ),
    (
        "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{Eq.eq(value, value)}\")\n}\n",
        "Eq.eq(value, value)",
    ),
    (
        "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value.eq(value)}\")\n}\n",
        "value.eq(value)",
    ),
    (
        "fn decide[T: Eq](a: T, b: T) -> bool { a == b }\n\n\
         fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{decide(value, value)}\")\n}\n",
        "decide(value, value)",
    ),
    (
        "fn decide[T: Eq](a: T, b: T) -> bool { Eq.eq(a, b) }\n\n\
         fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{decide(value, value)}\")\n}\n",
        "decide(value, value)",
    ),
    (
        "fn decide[T: Eq](a: T, b: T) -> bool { a.eq(b) }\n\n\
         fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{decide(value, value)}\")\n}\n",
        "decide(value, value)",
    ),
    (
        "fn decide[T: Eq](a: T, b: T) -> bool { a == b }\n\n\
         fn forward[U: Eq](a: U) -> bool { decide(a, a) }\n\n\
         fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{forward(value)}\")\n}\n",
        "forward(value)",
    ),
];

#[test]
fn a_selected_default_binds_self_where_it_is_selected() {
    for (main, site) in SPELLINGS {
        let src = format!("{EQ}{EQ_DEFAULT}{main}");
        assert_eq!(refusals(&src), key_refused_at(site), "{src}");
    }
}

#[test]
fn an_override_without_a_map_inherits_nothing_from_the_default() {
    for (main, _) in SPELLINGS {
        let src = format!("{EQ}{EQ_OVERRIDE}{main}");
        assert_eq!(refusals(&src), vec![], "{src}");
    }
}

const PROBE: &str = "trait Probe {\n    fn probe(self) -> bool {\n        \
                     let entries = Map[Self, bool]()\n        entries.len == 0\n    }\n}\n\n\
                     struct Key { value: f64 }\n\n";
const DYN_MAIN: &str = "fn main() {\n    let value = Key { value: 1.5 }\n    \
                        let shown = value as dyn Probe\n    print(\"{shown.probe()}\")\n}\n";

/// A trait object's implementation is chosen where the object is made,
/// so the cast answers for every method a later call may reach.
#[test]
fn a_dyn_cast_selects_the_implementation() {
    let src = format!("{PROBE}impl Probe for Key {{}}\n\n{DYN_MAIN}");
    assert_eq!(
        refusals(&src),
        key_refused_at("value as dyn Probe"),
        "{src}"
    );
    let src = format!(
        "{PROBE}impl Probe for Key {{\n    fn probe(self) -> bool {{ true }}\n}}\n\n{DYN_MAIN}"
    );
    assert_eq!(refusals(&src), vec![], "{src}");
}

const CHAIN: &str = "trait Probe {\n    fn probe(self) -> bool { self.inner() }\n\n    \
                     fn inner(self) -> bool {\n        let entries = Map[Self, bool]()\n        \
                     entries.len == 0\n    }\n}\n\nstruct Key { value: f64 }\n\n";
const CHAIN_MAIN: &str =
    "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value.probe()}\")\n}\n";

/// One default calling another on `Self` selects the second per method:
/// overriding either link breaks the chain to the Map.
#[test]
fn a_default_reached_through_another_default_is_selected_per_method() {
    let src = format!("{CHAIN}impl Probe for Key {{}}\n\n{CHAIN_MAIN}");
    assert_eq!(refusals(&src), key_refused_at("value.probe()"), "{src}");
    for imp in [
        "impl Probe for Key {\n    fn inner(self) -> bool { true }\n}\n\n",
        "impl Probe for Key {\n    fn probe(self) -> bool { true }\n}\n\n",
    ] {
        let src = format!("{CHAIN}{imp}{CHAIN_MAIN}");
        assert_eq!(refusals(&src), vec![], "{src}");
    }
}

/// A default that dispatches back to itself through `Self` resolves to a
/// finite answer.
#[test]
fn a_self_recursive_default_terminates() {
    let src = "trait Eq {\n    fn eq(self, other: Self) -> bool {\n        \
               if false {\n            return self == other\n        }\n        \
               let entries = Map[Self, bool]()\n        entries.len == 0\n    }\n}\n\n\
               struct Key { value: f64 }\n\nimpl Eq for Key {}\n\n\
               fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value == value}\")\n}\n";
    assert_eq!(refusals(src), key_refused_at("value == value"), "{src}");
}

/// A blanket impl is selected like any other: its own method answers
/// with its parameter bound to the caller's type.
#[test]
fn a_blanket_impl_selects_its_own_method_or_the_default() {
    let main =
        "fn main() {\n    let value = Key { value: 1.5 }\n    print(\"{value.probe()}\")\n}\n";
    let src = format!("{PROBE}impl[T] Probe for T {{}}\n\n{main}");
    assert_eq!(refusals(&src), key_refused_at("value.probe()"), "{src}");
    let src = format!(
        "{PROBE}impl[T] Probe for T {{\n    fn probe(self) -> bool {{ true }}\n}}\n\n{main}"
    );
    assert_eq!(refusals(&src), vec![], "{src}");
    // No default here, so only the selected impl's own body can answer.
    let src = format!(
        "trait Probe {{\n    fn probe(self) -> bool\n}}\n\nstruct Key {{ value: f64 }}\n\n\
         impl[T] Probe for T {{\n    fn probe(self) -> bool {{\n        \
         let entries = Map[T, bool]()\n        entries.len == 0\n    }}\n}}\n\n{main}"
    );
    assert_eq!(refusals(&src), key_refused_at("value.probe()"), "{src}");
}

/// The default's requirement is a key requirement, not a ban: a selected
/// `Self` that is one of the four keys is admitted.
#[test]
fn a_default_selected_for_a_key_type_is_admitted() {
    let src = format!(
        "{PROBE}impl Probe for int {{}}\n\n\
         fn main() {{\n    let n: int = 3\n    print(\"{{n.probe()}}\")\n}}\n"
    );
    assert_eq!(refusals(&src), vec![], "{src}");
}
