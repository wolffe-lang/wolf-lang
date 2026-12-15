//! wolf-lang#1415: the whole-program analyses cost work in proportion to
//! the program, never functions × program, and run once per module state.
//!
//! Counted work, not time: `OptStats::ipr` over generated modules at
//! doubling sizes. Inlining is off, so the call graph the analyses see is
//! the one written here.

use wolf_wir::midend::cluster::Cluster;
use wolf_wir::midend::summary::Homes;
use wolf_wir::midend::{OptStats, Options, Thresholds, optimize_whole_program, owner, unowned};
use wolf_wir::parse_module;

fn no_inlining() -> Options {
    Options {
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

fn optimize(src: &str) -> OptStats {
    let mut m = parse_module(src).expect("generated module parses");
    let wp = optimize_whole_program(&mut m, &Homes::single(), &no_inlining())
        .expect("generated module optimizes");
    wp.stats.opt
}

/// `n` functions, each a loop of `%n` trips around a call to `@leaf`,
/// written callee first, and a `@main` that calls each once: `n + 2`
/// functions and `2n` call sites.
fn flat(n: usize) -> String {
    let mut s = "fn @leaf(i64) -> i64 {\n\
                 b0(%0: i64):\n  \
                 %1 = iconst.i64 7\n  \
                 %2 = iadd.chk %0, %1\n  \
                 ret %2\n\
                 }\n\n"
        .to_string();
    for k in 0..n {
        s += &format!(
            "fn @f{k:05}(i64) -> i64 {{\n\
             b0(%n: i64):\n  \
             %z = iconst.i64 0\n  \
             jmp b1(%z, %z)\n\
             b1(%i: i64, %acc: i64):\n  \
             %c = icmp.slt %i, %n\n  \
             br %c, b2, b3\n\
             b2:\n  \
             %r = call @leaf(%i)\n  \
             %a = iadd.chk %acc, %r\n  \
             %one = iconst.i64 1\n  \
             %i2 = iadd.chk %i, %one\n  \
             jmp b1(%i2, %a)\n\
             b3:\n  \
             %k = iconst.i64 {k}\n  \
             %o = iadd.chk %acc, %k\n  \
             ret %o\n\
             }}\n\n"
        );
    }
    s += "fn @main() -> i64 {\nb0:\n  %x = iconst.i64 3\n";
    let mut out = "%x".to_string();
    for k in 0..n {
        s += &format!("  %t{k} = call @f{k:05}(%x)\n  %u{k} = iadd.chk {out}, %t{k}\n");
        out = format!("%u{k}");
    }
    s + &format!("  ret {out}\n}}\n")
}

/// The range analysis runs once at step 2.5, where the summary and the
/// minter read the same module, and once each for the summaries of steps
/// 3 and 6, which read changed bodies.
#[test]
fn interproc_runs_once_per_module_state() {
    let stats = optimize(&flat(16));
    assert_eq!(
        stats.ipr.runs, 3,
        "one analysis per module state the phase reads: {stats}"
    );
}

/// A callee is found by name without comparing it against every
/// function in the program.
#[test]
fn callee_lookups_grow_with_the_program_not_its_square() {
    let small = optimize(&flat(64));
    let large = optimize(&flat(128));
    assert!(small.ipr.runs > 0, "the analysis runs: {small}");
    assert!(
        large.ipr.name_compares * 4 <= small.ipr.name_compares * 9,
        "doubling the program at most doubles the names compared (64 fns: {}, 128 fns: {})",
        small.ipr.name_compares,
        large.ipr.name_compares
    );
    assert!(
        large.ipr.name_compares <= 8 * 128,
        "names compared stay within a constant times the program ({})",
        large.ipr.name_compares
    );
}

/// The self-recursion repair and the grants visit the call sites of the
/// function they meet, not every call site in the program for every
/// function.
#[test]
fn argument_meets_visit_each_call_site_a_bounded_number_of_times() {
    let small = optimize(&flat(64));
    let large = optimize(&flat(128));
    assert!(
        large.ipr.site_visits * 4 <= small.ipr.site_visits * 9,
        "doubling the program at most doubles the call-site visits (64 fns: {}, 128 fns: {})",
        small.ipr.site_visits,
        large.ipr.site_visits
    );
    assert!(
        large.ipr.site_visits <= 8 * 128,
        "each of the 256 call sites is visited a bounded number of times per analysis ({} visits \
         in {} analyses)",
        large.ipr.site_visits,
        large.ipr.runs
    );
}

/// The driver's functions without a cluster, from one set of members,
/// are the ones the per-function search over every cluster found.
#[test]
fn unowned_finds_what_the_owner_search_found() {
    let m = parse_module(&flat(12)).expect("generated module parses");
    let cluster = |name: &str, members: &[&str]| Cluster {
        name: name.to_string(),
        members: members.iter().map(|s| s.to_string()).collect(),
        imports: Vec::new(),
        size: 0,
        key: String::new(),
    };
    let check = |clusters: &[Cluster]| {
        let searched: Vec<_> = m
            .funcs
            .iter()
            .filter(|(_, f)| owner(clusters, &f.name).is_none())
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            unowned(&m, clusters),
            searched,
            "{} cluster(s)",
            clusters.len()
        );
    };
    check(&[]);
    check(&[cluster("c00", &["f00000", "f00003", "main"])]);
    check(&[
        cluster("c00", &["leaf", "f00001"]),
        cluster("c01", &["f00002", "f00011", "not_in_the_module"]),
    ]);
}
