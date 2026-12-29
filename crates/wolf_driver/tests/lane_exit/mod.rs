//! The one module every test under `crates/wolf_driver/tests/` goes through
//! for the compiled machines (`lanes_census.rs` holds every file to it).
//! Included by path (`mod lane_exit;`); `lane_exit_helper.rs` tests it.
//!
//! **1. The runtime, once per test process tree** (wolf-lang#1366,
//! wolf-lang#1369). `wolf` links native and release programs against the
//! runtime archive beside its own binary (`libwolf_rt.a`, `wolf_rt.lib` on
//! windows), and `cargo test` never builds it. [`wolf`] is the only way a
//! test gets the `wolf` binary, and it calls [`runtime`] first, which builds
//! the archive at most once for each `wolf` build:
//! - `WOLF_RT_LIB` set: `wolf` reads that file, so nothing is built; a path
//!   that is not a file fails every caller.
//! - in a process, a `OnceLock`: the first caller builds, the rest wait.
//! - across processes, an exclusive lock on `.wolf-test-rt.lock` beside
//!   `wolf`, and a stamp, `.wolf-test-rt.stamp`, holding the length and
//!   modification time of `wolf` and of the archive as they were after the
//!   last build. A stamp that still matches means the archive is current
//!   and no cargo runs at all: `wolf_driver` depends on `wolf_rt`, so any
//!   change to the runtime relinks `wolf` before a test runs.
//! - otherwise one `cargo build -p wolf_rt` into `wolf`'s own target
//!   directory, profile and target.
//!
//! The lock and the stamp matter because a `cargo build -p wolf_rt` that
//! compiles nothing still replaces the archive (a new file, the same
//! bytes), and `wolf` takes no lock: a build in one test or test binary
//! while another runs `wolf` can leave that run with no archive. Here the
//! archive is replaced at most once per `wolf` build, while every reader
//! that came through [`wolf`] waits.
//!
//! **1b. `wolf` in a directory of a test's own** ([`wolf_in`], and
//! [`write_exe`] for a fake tool `wolf` runs). The copy is written by a `cp`
//! child, never by this process (wolf-lang#928): a child that another test
//! thread forks keeps this process's descriptors until its exec, and Linux
//! refuses to run a file held open for writing.
//!
//! **2. A skip is asked for by name** ([`skipped`]). `wolf` exits 2 when a
//! host cannot run a machine, and also on an internal compiler error
//! (wolf-lang#471), a link error (wolf-lang#620) and a compile error. A
//! gate passes each native or release outcome to [`skipped`] before it
//! reads it:
//! - the backend's own refusal of a host it does not serve (`this host
//!   cannot run the release tier`, `... the native tier`), checked against
//!   this host, is a skip, counted; on a host it serves, it fails;
//! - an ICE, a link error or a compile error fails, always;
//! - a missing runtime archive fails, always (part 1 built it);
//! - any other refusal of native or release FAILS unless the run names that
//!   machine and a reason: `WOLF_TEST_SKIP='release=<reason>'` (entries
//!   `machine=reason`, `;`-separated, machine `native` or `release`);
//! - `WOLF_TEST_NATIVE_REQUIRE=1` allows no skip at all, the platform's
//!   included, and may not be set with `WOLF_TEST_SKIP`.
//!
//! Every skip writes one line to the process's standard error handle,
//! `wolf-lanes: SKIP <machine> (<reason>) in <test>: <what>`, which the
//! test harness does not capture, so a passing test's skip reaches the log.
//!
//! **2b. What a test cannot do here** (wolf-lang#1568). [`lupin`] is the
//! only way to the reference interpreter: `LUPIN`, or a `wolf-interp`
//! checkout beside an ancestor of this one. Without one it is a skip, or a
//! failure under `WOLF_PAIRING_REQUIRE_SIBLING`, which a hosted job sets
//! beside the interpreter it fetches. [`absent`] says the same of anything
//! else a test needs: a tool, a container, another host. Each call names
//! its [`Scope`]: `Whole` when the test does nothing without it, `Part`
//! when the rest of the test still runs. Cargo reports both as `ok`; the
//! line below and the ledger are what tells them from a test that ran.
//!
//! **3. The ledger.** With `WOLF_TEST_LEDGER=<dir>`, each test process
//! appends tab-separated lines to `<dir>/<binary>.<pid>.tsv`: one
//! `runtime` line (`built`, `current` or `override`), one `row` line per
//! native or release outcome judged (`ran` or `skipped` and why) and per
//! interpreter handed out, and one `skip` line per skip of 2b.
//! `cargo xtask lanes-ledger <dir>` reads it and names the skipped tests;
//! `cargo xtask ci` refuses a test step in which a machine this host serves
//! ran no row.

#![allow(dead_code)] // each gate uses its own part

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Names the machines a run may skip, each with its reason.
pub const SKIP_VAR: &str = "WOLF_TEST_SKIP";
/// `1`: no machine may be skipped, for any reason.
pub const REQUIRE_VAR: &str = "WOLF_TEST_NATIVE_REQUIRE";
/// A directory: each test process writes its ledger there.
pub const LEDGER_VAR: &str = "WOLF_TEST_LEDGER";

/// The runtime archive's file name beside `wolf`: rustc's own spelling.
pub const RT_LIB_NAME: &str = if cfg!(windows) {
    "wolf_rt.lib"
} else {
    "libwolf_rt.a"
};

/// The marker every driver ICE carries on stderr: `wolf build: ICE: …`,
/// `wolf conform-run: ICE: …`, `wolf fix: ICE: …`.
const ICE_MARKER: &str = ": ICE:";

/// What a linker prints for a symbol the objects disagree on: GNU ld and
/// lld (`undefined reference to`, `undefined symbol:`, `multiple
/// definition of`, `duplicate symbol:`), Apple's ld (`Undefined symbols for
/// architecture`, `duplicate symbol`) and MSVC's link.exe (`unresolved
/// external symbol`, `unresolved externals`, `already defined in`,
/// `multiply defined symbols`). Each is a defect in what wolf emitted.
const LINK_ERROR_MARKERS: &[&str] = &[
    "undefined reference to",
    "undefined symbol:",
    "Undefined symbols for architecture",
    "multiple definition of",
    "duplicate symbol",
    "unresolved external symbol",
    "unresolved externals",
    "already defined in",
    "multiply defined symbols",
];

/// What `wolf` prints when the program has errors (exit 2, EXIT_REJECTED).
const COMPILE_ERROR_MARKER: &str = "the package does not compile";

/// What `wolf` prints when the runtime archive is not beside it.
const NO_RUNTIME_MARKER: &str = "not found next to the `wolf` binary";

/// The backend's refusal of a host the release tier does not serve.
const RELEASE_HOST_REFUSAL: &str = "this host cannot run the release tier";
/// The backend's refusal of a host the native tier does not serve.
const NATIVE_HOST_REFUSAL: &str = "this host cannot run the native tier";

/// The three machines a lanes gate runs a row on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Checked,
    Native,
    Release,
}

impl Machine {
    /// From a flag or a word: `--checked`, `--native`, `--release`,
    /// `checked`, `native`, `release`. Anything else fails the test.
    pub fn of(flag: &str) -> Machine {
        match flag.trim().trim_start_matches('-') {
            "checked" => Machine::Checked,
            "native" => Machine::Native,
            "release" => Machine::Release,
            _ => panic!(
                "lane_exit: {flag:?} names no machine (`--checked`, `--native`, `--release`)"
            ),
        }
    }

    /// The compiled tier: release when `release`, native otherwise.
    pub fn tier(release: bool) -> Machine {
        if release {
            Machine::Release
        } else {
            Machine::Native
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Machine::Checked => "checked",
            Machine::Native => "native",
            Machine::Release => "release",
        }
    }

    /// Does the backend serve this host for this machine? The hosts are
    /// the backends' own (`wolf_codegen_clif`, `wolf_codegen_llvm`).
    pub fn served(self) -> bool {
        match self {
            Machine::Checked => true,
            Machine::Native => cfg!(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "windows", target_arch = "x86_64"),
            )),
            Machine::Release => cfg!(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64"),
            )),
        }
    }
}

impl From<&str> for Machine {
    fn from(flag: &str) -> Machine {
        Machine::of(flag)
    }
}

impl From<&String> for Machine {
    fn from(flag: &String) -> Machine {
        Machine::of(flag)
    }
}

impl From<&&str> for Machine {
    fn from(flag: &&str) -> Machine {
        Machine::of(flag)
    }
}

// ---------------------------------------------------------------------------
// 1. The runtime.

/// The `wolf` binary under test, with the runtime archive beside it (or at
/// `WOLF_RT_LIB`). The only way a test gets `wolf` (`lanes_census.rs`).
pub fn wolf() -> &'static str {
    runtime();
    env!("CARGO_BIN_EXE_wolf")
}

/// The runtime archive `wolf` links: built at most once per `wolf` build,
/// across every test and test binary (see the module doc). A build that
/// fails fails every caller with cargo's own error.
pub fn runtime() -> &'static Path {
    static RUNTIME: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    match RUNTIME.get_or_init(|| prepare(Path::new(env!("CARGO_BIN_EXE_wolf")))) {
        Ok(p) => p,
        Err(e) => panic!("{e}"),
    }
}

fn prepare(wolf: &Path) -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("WOLF_RT_LIB").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if !p.is_file() {
            return Err(format!(
                "lane_exit: WOLF_RT_LIB={} names no file, and `wolf` reads only that",
                p.display()
            ));
        }
        record(&["runtime", "override", "-", &p.display().to_string()]);
        return Ok(p);
    }
    let layout = Layout::of(wolf)?;
    let t0 = Instant::now();
    match ensure(&layout, &mut || cargo_build(&layout))? {
        Ensured::Built => {
            let secs = format!("{:.1}", t0.elapsed().as_secs_f64());
            uncaptured(&format!(
                "wolf-lanes: runtime built for {} in {secs} s: {}",
                layout.wolf.display(),
                layout.archive.display()
            ));
            record(&[
                "runtime",
                "built",
                &secs,
                &layout.archive.display().to_string(),
            ]);
        }
        Ensured::Current => {
            record(&[
                "runtime",
                "current",
                "-",
                &layout.archive.display().to_string(),
            ]);
        }
    }
    Ok(layout.archive)
}

/// Where `wolf`, its runtime archive, the lock and the stamp live, and the
/// cargo build that puts the archive there.
#[derive(Clone, Debug)]
pub struct Layout {
    pub wolf: PathBuf,
    pub archive: PathBuf,
    pub lock: PathBuf,
    pub stamp: PathBuf,
    /// The cargo target directory (the one holding `CACHEDIR.TAG`, or the
    /// one this test binary was built in).
    pub target_dir: PathBuf,
    /// The profile directory's name: `debug`, `release`, or a custom one.
    pub profile: String,
    /// A `--target` triple, when `wolf` sits under one.
    pub triple: Option<String>,
}

impl Layout {
    /// The layout around a cargo-built `wolf`: `<target>/<profile>/wolf` or
    /// `<target>/<triple>/<profile>/wolf`.
    pub fn of(wolf: &Path) -> Result<Layout, String> {
        Layout::of_in(wolf, built_in())
    }

    /// [`Layout::of`], where `built_in` is the target directory this test
    /// binary was built in. Cargo writes `CACHEDIR.TAG` only into a target
    /// directory it creates itself; one made before cargo ran (a `mkdir`, a
    /// restored cache) has none, and is still found when it is `built_in`.
    pub fn of_in(wolf: &Path, built_in: &Path) -> Result<Layout, String> {
        let bad = |why: &str| {
            format!(
                "lane_exit: cannot place the runtime beside {}: {why} (set WOLF_RT_LIB)",
                wolf.display()
            )
        };
        let is_root = |r: &Path| r.join("CACHEDIR.TAG").is_file() || r == built_in;
        let dir = wolf.parent().ok_or_else(|| bad("no parent directory"))?;
        let profile = dir
            .file_name()
            .ok_or_else(|| bad("no profile directory"))?
            .to_string_lossy()
            .into_owned();
        let up = dir.parent().ok_or_else(|| bad("no target directory"))?;
        let (target_dir, triple) = if is_root(up) {
            (up.to_path_buf(), None)
        } else {
            let root = up.parent().filter(|r| is_root(r)).ok_or_else(|| {
                bad(&format!(
                    "no cargo target directory above it (none holds CACHEDIR.TAG, and this test \
                     was built in {})",
                    built_in.display()
                ))
            })?;
            let triple = up.file_name().map(|t| t.to_string_lossy().into_owned());
            (root.to_path_buf(), triple)
        };
        let mut l = Layout::in_dir(dir, wolf, RT_LIB_NAME);
        l.target_dir = target_dir;
        l.profile = profile;
        l.triple = triple;
        Ok(l)
    }

    /// A layout in `dir` around `wolf`, the archive named `archive`; the
    /// helper's own tests build into scratch directories with it.
    pub fn in_dir(dir: &Path, wolf: &Path, archive: &str) -> Layout {
        Layout {
            wolf: wolf.to_path_buf(),
            archive: dir.join(archive),
            lock: dir.join(".wolf-test-rt.lock"),
            stamp: dir.join(".wolf-test-rt.stamp"),
            target_dir: dir.to_path_buf(),
            profile: "debug".to_string(),
            triple: None,
        }
    }
}

/// The target directory this test binary was built in: the parent of
/// `CARGO_TARGET_TMPDIR` (`<target>/tmp`).
fn built_in() -> &'static Path {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .expect("CARGO_TARGET_TMPDIR has a parent")
}

/// What [`ensure`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ensured {
    /// `build` ran and the stamp was written.
    Built,
    /// The stamp matched: nothing ran.
    Current,
}

/// The guarded core of [`runtime`]: under an exclusive lock on
/// `layout.lock`, run `build` unless the stamp matches `wolf` and the
/// archive as they stand, then stamp them. Every process and thread that
/// asks waits on the lock, so the archive is never replaced under one that
/// already has its answer.
pub fn ensure(
    layout: &Layout,
    build: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Ensured, String> {
    let io =
        |what: &str, p: &Path, e: std::io::Error| format!("lane_exit: {what} {}: {e}", p.display());
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&layout.lock)
        .map_err(|e| io("open", &layout.lock, e))?;
    lock.lock().map_err(|e| io("lock", &layout.lock, e))?;
    let now = stamp_of(layout);
    if now.is_some() && std::fs::read_to_string(&layout.stamp).ok() == now {
        return Ok(Ensured::Current);
    }
    build()?;
    if !layout.archive.is_file() {
        return Err(format!(
            "lane_exit: the runtime build finished but {} is not beside {}",
            layout.archive.display(),
            layout.wolf.display()
        ));
    }
    let stamp = stamp_of(layout).ok_or_else(|| {
        format!(
            "lane_exit: cannot read {} or {} after the build",
            layout.wolf.display(),
            layout.archive.display()
        )
    })?;
    std::fs::write(&layout.stamp, stamp).map_err(|e| io("write", &layout.stamp, e))?;
    drop(lock);
    Ok(Ensured::Built)
}

/// `len:nanoseconds` of a file's modification time; `None` when absent.
fn identity(p: &Path) -> Option<String> {
    let m = std::fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", m.len(), t.as_nanos()))
}

fn stamp_of(layout: &Layout) -> Option<String> {
    Some(format!(
        "v1 wolf {} runtime {}\n",
        identity(&layout.wolf)?,
        identity(&layout.archive)?
    ))
}

/// `cargo build -p wolf_rt` into `wolf`'s target directory, profile and
/// target. A failure that names an I/O error (a scanner holding the archive
/// on windows) is tried once more after a second.
fn cargo_build(layout: &Layout) -> Result<(), String> {
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["build", "-p", "wolf_rt", "--target-dir"])
        .arg(&layout.target_dir);
    match layout.profile.as_str() {
        "debug" => {}
        "release" => {
            cmd.arg("--release");
        }
        other => {
            cmd.args(["--profile", other]);
        }
    }
    if let Some(t) = &layout.triple {
        cmd.args(["--target", t]);
    }
    let mut last = String::new();
    for attempt in 0..2 {
        let out = cmd
            .output()
            .map_err(|e| format!("lane_exit: cannot run cargo: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        last = format!(
            "lane_exit: `cargo build -p wolf_rt` ({:?}) failed: {}\n{}",
            cmd.get_args().collect::<Vec<_>>(),
            out.status,
            stderr.trim()
        );
        if attempt == 0 && stderr.contains("os error") {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        break;
    }
    Err(last)
}

// ---------------------------------------------------------------------------
// 1b. `wolf`, and the fakes it runs, in a directory of a test's own.

/// `wolf`, with its runtime ready ([`wolf`]), placed as `dir/wolf`
/// (`wolf.exe` on windows), for a test that runs it from a directory of its
/// own: `wolf` finds a ligature, its runtime and `std` beside its own
/// binary. Panics naming both paths when it cannot.
pub fn wolf_in(dir: &Path) -> PathBuf {
    place_wolf(dir, &mut || {})
}

/// [`wolf_in`], calling `during` while the copy's bytes are written
/// (`lane_exit_helper.rs` forks there).
pub fn place_wolf(dir: &Path, during: &mut dyn FnMut()) -> PathBuf {
    let src = Path::new(wolf());
    let dest = dir.join(src.file_name().expect("wolf has a file name"));
    if let Err(e) = place(src, &dest, during) {
        panic!(
            "lane_exit: cannot place {} as {}: {e}",
            src.display(),
            dest.display()
        );
    }
    dest
}

/// An executable script at `path`, a fake tool a test hands to `wolf`,
/// written as [`wolf_in`] writes its copy and then given `mode`.
#[cfg(unix)]
pub fn write_exe(path: &Path, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let name = path.file_name().expect("a file name").to_string_lossy();
    let src = path.with_file_name(format!(".{name}.lane-exit"));
    std::fs::write(&src, text)
        .unwrap_or_else(|e| panic!("lane_exit: cannot write {}: {e}", src.display()));
    if let Err(e) = place(&src, path, &mut || {}) {
        panic!("lane_exit: cannot place {}: {e}", path.display());
    }
    let _ = std::fs::remove_file(&src);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("lane_exit: cannot chmod {}: {e}", path.display()));
}

/// `src` copied to `dest` (replaced), with `src`'s mode less the umask, and
/// `during` called while the bytes are written. [`wolf_in`] and
/// [`write_exe`] place through it. On unix the copy is a `cp` child's, so
/// this process never holds `dest` open for writing: a child that another
/// test thread forks keeps every descriptor this process has until its own
/// exec, and Linux refuses to run a file that any process holds open for
/// writing (`Text file busy`, wolf-lang#928). Windows starts a child
/// without a fork and opens files uninheritable, so it copies in this
/// process.
pub fn place(src: &Path, dest: &Path, during: &mut dyn FnMut()) -> std::io::Result<()> {
    let _ = std::fs::remove_file(dest);
    #[cfg(unix)]
    {
        let cp = Command::new("cp")
            .arg(src)
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        during();
        let out = cp.wait_with_output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "`cp {} {}`: {}: {}",
                src.display(),
                dest.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(src, dest)?;
        during();
    }
    Ok(())
}

/// In-process executable placement with a hook while the destination is open.
/// The Linux regression rows use the hook to fork in the copy window.
pub fn copy_exe_in_process(
    src: &Path,
    dest: &Path,
    during: &mut dyn FnMut(),
) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut src = File::open(src)?;
        let mut dest = File::create(dest)?;
        std::io::copy(&mut src, &mut dest)?;
        dest.set_permissions(src.metadata()?.permissions())?;
        during();
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::fs::copy(src, dest)?;
        during();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. The skip.

/// What a run may skip: parsed once from `WOLF_TEST_SKIP` and
/// `WOLF_TEST_NATIVE_REQUIRE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// `WOLF_TEST_NATIVE_REQUIRE=1`: nothing may skip.
    pub require: bool,
    /// The machines named by `WOLF_TEST_SKIP`, each with its reason.
    pub skips: Vec<(Machine, String)>,
}

impl Policy {
    /// The policy from the two variables' values (`None` when unset; an
    /// empty value is unset). A malformed value is an error, by name.
    pub fn parse(skip: Option<&str>, require: Option<&str>) -> Result<Policy, String> {
        let require = match require.map(str::trim).filter(|v| !v.is_empty()) {
            None | Some("0") => false,
            Some("1") => true,
            Some(v) => return Err(format!("{REQUIRE_VAR}={v:?}: it is `1`, `0` or unset")),
        };
        let mut skips: Vec<(Machine, String)> = Vec::new();
        if let Some(list) = skip.filter(|v| !v.trim().is_empty()) {
            for entry in list.split(';') {
                let bad = |why: &str| {
                    format!(
                        "{SKIP_VAR}={list:?}: {why}; each entry is `machine=reason`, \
                         `;`-separated, the machine `native` or `release` and the reason \
                         not empty, e.g. {SKIP_VAR}='release=no clang 15 on this host'"
                    )
                };
                let (m, reason) = entry
                    .split_once('=')
                    .ok_or_else(|| bad(&format!("{:?} names no reason", entry.trim())))?;
                let machine = match m.trim() {
                    "native" => Machine::Native,
                    "release" => Machine::Release,
                    "checked" => return Err(bad("the checked machine is never skipped")),
                    other => return Err(bad(&format!("{other:?} is not a machine"))),
                };
                let reason = reason.trim();
                if reason.is_empty() {
                    return Err(bad(&format!("{} names an empty reason", machine.name())));
                }
                if skips.iter().any(|(s, _)| *s == machine) {
                    return Err(bad(&format!("{} is named twice", machine.name())));
                }
                skips.push((machine, reason.to_string()));
            }
        }
        if require && !skips.is_empty() {
            return Err(format!(
                "{REQUIRE_VAR}=1 allows no skip, and {SKIP_VAR} names {}",
                skips
                    .iter()
                    .map(|(m, _)| m.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Ok(Policy { require, skips })
    }

    /// The reason this run gave for skipping `machine`, if it named it.
    pub fn reason(&self, machine: Machine) -> Option<&str> {
        self.skips
            .iter()
            .find(|(m, _)| *m == machine)
            .map(|(_, r)| r.as_str())
    }
}

/// This process's policy, from its environment.
pub fn policy() -> &'static Policy {
    static POLICY: OnceLock<Result<Policy, String>> = OnceLock::new();
    let p = POLICY.get_or_init(|| {
        let skip = std::env::var(SKIP_VAR).ok();
        let require = std::env::var(REQUIRE_VAR).ok();
        Policy::parse(skip.as_deref(), require.as_deref())
    });
    match p {
        Ok(p) => p,
        Err(e) => panic!("lane_exit: {e}"),
    }
}

/// The verdict on one run of `wolf` on `machine`: `true` when the machine
/// was refused and the skip is allowed (the caller skips the row, and it
/// is counted); `false` when the row ran (the caller then reads its
/// outcome). Every other refusal FAILS the calling test here. See the
/// module doc for the order; `what` names the run in messages.
pub fn skipped(out: &Output, machine: impl Into<Machine>, what: &str) -> bool {
    let machine = machine.into();
    match verdict(out, machine, what, policy()) {
        Verdict::Ran => {
            if machine != Machine::Checked {
                record(&["row", machine.name(), "ran", "-", &test_name(), what]);
            }
            false
        }
        Verdict::Skipped(tier, reason) => {
            let test = test_name();
            uncaptured(&format!(
                "wolf-lanes: SKIP {} ({reason}) in {test}: {what}",
                tier.name()
            ));
            record(&["row", tier.name(), "skipped", &reason, &test, what]);
            true
        }
    }
}

/// [`skipped`] under an explicit policy, writing nothing (the helper's
/// own tests): `true` for a skip.
pub fn judge(out: &Output, machine: Machine, what: &str, policy: &Policy) -> bool {
    matches!(verdict(out, machine, what, policy), Verdict::Skipped(..))
}

/// What [`skipped`] decided about one run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The row ran: the caller reads its outcome.
    Ran,
    /// The machine was refused and the skip is allowed, with the reason.
    Skipped(Machine, String),
}

/// The decision itself; every refusal that is not allowed fails here.
pub fn verdict(out: &Output, machine: Machine, what: &str, policy: &Policy) -> Verdict {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let full = || format!("full stderr:\n{}", stderr.trim());
    // The backend's named refusal of this host, at any exit: decided by
    // the message against the host, never by the test.
    for (tier, marker) in [
        (Machine::Release, RELEASE_HOST_REFUSAL),
        (Machine::Native, NATIVE_HOST_REFUSAL),
    ] {
        if stderr.contains(marker) || stdout.contains(marker) {
            assert!(
                !tier.served(),
                "{what}: the {} tier refused this host by name, and this host is one it \
                 serves: a backend that refuses its own host is a defect, never a skip \
                 (wolf-lang#1366). {}",
                tier.name(),
                full()
            );
            assert!(
                !policy.require,
                "{what}: the {} tier does not serve this host, and {REQUIRE_VAR}=1 allows \
                 no skip. {}",
                tier.name(),
                full()
            );
            return Verdict::Skipped(tier, "platform: the tier does not serve this host".into());
        }
    }
    if out.status.code() != Some(2) {
        return Verdict::Ran;
    }
    judge_failures(out, what);
    if machine == Machine::Checked {
        return Verdict::Ran;
    }
    if let Some(line) = stderr.lines().find(|l| l.contains(NO_RUNTIME_MARKER)) {
        panic!(
            "{what}: the {} machine found no runtime archive: {line}\nlane_exit::wolf() \
             builds it before every run, so this `wolf` did not come from it, or the \
             archive was replaced under it; never a skip (wolf-lang#1366, wolf-lang#1369)\n{}",
            machine.name(),
            full()
        );
    }
    assert!(
        !policy.require,
        "{what}: the {} machine refused (exit 2) and {REQUIRE_VAR}=1 allows no skip. {}",
        machine.name(),
        full()
    );
    match policy.reason(machine) {
        Some(reason) => Verdict::Skipped(machine, format!("asked: {reason}")),
        None => panic!(
            "{what}: the {m} machine refused (exit 2) and no skip was asked for by name. A \
             refused machine fails the gate unless the run names it and why: \
             {SKIP_VAR}='{m}=<reason>' (wolf-lang#1366).\n{}",
            full(),
            m = machine.name(),
        ),
    }
}

/// An exit 2 that is never a refusal fails here: an internal compiler
/// error (wolf-lang#471), a link error (wolf-lang#620), a compile error.
fn judge_failures(out: &Output, what: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Some(line) = stderr.lines().find(|l| l.contains(ICE_MARKER)) {
        panic!(
            "{what} hit an internal compiler error (exit 2), not an environment \
             refusal: an ICE fails the gate, never skips it (wolf-lang#471): {line}\n\
             full stderr:\n{}",
            stderr.trim()
        );
    }
    if let Some(line) = stderr
        .lines()
        .find(|l| LINK_ERROR_MARKERS.iter().any(|m| l.contains(m)))
    {
        panic!(
            "{what} failed to LINK (exit 2), not an environment refusal: a symbol the \
             objects disagree on is a compiler defect, never a skip (wolf-lang#620): \
             {line}\nfull stderr:\n{}",
            stderr.trim()
        );
    }
    if let Some(line) = stderr.lines().find(|l| l.contains(COMPILE_ERROR_MARKER)) {
        panic!(
            "{what}: {line} (exit 2): a program that does not compile is never a host \
             that cannot run it, and no skip hides it (wolf-lang#1366)\nfull stderr:\n{}",
            stderr.trim()
        );
    }
}

// ---------------------------------------------------------------------------
// 2b. What a test cannot do here.

/// How much of the test a skip takes with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The test does nothing: its `ok` says nothing.
    Whole,
    /// The rest of the test still runs.
    Part,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::Whole => "whole",
            Scope::Part => "part",
        }
    }
}

/// The path to the reference interpreter.
const LUPIN_VAR: &str = "LUPIN";
/// Set by a job that arranged for an interpreter: none is a failure there.
const LUPIN_REQUIRE_VAR: &str = "WOLF_PAIRING_REQUIRE_SIBLING";

/// The reference interpreter, counted as run; or `None`, and the skip is
/// said and counted as [`absent`] does. A job that set
/// `WOLF_PAIRING_REQUIRE_SIBLING` fetched one, so there a missing one fails
/// the test: a gate that skips over its own broken fetch is not a gate.
/// Call it once for each thing the interpreter is asked.
#[track_caller]
pub fn lupin(scope: Scope) -> Option<PathBuf> {
    let at = std::panic::Location::caller();
    if let Some(found) = sibling() {
        let at = format!("{}:{}", at.file(), at.line());
        record(&["row", "lupin", "ran", "-", &test_name(), &at]);
        return Some(found);
    }
    let set = std::env::var_os(LUPIN_VAR).map_or_else(
        || format!("{LUPIN_VAR} is not set"),
        |p| format!("{LUPIN_VAR}={} is no file", Path::new(&p).display()),
    );
    assert!(
        std::env::var_os(LUPIN_REQUIRE_VAR).is_none(),
        "{LUPIN_REQUIRE_VAR} is set and there is no sibling interpreter ({set}): whoever set it \
         arranged for one, so the arrangement failed (wolf-lang#253)"
    );
    absent(scope, "lupin", &format!("no sibling interpreter: {set}"));
    None
}

/// `LUPIN`, or the release build of a `wolf-interp` checkout beside an
/// ancestor of this one. Absolute, since a test may run it elsewhere.
fn sibling() -> Option<PathBuf> {
    let found = match std::env::var_os(LUPIN_VAR) {
        Some(p) => Some(PathBuf::from(p)),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .skip(1)
            .map(|d| d.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file()),
    }?;
    found
        .is_file()
        .then(|| std::path::absolute(&found).unwrap_or(found))
}

/// Say, past the harness's capture, that this test does less than its name
/// says because `need` is missing here, and write it down. `need` is one
/// lower-case word, the one `ci/skips/` lists the skip by; `why` is for a
/// reader. The log has it once for each test and need, the ledger every
/// time.
#[track_caller]
pub fn absent(scope: Scope, need: &str, why: &str) {
    static SAID: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    assert!(
        need.starts_with(|c: char| c.is_ascii_lowercase())
            && need
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "lane_exit: {need:?} is not one lower-case word"
    );
    let at = std::panic::Location::caller();
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let test = test_name();
    let key = (test.clone(), need.to_string());
    let mut said = SAID.lock().unwrap_or_else(|p| p.into_inner());
    if !said.contains(&key) {
        said.push(key);
        uncaptured(&format!("wolf-lanes: SKIP {need} ({why}) in {test}"));
    }
    drop(said);
    let at = format!("{}:{}", at.file(), at.line());
    record(&["skip", scope.name(), need, &why, &test, &at]);
}

// ---------------------------------------------------------------------------
// 3. The ledger, and lines the harness does not capture.

/// The running test's name (libtest names each test's thread after it).
fn test_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string()
}

/// One line on the process's standard error handle. libtest captures
/// `eprintln!` for a passing test, not writes to the handle itself.
fn uncaptured(line: &str) {
    let mut e = std::io::stderr().lock();
    let _ = e.write_all(format!("{line}\n").as_bytes());
    let _ = e.flush();
}

fn ledger() -> Option<&'static Mutex<File>> {
    static LEDGER: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    LEDGER
        .get_or_init(|| {
            let dir = PathBuf::from(std::env::var_os(LEDGER_VAR).filter(|v| !v.is_empty())?);
            std::fs::create_dir_all(&dir)
                .unwrap_or_else(|e| panic!("lane_exit: {LEDGER_VAR}={}: {e}", dir.display()));
            let stem = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "test".to_string());
            let path = dir.join(format!("{stem}.{}.tsv", std::process::id()));
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap_or_else(|e| panic!("lane_exit: ledger {}: {e}", path.display()));
            Some(Mutex::new(f))
        })
        .as_ref()
}

/// One ledger line: the fields tab-separated, any tab or line break in a
/// field turned into a space.
fn record(fields: &[&str]) {
    let Some(ledger) = ledger() else {
        return;
    };
    let line = fields
        .iter()
        .map(|f| f.replace(['\t', '\n', '\r'], " "))
        .collect::<Vec<_>>()
        .join("\t");
    let mut f = ledger.lock().unwrap_or_else(|p| p.into_inner());
    f.write_all(format!("{line}\n").as_bytes())
        .unwrap_or_else(|e| panic!("lane_exit: ledger write: {e}"));
}
