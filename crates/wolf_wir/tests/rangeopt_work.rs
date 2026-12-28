//! wolf-lang#983: rangeopt's loop versioning costs work in proportion to
//! the loops it tries times the function, never times the function's
//! dominator depth as well.
//!
//! Counted work, not time: `OptStats`' rangeopt counters over one
//! function of `L` sequential loops (the optimizer spec's row S4) at
//! doubling `L`. Each loop is a versioning candidate, and each candidate
//! seeds a range environment over the whole function for every what-if
//! it tries, so the declared budget is quadratic in `L`: at most 4.5
//! times the work per doubling.

use wolf_wir::midend::{OptStats, Options, Thresholds, run_named_pass};
use wolf_wir::parse_module;

/// One function of `loops` sequential reduction loops, all bounded by its
/// parameter: `acc += i` for `i` in `0..n`, the accumulator carried from
/// each loop into the next. No range bounds the accumulator, so each
/// loop's accumulator check wants a guard on `n`: every loop is a
/// versioning candidate.
fn sequential(loops: usize) -> String {
    let mut s = "fn @many(i64) -> i64 {\n\
                 b0(%n: i64):\n  \
                 %z = iconst.i64 0\n  \
                 jmp b1(%z, %z)\n"
        .to_string();
    for k in 0..loops {
        let (h, body, exit) = (3 * k + 1, 3 * k + 2, 3 * k + 3);
        s += &format!(
            "b{h}(%i{k}: i64, %a{k}: i64):\n  \
             %c{k} = icmp.slt %i{k}, %n\n  \
             br %c{k}, b{body}, b{exit}\n\
             b{body}:\n  \
             %one{k} = iconst.i64 1\n  \
             %ni{k} = iadd.chk %i{k}, %one{k}\n  \
             %na{k} = iadd.chk %a{k}, %i{k}\n  \
             jmp b{h}(%ni{k}, %na{k})\n\
             b{exit}:\n"
        );
        if k + 1 < loops {
            s += &format!("  %z{k} = iconst.i64 0\n  jmp b{}(%z{k}, %a{k})\n", h + 3);
        } else {
            s += &format!("  ret %a{k}\n");
        }
    }
    s + "}\n"
}

fn rangeopt(loops: usize) -> OptStats {
    rangeopt_with(loops, &Options::default())
}

fn rangeopt_with(loops: usize, opts: &Options) -> OptStats {
    let mut m = parse_module(&sequential(loops)).expect("generated function parses");
    let fid = m.funcs.keys().next().expect("one function");
    let mut stats = OptStats::default();
    run_named_pass(&mut m, fid, "rangeopt", opts, &mut stats).expect("rangeopt runs and verifies");
    stats
}

/// Row S4: 8 → 16 → 32 loops in one function. Every counter grows at
/// most 4.5 times per doubling, the pass's declared quadratic bound.
#[test]
fn versioning_work_grows_at_most_quadratically_with_the_loops() {
    let sizes = [8, 16, 32];
    let stats: Vec<OptStats> = sizes.iter().map(|&l| rangeopt(l)).collect();
    for (s, l) in stats.iter().zip(sizes) {
        assert!(
            s.loops_versioned > 0 && s.range_seeds > l,
            "{l} loops: the row versions, one what-if or more per candidate: {s}"
        );
    }
    for (i, pair) in stats.windows(2).enumerate() {
        let (small, large) = (&pair[0], &pair[1]);
        for (what, a, b) in [
            ("seedings", small.range_seeds, large.range_seeds),
            (
                "branches seeded",
                small.range_branches,
                large.range_branches,
            ),
            (
                "chain steps",
                small.range_chain_steps,
                large.range_chain_steps,
            ),
            (
                "relation steps",
                small.range_rel_steps,
                large.range_rel_steps,
            ),
            ("edge steps", small.range_edge_steps, large.range_edge_steps),
        ] {
            assert!(
                b * 2 <= a * 9,
                "{what}: {} -> {} loops at most 4.5 times the work ({a} -> {b})",
                sizes[i],
                sizes[i + 1]
            );
        }
    }
}

/// Row S4 above the candidate cap: the same functions at 16 → 32 → 64
/// loops with `version_max_candidates` at 4. The cap is the row's own
/// setting; the default is set above anything the T1 suite, the corpus
/// and yew reach, where it never fires. Past the cap a function gets a
/// bounded number of what-ifs, so versioning's work is linear in the
/// function: seedings, branches seeded, π-chain steps and edge steps at
/// most 2.25 times per doubling. The elimination round's relation steps
/// stay quadratic, held to 4.5: `decide_rel_affine` reads every relation
/// on the chain. The oracle is off, so the row measures the memo itself.
#[test]
fn versioning_work_is_linear_above_the_candidate_cap() {
    const CAP: u32 = 4;
    let opts = Options {
        verify_each: false,
        thresholds: Thresholds {
            version_max_candidates: CAP,
            ..Thresholds::default()
        },
        ..Options::default()
    };
    let sizes = [16, 32, 64];
    let stats: Vec<OptStats> = sizes.iter().map(|&l| rangeopt_with(l, &opts)).collect();
    for (i, pair) in stats.windows(2).enumerate() {
        let (small, large) = (&pair[0], &pair[1]);
        for (what, a, b, num, den) in [
            ("seedings", small.range_seeds, large.range_seeds, 9, 4),
            (
                "branches seeded",
                small.range_branches,
                large.range_branches,
                9,
                4,
            ),
            (
                "chain steps",
                small.range_chain_steps,
                large.range_chain_steps,
                9,
                4,
            ),
            (
                "edge steps",
                small.range_edge_steps,
                large.range_edge_steps,
                9,
                4,
            ),
            (
                "relation steps",
                small.range_rel_steps,
                large.range_rel_steps,
                9,
                2,
            ),
        ] {
            assert!(
                b * den <= a * num,
                "{what}: {} -> {} loops at most {num}/{den} times the work ({a} -> {b})",
                sizes[i],
                sizes[i + 1]
            );
        }
    }
    for (s, l) in stats.iter().zip(sizes) {
        assert!(
            s.range_cap_hits > 0 && s.loops_versioned <= CAP as usize,
            "{l} loops: the cap fires and bounds the versioning: {s}"
        );
    }
}

/// Above the candidate cap, `decide_rel_affine` must index relations by
/// affine base rather than walking the whole dominator chain per undecided
/// branch, keeping `range_rel_steps` linear in the function size.
#[test]
fn relation_steps_grow_linearly_above_the_candidate_cap() {
    const CAP: u32 = 4;
    let opts = Options {
        verify_each: false,
        thresholds: Thresholds {
            version_max_candidates: CAP,
            ..Thresholds::default()
        },
        ..Options::default()
    };
    let sizes = [16, 32, 64];
    let stats: Vec<OptStats> = sizes.iter().map(|&l| rangeopt_with(l, &opts)).collect();
    for (i, pair) in stats.windows(2).enumerate() {
        let (a, b) = (pair[0].range_rel_steps, pair[1].range_rel_steps);
        assert!(
            b * 4 <= a.max(1) * 9,
            "relation steps: {} -> {} loops must grow linearly, not quadratically ({a} -> {b})",
            sizes[i],
            sizes[i + 1]
        );
    }
}

/// One unversionable loop (its checked op depends on an unrelated opaque
/// parameter, not the loop limit) followed by `tail_branches` conditional
/// branches that cannot reach the loop.
fn unversionable_loop_with_tail_branches(tail_branches: usize) -> String {
    let mut s = "fn @tail(i64, i64) -> i64 {\n\
                 b0(%n: i64, %y: i64):\n  \
                 %z = iconst.i64 0\n  \
                 %one = iconst.i64 1\n  \
                 jmp b1(%z, %y)\n\
                 b1(%i: i64, %acc: i64):\n  \
                 %c = icmp.slt %i, %n\n  \
                 br %c, b2, b3\n\
                 b2:\n  \
                 %ni = iadd.chk %i, %one\n  \
                 %na = iadd.chk %acc, %y\n  \
                 jmp b1(%ni, %na)\n\
                 b3:\n"
        .to_string();
    let mut cur_val = "%acc".to_string();
    for k in 0..tail_branches {
        let tb = 4 + 3 * k;
        let eb = 5 + 3 * k;
        let jb = 6 + 3 * k;
        s += &format!(
            "  %k{k} = iconst.i64 {k}\n  \
             %p{k} = icmp.slt {cur_val}, %k{k}\n  \
             br %p{k}, b{tb}, b{eb}\n\
             b{tb}:\n  \
             %t{k} = iadd.wrap {cur_val}, %one\n  \
             jmp b{jb}(%t{k})\n\
             b{eb}:\n  \
             jmp b{jb}({cur_val})\n\
             b{jb}(%m{k}: i64):\n"
        );
        cur_val = format!("%m{k}");
    }
    s + &format!("  ret {cur_val}\n}}\n")
}

/// What-if seedings during loop versioning must not re-seed branches that
/// cannot reach the candidate loop.
#[test]
fn what_if_seedings_skip_unreachable_tail_branches() {
    let n = 64;
    let mut m = parse_module(&unversionable_loop_with_tail_branches(n)).expect("parses");
    let fid = m.funcs.keys().next().expect("one func");
    let mut stats = OptStats::default();
    run_named_pass(&mut m, fid, "rangeopt", &Options::default(), &mut stats)
        .expect("rangeopt runs");
    assert!(
        stats.range_branches <= 4 * n,
        "what-ifs must not re-seed {n} unreachable tail branches ({} branches seeded across {} seedings)",
        stats.range_branches,
        stats.range_seeds
    );
}

/// Finding innermost loops before the candidate cap must not scan every
/// other loop header for every loop (`N*(N-1)` checks on sibling loops).
#[test]
fn innermost_header_checks_grow_linearly_with_sibling_loops() {
    const CAP: u32 = 4;
    let opts = Options {
        verify_each: false,
        thresholds: Thresholds {
            version_max_candidates: CAP,
            ..Thresholds::default()
        },
        ..Options::default()
    };
    let sizes = [32, 64, 128];
    let stats: Vec<OptStats> = sizes.iter().map(|&l| rangeopt_with(l, &opts)).collect();
    for (i, pair) in stats.windows(2).enumerate() {
        let (a, b) = (pair[0].range_header_checks, pair[1].range_header_checks);
        assert!(
            a > 0 && b * 4 <= a * 9,
            "innermost header checks: {} -> {} sibling loops must grow linearly ({a} -> {b})",
            sizes[i],
            sizes[i + 1]
        );
    }
}

/// Deep straight-line chain of `n` blocks where block `k` checks an entry
/// parameter `%v{k}` that has no π refinement anywhere in the function.
fn unrefined_dominator_chain(n: usize) -> String {
    let params = vec!["i64"; n].join(", ");
    let mut s = format!("fn @chain({params}) -> i64 {{\nb0(");
    for k in 0..n {
        if k > 0 {
            s += ", ";
        }
        s += &format!("%v{k}: i64");
    }
    s += "):\n  %one = iconst.i64 1\n  %r0 = iadd.chk %v0, %one\n";
    if n == 1 {
        s += "  ret %r0\n}\n";
        return s;
    }
    s += "  jmp b1\n";
    for k in 1..n {
        let prev = k - 1;
        s += &format!(
            "b{k}:\n  \
             %s{k} = iadd.chk %v{k}, %one\n  \
             %r{k} = iadd.wrap %r{prev}, %s{k}\n"
        );
        if k + 1 < n {
            s += &format!("  jmp b{}\n", k + 1);
        } else {
            s += &format!("  ret %r{k}\n}}\n");
        }
    }
    s
}

/// Querying π refinements for values that never received any π entry must not
/// walk the dominator chain quadratically across a deep CFG.
#[test]
fn chain_pi_without_refinements_grows_linearly() {
    let run = |n: usize| -> usize {
        let mut m = parse_module(&unrefined_dominator_chain(n)).expect("parses");
        let fid = m.funcs.keys().next().expect("one func");
        let mut stats = OptStats::default();
        run_named_pass(&mut m, fid, "rangeopt", &Options::default(), &mut stats)
            .expect("rangeopt runs");
        stats.range_chain_steps
    };
    let small = run(32);
    let large = run(64);
    assert!(
        large <= small.max(1) * 9 / 4,
        "doubling unrefined dominator chain must not quadruple chain_pi steps (32: {small}, 64: {large})"
    );
}
