use super::{build, checked_in, fixture, report, run_in, scratch};
use crate::lane_exit::Machine;
use std::path::{Path, PathBuf};
use std::process::Command;

const MACHINES: [Machine; 3] = [Machine::Checked, Machine::Native, Machine::Release];

fn entry(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("priority_pid.lu");
    let source = std::fs::read_to_string(fixture("priority_pid.lu")).expect("read fixture");
    std::fs::write(
        &path,
        format!("{source}\nfn main() -> int {{\n{body}\n    0\n}}\n"),
    )
    .expect("write priority fixture");
    path
}

fn run(machine: Machine, entry: &Path, dir: &Path) -> Option<String> {
    if machine == Machine::Checked {
        let obs = checked_in(entry, dir);
        assert_eq!(obs.verdict, "exit(0)", "priority fixture: {obs:?}");
        return Some(obs.stdout);
    }
    let exe = build(entry, dir, "priority", machine == Machine::Release)?;
    let out = run_in(Command::new(exe), dir);
    assert_eq!(out.status.code(), Some(0), "{}: {out:?}", machine.name());
    Some(
        String::from_utf8(out.stdout)
            .expect("UTF-8 priority rows")
            .replace('\r', ""),
    )
}

#[test]
fn priority_pid_shapes() {
    let dir = scratch("priority_pid_shapes");
    let path = entry(
        &dir,
        r#"
    let me = os_pid()
    show_priority("zero", 0, 19)
    show_priority("negative", 0 - 1, 19)
    show_priority("wide", 4294967296, 19)
    show_priority("low", me, 0 - 21)
    show_priority("high", me, 20)
    show_priority("wide nice", me, 4294967296)
    if os_name() == "windows" {
        show_priority("valid", me, 19)
    }
"#,
    );
    let mut expected = ["zero", "negative", "wide", "low", "high", "wide nice"]
        .map(|name| format!("{name}: invalid 0\n"))
        .concat();
    if cfg!(windows) {
        expected.push_str("valid: unsupported 0\n");
    }
    let mut wrong = Vec::new();
    for machine in MACHINES {
        if let Some(stdout) = run(machine, &path, &dir) {
            if stdout == expected {
                report(&format!("PASS priority_pid_shapes {}", machine.name()));
            } else {
                report(&format!(
                    "{} expected:\n{expected}got:\n{stdout}",
                    machine.name()
                ));
                wrong.push(machine.name());
            }
        }
    }
    if !wrong.is_empty() {
        report("FAIL priority_pid_shapes");
        panic!("invalid priority rows differ on {wrong:?}");
    }
}

// The child waits for EOF; closing the pipe also cleans up on panic.
#[cfg(unix)]
struct PriorityChild(std::process::Child);

#[cfg(unix)]
impl PriorityChild {
    fn start() -> Self {
        use std::process::Stdio;
        Self(
            Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .expect("start the child to renice"),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn nice(&self) -> i32 {
        // SAFETY: this is an owned child and -1 is a valid nice value, so
        // clear and check this thread's errno around the read.
        unsafe {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(not(target_os = "linux"))]
            let errno = libc::__error();
            *errno = 0;
            let nice = libc::getpriority(libc::PRIO_PROCESS, self.pid() as _);
            assert_eq!(*errno, 0, "getpriority for child {}", self.pid());
            nice
        }
    }
}

#[cfg(unix)]
impl Drop for PriorityChild {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn priority_pid_live_and_reaped() {
    let dir = scratch("priority_pid_live_and_reaped");
    for machine in MACHINES {
        let child = PriorityChild::start();
        let before = child.nice();
        assert!(before < 18, "fixture needs room to distinguish a delta");
        let mut departed = Command::new("/usr/bin/true")
            .spawn()
            .expect("start short-lived child");
        let missing = departed.id();
        assert!(departed.wait().expect("reap child").success());
        let pid = child.pid();
        // Increasing a delta twice must not accidentally yield the expected
        // absolute value (which could happen if before == -want).
        let want = if before == -2 { 3 } else { (before + 1).max(2) };
        let path = entry(
            &dir,
            &format!(
                r#"
    show_priority("reaped", {missing}, 0)
    show_priority("zero", 0, 0)
    show_priority("reaped again", {missing}, 0)
    show_priority("set", {pid}, {want})
    show_priority("repeat", {pid}, {want})
"#
            ),
        );
        if let Some(stdout) = run(machine, &path, &dir) {
            assert_eq!(
                stdout,
                format!(
                    "reaped: not_found {0}\nzero: invalid 0\nreaped again: not_found {0}\nset: ok 0\nrepeat: ok 0\n",
                    libc::ESRCH
                )
            );
            assert_eq!(child.nice(), want, "{}: absolute nice", machine.name());
            report(&format!(
                "PASS priority_pid_live_and_reaped {}",
                machine.name()
            ));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn priority_pid_foreign_owner() {
    if !super::as_root() {
        report("SKIP priority_pid_foreign_owner reason=requires-root-for-a-real-uid-drop");
        return;
    }
    let dir = scratch("priority_pid_foreign_owner");
    for machine in MACHINES {
        let child = PriorityChild::start();
        let before = child.nice();
        let pid = child.pid();
        let path = entry(
            &dir,
            &format!(
                r#"
    os_set_ids(4242, 4242, List[int]()) else |e| {{
        match e {{
            denied => {{
                print("drop: denied")
                return 0
            }},
            invalid => {{
                print("drop: unmapped")
                return 0
            }},
            io => {{ return 1 }},
            unsupported => {{ return 1 }},
        }}
    }}
    show_priority("foreign", {pid}, 0 - 20)
"#
            ),
        );
        if let Some(stdout) = run(machine, &path, &dir) {
            let tier = machine.name();
            if stdout == "drop: denied\n" || stdout == "drop: unmapped\n" {
                report(&format!(
                    "SKIP priority_pid_foreign_owner {tier} reason={}",
                    stdout.trim()
                ));
                continue;
            }
            assert_eq!(stdout, format!("foreign: denied {}\n", libc::EPERM));
            assert_eq!(child.nice(), before);
            report(&format!("PASS priority_pid_foreign_owner {tier}"));
        }
    }
}
