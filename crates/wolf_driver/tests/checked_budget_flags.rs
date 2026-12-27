//! #1577: caller-specified limits and honest checked-machine refusals.

mod lane_exit;

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

const FINITE: &str = "fn main() -> int {\n    var n = 0\n    while n < 3000000 {\n        n = n + 1\n    }\n    print(\"{n}\")\n    0\n}\n";
const ENDLESS: &str =
    "// Entry is not the stopping site.\n\nfn spin() {\n    loop {}\n}\n\nfn main() { spin() }\n";
const ALLOCATE: &str =
    "fn main() {\n    let a = \"abcdefghijklmnop\"\n    let s = a + a\n    print(\"{s.len}\")\n}\n";
const DOC: &str = "//! A checked example.\n//! ```wolf\n//! print(\"doctest\")\n//! ```\n";

fn fixture(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(dir.join("home")).expect("scratch HOME");
    std::fs::write(dir.join("main.lu"), source).expect("write fixture");
    dir
}

fn call(name: &str, src: &str, args: &[&str]) -> Output {
    let dir = fixture(name, src);
    Command::new(lane_exit::wolf())
        .current_dir(&dir)
        .env("HOME", dir.join("home"))
        .env("SHELL", "/bin/sh")
        .env_remove("WOLF_NATIVE")
        .env_remove("WOLF_RELEASE")
        .env_remove("WOLF_CHECKED")
        .args(args)
        .output()
        .expect("run wolf")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn conform(name: &str, src: &str, flags: &[&str]) -> (Value, String) {
    let out = call(
        name,
        src,
        &[
            ["conform-run", "--json", "--checked", "main.lu"].as_slice(),
            flags,
        ]
        .concat(),
    );
    assert!(out.status.success(), "{}: {}", out.status, stderr(&out));
    (
        serde_json::from_slice(&out.stdout).expect("conformance record"),
        stderr(&out),
    )
}

#[test]
fn finite_run_accepts_larger_or_unlimited_steps() {
    let (record, _) = conform("budget-finite", FINITE, &[]);
    assert_eq!(record["verdict"], "unsupported");
    assert_eq!(record["x-unsupported-construct"], "step budget exhausted");
    for flag in ["--steps=50000000", "--steps=none"] {
        let (record, _) = conform("budget-finite", FINITE, &[flag]);
        assert_eq!(record["verdict"], "exit(0)", "{flag}: {record}");
        assert_eq!(record["stdout_inline"], "3000000\n");
    }
}

#[test]
fn default_endless_run_reports_limit_and_running_site() {
    let (r, err) = conform("budget-endless", ENDLESS, &[]);
    assert_eq!(r["verdict"], "unsupported");
    assert_eq!(r["phase_reached"], "mem");
    assert_eq!(r["x-unsupported-construct"], "step budget exhausted");
    let stop = &r["x-checked-budget"];
    assert_eq!(stop["kind"], "steps", "{r}");
    assert_eq!(stop["steps_used"], 20_000_000);
    assert_eq!(stop["steps_limit"], 20_000_000);
    assert_eq!(stop["allocation_bytes_limit"], 256 << 20);
    assert_eq!(r["x-unsupported-line"], 4);
    assert_eq!(stop["line"], 4);
    assert!(stop["file"].as_str().unwrap().ends_with("main.lu"));
    assert!(err.contains("main.lu:4:"), "{err}");
    assert!(err.matches("20000000").count() >= 2, "{err}");
}

#[test]
fn allocation_limit_is_independent() {
    let (r, err) = conform("budget-allocation", ALLOCATE, &["--alloc=17"]);
    assert_eq!(r["verdict"], "unsupported");
    assert_eq!(
        r["x-unsupported-construct"],
        "shadow-memory budget exhausted"
    );
    let stop = &r["x-checked-budget"];
    assert_eq!(stop["kind"], "allocation", "{r}");
    assert_eq!(stop["allocation_bytes_limit"], 17);
    assert_eq!(stop["steps_limit"], 20_000_000);
    assert!(stop["allocation_bytes_used"].as_u64().unwrap() <= 17);
    assert!(stop["requested_bytes"].as_u64().unwrap() > 17);
    assert!(err.contains("17"), "{err}");
    let (r, _) = conform("budget-allocation", ALLOCATE, &["--alloc=none"]);
    assert_eq!(r["verdict"], "exit(0)");
    assert_eq!(r["stdout_inline"], "32\n");
    let (r, _) = conform(
        "budget-allocation",
        ALLOCATE,
        &["--alloc=none", "--steps=1"],
    );
    assert_eq!(r["x-checked-budget"]["kind"], "steps");
    assert_eq!(r["x-checked-budget"]["steps_used"], 1);
    assert_eq!(r["x-checked-budget"]["allocation_bytes_limit"], Value::Null);
}

#[test]
fn invalid_or_inapplicable_budget_options_are_rejected() {
    for (args, want) in [
        (
            &["conform-run", "--checked", "main.lu", "--steps=-1"][..],
            "unsigned decimal",
        ),
        (
            &[
                "conform-run",
                "--checked",
                "main.lu",
                "--alloc=18446744073709551616",
            ][..],
            "unsigned decimal",
        ),
        (
            &[
                "conform-run",
                "--checked",
                "main.lu",
                "--steps=none",
                "--steps=1",
            ][..],
            "duplicate --steps",
        ),
        (
            &[
                "conform-run",
                "--checked",
                "main.lu",
                "--alloc=1",
                "--alloc=none",
            ][..],
            "duplicate --alloc",
        ),
        (
            &["conform-run", "--native", "main.lu", "--steps=1"][..],
            "require the checked machine",
        ),
        (
            &["test", "--release", "main.lu", "--alloc=1"][..],
            "require the checked machine",
        ),
    ] {
        let out = call("budget-invalid", "fn main() {}\n", args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).contains(want), "{args:?}: {}", stderr(&out));
    }
}

fn test_event(out: &Output) -> Value {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("test JSON event"))
        .find(|v| v["event"] == "test")
        .unwrap_or_else(|| panic!("no test event: {}", stderr(out)))
}

#[test]
fn checked_tests_receive_the_flags() {
    let src = "fn test_budget() {\n    print(\"checked\")\n}\n";
    let out = call(
        "budget-test",
        src,
        &["test", "--json", "--steps=1", "main.lu"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let r = test_event(&out);
    assert_eq!(r["status"], "unsupported");
    assert_eq!(r["x-checked-budget"]["steps_used"], 1);
    assert_eq!(r["x-checked-budget"]["line"], 2);
    assert!(r.get("native").is_none());
    let out = call(
        "budget-test",
        src,
        &["test", "--json", "--steps=none", "--alloc=none", "main.lu"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(test_event(&out)["status"], "pass");
}

#[test]
fn doctests_receive_the_flags_and_report_the_fence_line() {
    let out = call(
        "budget-doctest",
        DOC,
        &["test", "--doc", "--json", "--steps=1", "main.lu"],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let r = test_event(&out);
    assert_eq!(r["status"], "unsupported");
    assert_eq!(r["x-checked-budget"]["steps_used"], 1);
    assert_eq!(r["x-checked-budget"]["line"], 3);
    assert!(
        r["x-checked-budget"]["file"]
            .as_str()
            .unwrap()
            .ends_with("main.lu")
    );
    let out = call(
        "budget-doctest",
        DOC,
        &[
            "test",
            "--doc",
            "--json",
            "--steps=none",
            "--alloc=none",
            "main.lu",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(test_event(&out)["status"], "pass");
}
