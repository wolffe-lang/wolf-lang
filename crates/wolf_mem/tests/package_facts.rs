//! wolf-lang#1194, wolf-lang#1203, wolf-lang#730: the mem rung's check
//! carries the facts `wolf_wir`'s lowering reads, collected from the
//! lowering it already does (`MemCheck::package_facts`), so a native build
//! lowers each body once. Pinned here: for every standalone corpus entry
//! that resolves and typechecks, the check's facts equal the facts computed
//! standalone (`wolf_mem::owed_spawns`, `wolf_mem::closure_copies`,
//! `wolf_mem::region_moves`), which lower the package again. Equal facts
//! are what lets the driver hand the check's facts to WIR lowering in place
//! of a second lowering.

use std::path::{Path, PathBuf};

use wolf_sema::{AliasTable, DiskLoader, resolve_package_with, typecheck_package_with};

fn corpus_root() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    p.canonicalize().unwrap_or(p)
}

fn collect_entries(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_entries(&p, out);
        } else if p.extension().is_some_and(|e| e == "lu")
            && std::fs::read(&p).is_ok_and(|src| {
                wolf_sema::is_standalone_entry(
                    &p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    &src,
                )
            })
        {
            out.push(p);
        }
    }
}

/// The std root a corpus entry resolves against (wolf-lang#409): a `std/`
/// tree beside the entry, as `cargo xtask corpus` applies with `--std-root`.
fn fixture_std_root(entry: &Path) -> Option<PathBuf> {
    entry.parent().map(|d| d.join("std")).filter(|d| d.is_dir())
}

#[test]
fn the_checks_facts_equal_the_standalone_facts_on_every_corpus_entry() {
    let root = corpus_root();
    let mut entries = Vec::new();
    collect_entries(&root, &mut entries);
    assert!(
        entries.len() > 100,
        "the corpus is found at {}",
        root.display()
    );
    let (mut compared, mut with_facts) = (0usize, 0usize);
    let mut differ = Vec::new();
    for entry in &entries {
        let mut sm = wolf_span::SourceMap::new();
        let Some(loader) = DiskLoader::from_entry(entry, &mut sm) else {
            continue;
        };
        let mut loader = loader.with_std_root(fixture_std_root(entry));
        let Ok(res) = resolve_package_with(&mut loader, &AliasTable::default(), true) else {
            continue;
        };
        if res
            .diagnostics
            .iter()
            .any(|d| d.severity == wolf_diag::Severity::Error)
        {
            continue;
        }
        let tc = typecheck_package_with(&res.package, true);
        if tc.has_errors() {
            continue;
        }
        let check = wolf_mem::check_package(&res.package, &tc);
        let standalone = wolf_mem::PackageFacts {
            owed_spawns: wolf_mem::owed_spawns(&res.package, &tc),
            closure_copies: wolf_mem::closure_copies(&res.package, &tc),
            region_moves: wolf_mem::region_moves(&res.package, &tc),
        };
        compared += 1;
        if standalone != wolf_mem::PackageFacts::default() {
            with_facts += 1;
        }
        if check.package_facts != standalone {
            let rel = entry
                .strip_prefix(&root)
                .unwrap_or(entry)
                .display()
                .to_string();
            differ.push(rel);
        }
    }
    assert!(
        with_facts > 0,
        "some entry has a fact to compare ({compared} compared)"
    );
    assert!(
        differ.is_empty(),
        "the check's facts differ from the standalone facts on {} of {compared} entries ({with_facts} with facts): {differ:?}",
        differ.len()
    );
}
