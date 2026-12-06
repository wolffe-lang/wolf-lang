//! `c650e73` acceptance — the release tier at exit-parity with the debug
//! tier over the ENTIRE run-phase corpus.
//!
//! Every `phase: run` corpus file executes through `conform-run` on
//! both native lanes — `--native` (wir → Cranelift → cc, the debug
//! tier) and `--release` (wir → LLVM -O2 → clang, the `c650e73` tier) — and
//! must produce the IDENTICAL verdict and stdout hash. This is the
//! release column of the corpus ledger: checked-lane semantics are
//! preserved bit-for-bit (X3 is profile-independent — checked
//! arithmetic traps identically in release; only the speed changes).
//!
//! Off-target (or without clang/cc) the lanes skip loudly; the linux
//! CI lane provisions both, so a silent skip there is a lane bug.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    env!("CARGO_BIN_EXE_wolf")
}

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus")
}

fn collect_lu(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_lu(&p, out);
        } else if p.extension().is_some_and(|e| e == "lu") {
            out.push(p);
        }
    }
}

/// Header scan: `phase: run` files that are not `member: true`.
fn is_run_entry(src: &str) -> bool {
    let mut run = false;
    for line in src.lines() {
        let Some(rest) = line.trim_start().strip_prefix("//!") else {
            break;
        };
        let rest = rest.trim();
        if rest.strip_prefix("phase:").map(str::trim) == Some("run") {
            run = true;
        }
        if rest.strip_prefix("member:").map(str::trim) == Some("true") {
            return false;
        }
    }
    run
}

/// One conform-run lane: (verdict, stdout sha). `None` only for
/// environment exit-2 (no cc / no clang / no rt staticlib) — loudly.
fn lane(file: &Path, flag: &str) -> Option<(String, String)> {
    let mut cmd = Command::new(wolf());
    cmd.arg("conform-run").arg(file).arg(flag).arg("--json");
    // wolf-lang#409: the method-surface witnesses carry a fixture std root
    // (`corpus/methods/std`), the rule `cargo xtask corpus` applies.
    if let Some(root) = file.parent().map(|d| d.join("std")).filter(|d| d.is_dir()) {
        cmd.arg("--std-root").arg(root);
    }
    let out = cmd.output().expect("wolf runs");
    if lane_exit::environment_refusal(&out, &format!("wolf {flag}")) {
        eprintln!(
            "SKIP: environment cannot run {flag} on {}: {}",
            file.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    assert!(
        out.status.success(),
        "conform-run {flag} failed on {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("observation record parses");
    // The release tier refuses this HOST by name (linux/x86-64 +
    // macOS/aarch64 since `63454f6`): a loud skip, not a verdict (`7a77edd`).
    if flag == "--release"
        && rec["verdict"] == "unsupported"
        && String::from_utf8_lossy(&out.stderr).contains("release tier targets linux/x86-64")
    {
        eprintln!("SKIP: the release tier refuses this host");
        return None;
    }
    Some((
        rec["verdict"].as_str().unwrap_or("").to_string(),
        rec["stdout_sha256"].as_str().unwrap_or("").to_string(),
    ))
}

/// The native lanes link `libwolf_rt.a` found next to the `wolf`
/// binary; `cargo test` alone does not produce the staticlib on a
/// fresh target (CI's release-parity lane silently skipped for
/// exactly this reason). Build it once, deterministically.
fn ensure_rt_staticlib() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "wolf_rt"])
            .status()
            .expect("cargo builds wolf_rt");
        assert!(status.success(), "wolf_rt staticlib build failed");
    });
}

/// The whole run-phase corpus, both tiers, one behavior.
#[test]
fn release_tier_matches_debug_tier_on_the_corpus() {
    ensure_rt_staticlib();
    let root = corpus_root();
    assert!(root.is_dir(), "corpus directory exists");
    let mut files = Vec::new();
    collect_lu(&root, &mut files);
    let runnable: Vec<PathBuf> = files
        .into_iter()
        .filter(|f| {
            std::fs::read_to_string(f)
                .map(|s| is_run_entry(&s))
                .unwrap_or(false)
        })
        .collect();
    assert!(
        runnable.len() >= 50,
        "the run-phase corpus should be substantial (found {})",
        runnable.len()
    );
    let mut checked = 0usize;
    let mut conservatism = 0usize;
    let mut divergences = Vec::new();
    for f in &runnable {
        let Some(debug) = lane(f, "--native") else {
            return; // environment skip (loud)
        };
        let Some(release) = lane(f, "--release") else {
            return;
        };
        checked += 1;
        // [proto.record.unsupported]'s law applies between tiers too: a
        // named refusal on either side is conservatism, never divergence.
        // `5cb458c` emptied this bucket: the release tier's last standing
        // refusal was `func.addr`, which took every conc program with
        // it, and lowering it left NOTHING here that only one tier can
        // run. The branch stays because the law does, not because it
        // currently fires. Both-execute-and-differ is the only
        // divergence.
        if release.0 == "unsupported" || debug.0 == "unsupported" {
            conservatism += 1;
            continue;
        }
        if debug != release {
            divergences.push(format!(
                "{}: debug={debug:?} release={release:?}",
                f.display()
            ));
        }
    }
    eprintln!("release-parity: {checked} checked, {conservatism} conservatism");
    // The conservatism escape must never become a silent exit: if a
    // change turns running files into release-lane refusals, this gate
    // would stay green while comparing nothing. The floor ratchets —
    // raise it when the compared set grows, never lower it to pass.
    let compared = checked - conservatism;
    // `8e6216b` floor 99; `c7b7f02` ratchets to 102 (the corpus grew, and no
    // container program turned into a release-lane refusal); `f58da21`
    // ratchets to 113 — the corpus grew again, and four `phase: wir`
    // headers that both native tiers had been executing all along were
    // advanced to `phase: run`, which is how they entered this set.
    // `5cb458c` ratchets to 132, which is EVERY run-phase entry: the release
    // tier's conc refusal is gone, so the compared set and the checked
    // set are now the same set.
    assert!(
        compared >= 132,
        "the two tiers must stay compared on at least 132 files \
         (compared {compared} of {checked}; {conservatism} refused) — \
         if a refusal grew legitimately, raise the floor deliberately"
    );
    assert!(
        divergences.is_empty(),
        "release tier diverges from debug tier on {} of {checked} file(s):\n{}",
        divergences.len(),
        divergences.join("\n")
    );
    eprintln!("release parity: {checked} corpus file(s), identical verdict + stdout sha");
}
