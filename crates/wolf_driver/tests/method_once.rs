//! One type gets a method of one name from one place (`[type.method.once]`).
//! Before the rule the checked machine and a release build ran the later of
//! two blocks, and other builds stopped on an internal error.
mod lane_exit;
use std::path::Path;
use std::process::Command;

fn run(case: &str, source: &str, verdict: &str, stdout: Option<&str>) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("method_once_{case}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.lu"), source).unwrap();
    for tier in ["--checked", "--native", "--release"] {
        let out = Command::new(lane_exit::wolf())
            .current_dir(&dir)
            .args(["conform-run", "main.lu", "--json", tier])
            .output()
            .unwrap();
        if tier != "--checked" && lane_exit::skipped(&out, tier, case) {
            continue;
        }
        let r: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{case}/{tier}: {e}: {out:?}"));
        assert_eq!(r["verdict"], verdict, "{case}/{tier}: {r}");
        assert_eq!(r["stdout_inline"].as_str(), stdout, "{case}/{tier}: {r}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const MAIN: &str = "fn main() {\n    let a = Box { n: 1 }\n    print(\"{a.score()}\")\n}\n";

#[test]
fn two_plain_blocks() {
    run(
        "plain",
        include_str!("../../../corpus/traits/method_twice.lu"),
        "fail(E0515)",
        None,
    );
}

#[test]
fn a_generic_block_and_a_fixed_one() {
    run(
        "blanket",
        include_str!("../../../corpus/traits/method_twice_blanket.lu"),
        "fail(E0515)",
        None,
    );
}

#[test]
fn blocks_that_share_no_type() {
    run(
        "disjoint",
        include_str!("../../../corpus/traits/method_disjoint.lu"),
        "exit(0)",
        Some("3 7 5\n"),
    );
}

#[test]
fn one_block_that_defines_it_twice() {
    let source = format!(
        "struct Box {{ n: int }}\nimpl Box {{\n    fn score(self) -> int {{ 3 }}\n    fn score(self) -> int {{ 7 }}\n}}\n{MAIN}"
    );
    run("one_block", &source, "fail(E0515)", None);
}

#[test]
fn a_function_without_self_counts_too() {
    let source = format!(
        "struct Box {{ n: int }}\nimpl Box {{ fn score(self) -> int {{ 3 }} }}\nimpl Box {{ fn score(n: int) -> int {{ n }} }}\n{MAIN}"
    );
    run("no_self", &source, "fail(E0515)", None);
}

#[test]
fn partly_generic_blocks_that_meet() {
    // `Pair[int, bool]` fits both, though neither header holds the other.
    let source = "struct Pair[A, B] { a: A, b: B }\nimpl[T] Pair[T, bool] { fn score(self) -> int { 3 } }\nimpl[T] Pair[int, T] { fn score(self) -> int { 7 } }\nfn main() {\n    let a = Pair { a: 1, b: true }\n    print(\"{a.score()}\")\n}\n";
    run("meet", source, "fail(E0515)", None);
}
