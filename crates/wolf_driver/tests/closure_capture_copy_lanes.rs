//! wolf-lang#1194, wolf-lang#1203 — a closure owns its captures, on every
//! machine.
//!
//! `[type.fn.value]`: what a capturing closure holds is a COPY of each
//! captured binding's value, taken once, where the closure is written. The
//! compiling machines copied only a capture's header, so a closure built
//! over its caller's value (a `read` or `mut` parameter, or a binding that
//! holds one) shared that value's storage, and a closure that answered a
//! piece of its capture handed out its own state. Now a capture rooted at
//! the caller's value is copied whole when the closure is built, and an
//! answer that is a piece of a capture is copied whole when it is answered.
//! A capture of a frame-owned value copies nothing: the closure is then its
//! only holder once the frame ends.
//!
//! Two gates:
//! - the corpus rows' headers, on the checked machine, native, release and
//!   lupin;
//! - the cost: in a region, building a closure over a `read` parameter's list
//!   charges a copy of that list on top of a closure over a frame-owned list,
//!   the same charge `copy` of the list makes; and calling a closure that
//!   answers a piece of its capture charges a copy of the piece on top of a
//!   call that answers an `int`. Each machine's numbers are printed. lupin
//!   keeps its own ledger, so it answers to the rows only.
//!
//! Why a driver test beside the corpus rows: `cargo xtask corpus` runs every
//! entry on the native lane only.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

/// The corpus rows: #1194 and #1203's, then #1344's fallible answers and
/// their control.
const ROWS: [&str; 5] = [
    "closure_capture_own_value",
    "closure_capture_return",
    "closure_capture_fallible_answer",
    "closure_capture_fallible_return",
    "closure_capture_fallible_error",
];

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

struct Obs {
    verdict: String,
    stdout: String,
}

fn parse_obs(bytes: &[u8], what: &str) -> Obs {
    let rec: serde_json::Value =
        serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{what} record parses: {e}"));
    Obs {
        verdict: rec["verdict"].as_str().unwrap_or("").to_string(),
        stdout: rec["stdout_inline"].as_str().unwrap_or("").to_string(),
    }
}

/// One machine's observation of `entry`; `None` where the host cannot run
/// a compiled tier (a loud skip, allowed only when `WOLF_TEST_SKIP` names it).
fn lane(entry: &Path, flag: &str) -> Option<Obs> {
    let out = Command::new(wolf())
        .arg("conform-run")
        .arg(entry)
        .arg(flag)
        .arg("--json")
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, flag, &format!("wolf {flag}")) && flag != "--checked" {
        eprintln!(
            "SKIP: environment cannot run the {flag} lane: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    assert!(
        out.status.success(),
        "conform-run {flag} failed on {}: {}",
        entry.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(parse_obs(&out.stdout, "the observation"))
}

/// The sibling lupin, found as the other lane gates find it: `LUPIN`
/// first, then a `wolf-interp` checkout beside an ancestor.
fn sibling_lupin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LUPIN") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    while dir.pop() {
        let candidate = dir.join("../wolf-interp/target/release/lupin");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn lupin(entry: &Path) -> Option<Obs> {
    let Some(lupin) = sibling_lupin() else {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "WOLF_PAIRING_REQUIRE_SIBLING is set and no sibling lupin was found"
        );
        eprintln!(
            "SKIP: no sibling lupin on this box (set LUPIN); the machines still answer the header"
        );
        return None;
    };
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(entry)
        .arg("--json")
        .output()
        .expect("lupin runs");
    Some(parse_obs(&out.stdout, "lupin's observation"))
}

/// The `stdout="…"` of a row's `run(exit=0, …)` header, unescaped.
fn expected(src: &str) -> String {
    let line = src
        .lines()
        .find(|l| l.starts_with("//! check: run(exit=0, stdout=\""))
        .expect("a run(exit=0, stdout=…) header");
    let body = line
        .trim_start_matches("//! check: run(exit=0, stdout=\"")
        .trim_end_matches("\")");
    body.replace("\\n", "\n").replace("\\\"", "\"")
}

fn corpus(row: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/memory")
        .join(format!("{row}.lu"))
}

#[test]
fn every_row_answers_its_header_on_every_machine() {
    let mut wrong = Vec::new();
    for row in ROWS {
        let entry = corpus(row);
        let src = std::fs::read_to_string(&entry).expect("the row exists");
        let want = expected(&src);
        for m in MACHINES {
            let Some(o) = lane(&entry, m) else {
                continue;
            };
            if o.verdict != "exit(0)" || o.stdout != want {
                wrong.push(format!(
                    "{row} {m}: {} {:?}, the header {:?}",
                    o.verdict, o.stdout, want
                ));
            }
        }
        if let Some(o) = lupin(&entry)
            && (o.verdict != "exit(0)" || o.stdout != want)
        {
            wrong.push(format!(
                "{row} lupin: {} {:?}, the header {:?}",
                o.verdict, o.stdout, want
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The cost witness. Each operation runs in a region of its own, and the
/// region's ledger is read after it. The closures are built in helpers and
/// returned (a callee allocates into its caller's region), and every list
/// they capture is built outside the regions, so a region is charged only
/// for the closure record and the copies under test. A `take` parameter is
/// the helper's own value, so a closure over it copies nothing.
const WITNESS: &str = r#"
fn over_lent(xs: List[int]) -> fn() -> int {
    fn() xs.len
}

fn over_own(take own: List[int]) -> fn() -> int {
    fn() own.len
}

fn answerer(take rows: List[List[int]]) -> fn() -> List[int] {
    fn() rows[0]
}

fn counter(take rows: List[List[int]]) -> fn() -> int {
    fn() rows[0].len
}

fn main() -> int {
    let xs = [1, 2, 3, 4]
    let ys = [1, 2, 3, 4]
    var seen = 0
    let lent = region()
    in lent {
        let f = over_lent(xs)
        seen += f()
    }
    let owned = region()
    in owned {
        let g = over_own(take ys)
        seen += g()
    }
    let copied = region()
    in copied {
        let c = copy xs
        seen += c.len
    }
    let h = answerer(take [[1, 2, 3, 4]])
    let k = counter(take [[1, 2, 3, 4]])
    let answer = region()
    in answer {
        let a = h()
        seen += a.len
    }
    let count = region()
    in count {
        seen += k()
    }
    let lc = region_bytes(lent)
    let oc = region_bytes(owned)
    let cc = region_bytes(copied)
    let ac = region_bytes(answer)
    let nc = region_bytes(count)
    print("lent={lc} owned={oc} copied={cc} answer={ac} count={nc} seen={seen}")
    0
}
"#;

fn field(line: &str, key: &str) -> i64 {
    line.split(' ')
        .find_map(|w| w.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("`{key}=` in {line:?}"))
}

/// A closure over a `read` parameter's list charges a copy of the list where
/// it is built, on top of a closure over a frame-owned list: the charge
/// `copy` of the list makes. A call that answers a piece of the closure's
/// capture charges a copy of the piece on top of a call that answers an
/// `int`: the same charge again, since the piece is a list of the same four
/// `int`s.
#[test]
fn a_closure_charges_its_copies() {
    let dir = std::env::temp_dir().join(format!("wolf-closure-copy-cost-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let entry = dir.join("main.lu");
    std::fs::write(&entry, WITNESS).expect("write witness");
    let mut wrong = Vec::new();
    for m in MACHINES {
        let Some(o) = lane(&entry, m) else {
            continue;
        };
        let line = o.stdout.trim().to_string();
        eprintln!("COST {m}: {line}");
        if o.verdict != "exit(0)" {
            wrong.push(format!("{m}: {} {line:?}", o.verdict));
            continue;
        }
        let (lc, oc, cc, ac, nc) = (
            field(&line, "lent"),
            field(&line, "owned"),
            field(&line, "copied"),
            field(&line, "answer"),
            field(&line, "count"),
        );
        if cc <= 0 || lc - oc != cc || ac - nc != cc || field(&line, "seen") != 20 {
            wrong.push(format!(
                "{m}: {line:?}: a closure over a `read` parameter's list must charge one copy \
                 of it where it is built, and an answer that is a piece of a capture one copy \
                 of the piece, each the charge `copy` of the list makes"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// wolf-lang#1344: the cost witness for a fallible closure. A call that
/// answers a piece of its capture charges, on top of a call that answers an
/// `int`, exactly what the infallible closure's call answering the same
/// piece charges on top of its own `int` answer: one copy of the piece, and
/// more than nothing. A call that answers a list the closure builds itself
/// charges that list once, as a plain function building the same list
/// does, so only a piece of a capture is copied.
const FALLIBLE: &str = r#"
fn check(n: int) -> int ! {neg} {
    if n < 0 { return neg }
    n
}

fn plain_answerer(take rows: List[List[int]]) -> fn() -> List[int] {
    fn() rows[0]
}

fn plain_counter(take rows: List[List[int]]) -> fn() -> int {
    fn() rows[0].len
}

fn answerer(take rows: List[List[int]]) -> fn(int) -> List[int] ! {neg} {
    fn(n: int) {
        let _ = check(n)?
        rows[0]
    }
}

fn counter(take rows: List[List[int]]) -> fn(int) -> int ! {neg} {
    fn(n: int) {
        let _ = check(n)?
        rows[0].len
    }
}

fn builder(take rows: List[List[int]]) -> fn(int) -> List[int] ! {neg} {
    fn(n: int) {
        let _ = check(n)?
        [1, 2, 3, rows.len + 3]
    }
}

fn plain(n: int) -> List[int] ! {neg} {
    let _ = check(n)?
    [1, 2, 3, 4]
}

fn main() -> int {
    var seen = 0
    let ph = plain_answerer(take [[1, 2, 3, 4]])
    let pk = plain_counter(take [[1, 2, 3, 4]])
    let h = answerer(take [[1, 2, 3, 4]])
    let k = counter(take [[1, 2, 3, 4]])
    let b = builder(take [[1, 2, 3, 4]])
    let plain_answer = region()
    in plain_answer {
        let a = ph()
        seen += a.len
    }
    let plain_count = region()
    in plain_count {
        seen += pk()
    }
    let answer = region()
    in answer {
        let a = h(0) else |_| [0]
        seen += a.len
    }
    let count = region()
    in count {
        let n = k(0) else 0
        seen += n
    }
    let built = region()
    in built {
        let a = b(0) else |_| [0]
        seen += a[3]
    }
    let fresh = region()
    in fresh {
        let a = plain(0) else |_| [0]
        seen += a[3]
    }
    let pa = region_bytes(plain_answer)
    let pc = region_bytes(plain_count)
    let ac = region_bytes(answer)
    let nc = region_bytes(count)
    let bc = region_bytes(built)
    let fc = region_bytes(fresh)
    print("plain_answer={pa} plain_count={pc} answer={ac} count={nc} built={bc} fresh={fc} seen={seen}")
    0
}
"#;

#[test]
fn a_fallible_closure_charges_a_copy_of_its_piece_only() {
    let dir =
        std::env::temp_dir().join(format!("wolf-closure-fallible-cost-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let entry = dir.join("main.lu");
    std::fs::write(&entry, FALLIBLE).expect("write witness");
    let mut wrong = Vec::new();
    for m in MACHINES {
        let Some(o) = lane(&entry, m) else {
            continue;
        };
        let line = o.stdout.trim().to_string();
        eprintln!("FALLIBLE COST {m}: {line}");
        if o.verdict != "exit(0)" {
            wrong.push(format!("{m}: {} {line:?}", o.verdict));
            continue;
        }
        let (pa, pc, ac, nc, bc, fc) = (
            field(&line, "plain_answer"),
            field(&line, "plain_count"),
            field(&line, "answer"),
            field(&line, "count"),
            field(&line, "built"),
            field(&line, "fresh"),
        );
        if pa - pc <= 0 || ac - nc != pa - pc || bc != fc || field(&line, "seen") != 24 {
            wrong.push(format!(
                "{m}: {line:?}: a fallible answer that is a piece of a capture must charge \
                 one copy of the piece, what the infallible closure's answer of the same piece \
                 charges, and one the closure builds itself no copy at all"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
