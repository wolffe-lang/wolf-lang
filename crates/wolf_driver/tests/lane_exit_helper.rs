//! `lane_exit`, the module every driver test goes through for the
//! compiled machines. wolf-lang#471, #620: an exit 2 that names an
//! internal compiler error or a link error fails, never skips. #1366: a
//! compile error fails too, and any other refusal fails unless the run
//! names the machine; the runtime is built once per process tree (#1369).
//! The stderr texts below are the driver's own
//! (`crates/wolf_driver/src/main.rs`).

mod lane_exit;

use std::process::{ExitStatus, Output};

/// The rows that predate #1366 judge a native run under a policy that
/// names the native machine, so every refusal the old judge skipped still
/// reads as a skip here, and every failure still fails.
fn named_native(o: &Output, what: &str) -> bool {
    judge(
        o,
        Machine::Native,
        what,
        &skipping("native=the rows name it"),
    )
}

#[cfg(unix)]
fn status(code: i32) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(code << 8)
}

#[cfg(windows)]
fn status(code: i32) -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(code as u32)
}

fn out(code: i32, stderr: &str) -> Output {
    Output {
        status: status(code),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

#[test]
fn an_exit_two_with_no_ice_is_a_refusal() {
    for text in [
        "wolf conform-run: cannot run `cc`: No such file or directory (os error 2)",
        "wolf build: the release tier targets linux/x86-64 and macOS/aarch64",
        // `DEVICE` holds the letters, not the marker.
        "wolf build: write /tmp/x: No space left on DEVICE",
        "",
    ] {
        assert!(named_native(&out(2, text), "test"), "{text:?}");
    }
}

#[test]
fn any_other_exit_is_not_a_refusal() {
    for code in [0, 1, 3, 65, 101] {
        assert!(!named_native(
            &out(code, "wolf build: ICE: backend: x"),
            "test"
        ));
    }
}

#[test]
#[should_panic(expected = "internal compiler error")]
fn a_mid_end_ice_fails() {
    named_native(
        &out(
            2,
            "wolf build: ICE: mid-end broke the module\ntoken-linearity",
        ),
        "conform-run --release",
    );
}

#[test]
#[should_panic(expected = "wolf build: ICE: backend: bad")]
fn a_backend_ice_fails_and_names_itself() {
    named_native(&out(2, "wolf build: ICE: backend: bad"), "wolf build");
}

#[test]
#[should_panic(expected = "internal compiler error")]
fn a_conform_run_ice_fails() {
    named_native(
        &out(
            2,
            "warning: x\nwolf conform-run: ICE: native binary died without an exit code",
        ),
        "conform-run --native",
    );
}

/// wolf-lang#620: pkg.rs's diamond read this exact stderr (kasumi, GNU
/// ld via collect2; hasu's binutils 2.46 prints the same line) as a
/// skip. A link error is the compiler's defect, never the host's.
#[test]
#[should_panic(expected = "failed to LINK")]
fn a_gnu_ld_undefined_reference_fails() {
    named_native(
        &out(
            2,
            "ld: /tmp/wolf-link-1/02-root.o: in function `main':\n\
             main.lu:6:(.text+0x2f): undefined reference to `go'\n\
             collect2: error: ld returned 1 exit status\n\
             wolf run: `cc` failed linking ./.lu-cache/bin/main",
        ),
        "diamond-built",
    );
}

#[test]
#[should_panic(expected = "undefined symbol: go")]
fn an_lld_undefined_symbol_fails_and_names_itself() {
    named_native(
        &out(
            2,
            "ld.lld: error: undefined symbol: go\ncollect2: error: ld returned 1 exit status",
        ),
        "diamond-built",
    );
}

#[test]
fn every_linker_spelling_of_a_symbol_defect_fails() {
    for text in [
        "Undefined symbols for architecture arm64:\n  \"_go\", referenced from:",
        "duplicate symbol '_go' in:\n    a.o\n    b.o",
        "ld: b.o: multiple definition of `go'; a.o: first defined here",
        "ld.lld: error: duplicate symbol: go",
    ] {
        let r = std::panic::catch_unwind(|| named_native(&out(2, text), "test"));
        assert!(r.is_err(), "{text:?} was read as an environment refusal");
    }
}

/// A host that cannot link at all is a refusal (a skip only by name): no
/// symbol is named. The runtime missing beside `wolf` is never one (see
/// `no_name_hides_a_missing_runtime_a_compile_error_an_ice_or_a_link_error`).
#[test]
fn a_missing_linker_is_still_a_refusal() {
    for text in [
        "wolf run: cannot run `cc`: No such file or directory (os error 2)",
        "/usr/bin/ld: cannot find -lwolf_rt: No such file or directory\n\
         collect2: error: ld returned 1 exit status",
    ] {
        assert!(named_native(&out(2, text), "test"), "{text:?}");
    }
}

/// wolf-lang#1366: `wolf` exits 2 on a compile error too (EXIT_REJECTED,
/// the same code as a tool error). A program that does not compile is
/// never a host that cannot run a machine, so no skip, asked for by name
/// or not, may hide it.
#[test]
#[should_panic(expected = "the package does not compile")]
fn a_compile_error_fails() {
    named_native(
        &out(
            2,
            "error[E0201]: unknown name `x`\n\
             wolf build: the package does not compile; fix the errors above \
             (`wolf --explain E0201` explains this code, or any other, by name)",
        ),
        "wolf build",
    );
}

/// wolf-lang#1366: MSVC's `link.exe` names a symbol defect in its own
/// words; it is the compiler's defect on windows as `undefined reference
/// to` is on linux (wolf-lang#620).
#[test]
fn every_msvc_spelling_of_a_symbol_defect_fails() {
    for text in [
        "02-root.obj : error LNK2019: unresolved external symbol go referenced in function main\n\
         prog.exe : fatal error LNK1120: 1 unresolved externals\n\
         wolf build: `link.exe` (MSVC link.exe) failed linking prog.exe",
        "02-root.obj : error LNK2001: unresolved external symbol go",
        "02-root.obj : error LNK2005: go already defined in 01-a.obj\n\
         prog.exe : fatal error LNK1169: one or more multiply defined symbols found",
    ] {
        let r = std::panic::catch_unwind(|| named_native(&out(2, text), "test"));
        assert!(r.is_err(), "{text:?} was read as an environment refusal");
    }
}

// ---------------------------------------------------------------------------
// wolf-lang#1366: a refused machine fails unless the run names it.

use lane_exit::{Ensured, Layout, Machine, Policy, ensure, judge};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const NO_CC: &str = "wolf conform-run: cannot run `cc`: No such file or directory (os error 2)";

fn none() -> Policy {
    Policy::parse(None, None).unwrap()
}

fn skipping(list: &str) -> Policy {
    Policy::parse(Some(list), None).unwrap()
}

fn require() -> Policy {
    Policy::parse(None, Some("1")).unwrap()
}

fn fails(f: impl FnOnce() -> bool + std::panic::UnwindSafe) -> String {
    match std::panic::catch_unwind(f) {
        Ok(v) => panic!("expected a failure, got {v}"),
        Err(e) => e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    }
}

#[test]
fn machines_come_from_flags_words_and_tiers() {
    assert_eq!(Machine::of("--checked"), Machine::Checked);
    assert_eq!(Machine::of("--native"), Machine::Native);
    assert_eq!(Machine::of("release"), Machine::Release);
    assert_eq!(Machine::tier(true), Machine::Release);
    assert_eq!(Machine::tier(false), Machine::Native);
    assert!(Machine::Checked.served());
    let r = std::panic::catch_unwind(|| Machine::of("--fast"));
    assert!(r.is_err(), "an unknown machine fails the test");
}

#[test]
fn the_skip_list_names_a_machine_and_a_reason() {
    let p = Policy::parse(Some("release=no clang 15 here; native=no cc"), None).unwrap();
    assert_eq!(p.reason(Machine::Release), Some("no clang 15 here"));
    assert_eq!(p.reason(Machine::Native), Some("no cc"));
    assert!(!p.require);
    assert_eq!(Policy::parse(Some(""), None).unwrap(), none());
    assert_eq!(Policy::parse(None, Some("0")).unwrap(), none());
    for (skip, require, why) in [
        (Some("release"), None, "names no reason"),
        (Some("release="), None, "empty reason"),
        (Some("release=  "), None, "empty reason"),
        (Some("checked=x"), None, "never skipped"),
        (Some("fast=x"), None, "is not a machine"),
        (Some("native=a;native=b"), None, "named twice"),
        (Some("release=x;"), None, "names no reason"),
        (Some("release=x"), Some("1"), "allows no skip"),
        (None, Some("yes"), "`1`, `0` or unset"),
    ] {
        let e = Policy::parse(skip, require).expect_err(&format!("{skip:?} {require:?}"));
        assert!(e.contains(why), "{skip:?} {require:?}: {e}");
    }
}

#[test]
fn a_row_that_ran_is_never_a_skip() {
    for code in [0, 1, 3, 4, 101] {
        assert!(!judge(&out(code, NO_CC), Machine::Native, "t", &none()));
    }
    assert!(!judge(&out(2, NO_CC), Machine::Checked, "t", &none()));
}

#[test]
fn an_unnamed_refusal_fails() {
    for m in [Machine::Native, Machine::Release] {
        let e = fails(|| judge(&out(2, NO_CC), m, "t", &none()));
        assert!(e.contains("no skip was asked for by name"), "{e}");
        assert!(
            e.contains(&format!("WOLF_TEST_SKIP='{}=<reason>'", m.name())),
            "{e}"
        );
    }
    let e = fails(|| judge(&out(2, NO_CC), Machine::Release, "t", &skipping("native=x")));
    assert!(e.contains("no skip was asked for by name"), "{e}");
}

#[test]
fn a_named_refusal_skips() {
    assert!(judge(
        &out(2, NO_CC),
        Machine::Native,
        "t",
        &skipping("native=no cc here")
    ));
    assert!(judge(
        &out(2, NO_CC),
        Machine::Release,
        "t",
        &skipping("release=x")
    ));
}

#[test]
fn require_allows_no_skip() {
    let e = fails(|| judge(&out(2, NO_CC), Machine::Native, "t", &require()));
    assert!(e.contains("allows no skip"), "{e}");
}

#[test]
fn no_name_hides_a_missing_runtime_a_compile_error_an_ice_or_a_link_error() {
    let all = skipping("native=x;release=y");
    for text in [
        "wolf conform-run: libwolf_rt.a not found next to the `wolf` binary (build it with \
         `cargo build -p wolf_rt`, or point WOLF_RT_LIB at it)",
        "wolf build: the package does not compile; fix the errors above",
        "wolf build: ICE: backend: bad",
        "ld.lld: error: undefined symbol: go",
        "02-root.obj : error LNK2019: unresolved external symbol go referenced in function main",
    ] {
        for m in [Machine::Native, Machine::Release] {
            let r = std::panic::catch_unwind(|| judge(&out(2, text), m, "t", &all));
            assert!(r.is_err(), "{text:?} on {m:?} was skipped by name");
        }
    }
}

/// The backend's own refusal of a host it does not serve is a counted
/// skip there, and a failure on a host it serves; never the test's guess.
#[test]
fn a_platform_refusal_is_judged_against_this_host() {
    for (tier, text) in [
        (
            Machine::Release,
            "wolf conform-run: this host cannot run the release tier: the release tier \
             targets linux/x86-64 and macOS/aarch64",
        ),
        (
            Machine::Native,
            "wolf conform-run: this host cannot run the native tier: native codegen targets \
             linux/x86-64, macOS/aarch64, and windows/x86-64",
        ),
    ] {
        for code in [2, 0] {
            if tier.served() {
                let e = fails(|| judge(&out(code, text), tier, "t", &none()));
                assert!(e.contains("this host is one it serves"), "{e}");
            } else {
                assert!(judge(&out(code, text), tier, "t", &none()));
                let e = fails(|| judge(&out(code, text), tier, "t", &require()));
                assert!(e.contains("allows no skip"), "{e}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// wolf-lang#1366, wolf-lang#1369: the runtime is built once, and never
// replaced under a reader. A slow builder stretches cargo's own window
// (it removes the archive, waits, writes it again: a no-op `cargo build
// -p wolf_rt` replaces the archive too).

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("lane-exit-helper")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn stub_layout(dir: &Path) -> Layout {
    let wolf = dir.join("wolf-stub");
    if !wolf.exists() {
        std::fs::write(&wolf, b"wolf").unwrap();
    }
    Layout::in_dir(dir, &wolf, "rt-stub.a")
}

/// Remove the archive after `before`, write it again after `gap`.
fn slow_build(layout: &Layout, before: u64, gap: u64, tag: &str) -> Result<(), String> {
    std::thread::sleep(Duration::from_millis(before));
    let _ = std::fs::remove_file(&layout.archive);
    std::thread::sleep(Duration::from_millis(gap));
    std::fs::write(&layout.archive, tag).map_err(|e| e.to_string())
}

#[test]
fn threads_that_ask_at_once_build_once() {
    let dir = scratch("threads");
    let layout = stub_layout(&dir);
    let builds = AtomicUsize::new(0);
    let answers: Vec<Ensured> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|i| {
                let (layout, builds) = (&layout, &builds);
                s.spawn(move || {
                    ensure(layout, &mut || {
                        builds.fetch_add(1, Ordering::SeqCst);
                        slow_build(layout, 100, 300, &format!("thread {i}"))
                    })
                    .unwrap()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(builds.load(Ordering::SeqCst), 1, "{answers:?}");
    assert_eq!(answers.iter().filter(|a| **a == Ensured::Built).count(), 1);
    assert!(layout.archive.is_file());
}

#[test]
fn a_changed_wolf_or_archive_builds_again() {
    let dir = scratch("stamp");
    let layout = stub_layout(&dir);
    let mut n = 0;
    let mut build = || {
        n += 1;
        std::fs::write(&layout.archive, format!("build {n}")).map_err(|e| e.to_string())
    };
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Built);
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Current);
    std::fs::write(&layout.wolf, b"wolf, relinked").unwrap();
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Built);
    std::fs::write(&layout.archive, b"replaced by hand, longer").unwrap();
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Built);
    std::fs::remove_file(&layout.archive).unwrap();
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Built);
    assert_eq!(ensure(&layout, &mut build).unwrap(), Ensured::Current);
}

#[test]
fn a_build_that_leaves_no_archive_fails() {
    let dir = scratch("no-archive");
    let layout = stub_layout(&dir);
    let e = ensure(&layout, &mut || Ok(())).unwrap_err();
    assert!(e.contains("is not beside"), "{e}");
    let e = ensure(&layout, &mut || Err("cargo said no".into())).unwrap_err();
    assert_eq!(e, "cargo said no");
}

#[test]
fn the_layout_is_cargos_own() {
    let dir = scratch("layout");
    let target = dir.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::create_dir_all(target.join("x86_64-unknown-linux-musl/release")).unwrap();
    std::fs::write(
        target.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
    let l = Layout::of(&target.join("debug/wolf")).unwrap();
    assert_eq!(
        (
            l.target_dir.as_path(),
            l.profile.as_str(),
            l.triple.as_deref()
        ),
        (target.as_path(), "debug", None)
    );
    assert_eq!(l.archive, target.join("debug").join(lane_exit::RT_LIB_NAME));
    let l = Layout::of(&target.join("x86_64-unknown-linux-musl/release/wolf")).unwrap();
    assert_eq!(
        (
            l.target_dir.as_path(),
            l.profile.as_str(),
            l.triple.as_deref()
        ),
        (
            target.as_path(),
            "release",
            Some("x86_64-unknown-linux-musl")
        )
    );
    let e = Layout::of(&dir.join("elsewhere/debug/wolf")).unwrap_err();
    assert!(e.contains("CACHEDIR.TAG"), "{e}");
}

/// A target directory made before cargo ran (a `mkdir`, a restored cache)
/// holds no `CACHEDIR.TAG`; it is found when this test was built in it.
#[test]
fn a_target_directory_cargo_did_not_make_is_found_when_it_built_this_test() {
    let dir = scratch("untagged");
    let target = dir.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::create_dir_all(target.join("x86_64-unknown-linux-musl/debug")).unwrap();
    let wolf = target.join("debug/wolf");
    let e = Layout::of_in(&wolf, &dir.join("another")).unwrap_err();
    assert!(e.contains("CACHEDIR.TAG"), "{e}");
    let l = Layout::of_in(&wolf, &target).unwrap();
    assert_eq!(
        (
            l.target_dir.as_path(),
            l.profile.as_str(),
            l.triple.as_deref()
        ),
        (target.as_path(), "debug", None)
    );
    let l = Layout::of_in(
        &target.join("x86_64-unknown-linux-musl/debug/wolf"),
        &target,
    )
    .unwrap();
    assert_eq!(
        (l.target_dir.as_path(), l.triple.as_deref()),
        (target.as_path(), Some("x86_64-unknown-linux-musl"))
    );
}

/// The race, across processes: four copies of this binary, started a
/// second apart, each ensure the archive and then watch it for three
/// seconds. Guarded, one builds and no watcher ever finds it missing;
/// with no lock and no stamp, each later build's removal lands inside an
/// earlier copy's watch.
#[test]
fn processes_never_see_the_archive_missing() {
    let dir = scratch("processes");
    stub_layout(&dir);
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..4)
        .map(|k| {
            std::process::Command::new(&exe)
                .args(["race_child", "--exact", "--nocapture", "--test-threads=1"])
                .env("LANE_EXIT_RACE", format!("{k}:{}", dir.display()))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut reports = Vec::new();
    for c in children {
        let o = c.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        assert!(
            o.status.success(),
            "{text}\n{}",
            String::from_utf8_lossy(&o.stderr)
        );
        let line = text
            .lines()
            .find_map(|l| l.find("RACE-CHILD ").map(|i| l[i..].to_string()))
            .unwrap_or_else(|| panic!("no RACE-CHILD line:\n{text}"));
        reports.push(line);
    }
    let built = reports.iter().filter(|l| l.contains(" Built ")).count();
    let gaps: usize = reports
        .iter()
        .map(|l| l.rsplit("gaps=").next().unwrap().parse::<usize>().unwrap())
        .sum();
    assert_eq!((built, gaps), (1, 0), "{reports:#?}");
}

/// One copy's part in [`processes_never_see_the_archive_missing`]; a
/// plain run (no `LANE_EXIT_RACE`) does nothing.
#[test]
fn race_child() {
    let Ok(spec) = std::env::var("LANE_EXIT_RACE") else {
        return;
    };
    let (k, dir) = spec.split_once(':').unwrap();
    let k: u64 = k.parse().unwrap();
    std::thread::sleep(Duration::from_millis(1000 * k));
    let layout = stub_layout(Path::new(dir));
    let ensured = ensure(&layout, &mut || {
        slow_build(&layout, 200, 600, &format!("child {k}"))
    })
    .unwrap();
    let mut gaps = 0;
    let mut was_there = true;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(3000) {
        let there = layout.archive.is_file();
        if was_there && !there {
            gaps += 1;
        }
        was_there = there;
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("RACE-CHILD {k} {ensured:?} gaps={gaps}");
}

// ---------------------------------------------------------------------------
// wolf-lang#928: a test that runs `wolf`, or a fake tool, from a directory
// of its own places a copy there. Another test thread can fork at any
// moment, and its child keeps every descriptor of this process until its
// own exec; Linux refuses to run a file that any process holds open for
// writing ("Text file busy"). The hook below forks at the worst moment of a
// placement, while its bytes are written, and the child stays between fork
// and exec until the copy has been run.

#[cfg(target_os = "linux")]
mod placement {
    use super::{lane_exit, scratch};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;

    /// Fork a child that says so and then waits `hold` before its exec,
    /// keeping every descriptor this process had open at the fork. Returns
    /// once the child exists.
    fn fork_and_hold(hold: Duration) -> std::thread::JoinHandle<()> {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let fd = theirs.as_raw_fd();
        let h = std::thread::spawn(move || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", ":"]);
            // SAFETY: the closure runs in the child between fork and exec and
            // calls only write(2) and nanosleep(2), both async-signal-safe.
            unsafe {
                cmd.pre_exec(move || {
                    libc::write(fd, b"f".as_ptr().cast(), 1);
                    std::thread::sleep(hold);
                    Ok(())
                });
            }
            let _ = cmd.status();
            drop(theirs);
        });
        let mut b = [0u8; 1];
        ours.read_exact(&mut b).unwrap();
        h
    }

    fn script(path: &std::path::Path) {
        std::fs::write(path, "#!/bin/sh\necho placed\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_placed_tool_runs_though_a_fork_held_the_placement_open() {
        let dir = scratch("placement");
        // The control: this kernel refuses to run a file this process
        // holds open for writing. Where it does not, the race cannot
        // happen and the row has nothing to show.
        let probe = dir.join("probe");
        let mut held = std::fs::File::create(&probe).unwrap();
        held.write_all(b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = matches!(
            Command::new(&probe).status(),
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY)
        );
        drop(held);
        if !refused {
            let _ = std::io::stderr().write_all(
                b"wolf-lanes: NOTE this kernel runs a file held open for writing; \
                  the placement row has no race to show here (wolf-lang#928)\n",
            );
            return;
        }
        let src = dir.join("tool.src");
        script(&src);
        let dest = dir.join("tool");
        let mut child = None;
        lane_exit::place(&src, &dest, &mut || {
            child = Some(fork_and_hold(Duration::from_millis(1500)))
        })
        .unwrap();
        let run = Command::new(&dest).output();
        child.expect("the hook ran").join().unwrap();
        let out = run.unwrap_or_else(|e| {
            panic!(
                "the placed tool does not run while a child forked during its \
                 placement waits for its exec: {e} (wolf-lang#928)"
            )
        });
        assert_eq!(String::from_utf8_lossy(&out.stdout), "placed\n");
    }
}
