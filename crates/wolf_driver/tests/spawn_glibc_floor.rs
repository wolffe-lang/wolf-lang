//! wolf-lang#1243: a program that spawns, built on a glibc 2.39 host, needs
//! only what it calls.
//!
//! The runtime spawns through the Rust standard library's `Command`. On
//! glibc its `posix_spawn` path declares `pidfd_spawnp` and `pidfd_getpid`
//! as extern-weak statics (Rust 1.97.1,
//! `library/std/src/sys/process/unix/unix.rs`). A link on a host whose
//! libc has them (2.39 and later) imports both at `GLIBC_2.39` with a
//! version need not marked weak, so the loader refuses the program on any
//! older glibc before `main`. std reads the two pointers only under the
//! unstable `create_pidfd`, which the runtime never asks for, so the
//! import buys nothing.
//!
//! Six rows:
//!
//! - `spawn_needs_no_newer_glibc`: a spawning program, built on the default
//!   line and on selected `cc -fuse-ld=bfd` and `cc -fuse-ld=lld` lines,
//!   holds neither function in its dynamic symbol table (no import, and no
//!   definition exported over libc's), sets no pointer to its own load
//!   address, needs no `GLIBC_2.39`, needs nothing above 2.35 (2.35 only
//!   for #1242's `_dl_find_object`, on the default line), and runs.
//! - `spawn_starts_on_older_glibc`: those binaries start and spawn in stock
//!   images of older glibc, with no network.
//! - `spawn_asks_for_no_pidfd`: the shipped binary's spawn, under `strace`,
//!   asks the kernel for no pidfd and reads no pid through one (no
//!   `CLONE_PIDFD`, no `pidfd_open`, no `PIDFD_GET_INFO` ioctl, no open of a
//!   `/fdinfo/` path), and the child still exits 7.
//! - `spawn_defines_the_two_names_hidden`: in each spawning binary both
//!   names are defined functions with hidden visibility, in a real section.
//! - `no_spawn_reaches_neither`: a program that never spawns names neither
//!   function in its dynamic symbol table, needs no `GLIBC_2.39`, and holds
//!   none of std's code that refers to them. Where the runtime's definitions
//!   and anchor remain (GNU ld keeps a hidden definition of a name a linked
//!   library also defines, even unreferenced; lld drops it), they are
//!   hidden functions of at most 64 bytes in all, reported, so growth fails.
//! - `std_pidfd_references_are_known`: the sentinel. The pinned toolchain's
//!   std rlib for this target holds relocations against the two names in
//!   exactly the functions recorded here, so a toolchain bump that moves or
//!   adds one fails, and that is the day to re-read std.

#![cfg(all(target_os = "linux", target_env = "gnu"))]

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The fixture: one spawn through `os_spawn_fds` (an empty map is the
/// hookless spawn, std's `posix_spawn` path) and its status.
const FIXTURE: &str = r#"fn main() -> !int {
    var args = List[str]()
    (mut args).push("-c")
    (mut args).push("exit 7")
    let none = List[int]()
    let h = os_spawn_fds("/bin/sh", args, none) else |_| {
        print("spawn refused")
        return 1
    }
    let code = os_wait(h) else |_| {
        print("wait refused")
        return 1
    }
    print("child exited {code}")
    0
}
"#;

const SPAWNED: &str = "child exited 7";

/// A program that never spawns.
const NO_SPAWN: &str = r#"fn main() -> !int {
    print("no spawn here")
    0
}
"#;

/// The runtime's anchor for its two definitions: the spawn code refers to
/// it, so a spawning program always carries them.
const ANCHOR: &str = "__wolf_rt_pidfd_absent_anchor";

fn wolf() -> &'static str {
    env!("CARGO_BIN_EXE_wolf")
}

fn scratch(test: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("spawn_glibc_floor")
        .join(test);
    if d.exists() {
        std::fs::remove_dir_all(&d).expect("old scratch removed");
    }
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

/// How a binary was linked: the driver's default line, or a selected `cc`
/// wrapper that forces one linker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Line {
    Default,
    Bfd,
    Lld,
}

impl Line {
    fn name(self) -> &'static str {
        match self {
            Line::Default => "default",
            Line::Bfd => "selected cc -fuse-ld=bfd",
            Line::Lld => "selected cc -fuse-ld=lld",
        }
    }
}

fn on_path(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The fixture built on `line` into `dir`; `None` where this host cannot
/// build the native tier (a loud skip, refused under
/// `WOLF_TEST_NATIVE_REQUIRE`).
fn build(dir: &Path, line: Line) -> Option<PathBuf> {
    build_program(dir, line, FIXTURE, "spawner")
}

/// `source` built on `line` as `dir/<line>/<name>` (the spawner) or
/// `dir/<name>-<line>/<name>` (any other program).
fn build_program(dir: &Path, line: Line, source: &str, name: &str) -> Option<PathBuf> {
    let sub = format!("{line:?}").to_lowercase();
    let at = if name == "spawner" {
        dir.join(sub)
    } else {
        dir.join(format!("{name}-{sub}"))
    };
    std::fs::create_dir_all(&at).expect("program dir");
    let entry = at.join("main.lu");
    std::fs::write(&entry, source).expect("fixture written");
    let exe = at.join(name);
    let mut cmd = Command::new(wolf());
    cmd.env_remove("WOLF_LD")
        .arg("build")
        .arg(&entry)
        .arg("-o")
        .arg(&exe)
        .arg("--no-cache");
    if line != Line::Default {
        let script = match line {
            Line::Bfd => "#!/bin/sh\nexec cc -fuse-ld=bfd \"$@\"\n",
            Line::Lld => "#!/bin/sh\nexec cc -fuse-ld=lld \"$@\"\n",
            Line::Default => unreachable!("the default line has no wrapper"),
        };
        let wrapper = at.join("cc-wrapper");
        std::fs::write(&wrapper, script).expect("wrapper written");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("wrapper executable");
        cmd.arg(format!("--linker={}", wrapper.display()));
    }
    let out = cmd.output().expect("wolf build runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    if lane_exit::environment_refusal(&out, "wolf build") {
        assert!(
            std::env::var_os("WOLF_TEST_NATIVE_REQUIRE").is_none(),
            "required tier unavailable: {stderr}"
        );
        eprintln!(
            "SKIP: {}: this host cannot build the native tier: {}",
            line.name(),
            stderr.trim()
        );
        return None;
    }
    assert!(
        out.status.success(),
        "wolf build ({}) failed: {stderr}",
        line.name()
    );
    Some(exe)
}

/// This host's glibc version, `(major, minor)`, from `getconf`.
fn host_glibc() -> Option<(u32, u32)> {
    let out = Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let v = text.trim().strip_prefix("glibc ")?;
    let (major, minor) = v.split_once('.')?;
    Some((major.parse().ok()?, minor.split('.').next()?.parse().ok()?))
}

fn readelf(args: &[&str], exe: &Path) -> String {
    let out = Command::new("readelf")
        .args(args)
        .arg(exe)
        .output()
        .expect("readelf runs (binutils, which the native tier's link needs anyway)");
    assert!(
        out.status.success(),
        "readelf {args:?} {}: {}",
        exe.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The `GLIBC_2.N` versions `exe` needs, as minor numbers.
fn glibc_needs(exe: &Path) -> Vec<u32> {
    let text = readelf(&["-V", "-W"], exe);
    let mut minors: Vec<u32> = text
        .split_whitespace()
        .filter_map(|w| w.strip_prefix("GLIBC_2."))
        .filter_map(|m| m.split('.').next()?.parse().ok())
        .collect();
    minors.sort_unstable();
    minors.dedup();
    minors
}

/// Every dynamic symbol `exe` imports, as (name, version). A line of
/// `readelf --dyn-syms -W` reads `N: VALUE SIZE TYPE BIND VIS UND name@VERSION (n)`:
/// the name is the word after `UND`.
fn und_symbols(exe: &Path) -> Vec<(String, Option<String>)> {
    readelf(&["--dyn-syms", "-W"], exe)
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace().skip_while(|w| *w != "UND");
            words.next()?;
            let sym = words.next()?;
            let (name, version) = match sym.split_once('@') {
                Some((n, v)) => (n, Some(v.trim_start_matches('@').to_string())),
                None => (sym, None),
            };
            Some((name.to_string(), version))
        })
        .collect()
}

/// The dynamic symbols `exe` imports at `GLIBC_2.<minor>`.
fn imports_at(exe: &Path, minor: u32) -> Vec<String> {
    let want = format!("GLIBC_2.{minor}");
    und_symbols(exe)
        .into_iter()
        .filter(|(_, v)| v.as_deref() == Some(want.as_str()))
        .map(|(n, _)| n)
        .collect()
}

/// How one `readelf --dyn-syms -W` line holds the symbol `name`, at any
/// version: `imports` (`UND`), `exports` (defined in the program, so it
/// would stand in for libc's for everyone), or not at all.
fn dynsym_use(line: &str, name: &str) -> Option<&'static str> {
    let mut words = line.split_whitespace();
    if !words.clone().any(|w| w.split('@').next() == Some(name)) {
        return None;
    }
    Some(if words.any(|w| w == "UND") {
        "imports"
    } else {
        "exports"
    })
}

/// Every way `exe`'s dynamic symbol table holds `name`.
fn dynamic_uses(exe: &Path, name: &str) -> Vec<&'static str> {
    readelf(&["--dyn-syms", "-W"], exe)
        .lines()
        .filter_map(|l| dynsym_use(l, name))
        .collect()
}

/// Whether one `readelf -r -W` line sets a pointer to the program's own load
/// address: an `R_*_RELATIVE` whose addend is 0. Nothing in a program points
/// at its ELF header, so such a line is a symbol the linker took as
/// section-relative though its value was meant as an absolute 0 (what GNU ld
/// does with `--defsym=…=0` in a PIE: the pointer std tests reads the load
/// address, not null).
fn sets_load_address(line: &str) -> bool {
    let w: Vec<&str> = line.split_whitespace().collect();
    w.len() == 4 && w[2].ends_with("_RELATIVE") && w[3].chars().all(|c| c == '0')
}

/// The row's judgement of one binary; `Err` names every way it fails.
fn judge(exe: &Path, line: Line) -> Result<String, String> {
    let needs = glibc_needs(exe);
    let mut wrong = Vec::new();
    for f in ["pidfd_spawnp", "pidfd_getpid"] {
        for how in dynamic_uses(exe, f) {
            wrong.push(format!("{how} {f}"));
        }
    }
    let at_base = readelf(&["-r", "-W"], exe)
        .lines()
        .filter(|l| sets_load_address(l))
        .count();
    if at_base > 0 {
        wrong.push(format!(
            "{at_base} pointers set to the load address (R_*_RELATIVE, addend 0)"
        ));
    }
    let relr = readelf(&["-S", "-W"], exe).contains(".relr.dyn");
    if needs.contains(&39) {
        wrong.push("needs GLIBC_2.39".to_string());
    }
    let top = needs.last().copied().unwrap_or(0);
    let allowed = if line == Line::Default { 35 } else { 34 };
    if top > allowed {
        wrong.push(format!("needs GLIBC_2.{top}, above 2.{allowed}"));
    }
    if line == Line::Default && needs.contains(&35) {
        let at35 = imports_at(exe, 35);
        if at35.iter().any(|s| s != "_dl_find_object") {
            wrong.push(format!(
                "imports at GLIBC_2.35 beyond #1242's _dl_find_object: {at35:?}"
            ));
        }
    }
    let run = Command::new(exe)
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    let stdout = String::from_utf8_lossy(&run.stdout);
    if !run.status.success() || stdout.trim() != SPAWNED {
        wrong.push(format!(
            "ran {:?}: {stdout:?} {:?}",
            run.status,
            String::from_utf8_lossy(&run.stderr)
        ));
    }
    let mut report = format!("needs GLIBC_2.{needs:?}");
    if relr {
        report.push_str(
            "; packed relative relocations (.relr.dyn) present, whose addends this row does not read",
        );
    }
    if wrong.is_empty() {
        Ok(report)
    } else {
        Err(format!("{report}; {}", wrong.join("; ")))
    }
}

/// Which linker the driver's default line uses here: lld when the driver
/// finds it, else the system `ld`.
fn default_linker() -> &'static str {
    if on_path("ld.lld") {
        "lld (found by the driver)"
    } else {
        "the system ld"
    }
}

#[test]
fn spawn_needs_no_newer_glibc() {
    // The detectors first, on planted lines, so the row can see an import,
    // an exported definition and a pointer set to the load address.
    assert!(sets_load_address(
        "00000000000a99c0  0000000000000008 R_X86_64_RELATIVE                 0"
    ));
    assert!(!sets_load_address(
        "0000000000003db8  0000000000000008 R_X86_64_RELATIVE                 1170"
    ));
    assert!(!sets_load_address(
        "0000000000004010  0000000000000025 R_X86_64_IRELATIVE                0"
    ));
    assert!(!sets_load_address(
        "0000000000003fd8  0000000100000006 R_X86_64_GLOB_DAT      0000000000000000 __libc_start_main@GLIBC_2.34 + 0"
    ));
    let sym = |l: &str| dynsym_use(l, "pidfd_spawnp");
    assert_eq!(
        sym(
            "     5: 0000000000000000     0 FUNC    WEAK   DEFAULT  UND pidfd_spawnp@GLIBC_2.39 (12)"
        ),
        Some("imports")
    );
    assert_eq!(
        sym("    12: 0000000000000000     0 NOTYPE  GLOBAL DEFAULT  ABS pidfd_spawnp"),
        Some("exports")
    );
    assert_eq!(
        sym(
            "     7: 0000000000000000     0 FUNC    GLOBAL DEFAULT  UND posix_spawnp@GLIBC_2.15 (3)"
        ),
        None
    );
    assert_eq!(
        sym("    13: 0000000000000000     0 NOTYPE  GLOBAL DEFAULT  ABS pidfd_spawnp_planted"),
        None
    );
    let dir = scratch("needs");
    let glibc = host_glibc();
    let can_show = glibc.is_some_and(|g| g >= (2, 39));
    eprintln!(
        "REPORT spawn_glibc_floor host glibc {glibc:?}: {}",
        if can_show {
            "has pidfd_spawnp, so this host can show the defect"
        } else {
            "has no pidfd_spawnp, so this host cannot show the defect; the row still holds"
        }
    );
    let mut lines = vec![Line::Default, Line::Bfd];
    if on_path("ld.lld") {
        lines.push(Line::Lld);
    } else {
        eprintln!(
            "REPORT spawn_glibc_floor: no ld.lld on PATH, so the selected lld line did not run here"
        );
    }
    let mut failed = Vec::new();
    for line in lines {
        let Some(exe) = build(&dir, line) else {
            continue;
        };
        let linker = if line == Line::Default {
            default_linker()
        } else {
            line.name()
        };
        match judge(&exe, line) {
            Ok(r) => eprintln!(
                "REPORT spawn_glibc_floor {} ({linker}): ok, {r}",
                line.name()
            ),
            Err(e) => {
                eprintln!("REPORT spawn_glibc_floor {} ({linker}): {e}", line.name());
                failed.push(format!("{}: {e}", line.name()));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "a spawning program built here must need only what it calls (#1243): {failed:#?}"
    );
}

/// `WOLF_GLIBC_FLOOR_IMAGES`: `;`-separated `image=line` cells, the image
/// by digest, the line `default` or `selected` (the `cc -fuse-ld=bfd`
/// binary). `WOLF_GLIBC_FLOOR_ENGINE`: `docker` or `podman`.
fn image_cells() -> Option<(String, Vec<(String, Line)>)> {
    let engine = std::env::var("WOLF_GLIBC_FLOOR_ENGINE")
        .ok()
        .filter(|e| !e.is_empty());
    let images = std::env::var("WOLF_GLIBC_FLOOR_IMAGES")
        .ok()
        .filter(|e| !e.is_empty());
    let (Some(engine), Some(images)) = (engine, images) else {
        assert!(
            std::env::var_os("WOLF_GLIBC_FLOOR_REQUIRE").is_none(),
            "WOLF_GLIBC_FLOOR_REQUIRE is set but WOLF_GLIBC_FLOOR_ENGINE or WOLF_GLIBC_FLOOR_IMAGES is not"
        );
        eprintln!(
            "SKIP: spawn_starts_on_older_glibc: no WOLF_GLIBC_FLOOR_ENGINE and WOLF_GLIBC_FLOOR_IMAGES, \
             so the older-glibc images did not run on this box"
        );
        return None;
    };
    let cells = images
        .split(';')
        .filter(|c| !c.trim().is_empty())
        .map(|c| {
            let (image, line) = c
                .rsplit_once('=')
                .unwrap_or_else(|| panic!("cell {c:?} is not image=line"));
            let line = match line.trim() {
                "default" => Line::Default,
                "selected" => Line::Bfd,
                other => panic!("cell {c:?}: line {other:?} is neither default nor selected"),
            };
            (image.trim().to_string(), line)
        })
        .collect();
    Some((engine, cells))
}

#[test]
fn spawn_starts_on_older_glibc() {
    let Some((engine, cells)) = image_cells() else {
        return;
    };
    let dir = scratch("images");
    let mut built = std::collections::HashMap::new();
    let mut failed = Vec::new();
    for (image, line) in cells {
        let exe = match built.entry(line) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let Some(e) = build(&dir, line) else { return };
                v.insert(e)
            }
        };
        let bin_dir = exe.parent().expect("the binary's directory");
        let out = Command::new(&engine)
            .args(["run", "--rm", "--network", "none", "--read-only", "-v"])
            .arg(format!("{}:/w:ro", bin_dir.display()))
            .arg(&image)
            .arg("/w/spawner")
            .stdin(Stdio::null())
            .output()
            .expect("the engine runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let ok = out.status.success() && stdout.trim() == SPAWNED;
        eprintln!(
            "REPORT spawn_glibc_floor image {image} ({}): {} {stdout:?} {:?}",
            line.name(),
            if ok { "ok" } else { "FAILED" },
            String::from_utf8_lossy(&out.stderr).trim()
        );
        if !ok {
            failed.push(image);
        }
    }
    assert!(
        failed.is_empty(),
        "the spawning program did not start and spawn in {failed:?} (#1243)"
    );
}

/// Every way an `strace` line can show a pidfd asked for or read: a clone
/// that carries `CLONE_PIDFD`, a `pidfd_open`, the `PIDFD_GET_INFO` ioctl
/// (by name, or as the raw request an older strace prints: magic 0xff,
/// number 11), or an open of a `/fdinfo/` path (how glibc's
/// `pidfd_getpid` reads a pid).
fn asks_for_pidfd(line: &str) -> bool {
    line.contains("CLONE_PIDFD")
        || line.contains("pidfd_open(")
        || line.contains("PIDFD_GET_INFO")
        || line.contains("_IOC(_IOC_READ|_IOC_WRITE, 0xff, 0xb,")
        || line.contains("/fdinfo/")
}

#[test]
fn spawn_asks_for_no_pidfd() {
    // The detector first, on a planted line, so a row that cannot see a
    // pidfd can never pass for one that saw none.
    assert!(asks_for_pidfd(
        "1234  clone3({flags=CLONE_VM|CLONE_PIDFD|CLONE_VFORK, pidfd=0x7ffd, exit_signal=SIGCHLD}, 88) = 1235"
    ));
    assert!(!asks_for_pidfd(
        "1234  clone3({flags=CLONE_VM|CLONE_VFORK, exit_signal=SIGCHLD, stack=0x7f, stack_size=0x9000}, 88) = 1235"
    ));
    assert!(asks_for_pidfd(
        "1234  ioctl(5, PIDFD_GET_INFO, {mask=PIDFD_INFO_PID}) = 0"
    ));
    assert!(asks_for_pidfd(
        "1234  ioctl(5, _IOC(_IOC_READ|_IOC_WRITE, 0xff, 0xb, 0x50), 0x7ffd) = -1 ENOTTY"
    ));
    assert!(asks_for_pidfd(
        "1234  openat(AT_FDCWD, \"/proc/self/fdinfo/5\", O_RDONLY|O_CLOEXEC) = 6"
    ));
    assert!(!asks_for_pidfd(
        "1234  ioctl(1, TCGETS, {c_iflag=ICRNL|IXON}) = 0"
    ));
    if !on_path("strace") {
        assert!(
            std::env::var_os("WOLF_SYSCALL_REQUIRE_STRACE").is_none(),
            "WOLF_SYSCALL_REQUIRE_STRACE is set and there is no strace on PATH"
        );
        eprintln!(
            "SKIP: spawn_asks_for_no_pidfd: no strace on PATH, so the spawn was not traced on this box"
        );
        return;
    }
    let dir = scratch("pidfd");
    let Some(shipped) = build(&dir, Line::Default) else {
        return;
    };
    let asked = trace_spawn(&dir, &shipped, "default line");
    assert!(
        asked.is_empty(),
        "a wolf spawn asked the kernel for a pidfd or read a pid through one, so the standard \
         library now reaches one on a stable path (#1243): re-read std, and the runtime's \
         definitions of pidfd_spawnp and pidfd_getpid with it: {asked:#?}"
    );
}

/// `exe` run under `strace`: it must spawn and show at least one process
/// or thread creation; returns every line that asks for a pidfd.
fn trace_spawn(dir: &Path, exe: &Path, label: &str) -> Vec<String> {
    let trace = dir.join(format!("trace-{}.txt", label.replace(' ', "-")));
    let out = Command::new("strace")
        .args([
            "-f",
            "-e",
            "trace=clone,clone3,vfork,fork,pidfd_open,ioctl,openat",
            "-o",
        ])
        .arg(&trace)
        .arg(exe)
        .stdin(Stdio::null())
        .output()
        .expect("strace runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        SPAWNED,
        "the traced spawn ({label}) ran: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(&trace).expect("the trace");
    let creations: Vec<&str> = text
        .lines()
        .filter(|l| {
            ["clone(", "clone3(", "vfork(", "fork("]
                .iter()
                .any(|c| l.contains(c))
        })
        .collect();
    eprintln!(
        "REPORT spawn_glibc_floor trace ({label}): {} process or thread creations",
        creations.len()
    );
    for l in &creations {
        eprintln!("REPORT spawn_glibc_floor trace ({label}): {l}");
    }
    assert!(
        !creations.is_empty(),
        "the trace ({label}) saw no creation at all, so it proves nothing: {text}"
    );
    text.lines()
        .filter(|l| asks_for_pidfd(l))
        .map(str::to_string)
        .collect()
}

/// Every entry `readelf -s -W` prints for `name` (both symbol tables, any
/// version), as `[type, bind, visibility, section]`. A line reads
/// `N: VALUE SIZE TYPE BIND VIS NDX NAME`.
fn symtab_entries(exe: &Path, name: &str) -> Vec<[String; 4]> {
    readelf(&["-s", "-W"], exe)
        .lines()
        .filter_map(|l| symtab_entry(l, name))
        .collect()
}

fn symtab_entry(line: &str, name: &str) -> Option<[String; 4]> {
    let w: Vec<&str> = line.split_whitespace().collect();
    (w.len() >= 8 && w[0].ends_with(':') && w[7].split('@').next() == Some(name)).then(|| {
        [
            w[3].to_string(),
            w[4].to_string(),
            w[5].to_string(),
            w[6].to_string(),
        ]
    })
}

/// Whether an entry is a defined function with hidden visibility, in a
/// real section (not `UND`, not `ABS`).
fn defined_hidden(e: &[String; 4]) -> bool {
    e[0] == "FUNC" && e[2] == "HIDDEN" && e[3].parse::<u32>().is_ok()
}

#[test]
fn spawn_defines_the_two_names_hidden() {
    // The detectors first, on planted lines: the head's form under GNU ld
    // and lld, and the three wrong forms (trunk's import, the link-line
    // definition, an exported function).
    let e = |l: &str| symtab_entry(l, "pidfd_spawnp").expect("the planted line parses");
    assert!(defined_hidden(&e(
        "  2752: 00000000000438e0     6 FUNC    GLOBAL HIDDEN    16 pidfd_spawnp"
    )));
    assert!(defined_hidden(&e(
        "  31: 0000000000001c20     6 FUNC    LOCAL  HIDDEN    15 pidfd_spawnp"
    )));
    assert!(!defined_hidden(&e(
        "  61: 0000000000000000     0 FUNC    WEAK   DEFAULT  UND pidfd_spawnp@GLIBC_2.39 (3)"
    )));
    assert!(!defined_hidden(&e(
        "  109: 0000000000000000     0 NOTYPE  GLOBAL DEFAULT  ABS pidfd_spawnp"
    )));
    assert!(!defined_hidden(&e(
        "  110: 00000000000438e0     6 FUNC    GLOBAL DEFAULT   16 pidfd_spawnp"
    )));
    let dir = scratch("hidden");
    let mut lines = vec![Line::Default, Line::Bfd];
    if on_path("ld.lld") {
        lines.push(Line::Lld);
    }
    let mut failed = Vec::new();
    for line in lines {
        let Some(exe) = build(&dir, line) else {
            continue;
        };
        for name in ["pidfd_spawnp", "pidfd_getpid"] {
            let entries = symtab_entries(&exe, name);
            let ok = !entries.is_empty() && entries.iter().all(defined_hidden);
            eprintln!(
                "REPORT spawn_glibc_floor hidden {} {name}: {entries:?} {}",
                line.name(),
                if ok { "ok" } else { "WRONG" }
            );
            if !ok {
                failed.push(format!("{} {name}: {entries:?}", line.name()));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "a spawning program must define pidfd_spawnp and pidfd_getpid itself, as hidden \
         functions (#1243): {failed:#?}"
    );
}

/// std's functions that hold the references to the two names (measured in
/// Rust 1.97.1, `std_pidfd_references_are_known`).
const STD_REFERRERS: [&str; 2] = [
    "std::sys::process::unix::unix::common::Command::spawn",
    "std::sys::pal::unix::linux::pidfd::PidFd::pid",
];

/// Every entry `readelf -s -W` prints for `name`, with its size in bytes.
fn symtab_entries_sized(exe: &Path, name: &str) -> Vec<([String; 4], u64)> {
    readelf(&["-s", "-W"], exe)
        .lines()
        .filter_map(|l| {
            let e = symtab_entry(l, name)?;
            let size = l.split_whitespace().nth(2)?;
            let size = match size.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16).ok()?,
                None => size.parse().ok()?,
            };
            Some((e, size))
        })
        .collect()
}

#[test]
fn no_spawn_reaches_neither() {
    let dir = scratch("nospawn");
    let mut failed = Vec::new();
    for line in [Line::Default, Line::Bfd] {
        let Some(exe) = build_program(&dir, line, NO_SPAWN, "nospawn") else {
            continue;
        };
        let run = Command::new(&exe)
            .stdin(Stdio::null())
            .output()
            .expect("the program runs");
        let stdout = String::from_utf8_lossy(&run.stdout);
        let mut wrong = Vec::new();
        let dynamic: Vec<String> = readelf(&["--dyn-syms", "-W"], &exe)
            .lines()
            .filter(|l| l.contains("pidfd_"))
            .map(|l| l.trim().to_string())
            .collect();
        if !dynamic.is_empty() {
            wrong.push(format!(".dynsym names pidfd_: {dynamic:?}"));
        }
        if glibc_needs(&exe).contains(&39) {
            wrong.push("needs GLIBC_2.39".to_string());
        }
        let reaching: Vec<String> = readelf(&["-s", "-W"], &exe)
            .lines()
            .filter_map(|l| l.split_whitespace().nth(7))
            .map(v0_path)
            .filter(|p| STD_REFERRERS.contains(&p.as_str()))
            .collect();
        if !reaching.is_empty() {
            wrong.push(format!(
                "holds std's code that refers to the names: {reaching:?}"
            ));
        }
        let mut kept = Vec::new();
        let mut bytes = 0;
        for name in ["pidfd_spawnp", "pidfd_getpid", ANCHOR] {
            for (entry, size) in symtab_entries_sized(&exe, name) {
                if !defined_hidden(&entry) {
                    wrong.push(format!("{name} kept, and not a hidden function: {entry:?}"));
                }
                kept.push(format!("{name} {entry:?} {size} bytes"));
                bytes += size;
            }
        }
        if bytes > 64 {
            wrong.push(format!(
                "the kept definitions take {bytes} bytes, above the 64 allowed"
            ));
        }
        if !run.status.success() || stdout.trim() != "no spawn here" {
            wrong.push(format!("ran {:?}: {stdout:?}", run.status));
        }
        eprintln!(
            "REPORT spawn_glibc_floor no-spawn {}: {}; {}",
            line.name(),
            if kept.is_empty() {
                "keeps neither definition nor the anchor".to_string()
            } else {
                format!("keeps {} = {bytes} bytes", kept.join(", "))
            },
            if wrong.is_empty() {
                "ok".to_string()
            } else {
                wrong.join("; ")
            }
        );
        if !wrong.is_empty() {
            failed.push(format!("{}: {}", line.name(), wrong.join("; ")));
        }
    }
    assert!(
        failed.is_empty(),
        "a program that never spawns must import or export neither name, hold none of std's \
         code that refers to them, and keep the definitions, if at all, hidden and within 64 \
         bytes (#1243): {failed:#?}"
    );
}

/// The identifiers of a v0-mangled Rust symbol, joined with `::`, without
/// crate disambiguators (`Cs…_`) or back-references (`B…_`): the same name
/// for the same function on every build of the same std.
fn v0_path(sym: &str) -> String {
    let b = sym.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c == b'B' || (c == b's' && i > 0 && b[i - 1] == b'C') {
            while i < b.len() && b[i] != b'_' {
                i += 1;
            }
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let n: usize = sym[start..i].parse().unwrap_or(0);
            if b.get(i) == Some(&b'_') {
                i += 1;
            }
            let end = (i + n).min(b.len());
            out.push(String::from_utf8_lossy(&b[i..end]).into_owned());
            i = end;
        } else {
            i += 1;
        }
    }
    out.join("::")
}

/// The functions in `rlib` that hold a relocation against either name, as
/// `(function, name) -> relocations`. With function sections, a function's
/// code is the section `.text.<symbol>`.
fn pidfd_holders(rlib: &Path) -> std::collections::BTreeMap<(String, String), usize> {
    use object::{Object, ObjectSection, ObjectSymbol};
    let bytes = std::fs::read(rlib).expect("read the std rlib");
    let ar = object::read::archive::ArchiveFile::parse(&*bytes).expect("parse the std rlib");
    let mut holders = std::collections::BTreeMap::new();
    for m in ar.members() {
        let m = m.expect("member");
        if !String::from_utf8_lossy(m.name()).ends_with(".o") {
            continue;
        }
        let data = m.data(&*bytes).expect("member data");
        let file = object::File::parse(data).expect("parse a std object");
        for section in file.sections() {
            let Ok(sname) = section.name() else { continue };
            for (_, reloc) in section.relocations() {
                let object::RelocationTarget::Symbol(idx) = reloc.target() else {
                    continue;
                };
                let Ok(sym) = file.symbol_by_index(idx) else {
                    continue;
                };
                let Ok(target) = sym.name() else { continue };
                if target == "pidfd_spawnp" || target == "pidfd_getpid" {
                    let holder = v0_path(sname.strip_prefix(".text.").unwrap_or(sname));
                    *holders.entry((holder, target.to_string())).or_insert(0) += 1;
                }
            }
        }
    }
    holders
}

/// The holders measured in Rust 1.97.1's std, by target architecture.
fn recorded_holders(arch: &str) -> Option<Vec<(&'static str, &'static str)>> {
    match arch {
        "x86_64" => Some(vec![
            (
                "std::sys::pal::unix::linux::pidfd::PidFd::pid_planted",
                "pidfd_getpid",
            ),
            (
                "std::sys::process::unix::unix::common::Command::spawn",
                "pidfd_spawnp",
            ),
        ]),
        _ => None,
    }
}

#[test]
fn std_pidfd_references_are_known() {
    // The name reader first, on the two names measured in 1.97.1's std.
    assert_eq!(
        v0_path(
            "_RNvMNtNtNtNtCs2AWtUsOyxgP_3std3sys7process4unix4unixNtNtB4_6common7Command5spawn"
        ),
        "std::sys::process::unix::unix::common::Command::spawn"
    );
    assert_eq!(
        v0_path("_RNvMNtNtNtNtNtCs2AWtUsOyxgP_3std3sys3pal4unix5linux5pidfdNtB2_5PidFd3pid"),
        "std::sys::pal::unix::linux::pidfd::PidFd::pid"
    );
    let arch = std::env::consts::ARCH;
    let Some(recorded) = recorded_holders(arch) else {
        eprintln!(
            "SKIP: std_pidfd_references_are_known: no holders recorded for {arch}, so this \
             target's std was not read"
        );
        return;
    };
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let print = |what: &str| {
        let out = Command::new(&rustc)
            .args(what.split(' '))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("rustc runs");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let version = print("--version");
    let lib = PathBuf::from(print("--print sysroot"))
        .join("lib/rustlib")
        .join(format!("{arch}-unknown-linux-gnu"))
        .join("lib");
    let rlib = std::fs::read_dir(&lib).ok().and_then(|d| {
        d.filter_map(|e| e.ok().map(|e| e.path())).find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libstd-") && n.ends_with(".rlib"))
        })
    });
    let Some(rlib) = rlib else {
        assert!(
            std::env::var_os("WOLF_TEST_NATIVE_REQUIRE").is_none(),
            "no std rlib under {} ({version})",
            lib.display()
        );
        eprintln!(
            "SKIP: std_pidfd_references_are_known: no std rlib under {} ({version})",
            lib.display()
        );
        return;
    };
    let holders = pidfd_holders(&rlib);
    for ((holder, target), n) in &holders {
        eprintln!(
            "REPORT spawn_glibc_floor std ({version}): {holder} -> {target}: {n} relocations"
        );
    }
    let found: Vec<(&str, &str)> = holders
        .keys()
        .map(|(h, t)| (h.as_str(), t.as_str()))
        .collect();
    assert_eq!(
        found,
        recorded,
        "the std rlib ({version}, {}) holds its pidfd references in other functions than those \
         recorded for Rust 1.97.1: re-read std's spawn path, and with it the runtime's \
         definitions of pidfd_spawnp and pidfd_getpid (#1243), then record the new holders",
        rlib.display()
    );
}
