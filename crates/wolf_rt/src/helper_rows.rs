//! A panic in one of the runtime's own threads (`[conc.task.helper]`): each
//! thread the runtime starts, with a panic planted in it, in a child that is
//! this test binary again. A source check fails when a thread is started any
//! other way than through the one place that carries the rule.

use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::signal::meaning;

/// The row a child runs, and the thread that panics in it.
const ROW: &str = "WOLF_HELPER_ROW";
const PLANT: &str = "WOLF_HELPER_PLANT";

/// Called by each of the runtime's threads as it begins: the planted panic.
pub(crate) fn plant(thread: &str) {
    if std::env::var(PLANT).is_ok_and(|p| p == thread) {
        panic!("planted in {thread}");
    }
}

struct Ended {
    status: Option<ExitStatus>,
    out: String,
    err: String,
}

/// `row` again in a child with `env`; no status when it has not ended in 30 s.
fn child(row: &str, env: &[(&str, &str)]) -> Ended {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args([
        "--exact",
        &format!("helper_rows::{row}"),
        "--nocapture",
        "--test-threads=1",
    ])
    .env(ROW, row)
    .envs(env.iter().copied())
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut c = c.spawn().expect("the child");
    let end = Instant::now() + Duration::from_secs(30);
    let mut ended = false;
    while !ended && Instant::now() < end {
        ended = c.try_wait().expect("the child's status").is_some();
        std::thread::sleep(Duration::from_millis(2));
    }
    if !ended {
        // The child this row started.
        let _ = c.kill();
    }
    let o = c.wait_with_output().expect("the child's output");
    Ended {
        status: ended.then_some(o.status),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn in_child(row: &str) -> bool {
    std::env::var(ROW).is_ok_and(|r| r == row)
}

/// The child's last act where the planted panic ended nothing.
fn lived_on() -> ! {
    std::thread::sleep(Duration::from_secs(3));
    println!("lived on");
    std::process::exit(0);
}

fn hand_over(text: &str) {
    // SAFETY: a write of a live buffer.
    let n = unsafe { libc::write(1, text.as_ptr().cast(), text.len()) };
    assert_eq!(n, text.len() as isize);
}

/// The one line, whole, and nothing beside it.
fn is_the_line(err: &str, thread: &str, why: &str) -> bool {
    let start =
        format!("wolf-rt: the runtime's own thread {thread} panicked, so the program ends: ");
    err.starts_with(&start)
        && err[start.len()..].starts_with(why)
        && err.ends_with(")\n")
        && err.matches('\n').count() == 1
        && err.len() <= 512
}

fn ends_with_the_line(e: &Ended, thread: &str, why: &str) {
    let signal = e.status.and_then(|s| s.signal());
    assert_eq!(
        signal,
        Some(libc::SIGABRT),
        "{thread}: the end, {:?}, out {:?}, err {:?}",
        e.status,
        e.out,
        e.err
    );
    assert!(is_the_line(&e.err, thread, why), "{thread}: {:?}", e.err);
}

/// What the program wrote before is there; `begin` starts the thread.
fn a_planted_panic_ends_it(row: &str, thread: &str, env: &[(&str, &str)], begin: fn()) {
    if in_child(row) {
        hand_over("handed over\n");
        begin();
        lived_on();
    }
    let mut env = env.to_vec();
    env.push((PLANT, thread));
    let e = child(row, &env);
    ends_with_the_line(&e, thread, &format!("planted in {thread} ("));
    assert!(e.out.contains("handed over\n"), "{:?}", e.out);
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(20)
}

fn look_up(
    pool: &'static crate::resolve::Pool,
    lookup: impl FnOnce(&str) -> Result<Vec<std::net::IpAddr>, crate::resolve::LookupFail>
    + Send
    + 'static,
) -> Result<Vec<String>, &'static str> {
    crate::resolve::resolve_by(pool, lookup, "planted.test", far(), &mut |rx, end| {
        crate::resolve::wait_answer(rx, end)
    })
}

fn one_task() {
    let r = crate::task::scope("rows", |s| {
        s.spawn("t", |_| crate::task::ExitReason::Normal);
    });
    assert!(r.is_ok());
}

#[test]
fn the_signal_thread() {
    a_planted_panic_ends_it("the_signal_thread", "wolf-signal", &[], || {
        assert_eq!(crate::signal::listen(meaning::USER), 0);
    });
}

#[test]
fn the_socket_thread() {
    a_planted_panic_ends_it("the_socket_thread", "wolf-reactor", &[], || {
        let mut fds = [0; 2];
        // SAFETY: a pair written by the call; a wait on a live descriptor.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let _ = crate::reactor::wait_fd(
            fds[0],
            crate::reactor::Interest::Read,
            Some(Instant::now() + Duration::from_secs(5)),
        );
    });
}

#[test]
fn a_lookup_thread() {
    a_planted_panic_ends_it("a_lookup_thread", "wolf-resolve", &[], || {
        let _ = look_up(&crate::resolve::POOL, |_| Ok(Vec::new()));
    });
}

/// The thread that opens a FIFO for a program that listens; macOS alone.
#[cfg(target_os = "macos")]
#[test]
fn an_open_thread() {
    a_planted_panic_ends_it("an_open_thread", "wolf-open", &[], || {
        assert_eq!(crate::signal::listen(meaning::USER), 0);
        assert_eq!(crate::signal::whole_open(|| true, || 7), 7);
    });
}

#[test]
fn a_task_thread() {
    a_planted_panic_ends_it("a_task_thread", "wolf-worker", &[], one_task);
}

/// The thread that ends the program half a second after a linked death.
#[test]
fn the_thread_that_ends_a_dying_program() {
    a_planted_panic_ends_it(
        "the_thread_that_ends_a_dying_program",
        "wolf-root-end",
        &[],
        crate::task::start_root_guard,
    );
}

/// A task thread on the C library's own stack: none of the runtime's could
/// be mapped, here because no host has one of 2^60 bytes.
#[test]
fn a_task_thread_without_a_stack_of_ours() {
    a_planted_panic_ends_it(
        "a_task_thread_without_a_stack_of_ours",
        "wolf-worker",
        &[("WOLF_TASK_STACK", "1152921504606846976")],
        one_task,
    );
}

/// Sixteen threads panic at one moment, twenty times over: one line.
#[test]
fn many_at_once_say_one_line() {
    const MANY: usize = 16;
    if in_child("many_at_once_say_one_line") {
        static POOL: crate::resolve::Pool = crate::resolve::Pool::new(MANY);
        static TOGETHER: std::sync::Barrier = std::sync::Barrier::new(MANY);
        std::thread::scope(|s| {
            for _ in 0..MANY {
                s.spawn(|| {
                    look_up(&POOL, |_| {
                        TOGETHER.wait();
                        panic!("all at once")
                    })
                });
            }
        });
        lived_on();
    }
    for _ in 0..20 {
        let e = child("many_at_once_say_one_line", &[]);
        ends_with_the_line(&e, "wolf-resolve", "all at once (");
    }
}

/// What the panic says is put on the one line: no line end or control byte,
/// cut between two characters, and the place it happened at kept.
#[test]
fn a_long_reason_is_one_line() {
    if in_child("a_long_reason_is_one_line") {
        let _ = look_up(&crate::resolve::POOL, |_| {
            panic!("first\nsecond\u{1b}[31m {}", "\u{e9}".repeat(4000))
        });
        lived_on();
    }
    let e = child("a_long_reason_is_one_line", &[]);
    ends_with_the_line(&e, "wolf-resolve", "first second [31m \u{e9}\u{e9}");
    assert!(
        e.err.contains("... (crates/wolf_rt/src/helper_rows.rs:"),
        "{:?}",
        e.err
    );
    assert!(!e.err.contains('\u{fffd}'), "{:?}", e.err);
}

/// Standard error made a pipe: full with its reader asleep, or with no reader.
fn standard_error_is_a_pipe(full: bool) {
    let mut p = [0; 2];
    // SAFETY: a pipe of this child's own, put in the place of its standard
    // error, and a C stream over it that holds text it has not written.
    unsafe {
        assert_eq!(libc::pipe(p.as_mut_ptr()), 0);
        if full {
            let was = libc::fcntl(p[1], libc::F_GETFL);
            libc::fcntl(p[1], libc::F_SETFL, was | libc::O_NONBLOCK);
            while libc::write(p[1], [0u8; 4096].as_ptr().cast(), 4096) > 0 {}
            while libc::write(p[1], [0u8; 1].as_ptr().cast(), 1) > 0 {}
            libc::fcntl(p[1], libc::F_SETFL, was);
            let stream = libc::fdopen(libc::dup(p[1]), c"w".as_ptr());
            assert!(!stream.is_null() && libc::fputs(c"held".as_ptr(), stream) >= 0);
        } else {
            libc::close(p[0]);
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        libc::dup2(p[1], 2);
    }
}

/// A standard error that nobody reads does not keep the program: not a full
/// pipe, not one whose reader is gone (`SIGPIPE` would end it, by another
/// status), and nothing that a C stream still holds is written.
#[test]
fn a_standard_error_that_takes_nothing() {
    const ROW_NAME: &str = "a_standard_error_that_takes_nothing";
    if in_child(ROW_NAME) {
        standard_error_is_a_pipe(std::env::var("WOLF_HELPER_FULL").is_ok());
        let _ = look_up(&crate::resolve::POOL, |_| panic!("unheard"));
        lived_on();
    }
    for env in [&[("WOLF_HELPER_FULL", "1")][..], &[]] {
        let t0 = Instant::now();
        let e = child(ROW_NAME, env);
        assert_eq!(
            e.status.and_then(|s| s.signal()),
            Some(libc::SIGABRT),
            "{env:?}: {:?} {:?}",
            e.status,
            e.out
        );
        assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    }
}

/// `SIGABRT` listened for, ignored or blocked by the program: the same end.
#[test]
fn an_abort_the_program_asked_for_itself() {
    const ROW_NAME: &str = "an_abort_the_program_asked_for_itself";
    const HOW: &str = "WOLF_HELPER_ABORT";
    if in_child(ROW_NAME) {
        // SAFETY: this child's own disposition and mask, before any thread.
        unsafe {
            match std::env::var(HOW).as_deref() {
                Ok("listened") => assert_eq!(crate::signal::listen(meaning::ABORT), 0),
                Ok("ignored") => {
                    libc::signal(libc::SIGABRT, libc::SIG_IGN);
                }
                _ => {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigfillset(&mut set);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                }
            }
        }
        let _ = look_up(&crate::resolve::POOL, |_| panic!("meant"));
        lived_on();
    }
    for how in ["listened", "ignored", "blocked"] {
        ends_with_the_line(&child(ROW_NAME, &[(HOW, how)]), "wolf-resolve", "meant (");
    }
}

/// A panic in the program's own part keeps its meaning, with every helper
/// running: a task's is its exit reason, a thread's is its join's, the text
/// is the usual one, and the program lives on.
#[test]
fn a_panic_of_the_programs_own_ends_nothing() {
    const ROW_NAME: &str = "a_panic_of_the_programs_own_ends_nothing";
    if in_child(ROW_NAME) {
        assert_eq!(crate::signal::listen(meaning::USER), 0);
        assert!(look_up(&crate::resolve::POOL, |_| Ok(vec![[192, 0, 2, 1].into()])).is_ok());
        for _ in 0..50 {
            let r = crate::task::scope("rows", |s| {
                s.spawn("boom", |_| panic!("in a task"));
            });
            assert_eq!(r, Err(crate::task::ExitReason::Panicked));
        }
        let t = std::thread::spawn(|| panic!("in a thread"));
        assert!(t.join().is_err());
        one_task();
        println!("as before");
        return;
    }
    let e = child(ROW_NAME, &[]);
    assert!(
        e.status.is_some_and(|s| s.success()),
        "{:?}: {}",
        e.status,
        e.err
    );
    assert!(e.out.contains("as before"), "{}", e.out);
    assert_eq!(e.err.matches("in a task").count(), 50, "{}", e.err);
    assert_eq!(e.err.matches("in a thread").count(), 1, "{}", e.err);
    assert!(!e.err.contains("wolf-rt:"), "{}", e.err);
}

/// A panic in a proc's exit sequence, on a task thread: its own line, that
/// alone, and the same status.
#[test]
fn a_panic_in_an_exit_sequence_says_its_own_line() {
    const ROW_NAME: &str = "a_panic_in_an_exit_sequence_says_its_own_line";
    if in_child(ROW_NAME) {
        crate::task::an_exit_sequence_that_panics();
        lived_on();
    }
    let e = child(ROW_NAME, &[]);
    let signal = e.status.and_then(|s| s.signal());
    assert_eq!(signal, Some(libc::SIGABRT), "{:?}: {}", e.status, e.err);
    let own = "wolf-proc: exit sequence panicked: in the sequence (crates/";
    let one = e.err.starts_with(own) && e.err.ends_with(")\n");
    assert!(one && e.err.matches('\n').count() == 1, "{}", e.err);
}

// ---- the source check -----------------------------------------------------

/// Every way this source has to make a thread.
const WAYS: [&str; 8] = [
    "thread::spawn",
    "thread::Builder",
    "thread::scope",
    "thread::{",
    "thread::*",
    "spawn_scoped",
    "pthread_create(",
    "CreateThread(",
];

/// Where threads are made, and what makes each right. Anything else is a
/// thread without the rule: start it with `helper::spawn`, or, when a panic
/// in it is the program's own, write it down here with the reason.
const MADE: [(&str, &str, usize, &str); 9] = [
    (
        "wolf_rt/src/helper.rs",
        "thread::Builder",
        3,
        "the one place, and on windows the end's own clock",
    ),
    (
        "wolf_rt/src/helper.rs",
        "spawn_scoped",
        2,
        "the one place: its name and its call",
    ),
    (
        "wolf_rt/src/signal.rs",
        "thread::scope",
        1,
        "borrows for the open",
    ),
    (
        "wolf_rt/src/signal.rs",
        "spawn_scoped",
        1,
        "the open, by helper::spawn_scoped",
    ),
    (
        "wolf_rt/src/task/pool.rs",
        "pthread_create(",
        1,
        "runs start_worker's helper::run",
    ),
    (
        "wolf_mem/src/ubcheck.rs",
        "thread::scope",
        1,
        "the checked program's own threads",
    ),
    (
        "wolf_mem/src/ubcheck.rs",
        "thread::Builder",
        2,
        "the checked program: main, each task",
    ),
    ("wolf_mem/src/ubcheck.rs", "spawn_scoped", 2, "the same two"),
    (
        "wolf_rt/src/task/pool.rs",
        "thread::Builder",
        1,
        "windows: runs start_worker's helper::run",
    ),
];

/// `text` without its comments and without the items that only a test build
/// has; the names of the modules among those.
fn shipped(text: &str) -> (String, Vec<String>) {
    let (mut kept, mut gone) = (String::new(), Vec::new());
    let mut lines = text.lines();
    let deep = |l: &str| l.len() - l.trim_start().len();
    while let Some(line) = lines.next() {
        let attr = line.trim_start();
        let only_tests = attr == "#[test]"
            || (attr.starts_with("#[cfg(") && attr.contains("test") && !attr.contains("not(test"));
        if only_tests {
            // The item ends at the first line as deep as its attribute that
            // closes something; what stands between is deeper.
            for l in lines.by_ref() {
                let t = l.trim_start();
                if let Some(at) = t.strip_prefix("#[path = \"") {
                    gone.push(at.trim_end_matches("\"]").to_string());
                } else if let Some(m) = t.split("mod ").nth(1).and_then(|m| m.strip_suffix(';')) {
                    gone.push(format!("{m}.rs"));
                }
                if deep(l) == deep(line)
                    && !t.starts_with(['#', '/'])
                    && t.ends_with([';', '}', ','])
                {
                    break;
                }
            }
            continue;
        }
        if !line.trim_start().starts_with("//") {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    (kept, gone)
}

fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).expect("a source directory") {
        let p = e.expect("an entry").path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every thread this source makes outside its tests, by file and way.
fn made(files: &[(String, String)]) -> Vec<(String, &'static str, usize)> {
    let read: Vec<_> = files.iter().map(|(n, t)| (n, shipped(t))).collect();
    let gone: Vec<&String> = read.iter().flat_map(|(_, (_, g))| g).collect();
    let mut out = Vec::new();
    for (name, (text, _)) in &read {
        if gone.iter().any(|g| name.ends_with(&format!("/{g}"))) {
            continue;
        }
        for way in WAYS {
            let n = text.lines().filter(|l| l.contains(way)).count();
            if n > 0 {
                out.push(((*name).clone(), way, n));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn every_thread_the_runtime_starts_has_the_rule() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/");
    let mut files = Vec::new();
    for dir in ["wolf_rt/src", "wolf_mem/src"] {
        sources(&crates.join(dir), &mut files);
    }
    let files: Vec<(String, String)> = files
        .iter()
        .map(|p| {
            let name = p.strip_prefix(crates).expect("under crates/");
            let text = std::fs::read_to_string(p).expect("a source");
            (name.to_string_lossy().replace('\\', "/"), text)
        })
        .collect();
    let mut want: Vec<_> = MADE
        .iter()
        .map(|&(f, way, n, _)| (f.to_string(), way, n))
        .collect();
    want.sort();
    assert_eq!(made(&files), want, "a thread is started without the rule");
    // And the check itself sees one more, in shipping code alone.
    let more = |text: &str| {
        let mut f = files.clone();
        f.push(("wolf_rt/src/new.rs".into(), text.into()));
        made(&f) != want
    };
    let thread = "fn f() {\n    std::thread::spawn(g);\n}\n";
    assert!(more(thread));
    assert!(more(&format!(
        "#[cfg(test)]\nmod tests {{\n    use x;\n}}\n{thread}"
    )));
    assert!(!more(&format!(
        "#[cfg(test)]\nmod tests {{\n{}}}\n",
        "    std::thread::spawn(g);\n"
    )));
}
