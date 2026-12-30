//! `wolf build --static` (`[abi.target.static]`): a program linked with musl
//! that loads nothing, on Linux x86-64.
//!
//! The refusals run on every host. The programs need the release's link
//! files, which the static entry's two variables name
//! (`WOLF_STATIC_ENTRY_SYSROOT`, `WOLF_STATIC_ENTRY_MUSL_RT`; see
//! `static_entry.rs`): without them those tests say so and stop, and under
//! `WOLF_STATIC_ENTRY_REQUIRE=1` they fail.
//!
//! Each program is built both ways, and the static one must answer as the
//! usual one does. `WOLF_TEST_LIGATURE` adds a link through that ligature.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const STATIC_HOST: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory that holds `source` as `p.lu`.
fn scratch(tag: &str, source: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("static_link")
        .join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::write(dir.join("p.lu"), source).expect("write the program");
    dir
}

fn wolf(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut cmd = Command::new(lane_exit::wolf());
    cmd.current_dir(dir)
        .env_remove("WOLF_LD")
        .env_remove("WOLF_STATIC_DIR")
        .args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("wolf runs")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A build that must stop as a tool error (2), leave no program and say `why`.
fn refused(dir: &Path, args: &[&str], env: &[(&str, &Path)], why: &str) {
    let mut all = vec!["build", "p.lu", "--static", "-o", "prog"];
    all.extend(args);
    let out = wolf(dir, &all, env);
    let said = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{all:?}: {said}");
    assert!(said.contains(why), "{all:?} said: {said}");
    assert!(!dir.join("prog").exists(), "{all:?} left a program");
}

const HELLO: &str = "fn main() -> int {\n    print(\"hello\")\n    7\n}\n";

#[test]
fn every_other_host_refuses_it_by_name() {
    if STATIC_HOST {
        return;
    }
    let dir = scratch("host", HELLO);
    refused(&dir, &[], &[], "on Linux x86-64 only");
}

#[test]
fn it_goes_with_a_hosted_program_alone() {
    let dir = scratch("emit", HELLO);
    refused(&dir, &["--emit=obj"], &[], "--emit=bin alone");
    refused(
        &dir,
        &["--emit=obj", "--target", "x86_64-unknown-none"],
        &[],
        "requires a hosted link",
    );
}

#[test]
fn a_missing_link_file_is_named_before_the_program_is_read() {
    if !STATIC_HOST {
        return;
    }
    let dir = scratch("missing", "this is not wolf\n");
    let files = dir.join("files");
    std::fs::create_dir(&files).unwrap();
    for name in ["libwolf_rt.a", "crt1.o", "crti.o", "crtn.o"] {
        std::fs::write(files.join(name), b"").unwrap();
    }
    refused(&dir, &[], &[("WOLF_STATIC_DIR", &files)], "no libc.a in");
    refused(&dir, &[], &[], "beside `wolf`");
}

/// The directory `WOLF_STATIC_DIR` names, as the release archive lays it out.
fn link_files(dir: &Path) -> Option<PathBuf> {
    if !STATIC_HOST {
        return None;
    }
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    let (Some(sysroot), Some(rt)) = (
        var("WOLF_STATIC_ENTRY_SYSROOT"),
        var("WOLF_STATIC_ENTRY_MUSL_RT"),
    ) else {
        assert!(
            var("WOLF_STATIC_ENTRY_REQUIRE").is_none(),
            "the musl link files are required and not named"
        );
        eprintln!("static_link: SKIP: WOLF_STATIC_ENTRY_SYSROOT or _MUSL_RT is unset");
        return None;
    };
    let files = dir.join("files");
    std::fs::create_dir_all(&files).unwrap();
    let place = |src: &Path, name: &str| {
        lane_exit::place(src, &files.join(name), &mut || {}).expect(name);
    };
    for name in ["crt1.o", "crti.o", "crtn.o", "libc.a", "libunwind.a"] {
        place(&Path::new(&sysroot).join(name), name);
    }
    place(Path::new(&rt), "libwolf_rt.a");
    Some(files)
}

/// The ELF program header types of `path`.
fn headers(path: &Path) -> Vec<usize> {
    let b = std::fs::read(path).expect("read the program");
    let at = |i: usize, n: usize| -> usize {
        b[i..i + n]
            .iter()
            .rev()
            .fold(0, |v, &x| v << 8 | usize::from(x))
    };
    let (start, size, count) = (at(32, 8), at(54, 2), at(56, 2));
    (0..count).map(|i| at(start + i * size, 4)).collect()
}

const PT_DYNAMIC: usize = 2;
const PT_INTERP: usize = 3;
/// The table an unwinder looks frames up in.
const PT_GNU_EH_FRAME: usize = 0x6474_e550;

const TIERS: [&[&str]; 2] = [&[], &["--release"]];

/// Build `source` both ways on both tiers, run each with `args`, and hold
/// every one to `want`: the exit status and what it prints.
fn same(tag: &str, source: &str, args: &[&str], want: (i32, &str)) {
    let dir = scratch(tag, source);
    let Some(files) = link_files(&dir) else {
        return;
    };
    for tier in TIERS {
        for flag in [None, Some("--static")] {
            let name = flag.map_or("usual", |_| "static");
            let mut build = vec!["build", "p.lu", "--no-cache", "-o", name];
            build.extend(tier);
            build.extend(flag);
            let out = wolf(&dir, &build, &[("WOLF_STATIC_DIR", &files)]);
            assert!(out.status.success(), "{build:?}: {}", stderr(&out));
            let kinds = headers(&dir.join(name));
            let loads = kinds.contains(&PT_INTERP) || kinds.contains(&PT_DYNAMIC);
            assert_eq!(loads, flag.is_none(), "{build:?}: {kinds:?}");
            let table = kinds.contains(&PT_GNU_EH_FRAME);
            assert_eq!(table, flag.is_none(), "{build:?}: {kinds:?}");
            let run = Command::new(dir.join(name))
                .current_dir(&dir)
                .args(args)
                .env("STATIC_ROW", "seen")
                .output()
                .expect("the program runs");
            let said = String::from_utf8_lossy(&run.stdout).into_owned();
            assert_eq!(
                (run.status.code(), said.as_str()),
                (Some(want.0), want.1),
                "{build:?}: {}",
                stderr(&run)
            );
        }
    }
}

#[test]
fn a_program_answers_as_the_usual_one_does() {
    same(
        "answers",
        "fn main() -> !int {\n    for a in env_args() { print(\"[{a}]\") }\n    \
         print(env_get(\"STATIC_ROW\") else \"unseen\")\n    \
         fs_write_text(\"row.txt\", \"kept\")?\n    \
         print(fs_read_text(\"row.txt\")?)\n    7\n}\n",
        &["one", "two words", ""],
        (7, "[one]\n[two words]\n[]\nseen\nkept\n"),
    );
}

/// The runtime starts a child in another way here, mapped or not; the child's
/// answer and a missing program's must not show it.
#[test]
fn another_program_is_started_and_waited_for() {
    same(
        "spawn",
        "fn main() -> !int {\n    let a = os_spawn([\"/bin/sh\", \"-c\", \"exit 3\"])?\n    \
         print(\"{os_wait_status(a)?}\")\n    \
         let b = os_spawn_fds(\"/bin/sh\", [\"-c\", \"echo child; exit 4\"], [1, 1])?\n    \
         print(\"{os_wait_status(b)?}\")\n    \
         let gone = os_spawn([\"/no/such/program\"]) else -1\n    \
         print(\"{gone}\")\n    0\n}\n",
        &[],
        (0, "3\nchild\n4\n-1\n"),
    );
}

/// A fault that a proc contains leaves by a jump: it needs no frame table.
#[test]
fn a_contained_fault_stays_contained() {
    same(
        "fault",
        include_str!("../../../corpus/conc/proc_cap_fault_join.lu"),
        &[],
        (
            0,
            "fault true | alloc-contract true | reclaimed true | main-defer-ran",
        ),
    );
}

/// Nor does a proc that is killed or cancelled while it waits, a task whose
/// sibling fails, or a `par` that fails.
#[test]
fn a_kill_a_cancel_and_a_failed_task_end_as_usual() {
    for (tag, source, says) in [
        (
            "kill",
            include_str!("../../../corpus/conc/proc_kill_defers.lu"),
            "released",
        ),
        (
            "cancel",
            include_str!("../../../corpus/conc/proc_cancel_defers.lu"),
            "defer-ran\nreleased",
        ),
        (
            "sibling",
            include_str!("../../../corpus/conc/cancel_sibling.lu"),
            "",
        ),
        (
            "par",
            include_str!("../../../corpus/conc/par_fail_reraises.lu"),
            "failed: parse\n",
        ),
    ] {
        same(tag, source, &[], (0, says));
    }
}

/// A proc killed while it waits in a `par`, or in a file call
/// runs nothing on, and a `par` after a cancel is whole (wolf-lang#1641,
/// wolf-lang#1645): the same runtime, in a program without a loader.
#[test]
fn a_killed_or_cancelled_par_ends_as_usual() {
    const KILLED: &str = "join: killed; kill prompt\n";
    for (tag, source, want) in [
        (
            "par-recv",
            include_str!("fixtures/kill_park/par_recv.lu"),
            KILLED,
        ),
        (
            "par-sleep",
            include_str!("fixtures/kill_park/par_sleep.lu"),
            KILLED,
        ),
        (
            "pipe-read",
            include_str!("fixtures/kill_park/pipe_read.lu"),
            "join: killed; kill slow\n",
        ),
        (
            "par-whole",
            include_str!("fixtures/par_cancel/whole.lu"),
            "values 50000; wrong 0\njoined 0\n",
        ),
    ] {
        same(tag, source, &[], (0, want));
    }
}

/// A file's creation time, where the file system keeps one, is answered by
/// path, through the directory and from an open file alike: musl gives no
/// call for it, and the runtime asks the kernel (wolf-lang#1632).
#[test]
fn a_creation_time_is_known_as_usual() {
    same(
        "creation",
        "fn known(s: List[int]) -> bool { (s[3] >> 18) & 3 == 3 && s[18] > 0 }\n\n\
         fn main() -> !int {\n    \
         let f = fs_open(\"p.lu\")?\n    \
         let by_path = known(fs_stat(\"p.lu\")?)\n    \
         let as_link = known(fs_lstat(\"p.lu\")?)\n    \
         let as_open = known(fs_fstat_record(f)?)\n    \
         let at = known(fs_stat_at(fs_open_mode(\".\", 32)?, \"p.lu\")?)\n    \
         print(\"{by_path == at} {as_link == at} {as_open == at}\")\n    0\n}\n",
        &[],
        (0, "true true true\n"),
    );
}

/// A recursion without end is told as such on the main thread and in a task,
/// whatever the stack's limit. The runtime works out where the main thread's
/// stack ends from the kernel's own facts, for musl's answer is another.
#[test]
fn a_stack_overflow_is_reported_as_usual() {
    const DEEP: &str = "fn deep(n: int) -> int {\n    \
                        if n < 0 { 0 } else { deep(n + 1) + 1 }\n}\n\n";
    // The main thread is no task and has no name in the report.
    for (tag, main, task) in [
        (
            "overflow-main",
            "fn main() -> int {\n    print(\"before\")\n    \
             let x = deep(0)\n    print(\"unreachable: {x}\")\n    0\n}\n",
            "",
        ),
        (
            "overflow-task",
            "fn main() -> int {\n    print(\"before\")\n    scope s {\n        \
             s.spawn(fn() {\n            let x = deep(0)\n            \
             print(\"unreachable: {x}\")\n        })\n    }\n    0\n}\n",
            "main.task0.entry",
        ),
    ] {
        let dir = scratch(tag, &format!("{DEEP}{main}"));
        let Some(files) = link_files(&dir) else {
            return;
        };
        for tier in TIERS {
            for flag in [None, Some("--static")] {
                let mut build = vec!["build", "p.lu", "--no-cache", "-o", "prog"];
                build.extend(tier);
                build.extend(flag);
                let out = wolf(&dir, &build, &[("WOLF_STATIC_DIR", &files)]);
                assert!(out.status.success(), "{build:?}: {}", stderr(&out));
                for kib in ["1024", "8192"] {
                    let run = Command::new("/bin/sh")
                        .args(["-c", "ulimit -s \"$0\" && exec ./prog", kib])
                        .current_dir(&dir)
                        .output()
                        .expect("the program runs");
                    let at = format!("{build:?} with {kib} KiB");
                    let said = stderr(&run);
                    assert_eq!(
                        run.status.code(),
                        Some(134),
                        "{at}: {:?} {said}",
                        run.status
                    );
                    assert_eq!(run.stdout, b"before\n", "{at}");
                    // The address is the program's own; all else is the same.
                    let mut lines: Vec<&str> = said.lines().collect();
                    assert_eq!(lines.len(), 3, "{at}: {said}");
                    assert!(lines.remove(1).starts_with("  at pc=0x"), "{at}: {said}");
                    let task = format!("wolf-rt: stack overflow in task '{task}'");
                    assert_eq!(lines, ["wolf-trap: stack-overflow", &task], "{at}");
                }
            }
        }
    }
}

#[test]
fn the_target_is_the_musl_triple() {
    let source = "#[cfg(target = \"x86_64-unknown-linux-gnu\")]\nfn which() -> str { \"gnu\" }\n\n\
                  #[cfg(target = \"x86_64-unknown-linux-musl\")]\nfn which() -> str { \"musl\" }\n\n\
                  fn main() { print(which()) }\n";
    let dir = scratch("target", source);
    let Some(files) = link_files(&dir) else {
        return;
    };
    for (flags, want) in [(&[][..], "gnu\n"), (&["--static"][..], "musl\n")] {
        let mut args = vec!["run"];
        args.extend(flags);
        args.push("p.lu");
        let out = wolf(&dir, &args, &[("WOLF_STATIC_DIR", &files)]);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{args:?}");
    }
}

#[test]
fn c_read_with_the_hosts_headers_is_refused_where_it_stands() {
    let dir = scratch("import-c", "import c \"stdlib.h\"\n\nfn main() {}\n");
    let Some(files) = link_files(&dir) else {
        return;
    };
    let args = ["build", "p.lu", "--static", "-o", "prog"];
    let out = wolf(&dir, &args, &[("WOLF_STATIC_DIR", &files)]);
    let said = stderr(&out);
    assert!(
        !out.status.success() && !dir.join("prog").exists(),
        "{said}"
    );
    assert!(
        said.contains("C code in a static build") && said.contains("p.lu:1:1"),
        "{said}"
    );
}

#[test]
fn the_strip_levels_and_the_other_linkers_link_it_too() {
    let dir = scratch("links", HELLO);
    let Some(files) = link_files(&dir) else {
        return;
    };
    let mut rows: Vec<Vec<String>> = vec![
        vec!["--strip=debug".into()],
        vec!["--strip=all".into()],
        vec!["--linker=cc".into()],
    ];
    match std::env::var("WOLF_TEST_LIGATURE") {
        Ok(tool) if !tool.is_empty() => rows.push(vec![format!("--linker={tool}")]),
        _ => eprintln!("static_link: SKIP the ligature row: WOLF_TEST_LIGATURE is unset"),
    }
    for row in rows {
        let mut args = vec!["build", "p.lu", "--static", "--no-cache", "-o", "prog"];
        args.extend(row.iter().map(String::as_str));
        let out = wolf(&dir, &args, &[("WOLF_STATIC_DIR", &files)]);
        assert!(out.status.success(), "{row:?}: {}", stderr(&out));
        let kinds = headers(&dir.join("prog"));
        assert!(!kinds.contains(&PT_INTERP), "{row:?}");
        // No linker is asked for the frame table, and a C driver leaves it out.
        // Another linker may write it or not: no program needs it.
        let other = row[0].starts_with("--linker=") && row[0] != "--linker=cc";
        assert!(other || !kinds.contains(&PT_GNU_EH_FRAME), "{row:?}");
        let run = Command::new(dir.join("prog")).output().expect("runs");
        assert_eq!(run.status.code(), Some(7), "{row:?}");
        assert_eq!(run.stdout, b"hello\n", "{row:?}");
        eprintln!("static_link: linked with {row:?}");
    }
}
