//! Rendered snapshots for the E03xx resolution family — every code
//! ships with at least one reviewed fixture (the catalog discipline;
//! `cargo xtask diag-catalog` enforces the pairing).

use wolf_diag::{RenderOptions, Sources, render_human};
use wolf_sema::{AliasTable, MemoryLoader, Resolution, resolve_package_with};

fn resolve(files: &[(&[&str], &str, &str)]) -> Resolution {
    resolve_with_standalone(files, &[])
}

/// `standalone` files are excluded from their directory's module
/// — present only so the E0301 machinery can explain them.
fn resolve_with_standalone(
    files: &[(&[&str], &str, &str)],
    standalone: &[(&[&str], &str, &str)],
) -> Resolution {
    let mut ml = MemoryLoader::new("snap");
    for (m, n, s) in files {
        ml.add_file(m, n, s);
    }
    for (m, n, s) in standalone {
        ml.add_standalone_file(m, n, s);
    }
    resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads")
}

fn render(res: &Resolution) -> String {
    let mut sources = Sources::new();
    for u in &res.package.files {
        sources.add(u.raw.file, u.raw.display.clone(), &u.raw.src);
    }
    let mut out = String::new();
    for d in &res.diagnostics {
        out.push_str(&render_human(d, &sources, &RenderOptions::default()));
        out.push('\n');
    }
    out
}

#[test]
fn e0301_unresolved_name_with_typo_suggestion() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "fn main() -> !int {\n    pirnt(\"hello\")\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0301_typo", render(&res));
}

#[test]
fn e0301_missing_module_item() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "use geometry\n\nfn main() -> !int {\n    geometry.aera(3)\n}\n",
        ),
        (
            &["geometry"],
            "shapes.lu",
            "/// Area.\npub fn area(side: int) -> int {\n    side * side\n}\n\
             /// Twice.\npub fn twice(side: int) -> int {\n    side + side\n}\n",
        ),
    ]);
    insta::assert_snapshot!("e0301_member", render(&res));
}

// ---------------------------------------------------- E0301 + membership ---
// The module explains itself (`de9593b`): the four situations a user can
// be in when a name or module fails to resolve, each with its own
// note. The messages are the deliverable; these are their reviewed
// fixtures.

/// A standalone sibling defines the very name — the teachable case:
/// the file opted out (`member: false`), and the note says so and
/// names the fix instead of reading as a typo hunt.
#[test]
fn e0301_standalone_sibling_defines_the_name() {
    let res = resolve_with_standalone(
        &[(
            &[],
            "main.lu",
            "fn main() -> !int {\n    print(\"{helper()}\")\n    0\n}\n",
        )],
        &[(
            &[],
            "b.lu",
            "//! member: false\nfn helper() -> int {\n    42\n}\n",
        )],
    );
    insta::assert_snapshot!("e0301_standalone_sibling", render(&res));
}

/// `use tools` where the directory exists but every file in it is a
/// standalone entry (the corpus pair, here): the note explains why no
/// module formed instead of suggesting a different spelling.
#[test]
fn e0301_module_all_standalone() {
    let res = resolve_with_standalone(
        &[(
            &[],
            "main.lu",
            "use tools\n\nfn main() -> !int {\n    tools.go()\n    0\n}\n",
        )],
        &[(
            &["tools"],
            "kit.lu",
            "//! check: run(exit=0)\n//! phase: run\nfn main() -> !int {\n    0\n}\n",
        )],
    );
    insta::assert_snapshot!("e0301_all_standalone", render(&res));
}

/// No such directory at all: the default note teaches module
/// formation (a module is a directory of `.lu` files) rather than
/// asserting a layout rule the user may already have satisfied.
#[test]
fn e0301_no_such_module_teaches_formation() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "use tools\n\nfn main() -> !int {\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0301_no_module", render(&res));
}

/// `use sub.item` where a *standalone* file of `sub` defines the item:
/// the import-side twin of the sibling case.
#[test]
fn e0301_item_defined_in_standalone_file() {
    let res = resolve_with_standalone(
        &[
            (
                &[],
                "main.lu",
                "use sub.extra_bit\n\nfn main() -> !int {\n    extra_bit()\n}\n",
            ),
            (
                &["sub"],
                "kit.lu",
                "/// One.\npub fn one() -> int {\n    1\n}\n\
                 /// Two.\npub fn two() -> int {\n    2\n}\n",
            ),
        ],
        &[(
            &["sub"],
            "extra.lu",
            "//! member: false\npub fn extra_bit() -> int {\n    2\n}\n",
        )],
    );
    insta::assert_snapshot!("e0301_item_in_standalone", render(&res));
}

#[test]
fn e0302_duplicate_definition_across_files() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "fn helper() -> int {\n    1\n}\n\nfn main() -> !int {\n    helper()\n}\n",
        ),
        (&[], "twice.lu", "fn helper() -> int {\n    2\n}\n"),
    ]);
    insta::assert_snapshot!("e0302_duplicate", render(&res));
}

#[test]
fn e0303_import_cycle_full_path() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "use alpha\n\nfn main() -> !int {\n    alpha.ping(3)\n}\n",
        ),
        (
            &["alpha"],
            "a.lu",
            "use beta\n\n/// Ping.\npub fn ping(n: int) -> int {\n    beta.pong(n)\n}\n\
             /// Rest.\npub fn rest() -> int {\n    0\n}\n",
        ),
        (
            &["beta"],
            "b.lu",
            "use alpha\n\n/// Pong.\npub fn pong(n: int) -> int {\n    alpha.ping(n)\n}\n\
             /// Halt.\npub fn halt() -> int {\n    1\n}\n",
        ),
    ]);
    insta::assert_snapshot!("e0303_cycle", render(&res));
}

#[test]
fn e0304_private_item_names_required_visibility() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "use vault\n\nfn main() -> !int {\n    vault.secret()\n}\n",
        ),
        (
            &["vault"],
            "keys.lu",
            "fn secret() -> int {\n    41\n}\n\n/// The door.\npub fn open() -> int {\n    secret()\n}\n",
        ),
    ]);
    insta::assert_snapshot!("e0304_private", render(&res));
}

#[test]
fn e0305_unused_import_machine_applicable_fix() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "use tools\n\nfn main() -> !int {\n    0\n}\n",
        ),
        (
            &["tools"],
            "kit.lu",
            "/// Sharpen.\npub fn sharpen() -> int {\n    1\n}\n/// Dull.\npub fn dull() -> int {\n    3\n}\n",
        ),
    ]);
    insta::assert_snapshot!("e0305_unused", render(&res));
}

#[test]
fn e0306_duplicate_import() {
    let res = resolve(&[
        (
            &[],
            "main.lu",
            "use tools\nuse gear as tools\n\nfn main() -> !int {\n    tools.sharpen()\n}\n",
        ),
        (
            &["tools"],
            "kit.lu",
            "/// Sharpen.\npub fn sharpen() -> int {\n    1\n}\n/// Dull.\npub fn dull() -> int {\n    3\n}\n",
        ),
        (
            &["gear"],
            "g.lu",
            "/// Sharpen.\npub fn sharpen() -> int {\n    2\n}\n/// Dull.\npub fn dull() -> int {\n    4\n}\n",
        ),
    ]);
    insta::assert_snapshot!("e0306_duplicate_import", render(&res));
}

// ------------------------------------------------------------ E0410 ---
// Moved here from the typecheck suite at `6bfff9a` (DIV-2026-010): `let`
// immutability is binding structure — lexical knowledge — so E0410 is
// the resolve rung's law, matching the interpreter's placement.

/// Issue #2: `let` reassignment slipped past both implementations.
/// The fix-it rewrites `let` to `var`; the secondary span pins the
/// immutable binding site.
#[test]
fn e0410_let_reassign() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "fn main() -> !int {\n    let x = 1\n    x = 2\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0410_let_reassign", render(&res));
}

/// Compound assignment is assignment: `+=` on a `let` binding fails
/// the same way.
#[test]
fn e0410_let_compound_assign() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "fn main() -> !int {\n    let total = 10\n    total += 5\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0410_compound", render(&res));
}

/// An item-level `let` global is immutable too ([gram.item.let]:
/// item-level and statement-level share the grammar).
#[test]
fn e0410_global_let_assign() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "let limit: int = 8\n\nfn main() -> !int {\n    limit = 9\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0410_global", render(&res));
}

/// wolf-lang#331 (wolf-lang#338): a FIELD of a `let` binding is as immutable
/// as the binding — `let` is a rule about the value, not about
/// rebinding. Both machines ran this to completion until wolf-lang#338. The
/// nested projection is the same write one level down.
#[test]
fn e0410_let_field_assign() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "struct Row {\n    kind: str,\n    cents: int,\n}\n\n         fn main() -> !int {\n    let r = Row { kind: \"drink\", cents: 340 }\n             r.cents = 5\n    r.kind = \"food\"\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0410_let_field", render(&res));
}

/// wolf-lang#1173: a `mut` argument lends its place for writing
/// (`[mem.tier0.mode.mut]`), so a `let` binding, or a field of one, lent
/// `mut` is E0410 at the argument, as the store is. The fix-it rewrites
/// `let` to `var`.
#[test]
fn e0410_let_lent_mut() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "struct R {\n    a: int,\n}\n\nfn bump(mut a: int) { a += 1 }\n\n\
         fn main() -> int {\n    let x = 1\n    bump(mut x)\n    \
         let r = R { a: 1 }\n    bump(mut r.a)\n    x + r.a\n}\n",
    )]);
    insta::assert_snapshot!("e0410_let_lent_mut", render(&res));
}

/// What the `mut` lend rule leaves alone: a `var` and its field, an
/// element through an index of a `let` list (`[gram.item.let]` leaves
/// elements open), a `var` shadowing a `let`, a `(mut xs)` receiver, a
/// `for` binding, and a parameter.
#[test]
fn e0410_let_lent_mut_non_cases_stay_clean() {
    let src = "struct R {\n    a: int,\n}\n\nfn bump(mut a: int) { a += 1 }\n\n\
               fn twice(mut n: int) {\n    bump(mut n)\n    bump(mut n)\n}\n\n\
               fn main() -> int {\n    var v = 1\n    bump(mut v)\n    var r = R { a: 1 }\n    \
               bump(mut r.a)\n    let xs = [1]\n    bump(mut xs[0])\n    let s = 1\n    \
               var s = s + 1\n    bump(mut s)\n    let ys = [1]\n    (mut ys).push(2)\n    \
               for x in [1, 2] {\n        bump(mut x)\n    }\n    twice(mut v)\n    v\n}\n";
    let res = resolve(&[(&[], "main.lu", src)]);
    assert_eq!(render(&res), "");
}

/// The non-cases: `var` reassigns fine; a `var` shadowing a `let`
/// assigns fine; a parameter is not a `let` binding; a fresh `let`
/// *shadowing* is not an assignment. A field of a `var` is a field of
/// a mutable binding and assigns fine (#331's other direction).
#[test]
fn e0410_non_cases_stay_clean() {
    let src = "struct Row {\n    cents: int,\n}\n\nfn bump(n: int) -> int {\n    var m = n\n    m = m + 1\n    let k = m\n    let k = k + 1\n    var k = k\n    k += 2\n    var r = Row { cents: k }\n    r.cents = 1\n    r.cents += 1\n    k\n}\n\nfn main() -> !int {\n    bump(1)\n    0\n}\n";
    let res = resolve(&[(&[], "main.lu", src)]);
    assert_eq!(render(&res), "");
}

/// The E0410 walk sees through control-flow scopes: a `let` captured
/// by shadowing inside a `for` body still rejects, the loop pattern
/// itself is assignable, and an `else |e|` handler binding is not a
/// `let`.
#[test]
fn e0410_scope_shapes_stay_clean() {
    let src = "fn main() -> !int {\n    var acc = 0\n    for i in 0..3 {\n        i = i + 1\n        acc += i\n    }\n    let cap = 9\n    if acc > cap {\n        var cap = acc\n        cap = 0\n        acc = cap\n    }\n    0\n}\n";
    let res = resolve(&[(&[], "main.lu", src)]);
    assert_eq!(render(&res), "");
}

/// #251: `use std.list` on a wolf with no std root configured. The
/// stub tables answer, so the miss is real — but reaching them at all
/// means `WOLF_STD` is unset, and that is the fact the reader needs
/// and cannot guess. A packaged wolf said only what was absent.
#[test]
fn e0301_std_item_names_the_missing_std_root() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "use std.list\n\nfn main() -> !int {\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0301_std_item_no_std_root", render(&res));
}

/// The same rider on the *group* form and on a path that names no std
/// module at all — every way into the stub tables says it.
#[test]
fn e0301_std_group_and_deep_path_name_the_missing_std_root() {
    let res = resolve(&[(
        &[],
        "main.lu",
        "use std.fs.{read_text, write_text}\nuse std.net.http\n\nfn main() -> !int {\n    0\n}\n",
    )]);
    insta::assert_snapshot!("e0301_std_group_no_std_root", render(&res));
}

// ------------------------------------- wolf-lang#1083, unimported modules --
// A name that is a module of the package, used with no `use`: the note
// says the module is not imported, and the edit adds the `use` where the
// file's imports end (or before its first item).

fn unimported(module: &'static str, main: &'static str) -> Resolution {
    resolve(&[
        (&[], "main.lu", main),
        (
            &[module],
            "m.lu",
            "/// The count.\npub fn main(n: int) -> int {\n    n\n}\n\
             /// The name.\npub fn name() -> str {\n    \"m\"\n}\n",
        ),
        (
            &["other"],
            "o.lu",
            "/// One.\npub fn one() -> int {\n    1\n}\n\
             /// Two.\npub fn two() -> int {\n    2\n}\n",
        ),
    ])
}

#[test]
fn e0301_unimported_module_offers_its_use() {
    let res = unimported(
        "helper",
        "fn main() -> int {\n    return helper.main(3)\n}\n",
    );
    insta::assert_snapshot!("e0301_unimported_module", render(&res));
}

/// `worker` is a provisional stand-in too (wolf-lang#1083): the module
/// wins over it, so the miss reads as any other unimported module's.
#[test]
fn e0301_unimported_module_named_like_a_stand_in() {
    let res = unimported(
        "worker",
        "fn main() -> int {\n    return worker.main(3)\n}\n",
    );
    insta::assert_snapshot!("e0301_unimported_stand_in_module", render(&res));
}

/// With imports present, the `use` joins them.
#[test]
fn e0301_unimported_module_joins_the_imports() {
    let res = unimported(
        "helper",
        "use other\n\nfn main() -> int {\n    return helper.main(other.one())\n}\n",
    );
    insta::assert_snapshot!("e0301_unimported_module_after_use", render(&res));
}
