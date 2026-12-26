//! `wolf build --strip=debug|all` and `wolf run --strip=debug|all`.
//!
//! - ELF, the default link line: `--strip=debug` leaves no `.debug_*` section and keeps `.symtab`;
//!   `--strip=all` leaves neither.
//! - Mach-O: `--strip=debug` writes no debug map and no `.dSYM`; `--strip=all` also leaves no wolf
//!   function name in the symbol table.
//! - Every level keeps wolf's own trap report (`at file:line:col`), which comes from sites compiled
//!   into the program, not from DWARF.
//! - A selected linker receives the strip flag, a selection named `ligature` included (ligature
//!   strips since ligature#55).
//! - A freestanding target refuses `--strip` by name, as it refuses `--cold-function`; so does the
//!   hosted Windows link, which has no strip level yet.
//!
//! Each host runs the rows for its own format and says why it stops on the others. The release
//! tier runs where it targets the host (linux/x86-64 and macOS/aarch64).

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const RELEASE_HOST: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"))
    || cfg!(all(target_os = "macos", target_arch = "aarch64"));

fn tiers() -> Vec<(&'static str, &'static [&'static str])> {
    let mut t: Vec<(&'static str, &'static [&'static str])> = vec![("debug", &[])];
    if RELEASE_HOST {
        t.push(("release", &["--release"]));
    } else {
        eprintln!("note: the release tier does not target this host; its legs do not run");
    }
    t
}

fn repo(rel: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    assert!(p.is_file(), "missing: {}", p.display());
    p
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory holding `src` as `p.lu`.
fn scratch(tag: &str, src: &Path) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("strip_lanes")
        .join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::copy(src, dir.join("p.lu")).expect("copy the program");
    dir
}

fn wolf(dir: &Path, args: &[&str]) -> Output {
    Command::new(lane_exit::wolf())
        .current_dir(dir)
        .args(args)
        .env("SHELL", "/bin/sh")
        .output()
        .expect("wolf runs")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Build `p.lu` in `dir` as `exe` with `flags`, asserting success.
fn build(dir: &Path, exe: &str, tier: &[&str], flags: &[&str]) -> PathBuf {
    let mut args = vec!["build", "--no-cache"];
    args.extend_from_slice(tier);
    args.extend_from_slice(flags);
    args.extend_from_slice(&["p.lu", "-o", exe]);
    let out = wolf(dir, &args);
    assert!(out.status.success(), "wolf {args:?}: {}", text(&out.stderr));
    dir.join(exe)
}

fn run(exe: &Path) -> (Option<i32>, String, String) {
    let out = Command::new(exe).output().expect("the program runs");
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

/// The section names of an object file.
fn sections(exe: &Path) -> Vec<String> {
    use object::{Object, ObjectSection};
    let bytes = std::fs::read(exe).expect("read the executable");
    let file = object::File::parse(&*bytes).expect("the executable parses");
    file.sections()
        .filter_map(|s| s.name().ok().map(String::from))
        .collect()
}

/// The names in an ELF executable's `.symtab` (none when it has none).
fn symtab_names(exe: &Path) -> Vec<String> {
    use object::{Object, ObjectSymbol};
    let bytes = std::fs::read(exe).expect("read the executable");
    let file = object::File::parse(&*bytes).expect("the executable parses");
    file.symbols()
        .filter_map(|s| s.name().ok().map(String::from))
        .collect()
}

fn has_debug(names: &[String]) -> bool {
    names.iter().any(|n| n.starts_with(".debug_"))
}

/// ELF: `--strip=debug` drops every `.debug_*` section and keeps the symbol table, on each tier;
/// the program runs as the default build does.
#[test]
fn strip_debug_drops_the_dwarf_and_keeps_the_symbols() {
    if !cfg!(target_os = "linux") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "linux",
            "the ELF rows run on Linux; this host's format has its own rows",
        );
        return;
    }
    for (tier, flags) in tiers() {
        let dir = scratch("debug", &repo("corpus/hello.lu"));
        let plain = build(&dir, "plain", flags, &[]);
        let stripped = build(&dir, "stripped", flags, &["--strip=debug"]);
        let names = sections(&stripped);
        assert!(!has_debug(&names), "{tier}: debug sections left: {names:?}");
        assert!(
            names.iter().any(|n| n == ".symtab"),
            "{tier}: no .symtab: {names:?}"
        );
        assert!(
            symtab_names(&stripped).iter().any(|n| n == "main"),
            "{tier}: the symbol table does not name main"
        );
        assert_eq!(
            run(&stripped),
            run(&plain),
            "{tier}: the stripped program behaves differently"
        );
    }
}

/// ELF: `--strip=all` drops the symbol table as well.
#[test]
fn strip_all_drops_the_symbol_table_too() {
    if !cfg!(target_os = "linux") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "linux",
            "the ELF rows run on Linux; this host's format has its own rows",
        );
        return;
    }
    for (tier, flags) in tiers() {
        let dir = scratch("all", &repo("corpus/hello.lu"));
        let plain = build(&dir, "plain", flags, &[]);
        let stripped = build(&dir, "stripped", flags, &["--strip=all"]);
        let names = sections(&stripped);
        assert!(!has_debug(&names), "{tier}: debug sections left: {names:?}");
        assert!(
            !names.iter().any(|n| n == ".symtab"),
            "{tier}: .symtab left: {names:?}"
        );
        assert_eq!(
            run(&stripped),
            run(&plain),
            "{tier}: the stripped program behaves differently"
        );
    }
}

/// Every level keeps the two-line trap report byte for byte: the site comes from the program,
/// not from DWARF or symbols.
#[test]
fn a_stripped_program_still_reports_its_trap_site() {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "unix",
            "the strip rows run on Linux and macOS",
        );
        return;
    }
    for (tier, flags) in tiers() {
        let dir = scratch("trap", &repo("corpus/overflow.lu"));
        let plain = run(&build(&dir, "plain", flags, &[]));
        assert_eq!(plain.0, Some(134), "{tier}: the program traps: {plain:?}");
        let lines: Vec<&str> = plain.2.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some("wolf-trap: overflow"),
            "{tier}: {plain:?}"
        );
        assert!(
            lines
                .get(1)
                .is_some_and(|l| l.starts_with("  at ") && l.contains("p.lu:")),
            "{tier}: the default build names its site: {plain:?}"
        );
        for level in ["--strip=debug", "--strip=all"] {
            let exe = format!("s{}", &level[8..]);
            let stripped = run(&build(&dir, &exe, flags, &[level]));
            assert_eq!(stripped, plain, "{tier} {level}: the trap report changed");
        }
    }
}

fn nm(args: &[&str], exe: &Path) -> String {
    let out = Command::new("nm")
        .args(args)
        .arg(exe)
        .output()
        .expect("nm runs");
    text(&out.stdout)
}

/// Mach-O: `--strip=debug` writes no debug map and no `.dSYM`.
#[test]
fn macos_strip_debug_writes_no_dsym() {
    if !cfg!(target_os = "macos") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "macos",
            "the Mach-O rows run on macOS",
        );
        return;
    }
    for (tier, flags) in tiers() {
        let dir = scratch("mdebug", &repo("corpus/hello.lu"));
        let plain = build(&dir, "plain", flags, &[]);
        let stripped = build(&dir, "stripped", flags, &["--strip=debug"]);
        assert!(
            !dir.join("stripped.dSYM").exists(),
            "{tier}: a .dSYM was written"
        );
        assert!(
            !nm(&["-a"], &stripped).lines().any(|l| l.contains(" OSO ")),
            "{tier}: the debug map is still there"
        );
        assert_eq!(
            run(&stripped),
            run(&plain),
            "{tier}: the stripped program behaves differently"
        );
    }
}

/// Mach-O: `--strip=all` leaves no function name in the symbol table. The default build defines
/// hundreds of symbols (the runtime's alone); the stripped one keeps at most the loader's header and
/// `_main`, and no wolf name (`_W…$`, which Mach-O shows as `__W…$`).
#[test]
fn macos_strip_all_leaves_no_function_names() {
    if !cfg!(target_os = "macos") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "macos",
            "the Mach-O rows run on macOS",
        );
        return;
    }
    let defined = |exe: &Path| -> Vec<String> {
        nm(&["-U"], exe)
            .lines()
            .filter_map(|l| l.split_whitespace().last().map(String::from))
            .collect()
    };
    let wolf_fn = |s: &String| {
        let s = s.trim_start_matches('_');
        s.starts_with('W') && s.contains('$')
    };
    for (tier, flags) in tiers() {
        let dir = scratch("mall", &repo("corpus/hello.lu"));
        let plain = build(&dir, "plain", flags, &[]);
        let before = defined(&plain);
        assert!(
            before.len() > 100,
            "{tier}: the default build defines {} symbols",
            before.len()
        );
        let stripped = build(&dir, "stripped", flags, &["--strip=all"]);
        assert!(
            !dir.join("stripped.dSYM").exists(),
            "{tier}: a .dSYM was written"
        );
        let left: Vec<String> = defined(&stripped)
            .into_iter()
            .filter(|s| s != "__mh_execute_header" && s != "_main")
            .collect();
        assert!(left.is_empty(), "{tier}: symbols left: {left:?}");
        assert!(
            !defined(&stripped).iter().any(wolf_fn),
            "{tier}: a wolf name is left"
        );
        assert_eq!(
            run(&stripped),
            run(&plain),
            "{tier}: the stripped program behaves differently"
        );
    }
}

/// A guard, before and after: without the flag the debug information is where it always was.
#[test]
fn the_default_build_keeps_its_debug_info() {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "unix",
            "the strip rows run on Linux and macOS",
        );
        return;
    }
    for (tier, flags) in tiers() {
        let dir = scratch("default", &repo("corpus/hello.lu"));
        let exe = build(&dir, "plain", flags, &[]);
        if cfg!(target_os = "linux") {
            let names = sections(&exe);
            for want in [".debug_info", ".debug_line"] {
                assert!(
                    names.iter().any(|n| n == want),
                    "{tier}: {want} missing: {names:?}"
                );
            }
        } else {
            assert!(dir.join("plain.dSYM").is_dir(), "{tier}: no .dSYM");
        }
    }
}

/// A recording linker: writes its arguments, one per line, then links with `cc`.
fn recording_linker(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexec cc \"$@\"\n",
            dir.join("linker-args").display()
        ),
    )
    .expect("write the recording linker");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    path
}

/// A selected linker receives the strip flag on its cc-shaped line.
#[test]
fn a_selected_linker_receives_the_strip_flag() {
    if !cfg!(target_os = "linux") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "linux",
            "a selected linker serves native Linux ELF links only",
        );
        return;
    }
    for (level, flag) in [
        ("--strip=debug", "-Wl,--strip-debug"),
        ("--strip=all", "-Wl,--strip-all"),
    ] {
        let dir = scratch("linker", &repo("corpus/hello.lu"));
        let linker = recording_linker(&dir, "rec-cc");
        let out = wolf(
            &dir,
            &[
                "build",
                "--no-cache",
                level,
                "--linker",
                linker.to_str().unwrap(),
                "p.lu",
                "-o",
                "p",
            ],
        );
        assert!(out.status.success(), "{level}: {}", text(&out.stderr));
        let args = std::fs::read_to_string(dir.join("linker-args")).expect("the linker ran");
        assert!(
            args.lines().any(|a| a == flag),
            "{level}: {flag} not passed:\n{args}"
        );
    }
}

/// A selection named `ligature` receives the strip flag as any selected linker does: ligature
/// strips since ligature#55, so wolf no longer refuses `--strip` for it.
#[test]
fn a_selected_ligature_receives_the_strip_flag() {
    if !cfg!(target_os = "linux") {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "linux",
            "a selected linker serves native Linux ELF links only",
        );
        return;
    }
    for (level, flag) in [
        ("--strip=debug", "-Wl,--strip-debug"),
        ("--strip=all", "-Wl,--strip-all"),
    ] {
        let dir = scratch("ligature", &repo("corpus/hello.lu"));
        let linker = recording_linker(&dir, "ligature");
        let out = wolf(
            &dir,
            &[
                "build",
                "--no-cache",
                level,
                "--linker",
                linker.to_str().unwrap(),
                "p.lu",
                "-o",
                "p",
            ],
        );
        assert!(out.status.success(), "{level}: {}", text(&out.stderr));
        let args = std::fs::read_to_string(dir.join("linker-args")).expect("the linker ran");
        assert!(
            args.lines().any(|a| a == flag),
            "{level}: {flag} not passed:\n{args}"
        );
        assert!(dir.join("p").is_file(), "{level}: no program");
    }
}

/// A bare `--strip` or an unknown level is refused, naming the two levels.
#[test]
fn strip_takes_a_level() {
    let dir = scratch("level", &repo("corpus/hello.lu"));
    for bad in ["--strip", "--strip=", "--strip=symbols"] {
        for cmd in ["build", "run"] {
            let out = wolf(&dir, &[cmd, bad, "p.lu"]);
            let err = text(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "wolf {cmd} {bad}: {err}");
            assert!(
                err.contains("--strip=debug") && err.contains("--strip=all"),
                "wolf {cmd} {bad}: {err}"
            );
        }
    }
}

/// A cached script's key includes the level: run warm, then with `--strip=debug`, it builds again.
#[test]
fn a_warm_script_does_not_ignore_strip() {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "unix",
            "the strip rows run on Linux and macOS",
        );
        return;
    }
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("strip_lanes")
        .join(format!(
            "script-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("scratch home");
    let source = root.join("s.lu");
    std::fs::write(&source, "#!/usr/bin/env wolf\nfn main() -> int { 0 }\n")
        .expect("write the script");
    let call = |flags: &[&str]| -> String {
        let out = Command::new(lane_exit::wolf())
            .args(["run", "--verbose"])
            .args(flags)
            .arg(&source)
            .env("WOLF_CACHE", root.join("cache"))
            .env("HOME", &home)
            .env("SHELL", "/bin/sh")
            .output()
            .expect("wolf runs");
        let err = text(&out.stderr);
        assert!(out.status.success(), "wolf run {flags:?}: {err}");
        err
    };
    let warm = |err: &str| err.contains("warm —");
    assert!(!warm(&call(&[])), "the first run builds");
    assert!(warm(&call(&[])), "the same setting is warm");
    assert!(
        !warm(&call(&["--strip=debug"])),
        "--strip=debug must not reuse the unstripped build"
    );
    assert!(
        warm(&call(&["--strip=debug"])),
        "the same level is warm again"
    );
    assert!(
        !warm(&call(&["--strip=all"])),
        "--strip=all is its own build"
    );
}

/// A freestanding target controls its sections through its linker script: `--strip` is refused by
/// name once the target is known, before codegen, as `--cold-function` is. The refusal follows the
/// target, not the host or a linker selection: neither the hosted Windows link nor ligature is ever
/// reached by a freestanding build, so a Windows host and a `WOLF_LD` naming ligature give the same
/// refusal. Every host runs this row.
#[test]
fn a_freestanding_build_refuses_strip_by_name() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("strip_lanes")
        .join(format!(
            "free-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::write(dir.join("f.lu"), "export fn helper(x: i64) -> i64 { x }\n").unwrap();
    for level in ["--strip=debug", "--strip=all"] {
        for ld in [None, Some("ligature")] {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.current_dir(&dir)
                .args([
                    "build",
                    "--target",
                    "x86_64-unknown-none",
                    "--emit=obj",
                    level,
                    "f.lu",
                ])
                .env("SHELL", "/bin/sh")
                .env_remove("WOLF_LD");
            if let Some(ld) = ld {
                cmd.env("WOLF_LD", ld);
            }
            let out = cmd.output().expect("wolf runs");
            let err = text(&out.stderr);
            let leg = format!("{level}, WOLF_LD={}", ld.unwrap_or("unset"));
            assert_eq!(out.status.code(), Some(2), "{leg}: {err}");
            assert!(
                err.contains("--strip requires a hosted link"),
                "{leg}: {err}"
            );
            let written: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".o") || n.ends_with(".obj"))
                .collect();
            assert!(
                written.is_empty(),
                "{leg}: an object was written: {written:?}"
            );
        }
    }
}

/// The hosted Windows link has no strip level yet: a hosted build on Windows refuses `--strip` by
/// name once the target is known to be hosted, before codegen and before any link.
#[test]
fn the_windows_link_refuses_strip_by_name() {
    if !cfg!(windows) {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "windows",
            "the Windows row runs on Windows",
        );
        return;
    }
    let dir = scratch("win", &repo("corpus/hello.lu"));
    for level in ["--strip=debug", "--strip=all"] {
        let out = wolf(&dir, &["build", "--no-cache", level, "p.lu", "-o", "p.exe"]);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{level}: {err}");
        assert!(
            err.contains("--strip is not supported for the hosted Windows link"),
            "{level}: {err}"
        );
        assert!(!dir.join("p.exe").exists(), "{level}: a program was built");
    }
}
