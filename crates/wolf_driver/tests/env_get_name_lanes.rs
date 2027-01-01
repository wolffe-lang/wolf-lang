//! `env_get` of a name `env_set` refuses is `missing`, on every machine
//! (`[os.env.get]`).
//!
//! The name used to reach the C library's `getenv` as written, and the C
//! libraries part on a name that holds `=`: with `WOLF_EQ=b=c` in the
//! environment, macOS answered `b=c` for `WOLF_EQ=b`, `WOLF_EQ=` and
//! `WOLF_EQ=zzz`, the value of a variable the program did not name. Linux
//! with glibc answered `c` for `WOLF_EQ=b`.
//!
//! The same program reads what the clause says of every other name: the
//! value as it stands, the empty text of a variable set to nothing, `utf8`
//! for a value that is not text, and an `os_error()` no call has moved.

mod lane_exit;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

const DIR: &str = "env_get_name_lanes";

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// `text` as `main.lu` in a directory of its own.
fn source(case: &str, text: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(DIR).join(case);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let file = dir.join("main.lu");
    std::fs::write(&file, text).expect("main.lu");
    file
}

/// The program built for one tier, or `None` on a host the tier does not
/// serve (`lane_exit` names and counts that skip, and fails any other).
fn build(file: &Path, release: bool) -> Option<PathBuf> {
    let exe = file.with_file_name(match (release, cfg!(windows)) {
        (false, false) => "native",
        (true, false) => "release",
        (false, true) => "native.exe",
        (true, true) => "release.exe",
    });
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(file)
        .arg("--no-cache")
        .arg("-o")
        .arg(&exe);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    let tier = if release { "release" } else { "native" };
    if lane_exit::skipped(&out, tier, "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build (release={release}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(exe)
}

/// What the checked machine prints for `file`.
fn checked(file: &Path) -> String {
    let out = Command::new(wolf())
        .args(["conform-run", "--checked", "--json"])
        .arg(file)
        .envs(environment())
        .output()
        .expect("wolf conform-run runs");
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one record");
    assert_eq!(record["verdict"], "exit(0)", "{record}");
    record["stdout_inline"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn printed(exe: &Path) -> String {
    let out = Command::new(exe)
        .envs(environment())
        .output()
        .expect("the program runs");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).expect("UTF-8")
}

const PROGRAM: &str = r#"
fn show(name: str) {
    let v = env_get(name) else |e| {
        match e {
            missing => "(missing)",
            utf8 => "(utf8)",
        }
    }
    print("[{name}] {v}")
}

fn main() {
    let fd = fs_open("no such directory/no such file") else |_| { -1 }
    let before = os_error()
    show("WOLF_EQ")
    show("WOLF_EQ=b")
    show("WOLF_EQ=")
    show("WOLF_EQ=zzz")
    show("=")
    show("")
    show("WOLF_EQ\0")
    show("WOLF_EQ_EMPTY")
    show("WOLF_EQ_BYTES")
    print("{fd} {before != 0} {os_error() == before}")
}
"#;

/// A host whose environment is UTF-16 has no byte 0xff to hold.
const BYTES: &str = if cfg!(unix) { "(utf8)" } else { "(missing)" };

fn want() -> String {
    format!(
        "[WOLF_EQ] b=c\n[WOLF_EQ=b] (missing)\n[WOLF_EQ=] (missing)\n\
         [WOLF_EQ=zzz] (missing)\n[=] (missing)\n[] (missing)\n\
         [WOLF_EQ\0] (missing)\n[WOLF_EQ_EMPTY] \n[WOLF_EQ_BYTES] {BYTES}\n\
         -1 true true\n"
    )
}

/// A value that is not text, where the host can hold one.
#[cfg(unix)]
fn bytes() -> Option<(&'static str, OsString)> {
    use std::os::unix::ffi::OsStringExt as _;
    Some(("WOLF_EQ_BYTES", OsString::from_vec(vec![b'a', 0xff])))
}

#[cfg(not(unix))]
fn bytes() -> Option<(&'static str, OsString)> {
    None
}

fn environment() -> impl Iterator<Item = (&'static str, OsString)> {
    [("WOLF_EQ", "b=c".into()), ("WOLF_EQ_EMPTY", "".into())]
        .into_iter()
        .chain(bytes())
}

#[test]
fn checked_answers_missing() {
    assert_eq!(checked(&source("checked", PROGRAM)), want());
}

#[test]
fn native_answers_missing() {
    if let Some(exe) = build(&source("native", PROGRAM), false) {
        assert_eq!(printed(&exe), want());
    }
}

#[test]
fn release_answers_missing() {
    if let Some(exe) = build(&source("release", PROGRAM), true) {
        assert_eq!(printed(&exe), want());
    }
}
