//! wolf-lang#1194, wolf-lang#1203 (`[type.fn.value]`): which closure
//! captures and answers the machines copy whole (`wolf_mem::closure_copies`).
//!
//! A capture rooted at the caller's value — a `read` or `mut` parameter, or a
//! binding that holds a `read` parameter's value — whose type can reach
//! shared storage is listed; a capture of a value the building frame owns, a
//! `Copy` capture and a `shared` one are not. A closure whose answer may be a
//! piece of a capture is listed; one whose answer is fresh or `Copy` is not,
//! and neither is a fallible closure. A package that builds no capturing
//! closure lists nothing and lowers nothing.

use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

/// The facts for `src`, as `(closure source text, the captures copied, the
/// answer copied)`, in source order.
fn facts(src: &str) -> Vec<(String, Vec<String>, bool)> {
    let mut ml = MemoryLoader::new("facts");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    let tc = typecheck_package_with(&res.package, true);
    assert!(
        !tc.has_errors(),
        "inputs typecheck clean: {:?}",
        tc.diagnostics
    );
    let mem = wolf_mem::check_package(&res.package, &tc);
    assert!(
        !mem.diagnostics
            .iter()
            .any(|d| d.severity == wolf_diag::Severity::Error),
        "inputs are mem-clean: {:?}",
        mem.diagnostics
    );
    let cc = wolf_mem::closure_copies(&res.package, &tc);
    let text = |sp: wolf_span::Span| src[sp.lo as usize..sp.hi as usize].to_string();
    let mut spans: Vec<wolf_span::Span> = cc
        .captures
        .iter()
        .map(|(sp, _)| *sp)
        .chain(cc.answers.iter().copied())
        .collect();
    spans.sort_by_key(|sp| sp.lo);
    spans.dedup();
    spans
        .into_iter()
        .map(|sp| {
            let mut caps: Vec<String> = cc
                .captures
                .iter()
                .filter(|(s, _)| *s == sp)
                .flat_map(|(_, n)| n.iter().cloned())
                .collect();
            caps.sort();
            (text(sp), caps, cc.copies_answer(sp))
        })
        .collect()
}

#[test]
fn a_capture_of_the_callers_value_is_copied() {
    let got = facts(
        "fn lent(xs: List[int]) -> fn() -> int {\n    fn() xs.len\n}\n\
         fn owned(take ys: List[int]) -> fn() -> int {\n    fn() ys.len\n}\n\
         fn scalar(n: int) -> fn() -> int {\n    fn() n + 1\n}\n\
         fn main() -> !int {\n    \
             let f = lent([1])\n    \
             let g = owned(take [2])\n    \
             let h = scalar(3)\n    \
             print(\"{f()} {g()} {h()}\")\n    \
             0\n\
         }\n",
    );
    assert_eq!(
        got,
        vec![("fn() xs.len".to_string(), vec!["xs".to_string()], false)],
        "only the `read` parameter's list is listed"
    );
}

#[test]
fn an_answer_that_is_a_piece_of_a_capture_is_copied() {
    let got = facts(
        "fn first(take rows: List[List[int]]) -> fn() -> List[int] {\n    fn() rows[0]\n}\n\
         fn fresh(take rows: List[List[int]]) -> fn() -> List[int] {\n    fn() [rows.len]\n}\n\
         fn count(take rows: List[List[int]]) -> fn() -> int {\n    fn() rows[0].len\n}\n\
         fn main() -> !int {\n    \
             let a = first(take [[1]])\n    \
             let b = fresh(take [[2]])\n    \
             let c = count(take [[3]])\n    \
             print(\"{a().len} {b().len} {c()}\")\n    \
             0\n\
         }\n",
    );
    assert_eq!(
        got,
        vec![("fn() rows[0]".to_string(), Vec::<String>::new(), true)],
        "only the closure answering its capture's piece is listed"
    );
}

#[test]
fn a_return_of_a_captured_piece_is_copied_and_not_refused() {
    let got = facts(
        "fn first(xs: List[List[int]]) -> fn() -> List[int] {\n    \
             fn() {\n        return xs[0]\n    }\n\
         }\n\
         fn main() -> !int {\n    \
             let f = first([[1, 2]])\n    \
             print(\"{f().len}\")\n    \
             0\n\
         }\n",
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, vec!["xs".to_string()]);
    assert!(got[0].2, "the `return`'s answer is copied");
}

#[test]
fn a_package_without_capturing_closures_lists_nothing() {
    let got = facts(
        "fn twice(f: fn(int) -> int, n: int) -> int { f(f(n)) }\n\
         fn main() -> !int {\n    \
             print(\"{twice(fn(n: int) n + 1, 1)}\")\n    \
             0\n\
         }\n",
    );
    assert!(got.is_empty(), "{got:?}");
}
