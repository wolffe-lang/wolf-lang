//! wolf-lang#1512 (`[conc.chan.type]`): a channel's payload type is checked
//! where a generic function's caller picks it.
//!
//! `channel[List[int]](1)` is E1102. `fn mk[T](x: T) -> channel[T]` called
//! with a list made the same channel and was accepted, and the list then had
//! two owners: a sender that changed it after the send changed what the
//! receiver read. Each program under `fixtures/generic_channel/` reaches a
//! payload E1102 forbids by one more route, or reaches a legal one.
//!
//! Each row asks native, release, the checked machine and lupin. A row reads
//! every machine before it fails, and prints a `READING` line for each, so
//! one failure never hides another machine's answer.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

const MACHINES: [&str; 3] = ["--native", "--release", "--checked"];
const REFUSED: &str = "fail(E1102) [] E1102";

/// The part of a record a row compares: the verdict, the output and the
/// diagnostics' codes. The version comes first.
fn answer(bytes: &[u8], what: &str) -> (String, String) {
    let rec: serde_json::Value =
        serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{what} record parses: {e}"));
    let text = |key: &str| rec[key].as_str().unwrap_or("").to_string();
    let mut out = format!("{} [{}]", text("verdict"), text("stdout_inline").trim_end());
    for d in rec["diagnostics"].as_array().into_iter().flatten() {
        out.push(' ');
        out.push_str(d["code"].as_str().unwrap_or("?"));
    }
    (text("impl_version"), out)
}

fn fixture(case: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/generic_channel")
        .join(case)
        .join("main.lu");
    assert!(p.is_file(), "fixture missing: {}", p.display());
    p
}

/// One wolf machine's answer, or `None` when the run named that machine as
/// one this host skips.
fn machine(entry: &Path, flag: &str) -> Option<String> {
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
    Some(answer(&out.stdout, flag).1)
}

/// The sibling lupin: `LUPIN`, then a `wolf-interp` checkout beside an
/// ancestor. `WOLF_PAIRING_REQUIRE_SIBLING` makes an absent one a failure.
fn lupin(entry: &Path) -> Option<(String, String)> {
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
    Some(answer(&out.stdout, "lupin"))
}

/// Ask every machine. The three wolf machines answer `wolf`; lupin 0.1.64
/// answers `lupin_0_1_64`, and any other lupin answers as wolf does.
fn row(case: &str, wolf: &str, lupin_0_1_64: &str) {
    let entry = fixture(case);
    let mut wrong = Vec::new();
    let mut check = |name: &str, got: String, want: &str| {
        eprintln!("READING {case} {name} {got}");
        if got != want {
            wrong.push(format!("  {name}: answered {got}, wanted {want}"));
        }
    };
    for flag in MACHINES {
        if let Some(got) = machine(&entry, flag) {
            check(flag.trim_start_matches("--"), got, wolf);
        }
    }
    if let Some((version, got)) = lupin(&entry) {
        let want = if version == "0.1.64" {
            lupin_0_1_64
        } else {
            wolf
        };
        check(&format!("lupin-{version}"), got, want);
    }
    assert!(wrong.is_empty(), "#1512 {case}:\n{}", wrong.join("\n"));
}

/// The call is refused; lupin 0.1.64 still runs the program and prints
/// `lupin_0_1_64`.
fn refused(case: &str, lupin_0_1_64: &str) {
    row(case, REFUSED, &format!("exit(0) [{lupin_0_1_64}]"));
}

fn runs(case: &str, stdout: &str) {
    let want = format!("exit(0) [{stdout}]");
    row(case, &want, &want);
}

// ---- the channel leaves the function that makes it ----

#[test]
fn a_generic_function_does_not_make_a_channel_of_lists() {
    refused("returned", "made");
}

/// The wrong answer: every wolf machine printed `got 99`, the value written
/// after the send.
#[test]
fn a_list_changed_after_its_send_is_refused() {
    refused("sent_then_changed", "sent 99 got 1");
}

#[test]
fn a_channel_passed_straight_on_is_refused() {
    refused("passed_on", "1");
}

#[test]
fn a_struct_that_holds_the_channel_does_not_hide_it() {
    refused("struct_holds_channel", "sent 99 got 1");
}

// ---- the payload is not the parameter itself ----

#[test]
fn a_struct_with_a_list_field_is_refused() {
    refused("struct_with_list", "made");
}

#[test]
fn a_pair_with_the_parameter_inside_is_refused() {
    refused("in_a_pair", "made");
}

/// A region is sent on its own, never inside another value: a copied handle
/// would be two owners (`[conc.chan.payload]`).
#[test]
fn a_region_inside_a_pair_is_refused() {
    refused("region_in_a_pair", "made");
}

// ---- the call that picks the type is not the one that makes the channel ----

#[test]
fn a_second_generic_function_does_not_hide_the_channel() {
    refused("second_function", "made");
}

#[test]
fn a_channel_that_never_leaves_its_function_is_refused() {
    refused("never_leaves", "1");
}

#[test]
fn a_generic_method_is_refused() {
    refused("method", "made");
}

#[test]
fn a_trait_s_method_reached_through_a_bound_is_refused() {
    refused("trait_method", "1");
}

#[test]
fn a_trait_s_default_method_is_refused() {
    refused("trait_default", "1");
}

/// The cast is where a trait object's method is chosen.
#[test]
fn a_trait_object_is_refused_at_its_cast() {
    refused("trait_object", "1");
}

// ---- what stays legal ----

#[test]
fn numbers_and_text_are_sent_through_a_generic_function() {
    runs("legal_scalars", "5 t");
}

#[test]
fn a_struct_of_numbers_and_text_is_sent_through_two_generic_functions() {
    runs("legal_struct", "7 3 q 4 false");
}

/// The function takes the channel and makes none, so it asks nothing of `T`.
#[test]
fn a_generic_function_may_take_a_channel() {
    runs("legal_channel_passed_in", "2 5");
}

/// The list picks `T`, but the channel carries `int`.
#[test]
fn a_channel_of_another_type_asks_nothing_of_the_parameter() {
    runs("legal_other_payload", "3 2");
}

#[test]
fn a_channel_may_carry_a_channel() {
    runs("legal_channel_of_channels", "9");
}
