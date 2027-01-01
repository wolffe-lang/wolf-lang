//! The `73ea338` native os/env runtime — argv, environment, cwd, exit.
//!
//! Semantics are `ubcheck.rs`'s `os_builtin`, entry for entry, with
//! the one DOCUMENTED lane asymmetry: the checked machine's `env_set`
//! writes a machine-local overlay (it runs inside a threaded test
//! host where `setenv` is unsound), while this runtime writes the
//! compiled program's own real environment — the program owns its
//! process. Everything else mirrors: `env_vars` is sorted `K=V` with
//! non-UTF-8 entries skipped, `env_get` rows are `missing`/`utf8`,
//! `env_set` rejects `=`/NUL/empty names as `invalid`, argv drops the
//! program name in `env_args`; `env_arg0` and `env_args_bytes` retain it.
//!
//! The process trio (`os_spawn`/`os_wait`/`os_kill`) crossed at `3f4a007`
//! (c26's last crossing, wolf-lang#118): a [`ChildTable`] over
//! `std::process` — dense i64 handles into an id-keyed store (the
//! NetTable shape), never raw pids, so a forged handle can never
//! alias a foreign OS process. Argv is array-only, straight from the
//! `List[str]` header (no shell-string spawn exists anywhere, by
//! construction). Child stdio (`21b129e`, wolf-lang#129/F-0065): stdout
//! and stderr INHERIT the parent's — the child writes through, so a
//! parent whose stdout is captured (conform-run's pipe, a test rig)
//! sees the child's output in its own stream; stdin stays null-wired
//! (a child never consumes the parent's input; it reads immediate
//! EOF). Capture-to-string handles remain the named upstream ask on
//! #129 — no capture surface is declared (`73ea338`/`3f4a007`), and none is
//! invented here. The checked lane's `os_builtin` mirrors this
//! wiring entry for entry.
//!
//! # Zombie discipline (the reviewer flag)
//!
//! `os_wait` REAPS: `Child::wait` collects the OS exit status, and a
//! successful wait tombstones the slot (double wait is `io`).
//! `os_kill` does NOT tombstone — kill-then-wait is the documented
//! reap path (the checked lane's own posture), so a killed child is
//! never stranded unreapable behind a dead handle. A program that
//! kills and never waits leaves the reap to process exit, exactly as
//! the checked machine does; the TESTS wait — never sample — per the
//! #50 lesson, and the kill test below proves the kill-then-wait
//! sequence leaves no zombie behind.
//!
//! Error codes per entry (lowering maps them to row tags):
//! `env_get`: 0 ok, 1 missing, 2 utf8. `env_set`: 0 ok, 1 invalid.
//! `os_cwd`, `os_exe` (s90/#69): 0 ok, 1 io. The process trio:
//! [`proc_code`].

use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use crate::list::push_str;
use crate::str::{ambient_copy, host_region_copy, view, write_pair, write_word};

/// The invocation as the C entry received it (wolf-lang#963, wolf-lang#962,
/// `[abi.target.main]`). The compiled program's entry shim is `int
/// main(int argc, char **argv, char **envp)`, and its first call hands the
/// three to [`crate::native::__wolf_rt_main_start`], which records them
/// here before user `main` runs. The argv readers answer from this record
/// on unix, so what a program sees no longer depends on whether the C
/// library's start-up also hands its arguments to the runtime's own
/// early-init code: a static musl link answered `argc=0` through the
/// standard library's capture, which glibc fills and musl does not
/// (ligature#14's probe, black-box). Until the wolf entry runs (a wolf object
/// linked under a foreign `main`; this crate's own tests) the record is
/// empty and the readers keep the standard library's capture, as before.
/// `envp` is recorded as handed and read by nothing yet: `env_vars` reads
/// the live environment, which `env_set` and `env_unset` write.
/// Windows records nothing: its readers keep the host's WTF-8 path.
#[cfg(unix)]
mod entry {
    use std::ffi::{CStr, c_char};
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

    static SET: AtomicBool = AtomicBool::new(false);
    static ARGC: AtomicUsize = AtomicUsize::new(0);
    static ARGV: AtomicPtr<*const c_char> = AtomicPtr::new(std::ptr::null_mut());
    static ENVP: AtomicPtr<*const c_char> = AtomicPtr::new(std::ptr::null_mut());

    /// Record the C entry's arguments. A negative `argc` or a null `argv`
    /// is an absent argv (`[os.env.argv]`: the list readers answer empty).
    pub fn record(argc: i32, argv: *const *const c_char, envp: *const *const c_char) {
        ARGC.store(usize::try_from(argc).unwrap_or(0), Ordering::Relaxed);
        ARGV.store(argv.cast_mut(), Ordering::Relaxed);
        ENVP.store(envp.cast_mut(), Ordering::Relaxed);
        SET.store(true, Ordering::Release);
    }

    /// The recorded argv, argv[0] first, or `None` when no wolf entry ran.
    pub fn argv() -> Option<Vec<&'static [u8]>> {
        if !SET.load(Ordering::Acquire) {
            return None;
        }
        let argv = ARGV.load(Ordering::Relaxed);
        // SAFETY: the C entry's `argv` holds `argc` NUL-terminated strings
        // that live, unmoved, until the program ends (ISO C 5.1.2.2.1);
        // nothing in a wolf program writes them.
        Some(unsafe { decode(ARGC.load(Ordering::Relaxed), argv) })
    }

    /// The C entry's `envp` as handed: null until the wolf entry runs.
    #[allow(dead_code)]
    pub fn envp() -> *const *const c_char {
        if SET.load(Ordering::Acquire) {
            ENVP.load(Ordering::Relaxed)
        } else {
            std::ptr::null()
        }
    }

    /// `argc` entries of `argv`, stopping early at a null entry; nothing
    /// for a null `argv`.
    ///
    /// # Safety
    /// A non-null `argv` addresses `argc` pointers, each null or a
    /// NUL-terminated string valid for `'a`.
    pub unsafe fn decode<'a>(argc: usize, argv: *const *const c_char) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        if argv.is_null() {
            return out;
        }
        for i in 0..argc {
            // SAFETY: `i < argc`, per the contract.
            let p = unsafe { *argv.add(i) };
            if p.is_null() {
                break;
            }
            // SAFETY: a non-null entry is a NUL-terminated string.
            out.push(unsafe { CStr::from_ptr(p) }.to_bytes());
        }
        out
    }
}

/// Record the C entry's `(argc, argv, envp)` for the argv readers (the
/// entry shim's call, through [`crate::native::__wolf_rt_main_start`]).
pub(crate) fn record_entry(
    argc: i32,
    argv: *const *const std::ffi::c_char,
    envp: *const *const std::ffi::c_char,
) {
    #[cfg(unix)]
    entry::record(argc, argv, envp);
    #[cfg(not(unix))]
    let _ = (argc, argv, envp);
}

/// The program's arguments, argv[0] first: the C entry's record when the
/// wolf entry ran (unix), the standard library's capture otherwise.
fn arguments() -> Vec<std::ffi::OsString> {
    #[cfg(unix)]
    if let Some(argv) = entry::argv() {
        use std::os::unix::ffi::OsStrExt;
        return argv
            .into_iter()
            .map(|a| std::ffi::OsStr::from_bytes(a).to_os_string())
            .collect();
    }
    std::env::args_os().collect()
}

/// Decode an argument without Rust's `env::args` panic. The index is
/// the OS argv index, including the program name at zero.
fn argument_text(a: &std::ffi::OsStr, index: usize) -> &str {
    a.to_str().unwrap_or_else(|| {
        crate::native::trap_with_message(
            crate::native::trap_code::ARGUMENT_UTF8,
            &format!("argument {index} is not UTF-8; read it with env_args_bytes()"),
        )
    })
}

/// `env_arg0() -> str`: the invocation name, never the resolved executable.
/// An absent argv[0] answers empty text. Invalid UTF-8 traps by index.
///
/// # Safety
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_env_arg0(out: i64) {
    let a = arguments().into_iter().next().unwrap_or_default();
    let text = argument_text(&a, 0);
    let p = crate::str::region_copy(text.as_bytes());
    unsafe { write_pair(out, p as i64, text.len() as i64) };
}

/// `env_args() -> List[str]`: argv[1..], trapping on invalid UTF-8.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_env_args() -> i64 {
    let hdr = crate::list::new_list(16);
    for (index, a) in arguments().iter().enumerate().skip(1) {
        push_str(hdr, argument_text(a, index));
    }
    hdr as i64
}

/// `env_args_bytes() -> List[List[byte]]`: all argv, argv[0] first.
/// Unix bytes are verbatim; Windows uses the host's WTF-8 encoding,
/// matching `fs_read_dir_entries`'s OS-string representation.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_env_args_bytes() -> i64 {
    let hdr = crate::list::new_list(8);
    for a in arguments() {
        let inner = crate::list::from_bytes(a.as_encoded_bytes()) as i64;
        crate::list::push_raw(hdr, (&raw const inner).cast(), 8);
    }
    hdr as i64
}

/// `env_get(name) -> str ! {missing, utf8}`.
///
/// # Safety
///
/// A valid str pair; `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_env_get(np: i64, nl: i64, out: i64) -> i64 {
    let name = unsafe { view(np, nl) };
    // `[os.env.get]`: a name no variable can have is `missing` before the
    // host is asked. macOS's `getenv` reads `A=B` as `A`.
    if name.is_empty() || name.contains(['=', '\0']) {
        return 1;
    }
    match std::env::var(name) {
        Ok(v) => {
            let p = host_region_copy(v.as_bytes());
            unsafe { write_pair(out, p as i64, v.len() as i64) };
            0
        }
        Err(std::env::VarError::NotPresent) => 1,
        Err(std::env::VarError::NotUnicode(_)) => 2,
    }
}

/// `env_set(name, value) -> () ! {invalid}` — writes the process's
/// real environment (see the module doc's lane-asymmetry note).
///
/// # Safety
///
/// Both pairs must be valid str pairs. The write itself follows the
/// platform `setenv` contract: sound while no other thread reads the
/// environment concurrently — tasks that race `env_get` against
/// `env_set` are a program-owned data race, and the checked lane's
/// overlay is the racefree reference the std facade may later adopt
/// runtime-wide.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_env_set(np: i64, nl: i64, vp: i64, vl: i64) -> i64 {
    let (name, value) = unsafe { (view(np, nl), view(vp, vl)) };
    if name.is_empty() || name.contains('=') || name.contains('\0') || value.contains('\0') {
        return 1;
    }
    // SAFETY: name/value validated above; concurrency posture is the
    // caller's per the fn-level contract.
    unsafe { std::env::set_var(name, value) };
    0
}

/// `[os.env.bytes]`: read the live entries, not the startup envp or a
/// name/value iterator. An entry may have no separator or no name.
#[cfg(unix)]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    use std::ffi::{CStr, c_char};

    #[cfg(target_vendor = "apple")]
    unsafe extern "C" {
        fn _NSGetEnviron() -> *mut *mut *mut c_char;
    }
    #[cfg(not(target_vendor = "apple"))]
    unsafe extern "C" {
        static mut environ: *mut *mut c_char;
    }
    // SAFETY: the C runtime exposes a null-terminated array of pointers
    // to NUL-terminated strings. No pointer escapes this read. As with
    // getenv, the caller must not race a process environment mutation.
    unsafe {
        #[cfg(target_vendor = "apple")]
        let mut entry = *_NSGetEnviron();
        #[cfg(not(target_vendor = "apple"))]
        let mut entry = environ;
        let mut rows = Vec::new();
        while !entry.is_null() && !(*entry).is_null() {
            rows.push(CStr::from_ptr(*entry).to_bytes().to_vec());
            entry = entry.add(1);
        }
        Some(rows)
    }
}

#[cfg(windows)]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetEnvironmentStringsW() -> *mut u16;
        fn FreeEnvironmentStringsW(block: *mut u16) -> i32;
    }
    // SAFETY: this snapshot belongs to the caller until freed below.
    // Entries are NUL-terminated, followed by one final zero. Keep drive
    // entries and unpaired surrogates; neither is a Unicode key/value.
    unsafe {
        let block = GetEnvironmentStringsW();
        if block.is_null() {
            return None;
        }
        let mut rows = Vec::new();
        let mut start = block;
        while *start != 0 {
            let mut n = 0;
            while *start.add(n) != 0 {
                n += 1;
            }
            let wide = std::slice::from_raw_parts(start, n);
            rows.push(std::ffi::OsString::from_wide(wide).into_encoded_bytes());
            start = start.add(n + 1);
        }
        FreeEnvironmentStringsW(block);
        Some(rows)
    }
}

#[cfg(not(any(unix, windows)))]
fn environment_entries() -> Option<Vec<Vec<u8>>> {
    Some(
        std::env::vars_os()
            .map(|(key, value)| {
                let mut bytes = key.into_encoded_bytes();
                bytes.push(b'=');
                bytes.extend(value.as_encoded_bytes());
                bytes
            })
            .collect(),
    )
}

/// `env_vars_bytes() -> List[List[byte]]`: one fresh list per raw entry,
/// in live host order. As for byte argv, both levels use the current region.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_env_vars_bytes() -> i64 {
    let entries = environment_entries()
        .unwrap_or_else(|| crate::native::__wolf_rt_trap(crate::native::trap_code::ALLOC_CONTRACT));
    let hdr = crate::list::new_list(8);
    for entry in entries {
        let inner = crate::list::from_bytes(&entry) as i64;
        crate::list::push_raw(hdr, (&raw const inner).cast(), 8);
    }
    hdr as i64
}

/// `env_vars() -> List[str]` — `K=V` lines, SORTED (determinism over
/// environ order), non-UTF-8 entries skipped.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_env_vars() -> i64 {
    let mut vars: Vec<String> = std::env::vars_os()
        .filter_map(|(k, v)| {
            Some(format!(
                "{}={}",
                k.into_string().ok()?,
                v.into_string().ok()?
            ))
        })
        .collect();
    vars.sort();
    let hdr = crate::list::new_list(16);
    for kv in &vars {
        push_str(hdr, kv);
    }
    hdr as i64
}

/// `os_cwd() -> str ! {io}` — a non-UTF-8 cwd is `io` (unreachable
/// through the str tier, the fs coarsening rule).
///
/// wolf-lang#848 (wolf-lang#834; pelt#44): the name is copied into the CURRENT
/// region ([`crate::str::region_copy`]), as every materializing builtin
/// since wolf-lang#373 and `net_read` since wolf-lang#668/#673 — until here it went to the
/// process root whatever region was open, so a shell asking it every
/// turn inside a region of its own kept every answer (48 B a call for a
/// 39-byte directory: the length rounded up to the root's 16-byte step).
/// The mem tier names `os_cwd` a `[mem.region.escape]` site, so a name
/// cannot leave the region it was asked in.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_cwd(out: i64) -> i64 {
    match std::env::current_dir() {
        Err(_) => 1,
        Ok(p) => match p.to_str() {
            None => 1,
            Some(s) => {
                let cp = crate::str::region_copy(s.as_bytes());
                unsafe { write_pair(out, cp as i64, s.len() as i64) };
                0
            }
        },
    }
}

/// `os_cpus() -> int ! {io}` (wolf-lang#240, wolf-lang#233, `[os.cpus]`) — the
/// count of SCHEDULABLE cores, `>= 1`, or the `io` code.
/// `available_parallelism` is the one call that answers it on every
/// tier-1 host and answers the right thing: on linux it honours a
/// cgroup cpu quota and a cpu affinity mask, which `/proc/cpuinfo`
/// (what a program had to read before this call existed) does not —
/// a container with two cpus of quota on a 64-core host reads 64
/// there and 2 here. `sysctl hw.ncpu` on macOS, `GetSystemInfo` on
/// windows, both behind the same call.
///
/// Never 0, and never a silent 1: a host that cannot answer is the
/// `io` row, so `worker_processes auto` can say it did not learn the
/// number instead of quietly running one worker.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_cpus(out: i64) -> i64 {
    match std::thread::available_parallelism() {
        Err(_) => 1,
        Ok(n) => {
            unsafe { crate::str::write_word(out, n.get() as i64) };
            0
        }
    }
}

/// `os_exe() -> str ! {io}` (`17ba766`, wolf-lang#69) — the RUNNING
/// executable's path. Portable on every tier-1 target through
/// `std::env::current_exe` (procfs on linux, `_NSGetExecutablePath` on
/// macOS, `GetModuleFileNameW` on windows); a non-UTF-8 or
/// unrepresentable answer is `io`, the same coarsening `os_cwd` uses.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_exe(out: i64) -> i64 {
    match std::env::current_exe() {
        Err(_) => 1,
        Ok(p) => match p.to_str() {
            None => 1,
            Some(s) => {
                let cp = ambient_copy(s.as_bytes());
                unsafe { write_pair(out, cp as i64, s.len() as i64) };
                0
            }
        },
    }
}

/// `os_exit(code)` — immediate termination, code masked to the
/// process range exactly as the checked lane masks it
/// (`rem_euclid(256)`); defers do NOT run (the documented contract).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_exit(code: i64) -> ! {
    // `main` never returns through here, so the compiler's dump before
    // `ret` cannot fire; this is the `9f7bdfe` counterpart. No-op in a
    // normal build.
    crate::prof::dump_on_exit();
    // wolf-lang#804 (`[os.term.restore]`): the registered terminal restore.
    crate::term::restore_now();
    std::process::exit(code.rem_euclid(256) as i32)
}

// ------------------------- `3f4a007`: the process trio (wolf-lang#118) --

/// A process operation's failure: the row tag it raises. The
/// vocabulary is `{not_found, denied, signal, io}` — `not_found` and
/// `denied` at spawn (rule 3: anything else coarsens to `io`),
/// `signal` a child that died without an exit code, `io` every
/// operation on a forged or reaped handle (a checkable condition,
/// never a trap).
pub type ProcErr = &'static str;

/// The child table: index = the `int` handle wolf code holds; `None`
/// after a successful wait (the reap tombstones; double wait is
/// `io`). `kill` does NOT tombstone: kill-then-wait is the reap path
/// (see the module doc's zombie discipline). Deliberately NOT the OS
/// pid — dense small ints into this table, the NetTable/fs shape.
#[derive(Debug, Default)]
pub struct ChildTable {
    children: Vec<Option<Kid>>,
}

/// One child of the table: a spawn's (Rust's `Child`), or one known by its
/// process id alone, which `os_fork` (wolf-lang#803, `[os.proc.fork]`) or
/// `crate::direct_spawn` (wolf-lang#1578) made — every table call serves
/// both, by `waitpid` and `kill` on the id for the second.
#[derive(Debug)]
enum Kid {
    Spawned(Child),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Forked(libc::pid_t),
}

impl Kid {
    fn id(&self) -> u32 {
        match self {
            Kid::Spawned(c) => c.id(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Kid::Forked(p) => *p as u32,
        }
    }
}

/// A forked child's wait (wolf-lang#803): `waitpid(pid, 0)`, an interrupted call
/// asked again; the raw status, or `None` when the host has no such child
/// (`ECHILD`: reaped already, or this process ignores `CHILD`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_forked(pid: libc::pid_t) -> Option<libc::c_int> {
    let mut st: libc::c_int = 0;
    loop {
        // SAFETY: a plain blocking waitpid on a child this table owns.
        let r = unsafe { libc::waitpid(pid, &mut st, 0) };
        if r == pid {
            return Some(st);
        }
        if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return None;
    }
}

/// A spawn the host refused, as its row: `not_found`, `denied`, or `io`
/// for the rest (`ENOEXEC` among them since wolf-lang#896, #682). The host's
/// number is kept in `os_error()` (`[os.fs.error]`'s word; wolf-lang#896): a
/// shell that must say "not an executable format" reads `ENOEXEC` there
/// instead of guessing from the file's first bytes.
fn spawn_refusal(e: &std::io::Error) -> ProcErr {
    crate::fs::os_error_record(e);
    match e.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "denied",
        _ => "io",
    }
}

impl ChildTable {
    /// `const` so the shim tier's process table ([`CHILDREN`]) can
    /// live in a `static Mutex` without lazy-init machinery (the
    /// fs/net precedent).
    pub const fn new() -> ChildTable {
        ChildTable {
            children: Vec::new(),
        }
    }

    /// Spawn `argv[0]` with `argv[1..]` — stdout/stderr inherited
    /// (write-through, #129), stdin null-wired. An empty
    /// argv names no program: `not_found`. Spawn failures map
    /// `NotFound`/`PermissionDenied` and coarsen the rest to `io` —
    /// the checked lane's exact table.
    pub fn spawn(&mut self, argv: &[&str]) -> Result<i64, ProcErr> {
        let Some((prog, rest)) = argv.split_first() else {
            return Err("not_found");
        };
        let mut cmd = Command::new(prog);
        cmd.args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        #[cfg_attr(not(unix), allow(unused_variables))]
        let hooked = keep_pipe_ignore(&mut cmd);
        // wolf-lang#896 (#682): a hooked spawn execs the program itself, and so
        // does every spawn off glibc ([`EXEC_ALWAYS_OURS`]).
        #[cfg(target_os = "linux")]
        if hooked || EXEC_ALWAYS_OURS {
            let env = &ChildEnv::INHERITED;
            return self.start(prog, rest, &[], &JobOpts::PLAIN, env, libc::O_RDONLY);
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        if (hooked || EXEC_ALWAYS_OURS)
            && let Some(plan) = ExecPlan::new(prog, rest, &ChildEnv::INHERITED)
        {
            exec_last(&mut cmd, plan);
        }
        crate::pidfd_absent::keep();
        let spawned = cmd.spawn();
        match spawned {
            Err(e) => Err(spawn_refusal(&e)),
            Ok(child) => {
                let h = self.children.len() as i64;
                self.children.push(Some(Kid::Spawned(child)));
                Ok(h)
            }
        }
    }

    /// `os_spawn_with(exe, args, inherit)` (wolf-lang#240, #235,
    /// `[os.proc.inherit]`): [`ChildTable::spawn`] with an inherit set —
    /// OS descriptors (already mapped from this process's net handles
    /// by the shim) the child receives as **3, 4, …** in the order
    /// given. The numbering is the contract: a parent tells its child
    /// "the listener is 3" without learning any descriptor number
    /// itself, and the child's `net_adopt_listener(3)` is a real
    /// listener on the same port. Mechanics (unix): a `pre_exec` hook
    /// in the forked child STAGES every source at a number outside the
    /// target range ([`dup_clear_of`], so a source that already sits at some
    /// target number is never clobbered by an earlier `dup2`), then
    /// `dup2`s each stage onto its target (which clears close-on-exec
    /// on the target and only there) and closes the stage; the
    /// parent's own descriptors stay close-on-exec and vanish at exec.
    /// The hook runs after `fork` in a multithreaded process, so it
    /// allocates nothing: the set is bounded at [`MAX_INHERIT`], and a
    /// larger one is `io` before any child exists. Stdio is
    /// [`ChildTable::spawn`]'s. Windows: a non-empty set is
    /// `unsupported`, by name (handle inheritance exists there and
    /// the runtime's test suite measures it on the runner, but a
    /// `SOCKET` is not a small stable number the parent can name in
    /// argv — the serving rung is docs/platforms.md's).
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn spawn_with(
        &mut self,
        exe: &str,
        args: &[&str],
        inherit: &[InheritFd],
    ) -> Result<i64, ProcErr> {
        self.spawn_with_env(exe, args, inherit, &[])
    }

    /// [`ChildTable::spawn_with`] with environment additions — the
    /// SAME call, with one seam the shipping surface does not expose:
    /// `os_spawn_with` hands a child descriptors, not variables, and
    /// `env_set` is the program's own way to arrange its environment.
    /// The seam exists so the inherit witness can re-execute THIS
    /// binary as its own child and tell it what to check, without a
    /// second copy of the staging hook that could drift from this one.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub(crate) fn spawn_with_env(
        &mut self,
        exe: &str,
        args: &[&str],
        inherit: &[InheritFd],
        env: &[(&str, &str)],
    ) -> Result<i64, ProcErr> {
        if exe.is_empty() {
            return Err("not_found");
        }
        if inherit.len() > MAX_INHERIT {
            return Err("io");
        }
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        #[cfg_attr(not(unix), allow(unused_variables))]
        let hooked = keep_pipe_ignore(&mut cmd) || !inherit.is_empty();
        #[cfg(target_os = "linux")]
        if hooked || EXEC_ALWAYS_OURS {
            let map: Vec<_> = (3..).zip(inherit.iter().map(|&fd| Some(fd))).collect();
            let env = ChildEnv::with(env);
            return self.start(exe, args, &map, &JobOpts::PLAIN, &env, libc::O_RDONLY);
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        let mut status: Option<ExecStatus> = None;
        #[cfg(all(unix, not(target_os = "linux")))]
        if !inherit.is_empty() {
            use std::os::unix::process::CommandExt as _;
            let n = inherit.len();
            let mut set = [-1 as InheritFd; MAX_INHERIT];
            set[..n].copy_from_slice(inherit);
            let mut targets = [-1 as InheritFd; MAX_INHERIT];
            for (i, t) in targets[..n].iter_mut().enumerate() {
                *t = 3 + i as InheritFd;
            }
            let told = match ExecStatus::clear_of(&targets[..n]) {
                Ok(told) => told,
                Err(e) => return Err(spawn_refusal(&e)),
            };
            let report = told.write_end();
            status = Some(told);
            // SAFETY: the hook calls only async-signal-safe functions
            // (`fcntl`, `dup2`, `close`, `write`, `_exit`) on fixed-size
            // arrays — no allocation, no locks — which is the whole
            // `pre_exec` contract in a process that holds other threads.
            unsafe {
                cmd.pre_exec(move || {
                    let mut staged = [-1 as InheritFd; MAX_INHERIT];
                    for i in 0..n {
                        let s = dup_clear_of(set[i], &targets[..n]);
                        if s < 0 {
                            ExecStatus::fail(report);
                        }
                        staged[i] = s;
                    }
                    for i in 0..n {
                        if libc::dup2(staged[i], targets[i]) < 0 {
                            ExecStatus::fail(report);
                        }
                        libc::close(staged[i]);
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        if !inherit.is_empty() {
            return Err("unsupported");
        }
        // wolf-lang#896 (#682): last, the exec itself — never `execvp`'s shell,
        // and off glibc never `posix_spawn`'s ([`EXEC_ALWAYS_OURS`]).
        #[cfg(all(unix, not(target_os = "linux")))]
        if hooked || EXEC_ALWAYS_OURS {
            let child = ChildEnv::with(env);
            if let Some(plan) = ExecPlan::new(exe, args, &child) {
                match &status {
                    Some(told) => exec_last_telling(&mut cmd, plan, told.write_end()),
                    None => exec_last(&mut cmd, plan),
                }
            }
        }
        crate::pidfd_absent::keep();
        let spawned = cmd.spawn();
        #[cfg(all(unix, not(target_os = "linux")))]
        let spawned = match status {
            Some(told) => spawned.and_then(|child| told.read(child)),
            None => spawned,
        };
        match spawned {
            Err(e) => Err(spawn_refusal(&e)),
            Ok(child) => {
                let h = self.children.len() as i64;
                self.children.push(Some(Kid::Spawned(child)));
                Ok(h)
            }
        }
    }

    /// `os_spawn_fds(exe, args, map)` (`[os.proc.fds]`): spawn
    /// `exe` with `args` and the child's descriptors set up as `map`
    /// says. Each entry is `(target, source)`: `source` an OS
    /// descriptor of this process (already duplicated by the shim, so
    /// it cannot be closed under the spawn) that the child receives AS
    /// `target`, or `None` for "closed in the child". A target the map
    /// does not name keeps the spawn posture of `[os.proc.spawn]`: 0
    /// the null device, 1 and 2 inherited, nothing else open (every
    /// runtime descriptor is close-on-exec). The map arrives validated
    /// ([`map_of`]); this only places it.
    ///
    /// Mechanics (unix): stdio is INHERITED at the `Command` level so
    /// that, inside the forked child, 0..2 are still this process's
    /// own when the `pre_exec` hook reads them as sources. The hook
    /// stages every source at a number no target has ([`dup_clear_of`], so a
    /// source already sitting at some target number is read before
    /// anything is written there), then `dup2`s each stage onto its
    /// target — which clears close-on-exec on the target and only
    /// there — closes each stage, closes the `None` targets, and last
    /// opens the null device onto 0 when the map does not name 0. The
    /// hook runs after `fork` in a multithreaded process, so it calls
    /// only async-signal-safe functions on fixed arrays: the map is
    /// bounded at [`MAX_FD_PAIRS`]. On linux with glibc a program named by
    /// a path is started by the C library, the map as `posix_spawn`'s file
    /// actions (wolf-lang#1578, `crate::direct_spawn`), and every other start
    /// on linux borrows this process (`crate::borrowed_start`). windows: a non-empty map is
    /// `unsupported`, by name, with no child (a HANDLE is not a small
    /// number a child can be handed at a position).
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn spawn_fds(
        &mut self,
        exe: &str,
        args: &[&str],
        map: &[(InheritFd, Option<InheritFd>)],
    ) -> Result<i64, ProcErr> {
        if exe.is_empty() {
            return Err("not_found");
        }
        if map.is_empty() {
            return self.spawn_with(exe, args, &[]);
        }
        self.spawn_job(exe, args, map, &JobOpts::PLAIN)
    }

    /// `os_spawn_job(exe, args, map, group, tty, defaults)` (wolf-lang#636,
    /// `[os.proc.job]`): [`ChildTable::spawn_fds`] with the three things
    /// a job-control shell does between `fork` and `exec`, in this order
    /// inside the child's hook, before the map is placed (so `tty` is
    /// still this process's descriptor): join or lead a process group
    /// (`setpgid(0, group)`; 0 leads a new one), make that group the
    /// terminal's foreground (`tcsetpgrp` with `SIGTTOU` blocked for the
    /// call, then the mask restored), and set every signal in `defaults`
    /// back to the host default. The parent repeats `setpgid` and
    /// `tcsetpgrp` after the spawn — the classic double call, so neither
    /// side races the other; a failure there is ignored (the child may
    /// already have exec'd or ended). A failure in the child's hook is
    /// the spawn's error: `EPERM` from a group in another session is
    /// `denied`, the rest `io`. windows: `unsupported` unless every
    /// option is off.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn spawn_job(
        &mut self,
        exe: &str,
        args: &[&str],
        map: &[(InheritFd, Option<InheritFd>)],
        opts: &JobOpts,
    ) -> Result<i64, ProcErr> {
        self.spawn_env(exe, args, map, opts, &ChildEnv::INHERITED)
    }

    /// `os_spawn_env` (wolf-lang#863, `[os.proc.env]`):
    /// [`ChildTable::spawn_job`] with the child's environment and, in
    /// `opts`, the directory it starts in. The hook enters the directory
    /// before it places the map, because a map's target may be the number
    /// the directory's descriptor holds. windows gives a child its
    /// environment and nothing else here: a map or an option on is
    /// `unsupported`, and so is a change that is not UTF-8.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub fn spawn_env(
        &mut self,
        exe: &str,
        args: &[&str],
        map: &[(InheritFd, Option<InheritFd>)],
        opts: &JobOpts,
        env: &ChildEnv<'_>,
    ) -> Result<i64, ProcErr> {
        if exe.is_empty() {
            return Err("not_found");
        }
        if map.len() > MAX_FD_PAIRS {
            return Err("invalid");
        }
        #[cfg(not(unix))]
        {
            if !map.is_empty() || !opts.is_plain() {
                return Err("unsupported");
            }
            let mut cmd = Command::new(exe);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            if env.empty {
                cmd.env_clear();
            }
            for &(k, v) in &env.changes {
                let Ok(k) = std::str::from_utf8(k) else {
                    return Err("unsupported");
                };
                match v.map(std::str::from_utf8) {
                    None => cmd.env_remove(k),
                    Some(Ok(v)) => cmd.env(k, v),
                    Some(Err(_)) => return Err("unsupported"),
                };
            }
            match cmd.spawn() {
                Err(e) => Err(spawn_refusal(&e)),
                Ok(child) => {
                    let h = self.children.len() as i64;
                    self.children.push(Some(Kid::Spawned(child)));
                    Ok(h)
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            // wolf-lang#1578: the C library's way where the child cannot tell.
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            if opts.is_plain()
                && let Some(started) = crate::direct_spawn::launch(exe, args, map, env)
            {
                return match started {
                    Ok(pid) => Ok(self.adopt_forked(pid)),
                    Err(e) => Err(spawn_refusal(&e)),
                };
            }
            self.start(exe, args, map, opts, env, libc::O_RDWR)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            use std::os::unix::process::CommandExt as _;
            let dir = opts.dir.unwrap_or(-1);
            let group = opts.group as libc::pid_t;
            let session = opts.session;
            let tty = opts.tty.unwrap_or(-1);
            let defaults = opts.defaults;
            let mut cmd = Command::new(exe);
            cmd.args(args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            keep_pipe_ignore(&mut cmd);
            let n = map.len();
            let mut targets = [-1 as InheritFd; MAX_FD_PAIRS];
            let mut sources = [-1 as InheritFd; MAX_FD_PAIRS];
            let mut names_zero = false;
            for (i, &(t, s)) in map.iter().enumerate() {
                targets[i] = t;
                sources[i] = s.unwrap_or(-1);
                names_zero |= t == 0;
            }
            let told = match ExecStatus::clear_of(&targets[..n]) {
                Ok(told) => told,
                Err(e) => return Err(spawn_refusal(&e)),
            };
            let report = told.write_end();
            // SAFETY: the hook calls only async-signal-safe functions
            // (`fcntl`, `dup2`, `close`, `open` on a static path, `write`,
            // `_exit`) over fixed-size arrays — no allocation and no
            // locks, which is the whole `pre_exec` contract in a process
            // that holds other threads.
            unsafe {
                cmd.pre_exec(move || {
                    // wolf-lang#1089 (`[os.proc.session]`): a new session first, in
                    // place of the group (a new session is a new group).
                    if session && libc::setsid() < 0 {
                        ExecStatus::fail(report);
                    }
                    if group >= 0 && libc::setpgid(0, group) < 0 {
                        ExecStatus::fail(report);
                    }
                    if tty >= 0 {
                        let r = with_ttou_blocked(|| libc::tcsetpgrp(tty, libc::getpgrp()));
                        if r < 0 {
                            ExecStatus::fail(report);
                        }
                    }
                    for &sig in &defaults {
                        if sig > 0 {
                            let mut sa: libc::sigaction = std::mem::zeroed();
                            sa.sa_sigaction = libc::SIG_DFL;
                            libc::sigemptyset(&mut sa.sa_mask);
                            libc::sigaction(sig, &sa, std::ptr::null_mut());
                        }
                    }
                    if dir >= 0 && libc::fchdir(dir) < 0 {
                        ExecStatus::fail(report);
                    }
                    let mut staged = [-1 as InheritFd; MAX_FD_PAIRS];
                    for i in 0..n {
                        if sources[i] >= 0 {
                            let s = dup_clear_of(sources[i], &targets[..n]);
                            if s < 0 {
                                ExecStatus::fail(report);
                            }
                            staged[i] = s;
                        }
                    }
                    for i in 0..n {
                        if staged[i] >= 0 {
                            if libc::dup2(staged[i], targets[i]) < 0 {
                                ExecStatus::fail(report);
                            }
                            libc::close(staged[i]);
                        } else {
                            libc::close(targets[i]);
                        }
                    }
                    if !names_zero {
                        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                        if null < 0 {
                            ExecStatus::fail(report);
                        }
                        if null != 0 {
                            if libc::dup2(null, 0) < 0 {
                                ExecStatus::fail(report);
                            }
                            libc::close(null);
                        }
                    }
                    Ok(())
                });
            }
            // wolf-lang#896 (#682): last, the exec itself — never `execvp`'s shell.
            if let Some(plan) = ExecPlan::new(exe, args, env) {
                exec_last_telling(&mut cmd, plan, report);
            }
            crate::pidfd_absent::keep();
            match cmd.spawn().and_then(|child| told.read(child)) {
                Err(e) => Err(spawn_refusal(&e)),
                Ok(child) => {
                    // The parent's half of the double call.
                    let pid = child.id() as libc::pid_t;
                    if group >= 0 {
                        let pg = if group == 0 { pid } else { group };
                        // SAFETY: plain syscalls on a child we own.
                        unsafe {
                            libc::setpgid(pid, pg);
                            if tty >= 0 {
                                with_ttou_blocked(|| libc::tcsetpgrp(tty, pg));
                            }
                        }
                    }
                    let h = self.children.len() as i64;
                    self.children.push(Some(Kid::Spawned(child)));
                    Ok(h)
                }
            }
        }
    }

    /// Start a program by [`crate::borrowed_start`] (`[os.proc.start]`).
    /// `input` is how the null device is opened on 0 when `map` leaves 0 out.
    /// A child the host will not make is answered as any start that failed
    /// ([`spawn_refusal`]), and is not started another way.
    #[cfg(target_os = "linux")]
    fn start(
        &mut self,
        exe: &str,
        args: &[&str],
        map: &[(InheritFd, Option<InheritFd>)],
        opts: &JobOpts,
        env: &ChildEnv<'_>,
        input: libc::c_int,
    ) -> Result<i64, ProcErr> {
        use crate::borrowed_start::{Ask, start};
        let Some(plan) = ExecPlan::new(exe, args, env) else {
            let nul = std::io::Error::from(std::io::ErrorKind::InvalidInput);
            return Err(spawn_refusal(&nul));
        };
        let ask = Ask {
            plan: &plan,
            map,
            opts,
            input,
        };
        match start(&ask) {
            Ok(pid) => Ok(self.adopt_forked(pid)),
            Err(e) => Err(spawn_refusal(&e)),
        }
    }

    /// `os_proc_pid(h)` (wolf-lang#636): the child's OS process id — the group
    /// id a job leader gives its group. `io` for a forged or reaped
    /// handle.
    pub fn pid(&self, h: i64) -> Result<i64, ProcErr> {
        let Some(Some(kid)) = usize::try_from(h).ok().and_then(|i| self.children.get(i)) else {
            return Err("io");
        };
        Ok(i64::from(kid.id()))
    }

    /// `os_wait_status(h)` (wolf-lang#636, `[os.proc.status]`): [`Self::wait`],
    /// but a death by signal N answers `-N` instead of the `signal` row,
    /// so a shell can say `128 + N`; an exit code is itself (0..255).
    /// The two never collide. wolf-lang#789 (#785): with `core`
    /// (`os_wait_status_core`) a death with a core dumped is `-(256 + N)`
    /// ([`signal_status`]); without it (`os_wait_status`, as released) `-N`
    /// whether or not the host wrote one.
    pub fn wait_status(&mut self, h: i64, core: bool) -> Result<i64, ProcErr> {
        #[cfg(not(unix))]
        let _ = core;
        let Some(slot) = usize::try_from(h)
            .ok()
            .and_then(|i| self.children.get_mut(i))
        else {
            return Err("io");
        };
        let Some(kid) = slot.as_mut() else {
            return Err("io");
        };
        let child = match kid {
            Kid::Spawned(c) => c,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Kid::Forked(pid) => {
                let pid = *pid;
                *slot = None;
                let Some(st) = wait_forked(pid) else {
                    return Err("io");
                };
                if libc::WIFEXITED(st) {
                    return Ok(i64::from(libc::WEXITSTATUS(st)));
                }
                if libc::WIFSIGNALED(st) {
                    let core = core && libc::WCOREDUMP(st);
                    return Ok(signal_status(libc::WTERMSIG(st), core));
                }
                return Err("io");
            }
        };
        match child.wait() {
            Err(_) => Err("io"),
            Ok(status) => {
                *slot = None;
                if let Some(c) = status.code() {
                    return Ok(i64::from(c));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt as _;
                    if let Some(sig) = status.signal() {
                        // wolf-lang#789 (#785): and whether the host wrote a core.
                        return Ok(signal_status(sig, core && status.core_dumped()));
                    }
                }
                Err("io")
            }
        }
    }

    /// `os_wait_poll()` (wolf-lang#771, wolf-lang#680, `[os.proc.poll]`): never
    /// blocks. Looks at every child of the table not yet seen to end, in
    /// handle order, and answers `(h, status)` for the first that ended
    /// or stopped since it was last looked at: 0..255 an exit code, `-N`
    /// an end by host signal N ([`Self::wait_status`]'s), `256 + N` a
    /// stop by host signal N. An ended child is reaped and its slot
    /// tombstoned; a stopped one stays, and the host reports each stop
    /// once. A continue is not asked for. Nothing to report: `(-1, n)`,
    /// `n` the children still live (0: none left). One `waitpid` per
    /// live child and nothing else — never `waitpid(-1)`, which would
    /// reap a child this table does not hold (a host that embeds the
    /// runtime, a test binary's other children). A child the host
    /// reaped itself (this process ignores `SIGCHLD`) is `io` once and
    /// its slot tombstoned.
    /// wolf-lang#789: `core` (`os_wait_poll_core`) carries a core
    /// as `-(256 + N)`; without it the end is `-N`, as released.
    pub fn poll(&mut self, core: bool) -> Result<(i64, i64), ProcErr> {
        #[cfg(not(unix))]
        let _ = core;
        let mut live = 0i64;
        for (i, slot) in self.children.iter_mut().enumerate() {
            let Some(kid) = slot.as_mut() else {
                continue;
            };
            live += 1;
            #[cfg(unix)]
            {
                let pid = kid.id() as libc::pid_t;
                let mut st: libc::c_int = 0;
                let r = loop {
                    // SAFETY: a plain waitpid on a child this table owns,
                    // never blocking (WNOHANG).
                    let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG | libc::WUNTRACED) };
                    if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                    {
                        continue;
                    }
                    break r;
                };
                if r < 0 {
                    *slot = None;
                    return Err("io");
                }
                if r > 0 {
                    if libc::WIFSTOPPED(st) {
                        return Ok((i as i64, STOPPED + i64::from(libc::WSTOPSIG(st))));
                    }
                    if libc::WIFEXITED(st) {
                        *slot = None;
                        return Ok((i as i64, i64::from(libc::WEXITSTATUS(st))));
                    }
                    if libc::WIFSIGNALED(st) {
                        *slot = None;
                        // wolf-lang#789 (#785): `WCOREDUMP` rides the status.
                        let core = core && libc::WCOREDUMP(st);
                        return Ok((i as i64, signal_status(libc::WTERMSIG(st), core)));
                    }
                    // Anything else was not asked for (no WCONTINUED).
                }
            }
            #[cfg(not(unix))]
            {
                // No stops on this host: an end, or nothing.
                let Kid::Spawned(child) = kid;
                match child.try_wait() {
                    Err(_) => return Err("io"),
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        *slot = None;
                        return match status.code() {
                            Some(c) => Ok((i as i64, i64::from(c))),
                            None => Err("io"),
                        };
                    }
                }
            }
        }
        Ok((-1, live))
    }

    /// wolf-lang#1153 (`[os.proc.poll.adopted]`): never waits — `(pid,
    /// status)` for the first ended child of this process that the table
    /// does not hold (an orphan a subreaper adopted, or a child started by
    /// other means), reaped; `(0, 0)` when none has ended. The status is
    /// [`Self::wait_status`]'s: 0..255 an exit code, `-N` an end by host
    /// signal N. The children are read from `/proc/self/task/*/children`
    /// and each one the table does not hold is asked by pid
    /// (`waitpid(pid, WNOHANG)`), so an ended child the table holds — which
    /// `waitid(P_ALL)` could report first — is never reaped here, and never
    /// hides an adopted one behind it. The table is held throughout, so a
    /// spawn cannot add a child between the look and the reap (a fork
    /// records its child after the fact, but refuses while any other task
    /// is live, so nothing polls meanwhile).
    #[cfg(target_os = "linux")]
    pub fn poll_adopted(&mut self) -> Result<(i64, i64), ProcErr> {
        let held: Vec<libc::pid_t> = self
            .children
            .iter()
            .flatten()
            .map(|k| k.id() as libc::pid_t)
            .collect();
        for pid in own_children()? {
            if held.contains(&pid) {
                continue;
            }
            let mut st: libc::c_int = 0;
            let r = loop {
                // SAFETY: a plain waitpid on one child of this process,
                // never blocking (WNOHANG).
                let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
                if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break r;
            };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ECHILD) {
                    // Reaped since it was listed (a host that embeds the
                    // runtime): not this poll's to report.
                    continue;
                }
                crate::fs::os_error_record(&e);
                return Err("io");
            }
            if r == 0 {
                continue;
            }
            if libc::WIFEXITED(st) {
                return Ok((i64::from(pid), i64::from(libc::WEXITSTATUS(st))));
            }
            if libc::WIFSIGNALED(st) {
                return Ok((i64::from(pid), signal_status(libc::WTERMSIG(st), false)));
            }
        }
        Ok((0, 0))
    }

    /// Wait for the child and REAP it (the slot tombstones on any
    /// completed wait). The exit code, or `signal` for a child that
    /// died without one (unix); a forged or already-reaped handle is
    /// `io`, and so is a failed wait syscall.
    pub fn wait(&mut self, h: i64) -> Result<i64, ProcErr> {
        let Some(slot) = usize::try_from(h)
            .ok()
            .and_then(|i| self.children.get_mut(i))
        else {
            return Err("io");
        };
        let Some(kid) = slot.as_mut() else {
            return Err("io"); // double wait
        };
        let child = match kid {
            Kid::Spawned(c) => c,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Kid::Forked(pid) => {
                let pid = *pid;
                *slot = None; // reaped (or the host has no such child)
                let Some(st) = wait_forked(pid) else {
                    return Err("io");
                };
                if libc::WIFEXITED(st) {
                    return Ok(i64::from(libc::WEXITSTATUS(st)));
                }
                return Err("signal");
            }
        };
        match child.wait() {
            Err(_) => Err("io"),
            Ok(status) => {
                *slot = None; // reaped
                match status.code() {
                    Some(c) => Ok(i64::from(c)),
                    // Died without a code (a signal, unix): its own
                    // outcome, never a fake code.
                    None => Err("signal"),
                }
            }
        }
    }

    /// Kill the child. Already-exited is `io` (the child is not yours
    /// to kill anymore); the handle stays live for the wait that
    /// reaps it — kill never tombstones.
    pub fn kill(&mut self, h: i64) -> Result<(), ProcErr> {
        let Some(Some(kid)) = usize::try_from(h)
            .ok()
            .and_then(|i| self.children.get_mut(i))
        else {
            return Err("io");
        };
        match kid {
            Kid::Spawned(child) => child.kill().map_err(|_| "io"),
            // wolf-lang#803: the forked child's id, not reaped yet (a reaped one is
            // a tombstone above), so the id is still the child's.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Kid::Forked(pid) => {
                // SAFETY: a signal to this table's own unreaped child.
                if unsafe { libc::kill(*pid, libc::SIGKILL) } == 0 {
                    Ok(())
                } else {
                    Err("io")
                }
            }
        }
    }

    /// wolf-lang#803 (`[os.proc.fork]`): a child `os_fork` made, as the parent's
    /// handle for it — the next number, as a spawn's.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn adopt_forked(&mut self, pid: libc::pid_t) -> i64 {
        let h = self.children.len() as i64;
        self.children.push(Some(Kid::Forked(pid)));
        h
    }

    /// wolf-lang#803: in a forked child — the parent's children are not this
    /// process's (a wait on one would be `ECHILD`), so every slot is a
    /// tombstone: each handle answers `io` as a reaped one does, and the
    /// child's own children take the numbers after them. A spawned child's
    /// `Child` is dropped, which closes only this process's copies of what
    /// it held.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn fork_child_clear(&mut self) {
        for slot in &mut self.children {
            *slot = None;
        }
    }
}

/// What `os_spawn_job` asks of the child beyond its map (wolf-lang#636):
/// `group` -1 stay in this process's group, 0 lead a new one, > 0 join
/// that one; `tty` a descriptor whose terminal the child's group takes
/// as foreground; `defaults` the signal numbers set back to default
/// (0 slots unused). wolf-lang#1089: `session`, `os_spawn_session`'s — the child
/// leads a new session (`setsid`) first; `group` is -1 and `tty` none
/// beside it. wolf-lang#863: `dir`, `os_spawn_env`'s — a descriptor on the
/// directory the child starts in, `None` for this process's own.
#[derive(Clone, Copy, Debug)]
pub struct JobOpts {
    pub session: bool,
    pub group: i64,
    pub tty: Option<InheritFd>,
    pub defaults: [i32; 20],
    pub dir: Option<InheritFd>,
}

impl JobOpts {
    /// `os_spawn_fds`'s posture: no group, no terminal, no resets.
    pub const PLAIN: JobOpts = JobOpts {
        session: false,
        group: -1,
        tty: None,
        defaults: [0; 20],
        dir: None,
    };

    /// Whether every option is off.
    #[cfg(any(not(unix), all(target_os = "linux", target_env = "gnu")))]
    fn is_plain(&self) -> bool {
        !self.session
            && self.group == -1
            && self.tty.is_none()
            && self.dir.is_none()
            && self.defaults == [0; 20]
    }
}

/// One change to a child's environment: the name, and its value or `None`
/// for a removal.
pub type EnvChange<'a> = (&'a [u8], Option<&'a [u8]>);

/// A child's environment (wolf-lang#863, `[os.proc.env]`): this process's own,
/// or nothing when `empty`, with `changes` applied in order.
#[derive(Clone, Debug)]
pub struct ChildEnv<'a> {
    pub empty: bool,
    pub changes: Vec<EnvChange<'a>>,
}

impl ChildEnv<'_> {
    /// This process's environment as it stands.
    pub const INHERITED: ChildEnv<'static> = ChildEnv {
        empty: false,
        changes: Vec::new(),
    };

    /// This process's environment with `additions`.
    #[cfg(unix)]
    fn with<'a>(additions: &'a [(&'a str, &'a str)]) -> ChildEnv<'a> {
        ChildEnv {
            empty: false,
            changes: additions
                .iter()
                .map(|(k, v)| (k.as_bytes(), Some(v.as_bytes())))
                .collect(),
        }
    }
}

/// One entry of `os_spawn_env`'s list: `NAME=VALUE` sets, `NAME` alone
/// removes, and the value is everything after the first `=`. `None` for an
/// entry with no name or with a NUL (`invalid`).
pub fn env_change(entry: &[u8]) -> Option<EnvChange<'_>> {
    if entry.contains(&0) {
        return None;
    }
    let (name, value) = match entry.iter().position(|&b| b == b'=') {
        Some(i) => (&entry[..i], Some(&entry[i + 1..])),
        None => (entry, None),
    };
    (!name.is_empty()).then_some((name, value))
}

/// Run `f` with `SIGTTOU` blocked on the calling thread, then restore
/// the thread's mask (wolf-lang#636): a process outside the terminal's
/// foreground group may change the foreground or the mode only while
/// it blocks or ignores `SIGTTOU` (XBD 11.1.4), and blocking for the
/// call, on this thread only, changes nothing anyone else can see.
/// Async-signal-safe (`pthread_sigmask` and `f`'s own calls), so the
/// spawn hook uses it too.
#[cfg(unix)]
pub(crate) fn with_ttou_blocked(f: impl FnOnce() -> libc::c_int) -> libc::c_int {
    // SAFETY: zeroed sigsets filled by sigemptyset/sigaddset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        let r = f();
        let e = *errno_loc();
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        *errno_loc() = e;
        r
    }
}

#[cfg(all(unix, target_os = "linux"))]
unsafe fn errno_loc() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}
#[cfg(all(unix, not(target_os = "linux")))]
unsafe fn errno_loc() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

/// The OS descriptor type an inherit set carries (wolf-lang#240): a unix fd; on
/// windows the set is refused before it is read, so the type only has
/// to exist.
#[cfg(unix)]
pub type InheritFd = std::os::fd::RawFd;
#[cfg(not(unix))]
pub type InheritFd = i32;

/// The most descriptors one `os_spawn_with` hands over (wolf-lang#240): the
/// `pre_exec` hook stages the set on the stack, and no prefork server
/// hands a child more listeners than this.
pub const MAX_INHERIT: usize = 64;

/// wolf-lang#789: the fault signals this process ignores (the stack guard holds
/// the choice: `task::ignored_sent_faults`); none where the task layer,
/// and so the guard, is not built (FreeBSD, for now).
#[cfg(unix)]
pub(crate) fn ignored_faults() -> [libc::c_int; 2] {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::task::ignored_sent_faults()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        [0, 0]
    }
}

/// wolf-lang#789: the stack guard back on `faults` after a failed exec (nothing
/// where there is no guard).
#[cfg(unix)]
pub(crate) fn reinstall_faults(faults: [libc::c_int; 2]) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::task::reinstall_after_exec(faults);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = faults;
}

/// Error codes of the process family (lowering maps them to row tags,
/// coarsening any the call's row does not declare to `io`).
/// wolf-lang#715 (`[os.signal.disp]`, wolf-lang#423): a child starts with an
/// ignored `BROKEN_PIPE` still ignored, as `exec` leaves it. Rust's
/// `Command` sets `SIGPIPE` back to the default in every child it starts
/// (it assumes its own runtime ignored it, which a wolf program's never
/// did — measured: a native child of a program that ignored `SIGPIPE`
/// died of it), so when this process ignores `SIGPIPE` now the child
/// sets it ignored again, last, before it runs. Nothing is added when it
/// is not ignored: the common spawn keeps Rust's fast path.
pub(crate) fn keep_pipe_ignore(cmd: &mut Command) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: a read-only sigaction query into a zeroed struct.
        let ignored = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        };
        if ignored {
            // SAFETY: `signal` is async-signal-safe; constant arguments.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        // wolf-lang#789 (`[os.signal.disp.one]`): a fault meaning this process
        // ignores is held by the stack guard's handler, which the child's
        // exec resets to the default; the child sets it ignored instead.
        let faults = ignored_faults();
        let held = faults.iter().any(|&s| s != 0);
        if held {
            // SAFETY: `signal` is async-signal-safe; the numbers are copied.
            unsafe {
                cmd.pre_exec(move || {
                    for sig in faults {
                        if sig != 0 {
                            libc::signal(sig, libc::SIG_IGN);
                        }
                    }
                    Ok(())
                });
            }
        }
        ignored || held
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
        false
    }
}

// --------------------- wolf-lang#896: a hooked spawn execs, never execvp (#682) --
//
// `[os.proc.exec]`: "a file without the `#!` line the kernel needs is
// `io` (`ENOEXEC`): no machine re-runs it under `/bin/sh`." A spawn that
// installs a `pre_exec` hook (every non-empty descriptor map, every job
// spawn, a non-empty inherit set, and any spawn whose process ignores
// `SIGPIPE` or holds a fault ignored — [`keep_pipe_ignore`]) makes the
// standard library fork and exec the program with the C library's
// `execvp`, and `execvp(3)` documents that when `execve` answers
// `ENOEXEC` it runs the file under `/bin/sh` instead (t06 measured it at
// 0.2.34: a `#!`-less text file RAN through `os_spawn_fds(.., [1, 1])`,
// and `junk` got bash's own `cannot execute binary file`). So the hook's
// LAST step is the exec, made here: the program's candidates (the name
// as written when it holds `/`, else each `PATH` directory in order, as
// `execvp` searches them), `argv` and the child's whole environment are
// built in the parent, and the child walks the candidates with `execve`
// alone — `ENOENT`/`ENOTDIR` try the next, `EACCES` is remembered and the
// search goes on, anything else (`ENOEXEC` among them) is the spawn's
// error, which the standard library carries back to the parent. A name
// holding `/` is no search: its one `execve` error is the spawn's as it
// stands (#1283: a path through a regular file is `ENOTDIR`). A spawn
// with no hook keeps the standard library's `posix_spawn` path, which
// does not fall back on glibc (the empty-map rows were already `io`) but
// does on macOS, so off glibc every spawn ends with the hook
// ([`EXEC_ALWAYS_OURS`]).

/// wolf-lang#896 (#682): whether a spawn that needs no hook of its own still ends
/// with [`exec_last`]. A hookless `Command` is spawned with
/// `posix_spawn`, and the C libraries part on a `#!`-less file there:
/// glibc's answers `ENOEXEC` (t06 at 0.2.34 and wolf-lang#896's rows on a Linux host:
/// `spawn_fds[]` and `spawn` were `io`), macOS's runs it under
/// `/bin/sh` (CI run 39906953002, macos-latest: `./noshebang spawn: RAN
/// status 0`, `./junk spawn: RAN status 126`), and none other was
/// measured. So the exec is the hook's everywhere but glibc, which keeps
/// the cheaper `posix_spawn` it was measured on.
#[cfg(unix)]
pub(crate) const EXEC_ALWAYS_OURS: bool = !cfg!(all(target_os = "linux", target_env = "gnu"));

/// The exec a hooked spawn ends with: everything `execve` needs, made
/// before the fork so the child allocates nothing.
#[cfg(unix)]
pub(crate) struct ExecPlan {
    paths: Vec<std::ffi::CString>,
    /// The name held `/`: `paths` is that one file, not a `PATH` search.
    literal: bool,
    _argv: Vec<std::ffi::CString>,
    argp: Vec<*const libc::c_char>,
    _envs: Vec<std::ffi::CString>,
    envp: Vec<*const libc::c_char>,
}

// SAFETY: the pointers address the plan's own `CString`s, which never
// move once built (the `Vec`s of `CString` hold heap buffers) and live
// as long as the plan; the child reads them after `fork`, read-only.
#[cfg(unix)]
unsafe impl Send for ExecPlan {}
#[cfg(unix)]
unsafe impl Sync for ExecPlan {}

#[cfg(unix)]
impl ExecPlan {
    /// The plan for `exe` with `args` (argv[0] is `exe`, as
    /// `Command::new(exe)` makes it) and `child`'s environment. `None` for
    /// a NUL in any word: the standard library refuses that spawn itself,
    /// before any hook.
    pub(crate) fn new(exe: &str, args: &[&str], child: &ChildEnv<'_>) -> Option<ExecPlan> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let mut env: Vec<(Vec<u8>, Vec<u8>)> = if child.empty {
            Vec::new()
        } else {
            std::env::vars_os()
                .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
                .collect()
        };
        for &(k, v) in &child.changes {
            env.retain(|(ek, _)| ek.as_slice() != k);
            if let Some(v) = v {
                env.push((k.to_vec(), v.to_vec()));
            }
        }
        let search = env
            .iter()
            .find(|(k, _)| k.as_slice() == b"PATH")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| crate::exec::DEFAULT_PATH.as_bytes().to_vec());
        let literal = exe.contains('/');
        let mut paths = Vec::new();
        if literal {
            paths.push(CString::new(exe).ok()?);
        } else {
            for dir in search.split(|&b| b == b':') {
                let mut p = if dir.is_empty() {
                    b"./".to_vec()
                } else {
                    let mut d = dir.to_vec();
                    while d.len() > 1 && d.last() == Some(&b'/') {
                        d.pop();
                    }
                    d.push(b'/');
                    d
                };
                p.extend_from_slice(exe.as_bytes());
                paths.push(CString::new(p).ok()?);
            }
        }
        let argv: Vec<CString> = std::iter::once(exe)
            .chain(args.iter().copied())
            .map(|a| CString::new(a).ok())
            .collect::<Option<_>>()?;
        let envs: Vec<CString> = env
            .into_iter()
            .map(|(mut k, v)| {
                k.push(b'=');
                k.extend_from_slice(&v);
                CString::new(k).ok()
            })
            .collect::<Option<_>>()?;
        let mut argp: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
        argp.push(std::ptr::null());
        let mut envp: Vec<*const libc::c_char> = envs.iter().map(|c| c.as_ptr()).collect();
        envp.push(std::ptr::null());
        Some(ExecPlan {
            paths,
            literal,
            _argv: argv,
            argp,
            _envs: envs,
            envp,
        })
    }

    /// The program's path, for a plan of a name that holds `/`, and the
    /// two pointer arrays, alive as long as the plan.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub(crate) fn path(&self) -> *const libc::c_char {
        debug_assert!(self.literal, "one path, not a search");
        self.paths[0].as_ptr()
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub(crate) fn argv(&self) -> *const *mut libc::c_char {
        self.argp.as_ptr().cast()
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    pub(crate) fn envp(&self) -> *const *mut libc::c_char {
        self.envp.as_ptr().cast()
    }

    /// In the child, after `fork`: `execve` each candidate in turn.
    /// Returns only on failure, with the error the spawn answers. Only
    /// async-signal-safe calls (`execve`, the `errno` read) over arrays
    /// built before the fork.
    #[cfg(not(target_os = "linux"))]
    fn exec(&self) -> std::io::Error {
        // SAFETY: NUL-terminated strings and NULL-terminated pointer
        // arrays, all the plan's own and alive.
        std::io::Error::from_raw_os_error(self.run_with(|path, argv, envp| unsafe {
            libc::execve(path, argv, envp);
            *errno_loc()
        }))
    }

    /// Hand each candidate, the words and the environment to `exec`, which
    /// returns only on failure, with the host's number; the number the start
    /// answers. No allocation and no panic: a child that borrows this memory
    /// runs it (`crate::borrowed_start`).
    pub(crate) fn run_with(
        &self,
        exec: impl Fn(
            *const libc::c_char,
            *const *const libc::c_char,
            *const *const libc::c_char,
        ) -> libc::c_int,
    ) -> libc::c_int {
        let mut denied = false;
        for p in &self.paths {
            let e = exec(p.as_ptr(), self.argp.as_ptr(), self.envp.as_ptr());
            // #1283: a literal path's error stands; only a search skips.
            if self.literal {
                return e;
            }
            match e {
                libc::ENOENT | libc::ENOTDIR => {}
                libc::EACCES => denied = true,
                _ => return e,
            }
        }
        if denied { libc::EACCES } else { libc::ENOENT }
    }
}

/// Make `plan`'s exec the LAST step of `cmd`'s hooks: registered after
/// every other `pre_exec`, so the descriptors, the group, the terminal
/// and the dispositions are in place when it runs, and the standard
/// library's own exec is never reached (it runs only when this returns
/// an error, which it reports instead).
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn exec_last(cmd: &mut Command, plan: ExecPlan) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the hook calls only `execve` and reads `errno` over the
    // plan's prepared arrays — the async-signal-safe `pre_exec` contract.
    unsafe {
        cmd.pre_exec(move || Err(plan.exec()));
    }
}

/// `exec_last` for a spawn that has placed descriptors: a failure goes to
/// `report`, an [`ExecStatus`]'s, and the child ends there.
#[cfg(all(unix, not(target_os = "linux")))]
fn exec_last_telling(cmd: &mut Command, plan: ExecPlan, report: InheritFd) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: as `exec_last`'s, with a `write` and an `_exit`.
    unsafe {
        cmd.pre_exec(move || {
            ExecStatus::fail_with(report, &plan.exec());
        });
    }
}

/// How a child whose descriptors are being placed says that it could not
/// start its program (wolf-lang#1566). The standard library has a pipe for
/// this, but at a number it does not tell: a map that names that number
/// puts the caller's file in the pipe's place, so the message goes to the
/// file, and the parent reads the end of the pipe, which is what a success
/// looks like. So such a child never reports through the library: this pipe
/// is at a number the map does not name, whichever numbers it names, and
/// closes by itself when the exec succeeds.
#[cfg(all(unix, not(target_os = "linux")))]
struct ExecStatus {
    from_child: std::io::PipeReader,
    to_parent: std::os::fd::OwnedFd,
}

#[cfg(all(unix, not(target_os = "linux")))]
impl ExecStatus {
    /// A pipe whose writing end is at none of the numbers in `named`.
    fn clear_of(named: &[InheritFd]) -> std::io::Result<ExecStatus> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let (from_child, low) = std::io::pipe()?;
        // SAFETY: a copy of a descriptor this function holds, owned below.
        let fd = unsafe { dup_clear_of(low.as_raw_fd(), named) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the copy just made, held by nothing else.
        let to_parent = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(ExecStatus {
            from_child,
            to_parent,
        })
    }

    fn write_end(&self) -> InheritFd {
        use std::os::fd::AsRawFd as _;
        self.to_parent.as_raw_fd()
    }

    /// In the child: report `errno` and end.
    fn fail(report: InheritFd) -> ! {
        Self::fail_with(report, &std::io::Error::last_os_error())
    }

    /// In the child: report `e` and end, with no handler and no buffer of
    /// the parent's run. Four bytes into an empty pipe are written whole.
    fn fail_with(report: InheritFd, e: &std::io::Error) -> ! {
        let word = e.raw_os_error().unwrap_or(libc::EINVAL).to_ne_bytes();
        // SAFETY: async-signal-safe calls over a word on this stack.
        unsafe {
            while libc::write(report, word.as_ptr().cast(), word.len()) < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {}
            libc::_exit(1)
        }
    }

    /// In the parent, once the library has its child: that child, or, when
    /// it said why it could not start the program, the reason, and the
    /// child is reaped.
    fn read(self, mut child: std::process::Child) -> std::io::Result<std::process::Child> {
        use std::io::Read as _;
        let ExecStatus {
            mut from_child,
            to_parent,
        } = self;
        drop(to_parent);
        let mut word = [0u8; 4];
        match from_child.read_exact(&mut word) {
            Err(_) => Ok(child),
            Ok(()) => {
                let _ = child.wait();
                Err(std::io::Error::from_raw_os_error(i32::from_ne_bytes(word)))
            }
        }
    }
}

/// A copy of `fd`, close-on-exec, at the lowest free number from 3 up that
/// `named` does not hold, or -1 with `errno` when there is none. Not simply
/// above the highest one named: a process whose descriptor limit is that
/// number has nothing there. `fcntl` and `close` alone, so the forked child
/// calls it too.
///
/// # Safety
///
/// Plain descriptor calls; the copy is the caller's to close.
#[cfg(unix)]
pub(crate) unsafe fn dup_clear_of(fd: InheritFd, named: &[InheritFd]) -> InheritFd {
    let mut from = 3;
    loop {
        // SAFETY: the caller's contract.
        let at = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, from) };
        if at < 0 || !named.contains(&at) {
            return at;
        }
        // SAFETY: the copy just made.
        unsafe { libc::close(at) };
        from = at + 1;
    }
}

pub mod proc_code {
    pub const OK: i64 = 0;
    pub const NOT_FOUND: i64 = 1;
    pub const DENIED: i64 = 2;
    pub const SIGNAL: i64 = 3;
    pub const IO: i64 = 4;
    /// wolf-lang#240 (#235): an inherit set on a host whose runtime does not
    /// hand descriptors across a spawn (windows at this pin) — refused
    /// BY NAME, declared only by `os_spawn_with`.
    pub const UNSUPPORTED: i64 = 5;
    /// `[os.proc.fds]`: a descriptor map that is not one — an
    /// odd length, a target outside `0..=MAX_FD_TARGET`, a target named
    /// twice, a source below -1, more than [`super::MAX_FD_PAIRS`]
    /// pairs — decided before any handle is read or child made.
    /// Declared only by `os_spawn_fds`.
    pub const INVALID: i64 = 6;
    /// wolf-lang#803 (`[os.proc.fork]`): a fork asked of a process
    /// whose other tasks are live, or from a task — the protocol's rule,
    /// decided before the host is asked. Declared only by `os_fork`.
    pub const BUSY: i64 = 7;
    /// wolf-lang#858 (`[os.hostname]`): a node name that is not UTF-8,
    /// never decoded lossily. Declared only by `os_hostname`.
    pub const UTF8: i64 = 8;
}

/// The most `(target, source)` pairs one `os_spawn_fds` places:
/// the `pre_exec` hook keeps the map on the stack.
pub const MAX_FD_PAIRS: usize = 64;

/// The highest descriptor number a map may name in the child.
/// POSIX guarantees a process at least 20 descriptors and every tier-1
/// unix allows far more; 255 is room for any shell's `N>&M`.
pub const MAX_FD_TARGET: i64 = 255;

/// `os_spawn_fds`'s map, read and checked before anything else happens
/// (`[os.proc.fds]`): the flat `[target, source, …]` list as
/// `(target, source)` pairs, `source` `None` for `-1` (closed in the
/// child). `Err("invalid")` for a list that is not a map: an odd
/// length, a target outside `0..=MAX_FD_TARGET`, a repeated target, a
/// source below `-1`, more than [`MAX_FD_PAIRS`] pairs. The checked
/// machine's `os_spawn_fds` applies the same rules in the same order.
pub fn map_of(flat: &[i64]) -> Result<Vec<(i64, Option<i64>)>, ProcErr> {
    if !flat.len().is_multiple_of(2) || flat.len() / 2 > MAX_FD_PAIRS {
        return Err("invalid");
    }
    let mut out: Vec<(i64, Option<i64>)> = Vec::with_capacity(flat.len() / 2);
    for pair in flat.chunks_exact(2) {
        let (t, s) = (pair[0], pair[1]);
        if !(0..=MAX_FD_TARGET).contains(&t) || s < -1 || out.iter().any(|&(u, _)| u == t) {
            return Err("invalid");
        }
        out.push((t, (s >= 0).then_some(s)));
    }
    Ok(out)
}

/// One source of a map as a descriptor of the caller's own, held until the
/// spawn or the exec returns, so a handle another task closes meanwhile
/// cannot have its number reused under the map (`[os.proc.fds]`): a file
/// handle's duplicate, or, with bit 61 set ([`crate::ready::NET`]), a net
/// handle's. The two tables number their handles apart, so the bit is what
/// tells file 3 from socket 3. `None` is a closed or forged handle (`io`).
pub(crate) fn source_of(h: i64) -> Option<std::fs::File> {
    #[cfg(unix)]
    if h & crate::ready::NET != 0 {
        return crate::net::dup_to_hand_on(h & !crate::ready::NET).map(std::fs::File::from);
    }
    crate::fs::dup_of(h)
}

/// `os_wait_poll`'s stop (wolf-lang#771, `[os.proc.poll]`): `256 + N` for a child
/// stopped by host signal N — above every exit code (0..255) and apart
/// from every end by signal (`-N`), so no status means two things.
pub const STOPPED: i64 = 256;

/// wolf-lang#789 (wolf-lang#785, `[os.proc.status]`): an end by host signal N with
/// a core dumped is `-(CORE + N)` — below every end without one (`-N`,
/// N at most 64), the stop range's mirror. `|status| & 255` is N for
/// every signal status, and `(128 - status) & 255`, a shell's exit
/// status for the end, is `128 + N` either way.
pub const CORE: i64 = 256;

/// The status of an end by `sig`: `-N`, or `-(CORE + N)` with a core.
pub fn signal_status(sig: i32, core: bool) -> i64 {
    let n = i64::from(sig);
    if core { -(CORE + n) } else { -n }
}

/// The process-wide child table behind the shim trio — the fs
/// `FILES`/net `NET` precedent.
static CHILDREN: Mutex<ChildTable> = Mutex::new(ChildTable::new());

fn children() -> std::sync::MutexGuard<'static, ChildTable> {
    CHILDREN.lock().unwrap_or_else(|p| p.into_inner())
}

/// wolf-lang#803 (`[os.proc.fork]`): the parent's handle for a forked child.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn adopt_forked(pid: libc::pid_t) -> i64 {
    children().adopt_forked(pid)
}

/// wolf-lang#803: the child's table, every slot a tombstone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fork_child_clear() {
    children().fork_child_clear();
}

/// A row tag as its wire code ([`proc_code`]).
fn proc_code_of_tag(tag: ProcErr) -> i64 {
    match tag {
        "not_found" => proc_code::NOT_FOUND,
        "denied" => proc_code::DENIED,
        "signal" => proc_code::SIGNAL,
        "unsupported" => proc_code::UNSUPPORTED,
        "invalid" => proc_code::INVALID,
        _ => proc_code::IO,
    }
}

/// `os_spawn_with(exe: str, args: List[str], inherit: List[int]) -> int
/// ! {unsupported, not_found, denied, io}` (wolf-lang#240, #235,
/// `[os.proc.inherit]`) — the child's handle (>= 0), or `-code`.
/// `inherit` holds this process's NET handles; the shim maps each to
/// its OS descriptor first ([`crate::net::raw_fds_of`]) and a forged
/// or closed one is the `io` code with no child spawned. A header of
/// the wrong element width (FFI-only) is `io` too.
///
/// # Safety
///
/// `ep`/`el` a valid str pair; `args` a live `List[str]` header;
/// `inherit` a live `List[int]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn_with(ep: i64, el: i64, args: i64, inherit: i64) -> i64 {
    // wolf-lang#896 (#682): the family keeps the program step's host number.
    crate::fs::os_error_clear();
    let exe = unsafe { view(ep, el) };
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(args) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let Some(handles) = (unsafe { crate::list::i64_elems(inherit) }) else {
        return -proc_code::IO;
    };
    #[cfg(unix)]
    let fds: Vec<InheritFd> = match crate::net::raw_fds_of(handles) {
        Some(f) => f,
        None => return -proc_code::IO,
    };
    #[cfg(not(unix))]
    let fds: Vec<InheritFd> = handles.iter().map(|_| -1).collect();
    match children().spawn_with(exe, &argv, &fds) {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `os_spawn_fds(exe: str, args: List[str], map: List[int]) -> int !
/// {denied, invalid, io, not_found, unsupported}`
/// (`[os.proc.fds]`) — the child's handle (>= 0), or `-code`. The map is
/// read in a fixed order, so a caller can tell from the code how far
/// the call got: its SHAPE first (`invalid`, [`map_of`]), then the HOST
/// (windows: a non-empty map is `unsupported`), then every SOURCE handle
/// (`io` for a closed or forged one — each is duplicated here and held
/// until the spawn returns), and only then the program (`not_found`,
/// `denied`, `io`). Nothing before the last step makes a child.
///
/// # Safety
///
/// `ep`/`el` a valid str pair; `args` a live `List[str]` header; `map`
/// a live `List[int]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn_fds(ep: i64, el: i64, args: i64, map: i64) -> i64 {
    // wolf-lang#896 (#682): the family keeps the program step's host number.
    crate::fs::os_error_clear();
    let exe = unsafe { view(ep, el) };
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(args) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let Some(flat) = (unsafe { crate::list::i64_elems(map) }) else {
        return -proc_code::IO;
    };
    let entries = match map_of(flat) {
        Ok(m) => m,
        Err(t) => return -proc_code_of_tag(t),
    };
    if cfg!(not(unix)) && !entries.is_empty() {
        return -proc_code::UNSUPPORTED;
    }
    // Each source duplicated and HELD: the files live until the spawn
    // returns, so the numbers the child's hook reads cannot be closed
    // and reused by another task in between.
    let mut held: Vec<std::fs::File> = Vec::with_capacity(entries.len());
    let mut placed: Vec<(InheritFd, Option<InheritFd>)> = Vec::with_capacity(entries.len());
    for &(t, s) in &entries {
        let src = match s {
            None => None,
            Some(h) => match source_of(h) {
                None => return -proc_code::IO,
                Some(f) => {
                    let fd = raw_of(&f);
                    held.push(f);
                    Some(fd)
                }
            },
        };
        placed.push((t as InheritFd, src));
    }
    let r = children().spawn_fds(exe, &argv, &placed);
    drop(held);
    match r {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `os_spawn_job(exe: str, args: List[str], map: List[int], group: int,
/// tty: int, defaults: int) -> int ! {denied, invalid, io, not_found,
/// unsupported}` (wolf-lang#636, `[os.proc.job]`) — the child's handle (>= 0),
/// or `-code`. Read in a fixed order, as `os_spawn_fds` reads its map:
/// the SHAPE (`invalid`: a bad map, `group` below -1, `tty` below -1,
/// a `defaults` bit outside the meanings), then the HOST (windows: any
/// option on, or a non-empty map, is `unsupported`), then the `tty`
/// handle (`io` unless it is an open terminal) and every map source
/// (`io`), and only then the program. With every option off this is
/// `os_spawn_fds`.
///
/// # Safety
///
/// `ep`/`el` a valid str pair; `args` a live `List[str]` header; `map`
/// a live `List[int]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn_job(
    ep: i64,
    el: i64,
    args: i64,
    map: i64,
    group: i64,
    tty: i64,
    defaults: i64,
) -> i64 {
    // wolf-lang#896 (#682): the family keeps the program step's host number.
    crate::fs::os_error_clear();
    let exe = unsafe { view(ep, el) };
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(args) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let Some(flat) = (unsafe { crate::list::i64_elems(map) }) else {
        return -proc_code::IO;
    };
    let entries = match map_of(flat) {
        Ok(m) => m,
        Err(t) => return -proc_code_of_tag(t),
    };
    if group < -1 || tty < -1 || defaults < 0 || defaults & !SIGNAL_MEANINGS != 0 {
        return -proc_code::INVALID;
    }
    let plain = group == -1 && tty == -1 && defaults == 0;
    if cfg!(not(unix)) && !(plain && entries.is_empty()) {
        return -proc_code::UNSUPPORTED;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let sigs = crate::signal::signals_of(defaults);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let sigs = {
        if defaults != 0 {
            return -proc_code::UNSUPPORTED;
        }
        [0i32; 20]
    };
    let mut held: Vec<std::fs::File> = Vec::with_capacity(entries.len() + 1);
    let mut tty_fd: Option<InheritFd> = None;
    if tty >= 0 {
        if crate::fs::is_terminal(tty) != Some(true) {
            return -proc_code::IO;
        }
        match crate::fs::dup_of(tty) {
            None => return -proc_code::IO,
            Some(f) => {
                tty_fd = Some(raw_of(&f));
                held.push(f);
            }
        }
    }
    let mut placed: Vec<(InheritFd, Option<InheritFd>)> = Vec::with_capacity(entries.len());
    for &(t, s) in &entries {
        let src = match s {
            None => None,
            Some(h) => match source_of(h) {
                None => return -proc_code::IO,
                Some(f) => {
                    let fd = raw_of(&f);
                    held.push(f);
                    Some(fd)
                }
            },
        };
        placed.push((t as InheritFd, src));
    }
    let opts = JobOpts {
        session: false,
        group,
        tty: tty_fd,
        defaults: sigs,
        dir: None,
    };
    let r = if plain {
        children().spawn_fds(exe, &argv, &placed)
    } else {
        children().spawn_job(exe, &argv, &placed, &opts)
    };
    drop(held);
    match r {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `os_spawn_session(exe: str, args: List[str], map: List[int], defaults:
/// int) -> int ! {denied, invalid, io, not_found, unsupported}` (wolf-lang#1089,
/// `[os.proc.session]`) — `os_spawn_job` with the child leading a new
/// session first, in place of the group and the terminal: its session,
/// group and process ids one number, no controlling terminal. Read in
/// `os_spawn_job`'s order: the SHAPE (`invalid`: a bad map, a `defaults`
/// bit outside the meanings), the HOST (windows: `unsupported`, always),
/// every map source (`io`), then the program. Nothing of the parent's
/// moves, and there is no parent-side repeat: no process may put another
/// into a session, and the spawn returns only after the child's exec.
///
/// # Safety
///
/// `ep`/`el` a valid str pair; `args` a live `List[str]` header; `map`
/// a live `List[int]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn_session(
    ep: i64,
    el: i64,
    args: i64,
    map: i64,
    defaults: i64,
) -> i64 {
    crate::fs::os_error_clear();
    let exe = unsafe { view(ep, el) };
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(args) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let Some(flat) = (unsafe { crate::list::i64_elems(map) }) else {
        return -proc_code::IO;
    };
    let entries = match map_of(flat) {
        Ok(m) => m,
        Err(t) => return -proc_code_of_tag(t),
    };
    if defaults < 0 || defaults & !SIGNAL_MEANINGS != 0 {
        return -proc_code::INVALID;
    }
    if cfg!(not(unix)) {
        // windows has no sessions of this kind.
        return -proc_code::UNSUPPORTED;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let sigs = crate::signal::signals_of(defaults);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let sigs = {
        if defaults != 0 {
            return -proc_code::UNSUPPORTED;
        }
        [0i32; 20]
    };
    let mut held: Vec<std::fs::File> = Vec::with_capacity(entries.len());
    let mut placed: Vec<(InheritFd, Option<InheritFd>)> = Vec::with_capacity(entries.len());
    for &(t, s) in &entries {
        let src = match s {
            None => None,
            Some(h) => match source_of(h) {
                None => return -proc_code::IO,
                Some(f) => {
                    let fd = raw_of(&f);
                    held.push(f);
                    Some(fd)
                }
            },
        };
        placed.push((t as InheritFd, src));
    }
    let opts = JobOpts {
        session: true,
        group: -1,
        tty: None,
        defaults: sigs,
        dir: None,
    };
    let r = children().spawn_job(exe, &argv, &placed, &opts);
    drop(held);
    match r {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `how`'s bits (`[os.proc.env]`): start from an empty environment, and
/// lead a new session.
const HOW_EMPTY: i64 = 1;
const HOW_SESSION: i64 = 2;

/// `os_spawn_env(exe: str, args: List[str], env: List[List[byte]], how:
/// int, dir: int, map: List[int], group: int, tty: int, defaults: int) ->
/// int ! {denied, invalid, io, not_found, unsupported}` (wolf-lang#863,
/// `[os.proc.env]`) — `os_spawn_job` with an environment and a starting
/// directory for this child alone: its handle (>= 0), or `-code`. Read in
/// the family's order: the SHAPE (`invalid`: an entry [`env_change`]
/// refuses, a `how` outside 0..3, a session beside a group or a terminal,
/// a `dir` below -1, and `os_spawn_job`'s own), the HOST (windows: all but
/// the environment, and an entry that is not UTF-8, `unsupported`), the
/// terminal, the directory (`io`; an open file that is no directory is
/// `invalid` with `ENOTDIR`) and the map's sources, then the program.
///
/// # Safety
///
/// `ep`/`el` a valid str pair; `args` a live `List[str]` header; `env` a
/// live `List[List[byte]]` header whose elements are live `List[byte]`
/// headers; `map` a live `List[int]` header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn_env(
    ep: i64,
    el: i64,
    args: i64,
    env: i64,
    how: i64,
    dir: i64,
    map: i64,
    group: i64,
    tty: i64,
    defaults: i64,
) -> i64 {
    crate::fs::os_error_clear();
    let exe = unsafe { view(ep, el) };
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(args) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let Some(heads) = (unsafe { crate::list::i64_elems(env) }) else {
        return -proc_code::IO;
    };
    let mut changes = Vec::with_capacity(heads.len());
    for &h in heads {
        if h == 0 {
            return -proc_code::IO;
        }
        let Some(entry) = (unsafe { crate::list::u8_elems(h) }) else {
            return -proc_code::IO;
        };
        let Some(change) = env_change(entry) else {
            return -proc_code::INVALID;
        };
        changes.push(change);
    }
    let child = ChildEnv {
        empty: how & HOW_EMPTY != 0,
        changes,
    };
    let Some(flat) = (unsafe { crate::list::i64_elems(map) }) else {
        return -proc_code::IO;
    };
    let entries = match map_of(flat) {
        Ok(m) => m,
        Err(t) => return -proc_code_of_tag(t),
    };
    let session = how & HOW_SESSION != 0;
    if how & !(HOW_EMPTY | HOW_SESSION) != 0
        || (session && (group != -1 || tty != -1))
        || dir < -1
        || group < -1
        || tty < -1
        || defaults < 0
        || defaults & !SIGNAL_MEANINGS != 0
    {
        return -proc_code::INVALID;
    }
    let plain = !session && dir == -1 && group == -1 && tty == -1 && defaults == 0;
    if cfg!(not(unix)) && !(plain && entries.is_empty()) {
        return -proc_code::UNSUPPORTED;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let sigs = crate::signal::signals_of(defaults);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let sigs = {
        if defaults != 0 {
            return -proc_code::UNSUPPORTED;
        }
        [0i32; 20]
    };
    // Every descriptor the child's hook reads is a duplicate held until the
    // spawn returns, as `os_spawn_fds` holds its sources.
    let mut held: Vec<std::fs::File> = Vec::with_capacity(entries.len() + 2);
    let mut tty_fd: Option<InheritFd> = None;
    if tty >= 0 {
        if crate::fs::is_terminal(tty) != Some(true) {
            return -proc_code::IO;
        }
        match crate::fs::dup_of(tty) {
            None => return -proc_code::IO,
            Some(f) => {
                tty_fd = Some(raw_of(&f));
                held.push(f);
            }
        }
    }
    let mut dir_fd: Option<InheritFd> = None;
    if dir >= 0 {
        let Some(f) = crate::fs::dup_of(dir) else {
            return -proc_code::IO;
        };
        match f.metadata() {
            Err(e) => {
                crate::fs::os_error_record(&e);
                return -proc_code::IO;
            }
            Ok(m) if !m.is_dir() => {
                #[cfg(unix)]
                crate::fs::os_error_set(i64::from(libc::ENOTDIR));
                return -proc_code::INVALID;
            }
            Ok(_) => {}
        }
        dir_fd = Some(raw_of(&f));
        held.push(f);
    }
    let mut placed: Vec<(InheritFd, Option<InheritFd>)> = Vec::with_capacity(entries.len());
    for &(t, s) in &entries {
        let src = match s {
            None => None,
            Some(h) => match source_of(h) {
                None => return -proc_code::IO,
                Some(f) => {
                    let fd = raw_of(&f);
                    held.push(f);
                    Some(fd)
                }
            },
        };
        placed.push((t as InheritFd, src));
    }
    let opts = JobOpts {
        session,
        group,
        tty: tty_fd,
        defaults: sigs,
        dir: dir_fd,
    };
    let r = children().spawn_env(exe, &argv, &placed, &opts, &child);
    drop(held);
    match r {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// The meaning bits a spawn's `defaults` may name (wolf-lang#636) — the signal
/// module's `LISTENABLE` (wolf-lang#715: twenty catchable signals; `KILL`,
/// `STOP` and the fault signals cannot be put back to a default they
/// never left), restated here because that module is platform-gated.
const SIGNAL_MEANINGS: i64 = (1 << 20) - 1;

/// `os_pid() -> int` (wolf-lang#715, #141, `[os.proc.self]`) — this process's
/// id. Every host has one (windows: the process id std reads).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_pid() -> i64 {
    i64::from(std::process::id())
}

/// `os_ppid() -> int ! {unsupported}` (wolf-lang#715, #141, `[os.proc.self]`) —
/// the parent's process id now (`getppid`: a process whose parent ended
/// answers the id of the process that adopted it), or `-UNSUPPORTED` on
/// a host with no such call (windows).
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_ppid() -> i64 {
    #[cfg(unix)]
    {
        // SAFETY: getppid takes nothing and cannot fail.
        i64::from(unsafe { libc::getppid() })
    }
    #[cfg(not(unix))]
    {
        -proc_code::UNSUPPORTED
    }
}

/// `os_proc_pid(h) -> int ! {io}` (wolf-lang#636) — the child's process id (> 0)
/// or `-IO`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_proc_pid(h: i64) -> i64 {
    match children().pid(h) {
        Ok(p) => p,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `os_wait_status(h) -> int ! {io}` (wolf-lang#636, `[os.proc.status]`) — waits
/// and REAPS as `os_wait` does; the status (an exit code, or `-N` for a
/// death by signal N) through `out` on code 0.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
unsafe fn __wolf_rt_os_wait_status_parks(h: i64, out: i64) -> i64 {
    match children().wait_status(h, false) {
        Ok(st) => {
            unsafe { write_word(out, st) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_wait_status_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_os_wait_status_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait_status(h: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_os_wait_status_parks(h, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_wait_poll() -> (int, int) ! {io}` (wolf-lang#771, wolf-lang#680,
/// `[os.proc.poll]`) — never blocks: `(h, status)` for the first child
/// of the table that ended or stopped since it was last looked at, or
/// `(-1, n)` with `n` the children still live, through `out` on code 0.
/// The table is taken as every process call takes it; a blocking
/// `os_wait` or `os_wait_status` on another task holds it until its child
/// ends (the trade [`__wolf_rt_os_wait`] records).
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait_poll(out: i64) -> i64 {
    match children().poll(false) {
        Ok((h, st)) => {
            unsafe { write_pair(out, h, st) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// `os_wait_status_core(h: int) -> int ! {io}` (wolf-lang#789, wolf-lang#785,
/// `[os.proc.status]`) — `os_wait_status`, with a core
/// the host wrote for the child answered as `-(256 + N)`.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
unsafe fn __wolf_rt_os_wait_status_core_parks(h: i64, out: i64) -> i64 {
    match children().wait_status(h, true) {
        Ok(st) => {
            unsafe { write_word(out, st) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_wait_status_core_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_os_wait_status_core_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait_status_core(h: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_os_wait_status_core_parks(h, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_wait_poll_core() -> (int, int) ! {io}` (wolf-lang#789,
/// `[os.proc.poll]`) — `os_wait_poll`, with an end that dumped core
/// answered as `-(256 + N)`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait_poll_core(out: i64) -> i64 {
    match children().poll(true) {
        Ok((h, st)) => {
            unsafe { write_pair(out, h, st) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// wolf-lang#1153: every child of this process, live or ended and
/// unreaped, from each thread's `/proc/self/task/<tid>/children` (a
/// child belongs to the thread that started it, and an adopted one to a
/// live thread of the subreaper). A thread that ended since the list was
/// read is skipped; no readable list at all is `io`.
#[cfg(target_os = "linux")]
fn own_children() -> Result<Vec<libc::pid_t>, ProcErr> {
    let tasks = match std::fs::read_dir("/proc/self/task") {
        Ok(t) => t,
        Err(e) => {
            crate::fs::os_error_record(&e);
            return Err("io");
        }
    };
    let mut pids = Vec::new();
    let mut read = 0;
    for t in tasks.flatten() {
        match std::fs::read_to_string(t.path().join("children")) {
            Ok(text) => {
                read += 1;
                for w in text.split_ascii_whitespace() {
                    if let Ok(pid) = w.parse::<libc::pid_t>()
                        && !pids.contains(&pid)
                    {
                        pids.push(pid);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                crate::fs::os_error_record(&e);
                return Err("io");
            }
        }
    }
    if read == 0 {
        crate::fs::os_error_record(&std::io::Error::from(std::io::ErrorKind::NotFound));
        return Err("io");
    }
    Ok(pids)
}

/// wolf-lang#1153 (`[os.proc.subreaper]`): the child-subreaper attribute.
/// A kernel without it answers `EINVAL`, which is `unsupported`.
#[cfg(target_os = "linux")]
fn subreaper() -> Result<bool, ProcErr> {
    let mut v: libc::c_int = 0;
    // SAFETY: PR_GET_CHILD_SUBREAPER writes one int through the pointer.
    let r = unsafe {
        libc::prctl(
            libc::PR_GET_CHILD_SUBREAPER,
            &mut v as *mut libc::c_int as libc::c_ulong,
            0,
            0,
            0,
        )
    };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        crate::fs::os_error_record(&e);
        return Err(if e.raw_os_error() == Some(libc::EINVAL) {
            "unsupported"
        } else {
            "io"
        });
    }
    Ok(v != 0)
}

/// wolf-lang#1153: set the attribute, answering the previous value;
/// `EINVAL` is `unsupported`, `EPERM` `denied`.
#[cfg(target_os = "linux")]
fn subreaper_set(on: bool) -> Result<bool, ProcErr> {
    let prev = subreaper()?;
    // SAFETY: PR_SET_CHILD_SUBREAPER takes the flag by value.
    let r = unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            libc::c_ulong::from(on),
            0,
            0,
            0,
        )
    };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        crate::fs::os_error_record(&e);
        return Err(match e.raw_os_error() {
            Some(libc::EINVAL) => "unsupported",
            Some(libc::EPERM) => "denied",
            _ => "io",
        });
    }
    Ok(prev)
}

/// `os_subreaper_set(on: bool) -> bool ! {unsupported, denied, io}`
/// (wolf-lang#1153, `[os.proc.subreaper]`) — mark this process a child
/// subreaper (or clear the mark), the previous value through `out` on
/// code 0. Off linux `unsupported`, nothing set.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_subreaper_set(on: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    #[cfg(target_os = "linux")]
    let r = subreaper_set(on != 0);
    #[cfg(not(target_os = "linux"))]
    let r: Result<bool, ProcErr> = {
        let _ = on;
        Err("unsupported")
    };
    match r {
        Ok(prev) => {
            unsafe { write_word(out, i64::from(prev)) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// `os_subreaper() -> bool ! {unsupported, io}` (wolf-lang#1153,
/// `[os.proc.subreaper]`) — whether this process is a child subreaper,
/// through `out` on code 0. Off linux `unsupported`.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_subreaper(out: i64) -> i64 {
    crate::fs::os_error_clear();
    #[cfg(target_os = "linux")]
    let r = subreaper();
    #[cfg(not(target_os = "linux"))]
    let r: Result<bool, ProcErr> = Err("unsupported");
    match r {
        Ok(on) => {
            unsafe { write_word(out, i64::from(on)) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// `os_wait_adopted_poll() -> (int, int) ! {unsupported, io}`
/// (wolf-lang#1153, `[os.proc.poll.adopted]`) — never waits: `(pid,
/// status)` for an ended child the table does not hold, reaped, or `(0,
/// 0)` ([`ChildTable::poll_adopted`]), through `out` on code 0. Off linux
/// `unsupported`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait_adopted_poll(out: i64) -> i64 {
    crate::fs::os_error_clear();
    #[cfg(target_os = "linux")]
    let r = children().poll_adopted();
    #[cfg(not(target_os = "linux"))]
    let r: Result<(i64, i64), ProcErr> = Err("unsupported");
    match r {
        Ok((pid, st)) => {
            unsafe { write_pair(out, pid, st) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

#[cfg(unix)]
fn raw_of(f: &std::fs::File) -> InheritFd {
    use std::os::fd::AsRawFd as _;
    f.as_raw_fd()
}

#[cfg(not(unix))]
fn raw_of(_f: &std::fs::File) -> InheritFd {
    -1
}

/// `os_pipe() -> (int, int) ! {io}` (`[os.proc.pipe]`) — a pipe's
/// read end and write end, as two fs handles (3 and up), written
/// through `out` (16 bytes) on code 0. Both ends are close-on-exec, as
/// every runtime descriptor is: a child receives one only through an
/// `os_spawn_fds` map. `io` (1) is a host that cannot make one (the
/// descriptor limit).
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_pipe(out: i64) -> i64 {
    let Ok((r, w)) = std::io::pipe() else {
        return 1;
    };
    #[cfg(unix)]
    let (rf, wf) = (
        std::fs::File::from(std::os::fd::OwnedFd::from(r)),
        std::fs::File::from(std::os::fd::OwnedFd::from(w)),
    );
    #[cfg(windows)]
    let (rf, wf) = (
        std::fs::File::from(std::os::windows::io::OwnedHandle::from(r)),
        std::fs::File::from(std::os::windows::io::OwnedHandle::from(w)),
    );
    let rh = crate::fs::mint_file(rf);
    let wh = crate::fs::mint_file(wf);
    unsafe { write_pair(out, rh, wh) };
    0
}

/// `os_chdir(path) -> () ! {denied, io, not_found}`
/// (`[os.fs.chdir]`) — the process's working directory becomes `path`,
/// resolved against the current one when relative. Codes: 0 ok, 1
/// `not_found`, 2 `denied`, 3 `io` (a path that names a file, and every
/// other host failure).
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_chdir(pp: i64, pl: i64) -> i64 {
    let path = unsafe { view(pp, pl) };
    match std::env::set_current_dir(path) {
        Ok(()) => 0,
        Err(e) => match e.kind() {
            std::io::ErrorKind::NotFound => 1,
            std::io::ErrorKind::PermissionDenied => 2,
            _ => 3,
        },
    }
}

/// `os_isatty(fd) -> bool ! {io}` (`[os.fs.isatty]`) — whether
/// the handle names a terminal: 0..2 the standard streams, 3 and up
/// the table. The answer (0 or 1) goes through `out` on code 0; a
/// closed or forged handle is code 1 (`io`).
///
/// # Safety
///
/// `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_isatty(fd: i64, out: i64) -> i64 {
    match crate::fs::is_terminal(fd) {
        None => 1,
        Some(t) => {
            unsafe { write_word(out, i64::from(t)) };
            0
        }
    }
}

/// `os_spawn(argv: List[str]) -> int ! {not_found, denied, io}` — the
/// child's handle (>= 0), or `-code` (the `fs_open` convention). The
/// argv arrives as one list header whose 16-byte elements are str
/// pairs; a header of the wrong element width (unreachable from
/// compiled code — sema types the argument) is the `io` code, the
/// only answer that is not undefined behaviour.
///
/// # Safety
///
/// `hdr` must be a live `List[str]` header from
/// [`crate::list::__wolf_rt_list32_new`] whose elements are valid str
/// pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_spawn(hdr: i64) -> i64 {
    // wolf-lang#896 (#682): the family keeps the program step's host number.
    crate::fs::os_error_clear();
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(hdr) }) else {
        return -proc_code::IO;
    };
    let argv: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    match children().spawn(&argv) {
        Ok(h) => h,
        Err(t) => -proc_code_of_tag(t),
    }
}

/// `os_wait(h) -> int ! {signal, io}` — parks until the child exits,
/// REAPS it (see the module doc's zombie discipline), and writes the
/// exit code through `out` on code 0.
///
/// # Safety
///
/// `out` must address 8 writable bytes.
unsafe fn __wolf_rt_os_wait_parks(h: i64, out: i64) -> i64 {
    // The wait blocks with the table UNLOCKED past a short snapshot?
    // No: unlike the net shims, `Child::wait` needs `&mut Child`, so
    // the wait holds the lock — one child, one waiter is the corpus
    // discipline (a second handle to the same child does not exist;
    // handles are affine ints wolf code cannot forge into aliases
    // that both wait). The trade is recorded here rather than hidden.
    match children().wait(h) {
        Ok(code) => {
            unsafe { write_word(out, code) };
            proc_code::OK
        }
        Err(t) => proc_code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_os_wait_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_os_wait_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_os_wait(h: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_os_wait_parks(h, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `os_kill(h) -> () ! {io}` — terminate the child; the handle stays
/// live for the wait that reaps it.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_os_kill(h: i64) -> i64 {
    match children().kill(h) {
        Ok(()) => proc_code::OK,
        Err(t) => proc_code_of_tag(t),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_roundtrip_and_rows() {
        let name = format!("WOLF_RT_OS_TEST_{}", std::process::id());
        let (np, nl) = (name.as_ptr() as i64, name.len() as i64);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        unsafe {
            // Absent: the missing code, never a trap.
            assert_eq!(__wolf_rt_env_get(np, nl, o), 1);
            let (vp, vl) = ("den".as_ptr() as i64, 3);
            assert_eq!(__wolf_rt_env_set(np, nl, vp, vl), 0);
            assert_eq!(__wolf_rt_env_get(np, nl, o), 0);
            assert_eq!(view(out[0], out[1]), "den");
            // Invalid names are the invalid code.
            let bad = "A=B";
            assert_eq!(
                __wolf_rt_env_set(bad.as_ptr() as i64, bad.len() as i64, vp, vl),
                1
            );
            assert_eq!(__wolf_rt_env_set(np, 0, vp, vl), 1); // empty
            // SAFETY: test-local name; no concurrent env readers care.
            std::env::remove_var(&name);
        }
    }

    #[test]
    fn vars_are_sorted_kv_lines() {
        let hdr = __wolf_rt_env_vars();
        let n = unsafe { crate::list::__wolf_rt_list_len(hdr) };
        let mut prev = String::new();
        for i in 0..n {
            let mut pair = [0i64; 2];
            let rc =
                unsafe { crate::list::__wolf_rt_list32_read(hdr, i, 16, pair.as_mut_ptr() as i64) };
            assert_eq!(rc, 1, "in-bounds read");
            let kv = unsafe { view(pair[0], pair[1]) };
            assert!(kv.contains('='), "K=V shape: {kv}");
            assert!(prev.as_str() <= kv, "sorted: {prev} <= {kv}");
            prev = kv.to_string();
        }
    }

    #[test]
    fn cwd_is_a_str() {
        let mut out = [0i64; 2];
        assert_eq!(unsafe { __wolf_rt_os_cwd(out.as_mut_ptr() as i64) }, 0);
        assert!(out[1] > 0);
    }

    /// #69: the path must name a file that EXISTS — a rig that spawns
    /// itself as its own child needs a spawnable answer, not a label.
    #[test]
    fn exe_is_an_existing_path() {
        let mut out = [0i64; 2];
        assert_eq!(unsafe { __wolf_rt_os_exe(out.as_mut_ptr() as i64) }, 0);
        let p = unsafe { view(out[0], out[1]) };
        assert!(
            std::path::Path::new(p).is_file(),
            "os_exe names a file: {p}"
        );
    }

    // ------------------- `3f4a007`: the process trio over a ChildTable --
    //
    // Platform posture: the row tests spawn nothing and run on every
    // tier-1 host; the live-child tests are unix-gated on the checked
    // twins' precedent (`/bin/sh` is the one portable-enough fixture;
    // windows coverage rides the std.process facade sprint with its
    // own fixture story — `crates/wolf_mem/tests/os_time_json.rs`).

    /// `corpus/os/spawn_rows.lu`'s native half: an empty argv names no
    /// program, an unspawnable program is `not_found`, a forged handle
    /// is `io` on wait AND kill — rows, never traps, no child ever
    /// spawned.
    #[test]
    fn process_rows_without_a_child() {
        let mut t = ChildTable::new();
        assert_eq!(t.spawn(&[]), Err("not_found"));
        assert_eq!(t.spawn(&["wolf-s107-no-such-program"]), Err("not_found"));
        assert_eq!(t.wait(99), Err("io"));
        assert_eq!(t.kill(99), Err("io"));
    }

    /// The same rows through the extern surface: the argv arrives as
    /// a real `List[str]` header; codes come back negated on the
    /// spawn handle path (the `fs_open` convention).
    #[test]
    fn shim_process_rows() {
        let empty = crate::list::__wolf_rt_list32_new(16);
        assert_eq!(unsafe { __wolf_rt_os_spawn(empty) }, -proc_code::NOT_FOUND);
        let argv = crate::list::new_list(16);
        crate::list::push_str(argv, "wolf-s107-no-such-program");
        assert_eq!(
            unsafe { __wolf_rt_os_spawn(argv as i64) },
            -proc_code::NOT_FOUND
        );
        // A header of the wrong element width is the io code — the
        // only answer that is not undefined behaviour (FFI-only; sema
        // types compiled argv `List[str]`).
        let ints = crate::list::__wolf_rt_list32_new(8);
        assert_eq!(unsafe { __wolf_rt_os_spawn(ints) }, -proc_code::IO);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_os_wait(9_999, o) }, proc_code::IO);
        assert_eq!(__wolf_rt_os_kill(9_999), proc_code::IO);
    }

    /// The reap discipline, witnessed (#50: WAIT for the outcome,
    /// never sample it): the exit code arrives through wait, the
    /// successful wait tombstones, and the double wait is `io`.
    #[cfg(unix)]
    #[test]
    fn wait_reaps_and_double_wait_is_io() {
        let mut t = ChildTable::new();
        let h = t.spawn(&["/bin/sh", "-c", "exit 7"]).expect("spawn");
        assert_eq!(t.wait(h), Ok(7));
        assert_eq!(t.wait(h), Err("io"), "the reap tombstoned the slot");
    }

    /// The zombie-discipline flag, end to end: kill does NOT
    /// tombstone (the handle stays live for the reaping wait), the
    /// wait after the kill is the `signal` row AND the reap — the
    /// child is collected before the test returns, so kill-then-drop
    /// leaks no zombie past it. After the reap the handle is dead on
    /// every entry.
    #[cfg(unix)]
    #[test]
    fn kill_then_wait_is_signal_and_reaps() {
        let mut t = ChildTable::new();
        let h = t.spawn(&["/bin/sh", "-c", "sleep 30"]).expect("spawn");
        assert_eq!(t.kill(h), Ok(()));
        assert_eq!(t.wait(h), Err("signal"), "no exit code: the signal row");
        assert_eq!(t.wait(h), Err("io"), "the signal wait reaped too");
        assert_eq!(t.kill(h), Err("io"), "a reaped handle is not yours");
    }

    /// The live sequence through the extern surface: spawn a real
    /// child by argv pairs, wait for its code through the out word.
    #[cfg(unix)]
    #[test]
    fn shim_spawn_wait_kill_roundtrip() {
        let argv = crate::list::new_list(16);
        crate::list::push_str(argv, "/bin/sh");
        crate::list::push_str(argv, "-c");
        crate::list::push_str(argv, "exit 5");
        let h = unsafe { __wolf_rt_os_spawn(argv as i64) };
        assert!(h >= 0, "spawn hands back a handle: {h}");
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_os_wait(h, o) }, proc_code::OK);
        assert_eq!(out[0], 5);
        assert_eq!(unsafe { __wolf_rt_os_wait(h, o) }, proc_code::IO);
        // Kill-then-wait through the shims: the signal code, then the
        // tombstone.
        let argv2 = crate::list::new_list(16);
        crate::list::push_str(argv2, "/bin/sh");
        crate::list::push_str(argv2, "-c");
        crate::list::push_str(argv2, "sleep 30");
        let h2 = unsafe { __wolf_rt_os_spawn(argv2 as i64) };
        assert!(h2 >= 0);
        assert_eq!(__wolf_rt_os_kill(h2), proc_code::OK);
        assert_eq!(unsafe { __wolf_rt_os_wait(h2, o) }, proc_code::SIGNAL);
        assert_eq!(unsafe { __wolf_rt_os_wait(h2, o) }, proc_code::IO);
    }

    /// wolf-lang#240 (#233, `[os.cpus]`): the count is at least one and the
    /// call answers it — every tier-1 host does. The exact number is
    /// the machine's, so the relation is what is pinned, never a
    /// value; it is also compared against the thread pool's own view,
    /// because both read the same source and a disagreement would
    /// mean the runtime is telling a program one thing and sizing
    /// itself by another.
    #[test]
    fn cpus_is_at_least_one_and_agrees_with_the_pool() {
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(
            unsafe { __wolf_rt_os_cpus(o) },
            0,
            "every tier-1 host answers"
        );
        assert!(out[0] >= 1, "schedulable cores: {}", out[0]);
        let want = std::thread::available_parallelism().map_or(1, |n| n.get() as i64);
        assert_eq!(out[0], want, "the same source the pool sizes itself from");
    }

    // ---------------- wolf-lang#240: the inherit set (#235, [os.proc.inherit]) --

    /// wolf-lang#240: a listener handed through `spawn_with` is the child's 3.
    /// Two children answer it. The SHELL'S child settles the coarse
    /// question with `test -S /dev/fd/3` — a socket at that number, or
    /// not — and its negative control is a plain spawn, where 3 is not
    /// a socket at all (the CLOEXEC posture #235 measured with `lsof`).
    /// THIS BINARY'S child settles the fine one: re-executed with two
    /// listeners on DIFFERENT ports, it adopts 3 and 4 and reports
    /// whether each is the listener the parent put at that position —
    /// which is the whole contract, since a caller names a descriptor
    /// only by where it sits. It also asks whether anything ABOVE the
    /// set is one of the parent's listeners, because "the runtime
    /// hands exactly this many" is the other half of the promise.
    ///
    /// What it deliberately does NOT assert is that descriptor
    /// `3 + n` is closed outright. A process may hold inheritable
    /// descriptors that are none of the runtime's business — a test
    /// harness's pipe, a library's — and `[os.proc.inherit]` promises
    /// only that nothing above the set is there because the runtime
    /// put it there. Measured: a `! test -e /dev/fd/5` assertion here
    /// failed on the GitHub macOS runners against a descriptor this
    /// crate never opened.
    #[cfg(unix)]
    #[test]
    fn spawn_with_hands_descriptors_to_the_child_from_3() {
        use std::os::fd::AsRawFd as _;
        // The re-executed child's half.
        if let Ok(v) = std::env::var("WOLF_S137_INHERIT_CHILD") {
            let want: Vec<i64> = v.split(',').filter_map(|w| w.parse().ok()).collect();
            let mut t = crate::net::NetTable::new();
            let mut code = 0i32;
            for (i, &port) in want.iter().enumerate() {
                let at = 3 + i as i64;
                let got = t.adopt_listener(at).ok().and_then(|h| t.port(h).ok());
                if got != Some(port) {
                    code = 10 + i as i32;
                }
            }
            // Nothing above the set is one of the parent's listeners.
            let above = 3 + want.len() as i64;
            if let Ok(h) = t.adopt_listener(above)
                && t.port(h).is_ok_and(|p| want.contains(&p))
            {
                code = 20;
            }
            std::process::exit(code);
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 2");
        let p1 = i64::from(l.local_addr().expect("addr").port());
        let p2 = i64::from(l2.local_addr().expect("addr 2").port());
        assert_ne!(p1, p2, "two distinct ports, so ORDER is observable");
        let mut t = ChildTable::new();
        let h = t
            .spawn_with("/bin/sh", &["-c", "test -S /dev/fd/3"], &[l.as_raw_fd()])
            .expect("spawn");
        assert_eq!(t.wait(h), Ok(0), "fd 3 in the child is a socket");
        let h = t
            .spawn_with("/bin/sh", &["-c", "test -S /dev/fd/3"], &[])
            .expect("spawn");
        assert_eq!(
            t.wait(h),
            Ok(1),
            "no inherit set: the child holds no socket"
        );
        // The fine question, answered by this binary re-executed.
        let exe = std::env::current_exe().expect("exe");
        let mut kids = ChildTable::new();
        let h = kids
            .spawn_with_env(
                exe.to_str().expect("utf8 exe"),
                &[
                    "--exact",
                    "os::tests::spawn_with_hands_descriptors_to_the_child_from_3",
                    "--nocapture",
                ],
                &[l.as_raw_fd(), l2.as_raw_fd()],
                &[("WOLF_S137_INHERIT_CHILD", &format!("{p1},{p2}"))],
            )
            .expect("re-exec");
        assert_eq!(
            kids.wait(h),
            Ok(0),
            "3 and 4 are the parent's listeners IN ORDER (10/11 = wrong \
             listener at that position, 20 = a third one above the set)"
        );
        // The same descriptor twice is two numbers in the child.
        let h = t
            .spawn_with(
                "/bin/sh",
                &["-c", "test -S /dev/fd/3 && test -S /dev/fd/4"],
                &[l.as_raw_fd(), l.as_raw_fd()],
            )
            .expect("spawn");
        assert_eq!(t.wait(h), Ok(0));
        let big = vec![l.as_raw_fd(); MAX_INHERIT + 1];
        assert_eq!(t.spawn_with("/bin/sh", &["-c", "true"], &big), Err("io"));
        assert_eq!(t.spawn_with("", &[], &[]), Err("not_found"));
        assert_eq!(
            t.spawn_with("wolf-s137-no-such-program", &[], &[l.as_raw_fd()]),
            Err("not_found")
        );
    }

    /// The width check at `os_spawn_with`'s inherit list (wolf-lang#1177:
    /// the class in the list's region word is its only witness). A list
    /// of 16-byte elements whose first word is a live listener handle is
    /// refused by its width, `io` with no child spawned, where the same
    /// handle in an 8-byte list spawns. The `List[str]` row below cannot
    /// tell: a string's first word is a pointer, no handle, so it is `io`
    /// with the check or without.
    #[cfg(unix)]
    #[test]
    fn a_wide_inherit_list_whose_first_word_is_a_live_handle_is_refused_by_width() {
        let addr = "127.0.0.1:0";
        let srv =
            unsafe { crate::net::__wolf_rt_net_listen(addr.as_ptr() as i64, addr.len() as i64) };
        assert!(srv >= 0);
        let exe = "/bin/sh";
        let args = crate::list::new_list(16);
        crate::list::push_str(args, "-c");
        crate::list::push_str(args, "exit 0");
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        let spawn = |inherit: *mut crate::list::ListHdr| unsafe {
            __wolf_rt_os_spawn_with(
                exe.as_ptr() as i64,
                exe.len() as i64,
                args as i64,
                inherit as i64,
            )
        };
        let wide = crate::list::new_list(16);
        let pair = [srv, 0i64];
        crate::list::push_raw(wide, pair.as_ptr().cast(), 16);
        let h = spawn(wide);
        if h >= 0 {
            // a child the check should have refused: reap it before failing
            let _ = unsafe { __wolf_rt_os_wait(h, o) };
        }
        assert_eq!(
            h,
            -proc_code::IO,
            "a 16-byte inherit list whose first word is a live handle is refused by its width"
        );
        let narrow = crate::list::new_list(8);
        crate::list::push_int(narrow, srv);
        let h = spawn(narrow);
        assert!(h >= 0, "the same handle in a List[int] spawns: {h}");
        assert_eq!(unsafe { __wolf_rt_os_wait(h, o) }, proc_code::OK);
        assert_eq!(
            crate::net::__wolf_rt_net_close(srv),
            crate::net::net_code::OK
        );
    }

    /// wolf-lang#240: the shim maps NET HANDLES (this process's table indexes)
    /// to descriptors — a real listener handle reaches the child as 3;
    /// a forged handle is the `io` code with nothing spawned; a
    /// header of the wrong element width is `io` too.
    #[cfg(unix)]
    #[test]
    fn shim_spawn_with_maps_net_handles_and_refuses_forged_ones() {
        let addr = "127.0.0.1:0";
        let srv =
            unsafe { crate::net::__wolf_rt_net_listen(addr.as_ptr() as i64, addr.len() as i64) };
        assert!(srv >= 0);
        let exe = "/bin/sh";
        let args = crate::list::new_list(16);
        crate::list::push_str(args, "-c");
        crate::list::push_str(args, "test -S /dev/fd/3");
        let inherit = crate::list::new_list(8);
        crate::list::push_int(inherit, srv);
        let h = unsafe {
            __wolf_rt_os_spawn_with(
                exe.as_ptr() as i64,
                exe.len() as i64,
                args as i64,
                inherit as i64,
            )
        };
        assert!(h >= 0, "spawn: {h}");
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_os_wait(h, o) }, proc_code::OK);
        assert_eq!(out[0], 0, "the child saw the listener at 3");
        let forged = crate::list::new_list(8);
        crate::list::push_int(forged, 99_999);
        assert_eq!(
            unsafe {
                __wolf_rt_os_spawn_with(
                    exe.as_ptr() as i64,
                    exe.len() as i64,
                    args as i64,
                    forged as i64,
                )
            },
            -proc_code::IO
        );
        // A List[str] header where the inherit list should be.
        assert_eq!(
            unsafe {
                __wolf_rt_os_spawn_with(
                    exe.as_ptr() as i64,
                    exe.len() as i64,
                    args as i64,
                    args as i64,
                )
            },
            -proc_code::IO
        );
        assert_eq!(
            crate::net::__wolf_rt_net_close(srv),
            crate::net::net_code::OK
        );
    }

    /// wolf-lang#240 on windows: an inherit set is refused BY NAME (the
    /// `unsupported` code, never a bare `io`) with no child spawned;
    /// an empty set is `spawn` — the child runs and its code comes
    /// back through the reap.
    #[cfg(windows)]
    #[test]
    fn spawn_with_refuses_an_inherit_set_by_name_on_windows() {
        let mut t = ChildTable::new();
        assert_eq!(
            t.spawn_with("cmd", &["/c", "exit 0"], &[7]),
            Err("unsupported")
        );
        let h = t.spawn_with("cmd", &["/c", "exit 3"], &[]).expect("spawn");
        assert_eq!(t.wait(h), Ok(3));
        let exe = "cmd";
        let args = crate::list::new_list(16);
        crate::list::push_str(args, "/c");
        crate::list::push_str(args, "exit 0");
        let inherit = crate::list::new_list(8);
        crate::list::push_int(inherit, 0);
        assert_eq!(
            unsafe {
                __wolf_rt_os_spawn_with(
                    exe.as_ptr() as i64,
                    exe.len() as i64,
                    args as i64,
                    inherit as i64,
                )
            },
            -proc_code::UNSUPPORTED
        );
    }

    // ---------------------- the child's descriptors ([os.proc.fds]) --

    /// The map's shape is decided before anything is read: odd, out of
    /// range, repeated, a source below -1 and too many pairs are each
    /// `invalid`; -1 is "closed in the child".
    #[test]
    fn map_of_rows() {
        assert_eq!(map_of(&[]), Ok(vec![]));
        assert_eq!(map_of(&[1, 4, 2, -1]), Ok(vec![(1, Some(4)), (2, None)]));
        assert_eq!(map_of(&[1]), Err("invalid"));
        assert_eq!(map_of(&[256, 3]), Err("invalid"));
        assert_eq!(map_of(&[-1, 3]), Err("invalid"));
        assert_eq!(map_of(&[1, 3, 1, 4]), Err("invalid"));
        assert_eq!(map_of(&[1, -2]), Err("invalid"));
        let big: Vec<i64> = (0..(MAX_FD_PAIRS as i64 + 1))
            .flat_map(|t| [t, 1])
            .collect();
        assert_eq!(map_of(&big), Err("invalid"));
    }

    /// wolf-lang#1566: a copy is never at a number the map names, whatever
    /// is free, and it is close-on-exec.
    #[cfg(unix)]
    #[test]
    fn a_copy_is_clear_of_every_number_named() {
        use std::os::fd::AsRawFd as _;
        let f = std::fs::File::open("/dev/null").unwrap();
        let low: Vec<InheritFd> = (0..64).collect();
        for named in [&low[..0], &low[..], &[255, 3, 4, 5, 6, 7][..]] {
            // SAFETY: a copy this test closes.
            unsafe {
                let at = dup_clear_of(f.as_raw_fd(), named);
                assert!(at >= 3 && !named.contains(&at), "{at} in {named:?}");
                assert_eq!(libc::fcntl(at, libc::F_GETFD), libc::FD_CLOEXEC);
                libc::close(at);
            }
        }
    }

    /// `[os.proc.env]`: an entry's name ends at its FIRST `=`, a name alone
    /// removes, and no name or a NUL anywhere is no entry.
    #[test]
    fn env_change_rows() {
        type Row<'a> = (&'a [u8], Option<EnvChange<'a>>);
        let rows: [Row<'_>; 9] = [
            (b"A=1", Some((b"A", Some(b"1")))),
            (b"A=", Some((b"A", Some(b"")))),
            (b"A=x=y", Some((b"A", Some(b"x=y")))),
            (b"A", Some((b"A", None))),
            (b"A=\xff", Some((b"A", Some(b"\xff")))),
            (b"", None),
            (b"=x", None),
            (b"A=1\0", None),
            (b"A\0", None),
        ];
        for (entry, want) in rows {
            assert_eq!(env_change(entry), want, "{entry:?}");
        }
    }

    fn pipe_pair() -> (i64, i64) {
        let mut out = [0i64; 2];
        assert_eq!(unsafe { __wolf_rt_os_pipe(out.as_mut_ptr() as i64) }, 0);
        assert!(out[0] >= 3 && out[1] >= 3 && out[0] != out[1], "{out:?}");
        (out[0], out[1])
    }

    fn read_all(h: i64) -> Vec<u8> {
        let mut got = Vec::new();
        loop {
            let mut pair = [0i64; 2];
            let rc = unsafe { crate::fs::__wolf_rt_fs_read(h, 4096, pair.as_mut_ptr() as i64) };
            if rc != crate::fs::fs_code::OK {
                assert_eq!(rc, crate::fs::fs_code::EOF, "read the pipe");
                return got;
            }
            got.extend_from_slice(unsafe { view(pair[0], pair[1]) }.as_bytes());
        }
    }

    fn spawn_fds_shim(exe: &str, args: &[&str], map: &[i64]) -> i64 {
        let a = crate::list::new_list(16);
        for x in args {
            crate::list::push_str(a, x);
        }
        let m = crate::list::new_list(8);
        for &x in map {
            crate::list::push_int(m, x);
        }
        unsafe { __wolf_rt_os_spawn_fds(exe.as_ptr() as i64, exe.len() as i64, a as i64, m as i64) }
    }

    fn wait_code(h: i64) -> i64 {
        let mut out = [0i64; 1];
        assert_eq!(
            unsafe { __wolf_rt_os_wait(h, out.as_mut_ptr() as i64) },
            proc_code::OK
        );
        out[0]
    }

    /// A pipe's ends are fs handles: write one, close it, read the
    /// other to its end; neither is a terminal; a forged handle is
    /// `io` to `isatty`.
    #[test]
    fn pipe_round_trip_through_the_fs_table() {
        let (r, w) = pipe_pair();
        let msg = "howl\n";
        assert_eq!(
            unsafe { crate::fs::__wolf_rt_fs_write(w, msg.as_ptr() as i64, msg.len() as i64) },
            crate::fs::fs_code::OK
        );
        let mut t = [7i64; 1];
        assert_eq!(unsafe { __wolf_rt_os_isatty(w, t.as_mut_ptr() as i64) }, 0);
        assert_eq!(t[0], 0, "a pipe is not a terminal");
        assert_eq!(crate::fs::__wolf_rt_fs_close(w), crate::fs::fs_code::OK);
        assert_eq!(read_all(r), msg.as_bytes());
        assert_eq!(crate::fs::__wolf_rt_fs_close(r), crate::fs::fs_code::OK);
        assert_eq!(
            unsafe { __wolf_rt_os_isatty(r, t.as_mut_ptr() as i64) },
            1,
            "closed"
        );
        assert_eq!(
            unsafe { __wolf_rt_os_isatty(999_999, t.as_mut_ptr() as i64) },
            1
        );
    }

    /// `os_chdir`'s rows that leave the directory alone (a test host is
    /// threaded, so no test here moves it): a missing path is
    /// `not_found`, a file is `io`.
    #[test]
    fn chdir_rows_that_do_not_move() {
        let missing = "wolf-s215-no-such-directory/inner";
        assert_eq!(
            unsafe { __wolf_rt_os_chdir(missing.as_ptr() as i64, missing.len() as i64) },
            1
        );
        let file = std::env::current_exe().expect("exe");
        let f = file.to_str().expect("utf-8 exe path");
        assert_eq!(
            unsafe { __wolf_rt_os_chdir(f.as_ptr() as i64, f.len() as i64) },
            3
        );
    }

    /// The map's order of refusal, with no child made: shape, then
    /// sources, then the program.
    #[test]
    fn spawn_fds_refuses_in_order() {
        let ghost = "wolf-s215-no-such-program";
        assert_eq!(spawn_fds_shim(ghost, &[], &[1]), -proc_code::INVALID);
        assert_eq!(
            spawn_fds_shim(ghost, &[], &[1, 999_999]),
            if cfg!(unix) {
                -proc_code::IO
            } else {
                -proc_code::UNSUPPORTED
            }
        );
        assert_eq!(spawn_fds_shim(ghost, &[], &[]), -proc_code::NOT_FOUND);
        assert_eq!(spawn_fds_shim("", &[], &[]), -proc_code::NOT_FOUND);
    }

    /// A child's stdout is a pipe this process reads.
    #[cfg(unix)]
    #[test]
    fn spawn_fds_hands_the_child_a_pipe_as_stdout() {
        let (r, w) = pipe_pair();
        let h = spawn_fds_shim("/bin/sh", &["-c", "echo hi; echo err >&2"], &[1, w, 2, w]);
        assert!(h >= 0, "spawn: {h}");
        assert_eq!(crate::fs::__wolf_rt_fs_close(w), crate::fs::fs_code::OK);
        assert_eq!(read_all(r), b"hi\nerr\n");
        assert_eq!(wait_code(h), 0);
        crate::fs::__wolf_rt_fs_close(r);
    }

    /// A descriptor above 2: the child reads 5, which this process
    /// filled; and a closed entry is closed in the child.
    #[cfg(unix)]
    #[test]
    fn a_map_tells_a_socket_from_a_file_by_its_mark() {
        let mut two = [0i64; 2];
        let rc = unsafe { crate::net::__wolf_rt_net_pair(two.as_mut_ptr() as i64) };
        assert_eq!(rc, crate::net::net_code::OK);
        let mark = crate::ready::NET;
        let is_socket = |source: i64| {
            let h = spawn_fds_shim("/bin/sh", &["-c", "test -S /dev/fd/5"], &[5, source]);
            assert!(h >= 0, "spawn: {h}");
            let mut out = [0i64; 1];
            let rc = unsafe { __wolf_rt_os_wait(h, out.as_mut_ptr() as i64) };
            assert_eq!(rc, proc_code::OK);
            out[0] == 0
        };
        assert!(is_socket(two[0] + mark), "the pair's end");
        let file = crate::fs::mint_file(std::fs::File::open("/dev/null").unwrap());
        assert!(!is_socket(file), "a file, unmarked");
        let ghost = "wolf-no-such-program";
        assert_eq!(
            spawn_fds_shim(ghost, &[], &[5, two[1] + mark]),
            -proc_code::NOT_FOUND,
            "a live source gets as far as the program"
        );
        assert_eq!(
            crate::net::__wolf_rt_net_close(two[1]),
            crate::net::net_code::OK
        );
        for dead in [two[1] + mark, 99_999 + mark, two[0] + mark + (1 << 62)] {
            assert_eq!(
                spawn_fds_shim(ghost, &[], &[5, dead]),
                -proc_code::IO,
                "{dead}"
            );
        }
        assert_eq!(
            crate::net::__wolf_rt_net_close(two[0]),
            crate::net::net_code::OK
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_fds_places_five_and_closes_two() {
        let (r5, w5) = pipe_pair();
        let msg = "five\n";
        unsafe { crate::fs::__wolf_rt_fs_write(w5, msg.as_ptr() as i64, msg.len() as i64) };
        crate::fs::__wolf_rt_fs_close(w5);
        let (r, w) = pipe_pair();
        let h = spawn_fds_shim("cat", &["/dev/fd/5"], &[5, r5, 1, w]);
        assert!(h >= 0, "spawn: {h}");
        crate::fs::__wolf_rt_fs_close(w);
        crate::fs::__wolf_rt_fs_close(r5);
        assert_eq!(read_all(r), b"five\n");
        assert_eq!(wait_code(h), 0);
        crate::fs::__wolf_rt_fs_close(r);
        let (r, w) = pipe_pair();
        let h = spawn_fds_shim(
            "/bin/sh",
            &["-c", "test -e /dev/fd/2 && echo open || echo closed"],
            &[1, w, 2, -1],
        );
        assert!(h >= 0);
        crate::fs::__wolf_rt_fs_close(w);
        assert_eq!(read_all(r), b"closed\n");
        assert_eq!(wait_code(h), 0);
        crate::fs::__wolf_rt_fs_close(r);
    }

    /// No descriptor of this process reaches a child it did not map:
    /// the child's `/dev/fd` lists exactly what a child of the test
    /// host itself lists (the control: whatever the harness hands
    /// down), with a file and a pipe open here. Alone in a process: macOS
    /// has no call that makes a pipe already close-on-exec, so a pipe that
    /// a test beside this one is making can reach either child.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn spawn_fds_leaks_nothing() {
        crate::mapped_spawn_rows::alone(module_path!(), "spawn_fds_leaks_nothing", || {
            nothing_unmapped_reaches_a_child();
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn nothing_unmapped_reaches_a_child() {
        let control = std::process::Command::new("ls")
            .arg("/dev/fd/")
            .output()
            .expect("ls runs");
        let path = std::env::temp_dir().join(format!("wolf-s215-leak-{}", std::process::id()));
        std::fs::write(&path, "x").expect("write");
        let p = path.to_str().expect("utf-8");
        let f = unsafe { crate::fs::__wolf_rt_fs_open(p.as_ptr() as i64, p.len() as i64, 0) };
        assert!(f >= 3);
        let (r, w) = pipe_pair();
        let h = spawn_fds_shim("ls", &["/dev/fd/"], &[1, w]);
        assert!(h >= 0);
        crate::fs::__wolf_rt_fs_close(w);
        let got = read_all(r);
        assert_eq!(wait_code(h), 0);
        assert_eq!(
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(&control.stdout)
        );
        crate::fs::__wolf_rt_fs_close(r);
        crate::fs::__wolf_rt_fs_close(f);
        let _ = std::fs::remove_file(&path);
    }

    /// windows refuses a non-empty map by name, with no child; an empty
    /// map is the plain spawn.
    #[cfg(windows)]
    #[test]
    fn spawn_fds_refuses_a_map_by_name_on_windows() {
        let (r, w) = pipe_pair();
        assert_eq!(
            spawn_fds_shim("cmd", &["/c", "exit 0"], &[1, w]),
            -proc_code::UNSUPPORTED
        );
        let h = spawn_fds_shim("cmd", &["/c", "exit 3"], &[]);
        assert!(h >= 0);
        assert_eq!(wait_code(h), 3);
        crate::fs::__wolf_rt_fs_close(r);
        crate::fs::__wolf_rt_fs_close(w);
    }

    fn spawn_job_shim(
        exe: &str,
        args: &[&str],
        map: &[i64],
        group: i64,
        tty: i64,
        defaults: i64,
    ) -> i64 {
        let a = crate::list::new_list(16);
        for x in args {
            crate::list::push_str(a, x);
        }
        let m = crate::list::new_list(8);
        for &x in map {
            crate::list::push_int(m, x);
        }
        unsafe {
            __wolf_rt_os_spawn_job(
                exe.as_ptr() as i64,
                exe.len() as i64,
                a as i64,
                m as i64,
                group,
                tty,
                defaults,
            )
        }
    }

    fn wait_status_of(h: i64) -> i64 {
        let mut out = [0i64; 1];
        assert_eq!(
            unsafe { __wolf_rt_os_wait_status(h, out.as_mut_ptr() as i64) },
            proc_code::OK
        );
        out[0]
    }

    /// wolf-lang#636 (`[os.proc.job]`): the shape is read first — a group below
    /// -1, a tty below -1, a defaults bit outside the nine meanings are
    /// `invalid` with no child made.
    #[test]
    fn spawn_job_shape_is_invalid_first() {
        assert_eq!(
            spawn_job_shim("true", &[], &[], -2, -1, 0),
            -proc_code::INVALID
        );
        assert_eq!(
            spawn_job_shim("true", &[], &[], -1, -2, 0),
            -proc_code::INVALID
        );
        assert_eq!(
            // wolf-lang#715: 512 is USER now; KILL (send-only) cannot be put
            // back to a default it never left.
            spawn_job_shim("true", &[], &[], -1, -1, 1 << 20),
            -proc_code::INVALID
        );
        assert_eq!(
            spawn_job_shim("true", &[], &[1], -1, -1, 0),
            -proc_code::INVALID
        );
    }

    /// wolf-lang#636 (`[os.proc.status]`): an exit code is itself, a death by
    /// signal N is -N, and the handle is reaped (a second wait is `io`).
    #[cfg(unix)]
    #[test]
    fn wait_status_carries_the_signal_number() {
        let h = spawn_job_shim("false", &[], &[], -1, -1, 0);
        assert!(h >= 0);
        assert_eq!(wait_status_of(h), 1);
        let h = spawn_job_shim("sleep", &["30"], &[], -1, -1, 0);
        assert!(h >= 0);
        assert_eq!(__wolf_rt_os_kill(h), proc_code::OK);
        assert_eq!(wait_status_of(h), -i64::from(libc::SIGKILL));
        let mut out = [0i64; 1];
        assert_eq!(
            unsafe { __wolf_rt_os_wait_status(h, out.as_mut_ptr() as i64) },
            proc_code::IO
        );
    }

    /// wolf-lang#771: poll a table of the test's own (the process-wide one is
    /// shared with the other tests' children) until it has something to
    /// say, for up to five seconds.
    #[cfg(unix)]
    fn poll_until_said(t: &mut ChildTable) -> (i64, i64) {
        for _ in 0..500 {
            let r = t.poll(false).expect("the poll answers");
            if r.0 >= 0 {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("nothing to report in five seconds");
    }

    /// wolf-lang#771 (`[os.proc.poll]`): the poll never blocks; an end is
    /// reported once and reaps (a later wait is `io`); a stop is `256 +
    /// N`, reported once, and the child stays; a continue is not
    /// reported; with nothing to say it answers `(-1, n)`, `n` the
    /// children still live. Signals go only to the test's own child.
    #[cfg(unix)]
    #[test]
    fn poll_reports_a_stop_once_and_each_end() {
        let mut t = ChildTable::new();
        assert_eq!(t.poll(false), Ok((-1, 0)));
        let a = t.spawn(&["sleep", "30"]).expect("sleep");
        let b = t.spawn(&["sh", "-c", "exit 3"]).expect("sh");
        assert_eq!(poll_until_said(&mut t), (b, 3));
        assert_eq!(t.poll(false), Ok((-1, 1)));
        assert_eq!(t.wait_status(b, false), Err("io"));
        let pid = t.pid(a).expect("live") as libc::pid_t;
        // SAFETY: signals to the test's own child.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        assert_eq!(
            poll_until_said(&mut t),
            (a, STOPPED + i64::from(libc::SIGSTOP))
        );
        assert_eq!(t.poll(false), Ok((-1, 1)), "a stop is reported once");
        unsafe { libc::kill(pid, libc::SIGCONT) };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(t.poll(false), Ok((-1, 1)), "a continue is not reported");
        unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(poll_until_said(&mut t), (a, -i64::from(libc::SIGTERM)));
        assert_eq!(t.poll(false), Ok((-1, 0)));
        assert_eq!(t.wait_status(a, false), Err("io"));
    }

    /// wolf-lang#771: a stopped child that is then ended while stopped answers its
    /// end, and a blocking `os_wait_status` never answers a stop.
    #[cfg(unix)]
    #[test]
    fn a_stopped_child_still_ends_for_the_blocking_wait() {
        let mut t = ChildTable::new();
        let a = t.spawn(&["sleep", "30"]).expect("sleep");
        let pid = t.pid(a).expect("live") as libc::pid_t;
        // SAFETY: signals to the test's own child.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        assert_eq!(
            poll_until_said(&mut t),
            (a, STOPPED + i64::from(libc::SIGSTOP))
        );
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(t.wait_status(a, false), Ok(-i64::from(libc::SIGKILL)));
        assert_eq!(t.poll(false), Ok((-1, 0)));
    }

    /// wolf-lang#771: the poll on windows answers ends and never a stop (the host
    /// has none).
    #[cfg(windows)]
    #[test]
    fn poll_answers_an_end_on_windows() {
        let mut t = ChildTable::new();
        assert_eq!(t.poll(false), Ok((-1, 0)));
        let a = t.spawn(&["cmd", "/c", "exit 3"]).expect("cmd");
        let mut got = (-1, 1);
        for _ in 0..500 {
            got = t.poll(false).expect("the poll answers");
            if got.0 >= 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(got, (a, 3));
        assert_eq!(t.poll(false), Ok((-1, 0)));
    }

    /// wolf-lang#636: group 0 makes the child the leader of a new group (its
    /// group id is its pid, not ours); a later child joins it by id;
    /// os_proc_pid answers the pid and is `io` for a forged handle.
    #[cfg(unix)]
    #[test]
    fn spawn_job_leads_and_joins_a_group() {
        let a = spawn_job_shim("sleep", &["30"], &[], 0, -1, 0);
        assert!(a >= 0);
        let pa = __wolf_rt_os_proc_pid(a);
        assert!(pa > 0);
        let b = spawn_job_shim("sleep", &["30"], &[], pa, -1, 0);
        assert!(b >= 0);
        let pb = __wolf_rt_os_proc_pid(b);
        // SAFETY: plain getpgid on our own children.
        unsafe {
            assert_eq!(i64::from(libc::getpgid(pa as libc::pid_t)), pa);
            assert_eq!(i64::from(libc::getpgid(pb as libc::pid_t)), pa);
            assert_ne!(i64::from(libc::getpgrp()), pa);
        }
        for h in [a, b] {
            assert_eq!(__wolf_rt_os_kill(h), proc_code::OK);
            assert_eq!(wait_status_of(h), -i64::from(libc::SIGKILL));
        }
        assert_eq!(__wolf_rt_os_proc_pid(1_000_000), -proc_code::IO);
    }

    /// wolf-lang#636: joining a group that does not exist is the hook's EPERM,
    /// `denied`, with no child left behind.
    #[cfg(unix)]
    #[test]
    fn spawn_job_into_a_missing_group_is_denied() {
        // A group that cannot exist: the pid of a child already reaped
        // (no process has it as a group id). pid 1's group is NOT such a
        // group everywhere — on the macOS runner it was joinable (run
        // 37965097855, job 113937344310: the spawn answered handle 7).
        let h = spawn_job_shim("true", &[], &[], 0, -1, 0);
        assert!(h >= 0);
        let gone = __wolf_rt_os_proc_pid(h);
        assert_eq!(wait_status_of(h), 0);
        assert_eq!(
            spawn_job_shim("true", &[], &[], gone, -1, 0),
            -proc_code::DENIED
        );
    }

    /// wolf-lang#715 (`[os.signal.disp]`, #423): a child of a process that
    /// ignores SIGPIPE starts with it ignored (Rust's `Command` would
    /// put it back to the default). This test binary ignores SIGPIPE
    /// (Rust's runtime), so a child that sends itself SIGPIPE lives.
    #[cfg(unix)]
    #[test]
    fn a_child_keeps_an_ignored_sigpipe() {
        // SAFETY: a read-only query of this process's disposition.
        let ignored = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        };
        assert!(ignored, "the test harness ignores SIGPIPE");
        let h = children()
            .spawn(&["sh", "-c", "kill -PIPE $$ && exit 7"])
            .expect("spawn");
        assert_eq!(
            wait_status_of(h),
            7,
            "the child lived through its own SIGPIPE"
        );
    }

    /// wolf-lang#715 (#141, `[os.proc.self]`): this process's id, and its
    /// parent's — the ids a child that asks reads back.
    #[cfg(unix)]
    #[test]
    fn own_pid_and_parent_pid() {
        assert_eq!(__wolf_rt_os_pid(), i64::from(std::process::id()));
        assert_eq!(
            __wolf_rt_os_ppid(),
            i64::from(std::os::unix::process::parent_id())
        );
        // A child's parent is this process.
        let out = std::process::Command::new("sh")
            .args(["-c", "echo $PPID"])
            .output()
            .unwrap();
        let theirs: i64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert_eq!(theirs, __wolf_rt_os_pid());
    }

    /// wolf-lang#636: a tty that is not a terminal is `io` before any child.
    #[cfg(unix)]
    #[test]
    fn spawn_job_tty_must_be_a_terminal() {
        let p = std::env::temp_dir().join(format!("wolf-rt-job-{}", std::process::id()));
        std::fs::write(&p, b"x").unwrap();
        let h = crate::fs::mint_file(std::fs::File::open(&p).unwrap());
        assert_eq!(spawn_job_shim("true", &[], &[], 0, h, 0), -proc_code::IO);
        let _ = std::fs::remove_file(&p);
    }

    /// wolf-lang#896 (#682, `[os.proc.exec]`): the three files of the issue — a
    /// `#!`-less text file that would leave a marker if anything ran it,
    /// four NUL bytes, and a `#!/bin/sh` control — executable, in a fresh
    /// directory. Returns (dir, noshebang, junk, control, marker).
    #[cfg(unix)]
    fn noexec_files(name: &str) -> [std::path::PathBuf; 5] {
        use std::os::unix::fs::PermissionsExt as _;
        let d = std::env::temp_dir().join(format!("wolf_rt_s260_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let marker = d.join("ran");
        let nos = d.join("noshebang");
        let junk = d.join("junk");
        let ctl = d.join("control");
        std::fs::write(&nos, format!("echo ran > '{}'\n", marker.display())).unwrap();
        std::fs::write(&junk, b"\0\0\0\0").unwrap();
        std::fs::write(&ctl, "#!/bin/sh\nexit 7\n").unwrap();
        for f in [&nos, &junk, &ctl] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        [d, nos, junk, ctl, marker]
    }

    /// wolf-lang#896 (#682): every spawn of the family answers `io` for a file the
    /// kernel will not exec, with `ENOEXEC` in `os_error()`, and nothing
    /// runs it under `/bin/sh`: the descriptor map (the issue's call),
    /// the job spawn, a non-empty inherit set, and the plain spawn — which
    /// this test binary hooks too, because the Rust runtime ignores
    /// `SIGPIPE` (`keep_pipe_ignore`), the shape t06 did not reach. The
    /// `#!/bin/sh` control still runs through every one of them.
    #[cfg(unix)]
    #[test]
    fn a_file_with_no_shebang_is_io_on_every_spawn() {
        let [d, nos, junk, ctl, marker] = noexec_files("spawn");
        let w = crate::fs::mint_file(std::fs::File::create(d.join("out")).unwrap());
        let held = crate::fs::dup_of(w).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&held);
        for exe in [&nos, &junk] {
            let e = exe.to_str().unwrap();
            let mut t = ChildTable::new();
            let rows: [(&str, Result<i64, ProcErr>); 4] = [
                ("spawn_fds", t.spawn_fds(e, &[], &[(1, Some(fd))])),
                (
                    "spawn_job",
                    t.spawn_job(e, &[], &[(1, Some(fd))], &JobOpts::PLAIN),
                ),
                ("spawn_with", t.spawn_with(e, &[], &[fd])),
                ("spawn", t.spawn(&[e])),
            ];
            for (what, r) in rows {
                assert_eq!(r, Err("io"), "{what} {e}");
            }
            // The word is the last call's: each row above set it.
            assert_eq!(
                crate::fs::__wolf_rt_os_error(),
                i64::from(libc::ENOEXEC),
                "{e}"
            );
        }
        assert!(
            !marker.exists(),
            "nothing ran the #!-less file under /bin/sh"
        );
        let c = ctl.to_str().unwrap();
        let mut t = ChildTable::new();
        for h in [
            t.spawn_fds(c, &[], &[(1, Some(fd))]).unwrap(),
            t.spawn_job(c, &[], &[(1, Some(fd))], &JobOpts::PLAIN)
                .unwrap(),
            t.spawn_with(c, &[], &[fd]).unwrap(),
            t.spawn(&[c]).unwrap(),
        ] {
            assert_eq!(t.wait(h), Ok(7), "the control runs");
        }
        drop(held);
        crate::fs::__wolf_rt_fs_close(w);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// wolf-lang#896 (#682): the shim answers `-IO` with `ENOEXEC` in `os_error()`
    /// (the issue's witness at the C surface), and a refusal decided
    /// before the program step leaves the word 0.
    #[cfg(unix)]
    #[test]
    fn spawn_fds_keeps_the_enoexec_number() {
        let [d, nos, _, _, marker] = noexec_files("shim");
        assert_eq!(
            spawn_fds_shim(nos.to_str().unwrap(), &[], &[1, 1]),
            -proc_code::IO
        );
        assert_eq!(crate::fs::__wolf_rt_os_error(), i64::from(libc::ENOEXEC));
        assert_eq!(
            spawn_fds_shim(nos.to_str().unwrap(), &[], &[1]),
            -proc_code::INVALID
        );
        assert_eq!(
            crate::fs::__wolf_rt_os_error(),
            0,
            "the shape is decided first"
        );
        assert_eq!(
            spawn_fds_shim("wolf-s260-no-such-program", &[], &[1, 1]),
            -proc_code::NOT_FOUND
        );
        assert_eq!(crate::fs::__wolf_rt_os_error(), i64::from(libc::ENOENT));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// wolf-lang#896 (#682): what the hooked exec hands the program — argv[0] as
    /// written and the words after it, this process's environment with
    /// the seam's additions over it, and a bare name found along `PATH`.
    #[cfg(unix)]
    #[test]
    fn the_hooked_exec_hands_argv_and_the_environment() {
        let d = std::env::temp_dir().join(format!("wolf_rt_s260_argv_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let out = d.join("seen");
        let script = format!(
            "printf '%s|%s|%s|%s' \"$0\" \"$1\" \"$2\" \"$S260_SEEN\" > '{}'",
            out.display()
        );
        let null = std::fs::File::open("/dev/null").unwrap();
        let mut t = ChildTable::new();
        let h = t
            .spawn_with_env(
                "sh",
                &["-c", &script, "word one"],
                &[std::os::fd::AsRawFd::as_raw_fd(&null)],
                &[("S260_SEEN", "over")],
            )
            .unwrap();
        assert_eq!(t.wait(h), Ok(0));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "word one|||over");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// wolf-lang#963 (#962): the entry record's decoder — `argc` entries with their
    /// bytes verbatim (a non-UTF-8 argument and an empty one included), an
    /// early null entry ends the list, a null `argv` or `argc` 0 is an
    /// absent argv.
    #[cfg(unix)]
    #[test]
    fn the_entry_record_decodes_argv_verbatim() {
        use std::ffi::{CString, c_char};
        let words: [&[u8]; 5] = [b"s267 name", b"--version", b"space word", b"", b"\xff\xfe"];
        let owned: Vec<CString> = words.iter().map(|a| CString::new(*a).unwrap()).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        // SAFETY: `ptrs` holds 5 live strings and a terminating null.
        unsafe {
            assert_eq!(entry::decode(5, ptrs.as_ptr()), words);
            assert_eq!(entry::decode(2, ptrs.as_ptr()), words[..2].to_vec());
            let early = [ptrs[0], std::ptr::null(), ptrs[1]];
            assert_eq!(entry::decode(3, early.as_ptr()), words[..1].to_vec());
            assert!(entry::decode(4, std::ptr::null()).is_empty());
            assert!(entry::decode(0, ptrs.as_ptr()).is_empty());
        }
    }

    /// wolf-lang#963 (#962): with no wolf entry (this test binary's `main` is
    /// Rust's), nothing is recorded and the readers keep the standard
    /// library's capture, exactly as before the record existed.
    #[cfg(unix)]
    #[test]
    fn without_the_wolf_entry_the_readers_keep_the_standard_capture() {
        assert!(entry::argv().is_none());
        assert!(entry::envp().is_null());
        assert_eq!(arguments(), std::env::args_os().collect::<Vec<_>>());
    }
}
