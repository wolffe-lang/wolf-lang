//! Multi-block callees with effect-token parameters (every `mut` parameter
//! carries one) inline when they are small, and the splice rebuilds each
//! token chain's final version at every return (wolf-lang#978).
//!
//! An earlier guard pinned these two shapes out of line: the splice scanned only
//! the entry block for a chain's final version (a single-return plant read
//! a consumed token, `token-order`), and its multi-return join carried no
//! token results. Now each `ret` block's final version is the last
//! definition of the chain's type up its dominator tree, passed to the join
//! beside the return values; the module verifies after every splice.
use wolf_wir::midend::{OptStats, Options, Thresholds, run_named_pass};
use wolf_wir::{parse_module, print_module, verify_module};

/// Inline every call the inliner accepts, verifying after each pass.
fn inline_all(src: &str, th: Thresholds) -> (String, OptStats) {
    let mut m = parse_module(src).expect("fixture parses");
    verify_module(&m).expect("fixture verifies before");
    let opts = Options {
        verify_each: true,
        thresholds: th,
        ..Options::default()
    };
    let mut stats = OptStats::default();
    for f in m.funcs.keys().collect::<Vec<_>>() {
        run_named_pass(&mut m, f, "inline", &opts, &mut stats).expect("token finals stay valid");
    }
    verify_module(&m).expect("fixture verifies after");
    (print_module(&m), stats)
}

/// A two-path leaf with one `mut` parameter, written on both paths, and a
/// caller that reads the parameter after the call.
fn two_path(multi_return: bool) -> String {
    let left = if multi_return {
        "ret %4"
    } else {
        "jmp b3(%4, %5)"
    };
    let right = if multi_return {
        "ret %7"
    } else {
        "jmp b3(%7, %8)"
    };
    let join = if multi_return {
        ""
    } else {
        "b3(%9: i64, %10: mem.r0):\n  ret %9\n"
    };
    format!(
        "fn @leaf(mut ptr, bool, mem.r0) -> i64 {{
b0(%0: ptr, %1: bool, %2: mem.r0):
  br %1, b1(%2), b2(%2)
b1(%3: mem.r0):
  %4 = iconst.i64 11
  %5 = store.i64 %4, %0, %3
  {left}
b2(%6: mem.r0):
  %7 = iconst.i64 22
  %8 = store.i64 %7, %0, %6
  {right}
{join}}}
fn @caller(mut ptr, bool, mem.r1) -> i64 {{
b0(%0: ptr, %1: bool, %2: mem.r1):
  %3, %4 = call @leaf(%0, %1, %2)
  %5 = load.i64 %0, %4
  ret %5
}}"
    )
}

fn assert_inlined(out: &str, stats: &OptStats, callee: &str) {
    assert_eq!(stats.inlined_calls, 1, "{stats}\n{out}");
    assert!(
        !out.contains(&format!("call @{callee}")),
        "the call is gone:\n{out}"
    );
}

#[test]
fn single_return_token_cfg_inlines_with_its_finals() {
    let (out, stats) = inline_all(&two_path(false), Thresholds::default());
    assert_inlined(&out, &stats, "leaf");
}

#[test]
fn multi_return_token_cfg_inlines_with_its_finals() {
    let (out, stats) = inline_all(&two_path(true), Thresholds::default());
    assert_inlined(&out, &stats, "leaf");
}

/// The same leaf padded past the cap stays a call. A leaf that calls
/// itself follows the inliner's own rule for recursion, unchanged: it may
/// inline one level into an outside caller and never into itself, so its
/// body keeps its own call.
#[test]
fn a_token_cfg_over_the_cap_stays_out_of_line_and_recursion_keeps_its_rule() {
    let mut pad = String::new();
    let mut prev = "%4".to_string();
    for i in 0..40 {
        let v = format!("%{}", 100 + i);
        pad.push_str(&format!("  {v} = iadd.chk {prev}, %4\n"));
        prev = v;
    }
    let over = format!(
        "fn @leaf(mut ptr, bool, mem.r0) -> i64 {{
b0(%0: ptr, %1: bool, %2: mem.r0):
  br %1, b1(%2), b2(%2)
b1(%3: mem.r0):
  %4 = iconst.i64 11
{pad}  %5 = store.i64 {prev}, %0, %3
  ret {prev}
b2(%6: mem.r0):
  %7 = iconst.i64 22
  %8 = store.i64 %7, %0, %6
  ret %7
}}
fn @caller(mut ptr, bool, mem.r1) -> i64 {{
b0(%0: ptr, %1: bool, %2: mem.r1):
  %3, %4 = call @leaf(%0, %1, %2)
  %5 = load.i64 %0, %4
  ret %5
}}"
    );
    let (out, stats) = inline_all(&over, Thresholds::default());
    assert_eq!(stats.inlined_calls, 0, "{stats}\n{out}");
    assert!(
        out.contains("call @leaf"),
        "over the cap stays a call:\n{out}"
    );

    let recursive = "decl @down(mut ptr, i64, mem.r0) -> i64
fn @down(mut ptr, i64, mem.r0) -> i64 {
b0(%0: ptr, %1: i64, %2: mem.r0):
  %3 = iconst.i64 0
  %4 = icmp.sle %1, %3
  br %4, b1(%2), b2(%2)
b1(%5: mem.r0):
  ret %3
b2(%6: mem.r0):
  %7 = store.i64 %1, %0, %6
  %8 = iconst.i64 1
  %9 = isub.chk %1, %8
  %10, %11 = call @down(%0, %9, %7)
  ret %10
}
fn @caller(mut ptr, mem.r1) -> i64 {
b0(%0: ptr, %1: mem.r1):
  %2 = iconst.i64 3
  %3, %4 = call @down(%0, %2, %1)
  %5 = load.i64 %0, %4
  ret %5
}";
    let (out, stats) = inline_all(recursive, Thresholds::default());
    assert!(stats.inlined_calls <= 1, "{stats}\n{out}");
    let down = out
        .split("fn @")
        .find(|f| f.starts_with("down("))
        .expect("@down is still defined");
    assert!(
        down.contains("call @down"),
        "@down keeps its own call:\n{out}"
    );
}

/// Two chains (two `mut` parameters in two regions) and an early return
/// that writes only the first: both chains reach the caller in order,
/// and the caller reads each after the call.
#[test]
fn two_chains_and_an_early_return_keep_their_order() {
    let src = "fn @pair(mut ptr, mem.r0, mut ptr, mem.r1, bool) -> i64 {
b0(%0: ptr, %1: mem.r0, %2: ptr, %3: mem.r1, %4: bool):
  %5 = iconst.i64 1
  %6 = store.i64 %5, %0, %1
  br %4, b1(%6), b2(%6, %3)
b1(%7: mem.r0):
  ret %5
b2(%8: mem.r0, %9: mem.r1):
  %10 = iconst.i64 2
  %11 = store.i64 %10, %2, %9
  %12 = store.i64 %10, %0, %8
  ret %10
}
fn @caller(mut ptr, mem.r2, mut ptr, mem.r3, bool) -> i64 {
b0(%0: ptr, %1: mem.r2, %2: ptr, %3: mem.r3, %4: bool):
  %5, %6, %7 = call @pair(%0, %1, %2, %3, %4)
  %8 = load.i64 %0, %6
  %9 = load.i64 %2, %7
  %10 = iadd.chk %8, %9
  %11 = iadd.chk %10, %5
  ret %11
}";
    let (out, stats) = inline_all(src, Thresholds::default());
    assert_inlined(&out, &stats, "pair");
}

/// One arm consumes the chain (a store through the `mut` place) and both
/// arms meet at a `ret` with no parameter for the chain: WIR adds one only
/// when something after the join consumes the token. Two versions reach
/// the `ret`, so the inlined copy needs a join parameter, and the caller's
/// read after the call must take it, not the version before the arm.
#[test]
fn a_chain_consumed_on_one_arm_joins_before_the_caller_reads_it() {
    let src = "fn @maybe(mut ptr, bool, mem.r0) -> i64 {
b0(%0: ptr, %1: bool, %2: mem.r0):
  %3 = iconst.i64 1
  br %1, b1(%2), b2
b1(%4: mem.r0):
  %5 = iconst.i64 7
  %6 = store.i64 %5, %0, %4
  jmp b3
b2:
  jmp b3
b3:
  ret %3
}
fn @caller(mut ptr, bool, mem.r1) -> i64 {
b0(%0: ptr, %1: bool, %2: mem.r1):
  %3, %4 = call @maybe(%0, %1, %2)
  %5 = load.i64 %0, %4
  %6 = iadd.chk %3, %5
  ret %6
}";
    let (out, stats) = inline_all(src, Thresholds::default());
    assert_inlined(&out, &stats, "maybe");
}

/// A small token callee whose body loops stays a call: the splice rebuilds
/// chain versions in one pass, which needs an acyclic body.
#[test]
fn a_small_token_callee_with_a_loop_stays_out_of_line() {
    let src = "fn @spin(mut ptr, i64, mem.r0) {
b0(%0: ptr, %1: i64, %2: mem.r0):
  %3 = iconst.i64 0
  jmp b1(%3, %2)
b1(%4: i64, %5: mem.r0):
  %6 = icmp.slt %4, %1
  br %6, b2, b3
b2:
  %7 = store.i64 %4, %0, %5
  %8 = iconst.i64 1
  %9 = iadd.chk %4, %8
  jmp b1(%9, %7)
b3:
  ret
}
fn @caller(mut ptr, mem.r1) -> i64 {
b0(%0: ptr, %1: mem.r1):
  %2 = iconst.i64 3
  %3 = call @spin(%0, %2, %1)
  %4 = load.i64 %0, %3
  ret %4
}";
    let (out, stats) = inline_all(src, Thresholds::default());
    assert_eq!(stats.inlined_calls, 0, "{stats}\n{out}");
    assert!(out.contains("call @spin"), "a loop stays a call:\n{out}");
}
