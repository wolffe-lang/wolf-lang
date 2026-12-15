//! wolf-lang#1413: the write sets licm and hdrprom read cost work in
//! proportion to the program, never functions × program.
//!
//! wolf-lang#1414: the inliner indexes names and counts direct calls
//! once per step, updating only the bodies that change. Its bottom-up
//! traversal collects each body's callees once per walk (#1415).
//!
//! Counted work, not time: `OptStats` over generated modules at doubling
//! sizes. The scaling rows disable inlining to hold the call graph fixed;
//! the last two rows exercise changes to it.

use wolf_wir::midend::summary::Homes;
use wolf_wir::midend::{OptStats, Options, Thresholds, optimize_module, optimize_whole_program};
use wolf_wir::parse_module;

fn no_inlining(verify_each: bool) -> Options {
    Options {
        verify_each,
        thresholds: Thresholds {
            inline_always: 0,
            inline_max: 0,
            inline_single_use: 0,
            inline_token_blocks_max: 0,
            inline_depth_bonus: 0,
            inline_const_arg_bonus: 0,
            ..Thresholds::default()
        },
        ..Options::default()
    }
}

fn optimize(src: &str, verify_each: bool) -> OptStats {
    let mut m = parse_module(&with_forward_decls(src)).expect("generated module parses");
    let wp = optimize_whole_program(&mut m, &Homes::single(), &no_inlining(verify_each))
        .expect("generated module optimizes");
    wp.stats.opt
}

/// The WIR parser takes a call only to a name declared or defined above
/// it, and the rows need callers written before their callees: the
/// caller-first chain, the loop-free chain, a call cycle, a self call.
/// So every defined function is declared first, as `tests/token_inline.rs`
/// declares `@down` for its self call. A `decl` adds no function: the
/// definitions keep the order they are written in, which is what
/// `definition_order_does_not_change_write_set_work` compares.
fn with_forward_decls(src: &str) -> String {
    let mut out = String::new();
    for line in src.lines() {
        if let Some(head) = line.strip_prefix("fn ").and_then(|h| h.strip_suffix(" {")) {
            out += &format!("decl {head}\n");
        }
    }
    out + "\n" + src
}

/// `@leaf`: a small body the loops call.
fn leaf() -> String {
    "fn @leaf(i64) -> i64 {\n\
     b0(%0: i64):\n  \
     %1 = iconst.i64 7\n  \
     %2 = iadd.chk %0, %1\n  \
     ret %2\n\
     }\n\n"
        .to_string()
}

/// `@name(n)`: a loop of `n` trips whose body calls each of `in_loop`,
/// then a call to each of `after`, then a return. `k` keeps the bodies
/// distinct, so dedup merges none of them.
fn looped(name: &str, k: usize, in_loop: &[&str], after: &[&str]) -> String {
    let mut s = format!(
        "fn @{name}(i64) -> i64 {{\n\
         b0(%n: i64):\n  \
         %z = iconst.i64 0\n  \
         jmp b1(%z, %z)\n\
         b1(%i: i64, %acc: i64):\n  \
         %c = icmp.slt %i, %n\n  \
         br %c, b2, b3\n\
         b2:\n"
    );
    let mut acc = "%acc".to_string();
    for (j, callee) in in_loop.iter().enumerate() {
        s += &format!("  %r{j} = call @{callee}(%i)\n  %a{j} = iadd.chk {acc}, %r{j}\n");
        acc = format!("%a{j}");
    }
    s += &format!(
        "  %one = iconst.i64 1\n  \
         %i2 = iadd.chk %i, %one\n  \
         jmp b1(%i2, {acc})\n\
         b3:\n  \
         %k = iconst.i64 {k}\n  \
         %o = iadd.chk %acc, %k\n"
    );
    let mut out = "%o".to_string();
    for (j, callee) in after.iter().enumerate() {
        s += &format!("  %t{j} = call @{callee}(%n)\n  %u{j} = iadd.chk {out}, %t{j}\n");
        out = format!("%u{j}");
    }
    s += &format!("  ret {out}\n}}\n\n");
    s
}

/// `@name(x)`: no loop, a call to each of `calls`, a return.
fn straight(name: &str, k: usize, calls: &[&str]) -> String {
    let mut s = format!(
        "fn @{name}(i64) -> i64 {{\n\
         b0(%x: i64):\n  \
         %k = iconst.i64 {k}\n  \
         %o = iadd.chk %x, %k\n"
    );
    let mut out = "%o".to_string();
    for (j, callee) in calls.iter().enumerate() {
        s += &format!("  %t{j} = call @{callee}({out})\n  %u{j} = iadd.chk {out}, %t{j}\n");
        out = format!("%u{j}");
    }
    s += &format!("  ret {out}\n}}\n\n");
    s
}

/// `@main`: calls each of `roots` once, so every function stays live.
fn main_calling(roots: &[String]) -> String {
    let mut s = "fn @main() -> i64 {\nb0:\n  %x = iconst.i64 3\n".to_string();
    let mut out = "%x".to_string();
    for (j, r) in roots.iter().enumerate() {
        s += &format!("  %t{j} = call @{r}(%x)\n  %u{j} = iadd.chk {out}, %t{j}\n");
        out = format!("%u{j}");
    }
    s += &format!("  ret {out}\n}}\n");
    s
}

/// `n` functions, each a loop around a call to `@leaf`.
fn flat(n: usize) -> String {
    let names: Vec<String> = (0..n).map(|k| format!("f{k:05}")).collect();
    let mut s = leaf();
    for (k, name) in names.iter().enumerate() {
        s += &looped(name, k, &["leaf"], &[]);
    }
    s + &main_calling(&names)
}

/// `n` functions without a loop, each calling `@leaf` and the next one.
fn loop_free(n: usize) -> String {
    let names: Vec<String> = (0..n).map(|k| format!("s{k:05}")).collect();
    let mut s = leaf();
    for k in 0..n {
        let mut calls = vec!["leaf"];
        if k + 1 < n {
            calls.push(names[k + 1].as_str());
        }
        s += &straight(&names[k], k, &calls);
    }
    s + &main_calling(&names[..1])
}

/// A chain of `n` functions, each a loop that calls `@leaf` and the next
/// link. `caller_first` writes each link before the one it calls (the
/// order in which the whole-module sweep resolves one link per pass);
/// otherwise the callee comes first. The two are the same functions.
fn chain(n: usize, caller_first: bool) -> String {
    let names: Vec<String> = (0..n).map(|k| format!("c{k:05}")).collect();
    let mut bodies: Vec<String> = (0..n)
        .map(|k| {
            let mut calls = vec!["leaf"];
            if k + 1 < n {
                calls.push(names[k + 1].as_str());
            }
            looped(&names[k], k, &calls, &[])
        })
        .collect();
    if !caller_first {
        bodies.reverse();
    }
    leaf() + &bodies.concat() + &main_calling(&names[..1])
}

#[test]
fn write_set_work_grows_with_the_program_not_its_square() {
    let small = optimize(&flat(64), false);
    let large = optimize(&flat(128), false);
    assert!(
        small.ws_requests > 0,
        "the rows reach licm and hdrprom: {small}"
    );
    assert!(
        large.ws_bodies * 4 <= small.ws_bodies * 9,
        "doubling the program at most doubles the write-set work (64 fns: {} bodies, \
         128 fns: {} bodies)",
        small.ws_bodies,
        large.ws_bodies
    );
    assert!(
        large.ws_bodies <= 2 * 130,
        "each function's write set is computed about once per step, not once per request \
         ({} bodies for {} requests)",
        large.ws_bodies,
        large.ws_requests
    );
}

#[test]
fn a_module_without_loops_asks_for_no_write_sets() {
    let stats = optimize(&loop_free(64), false);
    assert!(stats.ws_requests > 0, "licm and hdrprom still run: {stats}");
    assert_eq!(
        stats.ws_bodies, 0,
        "no loop reads a write set, so none is computed ({} bodies for {} requests)",
        stats.ws_bodies, stats.ws_requests
    );
}

#[test]
fn definition_order_does_not_change_write_set_work() {
    let caller_first = optimize(&chain(64, true), false);
    let callee_first = optimize(&chain(64, false), false);
    let (a, b) = (caller_first.ws_bodies, callee_first.ws_bodies);
    assert!(
        a.abs_diff(b) * 20 <= a.max(b),
        "the same 64-link chain costs the same written either way \
         (caller-first {a} bodies, callee-first {b} bodies)"
    );
    assert!(
        a <= 4 * 66,
        "a chain's write sets are computed about once per link per step ({a} bodies)"
    );
}

/// The answers themselves: with `verify_each`, every answer licm and
/// hdrprom receive is checked against the whole-module sweep. Shapes the
/// cache must get right: chains in both orders, a call cycle inside a
/// loop, a self call inside a loop, an external callee.
#[test]
fn cached_write_sets_answer_what_the_sweep_answers() {
    let cycle = leaf()
        + &looped("ping", 1, &["leaf", "pong"], &[])
        + &looped("pong", 2, &["ping"], &[])
        + &looped("self_loop", 3, &["self_loop", "leaf"], &[])
        + &looped("outer", 4, &["ping", "leaf"], &["pong"])
        + &main_calling(&["outer".to_string(), "self_loop".to_string()]);
    let external = "decl @ext(i64) -> i64\n\n".to_string()
        + &leaf()
        + &looped("uses_ext", 1, &["ext", "leaf"], &[])
        + &main_calling(&["uses_ext".to_string()]);
    for (what, src) in [
        ("chain, caller-first", chain(24, true)),
        ("chain, callee-first", chain(24, false)),
        ("flat", flat(24)),
        ("loop-free", loop_free(24)),
        ("call cycle", cycle),
        ("external callee", external),
    ] {
        let stats = optimize(&src, true);
        assert!(
            stats.ws_requests > 0,
            "{what}: licm and hdrprom ran: {stats}"
        );
    }
}

#[test]
fn inline_order_walks_each_body_once() {
    // main has n distinct callees. Rebuilding its list for every DFS
    // edge used to scan this growing body n + 1 times in a single walk.
    let runs = [32, 64, 128].map(|n| {
        let mut m = parse_module(&flat(n)).unwrap();
        let stats = optimize_module(&mut m, &no_inlining(false)).unwrap();
        let walked = stats.census[0].order_insts;
        println!(
            "inline order: flat {n}: N={} walked={walked}",
            stats.insts_before
        );
        (stats.insts_before, walked)
    });
    for (size, walked) in runs {
        assert_eq!(walked, size, "one visit per layout instruction");
    }
    for pair in runs.windows(2) {
        assert!(pair[1].1 * 4 <= pair[0].1 * 9, "doubling: {pair:?}");
    }
}

#[test]
fn inline_census_visits_each_name_once_per_step() {
    let stats = optimize(&flat(64), false);
    assert_eq!(stats.census.len(), 3);
    assert_eq!(stats.census[0].names, stats.funcs, "{stats}");
    for step in &stats.census {
        assert!(step.names <= stats.funcs, "{stats}");
    }
}

#[test]
fn inline_census_work_is_linear() {
    let runs = [32, 64, 128].map(|n| {
        let stats = optimize(&flat(n), false);
        println!(
            "inline census: flat {n}: N={} {:?}",
            stats.insts_before, stats.census
        );
        stats
    });
    for stats in &runs {
        assert_eq!(stats.census.len(), 3);
        assert!(stats.census[0].insts >= stats.insts_before, "{stats}");
        for step in &stats.census {
            // One initial scan, then at most twelve pass commits per
            // body. These rows have no inlining or growing bodies.
            assert!(step.insts <= 13 * stats.insts_before, "{stats}");
        }
    }
    for pair in runs.windows(2) {
        for (a, b) in pair[0].census.iter().zip(&pair[1].census) {
            assert!(b.insts * 4 <= a.insts * 9, "doubling: {a:?} -> {b:?}");
        }
    }
}

#[test]
fn inline_census_grants_single_use_after_simplify_drops_a_call() {
    // Both arms call leaf. Simplification deletes one, so the three
    // instructions in leaf fit the single-use budget, and only that one.
    let src = leaf()
        + "fn @choose(i64) -> i64 {\n\
           b0(%x: i64):\n  \
           %c = bconst true\n  \
           br %c, b1, b2\n\
           b1:\n  \
           %a = call @leaf(%x)\n  \
           ret %a\n\
           b2:\n  \
           %b = call @leaf(%x)\n  \
           ret %b\n\
           }\n";
    for verify_each in [false, true] {
        let mut opts = no_inlining(verify_each);
        opts.thresholds.inline_single_use = 3;
        let stats = optimize_module(&mut parse_module(&src).unwrap(), &opts).unwrap();
        assert_eq!(stats.inlined_calls, 1, "{stats}");
    }
}

#[test]
fn inline_census_includes_calls_copied_from_a_callee() {
    // Only the two-instruction wrapper fits. After its splice, leaf
    // has two sites, wrap has none. The next visit checks both counts
    // against a fresh walk, before dead-function elimination runs.
    let src = leaf()
        + "fn @wrap(i64) -> i64 {\n\
           b0(%x: i64):\n  \
           %r = call @leaf(%x)\n  \
           ret %r\n\
           }\n\n"
        + &straight("caller", 3, &["wrap"])
        + &main_calling(&["caller".to_string()]);
    let mut opts = no_inlining(true);
    opts.thresholds.inline_always = 2;
    let stats = optimize_module(&mut parse_module(&src).unwrap(), &opts).unwrap();
    assert_eq!(stats.inlined_calls, 1, "{stats}");
}
