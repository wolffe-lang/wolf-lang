//! `os_spawn_fds` with a map (`[os.proc.fds]`): what the child is, and
//! which route made it.
//!
//! A map can be placed in two ways: in a hook between `fork` and `exec`, or
//! as the C library's `posix_spawn` file actions. The child must not be able
//! to tell, so every row but the two of the route holds for both. The route
//! is told apart by a `pthread_atfork` handler, which `fork` runs and
//! `posix_spawn` does not, counted on the thread that spawns, so the other
//! tests of this binary do not disturb it.
//!
//! A row that changes something of the whole process (a disposition, a
//! limit, the directory) runs alone in a child of this binary ([`alone`]).

use crate::os::{
    __wolf_rt_os_spawn_env, __wolf_rt_os_spawn_fds, __wolf_rt_os_spawn_job, proc_code,
};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The forks a mapped spawn of a program named by a path makes here: none on
/// linux with a glibc the direct route was measured on (2.39), one elsewhere.
/// A kernel that refuses the route its calls is not excused: such a host
/// fails the row and is named by it.
fn forks_due() -> usize {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: a static string of the C library's.
        let v = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
        let minor = v
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("2.")?.split('.').next()?.parse::<u32>().ok());
        usize::from(minor.is_some_and(|m| m < 39))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        1
    }
}

thread_local! {
    static FORKS: Cell<usize> = const { Cell::new(0) };
}

extern "C" fn count_fork() {
    FORKS.with(|f| f.set(f.get() + 1));
}

/// The forks this thread made while `f` ran, and `f`'s answer.
pub(crate) fn forks<R>(f: impl FnOnce() -> R) -> (usize, R) {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        // SAFETY: a handler that touches one thread-local cell.
        assert_eq!(
            unsafe { libc::pthread_atfork(Some(count_fork), None, None) },
            0
        );
    });
    let before = FORKS.with(Cell::get);
    let r = f();
    (FORKS.with(Cell::get) - before, r)
}

fn lists(args: &[&str], map: &[i64]) -> (i64, i64) {
    let a = crate::list::new_list(16);
    for x in args {
        crate::list::push_str(a, x);
    }
    let m = crate::list::new_list(8);
    for &x in map {
        crate::list::push_int(m, x);
    }
    (a as i64, m as i64)
}

/// The call as a program makes it: a handle, or a negated code.
pub(crate) fn spawn(exe: &str, args: &[&str], map: &[i64]) -> i64 {
    let (a, m) = lists(args, map);
    // SAFETY: a live str and two live lists.
    unsafe { __wolf_rt_os_spawn_fds(exe.as_ptr() as i64, exe.len() as i64, a, m) }
}

pub(crate) fn spawn_job(exe: &str, map: &[i64], group: i64, defaults: i64) -> i64 {
    let (a, m) = lists(&[], map);
    // SAFETY: as [`spawn`].
    unsafe {
        __wolf_rt_os_spawn_job(
            exe.as_ptr() as i64,
            exe.len() as i64,
            a,
            m,
            group,
            -1,
            defaults,
        )
    }
}

/// `os_spawn_env` with changes to the environment, `how` and a directory.
pub(crate) fn spawn_env(
    exe: &str,
    args: &[&str],
    env: &[&[u8]],
    how: i64,
    dir: i64,
    map: &[i64],
) -> i64 {
    let (a, m) = lists(args, map);
    let e = crate::list::new_list(8);
    for entry in env {
        crate::list::push_int(e, crate::list::from_bytes(entry) as i64);
    }
    // SAFETY: as [`spawn`], and a live list of live byte lists.
    unsafe {
        __wolf_rt_os_spawn_env(
            exe.as_ptr() as i64,
            exe.len() as i64,
            a,
            e as i64,
            how,
            dir,
            m,
            -1,
            -1,
            0,
        )
    }
}

pub(crate) fn status(h: i64) -> i64 {
    let mut out = [0i64; 1];
    // SAFETY: an 8-byte slot.
    let rc = unsafe { crate::os::__wolf_rt_os_wait_status(h, out.as_mut_ptr() as i64) };
    assert_eq!(rc, proc_code::OK, "a live handle: {h}");
    out[0]
}

pub(crate) fn pipe() -> (i64, i64) {
    let mut out = [0i64; 2];
    // SAFETY: a 16-byte slot.
    assert_eq!(
        unsafe { crate::os::__wolf_rt_os_pipe(out.as_mut_ptr() as i64) },
        0
    );
    (out[0], out[1])
}

pub(crate) fn close(h: i64) {
    assert_eq!(crate::fs::__wolf_rt_fs_close(h), 0);
}

fn put(w: i64, bytes: &[u8]) {
    use std::io::Write as _;
    crate::fs::with_handle(w, |f| (&*f).write_all(bytes).expect("a write")).expect("live");
}

pub(crate) fn drain(r: i64) -> Vec<u8> {
    use std::io::Read as _;
    let mut f = crate::fs::dup_of(r).expect("live");
    let mut got = Vec::new();
    f.read_to_end(&mut got).expect("a read");
    got
}

/// What `exe` writes to its standard output, mapped beside `rest`; it must
/// end with 0.
fn output(exe: &str, args: &[&str], rest: &[i64]) -> Vec<u8> {
    let (r, w) = pipe();
    let mut map = rest.to_vec();
    map.extend([1, w]);
    let h = spawn(exe, args, &map);
    assert!(h >= 0, "{exe} {args:?}: {h}");
    close(w);
    let got = drain(r);
    close(r);
    assert_eq!(status(h), 0, "{exe} {args:?}");
    got
}

pub(crate) fn scratch(row: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("wolf-rt-mapped-{}-{row}-{n}", std::process::id()));
    std::fs::create_dir_all(&d).expect("a directory");
    d
}

/// Run `row` alone in a child of this test binary, where it may change what
/// belongs to the whole process.
pub(crate) fn alone(module: &str, row: &str, f: impl FnOnce()) {
    const NAME: &str = "WOLF_MAPPED_SPAWN_ALONE";
    if std::env::var(NAME).as_deref() == Ok(row) {
        return f();
    }
    let out = std::process::Command::new(std::env::current_exe().expect("this binary"))
        .args([
            &format!("{}::{row}", module.split_once("::").expect("a module").1),
            "--exact",
            "--include-ignored",
            "--test-threads=1",
        ])
        .env(NAME, row)
        .output()
        .expect("the child runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{row}: {}\n{said}{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// macOS has no call that makes a pipe or a socket already close-on-exec, so
/// a child started while another test makes one holds it too, and the hundreds
/// these rows start would keep that test's port open or its pipe unended. So
/// there the rows run in one child of this binary, among themselves.
#[cfg(target_os = "macos")]
#[test]
fn the_rows_of_a_mapped_spawn() {
    let out = std::process::Command::new(std::env::current_exe().expect("this binary"))
        .args(["mapped_spawn_rows::", "--ignored"])
        .output()
        .expect("the child runs");
    let said = String::from_utf8_lossy(&out.stdout);
    let ran = said.matches(" ... ok\n").count();
    assert!(
        out.status.success() && ran == 11,
        "{ran} passed; {}\n{said}{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

// ------------------------------------------------------------ the route --

/// The point of the direct route: a mapped spawn of a program named by a
/// path makes no copy of this process, whatever its map asks.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_mapped_spawn_of_a_path_makes_no_fork() {
    let want = forks_due();
    let (r, w) = pipe();
    let maps: [&[i64]; 6] = [
        &[1, w],
        &[0, 0, 1, w, 2, w],
        &[0, r, 1, w],
        &[0, -1, 1, w],
        &[1, w, 7, r, 9, -1],
        &[1, 2, 2, 1],
    ];
    let got: Vec<usize> = maps
        .iter()
        .map(|map| {
            let (n, h) = forks(|| spawn("/bin/sh", &["-c", ":"], map));
            assert!(h >= 0, "{map:?}: {h}");
            assert_eq!(status(h), 0, "{map:?}");
            n
        })
        .collect();
    assert_eq!(got, [want; 6], "forks, by map");
    let (n, h) = forks(|| spawn("/nonexistent/program", &[], &[1, w]));
    assert_eq!((n, h), (want, -proc_code::NOT_FOUND), "a failed one");
    close(r);
    close(w);
}

/// What file actions do not say keeps the hook, and the choice is made
/// before the launch: one fork each, never two starts.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_spawn_file_actions_cannot_say_still_forks() {
    let (r, w) = pipe();
    let (n, h) = forks(|| spawn("true", &[], &[1, w]));
    assert_eq!((n, status(h)), (1, 0), "a name searched along PATH");
    let (n, h) = forks(|| spawn_job("/bin/sh", &[0, -1, 1, w], 0, 0));
    assert_eq!(n, 1, "a group");
    status(h);
    let user = crate::signal::meaning::USER;
    let (n, h) = forks(|| spawn_job("/bin/sh", &[0, -1, 1, w], -1, user));
    assert_eq!(n, 1, "a disposition put back");
    status(h);
    close(r);
    close(w);
}

/// A child's own environment is said by the launch, so it costs no fork; a
/// directory held for it is not, so it keeps the hook.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn an_environment_is_direct_and_a_held_directory_forks() {
    let d = scratch("held");
    let dir = crate::fs::mint_file(std::fs::File::open(&d).unwrap());
    let run = |env: &[&[u8]], how, dir, line: &str| {
        let (r, w) = pipe();
        let (n, h) = forks(|| spawn_env("/bin/sh", &["-c", line], env, how, dir, &[1, w]));
        assert!(h >= 0, "{line}: {h}");
        close(w);
        let got = String::from_utf8(drain(r)).unwrap();
        close(r);
        assert_eq!(status(h), 0, "{line}");
        (n, got)
    };
    let show = "echo \"${WOLF_ROW_A-unset} ${HOME-unset}\"";
    let home = std::env::var("HOME").unwrap_or("unset".into());
    let set: [&[u8]; 1] = [b"WOLF_ROW_A=1"];
    let n = forks_due();
    assert_eq!(
        run(&set, 0, -1, show),
        (n, format!("1 {home}\n")),
        "a change"
    );
    assert_eq!(run(&[b"HOME"], 0, -1, show), (n, "unset unset\n".into()));
    assert_eq!(run(&set, 1, -1, show), (n, "1 unset\n".into()), "from none");
    let (r, w) = pipe();
    let (forked, h) = forks(|| spawn_env("/bin/sh", &["-c", ":"], &set, 0, -1, &[]));
    assert_eq!((forked, status(h)), (n, 0), "no map");
    close(r);
    close(w);
    let at = std::fs::canonicalize(&d).unwrap();
    let want = (1, format!("{}\n", at.display()));
    assert_eq!(run(&[], 0, dir, "/bin/pwd -P"), want, "a held directory");
    let (n, _) = run(&[], 2, -1, ":");
    assert_eq!(n, 1, "a session");
    close(dir);
    std::fs::remove_dir_all(&d).unwrap();
}

/// Where the kernel refuses `clone3`, glibc's `posix_spawn` starts a child
/// with 32 and 33 ignored (wolf-lang#849). A mapped spawn never did, so on
/// such a host it keeps the fork, and its child ignores neither.
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_kernel_without_clone3_keeps_the_fork() {
    alone(
        module_path!(),
        "a_kernel_without_clone3_keeps_the_fork",
        || {
            let step = |code, jt, k| libc::sock_filter { code, jt, jf: 0, k };
            // The call's number; `clone3` is 435 on every architecture.
            let rules = [
                step((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0),
                libc::sock_filter {
                    jf: 1,
                    ..step((libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16, 0, 435)
                },
                step(
                    (libc::BPF_RET | libc::BPF_K) as u16,
                    0,
                    libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
                ),
                step(
                    (libc::BPF_RET | libc::BPF_K) as u16,
                    0,
                    libc::SECCOMP_RET_ALLOW,
                ),
            ];
            let program = libc::sock_fprog {
                len: rules.len() as u16,
                filter: rules.as_ptr().cast_mut(),
            };
            // SAFETY: a filter for this thread and its children, in a process of
            // this row's own.
            unsafe {
                assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
                assert_eq!(
                    libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &raw const program,
                        0,
                        0
                    ),
                    0,
                    "{}",
                    std::io::Error::last_os_error()
                );
                let got = libc::syscall(435, 0, 0);
                let e = std::io::Error::last_os_error().raw_os_error();
                assert_eq!((got, e), (-1, Some(libc::ENOSYS)), "clone3 is refused");
            }
            let own = set_in(
                &std::fs::read_to_string("/proc/self/status").unwrap(),
                "SigIgn",
            );
            let (n, ignored) = forks(|| child_set("SigIgn"));
            assert_eq!(n, 1, "the fork");
            assert_eq!(ignored, own, "and nothing ignored that was not");
        },
    );
}

// ----------------------------------------------- the program it becomes --

/// The words arrive as they were given: `argv[0]` is the name as written,
/// and an empty word, a space, a newline and a letter past ASCII are kept.
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_argument_words_are_kept() {
    let got = output(
        "/bin/sh",
        &[
            "-c",
            "cat /proc/$$/cmdline; :",
            "zero",
            "",
            "a b",
            "\n",
            "\u{e9}",
        ],
        &[],
    );
    let want = "/bin/sh\0-c\0cat /proc/$$/cmdline; :\0zero\0\0a b\0\n\0\u{e9}\0";
    assert_eq!(String::from_utf8_lossy(&got), want);
}

/// The child's environment is this process's at the launch: an empty value
/// is not an absent one, bytes that are not UTF-8 pass, a removed name is
/// gone, and a change is seen by the next launch.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_environment_is_this_moments() {
    use std::os::unix::ffi::OsStrExt as _;
    alone(module_path!(), "the_environment_is_this_moments", || {
        let raw = std::ffi::OsStr::from_bytes(b"\xff\xfe=\xc3");
        let long = "x".repeat(4096);
        // SAFETY: this process runs this row alone.
        unsafe {
            std::env::set_var("WOLF_ROW_EMPTY", "");
            std::env::set_var("WOLF_ROW_RAW", raw);
            std::env::set_var("WOLF_ROW_LONG", &long);
            std::env::set_var("WOLF_ROW_GONE", "1");
            std::env::remove_var("WOLF_ROW_GONE");
        }
        let env = || -> Vec<Vec<u8>> {
            output("/usr/bin/env", &["-0"], &[])
                .split(|&b| b == 0)
                .map(<[u8]>::to_vec)
                .collect()
        };
        let got = env();
        let has = |l: &[u8]| got.iter().any(|g| g == l);
        assert!(has(b"WOLF_ROW_EMPTY="), "an empty value");
        assert!(has(b"WOLF_ROW_RAW=\xff\xfe=\xc3"), "raw bytes");
        assert!(
            has(format!("WOLF_ROW_LONG={long}").as_bytes()),
            "a long one"
        );
        assert!(!got.iter().any(|g| g.starts_with(b"WOLF_ROW_GONE")));
        // No name lost and none added (macOS itself takes the loader's
        // `DYLD_` names from the programs it ships).
        let ours = |k: &[u8]| !k.is_empty() && !k.starts_with(b"DYLD_");
        let names = std::env::vars_os()
            .filter(|(k, _)| ours(k.as_bytes()))
            .count();
        assert_eq!(got.iter().filter(|g| ours(g)).count(), names);
        // SAFETY: as above.
        unsafe { std::env::set_var("WOLF_ROW_EMPTY", "now") };
        assert!(env().iter().any(|g| g == b"WOLF_ROW_EMPTY=now"));
    });
}

/// A relative path is read from the directory of this moment, and the child
/// starts there.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_relative_path_is_read_where_this_process_stands() {
    alone(
        module_path!(),
        "a_relative_path_is_read_where_this_process_stands",
        || {
            use std::os::unix::fs::PermissionsExt as _;
            let d = scratch("cwd");
            std::fs::write(d.join("here"), "#!/bin/sh\n/bin/pwd -P\n").unwrap();
            std::fs::set_permissions(d.join("here"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            std::env::set_current_dir(&d).unwrap();
            let got = output("./here", &[], &[]);
            let want = std::fs::canonicalize(&d).unwrap();
            assert_eq!(
                Path::new(String::from_utf8_lossy(&got).trim_end()),
                want.as_path()
            );
            std::env::set_current_dir("/").unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        },
    );
}

// ------------------------------------------------------ its descriptors --

/// The descriptors of a child started with `map`, by number, each with what
/// `/proc` says it is. The child is a shell that stops itself and is looked
/// at from here: one that listed its own would have to redirect the list, and
/// a shell may move its descriptors about to do that (dash keeps its 1 at 10
/// meanwhile).
#[cfg(target_os = "linux")]
fn table(map: &[i64]) -> std::collections::BTreeMap<i64, String> {
    let h = spawn("/bin/sh", &["-c", "kill -STOP $$"], map);
    assert!(h >= 0, "{map:?}: {h}");
    let pid = crate::os::__wolf_rt_os_proc_pid(h);
    // SAFETY: a wait for this one child's stop, or its end, that takes
    // neither from the table.
    let code = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let how = libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT;
        while libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, how) != 0 {
            let e = std::io::Error::last_os_error();
            assert_eq!(e.raw_os_error(), Some(libc::EINTR), "{map:?}: {e}");
        }
        info.si_code
    };
    assert_eq!(code, libc::CLD_STOPPED, "{map:?}: the shell stopped itself");
    let held = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("the child's descriptors")
        .map(|e| {
            let e = e.expect("an entry");
            let n = e.file_name().to_string_lossy().parse().expect("a number");
            let to = std::fs::read_link(e.path()).expect("a link");
            (n, to.to_string_lossy().into_owned())
        })
        .collect();
    assert_eq!(crate::os::__wolf_rt_os_kill(h), proc_code::OK);
    assert_eq!(status(h), -i64::from(libc::SIGKILL), "{map:?}");
    held
}

/// What `/proc` calls the file behind a handle of this process.
#[cfg(target_os = "linux")]
fn link(h: i64) -> String {
    use std::os::fd::AsRawFd as _;
    crate::fs::with_handle(h, |f| {
        std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd()))
            .expect("a link")
            .to_string_lossy()
            .into_owned()
    })
    .expect("live")
}

/// The whole table of the child, for each shape of map: what the map places,
/// the null device on 0 where the map leaves it out, 1 and 2 passed on, and
/// nothing else. Alone, where 0, 1 and 2 are three different files, so a
/// swap of two of them shows.
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_child_holds_its_map_and_nothing_else() {
    alone(
        module_path!(),
        "the_child_holds_its_map_and_nothing_else",
        every_shape_of_map,
    );
}

#[cfg(target_os = "linux")]
fn every_shape_of_map() {
    // A descriptor that every child inherits, on a number a map below names:
    // another test's can be there when the whole suite runs. The map's own
    // file must take its place.
    // SAFETY: a free number of this process, which runs this row alone.
    unsafe {
        if libc::fcntl(7, libc::F_GETFD) < 0 {
            assert_eq!(libc::dup2(2, 7), 7);
        }
    }
    let (r, w) = pipe();
    let (r2, w2) = pipe();
    let (lr, lw) = (link(r), link(w));
    // The harness starts this process on the null device, which is also what
    // a map that leaves 0 out puts there: a pipe on 0 tells the two apart.
    crate::fs::with_handle(r2, |f| {
        use std::os::fd::AsRawFd as _;
        // SAFETY: 0 replaced in a process of this row's own.
        assert_eq!(unsafe { libc::dup2(f.as_raw_fd(), 0) }, 0);
    })
    .expect("live");
    let (l0, l1, l2) = (link(0), link(1), link(2));
    assert!(l0 != l1 && l1 != l2 && l0 != l2, "{l0} {l1} {l2}");
    let null = "/dev/null".to_string();
    // What every child of this process is handed, whoever starts it.
    let control = std::process::Command::new("/bin/sh")
        .args(["-c", "ls /proc/$$/fd; :"])
        .output()
        .expect("sh runs");
    let given: Vec<i64> = String::from_utf8_lossy(&control.stdout)
        .lines()
        .filter_map(|l| l.parse().ok())
        .filter(|&n| n > 2)
        .collect();
    /// What it shows, the map, and the numbers the child holds.
    type Row<'a> = (&'static str, Vec<i64>, Vec<(i64, &'a String)>);
    let rows: [Row<'_>; 10] = [
        ("one", vec![1, w], vec![(0, &null), (1, &lw), (2, &l2)]),
        (
            "three",
            vec![0, r, 1, w, 2, w],
            vec![(0, &lr), (1, &lw), (2, &lw)],
        ),
        (
            "passed on",
            vec![0, 0, 1, 1, 2, 2],
            vec![(0, &l0), (1, &l1), (2, &l2)],
        ),
        ("0 closed", vec![0, -1], vec![(1, &l1), (2, &l2)]),
        ("all closed", vec![0, -1, 1, -1, 2, -1], vec![]),
        (
            "0 and 1 swapped",
            vec![0, 1, 1, 0],
            vec![(0, &l1), (1, &l0), (2, &l2)],
        ),
        (
            "1 and 2 swapped",
            vec![1, 2, 2, 1],
            vec![(0, &null), (1, &l2), (2, &l1)],
        ),
        (
            "one source thrice",
            vec![5, w, 6, w, 7, w],
            vec![(0, &null), (1, &l1), (2, &l2), (5, &lw), (6, &lw), (7, &lw)],
        ),
        (
            "a high one",
            vec![255, r],
            vec![(0, &null), (1, &l1), (2, &l2), (255, &lr)],
        ),
        (
            "closing what is not open",
            vec![200, -1, 201, -1, 8, r],
            vec![(0, &null), (1, &l1), (2, &l2), (8, &lr)],
        ),
    ];
    assert!(given.contains(&7), "the stray descriptor: {given:?}");
    let mut wrong = Vec::new();
    for (what, map, want) in rows {
        let mut got = table(&map);
        // A number the map names is the map's, inherited or not.
        let named: Vec<i64> = map.iter().copied().step_by(2).collect();
        got.retain(|n, _| named.contains(n) || !given.contains(n));
        let want: std::collections::BTreeMap<i64, String> =
            want.into_iter().map(|(n, l)| (n, l.clone())).collect();
        if got != want {
            wrong.push(format!(
                "{what} {map:?}\n    holds {got:?}\n    due   {want:?}"
            ));
        }
    }
    for h in [r, w, r2, w2] {
        close(h);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every source is read before any target is written, also when the number
/// the runtime holds a source under is itself a target. The held copies take
/// sixty free numbers in a row, and the targets are the same sixty: once in
/// the same order, so that each copy is on its own target, and once in the
/// other, so that a write lands on a copy still to be read. Alone, for
/// another test's descriptors would move the copies.
#[cfg(target_os = "linux")]
#[test]
fn a_source_held_on_a_targets_number_is_not_overwritten() {
    alone(
        module_path!(),
        "a_source_held_on_a_targets_number_is_not_overwritten",
        || {
            let ends: Vec<(i64, i64)> = (0..4).map(|_| pipe()).collect();
            let links: Vec<String> = ends.iter().flat_map(|&(r, w)| [link(r), link(w)]).collect();
            let sources: Vec<i64> = ends.iter().flat_map(|&(r, w)| [r, w]).collect();
            let low = {
                use std::os::fd::AsRawFd as _;
                i64::from(crate::fs::dup_of(sources[0]).unwrap().as_raw_fd())
            };
            for turned in [false, true] {
                let target = |i: usize| low + if turned { 59 - i } else { i } as i64;
                let source = |i: usize| (i * 5 + 3) % sources.len();
                let map: Vec<i64> = (0..60)
                    .flat_map(|i| [target(i), sources[source(i)]])
                    .collect();
                let got = table(&map);
                let wrong: Vec<i64> = (0..60)
                    .filter(|&i| got.get(&target(i)) != Some(&links[source(i)]))
                    .map(target)
                    .collect();
                assert!(wrong.is_empty(), "turned {turned}: targets {wrong:?}");
            }
            for h in sources {
                close(h);
            }
        },
    );
}

/// Bytes go where the map says: 0 is read to its end, 1 and 2 share one
/// pipe, and an extra descriptor is read by its number.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn bytes_follow_the_map() {
    let (r0, w0) = pipe();
    put(w0, b"in ");
    close(w0);
    let (r5, w5) = pipe();
    put(w5, b"five ");
    close(w5);
    let (r, w) = pipe();
    let h = spawn(
        "/bin/sh",
        &["-c", "cat; cat <&5; echo err >&2"],
        &[0, r0, 1, w, 2, w, 5, r5],
    );
    assert!(h >= 0);
    close(w);
    assert_eq!(String::from_utf8_lossy(&drain(r)), "in five err\n");
    assert_eq!(status(h), 0);
    for h in [r0, r5, r] {
        close(h);
    }
    assert_eq!(output("/bin/cat", &[], &[]), b"", "0 left out is the end");
}

/// A target past this process's descriptor limit is `io`, with `dup2`'s
/// number for it, and no child is left; the last number under the limit is
/// served (wolf-lang#1566).
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_target_past_the_limit_is_io() {
    alone(module_path!(), "a_target_past_the_limit_is_io", || {
        // SAFETY: this process's own limit, in a process of this row's own.
        unsafe {
            let mut l: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut l), 0);
            l.rlim_cur = 100;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &l), 0);
        }
        assert_eq!(spawn("/bin/sh", &["-c", ":"], &[150, 0]), -proc_code::IO);
        assert_eq!(crate::fs::__wolf_rt_os_error(), i64::from(libc::EBADF));
        no_child_left();
        for last in [50, 99] {
            let h = spawn("/bin/sh", &["-c", ":"], &[last, 0]);
            assert!(h >= 0, "{last}: {h}");
            assert_eq!(status(h), 0, "{last}, under the limit");
        }
    });
}

/// Many tasks spawn at once while others open and close handles: no child
/// is given another's pipe.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn spawns_side_by_side_keep_their_own_descriptors() {
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let (r, w) = pipe();
                    close(r);
                    close(w);
                }
            });
        }
        let spawners: Vec<_> = (0..4)
            .map(|t| {
                s.spawn(move || {
                    for i in 0..25 {
                        let word = format!("{t}-{i}");
                        let got = output("/bin/sh", &["-c", "echo \"$1\"", "sh", &word], &[0, 0]);
                        assert_eq!(String::from_utf8_lossy(&got).trim_end(), word);
                    }
                })
            })
            .collect();
        let ended: Vec<_> = spawners.into_iter().map(|t| t.join()).collect();
        stop.store(true, Ordering::Relaxed);
        assert!(ended.iter().all(Result::is_ok), "a spawner failed");
    });
}

// ----------------------------------------------------------- its signals --

/// A signal set of the child, as `/proc` prints it.
#[cfg(target_os = "linux")]
fn child_set(name: &str) -> u64 {
    set_in(
        &String::from_utf8(output("/bin/cat", &["/proc/self/status"], &[])).unwrap(),
        name,
    )
}

#[cfg(target_os = "linux")]
fn set_in(status: &str, name: &str) -> u64 {
    let l = status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(":\t"))
        .expect("the line");
    u64::from_str_radix(l, 16).expect("hexadecimal")
}

#[cfg(target_os = "linux")]
fn bit(sig: libc::c_int) -> u64 {
    1 << (sig - 1)
}

/// The child starts with the mask of the thread that spawned it.
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_signal_mask_is_the_spawning_threads() {
    // SAFETY: this thread's own mask, changed and put back.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR2);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        let blocked = child_set("SigBlk");
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        let after = child_set("SigBlk");
        assert_eq!(blocked & bit(libc::SIGUSR2), bit(libc::SIGUSR2), "blocked");
        assert_eq!(after & bit(libc::SIGUSR2), 0, "not blocked");
    }
}

/// An ignored SIGPIPE stays ignored, one that is not is the default, a
/// signal this process catches is the default, and none is ignored that this
/// process does not ignore: the C library's own 32 and 33 included
/// (wolf-lang#849).
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_child_ignores_what_this_process_ignores() {
    alone(
        module_path!(),
        "the_child_ignores_what_this_process_ignores",
        || {
            use crate::signal::{Disp, listen, meaning, set_disposition};
            let own = || {
                set_in(
                    &std::fs::read_to_string("/proc/self/status").unwrap(),
                    "SigIgn",
                )
            };
            assert_eq!(set_disposition(meaning::BROKEN_PIPE, Disp::Default), 0);
            assert_eq!(listen(meaning::USER), 0);
            assert_eq!(child_set("SigIgn"), own(), "SIGPIPE at its default");
            assert_eq!(own() & bit(libc::SIGPIPE), 0);
            assert_eq!(set_disposition(meaning::BROKEN_PIPE, Disp::Ignore), 0);
            assert_eq!(own() & bit(libc::SIGPIPE), bit(libc::SIGPIPE));
            assert_eq!(child_set("SigIgn"), own(), "SIGPIPE ignored");
            assert_eq!(child_set("SigCgt"), 0, "nothing is caught after an exec");
        },
    );
}

/// A fault signal this process ignores is held by the stack guard's
/// handler, which an exec resets, so the child is made to ignore it: a step
/// between the fork and the exec, and so the hook's route.
#[cfg(target_os = "linux")]
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn an_ignored_fault_signal_is_ignored_in_the_child() {
    alone(
        module_path!(),
        "an_ignored_fault_signal_is_ignored_in_the_child",
        || {
            use crate::signal::{Disp, meaning, set_disposition_one};
            assert_eq!(set_disposition_one(meaning::SEGMENT_FAULT, Disp::Ignore), 0);
            let (n, ignored) = forks(|| child_set("SigIgn"));
            assert_eq!(ignored & bit(libc::SIGSEGV), bit(libc::SIGSEGV));
            assert_eq!(n, 1, "by the hook");
        },
    );
}

// ----------------------------------------------- its errors, its handle --

/// This process has no child, ended or not.
pub(crate) fn no_child_left() {
    // SAFETY: a wait that never parks, in a process of the row's own.
    let r = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(r, -1, "no child is left");
}

/// A failed exec is the call's own answer, with the host's number: no
/// handle, no child that exits 127, and no shell run in its place.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_failed_exec_is_the_calls_answer() {
    alone(module_path!(), "a_failed_exec_is_the_calls_answer", || {
        use std::os::unix::fs::PermissionsExt as _;
        let d = scratch("exec");
        let file = |name: &str, text: &str, mode: u32| {
            let p = d.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p.to_str().unwrap().to_string()
        };
        let marker = d.join("ran");
        let plain = file(
            "plain",
            &format!("echo ran > {}\n", marker.display()),
            0o755,
        );
        let shut = file("shut", "#!/bin/sh\nexit 0\n", 0o644);
        let through = format!("{shut}/program");
        let lost = file("lost", "#!/nonexistent/interpreter\n", 0o755);
        let huge = "x".repeat(8 << 20);
        let rows: [(&str, &str, &[&str], i64, i32); 6] = [
            (
                "missing",
                "/nonexistent/program",
                &[],
                proc_code::NOT_FOUND,
                libc::ENOENT,
            ),
            (
                "its interpreter missing",
                &lost,
                &[],
                proc_code::NOT_FOUND,
                libc::ENOENT,
            ),
            (
                "no execute bit",
                &shut,
                &[],
                proc_code::DENIED,
                libc::EACCES,
            ),
            ("no #! line", &plain, &[], proc_code::IO, libc::ENOEXEC),
            (
                "words too long",
                "/bin/sh",
                &["-c", ":", &huge],
                proc_code::IO,
                libc::E2BIG,
            ),
            (
                "through a file",
                &through,
                &[],
                proc_code::IO,
                libc::ENOTDIR,
            ),
        ];
        let (r, w) = pipe();
        for (what, exe, args, code, errno) in rows {
            let h = spawn(exe, args, &[0, r, 1, w]);
            assert_eq!(h, -code, "{what}");
            assert_eq!(
                crate::fs::__wolf_rt_os_error(),
                i64::from(errno),
                "{what}: the host's number"
            );
            no_child_left();
        }
        close(w);
        assert_eq!(drain(r), b"", "nothing ran");
        assert!(!marker.exists(), "no shell ran the file");
        close(r);
        std::fs::remove_dir_all(&d).unwrap();
    });
}

/// A start that fails is told as one whatever numbers the map names, sixty
/// from 3 up, and nothing is written to any of them (wolf-lang#1566).
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn a_failed_start_is_told_whatever_the_map_names() {
    let (r, w) = pipe();
    let mut map: Vec<i64> = (3..63).flat_map(|t| [t, w]).collect();
    let (n, h) = forks(|| spawn("/nonexistent/program", &[], &map));
    assert_eq!((n, h), (forks_due(), -proc_code::NOT_FOUND));
    for source in map.iter_mut().skip(1).step_by(2) {
        *source = -1;
    }
    let h = spawn("/nonexistent/program", &[], &map);
    assert_eq!(h, -proc_code::NOT_FOUND, "each closed");
    close(w);
    assert_eq!(drain(r), b"", "nothing was written");
    close(r);
}

/// The handle is a child's like any other: its id, its exit code, its death
/// by a signal, its end by `os_kill`, one wait and no second, and a stop and
/// an end told by a poll.
#[cfg_attr(
    target_os = "macos",
    ignore = "run together, in a process of their own"
)]
#[test]
fn the_handle_serves_every_call() {
    use crate::os::{__wolf_rt_os_kill, __wolf_rt_os_proc_pid, __wolf_rt_os_wait_status};
    let (r, w) = pipe();
    let h = spawn("/bin/sh", &["-c", "echo $$; exit 7"], &[1, w]);
    let pid = __wolf_rt_os_proc_pid(h);
    close(w);
    assert_eq!(
        String::from_utf8_lossy(&drain(r)).trim_end(),
        pid.to_string()
    );
    close(r);
    assert_eq!(status(h), 7);
    let mut out = [0i64; 1];
    // SAFETY: an 8-byte slot.
    let again = unsafe { __wolf_rt_os_wait_status(h, out.as_mut_ptr() as i64) };
    assert_eq!(again, proc_code::IO, "one wait");
    let h = spawn("/bin/sh", &["-c", "kill -TERM $$"], &[0, -1]);
    assert_eq!(status(h), -i64::from(libc::SIGTERM));
    let h = spawn("/bin/sleep", &["30"], &[0, -1]);
    assert_eq!(__wolf_rt_os_kill(h), proc_code::OK);
    assert_eq!(status(h), -i64::from(libc::SIGKILL));

    let mut t = crate::os::ChildTable::new();
    let h = t
        .spawn_fds("/bin/sh", &["-c", "kill -STOP $$; exit 3"], &[(0, None)])
        .expect("a child");
    let pid = t.pid(h).expect("its id") as libc::pid_t;
    let mut said = Vec::new();
    let t0 = std::time::Instant::now();
    while said.len() < 2 && t0.elapsed() < std::time::Duration::from_secs(20) {
        match t.poll(false).expect("a poll") {
            (-1, live) => {
                assert_eq!(live, 1);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            (which, st) => {
                assert_eq!(which, h);
                said.push(st);
                // SAFETY: a signal to the child this table holds.
                unsafe { libc::kill(pid, libc::SIGCONT) };
            }
        }
    }
    assert_eq!(said, [crate::os::STOPPED + i64::from(libc::SIGSTOP), 3]);
}
