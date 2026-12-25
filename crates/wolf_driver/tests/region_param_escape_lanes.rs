//! wolf-lang#1505 (`[mem.region.escape]`): data a callee builds in a region
//! it was passed does not outlive that region.
//!
//! A callee can build a value in a region parameter and let it out: as its
//! result, in a `mut` argument, or in an error's payload. The caller took
//! all three to live in the region current at the call, where a callee
//! builds by default, so it let them outlive the region that holds them.
//! With a region block, native and release then read freed storage and
//! printed another list's numbers (`wrong_answer`); with a region value they
//! were right only because nothing frees one natively (wolf-lang#1092).
//!
//! What a callee lets out is read off its own body, so a callee that uses
//! the region as scratch stays legal (`legal`). A callee whose body the
//! caller cannot see, a fn value or a trait's method, is taken to let its
//! data out by every door its signature has.
//!
//! Every program is E1010 on native, release and the checked machine. lupin
//! traps `region-fault` where it sees the read.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

struct Obs {
    verdict: String,
    stdout: String,
    codes: Vec<String>,
    version: String,
}

impl Obs {
    fn parse(bytes: &[u8], what: &str) -> Obs {
        let rec: serde_json::Value =
            serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{what} record parses: {e}"));
        let text = |key: &str| rec[key].as_str().unwrap_or("").trim_end().to_string();
        Obs {
            verdict: text("verdict"),
            stdout: text("stdout_inline"),
            codes: rec["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["code"].as_str().map(str::to_string))
                .collect(),
            version: text("impl_version"),
        }
    }

    fn answer(&self) -> String {
        format!(
            "{} [{}] {}",
            self.verdict,
            self.stdout,
            self.codes.join(" ")
        )
        .trim_end()
        .to_string()
    }
}

/// The sibling lupin: `LUPIN`, then a `wolf-interp` checkout beside an
/// ancestor. `WOLF_PAIRING_REQUIRE_SIBLING` makes an absent one a failure.
fn lupin() -> Option<PathBuf> {
    let found = match std::env::var_os("LUPIN") {
        Some(p) => Some(PathBuf::from(p)).filter(|p| p.is_file()),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .map(|d| d.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file()),
    };
    if found.is_none() {
        assert!(
            std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none(),
            "WOLF_PAIRING_REQUIRE_SIBLING is set and no sibling lupin was found"
        );
        eprintln!("SKIP: no sibling lupin on this host (set LUPIN); wolf's machines still ran");
    }
    found
}

/// Ask every machine, print each answer, then compare: `wolf` is the
/// answer of all three wolf machines, `other` lupin's by its version.
fn row(case: &str, wolf: &str, other: impl Fn(&str) -> String) {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/region_param")
        .join(case)
        .join("main.lu");
    let mut wrong = Vec::new();
    let mut check = |name: &str, got: String, want: String| {
        eprintln!("READING {case} {name} {got}");
        if got != want {
            wrong.push(format!("  {name}: answered {got}, wanted {want}"));
        }
    };
    for flag in ["--native", "--release", "--checked"] {
        let out = Command::new(lane_exit::wolf())
            .arg("conform-run")
            .arg(&entry)
            .arg(flag)
            .arg("--json")
            .output()
            .expect("wolf runs");
        if lane_exit::skipped(&out, flag, &format!("wolf {flag}")) {
            continue;
        }
        let obs = Obs::parse(&out.stdout, flag);
        check(
            flag.trim_start_matches("--"),
            obs.answer(),
            wolf.to_string(),
        );
    }
    if let Some(exe) = lupin() {
        let out = Command::new(exe)
            .arg("conform-run")
            .arg(&entry)
            .arg("--json")
            .output()
            .expect("lupin runs");
        let obs = Obs::parse(&out.stdout, "lupin");
        check(
            &format!("lupin-{}", obs.version),
            obs.answer(),
            other(&obs.version),
        );
    }
    assert!(wrong.is_empty(), "#1505 {case}:\n{}", wrong.join("\n"));
}

const FAULT: &str = "trap(region-fault) []";

fn refused(case: &str) {
    row(case, "fail(E1010) [] E1010", |_| FAULT.to_string());
}

/// Refused by wolf; lupin 0.1.64 runs the program to `answer`, and any other
/// release must trap.
fn refused_unseen_by_lupin_0_1_64(case: &str, answer: &str) {
    row(case, "fail(E1010) [] E1010", |version| {
        if version == "0.1.64" {
            format!("exit(0) [{answer}]")
        } else {
            FAULT.to_string()
        }
    });
}

#[test]
fn a_block_region_s_data_does_not_leave_through_a_call() {
    refused("wrong_answer");
}

#[test]
fn a_result_built_in_a_region_argument_stays_in_it() {
    refused("result");
}

#[test]
fn a_result_two_calls_down_stays_in_the_region() {
    refused("result_two_calls");
}

#[test]
fn a_field_of_the_result_stays_in_the_region() {
    refused("result_field");
}

#[test]
fn a_second_binding_of_the_result_holds_the_region_s_data() {
    refused("carried_let");
}

#[test]
fn a_call_that_takes_the_result_hands_the_region_s_data_on() {
    refused("carried_take");
}

/// lupin 0.1.64 does not trap on a list read out of a list.
#[test]
fn a_list_the_result_is_pushed_into_holds_the_region_s_data() {
    refused_unseen_by_lupin_0_1_64("carried_push", "500");
}

#[test]
fn a_list_literal_of_the_result_holds_the_region_s_data() {
    refused_unseen_by_lupin_0_1_64("carried_literal", "500");
}

#[test]
fn a_text_result_stays_in_the_region() {
    refused("result_text");
}

#[test]
fn a_fn_value_is_taken_to_answer_from_its_region_argument() {
    refused("fn_value");
}

#[test]
fn a_trait_method_is_taken_to_answer_from_its_region_argument() {
    refused("trait_method");
}

/// lupin 0.1.64 does not trap on text read out of a list.
#[test]
fn a_push_into_a_mut_argument_stays_in_the_region() {
    refused_unseen_by_lupin_0_1_64("mut_push", "built 5 here");
}

#[test]
fn a_replaced_mut_argument_stays_in_the_region() {
    refused("mut_assign");
}

#[test]
fn an_error_s_payload_stays_in_the_region() {
    refused("error_payload");
}

/// lupin 0.1.64 keeps a region temporary, so nothing it reads is gone.
#[test]
fn a_region_temporary_s_data_does_not_leave_the_call() {
    refused_unseen_by_lupin_0_1_64("temporary", "500");
}

/// lupin 0.1.64 makes the copy in the region of its original.
#[test]
fn a_copy_of_the_result_stays_legal() {
    row("copied", "exit(0) [500]", |version| {
        if version == "0.1.64" {
            FAULT.to_string()
        } else {
            "exit(0) [500]".to_string()
        }
    });
}

#[test]
fn a_callee_that_lets_nothing_out_stays_legal() {
    row("legal", "exit(0) [7 1000 1000 500]", |_| {
        "exit(0) [7 1000 1000 500]".to_string()
    });
}
