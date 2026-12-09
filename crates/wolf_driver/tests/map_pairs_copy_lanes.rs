//! wolf-lang#1204 — `pairs()` answers whole values, on every machine.
//!
//! `[type.map]`: `m.pairs()` answers a fresh `List[(K, V)]` of every entry.
//! Like every value (`[mem.model.value]`), each pair is a whole value.
//! Natively and on the checked machine the answer copied each entry's words or
//! handles only, so a value that is itself a list stayed the map's own, and a
//! write through the answer changed the map. Now a value that reaches heap
//! storage is copied whole into the answer, as `copy` copies a map's values. A
//! flat value is copied as before. The walk `for pair in m.pairs()` may still
//! read the map's own entries (wolf-lang#972); it is not this answer.
//!
//! Two gates:
//! - the corpus row's header, on the checked machine, native, release and
//!   lupin;
//! - the answer's cost: in a region, `pairs()` of a map whose values are lists
//!   charges a copy of each value on top of what `pairs()` of the same map with
//!   `int` values charges, which is the same difference `copy` of the two maps
//!   shows. Each machine's numbers are printed. lupin keeps its own ledger, so
//!   it answers to the row only.
//!
//! Why a driver test beside the corpus row: `cargo xtask corpus` runs every
//! entry on the native lane only.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    env!("CARGO_BIN_EXE_wolf")
}

/// The corpus rows.
const ROWS: [&str; 1] = ["map_pairs_answer_own_value"];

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
/// a compiled tier (a loud skip, refused under `WOLF_TEST_NATIVE_REQUIRE`).
fn lane(entry: &Path, flag: &str) -> Option<Obs> {
    let out = Command::new(wolf())
        .arg("conform-run")
        .arg(entry)
        .arg(flag)
        .arg("--json")
        .output()
        .expect("wolf runs");
    if lane_exit::environment_refusal(&out, &format!("wolf {flag}")) && flag != "--checked" {
        assert!(
            std::env::var_os("WOLF_TEST_NATIVE_REQUIRE").is_none(),
            "required tier {flag} unavailable: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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
/// region's ledger is read after it: `pairs()` and `copy` of a two-entry map
/// whose values are 4-int lists, then of a two-entry map whose values are
/// `int`s (the same keys, and an entry of the same width).
const WITNESS: &str = r#"
fn main() -> int {
    var heap = Map[str, List[int]]()
    heap["a"] = [1, 2, 3, 4]
    heap["b"] = [5, 6, 7, 8]
    var flat = Map[str, int]()
    flat["a"] = 1
    flat["b"] = 2
    var seen = 0
    let heap_pairs = region()
    in heap_pairs {
        let p = heap.pairs()
        seen += p.len
    }
    let flat_pairs = region()
    in flat_pairs {
        let p = flat.pairs()
        seen += p.len
    }
    let heap_copy = region()
    in heap_copy {
        let c = copy heap
        seen += c.len
    }
    let flat_copy = region()
    in flat_copy {
        let c = copy flat
        seen += c.len
    }
    let hp = region_bytes(heap_pairs)
    let fp = region_bytes(flat_pairs)
    let hc = region_bytes(heap_copy)
    let fc = region_bytes(flat_copy)
    print("heap_pairs={hp} flat_pairs={fp} heap_copy={hc} flat_copy={fc} seen={seen}")
    0
}
"#;

fn field(line: &str, key: &str) -> i64 {
    line.split(' ')
        .find_map(|w| w.strip_prefix(&format!("{key}=")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("`{key}=` in {line:?}"))
}

/// `pairs()` of a map whose values reach heap storage charges a copy of each
/// value on top of the flat map's `pairs()`, which is the list of pairs alone:
/// the same difference `copy` of the two maps shows, since `copy` of a map
/// copies each value whole.
#[test]
fn a_pairs_of_heap_values_charges_their_copies() {
    let dir = std::env::temp_dir().join(format!("wolf-map-pairs-cost-{}", std::process::id()));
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
        let (hp, fp, hc, fc) = (
            field(&line, "heap_pairs"),
            field(&line, "flat_pairs"),
            field(&line, "heap_copy"),
            field(&line, "flat_copy"),
        );
        if hc <= fc || hp - fp != hc - fc || field(&line, "seen") != 8 {
            wrong.push(format!(
                "{m}: {line:?}: `pairs()` of list values must charge a copy of each value, the \
                 difference `copy` of the two maps shows"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
