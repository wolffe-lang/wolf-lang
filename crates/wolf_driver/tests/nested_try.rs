//! `?` in a nested function cannot send an error to the outer result (#1459).
mod lane_exit;

use std::path::Path;
use std::process::Command;

const SOURCE: &str = include_str!("../../wolf_sema/tests/fixtures/nested_try/main.lu");

fn check(source: &str, verdict: &str) -> serde_json::Value {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(std::thread::current().name().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("main.lu");
    std::fs::write(&entry, source).unwrap();
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json", "--phase=typecheck"])
        .arg(&entry)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["verdict"], verdict, "{r}");
    assert!(r["stdout_inline"].is_null(), "{r}");
    if verdict != "unsupported" {
        assert_eq!(r["phase_reached"], "typecheck", "{r}");
    }
    if verdict == "fail(E0604)" {
        let start = source.find("read(x)?").unwrap();
        assert_eq!(
            r["diagnostics"],
            serde_json::json!([{
                "code": "E0604", "severity": "error", "span": [start, start + "read(x)?".len()]
            }]),
            "{r}"
        );
        let report = String::from_utf8(out.stderr).unwrap();
        assert!(report.contains("`inner` cannot fail"), "{report}");
        assert!(!report.contains("`outer`"), "{report}");
    }
    r
}

#[test]
fn positive_input() {
    check(SOURCE, "fail(E0604)");
}

#[test]
fn negative_input() {
    check(&SOURCE.replace("outer(1)", "outer(0 - 1)"), "fail(E0604)");
}

#[test]
fn omitted() {
    let src = SOURCE
        .replace(
            "fn inner(x: int) -> int {\n        read(x)?",
            "fn inner(x: int) {\n        let _ = read(x)?",
        )
        .replace("    inner(n)\n", "    inner(n)\n    n\n");
    check(&src, "fail(E0604)");
}

#[test]
fn plain_outer() {
    let src = SOURCE
        .replace("fn outer(n: int) -> int ! {bad}", "fn outer(n: int) -> int")
        .replace("    if n == 0 { return bad }\n", "")
        .replace("outer(1) else 0", "outer(1)");
    check(&src, "fail(E0604)");
}

#[test]
fn inferred_outer() {
    let src = SOURCE
        .replace(
            "fn outer(n: int) -> int ! {bad}",
            "fn outer(n: int) -> !int",
        )
        .replace("    if n == 0 { return bad }", "    let _ = read(n)?");
    check(&src, "fail(E0604)");
}

#[test]
fn handled() {
    check(&SOURCE.replace("read(x)?", "read(x) else 0"), "pass");
}

#[test]
fn closure() {
    let src = SOURCE.replace(
        "        read(x)?",
        "        let local = fn(y: int) { read(y)? }\n        local(x) else 0",
    );
    check(&src, "pass");
}

#[test]
fn deferred() {
    let src = SOURCE.replace(
        "        read(x)?",
        "        defer print(\"{read(x)?}\")\n        x",
    );
    check(&src, "fail(E0611)");
}

#[test]
fn declared() {
    let src = SOURCE
        .replace(
            "fn inner(x: int) -> int {",
            "fn inner(x: int) -> int ! {bad} {",
        )
        .replace("    inner(n)\n", "    inner(n)?\n");
    let r = check(&src, "unsupported");
    assert_eq!(
        r["x-unsupported-construct"],
        "an error row on a nested fn (module items own rows)"
    );
}

#[test]
fn plain_operand() {
    check(
        &SOURCE.replace("        read(x)?", "        x?"),
        "fail(E0603)",
    );
}

#[test]
fn ordinary() {
    let src = SOURCE.replace(
        "fn outer(n: int) -> int ! {bad} {\n    fn inner(x: int) -> int {\n        read(x)?\n    }",
        "fn inner(x: int) -> int {\n    read(x)?\n}\n\nfn outer(n: int) -> int ! {bad} {",
    );
    check(&src, "fail(E0604)");
}

#[test]
fn inferred_closure() {
    let src = SOURCE
        .replace(
            "    fn inner(x: int) -> int {",
            "    let inner = fn(x: int) {",
        )
        .replace("    inner(n)\n", "    inner(n)?\n");
    check(&src, "pass");
}
