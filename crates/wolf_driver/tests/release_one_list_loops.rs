//! wolf-lang#1188 and wolf-lang#1455: `wolf build --release` stopped with an
//! internal compiler error on loops that touch one list in two blocks
//! neither of which dominates the other.
//!
//! The loop versioner compared buffer pointers by value. Each such block
//! loads the list's buffer pointer for itself, licm hoists both loads in
//! front of the loop, and the versioner then saw two lists where there was
//! one: it guarded a buffer against itself, or guarded one pair twice. The
//! release tier's second trip through the passes merged the two loads, and
//! the build stopped at `dropped-fact` in a compiler that verifies once,
//! or at `fact-just` in one that verifies after every pass.
//!
//! Each program runs on the checked machine, native and release, and must
//! print the text written here on all three. The last two rows read the
//! release mid-end's own module: one list gets no overlap fact, and two
//! lists still get theirs.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

/// One program in a directory of its own: a directory is one module.
fn program(name: &str, src: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("release_one_list_loops")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("main.lu");
    std::fs::write(&file, src).expect("write the program");
    file
}

/// (verdict, stdout) of one machine, or `None` on a counted skip.
fn machine(file: &Path, flag: &str) -> Option<(String, String)> {
    let out = Command::new(lane_exit::wolf())
        .arg("conform-run")
        .arg(file)
        .args([flag, "--json"])
        .output()
        .expect("wolf runs");
    if flag != "--checked" && lane_exit::skipped(&out, flag, &format!("wolf {flag}")) {
        return None;
    }
    assert!(
        out.status.success(),
        "conform-run {flag} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout).expect("record parses");
    Some((
        rec["verdict"].as_str().unwrap_or("").to_string(),
        rec["stdout_inline"].as_str().unwrap_or("").to_string(),
    ))
}

fn every_machine_prints(name: &str, src: &str, want: &str) {
    let file = program(name, src);
    let want = ("exit(0)".to_string(), format!("{want}\n"));
    for flag in ["--checked", "--native", "--release"] {
        if let Some(got) = machine(&file, flag) {
            assert_eq!(got, want, "{name} on {flag}");
        }
    }
}

/// What the release mid-end prints for `src`: its counters, then its
/// module. `None` on a counted skip.
fn release_midend(name: &str, src: &str) -> Option<String> {
    let file = program(name, src);
    let out = Command::new(lane_exit::wolf())
        .arg("build")
        .arg(&file)
        .args(["--release", "--no-cache", "-o"])
        .arg(file.with_file_name("prog.bin"))
        .env("WOLF_MIDEND_DUMP", "1")
        .env("WOLF_MIDEND_STATS", "1")
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, "--release", "wolf build --release") {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "wolf build --release failed: {text}");
    Some(text)
}

/// (loops versioned, facts that cite an overlap guard).
fn versioned_and_guarded(midend: &str) -> (usize, usize) {
    let versioned = midend
        .split_once(" loop(s) versioned")
        .and_then(|(before, _)| before.rsplit(' ').next())
        .and_then(|n| n.parse().ok())
        .expect("the counters name the loops versioned");
    let guarded = midend
        .lines()
        .filter(|l| l.trim_start().starts_with("fact noalias ") && l.contains(" : guard "))
        .count();
    (versioned, guarded)
}

/// The issue's program: distinct values copied to the front, behind `||`.
const DEDUP_OR: &str = r#"fn unique(mut a: List[int], all: int) -> int {
    var n = 0
    for i in 0..all {
        if n == 0 || a[i] != a[n - 1] {
            a[n] = a[i]
            n += 1
        }
    }
    n
}

fn main() -> int {
    var a = [1, 1, 2, 3, 3]
    let n = unique(mut a, a.len)
    print("{n} {a[0]} {a[1]} {a[2]}")
    0
}
"#;

#[test]
fn dedup_or() {
    every_machine_prints("dedup_or", DEDUP_OR, "3 1 2 3");
}

/// The same loop with the test in a flag: no short circuit is needed.
const DEDUP_FRESH_FLAG: &str = r#"fn unique(mut a: List[int], all: int) -> int {
    var n = 0
    for i in 0..all {
        var fresh = true
        if n > 0 { fresh = a[i] != a[n - 1] }
        if fresh {
            a[n] = a[i]
            n += 1
        }
    }
    n
}

fn main() -> int {
    var a = [1, 1, 2, 3, 3]
    let n = unique(mut a, a.len)
    print("{n} {a[0]} {a[1]} {a[2]}")
    0
}
"#;

#[test]
fn dedup_fresh_flag() {
    every_machine_prints("dedup_fresh_flag", DEDUP_FRESH_FLAG, "3 1 2 3");
}

/// The smallest cause: the list is read in one arm and written in the other.
const TWO_ARMS: &str = r#"fn f(mut a: List[int], p: int) -> int {
    var t = 0
    for i in 0..a.len {
        if i == p { t += a[i] } else { a[i] = i }
    }
    t
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let _t = f(mut a, 2)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn two_arms() {
    every_machine_prints("two_arms", TWO_ARMS, "0 1 1 3 4 5");
}

/// The stored value need not come from the list.
const STORE_CONSTANT: &str = r#"fn f(mut a: List[int], p: int) {
    for i in 0..a.len {
        if i == p || a[i] < 3 { a[i] = 9 }
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    f(mut a, 4)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn store_constant() {
    every_machine_prints("store_constant", STORE_CONSTANT, "3 9 9 9 9 5");
}

/// A read behind an `if` that may `continue`.
const EARLY_CONTINUE: &str = r#"fn f(mut a: List[int], p: int) {
    for i in 0..a.len {
        if i != p { if a[i] >= 3 { continue } }
        a[i] = 9
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    f(mut a, 4)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn early_continue() {
    every_machine_prints("early_continue", EARLY_CONTINUE, "3 9 9 9 9 5");
}

/// The loop inside another loop.
const NESTED_LOOP: &str = r#"fn f(mut a: List[int], p: int) {
    for k in 0..2 {
        for i in 0..a.len {
            if i == p || a[i] < 3 { a[i] = a[k] }
        }
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    f(mut a, 4)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn nested_loop() {
    every_machine_prints("nested_loop", NESTED_LOOP, "3 3 3 3 3 5");
}

/// The list is a field of a struct lent `mut`.
const STRUCT_FIELD_LIST: &str = r#"struct C { caps: List[int] }

fn g(mut c: C, p: int) {
    for i in 0..c.caps.len {
        if p >= 0 && c.caps[i] < 3 { c.caps[i] = c.caps[p] }
    }
}

fn main() -> int {
    var c = C { caps: [3, 1, 1, 2, 5, 5] }
    g(mut c, 4)
    print("{c.caps[0]} {c.caps[1]} {c.caps[2]} {c.caps[3]} {c.caps[4]} {c.caps[5]}")
    0
}
"#;

#[test]
fn struct_field_list() {
    every_machine_prints("struct_field_list", STRUCT_FIELD_LIST, "3 5 5 5 5 5");
}

/// Four-byte elements.
const ELEMENTS_I32: &str = r#"fn f(mut a: List[i32], p: int) {
    for i in 0..a.len {
        if i == p || a[i] < 3 { a[i] = 9 }
    }
}

fn main() -> int {
    var a: List[i32] = [3, 1, 2]
    f(mut a, 1)
    print("{a[0]} {a[1]} {a[2]}")
    0
}
"#;

#[test]
fn elements_i32() {
    every_machine_prints("elements_i32", ELEMENTS_I32, "3 9 9");
}

/// Float elements.
const ELEMENTS_F64: &str = r#"fn f(mut a: List[f64], p: int) {
    for i in 0..a.len {
        if i == p || a[i] < 3.0 { a[i] = 9.5 }
    }
}

fn main() -> int {
    var a = [3.5, 1.0, 2.0]
    f(mut a, 1)
    print("{a[0]} {a[1]} {a[2]}")
    0
}
"#;

#[test]
fn elements_f64() {
    every_machine_prints("elements_f64", ELEMENTS_F64, "3.5 9.5 9.5");
}

/// wolf-lang#1188's program: the READ list is loaded in two blocks.
const COMPACT_1188: &str = r#"struct Decl {
    owner: int
}

fn compact(decls: List[Decl], previous: List[int]) -> List[Decl] {
    var map = [0, 1, 2]
    var i: int = 0
    while i < decls.len {
        if map[i] < 0 && previous[i] >= 0 { map[i] = map[previous[i]] }
        i += 1
    }
    var kept = List[Decl]()
    i = 0
    while i < decls.len {
        (mut kept).push(copy decls[i])
        i += 1
    }
    kept
}

fn main() -> int {
    var decls = List[Decl]()
    (mut decls).push(Decl { owner: -1 })
    (mut decls).push(Decl { owner: -1 })
    (mut decls).push(Decl { owner: 1 })
    let kept = compact(decls, [-1, 0, -1])
    print("{kept.len} {kept[2].owner}")
    0
}
"#;

#[test]
fn compact_1188() {
    every_machine_prints("compact_1188", COMPACT_1188, "3 1");
}

/// Both lists are loaded in two blocks.
const INDEX_THROUGH_OTHER_LIST: &str = r#"fn f(mut a: List[int], b: List[int]) {
    for i in 0..a.len {
        if a[i] < 3 && b[i] >= 0 { a[i] = a[b[i]] }
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let b = [0, 4, -1, 0, 1, 1]
    f(mut a, b)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn index_through_other_list() {
    every_machine_prints(
        "index_through_other_list",
        INDEX_THROUGH_OTHER_LIST,
        "3 5 1 3 5 5",
    );
}

/// The read list is loaded in both arms, the store follows them.
const OTHER_LIST_TWO_ARMS: &str = r#"fn f(mut a: List[int], b: List[int], p: int) {
    for i in 0..a.len {
        var v = 0
        if i == p { v = b[i] } else { v = b[p] + 1 }
        a[i] = v
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let b = [0, 4, 2, 0, 1, 1]
    f(mut a, b, 2)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn other_list_two_arms() {
    every_machine_prints("other_list_two_arms", OTHER_LIST_TWO_ARMS, "3 3 2 3 3 3");
}

/// Control: one read before the branch. This always built.
const DOMINATED_READ: &str = r#"fn f(mut a: List[int], p: int) -> int {
    var t = 0
    for i in 0..a.len {
        let v = a[i]
        if i == p { t += v } else { a[i] = v + 1 }
    }
    t
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let _t = f(mut a, 2)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn dominated_read() {
    every_machine_prints("dominated_read", DOMINATED_READ, "4 2 1 3 6 6");
}

/// Control: one list written, another read. This always built.
const TWO_LISTS: &str = r#"fn f(mut a: List[int], b: List[int]) {
    for i in 0..a.len {
        if a[i] < 3 { a[i] = b[i] }
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let b = [10, 20, 30, 40, 50, 60]
    f(mut a, b)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn two_lists() {
    every_machine_prints("two_lists", TWO_LISTS, "3 20 30 40 5 5");
}

/// Control: one list lent as two `read` arguments. This always built.
const ONE_LIST_LENT_TWICE: &str = r#"fn f(mut a: List[int], b: List[int], c: List[int]) {
    for i in 0..a.len {
        if a[i] < 3 { a[i] = b[i] + c[i] }
    }
}

fn main() -> int {
    var a = [3, 1, 1, 2, 5, 5]
    let b = [10, 20, 30, 40, 50, 60]
    f(mut a, b, b)
    print("{a[0]} {a[1]} {a[2]} {a[3]} {a[4]} {a[5]}")
    0
}
"#;

#[test]
fn one_list_lent_twice() {
    every_machine_prints("one_list_lent_twice", ONE_LIST_LENT_TWICE, "3 40 60 80 5 5");
}

/// One list: the loop is still versioned on its checks, and claims nothing
/// about a buffer and itself.
#[test]
fn one_list_mints_no_fact() {
    let Some(midend) = release_midend("one_list_mints_no_fact", DEDUP_OR) else {
        return;
    };
    let (versioned, guarded) = versioned_and_guarded(&midend);
    assert!(versioned >= 1, "the loop is no longer versioned:\n{midend}");
    assert_eq!(guarded, 0, "{midend}");
}

/// Two lists: the overlap guard and its fact are still there.
#[test]
fn two_lists_keep_their_fact() {
    let Some(midend) = release_midend("two_lists_keep_their_fact", TWO_LISTS) else {
        return;
    };
    let (versioned, guarded) = versioned_and_guarded(&midend);
    assert!(versioned >= 1, "the loop is no longer versioned:\n{midend}");
    assert!(guarded >= 1, "the two-list loop lost its fact:\n{midend}");
}
