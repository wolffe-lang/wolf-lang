//! #1297: a `mut` argument's storage packs its fields in declaration
//! order, so `S`'s `c` sits at offset 9. A machine that tolerates
//! unaligned accesses prints the right answer even when LLVM was
//! promised an alignment the address cannot have, so these rows read
//! the release IR itself, with the mid-end and without it.
//!
//! Every base address here is aligned to its own type: a slot, a
//! container element, a `mut` parameter. A scalar access at a constant
//! byte offset from one may then claim only an alignment that divides
//! the offset. A field the packed layout leaves under-aligned for its
//! type is lent onward through an aligned slot, so the callee may keep
//! its pointee's natural alignment.

mod lane_exit;

use std::collections::HashMap;
use std::process::Command;

const SRC: &str = r#"
struct S { a: int, b: bool, c: int }
struct Outer { tag: bool, inner: S }

#[consttime(public(s))]
fn pick(mut s: S) -> int {
    let v = s.c
    s.c = s.a
    s.a = v
    v
}

#[consttime(public(n))]
fn replace(mut n: int) -> int {
    let v = n
    n = 7
    v
}

#[consttime(public(outer))]
fn nested(mut outer: Outer) -> int {
    replace(mut outer.inner.a)
}

fn main() -> !int {
    var s = S { a: 1, b: true, c: 3 }
    let r = pick(mut s)
    var outer = Outer { tag: true, inner: S { a: 3, b: false, c: 2 } }
    let prev = nested(mut outer)
    var xs = [S { a: 4, b: false, c: 5 }]
    xs[0].c += 1
    var m = Map[bool, int]()
    m[true] = 6
    let got = m[true] else 0
    if prev == 3 && outer.inner.a == 7 && s.c == 1 && xs[0].c == 6 && got == 6 {
        print("{r} {s.a}")
    }
    0
}
"#;

fn body<'a>(ir: &'a str, name: &str) -> &'a str {
    let symbol = format!("@\"_W{name}$");
    ir.split("\ndefine ")
        .find(|f| f.lines().next().is_some_and(|l| l.contains(&symbol)))
        .and_then(|f| f.split_once("\n}"))
        .expect("missing function in release IR")
        .0
}

/// The pointer operand and the stated alignment of a scalar load or
/// store line.
fn access(line: &str) -> Option<(&str, u64)> {
    if !(line.contains(" = load ") || line.starts_with("store ")) {
        return None;
    }
    let ptr = line.split(", ptr ").nth(1)?.split(',').next()?;
    let align = line
        .split(", ")
        .find_map(|part| part.strip_prefix("align "))?
        .parse()
        .ok()?;
    Some((ptr, align))
}

/// Every scalar access through `getelementptr i8, ptr %b, i64 K` whose
/// stated alignment does not divide `K`, and how many such accesses
/// there are at an offset that is not a multiple of 8.
fn misaligned(ir: &str) -> (Vec<&str>, usize) {
    let mut bad = Vec::new();
    let mut odd = 0;
    for f in ir.split("\ndefine ").skip(1) {
        let mut offsets: HashMap<&str, u64> = HashMap::new();
        for line in f.lines().map(str::trim) {
            if let Some((name, rest)) = line.split_once(" = getelementptr i8, ptr ")
                && let Some((_, k)) = rest.split_once(", i64 ")
                && let Ok(k) = k.parse::<u64>()
            {
                offsets.insert(name, k);
                continue;
            }
            let Some((ptr, align)) = access(line) else {
                continue;
            };
            let Some(&k) = offsets.get(ptr) else {
                continue;
            };
            odd += usize::from(k % 8 != 0);
            if k % align != 0 {
                bad.push(line);
            }
        }
    }
    (bad, odd)
}

fn check(midend: &str) {
    let dir = std::env::temp_dir().join(format!("packed-{}-{midend}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("main.lu");
    let ll = dir.join("out.ll");
    std::fs::write(&src, SRC).unwrap();
    let wolf = || {
        let mut cmd = Command::new(lane_exit::wolf());
        cmd.env("WOLF_MIDEND", midend)
            .env_remove("WOLF_STRIP_FACTS");
        cmd
    };
    let run = wolf()
        .arg("conform-run")
        .arg(&src)
        .args(["--json", "--release"])
        .output()
        .unwrap();
    if lane_exit::skipped(&run, "--release", "packed run") {
        return;
    }
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let record: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(record["verdict"], "exit(0)", "{record}");
    assert_eq!(record["stdout_inline"], "3 3\n", "{record}");
    let emit = wolf()
        .arg("build")
        .arg(&src)
        .args(["--release", "--no-cache", "--emit=llvm-ir", "-o"])
        .arg(&ll)
        .output()
        .unwrap();
    if lane_exit::skipped(&emit, "--release", "packed IR") {
        return;
    }
    assert!(
        emit.status.success(),
        "{}",
        String::from_utf8_lossy(&emit.stderr)
    );
    let ir = std::fs::read_to_string(ll).unwrap();
    std::fs::remove_dir_all(dir).unwrap();

    // `pick` reads and writes `c` through its parameter, at offset 9.
    let pick = body(&ir, "pick");
    let nine: Vec<_> = pick
        .lines()
        .filter_map(|l| l.trim().strip_suffix(" = getelementptr i8, ptr %p0, i64 9"))
        .collect();
    for op in ["load i64,", "store i64 "] {
        assert!(
            pick.lines()
                .filter(|l| l.contains(op))
                .filter_map(|l| access(l.trim()))
                .any(|(p, _)| nine.contains(&p)),
            "missing {op} at offset 9: {pick}"
        );
    }
    // The control: `replace`'s own pointee keeps its natural alignment.
    let replace = body(&ir, "replace");
    for op in ["load i64,", "store i64 "] {
        let lines: Vec<_> = replace.lines().filter(|l| l.contains(op)).collect();
        assert!(
            !lines.is_empty() && lines.iter().all(|l| access(l.trim()) == Some(("%p0", 8))),
            "replace's {op} at %p0 with align 8: {replace}"
        );
    }
    // A caller-owned spill keeps an aligned base.
    assert!(
        ir.lines().map(str::trim).any(|l| {
            l.starts_with("store i64 1, ptr %slot") && access(l).is_some_and(|(_, a)| a == 8)
        }),
        "no aligned spill of `s.a`: {ir}"
    );

    let (bad, odd) = misaligned(&ir);
    assert!(odd >= 4, "too few packed accesses seen ({odd}): {ir}");
    // `outer.inner.a` sits at offset 1: `nested` lends an aligned slot.
    let nested = body(&ir, "nested");
    let lend = nested
        .lines()
        .find(|l| l.contains("@\"_Wreplace$"))
        .expect("nested calls replace");
    assert!(
        bad.is_empty() && lend.contains("%slot"),
        "packed alignment: {bad:#?}\nlend: {lend}\n{pick}\n{nested}"
    );
}

#[test]
fn packed_release() {
    check("1");
}

#[test]
fn packed_without_midend() {
    check("0");
}
