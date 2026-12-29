//! Starting a program on linux copies nothing of this process
//! (`[os.proc.start]`), whichever call starts it and whatever it asks.
//!
//! A kernel that will not copy a large process answers `ENOMEM` to a fork.
//! [`refuse`] makes this kernel answer the same, whatever the size: a filter
//! on the calling thread, which its children inherit. Those rows run alone in
//! a child of this binary, for a filter cannot be taken off.

use crate::borrowed_start::{STACK, steps};
use crate::mapped_spawn_rows::{
    alone, close, drain, forks, no_child_left, pipe, scratch, spawn, spawn_env, spawn_job, status,
};
use crate::os::{
    __wolf_rt_os_spawn, __wolf_rt_os_spawn_job, __wolf_rt_os_spawn_session, ChildTable, proc_code,
};
use std::io::Error;
use std::os::fd::AsRawFd as _;
use std::sync::atomic::{AtomicI32, Ordering};

/// What [`refuse`] lets this thread do no more.
enum Refused {
    /// A start that would copy this process.
    Copies,
    /// A start that would borrow its memory.
    Borrows,
}

/// From here on, this thread and its children get `errno` for `what`. A
/// filter reads a call's words and not what they point at, so `clone3`, whose
/// flags are behind a pointer, is answered as a kernel without it does.
fn refuse(what: Refused, errno: libc::c_int) {
    #[cfg(target_arch = "x86_64")]
    let (fork, vfork) = (libc::SYS_fork, libc::SYS_vfork);
    // arm64 has `clone` alone; no call has this number.
    #[cfg(not(target_arch = "x86_64"))]
    let (fork, vfork) = (0x7fff_ffff, 0x7fff_ffff);
    let (whole, flag, refused_with_it) = match what {
        Refused::Copies => (fork, libc::CLONE_VM, false),
        Refused::Borrows => (vfork, libc::CLONE_VFORK, true),
    };
    let op = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let is = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let has = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    let answer = libc::BPF_RET | libc::BPF_K;
    let (with, without) = if refused_with_it { (0, 2) } else { (2, 0) };
    let rules = [
        op(load, 0, 0, 0),                     // the call's number
        op(is, 5, 0, libc::SYS_clone3 as u32), // to 7
        op(is, 3, 0, whole as u32),            // to 6
        op(is, 0, 4, libc::SYS_clone as u32),  // no other: to 8
        op(load, 0, 0, 16),                    // its first word, the flags
        op(has, with, without, flag as u32),   // to 6 or 8
        op(answer, 0, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
        op(answer, 0, 0, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
        op(answer, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    install(&rules);
}

/// Put a filter on this thread and its children, for good.
fn install(rules: &[libc::sock_filter]) {
    let program = libc::sock_fprog {
        len: rules.len() as u16,
        filter: rules.as_ptr().cast_mut(),
    };
    // SAFETY: a filter for this thread and its children, over live rules.
    let set = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
                0,
                0,
            ) == 0
    };
    assert!(set, "the filter: {}", Error::last_os_error());
}

/// The calls of number `call` that `when` picks get `errno` from here on;
/// `None` is every one. `when` is a word of the call, counted from 0, a test
/// of its low half, and what the test must say.
fn refuse_call(call: libc::c_long, when: Option<(u32, u32, u32, bool)>, errno: libc::c_int) {
    let op = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let is = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let answer = libc::BPF_RET | libc::BPF_K;
    let (word, test, bits, said) = when.unwrap_or((0, libc::BPF_JGE, 0, true));
    let (yes, no) = if said { (0, 1) } else { (1, 0) };
    install(&[
        op(load, 0, 0, 0),         // the call's number
        op(is, 0, 3, call as u32), // another call: to 5
        op(load, 0, 0, 16 + 8 * word),
        op(libc::BPF_JMP | test | libc::BPF_K, yes, no, bits), // to 4 or 5
        op(answer, 0, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
        op(answer, 0, 0, libc::SECCOMP_RET_ALLOW),
    ]);
}

/// The filter does what the rows take from it: a copy is refused.
fn copying_is_refused() {
    // SAFETY: a fork that is refused; were it not, the child ends at once.
    let got = unsafe { libc::fork() };
    if got == 0 {
        // SAFETY: the child's end, with nothing of the parent's run.
        unsafe { libc::_exit(0) };
    }
    let e = Error::last_os_error().raw_os_error();
    assert_eq!((got, e), (-1, Some(libc::ENOMEM)), "a fork is refused");
}

/// `os_spawn`: the program and its words in one list.
fn plain(words: &[&str]) -> i64 {
    let l = crate::list::new_list(16);
    for w in words {
        crate::list::push_str(l, w);
    }
    // SAFETY: a live list of live strs.
    unsafe { __wolf_rt_os_spawn(l as i64) }
}

/// An empty list of words: a word is two numbers wide, and the runtime refuses
/// a list of another width before it starts anything.
fn no_words() -> i64 {
    crate::list::new_list(16) as i64
}

fn ints(xs: &[i64]) -> i64 {
    let l = crate::list::new_list(8);
    for &x in xs {
        crate::list::push_int(l, x);
    }
    l as i64
}

/// `os_spawn_job` with every option, and no words.
fn job(exe: &str, map: &[i64], group: i64, tty: i64, defaults: i64) -> i64 {
    let (ep, el) = (exe.as_ptr() as i64, exe.len() as i64);
    // SAFETY: a live str and two live lists.
    unsafe { __wolf_rt_os_spawn_job(ep, el, no_words(), ints(map), group, tty, defaults) }
}

fn session(exe: &str, map: &[i64], defaults: i64) -> i64 {
    let (ep, el) = (exe.as_ptr() as i64, exe.len() as i64);
    // SAFETY: as [`job`].
    unsafe { __wolf_rt_os_spawn_session(ep, el, no_words(), ints(map), defaults) }
}

/// A terminal that is this process's own: it leads a session, and the first
/// terminal it opens is the session's. The other end stays open to the end
/// of the process: its close hangs up the session's leader, which is this
/// process, and what the row found is then lost.
fn own_terminal() -> i64 {
    // SAFETY: terminal calls on descriptors made here.
    unsafe {
        assert!(libc::setsid() > 0, "a session: {}", Error::last_os_error());
        let host = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        assert!(host >= 0 && libc::grantpt(host) == 0 && libc::unlockpt(host) == 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(host, name.as_mut_ptr(), name.len()), 0);
        let name = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap();
        let near = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .expect("the terminal");
        crate::fs::mint_file(near)
    }
}

/// Every call, with each thing it can ask for, on a host that refuses to copy
/// this process.
#[test]
fn a_start_where_no_process_may_be_copied() {
    alone(
        module_path!(),
        "a_start_where_no_process_may_be_copied",
        || {
            let d = scratch("borrowed");
            let dir = crate::fs::mint_file(std::fs::File::open(&d).unwrap());
            let tty = own_terminal();
            let (r, w) = pipe();
            let user = crate::signal::meaning::USER;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let mut table = ChildTable::new();
            let set: [&[u8]; 1] = [b"WOLF_ROW_A=1"];
            const TRUE: &str = "/bin/true";
            // A group to join, led by a child that waits for its input to end.
            let (held, end) = pipe();
            let leader = spawn_job("/bin/cat", &[0, held], 0, 0);
            assert!(leader >= 0, "a leader, before the filter: {leader}");
            let lead = crate::os::__wolf_rt_os_proc_pid(leader);
            assert!(lead > 0, "its id: {lead}");
            refuse(Refused::Copies, libc::ENOMEM);
            copying_is_refused();
            let mut red = Vec::new();
            let mut row = |name: &str, h: i64| {
                let ended = if h < 0 { h } else { status(h) };
                if ended != 0 {
                    red.push(format!("{name}: {ended}"));
                }
            };
            row("os_spawn, a path", plain(&[TRUE]));
            row("os_spawn, a name", plain(&["true"]));
            row("os_spawn_fds, no map", spawn(TRUE, &[], &[]));
            row("os_spawn_fds, a map", spawn(TRUE, &[], &[0, r, 1, w]));
            row("os_spawn_fds, a name", spawn("true", &[], &[1, w]));
            row("os_spawn_job, a group led", job(TRUE, &[1, w], 0, -1, 0));
            row("os_spawn_job, a group joined", job(TRUE, &[], lead, -1, 0));
            row("os_spawn_job, the terminal", job(TRUE, &[], 0, tty, 0));
            row("os_spawn_job, a default", job(TRUE, &[1, w], -1, -1, user));
            row("os_spawn_session", session(TRUE, &[1, w], user));
            row(
                "os_spawn_env, a change",
                spawn_env(TRUE, &[], &set, 0, -1, &[]),
            );
            row(
                "os_spawn_env, a directory",
                spawn_env(TRUE, &[], &[], 0, dir, &[]),
            );
            row(
                "os_spawn_env, a session",
                spawn_env(TRUE, &[], &[], 2, -1, &[1, w]),
            );
            let sockets = [listener.as_raw_fd()];
            for (name, exe, set) in [
                ("os_spawn_with, listeners", TRUE, &sockets[..]),
                ("os_spawn_with, none", TRUE, &[]),
                ("os_spawn_with, a name", "true", &[]),
            ] {
                let ended = table.spawn_with(exe, &[], set).and_then(|h| table.wait(h));
                if ended != Ok(0) {
                    red.push(format!("{name}: {ended:?}"));
                }
            }
            for h in [end, held] {
                close(h);
            }
            status(leader);
            for h in [r, w, dir, tty] {
                close(h);
            }
            std::fs::remove_dir_all(&d).unwrap();
            assert!(red.is_empty(), "not started: {red:#?}");
        },
    );
}

/// A package client on PAX, as it was met: a process that holds much memory
/// gives a child its input, its input and output, or a job's group, on a host
/// with no room for a second copy of it. Linux copies a page only once it is
/// written, so no memory limit here refuses the fork; [`refuse`] answers it
/// as PAX did, `ENOMEM`. Each start is made before that too, so a red row is
/// the refusal's and not the start's own.
#[test]
fn a_large_process_hands_a_child_its_descriptors_without_a_copy() {
    alone(
        module_path!(),
        "a_large_process_hands_a_child_its_descriptors_without_a_copy",
        || {
            const HELD: usize = 96 << 20;
            let held = std::hint::black_box(vec![0x5a_u8; HELD]);
            let null = crate::fs::mint_file(std::fs::File::open("/dev/null").unwrap());
            // A start, given where its output goes.
            type Start<'a> = &'a dyn Fn(i64) -> i64;
            let said = |start: Start| {
                let (r, w) = pipe();
                let h = start(w);
                let e = crate::fs::__wolf_rt_os_error();
                close(w);
                let got = drain(r);
                close(r);
                let ended = if h < 0 { h } else { status(h) };
                (ended, if h < 0 { e } else { 0 }, got.len())
            };
            let words = ["-c", "echo started"];
            let calls: [(&str, usize, Start); 3] = [
                ("os_spawn_fds, input", 0, &|_| {
                    spawn("/bin/true", &[], &[0, null])
                }),
                ("os_spawn_fds, input and output", 8, &|w| {
                    spawn("/bin/sh", &words, &[0, null, 1, w])
                }),
                ("os_spawn_job, input and a group", 0, &|_| {
                    job("/bin/true", &[0, null], 0, -1, 0)
                }),
            ];
            for (name, wrote, call) in calls {
                assert_eq!(said(call), (0, 0, wrote), "{name}, before the filter");
            }
            refuse(Refused::Copies, libc::ENOMEM);
            copying_is_refused();
            let mut red = Vec::new();
            for (name, wrote, call) in calls {
                let got = said(call);
                if got != (0, 0, wrote) {
                    red.push(format!("{name}: {got:?}"));
                }
            }
            assert!(held.iter().step_by(4096).all(|b| *b == 0x5a), "its memory");
            close(null);
            assert!(red.is_empty(), "(ended, number, bytes): {red:#?}");
        },
    );
}

/// A host that serves this route and little beside it, as PAX does: `clone`
/// with these flags and no other, no `clone3`, no fork, and no shared memory
/// for a child to map. Every start that takes the route works there.
#[test]
fn a_start_on_a_host_that_takes_only_its_calls() {
    alone(
        module_path!(),
        "a_start_on_a_host_that_takes_only_its_calls",
        || {
            let dir = crate::fs::mint_file(std::fs::File::open("/").unwrap());
            let (r, w) = pipe();
            let user = crate::signal::meaning::USER;
            let these = (libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD) as u32;
            let other = Some((0, libc::BPF_JEQ, these, false));
            refuse_call(libc::SYS_clone, other, libc::EINVAL);
            refuse_call(libc::SYS_clone3, None, libc::ENOSYS);
            #[cfg(target_arch = "x86_64")]
            for whole in [libc::SYS_fork, libc::SYS_vfork] {
                refuse_call(whole, None, libc::ENOSYS);
            }
            let shared = Some((3, libc::BPF_JSET, libc::MAP_SHARED as u32, true));
            refuse_call(libc::SYS_mmap, shared, libc::ENOMEM);
            // The filters do what the row takes from them.
            // SAFETY: a mapping that is refused, and a fork that is; were it
            // not, the child ends at once.
            unsafe {
                let (rw, how) = (libc::PROT_READ, libc::MAP_SHARED | libc::MAP_ANONYMOUS);
                let at = libc::mmap(std::ptr::null_mut(), 4096, rw, how, -1, 0);
                assert_eq!(at, libc::MAP_FAILED, "shared memory is refused");
                let got = libc::fork();
                if got == 0 {
                    libc::_exit(0);
                }
                assert_eq!(got, -1, "a fork is refused");
            }
            for (name, h) in [
                ("a map", spawn("/bin/true", &[], &[0, r, 1, w])),
                ("a name", spawn("true", &[], &[1, w])),
                ("a group", job("/bin/true", &[1, w], 0, -1, user)),
                ("a session", session("/bin/true", &[1, w], user)),
                ("a directory", spawn_env("/bin/true", &[], &[], 0, dir, &[])),
            ] {
                let e = crate::fs::__wolf_rt_os_error();
                assert!(h >= 0, "{name}: {h}, the host's number {e}");
                assert_eq!(status(h), 0, "{name}");
            }
            for h in [r, w, dir] {
                close(h);
            }
        },
    );
}

/// A program that cannot be run is the call's answer by this route too, with
/// the host's number, and the child is gone when the call answers: a job
/// start and a bare name take it on every C library.
#[test]
fn a_program_that_cannot_run_is_the_answer_of_this_route() {
    alone(
        module_path!(),
        "a_program_that_cannot_run_is_the_answer_of_this_route",
        || {
            use std::os::unix::fs::PermissionsExt as _;
            let d = scratch("unrun");
            let file = |name: &str, text: &str, mode: u32| {
                let p = d.join(name);
                std::fs::write(&p, text).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
                p.to_str().unwrap().to_string()
            };
            let shut = file("shut", "#!/bin/sh\nexit 0\n", 0o644);
            let lost = file("lost", "#!/nonexistent/interpreter\n", 0o755);
            let plain = file("plain", "exit 0\n", 0o755);
            let through = format!("{shut}/program");
            let huge = "x".repeat(8 << 20);
            let (r, w) = pipe();
            let map = [0, r, 1, w];
            let refused = |what: &str, h: i64, code: i64, errno: libc::c_int| {
                let e = crate::fs::__wolf_rt_os_error();
                assert_eq!((h, e), (-code, i64::from(errno)), "{what}");
                no_child_left();
            };
            let by_job = |exe: &str| job(exe, &map, 0, -1, 0);
            let (none, io) = (proc_code::NOT_FOUND, proc_code::IO);
            refused(
                "missing",
                by_job("/nonexistent/program"),
                none,
                libc::ENOENT,
            );
            refused("its interpreter missing", by_job(&lost), none, libc::ENOENT);
            refused(
                "no execute bit",
                by_job(&shut),
                proc_code::DENIED,
                libc::EACCES,
            );
            refused("no #! line", by_job(&plain), io, libc::ENOEXEC);
            refused("through a file", by_job(&through), io, libc::ENOTDIR);
            refused(
                "a name no directory has",
                by_job("no-such-program-at-all"),
                none,
                libc::ENOENT,
            );
            refused(
                "words too long",
                spawn("cat", &[&huge], &map),
                io,
                libc::E2BIG,
            );
            assert_eq!(status(by_job("/bin/true")), 0, "the next one runs");
            // No room for the program: this host is made to say so.
            refuse_call(libc::SYS_execve, None, libc::ENOMEM);
            refused("no memory", by_job("/bin/true"), io, libc::ENOMEM);
            refused(
                "no memory, a name",
                spawn("true", &[], &map),
                io,
                libc::ENOMEM,
            );
            close(w);
            assert_eq!(drain(r), b"", "nothing ran");
            close(r);
            std::fs::remove_dir_all(&d).unwrap();
        },
    );
}

/// Only the starting thread waits. Another one that maps, writes and unmaps
/// memory all the while disturbs neither a program that starts nor one that
/// cannot, and is not disturbed.
#[test]
fn a_neighbour_changes_the_memory_while_children_borrow_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    let neighbour = std::thread::spawn(|| {
        let mut turns = 0u64;
        while !DONE.load(Ordering::Relaxed) {
            // Past what an allocator keeps, so each is a mapping of its own.
            let mut held = vec![turns as u8; 4 << 20];
            held[turns as usize % (4 << 20)] ^= 0xff;
            let odd = held.iter().filter(|&&b| b != turns as u8).count();
            assert_eq!(odd, 1, "its memory is its own");
            turns += 1;
        }
        turns
    });
    let (r, w) = pipe();
    let words: Vec<i64> = (0..200)
        .map(|_| {
            let none = job("/nonexistent/program", &[1, w], 0, -1, 0);
            assert_eq!(none, -proc_code::NOT_FOUND);
            status(job("/bin/true", &[1, w], 0, -1, 0))
        })
        .collect();
    DONE.store(true, Ordering::Relaxed);
    let turns = neighbour.join().expect("the neighbour");
    close(w);
    assert_eq!(drain(r), b"", "nothing was written");
    close(r);
    assert!(words.iter().all(|&ended| ended == 0), "{words:?}");
    assert!(turns > 0, "the neighbour ran");
}

/// A child the host refuses is the call's answer, with the host's number. It
/// is not started another way: a fork is allowed here, and none is made.
fn a_refused_child(errno: libc::c_int, code: i64) {
    let (r, w) = pipe();
    let live = spawn("/bin/true", &[], &[1, w]);
    assert_eq!(status(live), 0, "before the filter");
    refuse(Refused::Borrows, errno);
    let user = crate::signal::meaning::USER;
    let calls: [(&str, &dyn Fn() -> i64); 5] = [
        ("os_spawn", &|| plain(&["/bin/true"])),
        ("os_spawn_fds", &|| spawn("/bin/true", &[], &[1, w])),
        ("os_spawn_job", &|| job("/bin/true", &[1, w], 0, -1, user)),
        ("os_spawn_session", &|| session("/bin/true", &[1, w], 0)),
        ("os_spawn_env", &|| {
            spawn_env("/bin/true", &[], &[b"A=1"], 0, -1, &[1, w])
        }),
    ];
    let mut red = Vec::new();
    for (name, call) in calls {
        let (copies, h) = forks(call);
        let got = (h, copies, crate::fs::__wolf_rt_os_error());
        if got != (-code, 0, i64::from(errno)) {
            red.push(format!("{name}: {got:?}"));
        }
        if h >= 0 {
            status(h);
        }
    }
    close(r);
    close(w);
    // SAFETY: asks for any child of this process.
    let left = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(left, -1, "no child is left");
    assert!(red.is_empty(), "(answer, forks, number): {red:#?}");
}

#[test]
fn a_child_refused_for_memory_is_the_answer() {
    alone(
        module_path!(),
        "a_child_refused_for_memory_is_the_answer",
        || {
            a_refused_child(libc::ENOMEM, proc_code::IO);
        },
    );
}

#[test]
fn a_child_refused_by_a_rule_is_the_answer() {
    alone(
        module_path!(),
        "a_child_refused_by_a_rule_is_the_answer",
        || {
            a_refused_child(libc::EPERM, proc_code::DENIED);
        },
    );
}

/// This thread's mask as the host holds it. The C library's own call leaves
/// out the signals it keeps for itself.
fn host_mask(set: Option<u64>) -> u64 {
    let mut old = 0u64;
    let new = set.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: two 8-byte sets, or none.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::SIG_SETMASK,
            new,
            &raw mut old,
            8usize,
        )
    };
    assert_eq!(rc, 0);
    old
}

/// The starting thread's mask is what it was, and the child's is the same,
/// the signals the C library keeps for itself included.
#[test]
fn a_start_leaves_the_mask_and_hands_it_on() {
    let was = host_mask(None);
    // USR2, and 33, one of the C library's own on glibc and on musl.
    let mine = was | 1 << (libc::SIGUSR2 - 1) | 1 << 32;
    host_mask(Some(mine));
    let (r, w) = pipe();
    let h = job_of(&["/proc/self/status"], &[0, -1, 1, w]);
    let after = host_mask(Some(was));
    close(w);
    let said = String::from_utf8(drain(r)).unwrap();
    close(r);
    assert_eq!(status(h), 0);
    assert_eq!(after, mine, "this thread's, after the start");
    let theirs = said
        .lines()
        .find_map(|l| l.strip_prefix("SigBlk:\t"))
        .expect("the line");
    assert_eq!(
        u64::from_str_radix(theirs, 16).unwrap(),
        mine,
        "the child's"
    );
}

/// `cat` with `words`, leading a group of its own.
fn job_of(words: &[&str], map: &[i64]) -> i64 {
    let l = crate::list::new_list(16);
    for w in words {
        crate::list::push_str(l, w);
    }
    let exe = "/bin/cat";
    let (ep, el) = (exe.as_ptr() as i64, exe.len() as i64);
    // SAFETY: as [`job`].
    unsafe { __wolf_rt_os_spawn_job(ep, el, l as i64, ints(map), 0, -1, 0) }
}

// ---------------------------------------- the child while it borrows --

/// The process that last ran this process's handler.
static HANDLED: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_who(_: libc::c_int) {
    // SAFETY: a call to the kernel. The C library may keep an id of its own.
    let me = unsafe { libc::syscall(libc::SYS_getpid) };
    HANDLED.store(me as i32, Ordering::SeqCst);
}

fn handle(sig: libc::c_int) {
    // SAFETY: a handler that makes one call and one store.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = note_who as *const () as libc::sighandler_t;
        assert_eq!(libc::sigaction(sig, &act, std::ptr::null_mut()), 0);
    }
}

/// 33, one of the signals the C library keeps for itself and will neither
/// block nor hand out, on glibc and on musl.
const ITS_OWN: libc::c_int = 33;

/// The same handler for [`ITS_OWN`], set by the kernel's own call.
fn handle_its_own() {
    // The handler, its flags, what returns from it, and its mask.
    let act = [note_who as *const () as usize, 0, 0, 0];
    // SAFETY: a record of the kernel's shape; the row sends it to a child only.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_rt_sigaction,
            ITS_OWN,
            act.as_ptr(),
            std::ptr::null::<usize>(),
            8usize,
        )
    };
    assert_eq!(rc, 0, "{}", Error::last_os_error());
}

/// A signal that reaches the child while it still has this process's handlers
/// is answered by none of them: it would run in this process's memory. It
/// does what it does to a program that handles nothing.
#[test]
fn no_handler_of_this_process_runs_in_the_child() {
    alone(
        module_path!(),
        "no_handler_of_this_process_runs_in_the_child",
        || {
            let (r, w) = pipe();
            handle(libc::SIGUSR2);
            handle(libc::SIGURG);
            handle_its_own();
            // Two whose default ends a process, and one whose default is nothing.
            for (sig, want) in [
                (libc::SIGUSR2, 256 + i64::from(libc::SIGUSR2)),
                (libc::SIGURG, 0),
                (ITS_OWN, 256 + i64::from(ITS_OWN)),
            ] {
                steps::SEND.store(sig, Ordering::SeqCst);
                let h = job("/bin/true", &[1, w], 0, -1, 0);
                steps::SEND.store(0, Ordering::SeqCst);
                let ended = ended(h);
                assert_eq!(
                    HANDLED.load(Ordering::SeqCst),
                    0,
                    "signal {sig} was handled"
                );
                assert_eq!(ended, want, "signal {sig}");
                if sig == ITS_OWN {
                    continue;
                }
                // The handler is still this process's own.
                // SAFETY: a signal to this thread.
                unsafe { libc::raise(sig) };
                let me = std::process::id() as i32;
                assert_eq!(HANDLED.swap(0, Ordering::SeqCst), me, "signal {sig} here");
            }
            close(r);
            close(w);
        },
    );
}

/// How `h` ended: its exit code, or 256 and the signal.
fn ended(h: i64) -> i64 {
    let pid = crate::os::__wolf_rt_os_proc_pid(h);
    assert!(pid > 0, "a live handle: {h}, {pid}");
    let mut st = 0;
    // SAFETY: a wait for this process's own child.
    let got = unsafe { libc::waitpid(pid as libc::pid_t, &mut st, 0) };
    assert_eq!(i64::from(got), pid);
    if libc::WIFSIGNALED(st) {
        256 + i64::from(libc::WTERMSIG(st))
    } else {
        i64::from(libc::WEXITSTATUS(st))
    }
}

/// The child's stack is large enough by a wide margin, whatever a start asks,
/// and none is left mapped.
#[test]
fn the_childs_stack_is_wide_enough_and_given_back() {
    alone(
        module_path!(),
        "the_childs_stack_is_wide_enough_and_given_back",
        || {
            let (r, w) = pipe();
            // The longest map, every number of which is asked about for each source.
            let mut map = vec![0, r];
            for target in 40..40 + crate::os::MAX_FD_PAIRS as i64 - 1 {
                map.extend([target, w]);
            }
            let user = crate::signal::meaning::USER;
            let long = "x".repeat(100_000);
            let start = || {
                for h in [
                    job("/bin/true", &map, 0, -1, user),
                    session("/bin/true", &map, user),
                    spawn("/bin/true", &[&long], &map),
                    spawn("true", &[], &map),
                ] {
                    assert_eq!(status(h), 0);
                }
                assert_eq!(
                    spawn("no-such-program-at-all", &[], &map),
                    -proc_code::NOT_FOUND
                );
            };
            start();
            let mappings = || {
                std::fs::read_to_string("/proc/self/maps")
                    .unwrap()
                    .lines()
                    .count()
            };
            let before = mappings();
            for _ in 0..250 {
                start();
            }
            let after = mappings();
            let deepest = steps::DEEPEST.load(Ordering::SeqCst);
            eprintln!("the child's stack: {deepest} of {STACK} bytes at the deepest");
            assert!(deepest > 0 && deepest <= STACK / 4, "{deepest} of {STACK}");
            // The C library's own memory may grow by a few. A stack kept by
            // one start in five would be 250 more.
            assert!(after < before + 100, "mappings: {before}, then {after}");
            close(r);
            close(w);
        },
    );
}

/// A child that runs past its stack is ended by a fault. It writes over
/// nothing, and this process goes on.
#[test]
fn past_its_stack_the_child_meets_a_fault() {
    alone(
        module_path!(),
        "past_its_stack_the_child_meets_a_fault",
        || {
            // Mappings all around where the next one may go.
            let mut around: Vec<Vec<u8>> = (0..64).map(|_| vec![0x5a; 256 * 1024]).collect();
            steps::OVERRUN.store(true, Ordering::SeqCst);
            let h = job("/bin/true", &[], 0, -1, 0);
            steps::OVERRUN.store(false, Ordering::SeqCst);
            assert_eq!(ended(h), 256 + i64::from(libc::SIGSEGV), "a fault");
            assert!(
                around.iter_mut().flatten().all(|b| *b == 0x5a),
                "written over"
            );
            assert_eq!(status(job("/bin/true", &[], 0, -1, 0)), 0, "the next one");
        },
    );
}

/// Ends what this process started, however the row ends. A child left stopped
/// would hold the row's output open, and whoever reads it would wait for ever.
struct EndsItsChildren;

impl Drop for EndsItsChildren {
    fn drop(&mut self) {
        let me = std::process::id().to_string();
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<libc::pid_t>() else {
                continue;
            };
            // The state and the parent follow the name, which is in brackets.
            let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
            let parent = stat.rsplit(") ").next().and_then(|s| s.split(' ').nth(1));
            if parent == Some(me.as_str()) {
                // SAFETY: a signal to this process's own child.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// A child stopped before its program loads holds the thread that started it,
/// and no other; the start completes once the child goes on.
#[test]
fn a_child_stopped_early_holds_only_its_starter() {
    alone(
        module_path!(),
        "a_child_stopped_early_holds_only_its_starter",
        || {
            use std::time::{Duration, Instant};
            let _ends = EndsItsChildren;
            steps::SEND.store(libc::SIGSTOP, Ordering::SeqCst);
            let starter = std::thread::spawn(|| job("/bin/true", &[], 0, -1, 0));
            let end = Instant::now() + Duration::from_secs(20);
            let pid = loop {
                let pid = steps::SENDER.load(Ordering::SeqCst);
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                if pid != 0 && stat.rsplit(") ").next().is_some_and(|s| s.starts_with('T')) {
                    break pid;
                }
                assert!(Instant::now() < end, "the child never stopped");
                std::thread::sleep(Duration::from_millis(1));
            };
            steps::SEND.store(0, Ordering::SeqCst);
            // This thread runs, allocates and takes locks beside the held one.
            let words: Vec<String> = (0..10_000).map(|n| n.to_string()).collect();
            assert_eq!(words.len(), 10_000);
            std::thread::sleep(Duration::from_millis(50));
            assert!(!starter.is_finished(), "the starter is held");
            // SAFETY: a signal to this process's own child.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
            let h = starter.join().expect("the starter");
            assert_eq!(status(h), 0, "its program ran");
        },
    );
}
