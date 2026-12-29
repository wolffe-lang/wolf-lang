//! s259 (#889, #890): refusals keep their source identity; a typo in a
//! container's type arguments is E0301 on every machine, not a refusal.
//! s266 (#932): an `else` fallback that swallowed a range says so.
//! wolf-lang#1480: a proc result beyond the int slot names the hand-backs.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("wolf-s259-{}-{unique}-{name}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn corpus(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus")
        .join(rel)
}

fn record(entry: &Path, lane: &str, std: Option<&Path>) -> Option<serde_json::Value> {
    let mut cmd = Command::new(wolf());
    cmd.args(["conform-run", "--json", lane]).arg(entry);
    if let Some(std) = std {
        cmd.arg("--std-root").arg(std);
    }
    let out = cmd.output().expect("wolf runs");
    if lane != "--checked" && lane_exit::skipped(&out, lane, lane) {
        eprintln!(
            "SKIP: {lane} is unavailable: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return None;
    }
    assert!(
        out.status.success(),
        "{lane}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(serde_json::from_slice(&out.stdout).expect("one JSON record"))
}

/// A build's stderr past its notes. On Linux a binary build first notes
/// the linker it picked, `wolf build: note: …` (wolf-lang#1082); the
/// refusal is what follows.
fn after_notes(stderr: &[u8]) -> String {
    String::from_utf8(stderr.to_vec())
        .unwrap()
        .lines()
        .skip_while(|l| l.starts_with("wolf build: note: "))
        .map(|l| format!("{l}\n"))
        .collect()
}

fn build(entry: &Path, out: &Path, std: Option<&Path>) -> Output {
    let mut cmd = Command::new(wolf());
    cmd.arg("build").arg(entry).arg("-o").arg(out);
    if let Some(std) = std {
        cmd.arg("--std-root").arg(std);
    }
    cmd.output().expect("wolf build runs")
}

#[test]
fn a_refusal_in_the_second_file_names_its_file_line_column_and_source() {
    let dir = Scratch::new("refusal");
    let entry = dir.path().join("main.lu");
    let second = dir.path().join("second.lu");
    let second_display = second.to_string_lossy().replace('\\', "/");
    let src = include_str!("fixtures/refusal_site/second.lu");
    std::fs::write(&entry, include_str!("fixtures/refusal_site/main.lu")).unwrap();
    std::fs::write(&second, src).unwrap();
    let out = build(&entry, &dir.path().join("out"), None);
    assert_eq!(
        out.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = after_notes(&out.stderr);
    assert!(
        stderr.starts_with(
            "wolf build: cannot compile this yet — methods on builtin types (the std surface)"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("{second_display}:3:5")),
        "{stderr}"
    );
    assert!(stderr.contains("3 |     value.not_compiled()"), "{stderr}");
    assert!(stderr.contains("^^^^^^^^"), "{stderr}");
    assert!(!stderr.contains(" @"), "{stderr}");
    assert!(!stderr.contains("error["), "{stderr}");
    let lo = src.find("value.not_compiled").unwrap();
    for lane in ["--checked", "--native", "--release"] {
        let Some(rec) = record(&entry, lane, None) else {
            continue;
        };
        assert_eq!(rec["verdict"], "unsupported", "{lane}: {rec}");
        assert_eq!(rec["phase_reached"], "resolve", "{lane}: {rec}");
        assert_eq!(rec["diagnostics"], serde_json::json!([]), "{rec}");
        assert_eq!(
            rec["x-unsupported-construct"],
            "methods on builtin types (the std surface)"
        );
        assert_eq!(
            rec["x-unsupported-span"],
            serde_json::json!([lo, lo + "value.not_compiled()".len()])
        );
        assert_eq!(rec["x-unsupported-file"], second_display);
        assert_eq!(rec["x-unsupported-line"], 3);
        assert_eq!(rec["x-unsupported-col"], 5);
    }
}

#[test]
fn an_unresolved_container_argument_is_e0301_on_every_lane() {
    let dir = Scratch::new("unresolved");
    let mk = dir.path().join("main.lu");
    let std = corpus("rows/ctor_arg_qualified/std");
    std::fs::write(
        &mk,
        "use std.process\nfn main() -> int {\n    let ready = process.Child { slot: 0 }\n    var in_flight = Map[str, Child]()\n    0\n}\n",
    )
    .unwrap();
    for entry in [corpus("rows/negative/ctor_arg_unresolved.lu"), mk] {
        let src = std::fs::read_to_string(&entry).unwrap();
        let name = if src.contains("Child") {
            "Child"
        } else {
            "Nope"
        };
        let lo = src.find(&format!(", {name}")).unwrap() + 2;
        for lane in ["--checked", "--native", "--release"] {
            let Some(rec) = record(&entry, lane, Some(&std)) else {
                continue;
            };
            assert_eq!(rec["verdict"], "fail(E0301)", "{lane}: {rec}");
            let ds = rec["diagnostics"].as_array().unwrap();
            assert_eq!(ds.len(), 1, "{lane}: {rec}");
            assert_eq!(ds[0]["span"], serde_json::json!([lo, lo + name.len()]));
            assert!(rec.get("x-unsupported-construct").is_none(), "{rec}");
        }
        let out = build(&entry, &dir.path().join("out"), Some(&std));
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("error[E0301]: nothing named `{name}` is in scope")),
            "{stderr}"
        );
        assert!(
            stderr.contains("each argument must name a type"),
            "{stderr}"
        );
        assert!(!stderr.contains("not a bug in your program"), "{stderr}");
    }
}

/// s266 (wolf-lang#932, R-s266-1 A): an open-ended range that IS an
/// `else` fallback (`rest[i else 0 + 2..]`, `[gram.amb.else]`) is
/// refused under a name that says so, with the parenthesising note, on
/// the build and in every lane's record; the parenthesised and bound
/// spellings beside it run (`xtask corpus` holds their output).
#[test]
fn an_else_fallback_range_names_the_fallback_and_says_to_parenthesise() {
    const CONSTRUCT: &str = "an open-ended or end-relative range as an `else` fallback (slicing)";
    const NOTE: &str =
        "the `else` fallback extends to the end of the expression; parenthesise `(… else 0)`";
    let entry = corpus("rows/else_fallback_range_refused.lu");
    let src = std::fs::read_to_string(&entry).unwrap();
    let dir = Scratch::new("else-fallback");
    let out = build(&entry, &dir.path().join("out"), None);
    assert_eq!(
        out.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = after_notes(&out.stderr);
    assert!(
        stderr.starts_with(&format!(
            "wolf build: cannot compile this yet — {CONSTRUCT}"
        )),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("= note: {NOTE}")), "{stderr}");
    assert!(stderr.contains("0 + 2.."), "{stderr}");
    // The header prose spells the fallback too; the code is the last.
    let lo = src.rfind("0 + 2..").unwrap();
    for lane in ["--checked", "--native", "--release"] {
        let Some(rec) = record(&entry, lane, None) else {
            continue;
        };
        assert_eq!(rec["verdict"], "unsupported", "{lane}: {rec}");
        assert_eq!(rec["phase_reached"], "resolve", "{lane}: {rec}");
        assert_eq!(rec["x-unsupported-construct"], CONSTRUCT, "{lane}: {rec}");
        assert_eq!(rec["x-unsupported-note"], NOTE, "{lane}: {rec}");
        assert_eq!(
            rec["x-unsupported-span"],
            serde_json::json!([lo, lo + "0 + 2..".len()]),
            "{lane}: {rec}"
        );
    }
    // The ledger's own range refusal keeps its name and carries no note
    // outside a fallback, and inside one the author parenthesised: the
    // range there is what the author wrote.
    for (name, body) in [
        ("plain", "    let r = (2..)\n    print(\"{r.start}\")\n"),
        (
            "paren",
            "    let rest = \"a\"\n    let v = rest[rest.find(\"a\") else (2..)]\n    print(v)\n",
        ),
    ] {
        // One directory each: a directory is one module (D32).
        let sub = dir.path().join(name);
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("main.lu");
        std::fs::write(&file, format!("fn main() -> int {{\n{body}    0\n}}\n")).unwrap();
        let out = build(&file, &sub.join("out"), None);
        let stderr = after_notes(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{name}: {stderr}");
        assert!(
            stderr.starts_with(
                "wolf build: cannot compile this yet — open-ended or end-relative ranges (slicing)"
            ),
            "{name}: {stderr}"
        );
        assert!(!stderr.contains("= note:"), "{name}: {stderr}");
        let Some(rec) = record(&file, "--checked", None) else {
            continue;
        };
        assert_eq!(
            rec["x-unsupported-construct"], "open-ended or end-relative ranges (slicing)",
            "{name}: {rec}"
        );
        assert!(rec.get("x-unsupported-note").is_none(), "{name}: {rec}");
    }
}

/// wolf-lang#1480: a proc's join hands back an integer or `()`. Any
/// other completion type stays a ledger refusal (exit 4, `unsupported`)
/// under its unchanged name, and carries a note naming the two
/// supported hand-backs, on the build and in every lane's record.
#[test]
fn a_proc_result_beyond_an_integer_is_refused_with_the_hand_back_note() {
    const CONSTRUCT: &str = "proc completion values beyond the int slot";
    const NOTE: &str = "A proc's join hands back an integer or `()`. To hand back bytes, \
                        send them on a `channel[byte]` before the proc exits and rebuild the \
                        list after the join (see `corpus/conc/chan_bytes_after_join.lu`); to \
                        hand back storage, move a closed region on `channel[region]`.";
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proc_result");
    let dir = Scratch::new("proc-result");
    // One directory each: a directory is one module (D32).
    for (name, spawn) in [
        ("list", "spawn proc work(take \"sample\".bytes())"),
        ("byte", "spawn proc high()"),
        ("bool", "spawn proc ready()"),
    ] {
        let entry = fixtures.join(name).join("main.lu");
        let src = std::fs::read_to_string(&entry).unwrap();
        let out = build(&entry, &dir.path().join(format!("{name}-out")), None);
        let stderr = after_notes(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{name}: {stderr}");
        assert!(
            stderr.starts_with(&format!(
                "wolf build: cannot compile this yet — {CONSTRUCT}"
            )),
            "{name}: {stderr}"
        );
        assert!(stderr.contains(spawn), "{name}: {stderr}");
        assert!(
            stderr.contains(&format!("= note: {NOTE}")),
            "hand-back note under the refusal, {name}: {stderr}"
        );
        let lo = src.find(spawn).unwrap();
        for lane in ["--checked", "--native", "--release"] {
            let Some(rec) = record(&entry, lane, None) else {
                continue;
            };
            assert_eq!(rec["verdict"], "unsupported", "{name} {lane}: {rec}");
            assert_eq!(rec["phase_reached"], "resolve", "{name} {lane}: {rec}");
            assert_eq!(
                rec["diagnostics"],
                serde_json::json!([]),
                "{name} {lane}: {rec}"
            );
            assert_eq!(
                rec["x-unsupported-construct"], CONSTRUCT,
                "{name} {lane}: {rec}"
            );
            assert_eq!(
                rec["x-unsupported-span"],
                serde_json::json!([lo, lo + spawn.len()]),
                "{name} {lane}: {rec}"
            );
            assert_eq!(
                rec["x-unsupported-note"], NOTE,
                "hand-back note in the record, {name} {lane}: {rec}"
            );
        }
    }
}

/// The completions the refusal leaves alone: an `int` proc and a
/// fallible `!int` proc still join, with no refusal on any lane.
#[test]
fn a_proc_that_returns_an_integer_still_joins() {
    for (rel, stdout) in [
        ("conc/proc_join_value.lu", "42 7\n"),
        ("conc/chan_bytes_after_join.lu", "2 0 255\n"),
    ] {
        let entry = corpus(rel);
        for lane in ["--checked", "--native", "--release"] {
            let Some(rec) = record(&entry, lane, None) else {
                continue;
            };
            assert_eq!(rec["verdict"], "exit(0)", "{rel} {lane}: {rec}");
            assert_eq!(rec["stdout_inline"], stdout, "{rel} {lane}: {rec}");
            assert!(
                rec.get("x-unsupported-construct").is_none(),
                "{rel} {lane}: {rec}"
            );
        }
    }
}

#[test]
fn the_qualified_container_argument_runs_on_every_lane() {
    let entry = corpus("rows/ctor_arg_qualified/main.lu");
    let std = entry.parent().unwrap().join("std");
    for lane in ["--checked", "--native", "--release"] {
        let Some(rec) = record(&entry, lane, Some(&std)) else {
            continue;
        };
        assert_eq!(rec["verdict"], "exit(0)", "{lane}: {rec}");
    }
}

#[test]
fn lupin_agrees_on_the_missing_and_qualified_arguments() {
    let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Whole) else {
        return;
    };
    for (rel, verdict) in [
        ("rows/negative/ctor_arg_unresolved.lu", "fail(E0301)"),
        ("rows/ctor_arg_qualified/main.lu", "exit(0)"),
    ] {
        let entry = corpus(rel);
        let std = corpus("rows/ctor_arg_qualified/std");
        let out = Command::new(&lupin)
            .args(["conform-run", "--json"])
            .arg(&entry)
            .arg("--std-root")
            .arg(&std)
            .output()
            .expect("lupin runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rec: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("lupin JSON record");
        assert_eq!(rec["verdict"], verdict, "{rec}");
    }
}

// A directory is a module. The file named local.lu below contributes a
// function, not another module. No time, environment or filesystem builtin
// is needed to reproduce the mistake in #1618.
#[test]
fn imported_function_calls_and_module_calls_agree() {
    for (import, call, value) in [
        ("use std.clock", "clock.local(7)", 8),
        ("use std.clock.local", "local(7)", 8),
        ("use std.clock.local as civil", "civil(7)", 8),
        ("use std.clock.{local}", "local(7)", 8),
        ("use std.clock.child", "child.answer()", 42),
    ] {
        let dir = Scratch::new("fn-import");
        let root = dir.path().join("std");
        let clock = root.join("clock");
        std::fs::create_dir_all(clock.join("child")).unwrap();
        std::fs::write(
            clock.join("local.lu"),
            "pub fn local(n: int) -> int { next(n) }\npub fn child() -> int { 0 }\n",
        )
        .unwrap();
        std::fs::write(clock.join("clock.lu"), "fn next(n: int) -> int { n + 1 }\n").unwrap();
        std::fs::write(
            clock.join("child/another.lu"),
            "pub fn answer() -> int { 42 }\n",
        )
        .unwrap();
        let entry = dir.path().join("main.lu");
        std::fs::write(&entry, format!("{import}\nfn main() -> int {{ {call} }}\n")).unwrap();
        for lane in ["--checked", "--native", "--release"] {
            if let Some(rec) = record(&entry, lane, Some(&root)) {
                assert_eq!(
                    rec["verdict"],
                    format!("exit({value})"),
                    "{lane} {import}: {rec}"
                );
            }
        }
    }
}

#[test]
fn an_imported_function_is_not_a_module() {
    for (import, call, member, direct, declared) in [
        (
            "use std.clock.local",
            "local.local(7)",
            "local",
            "local",
            "local",
        ),
        (
            "use std.clock.{local}",
            "local.other(7)",
            "other",
            "local",
            "local",
        ),
        (
            "use std.clock.local as civil",
            "civil.read(7)",
            "read",
            "civil",
            "local",
        ),
        (
            "use std.clock.identity",
            "identity.call(7)",
            "call",
            "identity",
            "identity",
        ),
        (
            "use std.clock.clear",
            "clear.bad(7)",
            "bad",
            "clear",
            "clear",
        ),
    ] {
        let dir = Scratch::new("fn-not-module");
        let root = dir.path().join("std");
        let clock = root.join("clock");
        std::fs::create_dir_all(&clock).unwrap();
        std::fs::write(
            clock.join("local.lu"),
            "pub fn local(n: int) -> int ! {zone} { n }\n\
             pub fn identity[T](n: T) -> T { n }\n\
             pub fn clear(mut n: int) { n = 0 }\n",
        )
        .unwrap();
        let entry = dir.path().join("main.lu");
        let source = format!("{import}\nfn main() {{\n    {call}\n}}\n");
        std::fs::write(&entry, &source).unwrap();
        let out = build(&entry, &dir.path().join("out"), Some(&root));
        let stderr = after_notes(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{call}: {stderr}");
        for needle in [
            "error[E0403]",
            "main.lu:3:",
            "local.lu:",
            "not a module",
            &format!("`{direct}(…)`"),
            &format!("`clock.{declared}(…)`"),
        ] {
            assert!(stderr.contains(needle), "missing {needle}: {stderr}");
        }
        assert!(!stderr.contains("cannot compile this yet"), "{stderr}");
        let start = source.rfind(&format!(".{member}(")).unwrap() + 1;
        for lane in ["--checked", "--native", "--release"] {
            if let Some(rec) = record(&entry, lane, Some(&root)) {
                assert_eq!(rec["verdict"], "fail(E0403)", "{lane} {call}: {rec}");
                assert_eq!(
                    rec["diagnostics"][0]["span"],
                    serde_json::json!([start, start + member.len()]),
                    "{rec}"
                );
            }
        }
    }
}

#[test]
fn a_bare_function_is_not_a_module_either() {
    let dir = Scratch::new("bare-function");
    let entry = dir.path().join("main.lu");
    std::fs::write(&entry, "fn f() {}\nfn main() { f.f() }\n").unwrap();
    for lane in ["--checked", "--native", "--release"] {
        if let Some(rec) = record(&entry, lane, None) {
            assert_eq!(rec["verdict"], "fail(E0403)", "{rec}");
        }
    }
}
