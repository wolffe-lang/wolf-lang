//! W1: a failed link's advice never names the linker that just failed, and a
//! ligature installed beside `wolf` is named as the one to use.
//!
//! On PAX 6.9 the default link went through the image's link-only `cc`, which
//! handed `-Xlinker` to ld.lld unchanged. ld.lld refused it, and wolf's note had
//! already said `WOLF_LD=cc (or --linker cc) links with the system linker
//! instead`. That advice sent the user from one failing path to the same one: on
//! that image `cc` is the link step that failed. A ligature that links every
//! program was installed beside `wolf` all along, and nothing named it.
//!
//! These rows rebuild that situation with fakes on PATH: an `ld.lld` that answers
//! `--version` (so the note fires) and a `cc` that fails the way 6.9's did. They
//! are Linux's: the hosted ELF link is the only one that runs `cc` this way.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write_exe(path: &Path, text: &str) {
    std::fs::write(path, text).expect("write fake");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod fake");
}

/// A case directory: `bin/` holds the fakes, `main.lu` the program.
fn staged(case: &str) -> (PathBuf, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("linker_note")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    write_exe(
        &bin.join("ld.lld"),
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo 'LLD 18.1.8 (compatible with GNU linkers)'; exit 0; }\n\
         echo \"ld.lld: error: unknown argument '-Xlinker'\" >&2\nexit 1\n",
    );
    // 6.9's cc: a link step for wolf only, which hands -Xlinker on to ld.lld.
    write_exe(
        &bin.join("cc"),
        "#!/bin/sh\necho \"ld.lld: error: unknown argument '-Xlinker'\" >&2\n\
         echo 'ld.lld: error: cannot find linker script -Xlinker' >&2\nexit 1\n",
    );
    std::fs::write(dir.join("main.lu"), "fn main() -> int { 7 }\n").expect("write main.lu");
    (dir, bin)
}

/// The runtime archive the test binary links with, wherever the copy runs from.
fn rt_lib() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_wolf"))
        .parent()
        .expect("wolf's directory")
        .join("libwolf_rt.a")
}

fn build(wolf: &Path, dir: &Path, bin: &Path, env: &[(&str, &str)]) -> Output {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(&path));
    let mut cmd = Command::new(wolf);
    cmd.current_dir(dir)
        .env_remove("WOLF_LD")
        .env_remove("CC")
        .env("PATH", std::env::join_paths(paths).expect("PATH"))
        .env("WOLF_RT_LIB", rt_lib())
        .args(["build", "main.lu", "--no-cache", "-o", "prog"]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("run wolf build")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The default link fails in `cc`; nothing printed recommends `cc` as the way out.
#[test]
fn a_failed_default_link_never_recommends_cc() {
    let (dir, bin) = staged("default_cc_fails");
    let out = build(Path::new(env!("CARGO_BIN_EXE_wolf")), &dir, &bin, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "the link fails:\n{err}");
    assert!(err.contains("failed linking"), "{err}");
    for advice in ["WOLF_LD=cc", "--linker cc"] {
        assert!(
            !err.contains(advice),
            "advises {advice:?}, the linker that failed:\n{err}"
        );
    }
}

/// `WOLF_LD=cc` fails; the ligature installed beside `wolf` is named as the one to use.
#[test]
fn a_failed_cc_link_names_the_ligature_beside_wolf() {
    let (dir, bin) = staged("selected_cc_fails_ligature_beside");
    let install = dir.join("install");
    std::fs::create_dir_all(&install).expect("mkdir install");
    let wolf = install.join("wolf");
    std::fs::copy(env!("CARGO_BIN_EXE_wolf"), &wolf).expect("copy wolf");
    let ligature = install.join("ligature");
    write_exe(
        &ligature,
        "#!/bin/sh\necho 'ligature 0.1.0 (static ELF; x86-64, AArch64 subset)'\nexit 0\n",
    );
    let out = build(&wolf, &dir, &bin, &[("WOLF_LD", "cc")]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "the link fails:\n{err}");
    // wolf finds it through current_exe, which the kernel reports canonical.
    let ligature = std::fs::canonicalize(&ligature).expect("canonical ligature");
    assert!(
        err.contains(&format!("WOLF_LD={}", ligature.display())),
        "names the ligature beside wolf, {}:\n{err}",
        ligature.display()
    );
    for advice in ["WOLF_LD=cc", "--linker cc"] {
        assert!(
            !err.contains(advice),
            "advises {advice:?}, the linker that failed:\n{err}"
        );
    }
}
