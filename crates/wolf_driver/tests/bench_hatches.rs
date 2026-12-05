//! The two `8e6216b` measurement hatches, tested — because a benchmark lane
//! built on an env var that silently does nothing is worse than no lane.
//!
//! - `WOLF_MIDEND=0` in release skips the `c055bf8` mid-end and the
//!   whole-program phase, so the IR-volume lane (#70 metric 1) has a real
//!   NAIVE-s41 denominator instead of a guess.
//! - `WOLF_STRIP_FACTS=1` lowers with every fact channel silenced — the
//!   metadata-drop sentinel's control lane (report 10 delta 3), the thing
//!   that prices the bonus channel per commit.
//!
//! Both are MEASUREMENT modes, never supported build modes. These tests
//! assert they do what their consumers assume, and (for strip-facts) that
//! the stripped build still runs and still traps identically — metadata is
//! a bonus (D2), so removing it may cost speed and must never cost
//! correctness.

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    env!("CARGO_BIN_EXE_wolf")
}

fn out_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench-hatch-tests");
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

/// A loop the mid-end has real work to do on, over values it CANNOT
/// fold away.
///
/// The arithmetic rides `List` elements behind `mut`/`read` params, so
/// the annotated lane carries the channels the sentinel exists to
/// price: `noalias` and `dereferenceable` from the param modes,
/// `!alias.scope` on the element traffic, and `!prof` on the overflow
/// check that an opaque element operand keeps. `76820c5` is why this is not
/// the old constant-bounded counter: once the trip-scaled accumulator
/// bound landed, the mid-end proved that fixture's every check away
/// and the "annotated" lane had nothing left to strip — the sentinel
/// would have been measuring nothing against nothing, which is the one
/// thing this test exists to refuse.
/// The header line opts each staged variant out of module formation:
/// until wolf-lang#772 every `emit` tag landed as a sibling `.lu` in one
/// shared directory; each now has a directory of its own ([`stage`]),
/// and the header stays so no build could form one module with a stray
/// sibling.
const SRC: &str = "\
//! member: false

fn blend(mut out: List[int], src: List[int]) {
    var i = 0
    while i < src.len {
        out[i] = (src[i] * 3 + 7) & 1023
        i = i + 1
    }
}

fn main() -> !int {
    var src = List[int]()
    var out = List[int]()
    var i = 0
    while i < 64 {
        (mut src).push(i)
        (mut out).push(0)
        i = i + 1
    }
    blend(mut out, src)
    var acc = 0
    var k = 0
    while k < 64 {
        acc = (acc + out[k]) & 65535
        k = k + 1
    }
    if acc >= 0 { 0 } else { 1 }
}
";

/// Write [`SRC`] as `<tag>.lu` for one build, in a directory of its own:
/// `<tag>.<k>/`, `k` counted across the process (wolf-lang#772, #765, as wolf-lang#761 did
/// for #733); the build's outputs go beside it. libtest runs this
/// file's tests on parallel threads of one process, and a build loads
/// every `.lu` beside its entry to learn whether it is a module member:
/// when every tag shared one directory, each build read the
/// sources the other tests were writing. The names repeat from run to
/// run, so the deletion below only clears a previous process's copy.
fn stage(tag: &str) -> PathBuf {
    static STAGED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let k = STAGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = out_dir().join(format!("{tag}.{k}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let src = dir.join(format!("{tag}.lu"));
    std::fs::write(&src, SRC).expect("write source");
    src
}

/// Emit the release module, optionally with a hatch set. `None` means the
/// release tier is unavailable here (no clang) — skip loudly, never green.
fn emit(tag: &str, env: &[(&str, &str)]) -> Option<String> {
    let src = stage(tag);
    let ll = src.with_extension("ll");
    let mut cmd = Command::new(wolf());
    cmd.arg("build")
        .arg(&src)
        .arg("-o")
        .arg(&ll)
        .arg("--release")
        .arg("--no-cache")
        .arg("--emit=llvm-ir");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("wolf runs");
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("release tier requires clang") || err.contains("targets linux/x86-64"),
            "release emit failed for a reason that is not a missing toolchain:\n{err}"
        );
        eprintln!("bench_hatches: release tier unavailable — skipped");
        return None;
    }
    Some(std::fs::read_to_string(&ll).expect("read emitted IR"))
}

/// Count instructions the way `xtask::t1::count_ir_instructions` does.
fn insts(module: &str) -> usize {
    let mut n = 0;
    let mut depth = 0usize;
    for raw in module.lines() {
        let line = raw.trim();
        if line.starts_with("define") {
            depth += usize::from(line.ends_with('{'));
            continue;
        }
        if depth == 0 {
            continue;
        }
        if line == "}" {
            depth -= 1;
        } else if !line.is_empty()
            && !line.starts_with(';')
            && !(line.ends_with(':') && !line.contains(' '))
        {
            n += 1;
        }
    }
    n
}

#[test]
fn midend_off_really_turns_the_midend_off() {
    let (Some(on), Some(off)) = (
        emit("hatch_on", &[]),
        emit("hatch_off", &[("WOLF_MIDEND", "0")]),
    ) else {
        return;
    };
    let (a, b) = (insts(&on), insts(&off));
    assert!(a > 0 && b > 0, "no instructions were counted: {a} vs {b}");
    // The denominator #70's budget is stated against has to be a real
    // naive lowering. If the hatch stopped working, the two outputs
    // would be IDENTICAL and the IR-volume metric would quietly report
    // 1.00 forever — equality is the broken-hatch signature, and it is
    // what this asserts. Direction is deliberately NOT asserted: since
    // #98 the mid-end versions bounds-guarded loops, and a versioned
    // function is legitimately BIGGER than its naive lowering (guards
    // plus a cloned loop) — the same population fact the loss ledger
    // records for proc_link. This fixture versions (out[i] under an
    // invariant out.len), so it exercises exactly that: the second
    // time this test adapts to a smarter mid-end rather than pinning
    // the mid-end to an older one's shape (see the SRC note above).
    assert!(
        on != off,
        "WOLF_MIDEND=0 produced byte-identical IR ({b} instruction(s)) — the hatch did \
         nothing, so the IR-volume ratio has no denominator"
    );
}

#[test]
fn strip_facts_removes_every_fact_channel() {
    let (Some(on), Some(off)) = (
        emit("facts_on", &[]),
        emit("facts_off", &[("WOLF_STRIP_FACTS", "1")]),
    ) else {
        return;
    };
    // The annotated lane must actually carry facts, or the sentinel would
    // be measuring nothing against nothing.
    assert!(
        on.contains("noalias") || on.contains("!range") || on.contains("!prof"),
        "the annotated lane carries no fact channels at all:\n{on}"
    );
    for channel in [
        "noalias",
        "readonly",
        "dereferenceable",
        "!alias.scope",
        "!invariant.load",
        "!range",
        "!prof",
    ] {
        assert!(
            !off.contains(channel),
            "WOLF_STRIP_FACTS=1 still emitted `{channel}` — the sentinel's control lane is not a \
             control"
        );
    }
}

#[test]
fn a_stripped_build_still_runs_and_still_traps() {
    // D2: metadata is the BONUS channel. Stripping it may cost speed; it
    // must not change a single verdict.
    let src = stage("facts_run");
    let dir = src.parent().expect("the staged source's directory");
    let mut verdicts = Vec::new();
    for env in [None, Some(("WOLF_STRIP_FACTS", "1"))] {
        let bin = dir.join(match env {
            None => "facts_run_on",
            Some(_) => "facts_run_off",
        });
        let mut cmd = Command::new(wolf());
        cmd.arg("build")
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .arg("--release")
            .arg("--no-cache");
        if let Some((k, v)) = env {
            cmd.env(k, v);
        }
        if !cmd.status().expect("wolf runs").success() {
            eprintln!("bench_hatches: release tier unavailable — skipped");
            return;
        }
        let out = Command::new(&bin).output().expect("run built program");
        verdicts.push((out.status.code(), out.stdout));
    }
    assert_eq!(
        verdicts[0], verdicts[1],
        "the stripped lowering changed the program's behaviour — metadata is a bonus channel, \
         never a correctness input"
    );
}

/// #765 (the shape of #733): libtest runs this file's tests on parallel
/// threads of one process, and a build loads every `.lu` beside its
/// entry (module formation reads each sibling to learn whether it
/// is a member). Two stagings must each be alone in their directory, so
/// no build reads, or races, a source another test is writing.
#[test]
fn each_staged_source_is_alone_in_its_directory() {
    let (a, b) = (stage("alone_a"), stage("alone_b"));
    for src in [&a, &b] {
        let dir = src.parent().expect("the staged source's directory");
        let others: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read the staging directory")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "lu") && p != src)
            .collect();
        assert!(
            others.is_empty(),
            "#765: {} shares its directory with {others:?}, which a build of it reads while \
             other tests rewrite them",
            src.display()
        );
    }
}
