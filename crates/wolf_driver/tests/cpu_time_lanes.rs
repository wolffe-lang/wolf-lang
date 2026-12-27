//! Processor time (`[os.clock.cpu]`) where it takes a child, a second task
//! or a fork to tell the three figures apart, on the checked machine and as
//! native and release programs. On linux the compiled programs also run
//! under `taskset` on four CPUs.
//!
//! No row compares two durations a busy host could reorder: each works
//! until the figure itself has moved.
//!
//! Unix only: windows answers each call `unsupported`, by name, which the
//! corpus row `os/cpu_time_rows.lu` holds on every host.
#![cfg(unix)]

mod lane_exit;
mod test_cpus;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("cpu_time")
        .join(test);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cpu_time")
        .join(name);
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// One way to run a fixture: its label and its command line.
#[derive(Clone)]
struct Lane {
    label: String,
    argv: Vec<String>,
}

/// The compiled program of `name`, built once a test process.
fn build(name: &str, release: bool) -> Option<PathBuf> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let dir = DIR.get_or_init(|| scratch("bin"));
    let _one = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let tier = if release { "release" } else { "native" };
    let exe = dir.join(format!("{name}-{tier}"));
    if exe.is_file() {
        return Some(exe);
    }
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
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build {name} ({tier}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(exe)
}

fn checked(name: &str) -> Lane {
    Lane {
        label: "checked".into(),
        argv: vec![
            wolf().into(),
            "conform-run".into(),
            "--checked".into(),
            "--json".into(),
            fixture(&format!("{name}.lu")).display().to_string(),
        ],
    }
}

fn compiled(name: &str) -> Vec<Lane> {
    let mut lanes = Vec::new();
    for release in [false, true] {
        let Some(exe) = build(name, release) else {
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

fn every(name: &str) -> Vec<Lane> {
    let mut lanes = vec![checked(name)];
    lanes.extend(compiled(name));
    lanes
}

fn run(lane: &Lane, test: &str) -> String {
    let dir = scratch(&format!(
        "{test}-{}",
        lane.label.replace([' ', ',', '/'], "-")
    ));
    let out = Command::new(&lane.argv[0])
        .args(&lane.argv[1..])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("the program runs");
    printed(lane, &out)
}

/// What the program printed, from its own standard output or the record's;
/// anything but a clean end fails with all of it.
fn printed(lane: &Lane, out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let all = || format!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
    if lane.label != "checked" {
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}: {:?}\n{}",
            lane.label,
            out.status,
            all()
        );
        return text;
    }
    let rec: serde_json::Value = text
        .lines()
        .rev()
        .find_map(|l| {
            l.find('{')
                .and_then(|i| serde_json::from_str(l[i..].trim()).ok())
        })
        .unwrap_or_else(|| panic!("checked: no record: {}", all()));
    assert_eq!(
        rec["verdict"].as_str(),
        Some("exit(0)"),
        "checked: {}",
        all()
    );
    rec["stdout_inline"].as_str().unwrap_or("").to_string()
}

/// A child that has ended adds nothing until it is waited for, and then
/// adds what it used; the waiting process is charged for none of it.
#[test]
fn a_childs_time_arrives_at_the_wait() {
    for lane in every("at_wait") {
        assert_eq!(
            run(&lane, "at_wait"),
            "its end: eof, 0\nbefore the wait: 0\nafter it, at least 10 ms: true\n\
             this process used less: true\n",
            "{}",
            lane.label
        );
    }
}

/// One task's work is the process's and its own thread's, and not the
/// thread's of the task that waits for it.
#[test]
fn a_thread_is_charged_for_its_own_work() {
    for lane in every("own_thread") {
        assert_eq!(
            run(&lane, "own_thread"),
            "the worker: true\nthe process: true\nthe one that waited: true\n",
            "{}",
            lane.label
        );
    }
}

/// A fork's child starts from zero. The checked machine does not fork.
#[test]
fn a_forks_child_starts_from_zero() {
    for lane in compiled("forked") {
        assert_eq!(
            run(&lane, "forked"),
            "the parent had worked: true\nthe child began from zero: 0\n",
            "{}",
            lane.label
        );
    }
}

/// The lupin releases that predate the mirror of these names.
const PRE_MIRROR_LUPIN: &[&str] = &["0.1.63", "0.1.64"];

/// lupin on the corpus row: a release before its mirror does not resolve
/// the names. A later one may refuse them by name, for want of a safe call,
/// or answer the row as every machine does; it never answers another.
#[test]
fn lupin_refuses_the_figures_by_name_or_agrees() {
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Whole) else {
        return;
    };
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/os/cpu_time_rows.lu");
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(&entry)
        .arg("--json")
        .current_dir(scratch("lupin"))
        .output()
        .expect("lupin runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let rec: serde_json::Value = text
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .unwrap_or_else(|| panic!("lupin: no record: {text}"));
    let version = rec["impl_version"].as_str().unwrap_or("");
    let verdict = rec["verdict"].as_str().unwrap_or("");
    if PRE_MIRROR_LUPIN.contains(&version) {
        assert_eq!(verdict, "unsupported", "lupin {version}: {text}");
    } else {
        assert!(
            ["unsupported", "exit(0)"].contains(&verdict),
            "lupin {version}: {text}"
        );
    }
}
