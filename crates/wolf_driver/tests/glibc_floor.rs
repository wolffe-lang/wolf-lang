//! A program linked by `wolf build`'s default link on linux-gnu needs at most
//! glibc 2.34 and does not import `_dl_find_object` (wolf-lang#1242).
//!
//! GCC 12 and later, built against glibc 2.35 or later, compile the unwinder
//! in `libgcc_eh.a` to call `_dl_find_object`, a glibc 2.35 function. A link
//! that copies that unwinder into the program (`-static-libgcc`) makes the
//! program import it and refuse to start on a glibc 2.34; a link that loads
//! the host's `libgcc_s.so.1` keeps the reference inside that library.
//!
//! The rows build `corpus/hello.lu` and `corpus/projects/wordtree.lu` (maps,
//! lists and strings, and no process started, so the `pidfd_spawnp` import of
//! a spawning program does not enter) on the native and the release tier with
//! the default link, run each, and read each binary with the `object` crate:
//! no undefined dynamic symbol `_dl_find_object`, and no `GLIBC_` version
//! name newer than 2.34 among the dynamic strings, where an executable keeps
//! the names of the versions it needs. Only a host whose `libgcc_eh.a` calls
//! `_dl_find_object` can show the rows red; each row prints which kind of host
//! it ran on.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

mod lane_exit;

use object::{Object, ObjectSection, ObjectSymbol};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The newest glibc a default-linked program may need.
const FLOOR: (u32, u32) = (2, 34);

fn corpus(rel: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus")
        .join(rel);
    assert!(p.is_file(), "corpus file missing: {}", p.display());
    p
}

/// Whether the host's `libgcc_eh.a` references `_dl_find_object`; `None`
/// when `cc` names no such archive.
fn host_unwinder_calls_dl_find_object() -> Option<bool> {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let out = Command::new(&cc)
        .arg("-print-file-name=libgcc_eh.a")
        .output()
        .ok()?;
    let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let data = std::fs::read(&path).ok()?;
    let archive = object::read::archive::ArchiveFile::parse(&*data).ok()?;
    for member in archive.members() {
        let bytes = member.ok()?.data(&*data).ok()?;
        if let Ok(obj) = object::File::parse(bytes)
            && obj
                .symbols()
                .any(|s| s.is_undefined() && s.name() == Ok("_dl_find_object"))
        {
            return Some(true);
        }
    }
    Some(false)
}

/// Build `src` with the default link (no selected linker) on one tier, run
/// it, and answer the binary; `None` when the host cannot build that tier.
fn build_and_run(src: &Path, release: bool) -> Option<PathBuf> {
    let tier = if release { "release" } else { "native" };
    let stem = src.file_stem().unwrap().to_string_lossy().into_owned();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("glibc_floor")
        .join(format!("{stem}-{tier}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    let exe = dir.join(&stem);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wolf"));
    cmd.arg("build")
        .arg(src)
        .arg("--no-cache")
        .arg("-o")
        .arg(&exe);
    if release {
        cmd.arg("--release");
    }
    cmd.env_remove("WOLF_LD");
    let built = cmd.output().expect("wolf runs");
    if !built.status.success() {
        if lane_exit::environment_refusal(&built, "wolf build") {
            eprintln!(
                "SKIP: {stem} on the {tier} tier: this host cannot build it: {}",
                String::from_utf8_lossy(&built.stderr).trim()
            );
            return None;
        }
        panic!(
            "wolf build {} ({tier}) failed: {}",
            src.display(),
            String::from_utf8_lossy(&built.stderr)
        );
    }
    let run = Command::new(&exe).output().expect("the program runs");
    assert!(
        run.status.success(),
        "{stem} ({tier}) exited {:?}: {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    Some(exe)
}

/// `GLIBC_a.b` names among the dynamic strings, the `.so` names beside
/// them, and whether `_dl_find_object` is an undefined dynamic symbol.
fn read_binary(exe: &Path) -> (Vec<(u32, u32)>, Vec<String>, bool) {
    let data = std::fs::read(exe).expect("read the binary");
    let file = object::File::parse(&*data).expect("an ELF executable");
    let dynstr = file
        .section_by_name(".dynstr")
        .expect("a dynamically linked executable has .dynstr")
        .data()
        .expect(".dynstr data");
    let mut versions = Vec::new();
    let mut libs = Vec::new();
    for s in dynstr.split(|b| *b == 0) {
        let s = String::from_utf8_lossy(s);
        if let Some(v) = s.strip_prefix("GLIBC_")
            && let Some((a, b)) = v.split_once('.')
            && let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.split('.').next().unwrap_or("").parse())
        {
            versions.push((a, b));
        } else if s.contains(".so.") {
            libs.push(s.into_owned());
        }
    }
    versions.sort();
    versions.dedup();
    let imports_dl_find_object = file
        .dynamic_symbols()
        .any(|s| s.is_undefined() && s.name() == Ok("_dl_find_object"));
    (versions, libs, imports_dl_find_object)
}

fn holds_the_floor(rel: &str) {
    let host = match host_unwinder_calls_dl_find_object() {
        Some(true) => {
            "this host's libgcc_eh.a calls _dl_find_object, so a static unwinder would raise the floor"
        }
        Some(false) => {
            "this host's libgcc_eh.a does not call _dl_find_object: the row cannot show red here"
        }
        None => "cc names no libgcc_eh.a on this host: the row cannot show red here",
    };
    eprintln!("glibc-floor: {host}");
    let src = corpus(rel);
    let mut checked = 0;
    for release in [false, true] {
        let Some(exe) = build_and_run(&src, release) else {
            continue;
        };
        let tier = if release { "release" } else { "native" };
        let (versions, libs, imports) = read_binary(&exe);
        let newest = versions.last().copied();
        eprintln!(
            "glibc-floor: {rel} ({tier}): newest GLIBC {}, _dl_find_object imported: {imports}, libraries: {}",
            newest.map_or("none".to_string(), |(a, b)| format!("{a}.{b}")),
            libs.join(", ")
        );
        assert!(
            !imports,
            "{rel} ({tier}) imports _dl_find_object: the default link copied GCC's unwinder in"
        );
        if let Some((a, b)) = newest {
            assert!(
                (a, b) <= FLOOR,
                "{rel} ({tier}) needs GLIBC_{a}.{b}, newer than the floor {}.{}",
                FLOOR.0,
                FLOOR.1
            );
        }
        checked += 1;
    }
    assert!(
        checked > 0,
        "{rel}: neither tier could be built on this host"
    );
}

#[test]
fn a_hello_world_needs_no_glibc_newer_than_2_34() {
    holds_the_floor("hello.lu");
}

#[test]
fn a_real_program_needs_no_glibc_newer_than_2_34() {
    holds_the_floor("projects/wordtree.lu");
}
