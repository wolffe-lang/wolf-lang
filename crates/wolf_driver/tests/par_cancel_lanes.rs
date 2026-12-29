//! wolf-lang#1645 (`[conc.task.par.fail]`): a `par` in a proc that was cancelled computes every
//! element, on every machine. "The partially filled `out` is never
//! observable": until these rows a part stopped at its 64th element when an
//! enclosing scope was cancelled, and the `par` answered as if it had
//! finished, with a list whose rest nobody had written.

mod lane_exit;

use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, program: &Path, args: &[&str]) -> Output {
    Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .expect("runs")
}

fn every_machine(name: &str, source: &str, want: &str) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("par_cancel_lanes")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    std::fs::write(dir.join("main.lu"), source).expect("the program");
    let wolf = Path::new(lane_exit::wolf());
    for (tier, flags) in [("native", &[][..]), ("release", &["--release"][..])] {
        let mut args = vec!["build", "main.lu", "-o", tier];
        args.extend(flags);
        let out = run(&dir, wolf, &args);
        if lane_exit::skipped(&out, tier, tier) {
            continue;
        }
        assert!(out.status.success(), "{name} {tier} build: {out:?}");
        let out = run(&dir, &dir.join(tier), &[]);
        assert!(out.status.success(), "{name} {tier}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{name} {tier}");
    }
    let printed = |out: &Output, what: &str| {
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{name}, {what}: {e}: {out:?}"));
        assert_eq!(rec["verdict"], "exit(0)", "{name}, {what}: {rec}");
        rec["stdout_inline"].as_str().unwrap_or("").to_string()
    };
    let out = run(
        &dir,
        wolf,
        &["conform-run", "--json", "--checked", "main.lu"],
    );
    assert_eq!(printed(&out, "checked"), want, "{name} checked");
    if let Some(lupin) = lane_exit::lupin(lane_exit::Scope::Part) {
        let out = run(&dir, &lupin, &["conform-run", "main.lu", "--json"]);
        assert_eq!(printed(&out, "lupin"), want, "{name} lupin");
    }
}

#[test]
fn every_value_is_computed() {
    every_machine(
        "whole",
        include_str!("fixtures/par_cancel/whole.lu"),
        "values 50000; wrong 0\njoined 0\n",
    );
}

#[test]
fn elements_that_own_memory_are_whole_and_freed() {
    every_machine(
        "owns",
        include_str!("fixtures/par_cancel/owns.lu"),
        "wrong 0; grown by less than 64 kB: true\n",
    );
}
