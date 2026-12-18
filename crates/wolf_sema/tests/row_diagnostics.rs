//! Rendered snapshots for the E06xx error-row family —
//! every code ships with at least one reviewed fixture (`cargo xtask
//! diag-catalog` enforces the pairing). The catalog case this family
//! exists to beat: Koka-style row mismatches that dump both full rows —
//! wolf renders tags-missing/tags-extra only, however large the rows.

use wolf_diag::{RenderOptions, Sources, render_human};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

fn render_rows(src: &str) -> String {
    let mut ml = MemoryLoader::new("snap");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics.is_empty(),
        "snapshot inputs resolve clean: {:?}",
        res.diagnostics
    );
    let tc = typecheck_package_with(&res.package, true);
    let mut sources = Sources::new();
    for u in &res.package.files {
        sources.add(u.raw.file, u.raw.display.clone(), &u.raw.src);
    }
    let mut out = String::new();
    for d in &tc.diagnostics {
        out.push_str(&render_human(d, &sources, &RenderOptions::default()));
        out.push('\n');
    }
    out
}

fn snap_one(name: &str, src: &str) {
    insta::assert_snapshot!(name, render_rows(src));
}

// ---------------------------------------------------------- E0601 -----

#[test]
fn e0601_duplicate_tag_in_row() {
    snap_one(
        "e0601_duplicate_tag",
        "fn go() -> int ! {Io(str), Io(str)} {\n    7\n}\n\nfn main() -> !int {\n    go() else 0\n}\n",
    );
}

// ---------------------------------------------------------- E0602 -----

/// The headline case: `?` propagates a tag the caller's row lacks —
/// named exactly, with the signature-extending fix-it.
#[test]
fn e0602_missing_tag_with_fixit() {
    snap_one(
        "e0602_missing_tag",
        "fn read(path: str) -> int ! {Io(str), NotFound(str)} {\n    NotFound(path)\n}\n\nfn render(path: str) -> int ! {empty} {\n    read(path)?\n}\n\nfn main() -> !int {\n    render(\"cfg\") else 0\n}\n",
    );
}

/// The catalog degradation case: both rows exceed five tags —
/// the report names the missing tags only, never dumps either row.
#[test]
fn e0602_large_rows_render_tags_only() {
    snap_one(
        "e0602_large_rows",
        "fn deep() -> int ! {A, B, C, D, Q, F, G} {\n    7\n}\n\nfn shallow() -> int ! {H, I, J, K, L, M} {\n    deep()?\n}\n\nfn main() -> !int {\n    shallow() else 0\n}\n",
    );
}

// ---------------------------------------------------------- E0603 -----

#[test]
fn e0603_try_on_infallible() {
    snap_one(
        "e0603_try_infallible",
        "fn seven() -> int {\n    7\n}\n\nfn main() -> !int {\n    seven()?\n}\n",
    );
}

// ---------------------------------------------------------- E0604 -----

#[test]
fn e0604_try_in_infallible_fn() {
    snap_one(
        "e0604_nonfallible_caller",
        "fn may() -> int ! {bad} {\n    bad\n}\n\nfn calm() -> int {\n    may()?\n}\n\nfn main() -> !int {\n    calm()\n}\n",
    );
}

/// `wait_one` waits in a `select` with one receive arm (plus `tail`'s
/// arms) behind the signature `-> sig`; `main` calls it, with `else 0`
/// when `sig` carries a row.
fn select_in(sig: &str, tail: &str) -> String {
    let call = if sig.contains('!') {
        "wait_one(ch) else 0"
    } else {
        "wait_one(ch)"
    };
    format!(
        "fn wait_one(ch: channel[int]) -> {sig} {{\n    var got = 0\n    select {{\n        \
         v from ch => {{\n            got = v\n        }},\n{tail}    }}\n    got\n}}\n\n\
         fn main() -> !int {{\n    let ch = channel[int](1)\n    ch.send(4)?\n    \
         let r = {call}\n    r - 4\n}}\n"
    )
}

/// wolf-lang#1143 (`[conc.select.ready]`): a cancellation that reaches a
/// select with no timeout arm leaves it as `?` would, so a select that
/// can block, has no timeout arm and sits in a function with no row has
/// nowhere to send it: E0604 at the `select`, with the row to add.
#[test]
fn e0604_select_without_a_timeout_or_a_row() {
    snap_one(
        "e0604_select_without_a_timeout_or_a_row",
        &select_in("int", ""),
    );
}

/// The same select behind a declared row that lacks `cancelled`: E0602,
/// with the edit that extends the row.
#[test]
fn e0602_select_without_a_timeout_in_a_row_without_cancelled() {
    snap_one(
        "e0602_select_without_a_timeout_in_a_row_without_cancelled",
        &select_in("int ! {io}", ""),
    );
}

/// The shapes that carry the cancellation: an inferred row (it gains
/// `cancelled`), a declared row that names it, and a timeout arm (the
/// cancellation runs it) in a function with no row.
#[test]
fn a_select_whose_cancellation_has_somewhere_to_go_is_accepted() {
    for (sig, tail) in [
        ("!int", ""),
        ("int ! {cancelled}", ""),
        (
            "int",
            "        timeout(5.s) => {\n            got = 4\n        },\n",
        ),
    ] {
        assert_eq!(
            render_rows(&select_in(sig, tail)),
            "",
            "`-> {sig}` with {tail:?}"
        );
    }
}

// ---------------------------------------------------------- E0605 -----

#[test]
fn e0605_pub_inferred_row() {
    snap_one(
        "e0605_pub_inferred",
        "/// Booms.\npub fn boom(n: int) -> !int {\n    if n == 0 { return Empty }\n    n\n}\n\nfn main() -> !int {\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0606 -----

#[test]
fn e0606_payload_mismatch_on_shared_tag() {
    snap_one(
        "e0606_payload_mismatch",
        "fn read() -> int ! {NotFound(int)} {\n    NotFound(4)\n}\n\nfn show() -> int ! {NotFound(str)} {\n    read()?\n}\n\nfn main() -> !int {\n    show() else 0\n}\n",
    );
}

// ---------------------------------------------------------- E0609 -----

/// A nested row flattens, so one tag in two layers with two
/// payload shapes cannot collapse — the report names both shapes and
/// the fix-it names the wrapper-type answer.
#[test]
fn e0609_nested_layer_payload_conflict() {
    snap_one(
        "e0609_layer_conflict",
        "fn poke(n: int) -> int ! {Bad(int)} ! {Bad(str)} {\n    n\n}\n\nfn main() -> !int {\n    poke(3) else 0\n}\n",
    );
}

// ---------------------------------------------------------- E0607 -----

#[test]
fn e0607_errdefer_in_infallible_fn() {
    snap_one(
        "e0607_errdefer_infallible",
        "fn tidy() -> int {\n    errdefer print(\"undo\")\n    1\n}\n\nfn main() -> !int {\n    tidy()\n}\n",
    );
}

// ---------------------------------------------------------- E0608 -----

#[test]
fn e0608_else_on_infallible() {
    snap_one(
        "e0608_else_infallible",
        "fn seven() -> int {\n    7\n}\n\nfn main() -> !int {\n    seven() else 0\n}\n",
    );
}

// ---------------------------------------------------------- E0611 -----

/// wolf-lang#509 (`[type.row.defer]`, wolf-lang#498): a `?` inside a
/// `defer` expression. The primary is the `?`, the secondary the
/// `defer` keyword, and the note says why and names both fixes.
#[test]
fn e0611_try_under_defer() {
    snap_one(
        "e0611_try_under_defer",
        "fn key(ok: bool) -> str ! {parse} {\n    if ok { \"a\" } else { return parse }\n}\n\nfn under(ok: bool) -> int ! {parse} {\n    defer print(\"deferred {key(ok)?}\")\n    1\n}\n\nfn main() -> !int {\n    under(true) else 9\n}\n",
    );
}

/// The `errdefer` spelling, with the `?` in a call argument under an
/// `else` inside the deferred expression: the `else` handles `look`'s
/// own row only, so the `?` is still a leaving `?` (E0611, "an
/// `errdefer`").
#[test]
fn e0611_try_under_errdefer() {
    snap_one(
        "e0611_try_under_errdefer",
        "fn key(ok: bool) -> str ! {parse} {\n    if ok { \"a\" } else { return parse }\n}\n\nfn look(m: Map[str, int], k: str) -> int ! {none} {\n    m[k]\n}\n\nfn under(m: Map[str, int], ok: bool) -> int ! {parse} {\n    errdefer print(\"errdefer {look(m, key(ok)?) else 0}\")\n    let k = key(ok)?\n    look(m, k) else 4\n}\n\nfn main() -> !int {\n    var m = Map[str, int]()\n    m[\"a\"] = 5\n    under(m, true) else 9\n}\n",
    );
}

// ---------------------------------------------------------- E0610 -----

/// wolf-lang#357 (`[type.err.alias.cycle]`, wolf-lang#36): a cycle among
/// error-set aliases is E0610, reported ONCE, at the alias that closes
/// it, with the loop named in full — the sibling of E0503 for trait
/// aliases and E0513 for associated-type bindings.
#[test]
fn e0610_error_set_alias_cycle() {
    insta::assert_snapshot!(
        "e0610_error_alias_cycle",
        render_rows(
            "error A = {B, io}\nerror B = {A, parse}\n\nfn f() -> int ! A {\n    0\n}\n\nfn main() -> !int {\n    f() else 0\n}\n"
        )
    );
}

/// An alias entry names tags; it does not declare one, so it carries no
/// payload of its own (E0601, `[type.err.alias.union]`).
#[test]
fn e0601_error_set_alias_entry_takes_no_payload() {
    insta::assert_snapshot!(
        "e0601_error_alias_payload",
        render_rows(
            "error IoErrors = {none, parse}\n\nfn f() -> int ! {IoErrors(int)} {\n    0\n}\n\nfn main() -> !int {\n    f() else 0\n}\n"
        )
    );
}

/// Transparency, both directions and to any terminating depth
/// ([type.err.alias.transparent]): the aliased signature and the
/// spelled-out row are the same type, `?` crosses between them with no
/// conversion, and a chain of aliases flattens to its tags.
#[test]
fn error_set_aliases_are_transparent_both_ways() {
    assert_eq!(
        render_rows(
            "error Io = {none, parse}\nerror Config = {Io, closed}\n\nfn spelled(ok: bool) -> int ! {none, parse, closed} {\n    if ok { 1 } else { return closed }\n}\n\nfn aliased(ok: bool) -> int ! Config {\n    spelled(ok)?\n}\n\nfn back(ok: bool) -> int ! {none, parse, closed} {\n    aliased(ok)?\n}\n\nfn main() -> !int {\n    back(true) else 0\n}\n"
        ),
        ""
    );
}

// --------------------------------------------- wolf-lang#1079, alias rows -----

/// wolf-lang#1064 (`[type.err.alias.cycle]`): an alias that names itself is
/// E0610 at its declaration, with no row naming it.
#[test]
fn e0610_unused_alias_names_itself() {
    snap_one(
        "e0610_unused_alias_names_itself",
        "error E = {E}\n\nfn main() -> int { 0 }\n",
    );
}

/// wolf-lang#1065 (`[type.err.alias.union]`): a payload spelled after an
/// alias that brings the tag with another one is E0609 at the spelling.
#[test]
fn e0609_payload_spelled_after_an_alias() {
    snap_one(
        "e0609_payload_spelled_after_an_alias",
        "error A = {Bad(int)}\n\n\
         fn g(ok: bool) -> int ! {A, Bad(str)} {\n    if ok { 1 } else { return Bad(2) }\n}\n\n\
         fn main() -> int { g(true) else 0 }\n",
    );
}

#[test]
fn nested_try_points_to_the_plain_function_and_the_try_site() {
    let src = include_str!("fixtures/nested_try/main.lu");
    insta::assert_snapshot!(render_rows(src), @r#"
    error[E0604]: `?` propagates an error, but `inner` cannot fail
     --> mem:///main.lu:8:9
      |
    7 |     fn inner(x: int) -> int {
      |        ----- the signature declares no error row
    8 |         read(x)?
      |         ^^^^^^^^ the error would have nowhere to go
      |
      = note: handle the error inside the nested function with `else`.
    "#);
}
