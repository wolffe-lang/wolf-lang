//! The list entries of the native runtime, as the ABI chapter states them
//! (`[abi.native.list]`, `[abi.native.list.entries]` in `spec/04-abi.md`),
//! checked against what the compiler emits and what the runtime archive
//! defines, in both directions.
//!
//! A consumer that emits its own calls into `libwolf_rt.a` reads the
//! chapter, not the runtime's source, so the chapter must name every
//! entry, its arguments in order, whether it answers, and the header words
//! compiled code may touch. Three witnesses must agree with it:
//! - the codegen's runtime symbol table (`RT_SYMBOLS`: name, arity, result);
//! - the runtime's own header layout (`wolf_rt::list::DEBUG_LAYOUT`);
//! - the symbols the runtime archive defines: the one this workspace
//!   builds, or the archive named by `WOLF_RT_ARCHIVE` (a shipped
//!   release's `libwolf_rt.a`, any target `nm` can read).

mod lane_exit;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The entries an object compiled against the 40-byte header calls. None
/// of them may be defined, so such an object fails to link.
const RETIRED: &[&str] = &[
    "__wolf_rt_list_new",
    "__wolf_rt_list_push",
    "__wolf_rt_list_reserve",
    "__wolf_rt_list_read",
    "__wolf_rt_list_write",
    "__wolf_rt_list_pop",
    "__wolf_rt_list_slice",
    "__wolf_rt_list_copy",
    "__wolf_rt_par_map",
];

fn spec_text() -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/04-abi.md");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The table rows (`| a | b | … |`) after the first line that opens the
/// clause `anchor`, up to the next clause bullet or heading.
fn clause_rows(spec: &str, anchor: &str) -> Vec<Vec<String>> {
    let open = format!("- `[{anchor}]`");
    let start = spec
        .lines()
        .position(|l| l.starts_with(&open))
        .unwrap_or_else(|| panic!("spec/04-abi.md has no clause `[{anchor}]`"));
    let mut rows = Vec::new();
    for line in spec.lines().skip(start + 1) {
        if line.starts_with("- `[") || line.starts_with('#') {
            break;
        }
        let t = line.trim();
        if !t.starts_with('|') || t.starts_with("|---") || t.starts_with("| ---") {
            continue;
        }
        let cells: Vec<String> = t
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect();
        rows.push(cells);
    }
    assert!(!rows.is_empty(), "`[{anchor}]` has no table");
    rows.remove(0); // the header row
    rows
}

/// The backticked words of one cell, in order.
fn ticked(cell: &str) -> Vec<String> {
    cell.split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, w)| w.to_string())
        .collect()
}

/// name -> (argument names in order, answers a word)
fn spec_entries() -> BTreeMap<String, (Vec<String>, bool)> {
    let mut out = BTreeMap::new();
    for row in clause_rows(&spec_text(), "abi.native.list.entries") {
        assert!(
            row.len() >= 4,
            "entry row with {} cells: {row:?}",
            row.len()
        );
        let name = ticked(&row[0]);
        assert_eq!(name.len(), 1, "one entry per row: {row:?}");
        let args = ticked(&row[1]);
        let answers = row[2] != "none";
        assert!(
            out.insert(name[0].clone(), (args, answers)).is_none(),
            "{} is listed twice",
            name[0]
        );
    }
    out
}

fn is_list_entry(name: &str) -> bool {
    name.starts_with("__wolf_rt_list") || name.starts_with("__wolf_rt_par")
}

#[test]
fn the_chapter_lists_every_list_entry_the_compiler_emits() {
    let spec = spec_entries();
    let emitted: BTreeMap<&str, (usize, bool)> = wolf_codegen_clif::RT_SYMBOLS
        .iter()
        .filter(|(n, ..)| is_list_entry(n))
        .map(|&(n, arity, answers)| (n, (arity, answers)))
        .collect();
    for (name, (arity, answers)) in &emitted {
        let Some((args, spec_answers)) = spec.get(*name) else {
            panic!("{name} is emitted but not in the chapter's entry table");
        };
        assert_eq!(
            args.len(),
            *arity,
            "{name}: the chapter lists {args:?}, the compiler passes {arity} argument(s)"
        );
        assert_eq!(
            spec_answers, answers,
            "{name}: the chapter and the compiler disagree on whether it answers"
        );
    }
    for name in spec.keys() {
        assert!(
            emitted.contains_key(name.as_str()),
            "{name} is in the chapter but the compiler never emits it"
        );
    }
    for name in RETIRED {
        assert!(!spec.contains_key(*name), "{name} is retired but listed");
    }
}

/// The runtime's own parameter names for each entry, in order, read from
/// its source. The chapter's names are shorter; this is the one mapping.
fn runtime_params() -> BTreeMap<String, Vec<String>> {
    const RENAMED: &[(&str, &str)] = &[
        ("elem_size", "elem"),
        ("elem_ptr", "src"),
        ("out", "dst"),
        ("idx", "i"),
    ];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wolf_rt/src");
    let mut out = BTreeMap::new();
    for file in ["list.rs", "task/mod.rs"] {
        let p = root.join(file);
        let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        let mut rest = text.as_str();
        while let Some(at) = rest.find("extern \"C\" fn __wolf_rt_") {
            let sig = &rest[at + "extern \"C\" fn ".len()..];
            let open = sig.find('(').expect("an entry has a parameter list");
            let close = sig.find(')').expect("the parameter list closes");
            let name = sig[..open].trim().to_string();
            let params: Vec<String> = sig[open + 1..close]
                .split(',')
                .filter_map(|p| p.split(':').next())
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(|p| {
                    RENAMED
                        .iter()
                        .find(|(from, _)| *from == p)
                        .map_or(p, |&(_, to)| to)
                        .to_string()
                })
                .collect();
            if is_list_entry(&name) {
                out.insert(name, params);
            }
            rest = &sig[close..];
        }
    }
    out
}

#[test]
fn the_chapter_names_each_argument_in_the_runtime_order() {
    let spec = spec_entries();
    let runtime = runtime_params();
    for (name, (args, _)) in &spec {
        let Some(params) = runtime.get(name) else {
            panic!("{name} is in the chapter but the runtime source defines no such entry");
        };
        assert_eq!(
            args, params,
            "{name}: the chapter's arguments against the runtime's, in order"
        );
    }
}

#[test]
fn the_chapter_states_the_runtime_header_layout() {
    let rows = clause_rows(&spec_text(), "abi.native.list");
    let stated: Vec<(u64, String)> = rows
        .iter()
        .map(|r| {
            let off: u64 = r[0]
                .parse()
                .unwrap_or_else(|_| panic!("offset cell {:?}", r[0]));
            (off, ticked(&r[1]).first().cloned().unwrap_or_default())
        })
        .collect();
    let real: Vec<(u64, String)> = wolf_rt::list::DEBUG_LAYOUT
        .fields
        .iter()
        .map(|f| (f.offset, f.name.to_string()))
        .collect();
    assert_eq!(
        stated, real,
        "the chapter's header words against the runtime's"
    );
    assert!(
        wolf_rt::list::DEBUG_LAYOUT
            .fields
            .iter()
            .all(|f| f.size == 8),
        "every header word is 8 bytes"
    );
    assert_eq!(wolf_rt::list::DEBUG_LAYOUT.size, 32);
    assert!(
        spec_text().contains("32-byte header"),
        "the chapter states the header's size"
    );
}

/// `libwolf_rt.a` beside the test's `wolf`, built by cargo as the other
/// link tests build it, unless `WOLF_RT_ARCHIVE` names another.
#[cfg(unix)]
fn archive() -> PathBuf {
    if let Some(p) = std::env::var_os("WOLF_RT_ARCHIVE") {
        return PathBuf::from(p);
    }
    let status = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "-p", "wolf_rt"])
        .status()
        .expect("cargo builds wolf_rt");
    assert!(status.success(), "wolf_rt staticlib build failed");
    let rt = Path::new(lane_exit::wolf())
        .parent()
        .expect("wolf has a directory")
        .join("libwolf_rt.a");
    assert!(rt.is_file(), "libwolf_rt.a beside wolf: {}", rt.display());
    rt
}

/// The list entries the archive DEFINES (text symbols), with a Mach-O
/// leading underscore removed. On macOS the system `nm` reads the objects'
/// symbol tables, not the LLVM bitcode the Rust toolchain embeds beside
/// them, which a newer LLVM than the system's wrote.
#[cfg(unix)]
fn defined_list_entries(rt: &Path) -> Vec<String> {
    let mut nm = Command::new("nm");
    nm.args(["-g", "--defined-only"]);
    if cfg!(target_os = "macos") {
        nm.arg("--no-llvm-bc");
    }
    let out = nm.arg(rt).output().expect("nm runs");
    assert!(
        out.status.success(),
        "nm {} failed: {}",
        rt.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().rev();
            let name = f.next()?;
            let kind = f.next()?;
            if kind != "T" {
                return None;
            }
            let name = name
                .strip_prefix('_')
                .filter(|n| n.starts_with("__wolf_rt_"))
                .unwrap_or(name);
            is_list_entry(name).then(|| name.to_string())
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Unix hosts: the archive is read with `nm`, as the other link tests read
/// objects.
#[cfg(unix)]
#[test]
fn the_runtime_archive_defines_exactly_the_chapter_entries() {
    let rt = archive();
    let defined = defined_list_entries(&rt);
    let stated: Vec<String> = spec_entries().into_keys().collect();
    assert_eq!(
        defined,
        stated,
        "list entries {} defines against the chapter's table",
        rt.display()
    );
    for name in RETIRED {
        assert!(
            !defined.iter().any(|d| d == name),
            "{} defines the retired {name}",
            rt.display()
        );
    }
}
