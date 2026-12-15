//! Rendered snapshots for the E04xx type-checker family — every code
//! ships with at least one reviewed fixture (`cargo xtask diag-catalog`
//! enforces the pairing), and the error-message catalog accepts
//! confusing-error regression cases from here on: these are mined from
//! the classics (Elm's if-branch mismatch and argument-vs-return
//! confusion, Rust's wrong-arg-count and field typos), reviewed as
//! artifacts.

use wolf_diag::{RenderOptions, Sources, render_human};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

fn render_types(files: &[(&[&str], &str, &str)]) -> String {
    let mut ml = MemoryLoader::new("snap");
    for (m, n, s) in files {
        ml.add_file(m, n, s);
    }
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
    insta::assert_snapshot!(name, render_types(&[(&[], "main.lu", src)]));
}

// ---------------------------------------------------------- E0401 -----

/// Catalog case 1 (the Elm classic): if branches disagree — neither
/// side is "expected".
#[test]
fn e0401_if_branch_mismatch() {
    snap_one(
        "e0401_if_branches",
        "fn main() -> !int {\n    let label = if true { 1 } else { \"one\" }\n    0\n}\n",
    );
}

/// wolf-lang#229: `int` -> `byte` without `as` — a literal adopts no
/// byte ([type.byte]) and a value never narrows implicitly; the note
/// names the spelling and what it does (`as byte` keeps the low eight
/// bits). Both faces: the literal at the binding, and a bound `int`.
#[test]
fn e0401_byte_narrowing_teach_note() {
    snap_one(
        "e0401_byte_narrowing",
        "fn main() -> !int {\n    let b: byte = 65\n    let n = 300\n    let c: byte = n\n    let w: int = b\n    print(\"{b} {c} {w}\")\n    0\n}\n",
    );
}

/// wolf-lang#236 (#231): the byte producers speak `List[byte]`, so a `.bytes()`
/// element used as an `int` without `as int` is the mismatch the
/// blast radius reads — an index, a binding typed `int`, a comparison
/// against a literal, a literal `match` arm. Every note names `as
/// int` ([type.byte.cast] widens by zero-extension).
#[test]
fn e0401_byte_widening_teach_note() {
    snap_one(
        "e0401_byte_widening",
        "fn main() -> !int {\n    let table = List[int]()\n    let s = \"wolf\"\n    let b = s.bytes()[0]\n    let hit = table[b]\n    let n: int = b\n    if b == 119 { return 1 }\n    match b {\n        10 => print(\"nl\"),\n        _ => print(\"{hit} {n}\"),\n    }\n    0\n}\n",
    );
}

/// Catalog case 2: return-type mismatch with the because chain.
#[test]
fn e0401_return_mismatch_provenance() {
    snap_one(
        "e0401_return_provenance",
        "fn answer() -> int {\n    \"forty-two\"\n}\n\nfn main() -> !int {\n    answer()\n}\n",
    );
}

/// Catalog case 3 (argument-vs-return confusion): passing a function
/// where its *result* was meant — the fn-type-vs-value rendering must
/// make the missing `()` obvious.
#[test]
fn e0401_argument_vs_return_confusion() {
    snap_one(
        "e0401_arg_vs_return",
        "fn answer() -> int {\n    41\n}\n\nfn add(a: int, b: int) -> int {\n    a + b\n}\n\nfn main() -> !int {\n    add(answer, 1)\n}\n",
    );
}

/// Catalog case 4 (deep diff): large function types differing in one
/// parameter — the diff names the part, not the wall of text.
#[test]
fn e0401_deep_fn_type_diff() {
    snap_one(
        "e0401_deep_diff",
        "fn fold(step: fn(int, str, bool) -> int, seed: int) -> int {\n    seed\n}\n\nfn step3(a: int, b: str, c: int) -> int {\n    a\n}\n\nfn main() -> !int {\n    fold(step3, 0)\n}\n",
    );
}

/// Catalog case 5: int vs float never converts silently; the hint
/// names the explicit `as`.
#[test]
fn e0401_int_float_no_implicit_conversion() {
    snap_one(
        "e0401_int_vs_float",
        "fn half(x: f64) -> f64 {\n    x / 2.0\n}\n\nfn main() -> !int {\n    let n = 7\n    let h = half(n as f64)\n    let bad = half(n)\n    0\n}\n",
    );
}

/// Catalog case 6: the truthiness classic — a number where an `if`
/// condition needs `bool`.
#[test]
fn e0401_condition_needs_bool() {
    snap_one(
        "e0401_truthiness",
        "fn main() -> !int {\n    let count = 3\n    if count { 0 } else { 1 }\n}\n",
    );
}

/// Catalog case 7: `let` annotation as the provenance locus.
#[test]
fn e0401_let_annotation_provenance() {
    snap_one(
        "e0401_let_annotation",
        "fn main() -> !int {\n    let limit: int = \"ten\"\n    0\n}\n",
    );
}

/// Catalog case 8: match arms disagree (the honest both-arms framing).
#[test]
fn e0401_match_arms_disagree() {
    snap_one(
        "e0401_match_arms",
        "fn main() -> !int {\n    let v = match 2 {\n        0 => 10,\n        _ => \"lots\",\n    }\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0402 -----

/// Catalog case 9 (the Rust classic): wrong argument count, definition
/// site shown.
#[test]
fn e0402_wrong_arg_count() {
    snap_one(
        "e0402_arg_count",
        "fn area(width: int, height: int) -> int {\n    width * height\n}\n\nfn main() -> !int {\n    area(3)\n}\n",
    );
}

/// `assert` takes 1 or 2 arguments (#9) — the arity report says so.
#[test]
fn e0402_assert_arity() {
    snap_one(
        "e0402_assert_arity",
        "fn main() -> !int {\n    assert(true, \"msg\", 3)\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0403 -----

/// Catalog case 10: field typo with suggestion and definition site.
#[test]
fn e0403_unknown_field_typo() {
    snap_one(
        "e0403_field_typo",
        "struct Circle {\n    radius: f64,\n}\n\nfn main() -> !int {\n    let c = Circle { radius: 1.0 }\n    let r = c.radbus\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0404 -----

#[test]
fn e0404_infinite_type() {
    snap_one(
        "e0404_infinite",
        "fn main() -> !int {\n    let f = fn(g) g(g)\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0405 -----

#[test]
fn e0405_uninferable_closure_param() {
    snap_one(
        "e0405_cannot_infer",
        "fn main() -> !int {\n    let f = fn(x) x\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0406 -----

#[test]
fn e0406_struct_called_like_fn() {
    snap_one(
        "e0406_not_callable",
        "struct Point {\n    x: int,\n    y: int,\n}\n\nfn main() -> !int {\n    let p = Point(1, 2)\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0407 -----

#[test]
fn e0407_unannotated_global() {
    let mut ml = MemoryLoader::new("snap");
    ml.add_file(
        &[],
        "main.lu",
        "let banner = \"hello\"\n\nfn main() -> !int {\n    0\n}\n",
    );
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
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
    insta::assert_snapshot!("e0407_missing_annotation", out);
}

// ---------------------------------------------------------- E0408 -----

#[test]
fn e0408_missing_struct_field() {
    snap_one(
        "e0408_missing_field",
        "struct Config {\n    host: str,\n    port: int,\n}\n\nfn main() -> !int {\n    let c = Config { host: \"wolf\" }\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0409 -----

/// `first + "lf"` on two strs is LEGAL now —
/// interpolation-append. The `int` mixes keep E0409, each with the
/// interpolation-hole note and its cost-model neighbor.
#[test]
fn e0409_str_plus_mixes() {
    snap_one(
        "e0409_str_plus_int",
        "fn main() -> !int {\n    let s = \"wo\"\n    let t = s + 1\n    0\n}\n",
    );
    snap_one(
        "e0409_int_plus_str",
        "fn main() -> !int {\n    let s = \"wo\"\n    let t = 1 + s\n    0\n}\n",
    );
    snap_one(
        "e0409_str_compound_int",
        "fn main() -> !int {\n    var s = \"wo\"\n    s += 1\n    0\n}\n",
    );
}

/// #278 (`[type.str.concat]`): a `char` is text, so `s + c`, `c + s`
/// and `s += c` are interpolation-append, not E0409 — on either side,
/// through a `+=`, and for a non-ASCII scalar.
#[test]
fn str_plus_char_is_append() {
    let out = render_types(&[(
        &[],
        "main.lu",
        "fn main() -> !int {\n    let s = \"wo\"\n    let t = s + 'l'\n    let u = 'w' + s\n    var v = t + u\n    v += 'f'\n    v += 'é'\n    let w: str = v + 'ß' + \"!\"\n    print(w)\n    0\n}\n",
    )]);
    assert!(out.is_empty(), "str + char is append, not E0409:\n{out}");
}

/// wolf-lang#297 (wolf-lang#338): `[type.row.operand]` rules ONE code for a
/// `!T` operand on EITHER side — the fact refused is the same wherever
/// the row sits. Until wolf-lang#338 the numeric and comparison paths fixed the
/// family from the left operand and reported a right-hand row as a
/// mismatch against it (E0401 naming the other side). All four
/// families answer E0409 at the row now.
#[test]
fn e0409_row_on_either_side() {
    snap_one(
        "e0409_row_rhs_add",
        "fn main() -> !int {\n    let n: !int = 3\n    let m = 1 + n\n    print(\"{m}\")\n    0\n}\n",
    );
    snap_one(
        "e0409_row_rhs_compare",
        "fn main() -> !int {\n    let n: !int = 3\n    if 5 <= n { print(\"s\") }\n    0\n}\n",
    );
    snap_one(
        "e0409_row_rhs_bitand",
        "fn main() -> !int {\n    let n: !int = 3\n    let m = 1 & n\n    print(\"{m}\")\n    0\n}\n",
    );
    snap_one(
        "e0409_row_rhs_eq",
        "fn main() -> !int {\n    let n: !int = 3\n    if 1 == n { print(\"s\") }\n    0\n}\n",
    );
}

/// o1 (wolf-lang#879, `[type.row.operand]`): a member read and a method
/// call read their base as an operator reads its operand, so on a `!T`
/// each is E0409 at the base — never the std-surface refusal, never the
/// payload read through the row. The note spells the handlings for the
/// dot, naming the base when it is a name (`rest?.len`) and `r` when it
/// is not (a call), with the `else` fallback the value half takes (`""`
/// for a `str`, `…` for a tuple). One report per read: the `<error>` it
/// answers never cascades into the hole that prints it.
#[test]
fn e0409_row_member_and_method() {
    const STRIP: &str = "fn strip(s: str) -> str ! {none} {\n    if s.len > 2 {\n        return s[2..]\n    }\n    none\n}\n\n";
    snap_one(
        "e0409_row_member_len",
        &format!(
            "{STRIP}fn main() -> int {{\n    let rest = strip(\"-j4\")\n    let n = rest.len\n    print(\"n: {{n}}\")\n    0\n}}\n"
        ),
    );
    snap_one(
        "e0409_row_method_call",
        &format!(
            "{STRIP}fn main() -> int {{\n    let rest = strip(\"-j4\")\n    if rest.starts_with(\"4\") {{\n        print(\"yes\")\n    }}\n    0\n}}\n"
        ),
    );
    snap_one(
        "e0409_row_member_call_base",
        &format!(
            "{STRIP}fn main() -> int {{\n    let n = strip(\"-j4\").len\n    print(\"n: {{n}}\")\n    0\n}}\n"
        ),
    );
    snap_one(
        "e0409_row_member_tuple",
        "fn pair() -> (int, int) ! {none} {\n    (1, 2)\n}\n\nfn main() -> int {\n    let t = pair()\n    let a = t.0\n    print(\"{a}\")\n    0\n}\n",
    );
}

#[test]
fn e0409_logic_on_numbers() {
    snap_one(
        "e0409_logic_on_int",
        "fn main() -> !int {\n    let ok = 1 && 0\n    0\n}\n",
    );
}

// E0410 moved to the RESOLVE rung at `6bfff9a` (DIV-2026-010): its snapshots
// live in `tests/diagnostics.rs` now — binding immutability is lexical
// knowledge, and the type checker no longer reports it.

// ---------------------------------------------------------- E0411 -----

/// Catalog case (`01ab40c`): a single `s[^1]` is still character indexing —
/// the end-relative *slices* are the honest spelling. (The Python
/// reflex `s[-1]` is caught one rung earlier, as E0209 with its own
/// `^n` fix-it.)
#[test]
fn e0411_from_end_single_position() {
    snap_one(
        "e0411_from_end_single",
        "fn main() -> !int {\n    let s = \"wolf\"\n    let last = s[^1]\n    0\n}\n",
    );
}

/// Catalog case (`01ab40c`): `s[i]` — no character indexing on `str`, by
/// decision; the note names the honest alternatives.
#[test]
fn e0411_char_index_hint() {
    snap_one(
        "e0411_char_index",
        "fn main() -> !int {\n    let s = \"wolf\"\n    let i = 2\n    let c = s[i]\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0412 -----

/// Catalog case (`5be3dd2`): a spec character the grammar has no place for —
/// specs are comptime-known, so the error lands at the literal, never
/// at run time (#28).
#[test]
fn e0412_malformed_spec() {
    snap_one(
        "e0412_malformed",
        "fn main() -> !int {\n    let n = 42\n    print(\"[{n:>8q}]\")\n    0\n}\n",
    );
}

/// Catalog case (`5be3dd2`): the zero FLAG after an explicit alignment —
/// the spec must pick zero-padding OR alignment; the compiler never
/// picks silently. (`{n:0>8}` is different and legal: fill `0`,
/// align `>` — the two-character form reads as fill+align.)
#[test]
fn e0412_zero_with_align() {
    snap_one(
        "e0412_zero_with_align",
        "fn main() -> !int {\n    let n = 42\n    print(\"[{n:>08}]\")\n    0\n}\n",
    );
}

/// Catalog case (`5be3dd2`): the #28-named typo `{x:>>8}` — a doubled
/// alignment, not "fill with `>`".
#[test]
fn e0412_align_as_fill() {
    snap_one(
        "e0412_align_as_fill",
        "fn main() -> !int {\n    let n = 42\n    print(\"[{n:>>8}]\")\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0413 -----

/// Catalog case (`5be3dd2`): precision on an integer — `.2` means
/// digits-after-the-point on a float and a byte cap on a `str`,
/// nothing on an `int`.
#[test]
fn e0413_precision_on_int() {
    snap_one(
        "e0413_precision_on_int",
        "fn main() -> !int {\n    let n = 42\n    print(\"[{n:.2}]\")\n    0\n}\n",
    );
}

/// Catalog case (`5be3dd2`): a base kind off integers — `x` renders an
/// integer in hex; a `str` has no base.
#[test]
fn e0413_hex_on_str() {
    snap_one(
        "e0413_hex_on_str",
        "fn main() -> !int {\n    let s = \"wolf\"\n    print(\"[{s:x}]\")\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0414 -----

/// Catalog case (#106): `fn main() -> str` used to run on the checked
/// rung with the value silently dropped and refuse at the native
/// rung's C-entry shim — a lane divergence over a declaration fact.
/// The shape is ruled here, at typecheck, with the legal spellings.
#[test]
fn e0414_str_main() {
    snap_one(
        "e0414_str_main",
        "fn main() -> str {\n    print(\"hi\")\n    \"nope\"\n}\n",
    );
}

/// The process hands `main` no arguments.
#[test]
fn e0414_main_with_params() {
    snap_one("e0414_main_params", "fn main(x: int) -> int {\n    x\n}\n");
}

/// Nothing exists to choose the entry's type arguments.
#[test]
fn e0414_generic_main() {
    snap_one(
        "e0414_generic_main",
        "fn main[T]() {\n    print(\"t\")\n}\n",
    );
}

/// The boundary from the other side: every legal shape stays silent —
/// `()`, `int`, `!int`, `!()`, and an explicit row over `int`.
#[test]
fn e0414_legal_shapes_are_silent() {
    for src in [
        "fn main() {\n    print(\"u\")\n}\n",
        "fn main() -> int {\n    0\n}\n",
        "fn main() -> !int {\n    0\n}\n",
        "fn main() -> !() {\n    print(\"u\")\n}\n",
        "fn main() -> int ! {none} {\n    0\n}\n",
    ] {
        let out = render_types(&[(&[], "main.lu", src)]);
        assert!(out.is_empty(), "expected silence for {src:?}, got:\n{out}");
    }
}

/// A non-root `main` is just a function — the entry rule reads the
/// root module only.
#[test]
fn e0414_non_root_main_is_ordinary() {
    let out = render_types(&[
        (
            &[],
            "main.lu",
            "use util\nfn main() -> !int {\n    print(util.main(3))\n    print(\"{util.twice(3)}\")\n    0\n}\n",
        ),
        (
            &["util"],
            "u.lu",
            "/// The nested namesake: takes a parameter, returns `str`.\npub fn main(v: int) -> str {\n    \"{v}\"\n}\n/// A second item, so the module is not one of ceremony.\npub fn twice(v: int) -> int {\n    v * 2\n}\n",
        ),
    ]);
    assert!(out.is_empty(), "expected silence, got:\n{out}");
}

// ------------------------------------------- #35 (narrowed): bottom --

/// #35, narrowed (`7187c6d`): `assert(false)` — the spelled-out literal —
/// types as `!` and inhabits the `T` a generic handler's fallback
/// owes, exactly as return-divergence already did.
#[test]
fn assert_false_diverges_in_fallback() {
    let out = render_types(&[(
        &[],
        "main.lu",
        "fn expect[T](v: T ! {none}, msg: str) -> T {\n    let hit = v else |_| {\n        print(\"FAILED: {msg}\")\n        assert(false)\n    }\n    hit\n}\n\nfn main() -> !int {\n    let a = expect(7, \"seven\")\n    if a == 7 { 0 } else { 1 }\n}\n",
    )]);
    assert!(out.is_empty(), "expected silence, got:\n{out}");
}

/// The scope boundary, pinned: a COMPUTED condition is not the
/// literal — the checker cannot know it diverges, so the fallback
/// still owes a `T` (E0401). Widening beyond the literal is the
/// surface question that stays open on #35.
#[test]
fn e0401_computed_assert_still_owes_t() {
    snap_one(
        "e0401_computed_assert_fallback",
        "fn expect[T](v: T ! {none}, cond: bool) -> T {\n    let hit = v else |_| {\n        assert(cond)\n    }\n    hit\n}\n\nfn main() -> !int {\n    let a = expect(7, false)\n    if a == 7 { 0 } else { 1 }\n}\n",
    );
}

// ---------------------------------------------------------- E1607 -----

/// c28 [ct.attr.public]: a `public(…)` entry naming no parameter is
/// refused AT THE ATTRIBUTE — the alternative is a secret-by-default
/// parameter the author believes is public, refused later with a
/// message about a branch they think is licensed.
#[test]
fn e1607_public_names_no_parameter() {
    snap_one(
        "e1607_public_names_no_parameter",
        "#[consttime(public(nope))]\nfn f(k: int) -> int {\n    0\n}\n\nfn main() -> !int {\n    f(1)\n}\n",
    );
}

/// The other malformed shapes: a non-`public` argument, and `public`
/// without a list.
#[test]
fn e1607_malformed_argument_shapes() {
    snap_one(
        "e1607_malformed_shapes",
        "#[consttime(frob(k))]\nfn f(k: int) -> int {\n    0\n}\n\n#[consttime(public)]\nfn g(k: int) -> int {\n    0\n}\n\nfn main() -> !int {\n    f(1) + g(1)\n}\n",
    );
}

/// The well-formed spellings stay silent: bare, and a real parameter.
#[test]
fn e1607_well_formed_stays_clean() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "#[consttime]\nfn f(k: wrapping[u64]) -> wrapping[u64] {\n    k\n}\n\n#[consttime(public(n))]\nfn g(k: wrapping[u64], n: int) -> wrapping[u64] {\n    k\n}\n\nfn main() -> !int {\n    let r = f(1) | g(2, 3)\n    if r == 3 { 0 } else { 1 }\n}\n",
        )]),
        ""
    );
}

// ---------------------------------------------------------- E0416 -----

/// #293: a chapter-3 table wrote `s[l-1..l] = "{t}"`
/// and the compiler answered with conservatism's voice ("cannot
/// compile this yet … not a bug in your program"). A `str` never
/// changes (`[mem.str.imm]`) and a slice is a view, so this is a type
/// error with the fix in the note, in every profile.
#[test]
fn e0416_str_slice_assign() {
    snap_one(
        "e0416_str_slice_assign",
        "fn main() -> !int {\n    var s = \"00000000\"\n    let l = s.len\n    let t = 1\n    s[l-1..l] = \"{t}\"\n    0\n}\n",
    );
}

/// The single-index spelling refuses the same way (the read of `s[i]`
/// is E0411; the write is this code), and the compound form `+=`
/// reaches the place check before its operator.
#[test]
fn e0416_str_index_and_compound() {
    snap_one(
        "e0416_str_index_and_compound",
        "fn main() -> !int {\n    var s = \"wolf\"\n    s[1] = \"o\"\n    s[1..2] += \"o\"\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0415 -----

/// #151's second crash, at the cause: a bare binding defaults to `i32`
/// and the value was never consulted — the unfitting constant used to
/// sail into lowering and die on the WIR verifier's [const-range].
#[test]
fn e0415_default_i32_overflow() {
    snap_one(
        "e0415_default_i32_overflow",
        "fn main() -> int {\n    let a = 9223372036854775807\n    let b = a + 1\n    if b > 0 { 1 } else { 0 }\n}\n",
    );
}

/// The annotated spelling of the same hole, at a narrow width.
#[test]
fn e0415_annotated_narrow() {
    snap_one(
        "e0415_annotated_narrow",
        "fn main() -> int {\n    let a: i16 = 40000\n    if a > 0 { 1 } else { 0 }\n}\n",
    );
}

/// The direct `-<literal>` spelling checks the negated value, and an
/// unsigned literal checks its value range.
#[test]
fn e0415_negative_and_unsigned() {
    snap_one(
        "e0415_negative_and_unsigned",
        "fn main() -> int {\n    let a: i32 = -3000000000\n    let b: u8 = 256\n    if a < 0 { 1 } else { 0 }\n}\n",
    );
}

/// `wrapping[…]` wraps its arithmetic, never its literals.
#[test]
fn e0415_wrapping_literal() {
    snap_one(
        "e0415_wrapping_literal",
        "fn main() -> int {\n    var w: wrapping[i32] = 3000000000\n    if w < 0 { 1 } else { 0 }\n}\n",
    );
}

/// wolf-lang#1135: a term made only of literals that each fit `i32`, at
/// an unannotated binding a later `int` use types. The term's value takes
/// `i32` as its literals do, so a value past either end is E0415 at the
/// term.
#[test]
fn e0415_binding_literal_term_value() {
    snap_one(
        "e0415_binding_literal_term_value",
        "fn ns(d: int) -> int {\n    d\n}\nfn main() {\n    let hour = 3600 * 1000000000\n    let below = -2147483647 - 2\n    print(\"{ns(hour)} {ns(below)}\")\n}\n",
    );
}

/// The literal terms whose value fits `i32` stay silent: its minimum, a
/// step past `i32` on the way to a value that fits, division toward zero,
/// and a zero divisor, which is the program's own `div-zero`.
#[test]
fn e0415_binding_literal_term_that_fits_stays_clean() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "fn ns(d: int) -> int {\n    d\n}\nfn main() {\n    let lo = -2147483647 - 1\n    let q = 2000000000 * 2 / 4\n    let r = 2147483647 / 2 * 2 + 1\n    let z = 1 / 0\n    print(\"{ns(lo)} {ns(q)} {ns(r)} {ns(z)}\")\n}\n",
        )]),
        ""
    );
}

/// The fitting spellings stay silent: both `i32` extremes by their
/// legal spellings, `i64::MIN` through the minus allowance, `u64`'s
/// full range, and a hex bit pattern at its own width.
#[test]
fn e0415_fitting_stays_clean() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "fn main() -> int {\n    let a: i32 = -2147483648\n    let b: i32 = 2147483647\n    let c: i64 = -9223372036854775808\n    let d: u64 = 18446744073709551615\n    let e: u32 = 0xFFFFFFFF\n    if a < b { 1 } else { 0 }\n}\n",
        )]),
        ""
    );
}

// -------------------------------------------------- closure return -----

/// `[type.closure.return]` (#268): `return` inside a closure returns
/// from the closure and types against ITS result — the context's, the
/// synthesized tail's, or the nested fn's declared one — never the
/// enclosing function's. The three shapes type clean; a `return` that
/// disagrees with the body's tail is E0401 against the closure.
#[test]
fn closure_return_types_against_the_closure() {
    let out = render_types(&[(
        &[],
        "main.lu",
        "fn g(n: int) -> int ! {none} {\n    if n > 0 { n } else { none }\n}\nfn main() -> !int {\n    let pick = fn(n: int) {\n        if n > 2 { return 100 }\n        n * 2\n    }\n    let show = fn(n: int) {\n        let v = g(n) else |_| { return }\n        print(\"got {v}\")\n    }\n    fn clamp(n: int) -> int {\n        if n < 0 { return 0 }\n        n\n    }\n    show(1)\n    print(\"{pick(1)} {clamp(2)}\")\n    0\n}\n",
    )]);
    assert!(
        out.is_empty(),
        "return inside a closure types against the closure:\n{out}"
    );
}

#[test]
fn closure_return_disagreeing_with_the_tail() {
    snap_one(
        "e0401_closure_return_vs_tail",
        "fn main() -> !int {\n    let f = fn(n: int) {\n        if n > 2 { return \"big\" }\n        n * 2\n    }\n    print(\"{f(1)}\")\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0417 -----

/// wolf-lang#324 (wolf-lang#11/#154, `[mem.map.absent]`): the wordcount idiom's
/// `m[k] += 1`. `m[k]` is `V ! {none}`, so the compound spelling has
/// no place to update; the note names the two spellings that do the
/// work (`else` + `=`, std's `tally`). The plain `=` stays legal.
#[test]
fn e0417_map_compound_assign() {
    snap_one(
        "e0417_map_compound_assign",
        "fn main() -> !int {\n    var totals = Map[str, int]()\n    totals[\"drink\"] = 340\n    totals[\"drink\"] += 100\n    totals[\"food\"] -= 1\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0418 -----

/// wolf-lang#324 (`[type.map.key]`): a struct key is refused where it is
/// spelled — the constructor and the signature position answer word
/// for word — and a float key names the reason it can never be one.
#[test]
fn e0418_map_key_outside_the_four() {
    snap_one(
        "e0418_map_key_outside_the_four",
        "struct Point {\n    x: int,\n    y: int,\n}\n\nfn count(seen: Map[Point, bool]) -> int {\n    seen.len\n}\n\nfn main() -> !int {\n    var seen = Map[Point, bool]()\n    var by_f = Map[f64, int]()\n    0\n}\n",
    );
}

/// The four admitted keys and a rigid one type clean: `Map[str, int]`,
/// `Map[int, int]`, `Map[char, int]`, `Map[bool, str]` construct, and a
/// generic `Map[K, V]` parameter elaborates with `K` unchecked until
/// its call sites spell a key.
#[test]
fn map_admitted_keys_stay_clean() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "fn size[K, V](m: Map[K, V]) -> int {\n    m.len\n}\n\nfn main() -> !int {\n    var a = Map[str, int]()\n    var b = Map[int, int]()\n    var c = Map[char, int]()\n    var d = Map[bool, str]()\n    a[\"k\"] = 1\n    b[2] = 2\n    c['c'] = 3\n    d[true] = \"t\"\n    let n = a[\"k\"] else 0\n    size(a) + size(b) + size(c) + size(d) + n\n}\n",
        )]),
        ""
    );
}

// ---------------------------------------------------------- E0419 -----

/// wolf-lang#357 (`[type.list.lit.empty]`, wolf-lang#154): a bare `let xs = []`
/// is the one position nothing supplies an element type to, and the
/// message spells the annotation for THIS binding rather than leaving
/// the reader to compose it.
#[test]
fn e0419_empty_list_literal_without_a_context() {
    snap_one(
        "e0419_empty_list_no_context",
        "fn main() -> !int {\n    let cents = []\n    cents.len\n}\n",
    );
}

/// The counter: every other position already supplies the element type
/// ([type.list.lit.expect]), so `[]` is written bare in all of them —
/// an annotated binding, a call argument, a declared return — and the
/// elements say it by themselves when there are any.
#[test]
fn empty_list_literals_take_the_context_they_are_in() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "fn count(xs: List[str]) -> int {\n    xs.len\n}\n\nfn none_yet() -> List[int] {\n    []\n}\n\nfn main() -> !int {\n    let a: List[int] = []\n    let b = [1, 2, 3]\n    let c = [[1], [2, 3]]\n    a.len + b.len + c.len + count([]) + none_yet().len\n}\n",
        )]),
        ""
    );
}

/// The first element fixes the type and the FIRST element that does not
/// fit is the error site, with the first element as its "because" —
/// never the whole literal and never the last element
/// ([type.list.lit.elem]).
#[test]
fn e0401_list_element_mismatch_blames_the_first_miss() {
    snap_one(
        "e0401_list_element_mismatch",
        "fn main() -> !int {\n    let xs = [1, \"two\", 3]\n    xs.len\n}\n",
    );
}

// ----------------------------------------------------- range[T] -------

/// wolf-lang#357 (`[type.range]`, wolf-lang#24): `range[int]` and `range[char]`
/// are nameable in every type position, `start`/`end` read the
/// endpoints, and a range passes, returns and iterates. `for` is
/// unchanged — a header range still never materializes a value.
#[test]
fn range_is_a_nameable_type_with_start_and_end() {
    assert_eq!(
        render_types(&[(
            &[],
            "main.lu",
            "fn width(r: range[int]) -> int {\n    r.end - r.start\n}\n\nfn window(n: int) -> range[int] {\n    0..n\n}\n\nfn last(r: range[char]) -> char {\n    r.end\n}\n\nfn main() -> !int {\n    var total = 0\n    for i in window(3) {\n        total = total + i\n    }\n    let c = last('a'..'d')\n    total + width(2..=7) + width(window(4))\n}\n",
        )]),
        ""
    );
}

/// The family is closed at the two element types `..` steps by one
/// ([type.range.name]), so `range[f64]` is E0401 at the argument, and a
/// member a range does not carry is E0403 with the two it does.
#[test]
fn e0401_range_outside_the_closed_family() {
    snap_one(
        "e0401_range_element_outside_family",
        "fn span(r: range[f64]) -> int {\n    0\n}\n\nfn main() -> !int {\n    0\n}\n",
    );
}

#[test]
fn e0403_range_has_only_start_and_end() {
    snap_one(
        "e0403_range_unknown_member",
        "fn main() -> !int {\n    let r = 2..7\n    r.lo\n}\n",
    );
}

/// wolf-lang#348 ([gram.expr.variant]): a bare variant in value position
/// — in a tail, as a payload constructor call, and against a `!T` row
/// that does not declare it — is E0301 naming the qualified spelling,
/// where it used to decline as an out-of-context row tag.
#[test]
fn e0301_bare_variant_value() {
    snap_one(
        "e0301_bare_variant_value",
        "enum Shape {\n    Dot,\n    Box(int),\n}\n\nfn make(n: int) -> Shape {\n    if n > 0 { Box(n) } else { Dot }\n}\n\nfn fallible(n: int) -> !Shape {\n    Dot\n}\n\nfn name(s: Shape) -> str {\n    match s {\n        Dot => \"dot\",\n        Box(_) => \"box\",\n    }\n}\n\nfn main() -> !int {\n    0\n}\n",
    );
}

/// Two enums in scope declare the name: the one the position expects
/// (`-> Light`) leads and decides the edit; the note names the other.
#[test]
fn e0301_bare_variant_two_homes() {
    snap_one(
        "e0301_bare_variant_two_homes",
        "enum Light {\n    Red,\n    Green,\n}\n\nenum Card {\n    Red,\n    Black,\n}\n\nfn pick() -> Light {\n    Red\n}\n\nfn main() -> !int {\n    0\n}\n",
    );
}

/// wolf-lang#347 ([type.numlit.default]): a bare literal whose only
/// context is a bounded `T` defaults by the bound — and when two integer
/// types satisfy it, `i32` stands and E0502 says why it names `i32`.
#[test]
fn e0502_literal_default_two_candidates() {
    snap_one(
        "e0502_literal_default_two_candidates",
        "trait Tag {\n    fn tag(self) -> str\n}\n\nimpl Tag for i64 {\n    fn tag(self) -> str { \"i64\" }\n}\n\nimpl Tag for u8 {\n    fn tag(self) -> str { \"u8\" }\n}\n\nfn name[T: Tag](x: T) -> str { x.tag() }\n\nfn main() -> !int {\n    print(name(3))\n    0\n}\n",
    );
}

/// No integer type implements the bound: the literal's default is named,
/// and the bound is the miss.
#[test]
fn e0502_literal_default_no_candidate() {
    snap_one(
        "e0502_literal_default_no_candidate",
        "trait Tag {\n    fn tag(self) -> str\n}\n\nfn name[T: Tag](x: T) -> str { x.tag() }\n\nfn main() -> !int {\n    print(name(3))\n    0\n}\n",
    );
}

/// `int` alone satisfies the bound: the literal takes `int`, clean.
#[test]
fn literal_default_follows_the_bound() {
    snap_one(
        "clean_literal_default_follows_the_bound",
        "trait Neg {\n    fn neg(self) -> Self\n}\n\nimpl Neg for int {\n    fn neg(self) -> Self { -self }\n}\n\nfn refund[T: Neg](charged: T) -> T { -charged }\n\nfn main() -> !int {\n    let cents = 340\n    let r = refund(cents) + refund(12)\n    r + 352\n}\n",
    );
}

/// wolf-lang#349 ([gram.amb.brackets]): a tuple type argument spells as a
/// tuple of type heads in bracket position, and types clean — in a
/// constructor, a nested constructor, a `Map` value, and a signature.
#[test]
fn tuple_type_in_bracket_position() {
    snap_one(
        "clean_tuple_type_in_bracket_position",
        "fn first(xs: List[(str, int)]) -> int { xs[0].1 }\n\nfn main() -> !int {\n    var out = List[(str, int)]()\n    (mut out).push((\"ada\", 91))\n    let m = Map[str, (int, bool)]()\n    let one = List[(int)]()\n    var nested = List[List[(int, int)]]()\n    first(out) - 91 + m.len + one.len + nested.len\n}\n",
    );
}

#[test]
fn e0301_container_type_argument_is_unresolved_not_declined() {
    snap_one(
        "e0301_container_type_argument",
        "fn main() -> int {\n    let in_flight = Map[str, Child]()\n    0\n}\n",
    );
}

#[test]
fn e0823_variadic_function_value() {
    let _target = wolf_sema::attrs::enter_build_target("x86_64-unknown-linux-gnu");
    snap_one(
        "e0823_variadic_function_value",
        "export fn sum(n: i32, ...) -> i64 { 0 }\nfn main() { let f = sum }\n",
    );
}

#[test]
fn e0824_start_without_variadic_frame() {
    let _target = wolf_sema::attrs::enter_build_target("x86_64-unknown-linux-gnu");
    snap_one(
        "e0824_start_without_frame",
        "fn f() { unsafe { let ap = va_start() } }\n",
    );
}

#[test]
fn e0825_second_start() {
    let _target = wolf_sema::attrs::enter_build_target("x86_64-unknown-linux-gnu");
    snap_one(
        "e0825_second_start",
        "export fn f(n: i32, ...) { unsafe { let ap = va_start(); let bp = va_start() } }\n",
    );
}

// ------------------------------------------------- wolf-lang#1079, E0404 -----

/// wolf-lang#1062 (`[type.rec]`): a struct and an enum that hold each other
/// inline are one E0404, at the first-declared type's member, the cycle
/// named in full.
#[test]
fn e0404_struct_and_enum_contain_each_other_by_value() {
    snap_one(
        "e0404_struct_and_enum_contain_each_other_by_value",
        "struct N { v: int, next: L }\n\nenum L { Nil, More(N) }\n\nfn main() -> int { 0 }\n",
    );
}

/// `render_types` on a thread of its own, given `secs` to answer: the
/// recursive-type check once followed a growing recursion without end
/// (wolf-lang#1081), and a test that never ends answers nothing.
fn render_within(src: &'static str, secs: u64) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(render_types(&[(&[], "main.lu", src)]));
    });
    rx.recv_timeout(std::time::Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("the checker did not answer within {secs} s"))
}

/// wolf-lang#1081: a recursion that grows its argument never repeats one
/// type, so `[type.rec]` reports nothing for it, and the check ends:
/// directly (`L[T]` holding `L[(T, T)]`), through a type that holds its
/// parameter inline (`M` in a `Box`), through a second generic type (`A`
/// and `B`), and along two members at once (`W`).
#[test]
fn a_recursion_that_grows_its_argument_is_checked_to_its_end() {
    assert_eq!(
        render_within(
            "enum L[T] { Nil, Cons(T, L[(T, T)]) }\n\nstruct Box[T] { v: T }\n\nenum M[T] { End, More(Box[M[(T, T)]]) }\n\nenum A[T] { Stop, X(B[(T, T)]) }\n\nstruct B[T] { a: A[T] }\n\nenum W[T] { Leaf(T), Two(W[(T, T)], W[(T, int)]) }\n\nfn main() -> int { 0 }\n",
            60,
        ),
        ""
    );
}

/// #1081's controls: a type nested in its own argument is no recursion
/// (`Box[Box[int]]`, and `P[R[int]]` reaching a `P[int]` through `R`), and
/// a recursion that grows its argument behind a `List` holds it elsewhere.
/// Neither is E0404.
#[test]
fn nested_instances_and_growth_behind_a_list_are_not_e0404() {
    assert_eq!(
        render_within(
            "struct Box[T] { v: T }\n\nstruct P[T] { v: T }\n\nstruct R[T] { q: P[T] }\n\nstruct S { x: P[R[int]], y: Box[Box[int]] }\n\nenum G[T] { Nil, Cons(T, List[G[(T, T)]]) }\n\nfn main() -> int { 0 }\n",
            60,
        ),
        ""
    );
}

#[test]
fn e0418_wrapped_key_in_signature() {
    snap_one(
        "e0418_wrapped_key_in_signature",
        "struct Wrapped[K] { entries: Map[K, bool] }\nfn unused(s: Wrapped[f64]) {}\nfn main() {}\n",
    );
}
