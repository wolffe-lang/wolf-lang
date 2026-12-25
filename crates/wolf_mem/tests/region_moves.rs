//! wolf-lang#1092 (`[mem.region.intra.2]`): where a region value leaves its
//! binding (`wolf_mem::region_moves`). `wolf_wir`'s lowering frees a region
//! at the end of its binding's scope except where it moved on, so a move
//! this fact misses would free one region twice, and a lend it lists would
//! never free one.

use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

/// The facts for `src`, as `(binding, moved text, 1-based line)`.
fn moves(src: &str) -> Vec<(String, String, usize)> {
    let mut ml = MemoryLoader::new("facts");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    let tc = typecheck_package_with(&res.package, true);
    assert!(!tc.has_errors(), "typechecks: {:?}", tc.diagnostics);
    let mem = wolf_mem::check_package(&res.package, &tc);
    assert!(
        !mem.diagnostics
            .iter()
            .any(|d| d.severity == wolf_diag::Severity::Error),
        "mem-clean: {:?}",
        mem.diagnostics
    );
    let facts = wolf_mem::region_moves(&res.package, &tc);
    assert_eq!(facts, mem.package_facts.region_moves);
    let text = |sp: wolf_span::Span| src[sp.lo as usize..sp.hi as usize].to_string();
    let mut out: Vec<(String, String, usize)> = facts
        .moves
        .iter()
        .map(|(b, m)| {
            (
                text(*b),
                text(*m),
                src[..m.lo as usize].matches('\n').count() + 1,
            )
        })
        .collect();
    out.sort_by_key(|m| m.2);
    out.dedup();
    out
}

fn row(name: &str, moved: &str, line: usize) -> (String, String, usize) {
    (name.to_string(), moved.to_string(), line)
}

#[test]
fn a_lend_is_not_a_move() {
    let got = moves(
        "fn size(r: region) -> int { region_bytes(r) }\n\
         fn main() -> int {\n\
         let r = region()\n\
         in r { let xs = [1]; print(\"{xs.len}\") }\n\
         print(\"{size(r)} {region_bytes(r)}\")\n\
         0\n\
         }\n",
    );
    assert_eq!(got, vec![]);
}

#[test]
fn a_rebind_and_a_return_move() {
    let got = moves(
        "fn make() -> region {\n\
         let a = region()\n\
         let b = a\n\
         b\n\
         }\n\
         fn main() -> int {\n\
         let r = make()\n\
         print(\"{region_bytes(r)}\")\n\
         0\n\
         }\n",
    );
    assert_eq!(got, vec![row("a", "a", 3), row("b", "b", 4)]);
}

/// The binding holds one of two regions, so the check no longer knows which;
/// the move out of it is a move all the same.
#[test]
fn a_region_of_unknown_identity_moves_too() {
    let got = moves(
        "fn pick(c: bool) -> region {\n\
         let a = region()\n\
         let b = region()\n\
         let q = if c {\n\
         a\n\
         } else {\n\
         b\n\
         }\n\
         q\n\
         }\n\
         fn main() -> int {\n\
         let r = pick(true)\n\
         print(\"{region_bytes(r)}\")\n\
         0\n\
         }\n",
    );
    assert_eq!(
        got,
        vec![row("a", "a", 5), row("b", "b", 7), row("q", "q", 9)]
    );
}

/// A region block's binding is not a value: a package without one lists
/// nothing.
#[test]
fn a_block_region_lists_nothing() {
    let got = moves(
        "fn main() -> int {\n\
         region r { let xs = [1]; print(\"{xs.len}\") }\n\
         0\n\
         }\n",
    );
    assert_eq!(got, vec![]);
}
