//! The published region entries, as the ABI chapter states them
//! (`[abi.native.region]` and the four clauses after it in
//! `spec/04-abi.md`), called from C through the runtime archive.
//!
//! As `host_entries_abi.rs` does for the host entries, this gate reads the
//! chapter and not the runtime's source: it copies the chapter's C block
//! into `region1.h`, compiles `fixtures/region_entries/region1.c` (C only,
//! no wolf) against it with `$CC`, else `cc`, links it with the runtime
//! archive (the one the test's `wolf` links, `lane_exit::runtime()`, or the
//! archive `WOLF_RT_ARCHIVE` names, such as a shipped release's), and runs
//! it once for each case. An entry that is renamed, removed or changed in
//! what it does fails here.
//!
//! The link is unix-shaped, as in `c_membrane_link.rs`; the chapter's own
//! checks run everywhere.

mod lane_exit;

use std::path::Path;

/// The entries' names, written once: the C program gets them as macros.
/// (macro, entry, the clause that states it)
const ENTRIES: [(&str, &str, &str); 5] = [
    ("NEW", "__wolf_rt_region1_new", "abi.native.region.new"),
    (
        "ENTER",
        "__wolf_rt_region1_enter",
        "abi.native.region.enter",
    ),
    ("FREE", "__wolf_rt_region1_free", "abi.native.region.free"),
    (
        "MAP_ENTER",
        "__wolf_rt_map1_enter",
        "abi.native.region.map_enter",
    ),
    ("LEAVE", LEAVE, "abi.native.region"),
];

/// The one entry that keeps its unversioned name.
const LEAVE: &str = "__wolf_rt_region_ambient_leave";

/// What the versioned names begin with.
const VERSIONED: [&str; 2] = ["__wolf_rt_region1_", "__wolf_rt_map1_"];

fn spec_text() -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/04-abi.md");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The lines of the clause `anchor`: from the bullet that opens it to the
/// next clause bullet or heading.
fn clause(spec: &str, anchor: &str) -> Vec<String> {
    let open = format!("- `[{anchor}]`");
    let mut lines = spec.lines().skip_while(|l| !l.starts_with(&open));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("spec/04-abi.md has no clause `[{anchor}]`"));
    let mut out = vec![first.to_string()];
    out.extend(
        lines
            .take_while(|l| !l.starts_with("- `[") && !l.starts_with('#'))
            .map(str::to_string),
    );
    out
}

/// The C block of `[abi.native.region]`, its list indentation removed: the
/// declarations a second implementation compiles against.
fn c_block(spec: &str) -> String {
    let lines = clause(spec, "abi.native.region");
    let mut inside = lines
        .iter()
        .skip_while(|l| l.trim() != "```c")
        .skip(1)
        .peekable();
    assert!(
        inside.peek().is_some(),
        "`[abi.native.region]` has a ```c block"
    );
    let mut out = String::new();
    for l in inside {
        if l.trim() == "```" {
            return out;
        }
        out.push_str(l.strip_prefix("  ").unwrap_or(l));
        out.push('\n');
    }
    panic!("the ```c block closes");
}

/// The entries the C block declares: every `__wolf_rt_` name that a `(`
/// follows.
fn declared_entries(block: &str) -> Vec<String> {
    let mut out: Vec<String> = block
        .match_indices("__wolf_rt_")
        .filter_map(|(at, _)| {
            let tail = &block[at..];
            let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
            tail[end..]
                .starts_with('(')
                .then(|| tail[..end].to_string())
        })
        .collect();
    out.sort();
    out
}

fn is_versioned(name: &str) -> bool {
    VERSIONED.iter().any(|v| name.starts_with(v))
}

#[test]
fn the_chapter_states_the_region_entries() {
    let spec = spec_text();
    let mut want: Vec<&str> = ENTRIES.iter().map(|&(_, entry, _)| entry).collect();
    want.sort_unstable();
    assert_eq!(
        declared_entries(&c_block(&spec)),
        want,
        "the C block declares exactly the published entries"
    );
    for (_, entry, anchor) in ENTRIES {
        assert!(
            clause(&spec, anchor)
                .join("\n")
                .contains(&format!("`{entry}`")),
            "`[{anchor}]` states {entry}"
        );
        assert_eq!(
            is_versioned(entry),
            entry != LEAVE,
            "{entry}: its contract's version is in its name"
        );
        assert!(
            entry == LEAVE || !wolf_codegen_clif::RT_SYMBOLS.iter().any(|s| s.0 == entry),
            "{entry} is a wrapper: the compiler's own lowering does not call it"
        );
    }
}

#[cfg(unix)]
mod linked {
    use super::{ENTRIES, LEAVE, c_block, declared_entries, is_versioned, lane_exit, spec_text};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    fn cc() -> String {
        std::env::var("CC").unwrap_or_else(|_| "cc".to_string())
    }

    /// The runtime archive the test's `wolf` links, unless `WOLF_RT_ARCHIVE`
    /// names another.
    fn archive() -> PathBuf {
        if let Some(p) = std::env::var_os("WOLF_RT_ARCHIVE") {
            return PathBuf::from(p);
        }
        lane_exit::runtime().to_path_buf()
    }

    /// `region1.c` compiled against the chapter's C block and linked with
    /// the archive, once per test process; the error is the compiler's or
    /// the linker's own words.
    fn program() -> &'static Path {
        static PROGRAM: OnceLock<Result<PathBuf, String>> = OnceLock::new();
        match PROGRAM.get_or_init(build) {
            Ok(p) => p,
            Err(e) => panic!("{e}"),
        }
    }

    fn build() -> Result<PathBuf, String> {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("region_entries_abi");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        std::fs::write(dir.join("region1.h"), c_block(&spec_text()))
            .map_err(|e| format!("write region1.h: {e}"))?;
        let fixture = "tests/fixtures/region_entries/region1.c";
        let obj = dir.join("region1.o");
        let mut compile = Command::new(cc());
        compile.args(["-std=gnu11", "-O1", "-Wall", "-Wextra", "-Werror", "-c"]);
        for (name, entry, _) in ENTRIES {
            compile.arg(format!("-D{name}={entry}"));
        }
        let out = compile
            .arg("-I")
            .arg(&dir)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture))
            .arg("-o")
            .arg(&obj)
            .output()
            .map_err(|e| format!("no C compiler ({}: {e}): this gate needs one", cc()))?;
        if !out.status.success() {
            return Err(format!(
                "{} on region1.c against the chapter's declarations: {}",
                cc(),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let exe = dir.join("region1");
        let mut link = Command::new(cc());
        link.arg("-o").arg(&exe).arg(&obj).arg(archive());
        if cfg!(target_os = "macos") {
            link.args(["-lpthread", "-lm"]);
        } else {
            link.args(["-lpthread", "-ldl", "-lm"]);
        }
        let out = link.output().map_err(|e| format!("link: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "linking region1.c with {}: {}",
                archive().display(),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(exe)
    }

    /// A case the C program judges: exit 0, nothing on standard error, and
    /// exactly the checks in `want`, in order, all passed.
    fn judged(case: &str, want: &[&str]) {
        let out = Command::new(program())
            .env("REGION1_CASE", case)
            .output()
            .expect("the C program runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let report = format!("case {case}: {}\n{stdout}{stderr}", out.status);
        let mut lines: Vec<String> = want.iter().map(|n| format!("PASS {n}")).collect();
        lines.push(format!("REGION1 pass={} fail=0", want.len()));
        assert_eq!(stdout.lines().collect::<Vec<_>>(), lines, "{report}");
        assert_eq!(out.status.code(), Some(0), "{report}");
        assert!(stderr.is_empty(), "{report}");
    }

    #[test]
    fn the_archive_defines_exactly_the_chapter_entries() {
        let rt = archive();
        let mut nm = Command::new("nm");
        nm.args(["-g", "--defined-only"]);
        if cfg!(target_os = "macos") {
            nm.arg("--no-llvm-bc");
        }
        let out = nm.arg(&rt).output().expect("nm runs");
        assert!(
            out.status.success(),
            "nm {}: {}",
            rt.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        let mut defined: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace().rev();
                let name = f.next()?;
                let kind = f.next()?;
                // A Mach-O symbol has one more leading underscore.
                let name = name
                    .strip_prefix('_')
                    .filter(|n| n.starts_with("__wolf_rt_"))
                    .unwrap_or(name);
                (kind == "T" && (is_versioned(name) || name == LEAVE)).then(|| name.to_string())
            })
            .collect();
        defined.sort();
        defined.dedup();
        assert_eq!(
            defined,
            declared_entries(&c_block(&spec_text())),
            "the region entries {} defines against the chapter's C block",
            rt.display()
        );
    }

    #[test]
    fn new_makes_an_empty_region() {
        judged(
            "new",
            &[
                "new-not-null",
                "new-distinct",
                "new-ledger-zero",
                "new-live-unmoved",
                "new-ambient-unmoved",
            ],
        );
    }

    #[test]
    fn enter_answers_the_previous_region() {
        judged(
            "enter",
            &[
                "enter-from-root",
                "enter-places",
                "enter-nested",
                "enter-root",
                "enter-no-charge",
                "enter-root-places",
                "enter-thread",
                "leave-inner",
                "leave-outer",
                "leave-root",
            ],
        );
    }

    #[test]
    fn free_returns_the_storage() {
        judged(
            "free",
            &[
                "free-held-before",
                "free-returns-all",
                "free-empty",
                "free-only-its-own",
                "free-other-thread",
            ],
        );
    }

    #[test]
    fn map_enter_makes_the_maps_region_ambient() {
        let mut want = Vec::new();
        for map in ["empty", "grown", "root"] {
            for check in ["answer", "no-charge", "inside", "after", "intact"] {
                want.push(format!("map-{map}-{check}"));
            }
        }
        want.push("map-as-list".to_string());
        judged("map", &want.iter().map(String::as_str).collect::<Vec<_>>());
    }
}
