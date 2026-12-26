//! Engine tests: method resolution order, receiver modes, enum
//! variants, trait default bodies, and the closed cast set — the
//! positive halves whose negatives live in `method_diagnostics.rs`.

use wolf_sema::check::{BodyResult, Dispatch, TypedBody};
use wolf_sema::{
    AliasTable, MemoryLoader, Typecheck, resolve_package_with, typecheck_package_with,
};

fn check_files(files: &[(&[&str], &str, &str)]) -> Typecheck {
    let mut ml = MemoryLoader::new("s17");
    for (m, n, s) in files {
        ml.add_file(m, n, s);
    }
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics.is_empty(),
        "inputs resolve clean: {:?}",
        res.diagnostics
    );
    typecheck_package_with(&res.package, true)
}

fn check_one(src: &str) -> Typecheck {
    check_files(&[(&[], "main.lu", src)])
}

fn assert_clean(tc: &Typecheck) {
    assert!(tc.not_yet.is_empty(), "not-yet: {:?}", tc.not_yet);
    assert!(tc.diagnostics.is_empty(), "diags: {:?}", tc.diagnostics);
}

fn body<'a>(tc: &'a Typecheck, name: &str) -> &'a TypedBody {
    tc.bodies
        .iter()
        .find_map(|b| match (b.body.name == name, &b.result) {
            (true, BodyResult::Checked(tb)) => Some(tb),
            _ => None,
        })
        .unwrap_or_else(|| panic!("body `{name}` checked"))
}

// ------------------------------------------------ method resolution ----

#[test]
fn inherent_method_call_types_and_dispatches() {
    let tc = check_one(
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn dist(self) -> int {\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    let p = P { x: 3 }\n    let d = p.dist()\n    d\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    assert_eq!(tb.local_type("d").as_deref(), Some("int"));
    assert!(
        tb.dispatch
            .iter()
            .any(|(_, d)| matches!(d, Dispatch::Inherent { method, .. } if method == "dist")),
        "{:?}",
        tb.dispatch
    );
}

#[test]
fn trait_method_in_scope_dispatches() {
    let tc = check_one(
        "trait Show {\n    fn show(self) -> str\n}\n\n\
         struct P {\n    x: int,\n}\n\n\
         impl Show for P {\n    fn show(self) -> str {\n        \"p {self.x}\"\n    }\n}\n\n\
         fn main() -> !int {\n    let p = P { x: 1 }\n    print(p.show())\n    0\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    assert!(
        tb.dispatch.iter().any(|(_, d)| matches!(
            d,
            Dispatch::Trait { name, method, dyn_call: false, .. }
                if name == "Show" && method == "show"
        )),
        "{:?}",
        tb.dispatch
    );
}

#[test]
fn inherent_shadows_trait_method() {
    // Resolution order is fixed: the type's own impl wins; no
    // ambiguity report.
    let tc = check_one(
        "trait Speak {\n    fn speak(self) -> str\n}\n\n\
         struct Dog {\n    id: int,\n}\n\n\
         impl Dog {\n    fn speak(self) -> str {\n        \"woof\"\n    }\n}\n\n\
         impl Speak for Dog {\n    fn speak(self) -> str {\n        \"trait woof\"\n    }\n}\n\n\
         fn main() -> !int {\n    let d = Dog { id: 1 }\n    print(d.speak())\n    0\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    assert!(
        tb.dispatch
            .iter()
            .any(|(_, d)| matches!(d, Dispatch::Inherent { method, .. } if method == "speak")),
        "inherent wins: {:?}",
        tb.dispatch
    );
}

#[test]
fn moded_receivers_follow_the_declaration() {
    let tc = check_one(
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn bump(mut self) -> int {\n        self.x += 1\n        self.x\n    }\n\n    \
         fn done(take self) -> int {\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    var p = P { x: 1 }\n    let a = (mut p).bump()\n    \
         let b = (take p).done()\n    a + b\n}\n",
    );
    assert_clean(&tc);
}

#[test]
fn archetype_receiver_resolves_through_bounds() {
    let tc = check_one(
        "trait Show {\n    fn show(self) -> str\n}\n\n\
         fn describe[T: Show](v: T) -> str {\n    v.show()\n}\n\n\
         struct P {\n    x: int,\n}\n\n\
         impl Show for P {\n    fn show(self) -> str {\n        \"p\"\n    }\n}\n\n\
         fn main() -> !int {\n    print(describe(P { x: 1 }))\n    0\n}\n",
    );
    assert_clean(&tc);
}

#[test]
fn dyn_receiver_dispatches_by_name() {
    // Static and dyn calls resolve identically; the body checks even
    // though nothing constructs the object here.
    let tc = check_one(
        "trait Show {\n    fn show(self) -> str\n}\n\n\
         fn render(s: dyn Show) -> str {\n    s.show()\n}\n\n\
         fn main() -> !int {\n    0\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "render");
    assert!(
        tb.dispatch
            .iter()
            .any(|(_, d)| matches!(d, Dispatch::Trait { dyn_call: true, .. })),
        "{:?}",
        tb.dispatch
    );
}

#[test]
fn associated_function_calls_on_the_type() {
    let tc = check_one(
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn origin() -> P {\n        P { x: 0 }\n    }\n}\n\n\
         fn main() -> !int {\n    let p = P.origin()\n    p.x\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    assert_eq!(tb.local_type("p").as_deref(), Some("P"));
}

#[test]
fn trait_default_body_uses_self_methods() {
    let tc = check_one(
        "trait Greeter {\n    fn name(self) -> str\n\n    \
         fn greet(self) -> str {\n        \"hi {self.name()}\"\n    }\n}\n\n\
         struct P {\n    x: int,\n}\n\n\
         impl Greeter for P {\n    fn name(self) -> str {\n        \"p\"\n    }\n}\n\n\
         fn main() -> !int {\n    let p = P { x: 1 }\n    print(p.greet())\n    0\n}\n",
    );
    assert_clean(&tc);
}

// ------------------------------------------------------ enum variants --

#[test]
fn enum_construction_and_match() {
    let tc = check_one(
        "enum Color {\n    Red,\n    Green,\n    Rgb(int, int, int),\n}\n\n\
         fn main() -> !int {\n    let c = Color.Rgb(1, 2, 3)\n    \
         let v = match c {\n        Red => 0,\n        Green => 1,\n        \
         Rgb(r, _, _) => r,\n    }\n    v\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    assert_eq!(tb.local_type("c").as_deref(), Some("Color"));
    assert!(
        tb.matches.iter().any(|&(_, exhaustive)| exhaustive),
        "{:?}",
        tb.matches
    );
}

// --------------------------------------------------------- open rows ---

#[test]
fn open_row_admits_new_tags_and_rest_arm_consumes() {
    // The Roc growing-tag-union bar: the producer raises a tag its
    // open row never lists, and the rest-arm consumer compiles
    // untouched.
    let tc = check_one(
        "fn probe(n: int) -> int ! {Io(int), ..} {\n    \
         if n < 0 {\n        return Weird\n    }\n    \
         if n == 0 {\n        return Io(4)\n    }\n    n\n}\n\n\
         fn main() -> !int {\n    let v = probe(3) else |err| {\n        \
         match err {\n            Io(_) => 1,\n            _ => 0,\n        }\n    }\n    v\n}\n",
    );
    assert_clean(&tc);
}

// ----------------------------------------------------------- casts -----

#[test]
fn cast_set_recorded() {
    use wolf_sema::check::CastKind;
    let tc = check_one(
        "type Meters = distinct int\n\n\
         fn main() -> !int {\n    let a = 3 as i64\n    \
         let m = 7 as Meters\n    let back = m as int\n    let _ = a\n    back\n}\n",
    );
    assert_clean(&tc);
    let tb = body(&tc, "main");
    let kinds: Vec<CastKind> = tb.casts.iter().map(|&(_, _, _, k)| k).collect();
    assert!(kinds.contains(&CastKind::Numeric), "{kinds:?}");
    assert!(kinds.contains(&CastKind::Adapter), "{kinds:?}");
}

// ------------------------------------------------ warnings-only bodies --

#[test]
fn unreachable_arm_warns_but_body_checks() {
    let tc = check_one(
        "fn main() -> !int {\n    let b = true\n    \
         let v = match b {\n        true => 1,\n        false => 2,\n        _ => 3,\n    }\n    v\n}\n",
    );
    assert!(tc.not_yet.is_empty(), "{:?}", tc.not_yet);
    assert!(!tc.has_errors(), "{:?}", tc.diagnostics);
    let warn: Vec<_> = tc
        .diagnostics
        .iter()
        .filter(|d| d.severity == wolf_diag::Severity::Warning)
        .collect();
    assert_eq!(warn.len(), 1, "{:?}", tc.diagnostics);
    let tb = body(&tc, "main");
    assert_eq!(tb.warnings.len(), 1);
}

// ------------------------------------------ wolf-lang#269: to_int (#263) --

/// `str.to_int()` is in the builtin set: a program built on it checks
/// fully — the `int ! {parse}` row propagates through `?` and
/// defaults through `else` with the existing machinery.
#[test]
fn to_int_is_in_the_builtin_set() {
    let tc = check_one(
        "fn parse(s: str) -> !int { s.to_int() }\n\
         \n\
         fn main() -> !int {\n\
         let a = \"7\".to_int()?\n\
         let b = \"x\".to_int() else 0\n\
         let c = parse(\"3\") else 0\n\
         a + b + c\n\
         }\n",
    );
    assert_clean(&tc);
    let names: Vec<_> = body(&tc, "main")
        .dispatch
        .iter()
        .filter_map(|(_, d)| match d {
            Dispatch::Inherent { ty, method } if ty == "str" => Some(method.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["to_int", "to_int"]);
}

/// wolf-lang#263's first half: the refusal for a `str` method outside
/// the set NAMES the method. The siblings the interpreter does not
/// serve either (`to_float`, `to_bool`) are exactly the shape a
/// reader meets next.
#[test]
fn a_str_method_outside_the_set_is_std_str_s() {
    // wolf-lang#409 (`[type.method.root]`) retired #263's not-yet here: a `str`
    // method the builtins do not answer is `std.str`'s, so with no std
    // root configured the call is E0301 naming the home module — an
    // error about the build, not a construct the checker cannot read.
    for (m, src) in [
        (
            "to_float",
            "fn main() -> !int {\n    let x = \"3.5\".to_float() else 0.0\n    0\n}\n",
        ),
        (
            "to_bool",
            "fn main() -> !int {\n    let x = \"true\".to_bool() else false\n    0\n}\n",
        ),
    ] {
        let tc = check_one(src);
        assert!(tc.not_yet.is_empty(), "{m}: {:?}", tc.not_yet);
        assert!(
            tc.diagnostics.iter().any(|d| d.code == "E0301"),
            "{m}: {:?}",
            tc.diagnostics
        );
        let d = tc
            .diagnostics
            .iter()
            .find(|d| d.code == "E0301")
            .expect("checked above");
        assert_eq!(
            d.message,
            format!("`{m}` is not a builtin method of `str`"),
            "the refusal names the method"
        );
        let span = d.span();
        let named = &src[span.lo as usize..span.hi as usize];
        assert_eq!(named, m, "the span is the method name: {named}");
    }
}

// ------------------------------ wolf-lang#272: interpolation holes (#268) --

/// `[type.interp.value]`: every value both machines render the same
/// bytes for checks as a hole — a struct, a tuple, a `List`, a `!T`,
/// a caught row, an enum variant. The book's largest one-machine
/// family was the refusal these used to meet.
#[test]
fn interpolation_holes_accept_the_rendered_kinds() {
    let tc = check_one(
        "struct Doc { title: str, words: int }\n\
         enum Shape { Dot, Line(int) }\n\
         fn half(n: int) -> int ! {odd} {\n\
         if n % 2 == 1 { return odd }\n\
         n / 2\n\
         }\n\
         fn main() -> !int {\n\
         let d = Doc { title: \"regions\", words: 900 }\n\
         let t = (1, \"two\")\n\
         var xs = List[int]()\n\
         (mut xs).push(1)\n\
         let h = half(3)\n\
         let e = half(5) else |err| { print(\"{err}\"); 0 }\n\
         let l = Shape.Line(4)\n\
         print(\"{d} {t} {xs} {h} {e} {l}\")\n\
         0\n\
         }\n",
    );
    assert!(tc.not_yet.is_empty(), "not-yet: {:?}", tc.not_yet);
    // `h` is the sole unhandled result. `err` is a caught tag and `e`
    // is the handled value, so neither may acquire this warning.
    let [d] = tc.diagnostics.as_slice() else {
        panic!("expected only W0605 on h: {:?}", tc.diagnostics);
    };
    assert_eq!(d.code, "W0605");
    assert_eq!(d.severity, wolf_diag::Severity::Warning);
    assert_eq!((d.span().lo, d.span().hi), (368, 369));
    let [producer] = d.secondary.as_slice() else {
        panic!("expected the call to half(3): {d:?}");
    };
    assert_eq!((producer.span.lo, producer.span.hi), (268, 275));
    assert_eq!(producer.label, "this call produced the result");
}

/// `[type.interp.none]`: a value with no promised rendering refuses
/// BY NAME — a channel, a proc, a scope — and so does the shared tier,
/// each with its own reason, never the old blanket "non-primitive".
#[test]
fn interpolation_holes_refuse_unrendered_kinds_by_name() {
    for (src, want) in [
        (
            "fn main() -> !int {\n    let c = channel[int](1)\n    print(\"{c}\")\n    0\n}\n",
            "string interpolation of a value with no promised rendering",
        ),
        (
            "fn main() -> !int {\n    let p = Pool[int]()\n    print(\"{p}\")\n    0\n}\n",
            "string interpolation of a shared-tier value",
        ),
    ] {
        let tc = check_one(src);
        assert_eq!(tc.not_yet.len(), 1, "{src}: {:?}", tc.not_yet);
        assert!(
            tc.not_yet[0].construct.starts_with(want),
            "{src}: {}",
            tc.not_yet[0].construct
        );
    }
}
