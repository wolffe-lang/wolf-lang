//! wolf-lang#1377 — a range copy inside one `List`, on every machine.
//!
//! `[mem.list.copy-within]`: `(mut xs).copy_within(a..b, to)` copies
//! `xs[a..b]` to the positions from `to` on, overlapping either way; a call
//! outside the domain traps `bounds` before any element changes; an element
//! type that reaches storage is E1017.
//!
//! Gates:
//! - every corpus row answers its header on the checked machine, native and
//!   release. A trap row also prints exactly its `before` line: the trap is
//!   at the call, never after it. `cargo xtask corpus` runs entries on the
//!   native lane only, hence this test.
//! - lupin's column. lupin 0.1.63, the pairing when the method landed,
//!   resolves no `copy_within`. 0.1.64 serves it, with three departures
//!   from the headers pinned below. An unlisted release gets no exception.
//! - one move: a program scrolling a screen with one range copy imports the
//!   runtime's block copy on both tiers, references it once per spelled
//!   range copy (read against a control with two), and never the element
//!   write entry. The runtime's own test
//!   (`wolf_rt/tests/payload_observer.rs`) counts the one block copy and no
//!   allocation; `wolf_rt/tests/list_copy_within.rs` holds the block copy to
//!   a model and its refusal outside the domain to an unchanged list.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn wolf() -> &'static str {
    lane_exit::wolf()
}

const ROWS: [&str; 13] = [
    "list_copy_within",
    "list_copy_within_struct",
    "list_copy_within_region",
    "list_copy_within_origin",
    "list_copy_within_bounds_end",
    "list_copy_within_bounds_to",
    "list_copy_within_bounds_reversed",
    "list_copy_within_bounds_negative",
    "list_copy_within_str",
    "list_copy_within_owned",
    "list_copy_within_generic",
    "list_copy_within_iter",
    "list_copy_within_moved",
];

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

/// The runtime entry a range copy lowers to.
const BLOCK_COPY: &str = "__wolf_rt_list32_copy_block";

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

/// lupin's version and its observation of `entry`.
fn lupin(entry: &Path) -> Option<(String, Obs)> {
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
    let v = Command::new(&lupin)
        .arg("--version")
        .output()
        .expect("lupin runs");
    let version = String::from_utf8_lossy(&v.stdout)
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let out = Command::new(&lupin)
        .arg("conform-run")
        .arg(entry)
        .arg("--json")
        .output()
        .expect("lupin runs");
    Some((version, parse_obs(&out.stdout, "lupin's observation")))
}

/// Measured on the published interpreters. At 0.1.63 the moved read
/// traps before the missing method is reached. At 0.1.64 the iteration
/// and move checks are dynamic (wolf's E1013 and E1001), and the struct
/// witness overflows in its checksum, not the copy (wolf-interp#173).
/// None of these exceptions prints anything.
fn lupin_exception(version: &str, row: &str) -> Option<&'static str> {
    match (version, row) {
        ("0.1.63" | "0.1.64", "list_copy_within_moved") => Some("trap(use-after-move)"),
        ("0.1.63", _) => Some("unsupported"),
        ("0.1.64", "list_copy_within_iter") => Some("trap(exclusivity)"),
        ("0.1.64", "list_copy_within_struct") => Some("trap(overflow)"),
        _ => None,
    }
}

/// A row's header: the verdict and, for a run, its stdout (`None` for a
/// trap or a refusal).
fn header(src: &str) -> (String, Option<String>) {
    let line = src
        .lines()
        .find_map(|l| l.strip_prefix("//! check: "))
        .expect("a check header");
    if let Some(body) = line.strip_prefix("run(exit=0, stdout=\"") {
        let body = body.trim_end_matches("\")");
        return (
            "exit(0)".to_string(),
            Some(body.replace("\\n", "\n").replace("\\\"", "\"")),
        );
    }
    if let Some(kind) = line.strip_prefix("run(exit=") {
        return (kind.trim_end_matches(')').to_string() + ")", None);
    }
    (line.to_string(), None)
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
        let (verdict, stdout) = header(&src);
        let trap = verdict.starts_with("trap(");
        for m in MACHINES {
            let Some(o) = lane(&entry, m) else {
                continue;
            };
            let out_ok = match &stdout {
                Some(want) => &o.stdout == want,
                // A trap row prints its `before` line and nothing after:
                // the call traps where it stands.
                None if trap => o.stdout == "before 0 9\n",
                None => true,
            };
            if o.verdict != verdict || !out_ok {
                wrong.push(format!(
                    "{row} {m}: {} {:?}, the header {verdict} {stdout:?}",
                    o.verdict, o.stdout
                ));
            }
        }
        if let Some((version, o)) = lupin(&entry) {
            let (want, bytes) = match lupin_exception(&version, row) {
                Some(v) => (v, ""),
                None if trap => (verdict.as_str(), "before 0 9\n"),
                None => (verdict.as_str(), stdout.as_deref().unwrap_or_default()),
            };
            if o.verdict != want || o.stdout != bytes {
                wrong.push(format!(
                    "{row} lupin {version}: {} {:?}, wanted {want} {bytes:?}",
                    o.verdict, o.stdout
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A program whose only list work after building the list is one range
/// copy: the scroll of a 24-row screen of 24-byte cells by one row.
const ONE_MOVE: &str = r#"
struct Cell {
    base: u32, mark1: u32, mark2: u32, width: u8,
    flags: u16, foreground: i32, background: i32, written: bool,
}

fn scroll(mut cells: List[Cell], cols: int, rows: int) {
    (mut cells).copy_within(cols..cols * rows, 0)
}

fn main() -> int {
    var cells = List[Cell]()
    var i = 0
    while i < 80 * 24 {
        (mut cells).push(Cell { base: (32 + i % 95) as u32, mark1: 0, mark2: 0, width: 1,
            flags: 0, foreground: 0 - 1, background: 0 - 1, written: true })
        i += 1
    }
    scroll(mut cells, 80, 24)
    print("{cells[0].base as int} {cells[1839].base as int} {cells[1919].base as int}")
    0
}
"#;

/// The control: the same program with a second range copy spelled in a
/// function of its own (the scroll back down), so the object's references
/// to the block copy are counted per spelled call.
fn two_moves() -> String {
    ONE_MOVE
        .replace(
            "fn main() -> int {",
            "fn scroll_down(mut cells: List[Cell], cols: int, rows: int) {\n    \
             (mut cells).copy_within(0..cols * (rows - 1), cols)\n}\n\nfn main() -> int {",
        )
        .replace(
            "    scroll(mut cells, 80, 24)\n",
            "    scroll(mut cells, 80, 24)\n    scroll_down(mut cells, 80, 24)\n",
        )
}

/// The object's undefined symbols (Mach-O's leading `_` stripped) and how
/// many relocations target the block copy. A call site can carry more than
/// one (a call through the GOT is a page and an offset), so the count is
/// read against the two-call control, never as a number of calls.
fn imports_and_calls(obj: &Path) -> (Vec<String>, usize) {
    use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
    let bytes = std::fs::read(obj).expect("read object");
    let file = object::File::parse(&*bytes).expect("parse object");
    let macho = file.format() == object::BinaryFormat::MachO;
    let strip = |s: &str| {
        if macho {
            s.strip_prefix('_').unwrap_or(s).to_string()
        } else {
            s.to_string()
        }
    };
    let mut undefined = Vec::new();
    let mut block = Vec::new();
    for s in file.symbols() {
        let Ok(n) = s.name() else { continue };
        if s.is_undefined() {
            undefined.push(strip(n));
        }
        if strip(n) == BLOCK_COPY {
            block.push(s.index());
        }
    }
    let mut calls = 0;
    for section in file.sections() {
        for (_, r) in section.relocations() {
            if let RelocationTarget::Symbol(i) = r.target()
                && block.contains(&i)
            {
                calls += 1;
            }
        }
    }
    (undefined, calls)
}

/// Build `file` in `dir` to an object on one tier.
fn object(dir: &Path, file: &str, tier: &str, release: bool) -> PathBuf {
    let obj = dir.join(format!("scroll-{tier}.o"));
    let o_path = obj.to_str().expect("utf-8 path").to_string();
    let mut args = vec!["build", file, "--emit=obj", "-o", &o_path];
    if release {
        args.push("--release");
    }
    let out = Command::new(wolf())
        .current_dir(dir)
        .args(&args)
        .output()
        .expect("wolf runs");
    assert!(
        out.status.success() && obj.is_file(),
        "{tier}: wolf {} must build an object (exit {:?}):\n{}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    obj
}

#[test]
fn a_range_copy_is_one_call_to_the_block_copy_on_both_tiers() {
    let root = std::env::temp_dir().join(format!("wolf-copy-within-{}", std::process::id()));
    // A directory is a module, so each program has one of its own.
    let one_dir = root.join("one");
    let two_dir = root.join("two");
    for (d, text) in [(&one_dir, ONE_MOVE.to_string()), (&two_dir, two_moves())] {
        std::fs::create_dir_all(d).expect("scratch dir");
        std::fs::write(d.join("scroll.lu"), text).expect("write the program");
    }
    for (tier, release) in [("native", false), ("release", true)] {
        // The answers, built and run.
        let mut answers = Vec::new();
        for (dir, want) in [(&one_dir, "112 51 51\n"), (&two_dir, "112 66 51\n")] {
            let flag = if release { "--release" } else { "--native" };
            let out = Command::new(wolf())
                .current_dir(dir)
                .args(["conform-run", "scroll.lu", "--json", flag])
                .output()
                .expect("wolf runs");
            if lane_exit::skipped(
                &out,
                lane_exit::Machine::tier(release),
                &format!("wolf {tier}"),
            ) {
                continue;
            }
            let o = parse_obs(&out.stdout, "the observation");
            assert_eq!(
                (o.verdict.as_str(), o.stdout.as_str()),
                ("exit(0)", want),
                "{tier} {}: the scrolled screen",
                dir.display()
            );
            answers.push(dir);
        }
        // The objects: the block copy, and no element write entry. This
        // file's object reader carries ELF and Mach-O, not COFF: on windows
        // the answers above are the gate.
        if answers.len() < 2 || cfg!(windows) {
            continue;
        }
        let (undefined, one) = imports_and_calls(&object(&one_dir, "scroll.lu", tier, release));
        let (_, two) = imports_and_calls(&object(&two_dir, "scroll.lu", tier, release));
        assert!(
            undefined.iter().any(|s| s == BLOCK_COPY),
            "{tier}: the object imports {BLOCK_COPY}: {undefined:?}"
        );
        eprintln!("{tier}: {one} references to {BLOCK_COPY} for one range copy, {two} for two");
        assert!(
            one >= 1 && two == 2 * one,
            "{tier}: each spelled range copy is one call of {BLOCK_COPY} \
             ({one} references for one, {two} for two)"
        );
        assert!(
            !undefined.iter().any(|s| s == "__wolf_rt_list32_write"),
            "{tier}: no element write entry: {undefined:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
