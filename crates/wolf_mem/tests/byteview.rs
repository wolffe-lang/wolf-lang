//! wolf-lang#927 — the byte-view LEND verdicts (wolf-lang#86), asserted directly
//! rather than through their two consumers.
//!
//! Soundness rests on exactly one of the three answers:
//! [`Lend::Lendable`] is what makes `wolf_wir::lower` hand a callee the
//! caller's `{ptr, len}` instead of a copy, so its whitelist is the
//! thing that must never grow by accident. `Opaque` is the pre-s89
//! behaviour (materialize) and is always safe. A PROVABLE escape
//! materialized too and was W1004 until wolf-lang#387 retired both the
//! verdict and the warning (`5d0d3ac` — E1015 refused it through `04daf40`); it only
//! ever improves a diagnostic. These tests pin the boundary from
//! both sides: the seven read positions of the lowering comment on
//! one side, and the shapes that must NOT be lendable on the other.

use wolf_mem::byteview::{Lend, Lender};
use wolf_sema::sig::{FnSig, ItemSig};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

/// The verdict for parameter `ix` of the named function in `src`.
fn lend(src: &str, name: &str, ix: usize) -> Lend {
    let mut ml = MemoryLoader::new("lend");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        !res.diagnostics
            .iter()
            .any(|d| d.severity == wolf_diag::Severity::Error),
        "input resolves clean: {:?}",
        res.diagnostics
    );
    let tc = typecheck_package_with(&res.package, true);
    assert!(!tc.has_errors(), "input types clean: {:?}", tc.diagnostics);
    let sig: &FnSig = tc
        .sigs
        .modules
        .iter()
        .flat_map(|m| m.iter())
        .find_map(|(n, s)| match s {
            ItemSig::Fn(f) if n == name => Some(f),
            _ => None,
        })
        .expect("the named function");
    let lender = Lender::new(&res.package, &tc.sigs);
    lender.param(sig, ix)
}

fn lendable(src: &str, name: &str, ix: usize) {
    assert_eq!(lend(src, name, ix), Lend::Lendable, "expected a lend");
}

fn opaque(src: &str, name: &str, ix: usize) {
    assert_eq!(lend(src, name, ix), Lend::Opaque, "expected a materialize");
}

// ------------------------------- the seven read positions (lendable) ----

#[test]
fn iteration_is_lendable() {
    lendable(
        "fn f(bs: List[byte]) -> int {\n    \
             var n = 0\n    \
             for b in bs { n = n + b }\n    \
             n\n\
         }\n",
        "f",
        0,
    );
}

#[test]
fn indexing_is_lendable() {
    lendable(
        "fn f(bs: List[byte], i: int) -> int { bs[i] as int }\n",
        "f",
        0,
    );
}

#[test]
fn the_len_field_is_lendable() {
    lendable("fn f(bs: List[byte]) -> int { bs.len }\n", "f", 0);
}

#[test]
fn the_query_family_is_lendable() {
    for body in [
        "bs.count()",
        "if bs.is_empty() { 0 } else { 1 }",
        "(bs.get(0) else 0 as byte) as int",
        "(bs.first() else 0 as byte) as int",
        "(bs.last() else 0 as byte) as int",
    ] {
        lendable(
            &format!("fn f(bs: List[byte]) -> int {{ {body} }}\n"),
            "f",
            0,
        );
    }
}

#[test]
fn an_index_expression_over_the_view_is_still_lendable() {
    // The INDEX is walked; only the receiver is the view.
    lendable(
        "fn f(bs: List[byte]) -> int { bs[bs.len - 1] as int }\n",
        "f",
        0,
    );
}

#[test]
fn a_re_lend_into_a_lendable_parameter_is_lendable() {
    lendable(
        "fn inner(bs: List[byte]) -> int { bs.len }\n\
         fn f(bs: List[byte]) -> int { inner(bs) }\n",
        "f",
        0,
    );
}

#[test]
fn a_self_recursive_walk_is_lendable() {
    // The cycle is the greatest fixed point: re-lending a view to
    // yourself adds no use, so it cannot turn a whitelist into an
    // escape — and assuming otherwise would cost the optimization on
    // every recursive byte walk, which is most of them.
    lendable(
        "fn sum(bs: List[byte], i: int) -> int {\n    \
             if i >= bs.len { return 0 }\n    \
             bs[i] + sum(bs, i + 1)\n\
         }\n",
        "sum",
        0,
    );
}

#[test]
fn a_mutually_recursive_walk_is_lendable() {
    lendable(
        "fn evens(bs: List[byte], i: int) -> int {\n    \
             if i >= bs.len { return 0 }\n    \
             bs[i] + odds(bs, i + 1)\n\
         }\n\
         fn odds(bs: List[byte], i: int) -> int {\n    \
             if i >= bs.len { return 0 }\n    \
             evens(bs, i + 1)\n\
         }\n",
        "evens",
        0,
    );
}

#[test]
fn a_recursive_walk_that_escapes_still_escapes() {
    // The cycle assumption is about the LOOP, not about the body: a
    // use that outlives the call is still found.
    opaque(
        "fn walk(bs: List[byte], i: int) -> List[byte] {\n    \
             if i >= bs.len { return bs }\n    \
             walk(bs, i + 1)\n\
         }\n",
        "walk",
        0,
    );
}

#[test]
fn two_parameters_lend_independently() {
    let src = "fn f(bs: List[byte], p: List[byte], n: int) -> int { bs[0] + p.len + n }\n";
    lendable(src, "f", 0);
    lendable(src, "f", 1);
    // A non-List parameter is never a lend candidate.
    opaque(src, "f", 2);
}

// ------------------- provable escapes (materialize; W1004 retired, #387) ----

#[test]
fn returning_the_parameter_escapes() {
    opaque("fn f(bs: List[byte]) -> List[byte] { bs }\n", "f", 0);
}

#[test]
fn an_explicit_return_escapes() {
    opaque(
        "fn f(bs: List[byte], n: int) -> List[byte] {\n    \
             if n > 0 { return bs }\n    \
             bs\n\
         }\n",
        "f",
        0,
    );
}

#[test]
fn a_branch_tail_escapes() {
    opaque(
        "fn f(bs: List[byte], n: int) -> List[byte] {\n    \
             if n > 0 { bs } else { bs }\n\
         }\n",
        "f",
        0,
    );
}

#[test]
fn a_transitive_escape_is_an_escape() {
    opaque(
        "fn keep(bs: List[byte]) -> List[byte] { bs }\n\
         fn f(bs: List[byte]) -> List[byte] { keep(bs) }\n",
        "f",
        0,
    );
}

#[test]
fn an_assignment_away_escapes() {
    opaque(
        "fn f(bs: List[byte]) -> int {\n    \
             var out = List[byte]()\n    \
             out = bs\n    \
             out.len\n\
         }\n",
        "f",
        0,
    );
}

// ------------------------------------------ outside the surface (opaque) ----

#[test]
fn a_take_parameter_is_never_a_lend() {
    // Declared ownership transfer: refused at the signature, not per
    // call site.
    opaque("fn f(take bs: List[byte]) -> int { bs.len }\n", "f", 0);
}

#[test]
fn a_mut_parameter_is_never_a_lend() {
    opaque(
        "fn f(mut bs: List[byte]) { (mut bs).push(1 as byte) }\n",
        "f",
        0,
    );
}

#[test]
fn a_non_byte_list_is_never_a_lend() {
    opaque("fn f(bs: List[str]) -> int { bs.len }\n", "f", 0);
}

#[test]
fn a_builtin_consumer_materializes() {
    // `str_from_utf8` takes a real list; modelling the builtins is the
    // std facade's job, so the caller materializes.
    opaque(
        "fn f(bs: List[byte]) -> str { str_from_utf8(bs) else \"X\" }\n",
        "f",
        0,
    );
}

#[test]
fn a_local_rebinding_of_the_name_materializes() {
    // Shadowing is a refusal, not a puzzle: below the rebind the name
    // means a different value.
    opaque(
        "fn f(bs: List[byte]) -> int {\n    \
             let n = bs.len\n    \
             let bs = List[byte]()\n    \
             n + bs.len\n\
         }\n",
        "f",
        0,
    );
}

#[test]
fn binding_the_parameter_to_a_local_materializes() {
    // The local is an ordinary `List[byte]` value from here on, and this
    // analysis does not follow it — so the caller materializes, which
    // is what the local's type promised anyway.
    opaque(
        "fn f(bs: List[byte]) -> int {\n    \
             let q = bs\n    \
             q.len\n\
         }\n",
        "f",
        0,
    );
}

#[test]
fn a_re_lend_into_an_opaque_parameter_materializes() {
    // Opacity is transitive in the same direction the lend is: the hop
    // cannot promise more than the callee it hands the view to.
    opaque(
        "fn inner(bs: List[byte]) -> str { str_from_utf8(bs) else \"X\" }\n\
         fn f(bs: List[byte]) -> int { inner(bs).len }\n",
        "f",
        0,
    );
}

#[test]
fn the_len_field_is_the_only_field_a_view_has() {
    // `bs.len` is a read position; any OTHER member on the parameter is
    // outside the modelled surface and materializes rather than
    // guessing.
    lendable("fn f(bs: List[byte]) -> int { bs.len }\n", "f", 0);
}

// ---------------------------------------- the nine std.bytes functions ----

/// wolf-lang#927 measured "eight of nine `std.bytes` functions stop copying" —
/// every function that takes a `List[byte]` (wolf-lang#236 — `List[int]` before
/// the producers spoke bytes) is `Lendable` except
/// `to_str`, which hands its bytes to the `str_from_utf8` builtin and
/// so is `Opaque` (materializes). That number lived only in the wolf-lang#927
/// merge message; `5d0d3ac` changes what an `Escapes` verdict DOES and must
/// prove the verdicts themselves did not move, so it is a fixture now.
/// The bodies are `std/bytes/bytes.lu` at the pin (02c1e88), doc
/// comments stripped, embedded so this test does not depend on a
/// sibling checkout — if std's bodies change, THIS file stays what wolf-lang#927
/// measured, and a new measurement is a new fixture with its own date.
/// (wolf-lang#236 retyped the fixture's byte tier `List[byte]` and widened its
/// element reads with `as int` — the producers speak bytes, #231 —
/// which moves no verdict: a cast wraps the read, the read is the use.)
#[test]
fn eight_of_nine_std_bytes_functions_lend() {
    let src = include_str!("fixtures/std_bytes_at_s89.lu");
    let takes_bytes = [
        "len",
        "is_empty",
        "at",
        "slice",
        "find",
        "starts_with",
        "ends_with",
        "to_str",
        "is_utf8",
    ];
    let mut lent = Vec::new();
    let mut copied = Vec::new();
    for name in takes_bytes {
        match lend(src, name, 0) {
            Lend::Lendable => lent.push(name),
            Lend::Opaque => copied.push(name),
        }
    }
    assert_eq!(lent.len(), 8, "eight lend: {lent:?}, copied: {copied:?}");
    assert_eq!(
        copied,
        ["to_str"],
        "to_str is the one that materializes (a builtin takes it)"
    );
    // `find`, `starts_with`, `ends_with` take a SECOND `List[byte]`;
    // those lend too — the count above is per function, this is per
    // parameter, and wolf-lang#927 claimed the former.
    for name in ["find", "starts_with", "ends_with"] {
        assert_eq!(
            lend(src, name, 1),
            Lend::Lendable,
            "{name}'s second list lends"
        );
    }
}

// ----------------------- `copy v` is a read position (#387) ----

/// wolf-lang#387's second half. A callee that wants its own copy
/// spells `copy bs`, and that is a READ of the view: the callee
/// materializes a fresh `List[byte]` right there, and what leaves
/// afterwards is the copy, never the lend. So the parameter stays
/// `Lendable` and the call still costs nothing.
///
/// Sound only since wolf-lang#384 made native `copy` a real copy —
/// before it, `copy` lowered as the operand itself, so the "copy"
/// handed back a list aliasing the string's own immutable bytes, and
/// doing this would have been unsound rather than merely pessimistic.
/// Through wolf-lang#401 this body was `Opaque`: the bare `bs` under the `copy`
/// read as an unmodelled use, so the caller materialized at the call.
#[test]
fn a_copy_of_the_parameter_is_lendable() {
    lendable(
        "fn keep(bs: List[byte]) -> List[byte] { copy bs }\n",
        "keep",
        0,
    );
}

/// The same one hop on: `copy` in an ARGUMENT position is a read of
/// the view too, so a re-lend chain is not broken by it.
#[test]
fn a_copy_handed_to_a_reader_is_lendable() {
    lendable(
        "fn count(xs: List[byte]) -> int { xs.len }\n\
         fn relay(bs: List[byte]) -> int { count(copy bs) }\n",
        "relay",
        0,
    );
}
