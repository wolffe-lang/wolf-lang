//! W1: on Linux, `wolf build` links with the ligature installed beside it.
//!
//! The order is `--linker`, then `WOLF_LD`, then a `ligature` in the directory
//! of the running `wolf` (where its runtime archive and std are found too),
//! then today's `cc`. The default says once which ligature it used and its
//! version, because a binary's bytes depend on the linker. A file named
//! `ligature` that cannot be run is passed over, and the build says so. The
//! default ligature gets what any selected linker gets: the stable layout's
//! ordering block (ligature#51) and, for `--strip`, the strip flag (#55).
//!
//! Each row copies the `wolf` under test into its own directory, since wolf
//! finds the ligature through `current_exe`, and puts fakes there. The fake
//! ligature and the recording `cc` log every call, then hand the link to the
//! host's real `cc`, so every program is really linked and run. The rows are
//! Linux's: the hosted ELF link is the only one ligature makes.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const VERSION: &str = "ligature 0.1.0 (static ELF; x86-64, AArch64 subset)";

fn write_exe(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).expect("write fake");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod fake");
}

/// The host's `cc`, as PATH resolves it before any fake is put in front.
fn real_cc() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH");
    std::env::split_paths(&path)
        .map(|d| d.join("cc"))
        .find(|p| p.is_file())
        .expect("a cc on PATH: wolf's default Linux link needs one")
}

enum Beside {
    Nothing,
    Ligature,
    NotExecutable,
}

struct Case {
    dir: PathBuf,
    bin: PathBuf,
    wolf: PathBuf,
    ligature: PathBuf,
    ligature_log: PathBuf,
    cc_log: PathBuf,
}

/// A case directory: `install/` holds a copy of wolf (and, as asked, a
/// ligature beside it), `bin/` a recording `cc`, `main.lu` the program.
fn staged(case: &str, beside: Beside) -> Case {
    staged_with(case, beside, true)
}

/// As [`staged`]; without `with_cc`, `bin/` holds no `cc`.
fn staged_with(case: &str, beside: Beside, with_cc: bool) -> Case {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("linker_default")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    let install = dir.join("install");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    std::fs::create_dir_all(&install).expect("mkdir install");
    let cc = real_cc();
    let cc_log = dir.join("cc.log");
    let ligature_log = dir.join("ligature.log");
    if with_cc {
        write_exe(
            &bin.join("cc"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                cc_log.display(),
                cc.display()
            ),
            0o755,
        );
    }
    let wolf = install.join("wolf");
    std::fs::copy(env!("CARGO_BIN_EXE_wolf"), &wolf).expect("copy wolf");
    let ligature = install.join("ligature");
    // The fake stands in for a linker that needs no PATH, so it hands the
    // link to the real `cc` with this process's PATH, whatever PATH the row
    // gives wolf (the real `cc` finds its own `ld` through it).
    let host_path = std::env::var("PATH").expect("PATH");
    assert!(!host_path.contains('\''), "{host_path}");
    let fake = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
         [ \"$1\" = --version ] && {{ echo '{VERSION}'; exit 0; }}\n\
         PATH='{host_path}'\nexport PATH\nexec '{}' \"$@\"\n",
        ligature_log.display(),
        cc.display()
    );
    match beside {
        Beside::Nothing => {}
        Beside::Ligature => write_exe(&ligature, &fake, 0o755),
        Beside::NotExecutable => write_exe(&ligature, &fake, 0o644),
    }
    std::fs::write(dir.join("main.lu"), "fn main() -> int { 7 }\n").expect("write main.lu");
    Case {
        dir,
        bin,
        wolf,
        ligature,
        ligature_log,
        cc_log,
    }
}

/// The runtime archive the test binary links with, wherever the copy runs from.
fn rt_lib() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_wolf"))
        .parent()
        .expect("wolf's directory")
        .join("libwolf_rt.a")
}

fn build(case: &Case, env: &[(&str, &str)]) -> Output {
    build_with(case, &[], env)
}

/// `wolf build` with `extra` flags; an `env` PATH replaces the case's PATH.
fn build_with(case: &Case, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![case.bin.clone()];
    paths.extend(std::env::split_paths(&path));
    let mut cmd = Command::new(&case.wolf);
    cmd.current_dir(&case.dir)
        .env_remove("WOLF_LD")
        .env_remove("CC")
        .env("PATH", std::env::join_paths(paths).expect("PATH"))
        .env("WOLF_RT_LIB", rt_lib())
        .arg("build")
        .args(extra)
        .args(["main.lu", "--no-cache", "-o", "prog"]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("run wolf build")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The program the build wrote exits with `main`'s 7.
fn runs(case: &Case) -> Option<i32> {
    Command::new(case.dir.join("prog"))
        .output()
        .ok()
        .and_then(|o| o.status.code())
}

fn log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A ligature beside wolf links by default, and the build says so once.
#[test]
fn the_ligature_beside_wolf_links_by_default_and_says_so_once() {
    let case = staged("ligature_beside", Beside::Ligature);
    let out = build(&case, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    let links: Vec<_> = log(&case.ligature_log)
        .lines()
        .filter(|l| *l != "--version")
        .map(str::to_owned)
        .collect();
    assert_eq!(
        links.len(),
        1,
        "the ligature beside wolf linked the program once; its calls:\n{}\nstderr:\n{err}",
        log(&case.ligature_log)
    );
    assert!(
        log(&case.cc_log).is_empty(),
        "cc was not the linker:\n{}",
        log(&case.cc_log)
    );
    let ligature = std::fs::canonicalize(&case.ligature).expect("canonical ligature");
    let note = format!(
        "wolf build: note: linking with {} ({VERSION}), installed beside wolf",
        ligature.display()
    );
    assert_eq!(
        err.matches(&note).count(),
        1,
        "names the ligature and its version once ({note:?}):\n{err}"
    );
    assert!(
        !err.contains("linking through"),
        "no lld note: lld is not the linker:\n{err}"
    );
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// Without a ligature beside wolf, the default is today's `cc`.
#[test]
fn without_a_ligature_beside_wolf_the_default_is_cc_as_before() {
    let case = staged("nothing_beside", Beside::Nothing);
    let out = build(&case, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    assert!(
        !log(&case.cc_log).is_empty(),
        "cc linked the program:\n{err}"
    );
    assert!(
        !err.contains("linking with"),
        "no ligature note without a ligature:\n{err}"
    );
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// `WOLF_LD=cc` keeps `cc` with a ligature beside wolf, and wolf does not
/// even ask the ligature its version.
#[test]
fn wolf_ld_cc_keeps_cc_with_a_ligature_beside_wolf() {
    let case = staged("wolf_ld_cc", Beside::Ligature);
    let out = build(&case, &[("WOLF_LD", "cc")]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    assert!(
        !log(&case.cc_log).is_empty(),
        "cc linked the program:\n{err}"
    );
    assert!(
        log(&case.ligature_log).is_empty(),
        "the ligature was not run, not even for its version:\n{}",
        log(&case.ligature_log)
    );
    assert!(!err.contains("linking with"), "no ligature note:\n{err}");
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// A file named `ligature` beside wolf that cannot be run is passed over for
/// `cc`, and the build names it and says why.
#[test]
fn a_ligature_beside_wolf_that_cannot_run_is_named_and_passed_over() {
    let case = staged("not_executable", Beside::NotExecutable);
    let out = build(&case, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    assert!(
        !log(&case.cc_log).is_empty(),
        "cc linked the program:\n{err}"
    );
    let ligature = std::fs::canonicalize(&case.ligature).expect("canonical ligature");
    assert!(
        err.lines().any(|l| l.starts_with("wolf build: note: ")
            && l.contains(&ligature.display().to_string())
            && l.contains("not executable")),
        "names {} and says it is not executable:\n{err}",
        ligature.display()
    );
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// The default ligature receives the stable layout's ordering block ahead of
/// the cc-shaped line, as any selected linker does (ligature#51).
#[test]
fn the_ligature_beside_wolf_takes_the_stable_layout() {
    let case = staged("ligature_layout", Beside::Ligature);
    let out = build(&case, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    let links: Vec<_> = log(&case.ligature_log)
        .lines()
        .filter(|l| *l != "--version")
        .map(str::to_owned)
        .collect();
    assert_eq!(links.len(), 1, "one link:\n{}", log(&case.ligature_log));
    let line = &links[0];
    assert!(
        line.starts_with("-Wl,--sort-section=name -Xlinker -T -Xlinker /")
            && line.contains("/hot.ld -o prog "),
        "the ordering block, then the cc-shaped line:\n{line}"
    );
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// `--strip` with a ligature beside wolf and a `cc` installed: the ligature
/// links, with the strip flag, as it does every other default link.
#[test]
fn a_strip_build_links_with_the_ligature_beside_wolf_while_cc_exists() {
    let case = staged("strip_with_cc", Beside::Ligature);
    let out = build_with(&case, &["--strip=all"], &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    assert!(
        log(&case.cc_log).is_empty(),
        "cc was not the linker:\n{}",
        log(&case.cc_log)
    );
    assert!(
        log(&case.ligature_log)
            .lines()
            .any(|l| l.split(' ').any(|a| a == "-Wl,--strip-all")),
        "the ligature linked with -Wl,--strip-all:\n{}\nstderr:\n{err}",
        log(&case.ligature_log)
    );
    assert!(!err.contains("cannot strip"), "{err}");
    assert_eq!(runs(&case), Some(7), "the program runs");
}

/// `--strip` where the ligature beside wolf is the only linker (PAX once cc
/// and ld.lld leave the image): the ligature links, with the strip flag.
#[test]
fn a_strip_build_with_only_the_ligature_links_with_it() {
    let case = staged_with("strip_ligature_only", Beside::Ligature, false);
    let bin = case.bin.display().to_string();
    let out = build_with(&case, &["--strip=all"], &[("PATH", bin.as_str())]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "the build links:\n{err}");
    assert!(
        log(&case.ligature_log)
            .lines()
            .any(|l| l.split(' ').any(|a| a == "-Wl,--strip-all")),
        "the ligature linked with -Wl,--strip-all:\n{}\nstderr:\n{err}",
        log(&case.ligature_log)
    );
    assert!(!err.contains("cannot strip"), "{err}");
    assert_eq!(runs(&case), Some(7), "the program runs");
}
