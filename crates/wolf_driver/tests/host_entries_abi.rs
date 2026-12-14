//! The two published host entries, as the ABI chapter states them
//! (`[abi.native.host]`, `[abi.native.host.env_args]`,
//! `[abi.native.host.fs_read_text]` in `spec/04-abi.md`, wolf-lang#1273),
//! called from C through the runtime archive.
//!
//! A second implementation reads the chapter, not the runtime's source, so
//! this gate does too: it copies the chapter's C block into `host1.h`,
//! compiles `fixtures/host_entries/host1.c` (C only, no wolf) against it with
//! `$CC`, else `cc`, links it with the runtime archive (the one the test's
//! `wolf` links, `lane_exit::runtime()`, or the archive `WOLF_RT_ARCHIVE`
//! names, such as a shipped release's), and runs it once per case. The C
//! program checks every success layout, every failure tag and the
//! `os_error()` word after it, storage and charging, and the preconditions;
//! this file checks what only a parent can see (the argument trap's status
//! and its whole standard error) and that the archive defines exactly the
//! `host1` entries the chapter declares.
//!
//! The link is unix-shaped (`cc`, the platform's pthread/dl/m set), as in
//! `c_membrane_link.rs`; the chapter's own checks run everywhere.

mod lane_exit;

use std::path::Path;

fn spec_text() -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/04-abi.md");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The lines of the clause `anchor`: from the bullet that opens it to the
/// next clause bullet or heading.
fn clause(spec: &str, anchor: &str) -> Vec<String> {
    let open = format!("- `[{anchor}]`");
    let start = spec
        .lines()
        .position(|l| l.starts_with(&open))
        .unwrap_or_else(|| panic!("spec/04-abi.md has no clause `[{anchor}]`"));
    let mut out = vec![spec.lines().nth(start).unwrap_or_default().to_string()];
    for line in spec.lines().skip(start + 1) {
        if line.starts_with("- `[") || line.starts_with('#') {
            break;
        }
        out.push(line.to_string());
    }
    out
}

/// The clause's words with its line breaks and indentation folded.
fn folded(lines: &[String]) -> String {
    lines.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ")
}

/// The C block of `[abi.native.host]`, as written, its list indentation
/// removed: the declarations a second implementation compiles against.
fn c_block(spec: &str) -> String {
    let lines = clause(spec, "abi.native.host");
    let open = lines
        .iter()
        .position(|l| l.trim() == "```c")
        .expect("`[abi.native.host]` has a ```c block");
    let close = lines[open + 1..]
        .iter()
        .position(|l| l.trim() == "```")
        .map(|i| open + 1 + i)
        .expect("the ```c block closes");
    let mut out = String::new();
    for l in &lines[open + 1..close] {
        out.push_str(l.strip_prefix("  ").unwrap_or(l));
        out.push('\n');
    }
    out
}

/// The entries the C block declares: every `__wolf_rt_host1_` name that a
/// `(` follows.
fn declared_entries(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(at) = rest.find("__wolf_rt_host1_") {
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(tail.len());
        if tail[end..].starts_with('(') {
            out.push(tail[..end].to_string());
        }
        rest = &tail[end..];
    }
    out.sort();
    out.dedup();
    out
}

#[test]
fn the_chapter_states_both_entries() {
    let spec = spec_text();
    let scope = folded(&clause(&spec, "abi.native.host"));
    for words in [
        "Only these two entries are covered.",
        "stays internal until v1",
        "`wolf-abi-3`",
        "first defined by the runtime archive of wolf 0.2.47",
    ] {
        assert!(
            scope.contains(words),
            "`[abi.native.host]` must say {words:?}"
        );
    }
    assert_eq!(
        declared_entries(&c_block(&spec)),
        ["__wolf_rt_host1_env_args", "__wolf_rt_host1_fs_read_text"],
        "the C block declares exactly the two entries"
    );
    let items = [
        "1. *Symbol.*",
        "2. *Prototype.*",
        "3. *Success.*",
        "4. *Failure.*",
        "5. *Causes and tags.*",
        "6. *Storage.*",
        "7. *",
        "8. *Preconditions.*",
    ];
    for (anchor, entry) in [
        ("abi.native.host.env_args", "__wolf_rt_host1_env_args"),
        (
            "abi.native.host.fs_read_text",
            "__wolf_rt_host1_fs_read_text",
        ),
    ] {
        let lines = clause(&spec, anchor);
        let text = folded(&lines);
        assert!(text.contains(entry), "`[{anchor}]` names {entry}");
        let mut at = 0;
        for item in items {
            let found = lines[at..]
                .iter()
                .position(|l| l.trim_start().starts_with(item))
                .unwrap_or_else(|| panic!("`[{anchor}]` lacks item {item:?} in order"));
            at += found + 1;
        }
    }
}

#[cfg(unix)]
mod linked {
    use super::{c_block, declared_entries, lane_exit, spec_text};
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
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

    fn scratch() -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join("host_entries_abi")
    }

    /// `host1.c` compiled against the chapter's C block and linked with the
    /// archive, once per test process; the error is the compiler's or the
    /// linker's own words.
    fn program() -> &'static Path {
        static PROGRAM: OnceLock<Result<PathBuf, String>> = OnceLock::new();
        match PROGRAM.get_or_init(build) {
            Ok(p) => p,
            Err(e) => panic!("{e}"),
        }
    }

    fn build() -> Result<PathBuf, String> {
        let dir = scratch().join("build");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        std::fs::write(dir.join("host1.h"), c_block(&spec_text()))
            .map_err(|e| format!("write host1.h: {e}"))?;
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/host_entries/host1.c");
        let obj = dir.join("host1.o");
        let out = Command::new(cc())
            .args(["-std=gnu11", "-O1", "-Wall", "-Wextra", "-Werror", "-c"])
            .arg("-I")
            .arg(&dir)
            .arg(&src)
            .arg("-o")
            .arg(&obj)
            .output()
            .map_err(|e| format!("no C compiler ({}: {e}): this gate needs one", cc()))?;
        if !out.status.success() {
            return Err(format!(
                "{} on host1.c against the chapter's declarations: {}",
                cc(),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let exe = dir.join("host1");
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
                "linking host1.c with {}: {}",
                archive().display(),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(exe)
    }

    /// Make a tree removable again: the fixtures include a file and a
    /// directory with no permissions.
    fn reopen(dir: &Path) {
        for p in [dir.join("shut"), dir.join("locked.txt")] {
            if p.exists() {
                let _ = Command::new("chmod").arg("u+rwx").arg(&p).status();
            }
        }
    }

    /// The fixtures, once per test process: the clause's cases as files.
    fn fixtures() -> &'static Path {
        static DIR: OnceLock<PathBuf> = OnceLock::new();
        DIR.get_or_init(|| {
            let dir = scratch().join("files");
            reopen(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("tree")).expect("mkdir tree");
            std::fs::create_dir_all(dir.join("shut")).expect("mkdir shut");
            std::fs::write(dir.join("data.txt"), "h\u{e9}llo\nwolf\n").expect("data.txt");
            std::fs::write(dir.join("empty.txt"), "").expect("empty.txt");
            std::fs::write(dir.join("bad.txt"), [0xff, 0xfe, 0x41, 0x0a]).expect("bad.txt");
            std::fs::write(dir.join("locked.txt"), "secret\n").expect("locked.txt");
            std::fs::write(dir.join("shut/inner.txt"), "inner\n").expect("inner.txt");
            for (mode, p) in [("000", "locked.txt"), ("000", "shut")] {
                let ok = Command::new("chmod")
                    .arg(mode)
                    .arg(dir.join(p))
                    .status()
                    .is_ok_and(|s| s.success());
                assert!(ok, "chmod {mode} {p}");
            }
            dir
        })
    }

    fn run(case: &str, args: &[&OsStr]) -> Output {
        let dir = fixtures();
        Command::new(program())
            .args(args)
            .current_dir(dir)
            .env("HOST1_CASE", case)
            .env("HOST1_DIR", dir)
            .output()
            .expect("the C program runs")
    }

    fn as_root() -> bool {
        Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
    }

    /// A case the C program judges: exit 0, no `FAIL`, every name in `want`
    /// passed, and a skip only where `may_skip` allows one.
    fn judged(case: &str, args: &[&OsStr], want: &[String], may_skip: &dyn Fn(&str) -> bool) {
        let out = run(case, args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let report = format!(
            "case {case}: status {:?}\n{stdout}{stderr}",
            out.status.code()
        );
        let mut passed = BTreeSet::new();
        for line in stdout.lines() {
            if let Some(name) = line.strip_prefix("PASS ") {
                passed.insert(name.to_string());
            } else if let Some(rest) = line.strip_prefix("SKIP ") {
                let name = rest.split(' ').next().unwrap_or_default();
                assert!(may_skip(name), "{name} may not skip here\n{report}");
                passed.insert(name.to_string());
            }
        }
        assert!(!stdout.lines().any(|l| l.starts_with("FAIL ")), "{report}");
        assert_eq!(out.status.code(), Some(0), "{report}");
        for name in want {
            assert!(passed.contains(name), "{name} did not pass\n{report}");
        }
        assert!(stderr.is_empty(), "nothing on standard error\n{report}");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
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
                let name = name
                    .strip_prefix('_')
                    .filter(|n| n.starts_with("__wolf_rt_"))
                    .unwrap_or(name);
                (kind == "T" && name.starts_with("__wolf_rt_host1_")).then(|| name.to_string())
            })
            .collect();
        defined.sort();
        defined.dedup();
        assert_eq!(
            defined,
            declared_entries(&c_block(&spec_text())),
            "the `host1` entries {} defines against the chapter's C block",
            rt.display()
        );
    }

    #[test]
    fn fs_read_text_answers_per_the_chapter() {
        let rows = [
            "fs-data",
            "fs-empty",
            "fs-missing",
            "fs-missing-dir",
            "fs-empty-path",
            "fs-directory",
            "fs-through-file",
            "fs-utf8",
            "fs-nul",
            "fs-path-not-utf8",
            "fs-negative-len",
            "fs-null-path",
            "fs-denied",
            "fs-denied-dir",
        ];
        let mut want = names(&[
            "fs-errno-numbers",
            "fs-absolute",
            "fs-fresh",
            "fs-thread",
            "fs-no-charge",
            "fs-capped",
        ]);
        for phase in ["before-start", "after-start"] {
            want.extend(rows.iter().map(|r| format!("{r}-{phase}")));
        }
        let root = as_root();
        judged("fs", &[], &want, &|n| root && n.starts_with("fs-denied"));
    }

    #[test]
    fn env_args_answers_the_recorded_argv() {
        let args = [
            OsStr::new("one"),
            OsStr::new("two words"),
            OsStr::new(""),
            OsStr::new("\u{e9}"),
        ];
        let want = names(&[
            "args-layout",
            "args-second-call",
            "args-fresh",
            "args-first-intact",
        ]);
        judged("args", &args, &want, &|_| false);
    }

    #[test]
    fn env_args_reads_the_main_start_record() {
        let args = [
            OsStr::new("real-a"),
            OsStr::new("real-b"),
            OsStr::new("real-c"),
        ];
        judged("args-synthetic", &args, &names(&["args-record"]), &|_| {
            false
        });
    }

    #[test]
    fn env_args_of_an_absent_argv_is_empty() {
        let args = [OsStr::new("a"), OsStr::new("b")];
        for which in ["argc0", "null", "only0"] {
            let case = format!("args-absent-{which}");
            judged(&case, &args, std::slice::from_ref(&case), &|_| false);
        }
    }

    /// Item 7: status 134, the buffered `start` written, and standard error
    /// exactly the two lines, with no site line.
    fn traps(args: &[&OsStr], index: usize) {
        let out = run("args-trap", args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let report = format!(
            "status {:?}\nstdout {stdout:?}\nstderr {stderr:?}",
            out.status.code()
        );
        assert_eq!(out.status.code(), Some(134), "{report}");
        assert_eq!(stdout, "start\n", "{report}");
        assert_eq!(
            stderr,
            format!(
                "wolf-trap: argument-utf8\n  argument {index} is not UTF-8; read it with env_args_bytes()\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn env_args_traps_on_the_first_bad_argument() {
        traps(&[OsStr::from_bytes(b"\xff")], 1);
    }

    #[test]
    fn env_args_traps_naming_the_second_argument() {
        traps(&[OsStr::new("ok"), OsStr::from_bytes(b"a\xffb")], 2);
    }

    #[test]
    fn env_args_charges_the_ambient_region() {
        let args = [OsStr::new("one")];
        judged(
            "args-charged",
            &args,
            &names(&["args-in-region", "args-charged"]),
            &|_| false,
        );
        let out = run("args-cap", &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let report = format!(
            "status {:?}\nstdout {stdout:?}\nstderr {stderr:?}",
            out.status.code()
        );
        assert_eq!(out.status.code(), Some(134), "{report}");
        assert_eq!(stdout, "start\n", "{report}");
        assert_eq!(stderr, "wolf-trap: alloc-contract\n", "{report}");
    }
}
