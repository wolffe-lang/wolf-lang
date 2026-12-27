//! An environment, and a directory, for one child (`[os.proc.env]`,
//! wolf-lang#863), on the checked machine and as native and release
//! programs; on linux the compiled programs also run on four CPUs.
//!
//! Before `os_spawn_env` every spawn handed its child the program's whole
//! environment, so a program that wanted one child to see a variable set it
//! for itself, and every task's children saw it until it was put back.
//!
//! Each fixture prints one line for each thing it holds, and each child
//! prints what it was given, so a call that did nothing prints a different
//! line, not an empty one. The rows that start no child are
//! `corpus/os/spawn_env_rows.lu`, on every host. windows gives a child its
//! environment and nothing else, which `windows.lu` holds there.
//!
//! lupin does not resolve the name; it is held to that, by version, until
//! its mirror is paired.

mod lane_exit;
mod test_cpus;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("spawn_env")
        .join(test);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spawn_env")
}

fn fixture(name: &str) -> PathBuf {
    let p = fixtures().join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// One way to run a fixture: its label and its command line.
struct Lane {
    label: String,
    argv: Vec<String>,
}

/// The compiled program of `name` in `dir`. A compile error fails: at a
/// commit without the call it is the red.
fn build(name: &str, dir: &Path, release: bool) -> Option<PathBuf> {
    let tier = if release { "release" } else { "native" };
    let exe = dir.join(format!("{name}-{tier}{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(fixture(&format!("{name}.lu")))
        .arg("--no-cache")
        .arg("-o")
        .arg(&exe);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("error["),
        "wolf build {name} ({tier}) refused the program:\n{stderr}"
    );
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build {name} ({tier}):\n{stderr}"
    );
    Some(exe)
}

fn every(name: &str, dir: &Path) -> Vec<Lane> {
    let mut lanes = vec![Lane {
        label: "checked".into(),
        argv: vec![
            wolf().into(),
            "conform-run".into(),
            "--checked".into(),
            "--json".into(),
            fixture(&format!("{name}.lu")).display().to_string(),
        ],
    }];
    for release in [false, true] {
        let Some(exe) = build(name, dir, release) else {
            continue;
        };
        let tier = if release { "release" } else { "native" };
        let argv = vec![exe.display().to_string()];
        if let Some(pin) = test_cpus::pin(4, module_path!()) {
            let mut pinned = vec![
                pin.taskset.display().to_string(),
                "-c".into(),
                pin.list.clone(),
            ];
            pinned.extend(argv.iter().cloned());
            lanes.push(Lane {
                label: format!("{tier}, {}", pin.label()),
                argv: pinned,
            });
        }
        lanes.push(Lane {
            label: tier.into(),
            argv,
        });
    }
    lanes
}

/// The record a machine under `conform-run` printed.
fn record(text: &str) -> Option<serde_json::Value> {
    text.lines().rev().find_map(|l| {
        l.find('{')
            .and_then(|i| serde_json::from_str(l[i..].trim()).ok())
    })
}

/// What the program printed, or all of it when it did not end cleanly.
fn printed(lane: &Lane, out: &Output) -> Result<String, String> {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let all = format!(
        "{:?}\n{text}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    if lane.label != "checked" {
        return if out.status.code() == Some(0) {
            Ok(text)
        } else {
            Err(all)
        };
    }
    match record(&text) {
        Some(rec) if rec["verdict"].as_str() == Some("exit(0)") => {
            Ok(rec["stdout_inline"].as_str().unwrap_or("").to_string())
        }
        _ => Err(all),
    }
}

/// Runs `name` on every machine, each in an empty directory of its own with
/// `vars` set, and holds what each printed to `want`, line by line. Every
/// machine runs before the test fails, so a fault says which it is in.
fn on_every_machine(name: &str, vars: &dyn Fn(&mut Command), want: &str) {
    let bin = scratch(&format!("{name}-bin"));
    let lanes = every(name, &bin);
    let mut differs = Vec::new();
    for lane in &lanes {
        let dir = scratch(&format!(
            "{name}-{}",
            lane.label.replace([' ', ',', '/'], "-")
        ));
        let mut cmd = Command::new(&lane.argv[0]);
        cmd.args(&lane.argv[1..])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .env("WL_FIX", fixtures())
            .env("WL_KEEP", "kept")
            .env("WL_GONE", "there")
            .env("WL_OLD", "old");
        vars(&mut cmd);
        let out = cmd.output().expect("the program runs");
        let before = differs.len();
        match printed(lane, &out) {
            Err(all) => differs.push(format!("{name} on {}: no clean end: {all}", lane.label)),
            Ok(got) => {
                let mut got: Vec<&str> = got.trim_end().lines().collect();
                if name == "tasks" {
                    // Which task ends first is not the row's business.
                    got.sort_unstable();
                }
                let want: Vec<&str> = want.lines().collect();
                for i in 0..got.len().max(want.len()) {
                    let (g, w) = (got.get(i), want.get(i));
                    if g != w {
                        differs.push(format!(
                            "{name} on {}: {:?}, not {:?}",
                            lane.label,
                            g.unwrap_or(&"no line"),
                            w.unwrap_or(&"no line")
                        ));
                    }
                }
            }
        }
        if differs.len() == before {
            eprintln!("spawn_env: {name} on {}: as expected", lane.label);
        }
    }
    for d in &differs {
        eprintln!("differs: {d}");
    }
    assert!(!lanes.is_empty() && differs.is_empty(), "{differs:#?}");
}

/// A value set, changed, removed, set again and set over the program's own
/// change reaches the one child; the program and the next child keep theirs.
#[cfg(unix)]
#[test]
fn the_changes_reach_one_child_and_nothing_else() {
    on_every_machine(
        "changes",
        &|_| {},
        "set: WL_NEW=<1>;WL_KEEP=<kept>;status 0\n\
         parent after: missing\n\
         next child: WL_NEW unset;status 0\n\
         changed: 1 entry, 1 new\n\
         removed: WL_GONE unset;WL_KEEP=<kept>;status 0\n\
         parent keeps: there\n\
         last sets: WL_OLD=<b>;status 0\n\
         last removes: WL_OLD unset;status 0\n\
         values: WL_A=<>;WL_B=<x=y=>;WL_C=<two words\nnext>;status 0\n\
         over mine: WL_MINE=<parent>;WL_BOTH=<child>;WL_KEEP unset;status 0\n\
         put back: WL_KEEP=<again>;status 0",
    );
}

/// Bytes that are no text cross unchanged, inherited or set; and a child
/// started from nothing has the entries and no more. The program starts with
/// an environment of its own, not the test's: it looks for every variable in
/// what a child printed, and on a machine with a hundred long ones that took
/// more steps than the checked machine allows.
#[cfg(unix)]
#[test]
fn bytes_cross_unchanged_and_nothing_is_nothing() {
    use std::os::unix::ffi::OsStrExt as _;
    let raw = std::ffi::OsStr::from_bytes(b"x\xffy");
    on_every_machine(
        "bytes",
        &|c| {
            c.env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("WL_FIX", fixtures())
                .env("WL_KEEP", "kept")
                .env("WL_RAW", raw);
        },
        "inherited bytes: true, beside a change: true\n\
         set bytes: true\n\
         inherits by default: true\n\
         from nothing: true\n\
         listing handed on: true, 0 missing\n\
         nothing: <status 0>\n\
         the parent's path: <not_found>",
    );
}

/// A bare name is found along the child's `PATH`, not the program's, and a
/// file the kernel does not start is never handed to a shell.
#[cfg(unix)]
#[test]
fn the_childs_path_finds_the_program() {
    let bin = scratch("path-programs");
    std::os::unix::fs::symlink("/bin/sh", bin.join("wl-prog")).expect("a link to the shell");
    on_every_machine(
        "path",
        &|c| {
            c.env("WL_BIN", &bin);
        },
        "child's path: ran status 0\n\
         parent's path: ran status 0\n\
         not the parent's: not_found 2\n\
         removed: not_found 2\n\
         no image: io 8",
    );
}

/// Two tasks start 200 children each, at once, with their own value of one
/// name, and every child has its own task's.
#[cfg(unix)]
#[test]
fn two_tasks_never_see_each_others_value() {
    on_every_machine(
        "tasks",
        &|_| {},
        "first: 200 of 200\n\
         parent: missing\n\
         second: 200 of 200",
    );
}

/// With nothing asked for the call is `os_spawn_job`, with bit 2 of `how`
/// it is `os_spawn_session`, and a change stands beside a map, a group, a
/// session and the defaults.
#[cfg(unix)]
#[test]
fn it_is_the_job_and_the_session_spawn_with_an_environment() {
    let dir = scratch("alike-child");
    // The child is a compiled program whatever machine starts it.
    let Some(child) = build("child", &dir, false) else {
        eprintln!("SKIP: no native tier to build the child with");
        return;
    };
    on_every_machine(
        "alike",
        &|c| {
            c.env("WL_CHILD", &child).env_remove("WL_NEW");
        },
        "job: sid=pid false, pgid=pid true, quit ignored false, WL_NEW missing, status 0\n\
         as os_spawn_job: true\n\
         session: sid=pid true, pgid=pid true, quit ignored true, WL_NEW missing, status 0\n\
         as os_spawn_session: true\n\
         group and change: sid=pid false, pgid=pid true, quit ignored false, WL_NEW 1, status 0\n\
         session and change: sid=pid true, pgid=pid true, quit ignored false, WL_NEW 1, status 0",
    );
}

/// The directory is the one held, not the one its name says; it is entered
/// before the map is placed; relative names are resolved in it; what is no
/// directory, closed or shut has its row; and no descriptor is kept.
#[cfg(unix)]
#[test]
fn a_child_starts_in_the_directory_held() {
    // SAFETY: reads this process's own id.
    let shut = if unsafe { libc::geteuid() } == 0 {
        "not asked of the super-user"
    } else {
        "denied 13"
    };
    let want = format!(
        "held: true\n\
         parent: true\n\
         no directory: true\n\
         under the map: true\n\
         relative name: ran status 0\n\
         relative path: ran status 0\n\
         not here: not_found 2\n\
         no entry: {shut}\n\
         a file: invalid 20\n\
         closed: io 0\n\
         no program: not_found 2\n\
         descriptors kept: 0"
    );
    on_every_machine("dir", &|_| {}, &want);
}

/// windows: set, inherited, changed under another case, removed, and from
/// nothing; a value that is no text is refused by name.
#[cfg(windows)]
#[test]
fn windows_gives_a_child_its_environment() {
    on_every_machine(
        "windows",
        &|_| {},
        "set: 7\n\
         not after: 7\n\
         inherited: 7\n\
         another case: 7\n\
         removed: 7\n\
         from nothing: 7\n\
         control: 0\n\
         not text: unsupported\n\
         started: false",
    );
}

/// The rows that start no child, on the checked machine and both tiers.
#[test]
fn a_bad_call_is_refused_before_any_child() {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/os/spawn_env_rows.lu");
    let text = std::fs::read_to_string(&entry).expect("the corpus row");
    let want = text
        .split_once("stdout=\"")
        .and_then(|(_, rest)| rest.split_once("\")"))
        .map(|(lines, _)| lines.replace("\\n", "\n"))
        .expect("the row says what it prints");
    let mut differs = Vec::new();
    for flag in ["--checked", "--native", "--release"] {
        let out = Command::new(wolf())
            .arg("conform-run")
            .arg(&entry)
            .arg(flag)
            .arg("--json")
            .current_dir(scratch(&format!("rows{flag}")))
            .output()
            .expect("conform-run runs");
        if flag != "--checked" && lane_exit::skipped(&out, flag, &format!("wolf {flag}")) {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let all = format!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
        let rec = record(&text).unwrap_or_default();
        if rec["verdict"].as_str() != Some("exit(0)") {
            differs.push(format!("rows on {flag}: no clean end: {all}"));
            continue;
        }
        let got = rec["stdout_inline"].as_str().unwrap_or("").trim_end();
        for (g, w) in got.lines().zip(want.lines()) {
            if g != w {
                differs.push(format!("rows on {flag}: {g:?}, not {w:?}"));
            }
        }
        if got.lines().count() != want.lines().count() {
            differs.push(format!("rows on {flag}: another number of lines:\n{got}"));
        }
    }
    for d in &differs {
        eprintln!("differs: {d}");
    }
    assert!(differs.is_empty(), "{differs:#?}");
}

/// The lupin releases that predate its mirror of the name.
const PRE_MIRROR_LUPIN: &[&str] = &["0.1.63", "0.1.64"];

fn sibling_lupin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LUPIN") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while dir.pop() {
        let candidate = dir.join("../wolf-interp/target/release/lupin");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// lupin on the corpus row: a release before its mirror does not resolve
/// the name. A later one refuses a session or a directory by name.
#[test]
fn lupin_does_not_serve_the_row_yet() {
    let Some(lupin) = sibling_lupin() else {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "WOLF_PAIRING_REQUIRE_SIBLING is set and no sibling lupin was found"
        );
        eprintln!("SKIP: no sibling lupin on this box (set LUPIN)");
        return;
    };
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/os/spawn_env_rows.lu");
    assert!(entry.is_file(), "corpus row missing: {}", entry.display());
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(&entry)
        .arg("--json")
        .current_dir(scratch("lupin"))
        .output()
        .expect("lupin runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let rec = record(&text).unwrap_or_else(|| panic!("lupin: no record: {text}"));
    let version = rec["impl_version"].as_str().unwrap_or("");
    let reason = rec["x-unsupported"].as_str().unwrap_or("");
    assert_eq!(
        rec["verdict"].as_str(),
        Some("unsupported"),
        "lupin {version}: {text}"
    );
    if PRE_MIRROR_LUPIN.contains(&version) {
        assert!(
            reason.contains("does not resolve"),
            "lupin {version} predates the mirror: {reason}"
        );
    } else {
        assert!(
            reason.contains("os_spawn_env"),
            "lupin {version} refuses by name: {reason}"
        );
    }
}
