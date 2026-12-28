//! wolf-lang#1413: the write sets licm and hdrprom read cost work in
//! proportion to the program, never functions × program.
//!
//! Counted work, not time: `OptStats`' write-set counters over generated
//! modules at doubling sizes. Inlining is off in every row, so the call
//! graph the passes see is the one written here.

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
    let runs = [32, 64, 128].map(|n| {
        let mut m = parse_module(&flat(n)).unwrap();
        let stats = optimize_module(&mut m, &no_inlining(false)).unwrap();
        (stats.insts_before, stats.census[0].order_insts)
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
    let runs = [32, 64, 128].map(|n| optimize(&flat(n), false));
    for stats in &runs {
        assert_eq!(stats.census.len(), 3);
        assert!(stats.census[0].insts >= stats.insts_before, "{stats}");
        for step in &stats.census {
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

/// A function with `n` distinct local `stack.alloc` regions, each written
/// and read once.
fn many_stack_regions(n: usize) -> String {
    let mut s = "fn @slots(i64) -> i64 {\nb0(%x: i64):\n  %sz = iconst.i64 8\n".to_string();
    let mut acc = "%x".to_string();
    for k in 0..n {
        s += &format!(
            "  %p{k}: ptr, %m{k}a: mem.r{k} = stack.alloc %sz\n  \
             %m{k}b: mem.r{k} = store.i64 %x, %p{k}, %m{k}a\n  \
             %v{k} = load.i64 %p{k}, %m{k}b\n  \
             %acc{k} = iadd.wrap {acc}, %v{k}\n"
        );
        acc = format!("%acc{k}");
    }
    s + &format!("  ret {acc}\n}}\n")
}

/// `memopt::exhaustive_regions` must analyze all local regions in a linear
/// pass over the function, never rescanning the whole function per region.
#[test]
fn memopt_region_escape_grows_linearly_with_regions() {
    let run = |n: usize| {
        let mut m = parse_module(&many_stack_regions(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "memopt", &no_inlining(false), &mut stats)
            .expect("memopt runs");
        stats.region_escape_insts
    };
    let small = run(64);
    let large = run(128);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling local regions must not quadruple memopt escape scans (64: {small}, 128: {large})"
    );
}

/// A loop whose body has `n` loop-variant instructions.
fn large_loop_body(n: usize) -> String {
    let mut s = "fn @bigloop(i64) -> i64 {\n\
                 b0(%n: i64):\n  \
                 %z = iconst.i64 0\n  \
                 %one = iconst.i64 1\n  \
                 jmp b1(%z, %z)\n\
                 b1(%i: i64, %acc: i64):\n  \
                 %c = icmp.slt %i, %n\n  \
                 br %c, b2, b3\n\
                 b2:\n"
        .to_string();
    let mut cur = "%acc".to_string();
    for k in 0..n {
        s += &format!("  %t{k} = iadd.wrap {cur}, %i\n");
        cur = format!("%t{k}");
    }
    s + &format!(
        "  %ni = iadd.wrap %i, %one\n  \
         jmp b1(%ni, {cur})\n\
         b3:\n  \
         ret %acc\n\
         }}\n"
    )
}

/// `licm`'s `defined_in_loop` checks must be O(1) per operand, never scanning
/// every instruction in the loop per operand.
#[test]
fn licm_defined_in_loop_grows_linearly_with_body_size() {
    let run = |n: usize| {
        let mut m = parse_module(&large_loop_body(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "licm", &no_inlining(false), &mut stats)
            .expect("licm runs");
        stats.licm_def_scans
    };
    let small = run(64);
    let large = run(128);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling loop body must not quadruple licm defined_in_loop scans (64: {small}, 128: {large})"
    );
}

/// A callee that calls an external function is locally `WriteSet::Unknown`
/// and must not force evaluation of its transitive module call graph.
#[test]
fn write_set_short_circuits_locally_unknown_callees() {
    let chain_src = |n: usize| {
        let names: Vec<String> = (0..n).map(|k| format!("sub{k:04}")).collect();
        let mut s = "decl @ext(i64) -> i64\n\n".to_string() + &leaf();
        for k in 0..n {
            let mut calls = vec!["leaf"];
            if k + 1 < n {
                calls.push(names[k + 1].as_str());
            }
            s += &straight(&names[k], k, &calls);
        }
        // `@hub` calls `@ext` (locally Unknown) and `@sub0000` (deep chain).
        s += &straight("hub", 999, &["ext", "sub0000"]);
        // `@main` calls `@hub` inside a loop.
        s += &looped("driver", 1, &["hub"], &[]);
        s + &main_calling(&["driver".to_string()])
    };
    let small = optimize(&chain_src(32), false);
    let large = optimize(&chain_src(64), false);
    assert!(
        large.ws_bodies <= 10,
        "a locally-Unknown callee must not walk its transitive callees ({} bodies for 64-deep chain)",
        large.ws_bodies
    );
    assert_eq!(
        small.ws_bodies, large.ws_bodies,
        "locally-Unknown write-set work must be independent of skipped subtree depth ({} vs {})",
        small.ws_bodies, large.ws_bodies
    );
}

/// A single block with a dead chain of `n` pure instructions whose results
/// are never returned, plus `n` range facts on live and dead values.
fn dead_chain_with_facts(n: usize) -> String {
    let mut s = "fn @deadchain(i64) -> i64 {\n".to_string();
    for k in 0..n {
        s += &format!("  fact range %d{k} 0..=100 : op\n");
    }
    s += "b0(%x: i64):\n  %one = iconst.i64 1\n";
    let mut prev = "%x".to_string();
    for k in 0..n {
        // Distinct addends prevent GVN merging so every instruction reaches DCE.
        s += &format!("  %c{k} = iconst.i64 {}\n", k + 2);
        s += &format!("  %d{k} = iadd.wrap {prev}, %c{k}\n");
        prev = format!("%d{k}");
    }
    s + "  ret %x\n}\n"
}

/// `simplify::dce` must eliminate dead dependency chains in linear time,
/// never rescanning the block per link of the chain.
#[test]
fn simplify_dce_grows_linearly_on_dead_chains() {
    let run = |n: usize| {
        let mut m = parse_module(&dead_chain_with_facts(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "simplify", &no_inlining(false), &mut stats)
            .expect("simplify runs");
        assert!(
            stats.dce_removed >= 2 * n,
            "expected dead chain removed: {stats}"
        );
        stats.dce_inst_visits
    };
    let small = run(64);
    let large = run(128);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling dead chain must not quadruple dce instruction visits (64: {small}, 128: {large})"
    );
}

/// Retiring value facts during `simplify` must index facts by subject value,
/// never scanning the whole fact table per retired value.
#[test]
fn simplify_fact_retire_grows_linearly_with_facts() {
    let run = |n: usize| {
        let mut m = parse_module(&dead_chain_with_facts(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "simplify", &no_inlining(false), &mut stats)
            .expect("simplify runs");
        stats.fact_retire_scans
    };
    let small = run(64);
    let large = run(128);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling facts and retired values must not quadruple fact scans (64: {small}, 128: {large})"
    );
}

/// Already-simplified functions that undergo no intervening pass edits
/// must not be re-simplified redundantly inside `optimize_one` or again
/// across the whole-program cluster round.
#[test]
fn whole_program_skips_redundant_simplify_on_converged_bodies() {
    let n_funcs = 16usize;
    let n_facts = 8usize;
    let mut src = String::new();
    for k in 0..n_funcs {
        src += &format!("export fn @f{k}(i64) -> i64 {{\n");
        for j in 0..n_facts {
            src += &format!("  fact range %p{j} 0..=100 : excl.mut\n");
        }
        src += "b0(%x: i64):\n";
        let mut prev = "%x".to_string();
        for j in 0..n_facts {
            src += &format!("  %c{j} = iconst.i64 {}\n", j + 1);
            src += &format!("  %p{j} = iadd.wrap {prev}, %c{j}\n");
            prev = format!("%p{j}");
        }
        src += &format!("  ret {prev}\n}}\n");
    }
    let mut m = parse_module(&src).expect("parses");
    let wp = optimize_whole_program(&mut m, &Homes::single(), &no_inlining(false))
        .expect("whole program succeeds");
    // Each function is already at simplify fixpoint on its first visit:
    // simplify should run at most once per function, not 6x (3x step 1 + 3x step 5).
    let expected_max = n_funcs * n_facts;
    assert!(
        wp.stats.opt.fact_retire_scans <= expected_max,
        "converged functions must not re-run simplify redundantly (scans={}, max={expected_max})",
        wp.stats.opt.fact_retire_scans
    );
}

/// One function containing `n` sequential sibling 2-block loops with distinct
/// step constants so `loopcse` cannot merge them.
fn sequential_sibling_loops(n: usize) -> String {
    let mut s = "fn @siblings(i64) -> i64 {\nb0(%n: i64):\n  %z = iconst.i64 0\n".to_string();
    s += "  jmp b1\n";
    let mut acc = "%z".to_string();
    for k in 0..n {
        let ph = 3 * k + 1;
        let hdr = 3 * k + 2;
        let body = 3 * k + 3;
        let next = 3 * (k + 1) + 1;
        s += &format!(
            "b{ph}:\n  jmp b{hdr}(%z, {acc})\n\
             b{hdr}(%i{k}: i64, %a{k}: i64):\n  \
             %c{k} = icmp.slt %i{k}, %n\n  \
             br %c{k}, b{body}, b{next}\n\
             b{body}:\n  \
             %step{k} = iconst.i64 {}\n  \
             %a2_{k} = iadd.wrap %a{k}, %step{k}\n  \
             %one{k} = iconst.i64 1\n  \
             %i2_{k} = iadd.wrap %i{k}, %one{k}\n  \
             jmp b{hdr}(%i2_{k}, %a2_{k})\n",
            k + 1
        );
        acc = format!("%a{k}");
    }
    let exit = 3 * n + 1;
    s + &format!("b{exit}:\n  ret {acc}\n}}\n")
}

/// Two sequential identical 2-block loops, each with `n` pure body
/// instructions using an invariant value defined in `b0`.
fn two_large_identical_loops(n: usize) -> String {
    let mut s = "fn @two_loops(i64) -> i64 {\nb0(%n: i64):\n  %z = iconst.i64 0\n  %k = iconst.i64 1\n  jmp b1\n".to_string();
    for (idx, (ph, hdr, body, next)) in [(1, 2, 3, 4), (4, 5, 6, 7)].iter().enumerate() {
        s += &format!(
            "b{ph}:\n  jmp b{hdr}(%z, %z)\n\
             b{hdr}(%i{idx}: i64, %a{idx}: i64):\n  \
             %c{idx} = icmp.slt %i{idx}, %n\n  \
             br %c{idx}, b{body}, b{next}\n\
             b{body}:\n"
        );
        let mut cur = format!("%a{idx}");
        for j in 0..n {
            s += &format!("  %t{idx}_{j} = iadd.wrap {cur}, %k\n");
            cur = format!("%t{idx}_{j}");
        }
        s += &format!(
            "  %i2_{idx} = iadd.wrap %i{idx}, %k\n  \
             jmp b{hdr}(%i2_{idx}, {cur})\n"
        );
    }
    s + "b7:\n  %res = iadd.wrap %a0, %a1\n  ret %res\n}\n"
}

#[test]
fn licm_sibling_loops_block_visits_grow_linearly() {
    let run = |n: usize| {
        let mut m = parse_module(&sequential_sibling_loops(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "licm", &no_inlining(false), &mut stats)
            .expect("licm runs");
        stats.licm_block_visits
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling sibling loops must not quadruple licm block visits (32: {small}, 64: {large})"
    );
}

#[test]
fn hdrprom_sibling_loops_block_visits_grow_linearly() {
    let run = |n: usize| {
        let mut m = parse_module(&sequential_sibling_loops(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "hdrprom", &no_inlining(false), &mut stats)
            .expect("hdrprom runs");
        stats.hdrprom_block_visits
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling sibling loops must not quadruple hdrprom block visits (32: {small}, 64: {large})"
    );
}

#[test]
fn loopcse_sibling_loops_and_body_match_grow_linearly() {
    let run_sib = |n: usize| {
        let mut m = parse_module(&sequential_sibling_loops(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "loopcse", &no_inlining(false), &mut stats)
            .expect("loopcse runs");
        stats.loopcse_steps
    };
    let small_sib = run_sib(32);
    let large_sib = run_sib(64);
    assert!(
        large_sib * 4 <= small_sib.max(1) * 9,
        "doubling distinct sibling loops must not quadruple loopcse steps (32: {small_sib}, 64: {large_sib})"
    );

    let run_two = |n: usize| {
        let mut m = parse_module(&two_large_identical_loops(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "loopcse", &no_inlining(false), &mut stats)
            .expect("loopcse runs");
        assert_eq!(stats.loops_cse, 1, "expected identical loops merged");
        stats.loopcse_steps
    };
    let small_two = run_two(64);
    let large_two = run_two(128);
    assert!(
        large_two * 4 <= small_two.max(1) * 9,
        "doubling body size of two loops must not quadruple loopcse steps (64: {small_two}, 128: {large_two})"
    );
}

/// One function containing `n` sequential small local regions, each with one
/// 16-byte allocation, a store, a load, and a `region.free`.
fn sequential_promotable_regions(n: usize) -> String {
    let mut s = "fn @regions(i64) -> i64 {\nb0(%x: i64):\n  %sz = iconst.i64 16\n".to_string();
    let mut acc = "%x".to_string();
    for k in 0..n {
        s += &format!(
            "  %h{k}: ptr, %m0_{k}: mem.r{k} = region.new\n  \
             %p{k}: ptr, %m1_{k}: mem.r{k} = region.alloc %h{k}, %sz, %m0_{k}\n  \
             %m2_{k}: mem.r{k} = store.i64 {acc}, %p{k}, %m1_{k}\n  \
             %v{k} = load.i64 %p{k}, %m2_{k}\n  \
             %m3_{k}: mem.r{k} = region.free %h{k}, %m2_{k}\n"
        );
        acc = format!("%v{k}");
    }
    s + &format!("  ret {acc}\n}}\n")
}

#[test]
fn sink_sequential_regions_grow_linearly() {
    let run = |n: usize| {
        let mut m = parse_module(&sequential_promotable_regions(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "sink", &no_inlining(false), &mut stats)
            .expect("sink runs");
        assert_eq!(
            stats.regions_promoted, n,
            "expected all {n} regions promoted"
        );
        stats.sink_inst_scans
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling sequential regions must not quadruple sink instruction scans (32: {small}, 64: {large})"
    );
}

/// One exhaustive stack slot with `n` distinct loads followed by `n` opaque
/// external calls.
fn exhaustive_loads_then_calls(n: usize) -> String {
    let total = (n * 8).max(8);
    let mut s = format!(
        "decl @ext()\n\
         fn @rle_calls() -> i64 {{\n\
         b0:\n  \
         %sz = iconst.i64 {total}\n  \
         %p: ptr, %m0: mem.r0 = stack.alloc %sz\n"
    );
    let mut acc = "%sz".to_string();
    for k in 0..n {
        s += &format!(
            "  %off{k} = iconst.i64 {k}\n  \
             %q{k} = ptr.off %p, %off{k}, 8\n  \
             %v{k} = load.i64 %q{k}, %m0\n  \
             %a{k} = iadd.wrap {acc}, %v{k}\n"
        );
        acc = format!("%a{k}");
    }
    for _ in 0..n {
        s += "  call @ext()\n";
    }
    s + &format!("  ret {acc}\n}}\n")
}

#[test]
fn memopt_rle_calls_over_exhaustive_regions_grow_linearly() {
    let run = |n: usize| -> usize {
        let mut m = parse_module(&exhaustive_loads_then_calls(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "memopt", &no_inlining(false), &mut stats)
            .expect("memopt runs");
        stats.memopt_avail_scans
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling exhaustive loads + calls must not quadruple memopt avail scans (32: {small}, 64: {large})"
    );
}

#[test]
fn run_managed_fact_invalidations_grow_linearly() {
    let run = |n: usize| -> usize {
        let mut m = parse_module(&dead_chain_with_facts(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "simplify", &no_inlining(false), &mut stats)
            .expect("simplify runs");
        stats.custody_scans
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling invalidated facts must not quadruple run_managed custody scans (32: {small}, 64: {large})"
    );
}

/// One function with `n` separate coalescable pairs of `region.alloc`
/// separated by opaque calls (schedule barriers).
fn many_coalescable_runs(n: usize) -> String {
    let mut s = "decl @ext()\n\
                 fn @coal(i64) -> i64 {\n\
                 b0(%x: i64):\n  \
                 %sz = iconst.i64 8\n  \
                 %h: ptr, %m0: mem.r0 = region.new\n"
        .to_string();
    let mut cur_tok = "%m0".to_string();
    let mut acc = "%x".to_string();
    for k in 0..n {
        s += &format!(
            "  %pa{k}: ptr, %ma{k}: mem.r0 = region.alloc %h, %sz, {cur_tok}\n  \
             %pb{k}: ptr, %mb{k}: mem.r0 = region.alloc %h, %sz, %ma{k}\n  \
             %va{k} = load.i64 %pa{k}, %mb{k}\n  \
             %vb{k} = load.i64 %pb{k}, %mb{k}\n  \
             %s1_{k} = iadd.wrap %va{k}, %vb{k}\n  \
             %s2_{k} = iadd.wrap {acc}, %s1_{k}\n  \
             call @ext()\n"
        );
        cur_tok = format!("%mb{k}");
        acc = format!("%s2_{k}");
    }
    s += &format!("  %mend: mem.r0 = region.free %h, {cur_tok}\n  ret {acc}\n}}\n");
    s
}

#[test]
fn coalesce_many_runs_grow_linearly() {
    let run = |n: usize| -> usize {
        let mut m = parse_module(&many_coalescable_runs(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        wolf_wir::midend::run_named_pass(&mut m, fid, "coalesce", &no_inlining(false), &mut stats)
            .expect("coalesce runs");
        assert_eq!(
            stats.allocs_coalesced, n,
            "expected all {n} pairs coalesced"
        );
        stats.coalesce_inst_scans
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large * 4 <= small.max(1) * 9,
        "doubling coalescable runs must not quadruple coalesce scans (32: {small}, 64: {large})"
    );
}
