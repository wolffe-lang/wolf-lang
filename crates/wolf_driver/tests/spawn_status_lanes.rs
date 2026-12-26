//! A start that fails says so, whatever numbers its child was to have
//! (`[os.proc.fds]`, `[os.proc.inherit]`, wolf-lang#1566), on the checked
//! machine and as native and release programs.
//!
//! A forked child tells its parent that the program could not be started
//! through a pipe of the spawn's own. When the map put the caller's file at
//! that pipe's number, the message went to the file and the parent took the
//! silence for success: a program that does not exist was reported as
//! started, and eight bytes were in the file. When the map closed the
//! number, the child aborted, and that too was reported as a start.
//!
//! Unix only: windows places no map and no listeners.
#![cfg(unix)]

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("spawn_status")
        .join(test);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/spawn_status")
        .join(format!("{name}.lu"));
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// The command line of `name` on `machine`, or `None` when this box cannot
/// build that tier.
fn command_line(name: &str, machine: &str, dir: &Path) -> Option<Vec<String>> {
    let entry = fixture(name).display().to_string();
    if machine == "checked" {
        return Some(vec![
            wolf().into(),
            "conform-run".into(),
            "--checked".into(),
            "--json".into(),
            entry,
        ]);
    }
    let release = machine == "release";
    let exe = dir.join(name).display().to_string();
    let mut cmd = Command::new(wolf());
    cmd.args(["build", &entry, "--no-cache", "-o", &exe]);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.output().expect("wolf build runs");
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build {name} ({machine}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(vec![exe])
}

/// Runs `name` on each of `machines`, under a limit of `limit` descriptors
/// when there is one, and holds what each printed to `want`, line by line.
/// Every machine runs before the test fails.
fn on(name: &str, machines: &[&str], limit: Option<u32>, want: &str) {
    let mut differs = Vec::new();
    for &machine in machines {
        let dir = scratch(&format!("{name}-{machine}-{}", limit.unwrap_or(0)));
        let Some(mut argv) = command_line(name, machine, &dir) else {
            continue;
        };
        if let Some(n) = limit {
            let mut under = vec![
                "/bin/sh".to_string(),
                "-c".into(),
                format!("ulimit -n {n} && exec \"$@\""),
                "sh".into(),
            ];
            under.append(&mut argv);
            argv = under;
        }
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .expect("the program runs");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let who = match limit {
            Some(n) => format!("{name} on {machine} at {n}"),
            None => format!("{name} on {machine}"),
        };
        let printed = if machine == "checked" {
            text.lines()
                .rev()
                .find_map(|l| {
                    let at = l.find('{')?;
                    serde_json::from_str::<serde_json::Value>(l[at..].trim()).ok()
                })
                .filter(|r| r["verdict"].as_str() == Some("exit(0)"))
                .and_then(|r| r["stdout_inline"].as_str().map(str::to_string))
        } else {
            out.status.success().then(|| text.clone())
        };
        let Some(printed) = printed else {
            differs.push(format!(
                "{who}: no clean end: {:?} {text} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
            continue;
        };
        let got: Vec<&str> = printed.trim_end().lines().collect();
        let want: Vec<&str> = want.lines().collect();
        for i in 0..got.len().max(want.len()) {
            let line = |of: &[&str]| of.get(i).copied().unwrap_or("no line").to_string();
            if line(&got) != line(&want) {
                differs.push(format!("{who}: {}, not {}", line(&got), line(&want)));
            }
        }
        eprintln!("spawn_status: {who}: ran");
    }
    for d in &differs {
        eprintln!("differs: {d}");
    }
    assert!(differs.is_empty(), "{differs:#?}");
}

const NUMBERS: &str = "one open, mapped: every number\n\
     one open, closed: every number\n\
     two open, mapped: every number\n\
     two open, closed: every number\n\
     two open, job: every number\n\
     two open, session: every number\n\
     none open, mapped: every number\n\
     none open, closed: every number\n\
     none open, job: every number\n\
     none open, session: every number\n\
     served wrongly at: []";

/// Every number of the child from 0 to 255, mapped and closed, by each of
/// the spawns that take a map.
#[test]
fn a_program_that_does_not_exist_is_not_found_at_every_number() {
    on("numbers", &["checked", "native", "release"], None, NUMBERS);
}

/// The same where 255 is the last number there is, so no number is free
/// above the highest the map names.
#[test]
fn and_where_no_number_is_above_the_highest() {
    on(
        "numbers",
        &["checked", "native", "release"],
        Some(256),
        NUMBERS,
    );
}

/// The listeners `os_spawn_with` hands over from 3 up. The checked machine
/// hands none over, by name.
#[test]
fn a_set_of_listeners_of_any_size_hides_no_failure() {
    on(
        "listeners",
        &["native", "release"],
        None,
        "a set of any size: not_found\nforty handed over: 0",
    );
}
