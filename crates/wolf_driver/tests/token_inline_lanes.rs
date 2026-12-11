//! Small multi-block callees with `mut` parameters inline at the WIR level
//! on the release tier (wolf-lang#978): the early-return helper is gone from
//! the codegen report and every tier prints the same; and a holder that
//! read-lends a large local copies no more than its out-of-line twin.
//!
//! Off the release tier's matrix (linux/x86-64 and macOS/aarch64) the
//! release rows say so and stop; the frame row reads a disassembly on
//! Linux and macOS only.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const OFF_MATRIX: bool = !(cfg!(all(target_os = "linux", target_arch = "x86_64"))
    || cfg!(all(target_os = "macos", target_arch = "aarch64")));

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/token_inline")
        .join(name)
}

/// `cargo test -p wolf_driver` does not build the runtime's staticlib,
/// and every native link needs it.
fn ensure_rt_staticlib() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "wolf_rt"])
            .status()
            .expect("cargo builds wolf_rt");
        assert!(status.success(), "wolf_rt staticlib build failed");
    });
}

fn scratch(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("token_inline")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

fn wolf(dir: &Path, args: &[&str]) -> Output {
    Command::new(lane_exit::wolf())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("wolf runs")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The early-return helper is inlined before the partition, so the release
/// report no longer lists it; the checked, native and release tiers print
/// the same and exit the same.
#[test]
fn an_early_return_mut_helper_inlines_and_every_tier_agrees() {
    if OFF_MATRIX {
        eprintln!("SKIP: the release tier does not target this host");
        return;
    }
    ensure_rt_staticlib();
    let dir = scratch("early");
    std::fs::copy(fixture("early_return.lu"), dir.join("p.lu")).expect("copy the fixture");
    let report = wolf(
        &dir,
        &["build", "--release", "--codegen-report", "p.lu", "-o", "r"],
    );
    let err = text(&report.stderr);
    assert!(report.status.success(), "{err}");
    assert!(err.contains("whole-program:"), "no report:\n{err}");
    let listed: Vec<&str> = err.lines().filter(|l| l.starts_with("fn bump ")).collect();
    assert!(
        listed.is_empty(),
        "the helper is still a function after the mid-end: {listed:?}"
    );
    let mut seen = Vec::new();
    for tier in [&["--checked"][..], &[][..], &["--release"][..]] {
        let mut args = vec!["run"];
        args.extend_from_slice(tier);
        args.push("p.lu");
        let out = wolf(&dir, &args);
        seen.push((tier, out.status.code(), text(&out.stdout)));
    }
    for s in &seen {
        assert_eq!(
            (s.1, s.2.as_str()),
            (Some(0), "9 6\n"),
            "tier {:?}: {seen:?}",
            s.0
        );
    }
}

fn number(s: &str) -> u64 {
    let s = s.trim().trim_start_matches(['#', '$']);
    let s = s
        .split(|c: char| !c.is_ascii_hexdigit() && c != 'x')
        .next()
        .unwrap();
    if let Some(hex) = s.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).expect("hex immediate")
    } else {
        s.parse().expect("decimal immediate")
    }
}

/// Explicit stack reservation, excluding saved-register pushes: the
/// reading `read_lend_frames.rs` uses, on both targets' disassembly.
fn frame(dis: &str, name: &str) -> u64 {
    let mut found = false;
    let mut active = false;
    let mut bytes = 0;
    let mut x16 = 0;
    for line in dis.lines() {
        if line.trim_end().ends_with(':') {
            active = line.contains(&format!("W{name}$"));
            found |= active;
            continue;
        }
        if !active {
            continue;
        }
        if let Some(rest) = line.split("mov\tx16, ").nth(1) {
            x16 = number(rest);
        }
        if let Some(rest) = line.split("sub\tsp, sp, ").nth(1) {
            bytes += if rest.trim() == "x16" {
                x16
            } else {
                let n = number(rest);
                if rest.contains("lsl #12") { n << 12 } else { n }
            };
        }
        if line.contains("sub")
            && line.contains(",%rsp")
            && let Some(rest) = line.split('$').nth(1)
        {
            bytes += number(rest);
        }
    }
    assert!(found, "missing non-inlined {name} symbol");
    bytes
}

/// The holder read-lends `b`, a 3,208-byte struct. At the WIR level a
/// by-value struct argument is copied field by field (the backend turns it
/// into a lend when the root is an entry `mut` parameter), so this holder
/// is about 1,200 WIR and far over the 32-WIR cap: a helper small enough to
/// inline can lend a struct of at most about a dozen words. The row guards
/// the large case for any later cap: `wrap` reserves no more than
/// `wrap_out`, its twin whose holder stays a call, on either tier.
#[test]
fn a_lending_holder_copies_no_more_than_its_twin() {
    if !cfg!(any(target_os = "linux", target_os = "macos")) || OFF_MATRIX {
        eprintln!("SKIP: the frame reading runs on the release tier's Linux and macOS hosts");
        return;
    }
    ensure_rt_staticlib();
    let dir = scratch("holder");
    std::fs::copy(fixture("holder.lu"), dir.join("p.lu")).expect("copy the fixture");
    for (tier, flags) in [("native", &[][..]), ("release", &["--release"][..])] {
        let exe = format!("h-{tier}");
        let mut args = vec!["build", "--no-cache"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["p.lu", "-o", &exe]);
        let built = wolf(&dir, &args);
        assert!(built.status.success(), "{tier}: {}", text(&built.stderr));
        let ran = Command::new(dir.join(&exe))
            .output()
            .expect("the program runs");
        assert_eq!(text(&ran.stdout), "holder: 801 801\n", "{tier}");
        let dis = if cfg!(target_os = "macos") {
            Command::new("otool")
                .arg("-tvV")
                .arg(dir.join(&exe))
                .output()
        } else {
            Command::new("objdump")
                .args(["-d", "--no-show-raw-insn"])
                .arg(dir.join(&exe))
                .output()
        }
        .expect("disassembler runs");
        let dis = text(&dis.stdout);
        let holder = dis
            .lines()
            .any(|l| l.ends_with(':') && l.contains("Whold$"));
        eprintln!(
            "holder {tier}: hold is {}",
            if holder { "a function" } else { "inlined" }
        );
        let bytes = frame(&dis, "wrap");
        let twin = frame(&dis, "wrap_out");
        eprintln!("holder {tier}: wrap reserves {bytes} bytes, its twin {twin}");
        assert!(
            bytes <= twin + 256,
            "{tier}: wrap copies the 3,208-byte struct once more than its twin: {bytes} against {twin}"
        );
    }
}
