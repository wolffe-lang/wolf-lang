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
//! Three rows:
//!
//! - `spawn_needs_no_newer_glibc`: a spawning program, built on the default
//!   line and on selected `cc -fuse-ld=bfd` and `cc -fuse-ld=lld` lines,
//!   holds neither function in its dynamic symbol table (no import, and no
//!   definition exported over libc's), sets no pointer to its own load
//!   address, needs no `GLIBC_2.39`, needs nothing above 2.35 (2.35 only
//!   for #1242's `_dl_find_object`, on the default line), and runs.
//! - `spawn_starts_on_older_glibc`: those binaries start and spawn in stock
//!   images of older glibc, with no network.
//! - `spawn_asks_for_no_pidfd`: a spawn asks the kernel for no pidfd, traced
//!   in the shipped binary and in one linked as trunk links (a `cc` wrapper
//!   removes the two definitions), which on a 2.39 host imports both
//!   functions. That is true at trunk too. It is the alarm for the day a std
//!   change starts reaching them on a stable path: in the shipped binary
//!   the null definitions would quietly turn that route off, so only the
//!   as-trunk binary can show it.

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
    AsTrunk,
}

impl Line {
    fn name(self) -> &'static str {
        match self {
            Line::Default => "default",
            Line::Bfd => "selected cc -fuse-ld=bfd",
            Line::Lld => "selected cc -fuse-ld=lld",
            Line::AsTrunk => "selected cc, linked as trunk (#1243's definitions removed)",
        }
    }
}

/// A `cc` that links as trunk did before #1243: it removes the two
/// link-line definitions, so on a 2.39 host the binary imports both
/// functions and std could reach them. Each argument it removes is logged
/// to `cc-wrapper.removed` beside it.
const AS_TRUNK_WRAPPER: &str = r#"#!/bin/sh
for a; do
    shift
    case $a in
    -Wl,--defsym=pidfd_spawnp=0 | -Wl,--defsym=pidfd_getpid=0)
        printf '%s\n' "$a" >> "$0.removed" ;;
    *) set -- "$@" "$a" ;;
    esac
done
exec cc "$@"
"#;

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
    let at = dir.join(format!("{line:?}").to_lowercase());
    std::fs::create_dir_all(&at).expect("program dir");
    let entry = at.join("main.lu");
    std::fs::write(&entry, FIXTURE).expect("fixture written");
    let exe = at.join("spawner");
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
            Line::AsTrunk => AS_TRUNK_WRAPPER,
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

/// Every way an `strace` line can show a pidfd asked for: a clone that
/// carries `CLONE_PIDFD`, or a `pidfd_open`.
fn asks_for_pidfd(line: &str) -> bool {
    line.contains("CLONE_PIDFD") || line.contains("pidfd_open(")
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
    let Some(as_trunk) = build(&dir, Line::AsTrunk) else {
        return;
    };
    let removed =
        std::fs::read_to_string(dir.join("astrunk").join("cc-wrapper.removed")).unwrap_or_default();
    eprintln!(
        "REPORT spawn_glibc_floor: the as-trunk wrapper removed {:?}",
        removed.lines().collect::<Vec<_>>()
    );
    if host_glibc().is_some_and(|g| g >= (2, 39)) {
        assert_eq!(
            dynamic_uses(&as_trunk, "pidfd_spawnp"),
            ["imports"],
            "on a 2.39 host the as-trunk binary must import pidfd_spawnp, or its trace could not \
             see std reach it"
        );
        eprintln!(
            "REPORT spawn_glibc_floor: the as-trunk binary imports pidfd_spawnp, so std could \
             reach it: its trace is the sentinel"
        );
    } else {
        eprintln!(
            "REPORT spawn_glibc_floor: this host's libc has no pidfd_spawnp, so the as-trunk \
             binary's pointers are null too: the traces see only a pidfd asked for another way"
        );
    }
    let mut asked = trace_spawn(&dir, &shipped, "default line");
    asked.extend(trace_spawn(&dir, &as_trunk, "as trunk"));
    assert!(
        asked.is_empty(),
        "a wolf spawn asked the kernel for a pidfd, so the standard library now reaches one on a \
         stable path. If only the as-trunk binary asks, std goes through pidfd_spawnp or \
         pidfd_getpid, and the link-line definitions of both as null (#1243) quietly turn that \
         off in every shipped program: decide whether they still should. If the shipped binary \
         asks too, std reaches a pidfd another way: {asked:#?}"
    );
}

/// `exe` run under `strace`: it must spawn and show at least one process
/// or thread creation; returns every line that asks for a pidfd.
fn trace_spawn(dir: &Path, exe: &Path, label: &str) -> Vec<String> {
    let trace = dir.join(format!("trace-{}.txt", label.replace(' ', "-")));
    let out = Command::new("strace")
        .args(["-f", "-e", "trace=clone,clone3,vfork,fork,pidfd_open", "-o"])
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
