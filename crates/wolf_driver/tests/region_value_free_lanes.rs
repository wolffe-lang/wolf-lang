//! wolf-lang#1092 (`[mem.region.intra.2]`, `[mem.region.account.2]`): a
//! region value (`let r = region()`) is freed, as a region block is.
//!
//! The native tiers made the region and never freed it: a function that
//! made one kept its chunks until the process exited, on every call. Each
//! program under `fixtures/region_value/` calls `work` 100 times and then
//! 100 times more, and prints what `live_region_bytes()` holds after each
//! hundred beyond what it held before the first. The count is the
//! runtime's own and exact, so a row asks for exactly 0 both times: one
//! kept region is 1,024 bytes or more, and no allocator noise can hide it.
//! The printed total proves the calls ran.
//!
//! One row is one way a region value leaves, or does not leave, its scope,
//! and each asks native, release, the checked machine and lupin. A row
//! reads every machine before it fails, and prints a `READING` line for
//! each, so one failure never hides another machine's answer.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

const MACHINES: [&str; 3] = ["--native", "--release", "--checked"];

#[derive(Debug)]
struct Obs {
    verdict: String,
    stdout: String,
    version: String,
}

impl Obs {
    fn parse(bytes: &[u8], what: &str) -> Obs {
        let rec: serde_json::Value =
            serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{what} record parses: {e}"));
        let text = |key: &str| rec[key].as_str().unwrap_or("").to_string();
        Obs {
            verdict: text("verdict"),
            stdout: text("stdout_inline"),
            version: text("impl_version"),
        }
    }

    /// The part of a record a row compares: the verdict and the output.
    fn answer(&self) -> String {
        format!("{} [{}]", self.verdict, self.stdout.trim_end())
    }
}

fn fixture(case: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/region_value")
        .join(case)
        .join("main.lu");
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// One wolf machine's record, or `None` when the run named that machine as
/// one this host skips.
fn machine(entry: &Path, flag: &str) -> Option<Obs> {
    let out = Command::new(lane_exit::wolf())
        .arg("conform-run")
        .arg(entry)
        .arg(flag)
        .arg("--json")
        .output()
        .expect("wolf runs");
    if lane_exit::skipped(&out, flag, &format!("wolf {flag}")) {
        return None;
    }
    assert!(
        out.status.success(),
        "conform-run {flag} on {}: {}",
        entry.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(Obs::parse(&out.stdout, flag))
}

/// The sibling lupin: `LUPIN`, then a `wolf-interp` checkout beside an
/// ancestor. `WOLF_PAIRING_REQUIRE_SIBLING` makes an absent one a failure.
fn lupin(entry: &Path) -> Option<Obs> {
    let found = match std::env::var_os("LUPIN") {
        Some(p) => Some(PathBuf::from(p)).filter(|p| p.is_file()),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .map(|d| d.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file()),
    };
    let Some(exe) = found else {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "WOLF_PAIRING_REQUIRE_SIBLING is set and no sibling lupin was found"
        );
        eprintln!("SKIP: no sibling lupin on this host (set LUPIN); wolf's machines still ran");
        return None;
    };
    let out = Command::new(exe)
        .arg("conform-run")
        .arg(entry)
        .arg("--json")
        .output()
        .expect("lupin runs");
    Some(Obs::parse(&out.stdout, "lupin"))
}

/// Ask every machine, then compare with `want`, which takes a machine's
/// name: `native`, `release`, `checked`, or lupin with its version
/// (`lupin-0.1.64`), so an answer pinned to one release stays with it.
fn row(case: &str, want: impl Fn(&str) -> String) {
    let entry = fixture(case);
    let mut wrong = Vec::new();
    let mut check = |name: &str, obs: Option<Obs>| {
        let Some(obs) = obs else { return };
        let (got, want) = (obs.answer(), want(name));
        eprintln!("READING {case} {name} {got}");
        if got != want {
            wrong.push(format!("  {name}: answered {got}, wanted {want}"));
        }
    };
    for flag in MACHINES {
        check(flag.trim_start_matches("--"), machine(&entry, flag));
    }
    if let Some(obs) = lupin(&entry) {
        check(&format!("lupin-{}", obs.version), Some(obs));
    }
    assert!(wrong.is_empty(), "#1092 {case}:\n{}", wrong.join("\n"));
}

fn held(total: i64, first: i64, second: i64) -> String {
    format!("exit(0) [total {total} held {first} {second}]")
}

/// Every machine holds nothing after the calls.
fn holds_nothing(case: &str, total: i64) {
    row(case, |_| held(total, 0, 0));
}

// ---- controls: right before the fix and after it ----

#[test]
fn the_block_form_holds_nothing() {
    holds_nothing("block_form", 200_000);
}

#[test]
fn a_proc_frees_the_region_it_made() {
    holds_nothing("proc_body", 200_000);
}

/// `[mem.region.freeze.1]`: frozen data is immutable forever, so its region
/// stays, one per call. The counts are each machine's own units.
#[test]
fn a_frozen_region_is_kept() {
    row("frozen", |name| match name {
        "checked" => held(8_200, 1_600_000, 3_200_000),
        n if n.starts_with("lupin-") => held(8_200, 3_273_600, 6_547_200),
        _ => held(8_200, 3_174_400, 6_348_800),
    });
}

// ---- the region never leaves the scope that made it ----

#[test]
fn a_region_value_is_freed_when_its_function_returns() {
    holds_nothing("issue", 200_000);
}

#[test]
fn a_region_value_in_a_loop_body_is_freed_every_turn() {
    holds_nothing("loop_body", 600_000);
}

#[test]
fn break_and_continue_free_the_region() {
    holds_nothing("break_continue", 800_000);
}

#[test]
fn an_early_return_frees_the_region() {
    holds_nothing("early_return", 200_100);
}

#[test]
fn a_question_mark_frees_the_region() {
    holds_nothing("question_mark", 1_400);
}

#[test]
fn a_deferred_use_runs_before_the_free() {
    holds_nothing("deferred", 200_000);
}

#[test]
fn data_read_after_the_last_mention_of_the_region_is_still_there() {
    holds_nothing("data_read_last", 399_800);
}

// ---- the region moves to a new owner, who frees it ----

#[test]
fn a_returned_region_is_freed_by_its_caller() {
    holds_nothing("returned", 200_000);
}

#[test]
fn a_rebound_region_is_freed_once() {
    holds_nothing("rebound", 200_000);
}

#[test]
fn a_region_moved_to_an_inner_scope_is_freed_once() {
    holds_nothing("moved_inner", 200_200);
}

#[test]
fn the_region_an_if_did_not_choose_is_freed_too() {
    holds_nothing("if_value", 200_000);
}

#[test]
fn a_region_moved_on_one_path_is_freed_on_both() {
    holds_nothing("moved_one_path", 200_000);
}

#[test]
fn a_received_region_is_freed_by_its_receiver() {
    holds_nothing("sent_received", 400_000);
}

#[test]
fn data_read_while_the_new_owner_is_in_scope_is_still_there() {
    holds_nothing("data_while_owned", 201_000);
}

/// A region freed twice would be handed out twice: two regions made after a
/// move would share storage, and `work` would answer 0 instead of 1.
#[test]
fn regions_made_after_a_move_are_distinct() {
    holds_nothing("fresh_after_move", 200);
}

// ---- routes on which every machine keeps the region today ----

/// lupin 0.1.64 keeps the region on these routes, and its answer is pinned
/// to that release; any other release must hold nothing.
fn holds_nothing_but_lupin_0_1_64(case: &str, total: i64) {
    row(case, |name| match name {
        "lupin-0.1.64" => held(total, 3_273_600, 6_547_200),
        _ => held(total, 0, 0),
    });
}

#[test]
fn a_region_whose_send_fails_is_freed() {
    holds_nothing_but_lupin_0_1_64("closed_send", 200_000);
}

#[test]
fn a_region_result_nobody_binds_is_freed() {
    holds_nothing_but_lupin_0_1_64("discarded", 200);
}

#[test]
fn a_region_passed_to_a_proc_is_freed_at_its_exit() {
    holds_nothing_but_lupin_0_1_64("proc_argument", 200_000);
}

// ---- programs that are right only because the region is kept ----

/// Each program reads a region, or data in one, after an owner of that
/// region has ended. The compiled machines answer correctly only because
/// nothing frees the region, and the checked machine does not see the read;
/// lupin traps `region-fault`. These are today's answers, held so that a
/// free cannot land while the programs still compile: it would turn them
/// into reads of freed storage.
fn right_only_while_the_region_is_kept(case: &str, total: i64) {
    row(case, |name| {
        if name.starts_with("lupin-") {
            "trap(region-fault) []".to_string()
        } else {
            format!("exit(0) [total {total}]")
        }
    });
}

#[test]
fn today_a_lent_region_can_be_returned() {
    right_only_while_the_region_is_kept("param_returned", 8_000);
}

#[test]
fn today_a_lent_region_can_be_returned_and_its_data_read() {
    right_only_while_the_region_is_kept("param_returned_data", 2_000);
}

#[test]
fn today_a_lent_region_can_be_moved_by_the_callee() {
    right_only_while_the_region_is_kept("param_moved", 8_000);
}

#[test]
fn today_a_lent_region_can_be_sent() {
    right_only_while_the_region_is_kept("param_sent", 4_000);
}

#[test]
fn today_data_can_be_read_after_its_region_moved_and_ended() {
    right_only_while_the_region_is_kept("data_after_move", 2_000);
}

#[test]
fn today_data_can_be_read_after_its_region_was_sent_and_ended() {
    right_only_while_the_region_is_kept("data_after_send", 2_000);
}
