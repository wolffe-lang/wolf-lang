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

use wolf_wir::midend::{OptStats, Options, run_named_pass};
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
    let mut m = parse_module(&sequential(loops)).expect("generated function parses");
    let fid = m.funcs.keys().next().expect("one function");
    let mut stats = OptStats::default();
    run_named_pass(&mut m, fid, "rangeopt", &Options::default(), &mut stats)
        .expect("rangeopt runs and verifies");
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
