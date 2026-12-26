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
    codes: Vec<String>,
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
            codes: rec["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["code"].as_str().map(str::to_string))
                .collect(),
        }
    }

    /// The part of a record a row compares: the verdict, the output and
    /// the diagnostics' codes.
    fn answer(&self) -> String {
        let out = format!("{} [{}]", self.verdict, self.stdout.trim_end());
        if self.codes.is_empty() {
            return out;
        }
        format!("{out} {}", self.codes.join(" "))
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

/// The callee froze it, so the caller's binding ends without freeing it.
#[test]
fn a_frozen_region_a_callee_returned_is_kept() {
    row("frozen_returned", |name| match name {
        "checked" => held(200, 1_600_000, 3_200_000),
        n if n.starts_with("lupin-") => held(200, 3_273_600, 6_547_200),
        _ => held(200, 3_174_400, 6_348_800),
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

/// The check no longer knows which region `q` holds; the return moves it
/// all the same.
#[test]
fn a_region_an_if_picked_is_freed_by_the_caller_it_goes_to() {
    holds_nothing("picked_then_returned", 200_000);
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

#[test]
fn a_region_a_statement_moves_to_nobody_is_freed() {
    holds_nothing_but_lupin_0_1_64("moved_statement", 200_000);
}

#[test]
fn a_region_moved_to_a_wildcard_is_freed() {
    holds_nothing_but_lupin_0_1_64("moved_wildcard", 200_000);
}

#[test]
fn a_region_result_a_statement_drops_is_freed() {
    holds_nothing_but_lupin_0_1_64("result_statement", 200);
}

/// Each region is filled twice, by `make` and by the call, so lupin 0.1.64
/// keeps twice what the other routes do.
#[test]
fn a_region_temporary_is_freed_after_its_call() {
    row("temporary_argument", |name| match name {
        "lupin-0.1.64" => held(200_000, 6_547_200, 13_094_400),
        _ => held(200_000, 0, 0),
    });
}

#[test]
fn a_region_temporary_is_freed_when_a_later_argument_leaves() {
    holds_nothing_but_lupin_0_1_64("temporary_then_exit", 1_400);
}

// ---- programs a free would turn into reads of freed storage: refused ----

/// `[mem.tier0.mode.read]`: a region parameter without a mode is lent. Giving
/// it away is E1002, as it is for a `List`; lupin 0.1.64 runs the program
/// and traps when the first owner's region is gone.
fn a_lent_region_is_not_given_away(case: &str) {
    row(case, |name| {
        if name == "lupin-0.1.64" {
            "trap(region-fault) []".to_string()
        } else {
            "fail(E1002) [] E1002".to_string()
        }
    });
}

#[test]
fn a_lent_region_is_not_returned() {
    a_lent_region_is_not_given_away("param_returned");
}

#[test]
fn a_lent_region_is_not_returned_beside_its_data() {
    a_lent_region_is_not_given_away("param_returned_data");
}

#[test]
fn a_lent_region_is_not_moved_by_the_callee() {
    a_lent_region_is_not_given_away("param_moved");
}

#[test]
fn a_lent_region_is_not_sent() {
    a_lent_region_is_not_given_away("param_sent");
}

/// `[mem.region.escape]`: a region's data does not outlive the binding that
/// owns the region, wherever the region moved. E1010; lupin traps.
fn data_does_not_outlive_its_region(case: &str) {
    row(case, |name| {
        if name.starts_with("lupin-") {
            "trap(region-fault) []".to_string()
        } else {
            "fail(E1010) [] E1010".to_string()
        }
    });
}

#[test]
fn data_is_not_read_after_its_region_moved_and_ended() {
    data_does_not_outlive_its_region("data_after_move");
}

#[test]
fn data_is_not_read_after_its_region_was_sent() {
    data_does_not_outlive_its_region("data_after_send");
}

/// wolf-lang#1511, wrong before the free too: the region is a block's. The
/// call's current region is one this frame was passed, so the rule for what
/// a callee builds where it is called (`[conc.chan.payload]`) does not see
/// it.
#[test]
fn a_callee_does_not_send_what_it_built_in_a_region_argument() {
    data_does_not_outlive_its_region("sent_out_named");
}

#[test]
fn a_fn_value_does_not_send_what_it_built_in_a_region_argument() {
    data_does_not_outlive_its_region("sent_out_value");
}

#[test]
fn a_trait_method_does_not_send_what_it_built_in_a_region_argument() {
    data_does_not_outlive_its_region("sent_out_trait");
}

/// wolf-lang#1523 (`[mem.region.scalar]`): a number names no region, so
/// sending one sends nothing of the list it was read from.
#[test]
fn a_length_may_be_sent_out_of_the_region_of_its_list() {
    row("sent_number_len", |_| "exit(0) [3]".to_string());
}

#[test]
fn an_element_that_is_a_number_may_be_sent_out_of_its_region() {
    row("sent_number_elem", |_| "exit(0) [1]".to_string());
}

/// Nor is it data of the region a callee was passed.
#[test]
fn a_callee_may_send_the_length_of_what_it_built_in_a_region_argument() {
    row("sent_number_callee_len", |_| "exit(0) [3]".to_string());
}

#[test]
fn a_callee_may_send_a_number_it_read_in_a_region_argument() {
    row("sent_number_callee_elem", |_| "exit(0) [1]".to_string());
}

/// Text is: its bytes live where the list was built. The list and the text
/// are two allocations, and each is reported.
#[test]
fn text_read_out_of_a_list_is_not_sent_out_of_its_region() {
    row("sent_text_elem", |name| {
        if name.starts_with("lupin-") {
            "trap(region-fault) []".to_string()
        } else {
            "fail(E1010) [] E1010 E1010".to_string()
        }
    });
}

#[test]
fn a_callee_does_not_send_text_it_read_in_a_region_argument() {
    data_does_not_outlive_its_region("sent_text_callee");
}

/// A type parameter may hold a channel, but this call names its type, and
/// that type holds none.
#[test]
fn a_generic_that_only_uses_its_region_as_scratch_stays_legal() {
    row("generic_scratch", |_| "exit(0) [total 4008]".to_string());
}

#[test]
fn a_break_ends_the_regions_of_the_scopes_it_leaves() {
    data_does_not_outlive_its_region("data_after_break");
}

#[test]
fn a_block_s_value_does_not_live_in_its_own_region() {
    data_does_not_outlive_its_region("block_value");
}

#[test]
fn an_if_arm_s_value_does_not_live_in_its_own_region() {
    data_does_not_outlive_its_region("if_value_data");
}

#[test]
fn a_match_arm_s_value_does_not_live_in_its_own_region() {
    data_does_not_outlive_its_region("match_value_data");
}

#[test]
fn a_block_s_value_does_not_live_in_a_region_that_moved_inside_it() {
    data_does_not_outlive_its_region("block_value_moved");
}

#[test]
fn a_block_s_value_may_be_a_number_read_from_its_region() {
    row("block_value_scalar", |_| "exit(0) [total 2000]".to_string());
}

/// The same on the routes where every machine kept the region: lupin
/// 0.1.64 still keeps it, so it runs the program to its right answer.
fn data_does_not_outlive_a_dropped_region(case: &str, total: i64) {
    row(case, |name| {
        if name == "lupin-0.1.64" {
            format!("exit(0) [total {total}]")
        } else if name.starts_with("lupin-") {
            "trap(region-fault) []".to_string()
        } else {
            "fail(E1010) [] E1010".to_string()
        }
    });
}

#[test]
fn data_is_not_read_after_the_send_of_its_region_failed() {
    data_does_not_outlive_a_dropped_region("data_after_failed_send", 2_000);
}

#[test]
fn data_does_not_leave_in_an_argument_beside_its_returned_region() {
    data_does_not_outlive_a_dropped_region("data_out_of_dropped_result", 48);
}

#[test]
fn a_proc_does_not_send_data_of_its_region_argument() {
    data_does_not_outlive_a_dropped_region("data_sent_by_proc", 4);
}

// ---- an operand waits while a later one ends its region ----

#[test]
fn a_lent_list_is_not_read_after_a_later_argument_ended_its_region() {
    data_does_not_outlive_its_region("waiting_list");
}

#[test]
fn a_receiver_is_not_read_after_an_argument_ended_its_region() {
    data_does_not_outlive_its_region("waiting_receiver");
}

#[test]
fn a_text_argument_is_not_read_after_a_later_one_ended_its_region() {
    data_does_not_outlive_its_region("waiting_text");
}

#[test]
fn an_unnamed_argument_is_not_read_after_a_later_one_ended_its_region() {
    data_does_not_outlive_its_region("waiting_temporary");
}

#[test]
fn a_taken_argument_is_not_read_after_a_later_one_ended_its_region() {
    data_does_not_outlive_its_region("waiting_taken");
}

#[test]
fn a_tuple_element_is_not_kept_after_a_later_one_ended_its_region() {
    data_does_not_outlive_its_region("waiting_tuple");
}

/// Refused by wolf; lupin 0.1.64 reads the ended region's text.
fn waiting_data_lupin_0_1_64_reads(case: &str, answer: &str) {
    row(case, |name| {
        if name == "lupin-0.1.64" {
            format!("exit(0) [{answer}]")
        } else if name.starts_with("lupin-") {
            "trap(region-fault) []".to_string()
        } else {
            "fail(E1010) [] E1010".to_string()
        }
    });
}

#[test]
fn an_operand_is_not_read_after_the_other_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("waiting_operator", "built 5 here tail");
}

#[test]
fn a_text_receiver_is_not_read_after_an_argument_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("waiting_text_method", "true");
}

#[test]
fn a_hole_is_not_written_after_a_later_one_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("waiting_hole", "built 5 here 7");
}

/// The region ends on the path that leaves, or is another one.
#[test]
fn an_operand_whose_region_lives_on_stays_legal() {
    row("waiting_legal", |_| "exit(0) [14 100 14 9]".to_string());
}

// ---- read or written after a sub-expression, a guard, a `defer` or a
// ---- loop's turn ended the region

/// A list slice reads the list once its endpoints have run
/// (`[mem.list.slice]`).
#[test]
fn a_list_is_not_sliced_after_an_endpoint_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("late_slice", "500 2");
}

#[test]
fn a_list_is_not_indexed_after_the_index_ended_its_region() {
    data_does_not_outlive_its_region("late_index");
}

#[test]
fn a_map_is_not_looked_in_after_the_key_ended_its_region() {
    data_does_not_outlive_its_region("late_map_key");
}

/// `s.bytes()` reads the bytes of `s` where they are.
#[test]
fn the_bytes_of_a_text_are_not_indexed_after_the_index_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("late_bytes", "117");
}

#[test]
fn the_bytes_of_a_text_are_not_passed_on_after_a_later_argument_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("late_bytes_argument", "117");
}

/// A closure holds what it captured: called with an argument that ends the
/// region, called later, under a second name, and passed on.
#[test]
fn a_closure_is_not_called_after_an_argument_ended_its_capture_s_region() {
    data_does_not_outlive_its_region("late_closure_called");
}

#[test]
fn a_closure_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_named");
}

#[test]
fn a_closure_s_second_name_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_second_name");
}

#[test]
fn a_closure_argument_is_not_called_after_a_later_one_ended_its_capture_s_region() {
    data_does_not_outlive_its_region("late_closure_argument");
}

#[test]
fn a_closure_in_a_struct_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_in_struct");
}

#[test]
fn a_closure_in_a_list_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_in_list");
}

#[test]
fn a_closure_a_function_hands_back_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_returned");
}

#[test]
fn a_closure_kept_in_a_mut_argument_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_kept");
}

#[test]
fn a_closure_pushed_into_a_list_is_not_called_after_its_capture_s_region_ended() {
    data_does_not_outlive_its_region("late_closure_pushed");
}

/// `get` copies the inner list and shares its texts' bytes.
#[test]
fn texts_a_method_copied_out_are_not_read_after_their_region_ended() {
    data_does_not_outlive_its_region("late_get_text");
}

#[test]
fn texts_a_method_copied_out_do_not_wait_past_their_region() {
    data_does_not_outlive_its_region("late_get_argument");
}

/// A guard runs before the arms below it are tested.
#[test]
fn text_is_not_matched_again_after_a_guard_ended_its_region() {
    waiting_data_lupin_0_1_64_reads("late_guard_text", "2");
}

#[test]
fn a_later_arm_does_not_read_what_a_guard_ended() {
    data_does_not_outlive_its_region("late_guard_list");
}

#[test]
fn a_later_arm_does_not_read_whole_what_a_guard_ended() {
    data_does_not_outlive_its_region("late_guard_taken");
}

/// A `defer` runs after the block's value is made.
#[test]
fn a_block_s_value_does_not_live_in_a_region_its_defer_ends() {
    data_does_not_outlive_its_region("late_defer");
}

/// A write into freed storage is no better than a read of it.
#[test]
fn an_element_is_not_written_after_the_region_ended() {
    data_does_not_outlive_its_region("late_store");
}

#[test]
fn an_element_never_read_is_not_written_after_the_region_ended() {
    data_does_not_outlive_its_region("late_store_alone");
}

#[test]
fn an_element_is_not_written_after_its_index_ended_the_region() {
    data_does_not_outlive_its_region("late_store_index");
}

#[test]
fn an_element_is_not_written_after_the_stored_value_ended_the_region() {
    data_does_not_outlive_its_region("late_store_value");
}

#[test]
fn an_element_is_not_added_to_after_the_added_value_ended_the_region() {
    data_does_not_outlive_its_region("late_store_added");
}

#[test]
fn a_list_is_not_copied_in_after_the_index_ended_its_region() {
    data_does_not_outlive_its_region("late_store_copied");
}

#[test]
fn a_map_is_not_written_after_the_region_ended() {
    data_does_not_outlive_its_region("late_map_store");
}

#[test]
fn a_field_is_not_written_after_the_region_ended() {
    data_does_not_outlive_its_region("late_field_store");
}

#[test]
fn a_list_is_not_pushed_to_after_an_argument_ended_its_region() {
    data_does_not_outlive_its_region("late_push");
}

/// The loop reads its list again on every turn.
#[test]
fn a_loop_does_not_go_round_after_its_body_ended_the_list_s_region() {
    waiting_data_lupin_0_1_64_reads("late_loop_turn", "6");
}

/// A copied list of numbers names nothing of the region. lupin 0.1.64 takes
/// it for the list inside.
#[test]
fn numbers_a_method_copied_out_outlive_the_region() {
    row("late_get_numbers", |name| {
        if name == "lupin-0.1.64" {
            "trap(region-fault) []".to_string()
        } else {
            "exit(0) [500]".to_string()
        }
    });
}

/// A loop that leaves reads its list no more.
#[test]
fn a_loop_that_leaves_may_end_its_list_s_region() {
    row("late_loop_leaves", |_| "exit(0) [9]".to_string());
}

/// A binding given a new value names nothing of the old one's region.
#[test]
fn a_binding_replaced_whole_after_the_region_ended_stays_legal() {
    row("late_replaced", |_| "exit(0) [7]".to_string());
}

/// Nothing of the region is read or written after it ended.
#[test]
fn what_names_nothing_of_an_ended_region_stays_legal() {
    row("late_legal", |_| {
        "exit(0) [14 5 31 0\n46 8 10 1001]".to_string()
    });
}

// ---- a block's own value that a call built in the block's region
// ---- (wolf-lang#1505's data, by the door of `[mem.region.escape]`)

#[test]
fn a_block_s_value_is_not_what_a_call_built_in_its_region() {
    waiting_data_lupin_0_1_64_reads("call_value_block", "500");
}

#[test]
fn an_arm_s_value_is_not_what_a_call_built_in_its_region() {
    waiting_data_lupin_0_1_64_reads("call_value_arm", "500");
}

#[test]
fn a_block_s_value_is_not_what_a_call_built_in_a_region_that_moved_inside_it() {
    waiting_data_lupin_0_1_64_reads("call_value_moved", "500");
}

#[test]
fn the_length_of_what_a_call_built_in_the_block_s_region_is_not_read() {
    waiting_data_lupin_0_1_64_reads("call_value_length", "3");
}

/// The number is read before the region ends.
#[test]
fn a_number_read_from_what_a_call_built_leaves_the_block() {
    row("call_value_number", |_| "exit(0) [500]".to_string());
}

// ---- the pages themselves, on linux ----

/// `WORK` is one call's body. The witness warms itself with 100 calls, then
/// reads its own anonymous memory before and after 100,000 more.
const WITNESS: &str = r#"
fn field(text: str, key: str) -> str {
    for line in text.lines() {
        if line.starts_with(key) {
            return ((line.strip_prefix(key) else "").trim().strip_suffix("kB") else "?").trim()
        }
    }
    "?"
}

fn mark(tag: str) {
    region probe {
        let sm = fs_read_text("/proc/self/smaps_rollup") else ""
        print("mark {tag} anon={field(sm, "Anonymous:")} swap={field(sm, "Swap:")}")
    }
}

fn work(k: int) -> int {
WORK
}

fn calls(n: int) -> int {
    var total = 0
    for k in 0..n {
        total += work(k)
    }
    total
}

fn main() -> int {
    let warm = calls(100)
    mark("warm")
    mark("before")
    let total = calls(100000)
    mark("after")
    print("done {warm + total}")
    0
}
"#;

const VALUE_FORM: &str = "    let r = region()
    var n = 0
    in r {
        var xs = List[int]()
        (mut xs).push(k)
        n = xs.len
    }
    n";

const BLOCK_FORM: &str = "    var n = 0
    region r {
        var xs = List[int]()
        (mut xs).push(k)
        n = xs.len
    }
    n";

/// The anonymous kB, resident and swapped, on the witness's `mark` line. A
/// reading it could not take fails the row.
fn mark_kb(text: &str, tag: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.starts_with(&format!("mark {tag} ")))
        .unwrap_or_else(|| panic!("no `mark {tag}` line: {text}"));
    let word = |key: &str| -> u64 {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("the witness could not read `{key}`: {line}"))
    };
    word("anon=") + word("swap=")
}

/// What 100,000 calls add to the witness's memory, in kB; `None` when the
/// run named the tier as one this host skips.
fn growth_kb(form: &str, body: &str, release: bool) -> Option<u64> {
    let tier = if release { "release" } else { "native" };
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("region_value_free_lanes")
        .join(format!("{form}-{tier}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("witness directory");
    let src = dir.join("main.lu");
    std::fs::write(&src, WITNESS.replace("WORK", body)).expect("witness source");
    let exe = dir.join("witness");
    let mut build = Command::new(lane_exit::wolf());
    build.arg("build").arg(&src).arg("-o").arg(&exe);
    if release {
        build.arg("--release");
    }
    let out = build.output().expect("wolf build runs");
    if lane_exit::skipped(&out, lane_exit::Machine::tier(release), "wolf build") {
        return None;
    }
    assert!(
        out.status.success(),
        "the {form} {tier} witness builds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(&exe).output().expect("the witness runs");
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(
        run.status.success() && text.contains("done 100100"),
        "the {form} {tier} witness finished: {text}"
    );
    let (before, after) = (mark_kb(&text, "before"), mark_kb(&text, "after"));
    let grew = after.saturating_sub(before);
    eprintln!("READING pages {form} {tier} before={before} after={after} grew={grew}");
    Some(grew)
}

/// 100,000 calls add no more than two pages, on both compiled tiers.
fn pages_stay(form: &str, body: &str) {
    if !cfg!(target_os = "linux") {
        eprintln!("SKIP pages {form}: the witness reads /proc/self/smaps_rollup (linux only)");
        return;
    }
    let grew: Vec<_> = [false, true]
        .into_iter()
        .filter_map(|release| growth_kb(form, body, release))
        .collect();
    assert!(
        grew.iter().all(|kb| *kb <= 8),
        "#1092 {form}: 100,000 calls added {grew:?} kB; two pages are 8"
    );
}

#[test]
fn a_hundred_thousand_block_regions_add_no_pages() {
    pages_stay("block", BLOCK_FORM);
}

#[test]
fn a_hundred_thousand_region_values_add_no_pages() {
    pages_stay("value", VALUE_FORM);
}
