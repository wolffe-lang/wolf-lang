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

/// A call chain `c0 -> c1 -> ... -> c_{n-1}` plus `@main -> c0`:
/// `n + 1` functions, `n` call edges, no cycles.
fn call_chain(n: usize) -> String {
    let mut s = String::new();
    for k in (0..n).rev() {
        if k + 1 == n {
            s += &format!(
                "fn @c{k:05}(i64) -> i64 {{\n\
                 b0(%x: i64):\n  \
                 %k = iconst.i64 {k}\n  \
                 %r = iadd.chk %x, %k\n  \
                 ret %r\n\
                 }}\n\n"
            );
        } else {
            let next = k + 1;
            s += &format!(
                "fn @c{k:05}(i64) -> i64 {{\n\
                 b0(%x: i64):\n  \
                 %k = iconst.i64 {k}\n  \
                 %a = iadd.chk %x, %k\n  \
                 %r = call @c{next:05}(%a)\n  \
                 ret %r\n\
                 }}\n\n"
            );
        }
    }
    s + "fn @main() -> i64 {\n\
         b0:\n  \
         %z = iconst.i64 1\n  \
         %r = call @c00000(%z)\n  \
         ret %r\n\
         }\n"
}

/// Module summarization's recursion detection scales linearly with
/// functions + call edges, never quadratically over a call chain.
#[test]
fn summary_recursion_grows_linearly_not_quadratically() {
    let small = optimize(&call_chain(64));
    let large = optimize(&call_chain(128));
    assert!(
        small.summary.recursion_steps > 0,
        "summary recursion ran: {small}"
    );
    assert!(
        large.summary.recursion_steps * 4 <= small.summary.recursion_steps * 9,
        "doubling the call chain at most doubles recursion analysis steps (64 fns: {}, 128 fns: {})",
        small.summary.recursion_steps,
        large.summary.recursion_steps
    );
    assert!(
        large.summary.recursion_steps <= 12 * 128,
        "recursion analysis stays linear in functions + edges ({} steps for 129 fns across 3 summaries)",
        large.summary.recursion_steps
    );
}

/// Summary recursion flags direct self-calls, mutual cycles, and
/// `func.addr` cycles while keeping DAG nodes non-recursive.
#[test]
fn summary_recursion_flags_cycles_and_self_calls_accurately() {
    let src = "decl @self_rec(i64) -> i64\n\
               decl @ping(i64) -> i64\n\
               decl @pong(i64) -> i64\n\
               decl @addr_a() -> ptr\n\
               decl @addr_b() -> ptr\n\
               decl @dag_leaf(i64) -> i64\n\
               decl @dag_mid(i64) -> i64\n\n\
               fn @self_rec(i64) -> i64 {\n\
               b0(%x: i64):\n  \
               %r = call @self_rec(%x)\n  \
               ret %r\n\
               }\n\n\
               fn @ping(i64) -> i64 {\n\
               b0(%x: i64):\n  \
               %r = call @pong(%x)\n  \
               ret %r\n\
               }\n\n\
               fn @pong(i64) -> i64 {\n\
               b0(%x: i64):\n  \
               %r = call @ping(%x)\n  \
               ret %r\n\
               }\n\n\
               fn @addr_a() -> ptr {\n\
               b0:\n  \
               %p = func.addr @addr_b()\n  \
               ret %p\n\
               }\n\n\
               fn @addr_b() -> ptr {\n\
               b0:\n  \
               %p = func.addr @addr_a()\n  \
               ret %p\n\
               }\n\n\
               fn @dag_leaf(i64) -> i64 {\n\
               b0(%x: i64):\n  \
               ret %x\n\
               }\n\n\
               fn @dag_mid(i64) -> i64 {\n\
               b0(%x: i64):\n  \
               %r = call @dag_leaf(%x)\n  \
               %s = call @ping(%r)\n  \
               ret %s\n\
               }\n\n\
               fn @main() -> i64 {\n\
               b0:\n  \
               %z = iconst.i64 0\n  \
               %a = call @self_rec(%z)\n  \
               %b = call @dag_mid(%a)\n  \
               %p = call @addr_a()\n  \
               ret %b\n\
               }\n";
    let m = parse_module(src).expect("parses");
    let s = wolf_wir::midend::summary::summarize(&m, &Homes::single());
    for (name, expect) in [
        ("self_rec", true),
        ("ping", true),
        ("pong", true),
        ("addr_a", true),
        ("addr_b", true),
        ("dag_leaf", false),
        ("dag_mid", false),
        ("main", false),
    ] {
        assert_eq!(
            s.get(name).expect("summarized").flags.recursive,
            expect,
            "recursive flag for `{name}`"
        );
    }
}

/// Cross-cluster inlining (step 5) must not re-walk the entire module's
/// instructions for `bottom_up_order` once per cluster.
#[test]
fn cluster_step_bottom_up_order_scales_linearly_across_clusters() {
    let run = |n: usize| {
        let mut m = parse_module(&flat(n)).expect("generated module parses");
        let mut opts = no_inlining();
        opts.thresholds.cluster_target_size = 1;
        opts.thresholds.cluster_max = n;
        let wp = optimize_whole_program(&mut m, &Homes::single(), &opts)
            .expect("generated module optimizes");
        assert!(
            wp.stats.clusters >= n / 2,
            "expected many clusters, got {}",
            wp.stats.clusters
        );
        wp.stats.opt
    };
    let small = run(32);
    let large = run(64);
    assert_eq!(small.census.len(), 3);
    assert_eq!(large.census.len(), 3);
    let s_walk = small.census[2].order_insts;
    let l_walk = large.census[2].order_insts;
    assert!(
        l_walk <= large.insts_before,
        "step 5 bottom-up order walked {l_walk} insts (> {} module insts)",
        large.insts_before
    );
    assert!(
        l_walk * 4 <= s_walk.max(1) * 9,
        "doubling functions and clusters must not quadruple step 5 DFS walks ({s_walk} -> {l_walk})"
    );
}

/// One large block with `n` stack-slot stores and calls passing those
/// slots to a module callee: tests `interproc`'s per-block slot lookup.
fn many_slot_calls(n: usize) -> String {
    let mut s = "fn @sink(ptr) -> i64 {\n\
                 b0(%p: ptr):\n  \
                 %z = iconst.i64 1\n  \
                 ret %z\n\
                 }\n\n\
                 fn @main() -> i64 {\n\
                 b0:\n  \
                 %sz = iconst.i64 8\n  \
                 %p: ptr, %m0: mem.r0 = stack.alloc %sz\n  \
                 %acc0 = iconst.i64 0\n"
        .to_string();
    for k in 0..n {
        let next = k + 1;
        s += &format!(
            "  %v{k} = iconst.i64 {k}\n  \
             %m{next}: mem.r0 = store.i64 %v{k}, %p, %m{k}\n  \
             %r{k} = call @sink(%p)\n  \
             %acc{next} = iadd.chk %acc{k}, %r{k}\n"
        );
    }
    s + &format!("  ret %acc{n}\n}}\n")
}

/// Stack-slot store attribution in `interproc::scan` must scale linearly
/// with block length, never scanning the block from its start per call
/// or load.
#[test]
fn interproc_slot_lookups_grow_linearly_not_quadratically() {
    let small = optimize(&many_slot_calls(64));
    let large = optimize(&many_slot_calls(128));
    assert!(
        large.ipr.slot_scans * 4 <= small.ipr.slot_scans.max(1) * 9,
        "doubling block length must not quadruple interproc slot scans (64: {}, 128: {})",
        small.ipr.slot_scans,
        large.ipr.slot_scans
    );
    assert!(
        large.ipr.slot_scans <= 64 * 128,
        "interproc slot lookups stay linear in block size ({})",
        large.ipr.slot_scans
    );
}
