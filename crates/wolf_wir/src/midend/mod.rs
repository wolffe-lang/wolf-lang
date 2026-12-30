//! The WIR mid-end (`c055bf8`, c09): the optimizer that makes the facts pay
//! before LLVM ever sees the module — inlining (bottom-up, callee-
//! simplify-first), rule-table GVN + folding + DCE, region-aware
//! memory optimization, e-SSA/π-node value-range analysis with
//! checked-arithmetic elimination and loop-level check versioning,
//! region-bounded allocation sinking (stack promotion), bump-
//! allocation coalescing, and LICM. LLVM receives small, already-
//! optimized, fact-annotated IR (D1/D3); rustc's firehose posture is
//! the anti-goal, stated as budgets in the sprint contract.
//!
//! # The pass manager (target 1, superseding the first stub)
//!
//! Every pass runs under [`optimize_module`]'s manager:
//! - **In-place mutation, batch repair** (the egg discipline): passes
//!   mutate freely and may orphan instructions, values, and whole
//!   blocks; the pass boundary rebuilds the function via
//!   [`compact`](compact::compact) — reachable-RPO layout, dense
//!   renumbering, canonical block order. No incremental CFG/dominator
//!   maintenance exists anywhere in this module.
//! - **Fact custody (D2)**: the manager snapshots the fact table
//!   around every pass. A fact changed or dropped while its subject
//!   survives requires an explicit [`PassCtx`] invalidation from the
//!   pass; a fact whose operands died with removed code is dropped by
//!   compaction and audited as value-deleted. A `ValueDeleted` claim
//!   whose subject survived is rejected as a lie. This supersedes the
//!   arena-containment check of the first `run_pass` stub (arenas are
//!   append-only, so containment never fired); "the value no longer
//!   exists" now means "nothing in the reachable layout defines it".
//! - **Verify-between-passes**: with [`Options::verify_each`] (debug
//!   compilers, CI, `WOLF_VERIFY_EACH_PASS=1`) every pass boundary
//!   re-verifies the whole function; the pipeline always verifies the
//!   module once at the end regardless.
//!
//! # Conc conservatism (`8f49989` seam)
//!
//! Concurrency lowers to `func.addr` + calls into `__wolf_rt_*` task
//! seams, and every runtime call is a potential schedule point
//! (spec/07). The passes are conservative by construction: calls are
//! opaque (nothing sinks, forwards, or coalesces across a call on the
//! same region chain; regions whose handles or pointers reach ANY call
//! never promote), and `func.addr` is a pure link-time constant that
//! no pass touches beyond GVN dedup. A spawn edge is a call — the
//! barrier falls out of the token discipline plus the escape checks.

use crate::entity::EntityRef;
pub(crate) mod analysis;
pub mod cluster;
mod coalesce;
mod compact;
pub mod dedup;
pub mod external;
mod hdrprom;
mod inline;
pub mod instrument;
pub mod interproc;
mod licm;
mod loopcse;
mod memopt;
mod rangeopt;
mod simplify;
mod sink;
pub mod summary;
mod wp;

use crate::facts::FactData;
use crate::ir::{FuncId, Function, Module, SigData, SigId};
use crate::types::TypeInterner;
use crate::verify::{ErrClass, Invalidation, PassCtx, VerifyError, verify_function, verify_module};

pub use rangeopt::HOT_LOOP_NOTE;
pub use wp::{
    WholeProgram, WpStats, branch_weights, member_ids, optimize_whole_program, owner, unowned,
};

/// The ONE tunable table (target 2 + amendment 4): every heuristic
/// threshold the mid-end consults, in one place, adjusted by `8e6216b`'s
/// iteration loop with benchmark evidence — never scattered constants.
/// Budgets are ITERATION COUNTS, not wall clock (D4: reproducible).
#[derive(Clone, Debug)]
pub struct Thresholds {
    /// Callees at or under this WIR-instruction count always inline.
    pub inline_always: u32,
    /// Hard callee-size cap after bonuses.
    pub inline_max: u32,
    /// Size cap for a callee with exactly one call site in the module.
    pub inline_single_use: u32,
    /// Size cap for a callee that takes effect tokens (every `mut`
    /// parameter carries one) and has more than one block
    /// (wolf-lang#978): its chains' final versions are rebuilt at every
    /// `ret` by the splice. A single-block token callee is not held to it.
    pub inline_token_blocks_max: u32,
    /// Budget bonus per loop-depth level of the call site.
    pub inline_depth_bonus: u32,
    /// Budget bonus per constant or `read`-mode argument.
    pub inline_const_arg_bonus: u32,
    /// Fixed iteration budget for the simplify fixpoint loop.
    pub simplify_iters: u32,
    /// Whole-region stack-promotion cap, bytes (amendment 1).
    pub sink_max_bytes: u64,
    /// Coalesced-allocation cap, bytes (amendment 2).
    pub coalesce_max_bytes: u64,
    /// Loop-versioning: max instructions in a candidate loop.
    pub version_max_insts: u32,
    /// Loop-versioning: minimum remaining checks to pay for a guard.
    pub version_min_checks: u32,
    /// Loop-versioning: the most candidate loops one function versions
    /// in one round (spec A.6.1's cap on candidates per function,
    /// wolf-lang#983). Candidates past it keep their checks and count in
    /// `OptStats::range_cap_hits`. The default, 64, is 3.5 times the most
    /// any function offered when it was set: 18 in yew, 10 in the
    /// synthetic loops program, 4 in the corpus, 2 in the T1 kernels.
    pub version_max_candidates: u32,
    /// Header promotion (`d27b5c9`): minimum in-loop header-cell accesses
    /// before the loop is worth carrying promoted values for.
    pub hdrprom_min_ops: u32,
    /// Whole-program: target summed WIR size per codegen
    /// cluster — the cluster COUNT falls out of it, so this and
    /// `cluster_max` are the whole partition's only inputs besides the
    /// graph itself (D4: no core count, no wall clock).
    pub cluster_target_size: u32,
    /// Whole-program: hard cap on the cluster count.
    pub cluster_max: usize,
    /// Whole-program: largest callee eligible for cross-cluster
    /// import, in WIR instructions.
    pub import_max: u32,
    /// Whole-program: total imported WIR instructions per cluster.
    pub import_budget: u32,
    /// Whole-program: the largest call-graph cycle, in summed WIR
    /// instructions, that stays in one cluster past `cluster_target_size`,
    /// together with the small callees only one unit's inliner can reach
    /// (wolf-lang#1238). A larger cycle is cut by affinity as before.
    pub cluster_cycle_max: u32,
    /// Whole-program: placement slack, in percent of the ideal cluster
    /// load. A group goes to the first cluster in its own order whose load
    /// stays within this slack, so one group's change moves no other
    /// group (wolf-lang#1238).
    pub cluster_slack_pct: u32,
    // ---- PGO (`9f7bdfe`) -----------------------------------------------
    //
    // Three knobs, all in the ONE table with everything else, and all
    // **neutral by default**. That is an evidence-led setting, not
    // timidity, and the evidence is worth stating where the numbers
    // are:
    //
    // A profile record is keyed by the POST-mid-end content hash of
    // the body (D8/s43, locked). So any knob here that changes a body
    // destroys that body's own record: the body the profile described
    // no longer exists, and the block counts that would have become
    // LLVM branch weights go with it. Measured on the T1 suite at `9f7bdfe`:
    // with `inline_hot_bonus = 64`, `word_count`'s hot 155-instruction
    // `count_words` inlined into `main` and BOTH of the program's
    // records went stale, so a profile that matched 2/2 before the
    // pass matched 0/2 after it and the `!prof` channel was silent on
    // exactly the code it was collected for. No kernel showed a
    // reproducible win to pay for that, and two read as losses outside
    // their floors.
    //
    // So at v1 PGO's live channel is the one that does NOT move the
    // bodies — measured branch weights through `c650e73` — and these three
    // ship neutral. They are implemented, tested and tunable, because
    // the fix is a keying or edge-counter change rather than a
    // heuristic one, and the closeout should be able to revisit them
    // without rebuilding the machinery.
    /// The normalized `hot=` rank ([`summary::HOTNESS_SCALE`]) at or
    /// above which a callee counts as HOT. A rank, so it is
    /// workload-independent.
    pub hot_rank: u32,
    /// Extra callee-size budget, in WIR instructions, at a hot callee.
    /// **0 = neutral (default)**: the inliner takes the `c055bf8` decision
    /// verbatim whatever the profile says.
    pub inline_hot_bonus: u32,
    /// Budget REMOVED at a PROVEN-COLD callee (`hot=0`: a record
    /// exists and the body never ran). **0 = neutral (default).** A
    /// callee with no record is unknown, not cold, and this never
    /// applies to it.
    pub inline_cold_penalty: u32,
    /// Cluster-affinity multiplier for an edge whose callee is hot —
    /// the "hot caller/callee pairs weighted into the same cluster"
    /// knob. **1 = neutral (default).**
    pub cluster_hot_boost: u32,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds {
            inline_always: 16,
            inline_max: 64,
            inline_single_use: 96,
            inline_token_blocks_max: 32,
            inline_depth_bonus: 16,
            inline_const_arg_bonus: 8,
            simplify_iters: 4,
            sink_max_bytes: 1024,
            coalesce_max_bytes: 4096,
            version_max_insts: 48,
            version_min_checks: 1,
            version_max_candidates: 64,
            hdrprom_min_ops: 2,
            cluster_target_size: 512,
            cluster_max: 8,
            import_max: 96,
            import_budget: 512,
            cluster_cycle_max: 2048,
            cluster_slack_pct: 10,
            hot_rank: 100,
            inline_hot_bonus: 0,
            inline_cold_penalty: 0,
            cluster_hot_boost: 1,
        }
    }
}

/// Mid-end options.
#[derive(Clone, Debug)]
pub struct Options {
    pub thresholds: Thresholds,
    /// Verify (and fact-audit) after every pass, not just at the end.
    pub verify_each: bool,
    /// The profile to consume, if the build was given one (`9f7bdfe`,
    /// `wolf build --release --profile=<f.wprof>`). **`None` is the
    /// default and the normal case** (D4: PGO is integrated, optional
    /// and NEVER required — a build without a profile is a build, not
    /// a degraded build). A profile that matches nothing produces a
    /// byte-identical result to `None`.
    pub profile: Option<crate::profile::Profile>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            thresholds: Thresholds::default(),
            verify_each: cfg!(debug_assertions)
                || std::env::var("WOLF_VERIFY_EACH_PASS").as_deref() == Ok("1"),
            profile: None,
        }
    }
}

/// Work done by the inliner's name index and call-site census in one
/// pipeline step (wolf-lang#1414). Verification work is not charged.
#[derive(Clone, Copy, Debug, Default)]
pub struct CensusWork {
    /// Function names inserted into the index.
    pub names: usize,
    /// Instructions visited, including scans of replacement bodies.
    pub insts: usize,
    /// Instructions scanned to discover DFS edges across bottom-up
    /// traversals in this step (wolf-lang#1415).
    pub order_insts: usize,
}

/// Per-run counters — the evidence surface (`WOLF_MIDEND_STATS=1`
/// prints them; tests gate on them; `8e6216b` reads them per commit).
#[derive(Clone, Debug, Default)]
pub struct OptStats {
    pub funcs: usize,
    pub insts_before: usize,
    pub insts_after: usize,
    /// Rows in the declarative peephole/GVN rule table (amendment 4).
    pub rule_table_len: usize,
    pub folds: usize,
    pub rule_hits: usize,
    pub gvn_hits: usize,
    pub branch_folds: usize,
    pub trivial_params: usize,
    pub dce_removed: usize,
    pub inlined_calls: usize,
    /// Of those, call sites whose callee lives in ANOTHER source
    /// module (the whole-program win, counted).
    pub cross_module_inlined: usize,
    /// Of those, callees imported across a cluster boundary by the
    /// summary-driven import decision (thin-LTO import semantics).
    pub cross_cluster_inlined: usize,
    pub loads_eliminated: usize,
    pub stores_forwarded: usize,
    pub dead_stores: usize,
    /// Checked ops rewritten to wrap forms (range-proven trap-free).
    pub checks_rewritten: usize,
    /// Overflow checks observed inside natural loops (the X3 metric).
    pub loop_checks_seen: usize,
    /// Of those, statically eliminated (directly or via versioning).
    pub loop_checks_eliminated: usize,
    pub loops_versioned: usize,
    /// Guard-justified noalias facts minted by the overlap plan
    /// (`62da7cf`): a versioned loop whose fast path runs under a runtime
    /// buffer-disjointness check, with the fact confined to it.
    pub noalias_guards: usize,
    /// Container bounds guards observed (`c7b7f02`): a `br` whose false arm
    /// is a bare `trap.bounds` block. Counted wherever they appear,
    /// not only in loops — a check outside a loop is still a check.
    pub bounds_checks_seen: usize,
    /// Of those, proven away (the dominating comparison decided them).
    pub bounds_checks_eliminated: usize,
    /// Whole regions promoted to the frame (amendment 1).
    pub regions_promoted: usize,
    /// `region.alloc`s replaced by frame offsets under promotion.
    pub allocs_promoted: usize,
    /// `region.alloc`s fused into a preceding one (amendment 2).
    pub allocs_coalesced: usize,
    pub loads_hoisted: usize,
    pub invariants_hoisted: usize,
    /// Identical sequential pure loops merged — the second loop's exit
    /// values become the first's (`a3f537f`, loop-region CSE).
    pub loops_cse: usize,
    /// Header regions promoted to loop-carried values (`d27b5c9`): one per
    /// (loop, region) pair whose whole license held.
    pub headers_promoted: usize,
    /// Header cells those promotions carry (fields, not accesses).
    pub header_cells: usize,
    /// In-loop (and landing-pad) header-field loads folded to the
    /// carried value.
    pub header_loads_promoted: usize,
    /// In-loop header-field stores deferred to the escape-point flush.
    pub header_stores_deferred: usize,
    /// Promotions refused: an in-loop access the license cannot place
    /// (variant address, second base, same-role chain, overlap).
    pub header_bail_alias: usize,
    /// Promotions refused: a call with no proof (external without the
    /// chain token, `call.ind`, rc traffic, nonempty write set).
    pub header_bail_call: usize,
    /// Promotions refused: structure (no preheader, token threading,
    /// shared exit target, a token leaking past the loop).
    pub header_bail_shape: usize,
    /// Uncalled, unexported function bodies dropped after inlining.
    pub funcs_removed: usize,
    /// Write-set requests: one per licm or hdrprom run (wolf-lang#1413).
    pub ws_requests: usize,
    /// Function bodies evaluated to answer them — the work the
    /// whole-program write-set computation does, counted rather than
    /// timed so a row can hold it to a bound (wolf-lang#1413).
    pub ws_bodies: usize,
    /// Instructions those evaluations walked.
    pub ws_insts: usize,
    /// The interprocedural analysis's work (wolf-lang#1415).
    pub ipr: interproc::IprWork,
    /// Module summarization's call-graph analysis work.
    pub summary: summary::SummaryWork,
    /// rangeopt's range environments seeded: one per context, so one per
    /// elimination round and one per versioning what-if (wolf-lang#983).
    pub range_seeds: usize,
    /// Conditional branches those seedings refined.
    pub range_branches: usize,
    /// Dominator-chain steps the range queries walked for π refinements.
    pub range_chain_steps: usize,
    /// Steps the relation queries took: blocks walked or read for the
    /// relations that held on the way into a block.
    pub range_rel_steps: usize,
    /// Edges examined finding a block parameter's incoming arguments,
    /// with the dominator steps that sorted them into entry and back
    /// edges.
    pub range_edge_steps: usize,
    /// The most versioning candidates (call-free innermost loops with an
    /// unproven check) one function offered in one round: a MAXIMUM over
    /// the run, not a sum (wolf-lang#983).
    pub range_max_candidates: usize,
    /// Candidate loops not versioned because their function's round had
    /// more candidates than `Thresholds::version_max_candidates`.
    pub range_cap_hits: usize,
    /// Loop header-membership checks performed while finding innermost
    /// loops in `rangeopt::version_loops`.
    pub range_header_checks: usize,
    /// Instructions walked while checking region pointer escape in
    /// `memopt::exhaustive_regions` and `dse_dying_regions`.
    pub region_escape_insts: usize,
    /// Instruction scans performed by `licm::defined_in_loop`.
    pub licm_def_scans: usize,
    /// Block visits performed across loops in `licm`.
    pub licm_block_visits: usize,
    /// Block visits performed while collecting loop blocks in `hdrprom`.
    pub hdrprom_block_visits: usize,
    /// Work steps in `loopcse` (header ordering, pair checks, and body matching).
    pub loopcse_steps: usize,
    /// Instruction visits performed during region analysis and promotion in `sink`.
    pub sink_inst_scans: usize,
    /// Available-entry scans performed during `memopt::rle_and_forward` invalidations.
    pub memopt_avail_scans: usize,
    /// Fact-custody audit scans performed in `run_managed`.
    pub custody_scans: usize,
    /// Instruction and fact scans performed during `coalesce`.
    pub coalesce_inst_scans: usize,
    /// Instruction visits performed by `simplify::dce`.
    pub dce_inst_visits: usize,
    /// Fact entries scanned while retiring value facts in `simplify`.
    pub fact_retire_scans: usize,
    /// Per-step inliner census and call-graph walk work, in pipeline order
    /// (module, interprocedural re-run, cluster). A standalone module or
    /// named inline pass records one step.
    pub census: Vec<CensusWork>,
}

impl OptStats {
    pub(crate) fn inline_work(&mut self) -> &mut CensusWork {
        self.census.last_mut().expect("inline step")
    }
    /// Every counter by its field name: what `--timings=json` reports as
    /// rows of scope `counter`, phase `midend`. A counter added to the
    /// struct is added here.
    pub fn counters(&self) -> Vec<(&'static str, usize)> {
        vec![
            ("funcs", self.funcs),
            ("insts_before", self.insts_before),
            ("insts_after", self.insts_after),
            ("rule_table_len", self.rule_table_len),
            ("folds", self.folds),
            ("rule_hits", self.rule_hits),
            ("gvn_hits", self.gvn_hits),
            ("branch_folds", self.branch_folds),
            ("trivial_params", self.trivial_params),
            ("dce_removed", self.dce_removed),
            ("inlined_calls", self.inlined_calls),
            ("cross_module_inlined", self.cross_module_inlined),
            ("cross_cluster_inlined", self.cross_cluster_inlined),
            ("loads_eliminated", self.loads_eliminated),
            ("stores_forwarded", self.stores_forwarded),
            ("dead_stores", self.dead_stores),
            ("checks_rewritten", self.checks_rewritten),
            ("loop_checks_seen", self.loop_checks_seen),
            ("loop_checks_eliminated", self.loop_checks_eliminated),
            ("loops_versioned", self.loops_versioned),
            ("noalias_guards", self.noalias_guards),
            ("bounds_checks_seen", self.bounds_checks_seen),
            ("bounds_checks_eliminated", self.bounds_checks_eliminated),
            ("regions_promoted", self.regions_promoted),
            ("allocs_promoted", self.allocs_promoted),
            ("allocs_coalesced", self.allocs_coalesced),
            ("loads_hoisted", self.loads_hoisted),
            ("invariants_hoisted", self.invariants_hoisted),
            ("loops_cse", self.loops_cse),
            ("headers_promoted", self.headers_promoted),
            ("header_cells", self.header_cells),
            ("header_loads_promoted", self.header_loads_promoted),
            ("header_stores_deferred", self.header_stores_deferred),
            ("header_bail_alias", self.header_bail_alias),
            ("header_bail_call", self.header_bail_call),
            ("header_bail_shape", self.header_bail_shape),
            ("funcs_removed", self.funcs_removed),
        ]
    }

    /// The X3 elimination rate over hot loops (the ≥80% gate's metric).
    pub fn elimination_rate(&self) -> Option<f64> {
        if self.loop_checks_seen == 0 {
            return None;
        }
        Some(self.loop_checks_eliminated as f64 / self.loop_checks_seen as f64)
    }

    /// The bounds-check elimination rate (`c7b7f02`). Bounds checks STAY:
    /// this measures how many the analysis could discharge, never how
    /// many were deleted for being inconvenient.
    pub fn bounds_elimination_rate(&self) -> Option<f64> {
        if self.bounds_checks_seen == 0 {
            return None;
        }
        Some(self.bounds_checks_eliminated as f64 / self.bounds_checks_seen as f64)
    }
}

impl std::fmt::Display for OptStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "midend: {} func(s), {} -> {} inst(s)",
            self.funcs, self.insts_before, self.insts_after
        )?;
        writeln!(
            f,
            "  simplify: {} fold(s), {} rule hit(s) (table of {}), {} gvn, {} br-fold, {} trivial param(s), {} dce",
            self.folds,
            self.rule_hits,
            self.rule_table_len,
            self.gvn_hits,
            self.branch_folds,
            self.trivial_params,
            self.dce_removed
        )?;
        writeln!(
            f,
            "  inline: {} call site(s) ({} cross-module, {} cross-cluster)",
            self.inlined_calls, self.cross_module_inlined, self.cross_cluster_inlined
        )?;
        for (i, work) in self.census.iter().enumerate() {
            writeln!(
                f,
                "  inline census: step {}: {} name(s) indexed, {} instruction(s) walked; {} for DFS",
                i + 1,
                work.names,
                work.insts,
                work.order_insts
            )?;
        }
        writeln!(
            f,
            "  memopt: {} load(s) eliminated, {} store(s) forwarded, {} dead store(s)",
            self.loads_eliminated, self.stores_forwarded, self.dead_stores
        )?;
        writeln!(
            f,
            "  ranges: {} check(s) -> wrap; hot loops {}/{} eliminated{}, {} loop(s) versioned",
            self.checks_rewritten,
            self.loop_checks_eliminated,
            self.loop_checks_seen,
            match self.elimination_rate() {
                Some(r) => format!(" ({:.1}%)", r * 100.0),
                None => String::new(),
            },
            self.loops_versioned
        )?;
        writeln!(
            f,
            "  bounds: {}/{} guard(s) proven away{}",
            self.bounds_checks_eliminated,
            self.bounds_checks_seen,
            match self.bounds_elimination_rate() {
                Some(r) => format!(" ({:.1}%)", r * 100.0),
                None => String::new(),
            }
        )?;
        writeln!(
            f,
            "  regions: {} promoted ({} alloc(s)), {} alloc(s) coalesced",
            self.regions_promoted, self.allocs_promoted, self.allocs_coalesced
        )?;
        writeln!(
            f,
            "  licm: {} load(s), {} invariant op(s) hoisted, {} loop(s) cse'd; {} dead func(s) dropped",
            self.loads_hoisted, self.invariants_hoisted, self.loops_cse, self.funcs_removed
        )?;
        write!(
            f,
            "  hdrprom: {} header(s) promoted ({} cell(s): {} load(s) folded, {} store(s) deferred); bails {} alias / {} call / {} shape",
            self.headers_promoted,
            self.header_cells,
            self.header_loads_promoted,
            self.header_stores_deferred,
            self.header_bail_alias,
            self.header_bail_call,
            self.header_bail_shape
        )?;
        write!(
            f,
            "\n  interproc: {} run(s), {} name comparison(s), {} call-site visit(s)",
            self.ipr.runs, self.ipr.name_compares, self.ipr.site_visits
        )?;
        write!(
            f,
            "\n  summary: {} recursion step(s)",
            self.summary.recursion_steps
        )?;
        write!(
            f,
            "\n  write sets: {} request(s), {} body evaluation(s), {} instruction(s) walked",
            self.ws_requests, self.ws_bodies, self.ws_insts
        )?;
        write!(
            f,
            "\n  rangeopt work: {} seeding(s), {} branch(es) seeded, {} chain step(s), {} relation step(s), {} edge step(s)",
            self.range_seeds,
            self.range_branches,
            self.range_chain_steps,
            self.range_rel_steps,
            self.range_edge_steps
        )?;
        write!(
            f,
            "\n  rangeopt versioning: at most {} candidate loop(s) in one function, {} over the cap",
            self.range_max_candidates, self.range_cap_hits
        )
    }
}

/// The regions of `f` whose effect token names EVERY writer of their
/// storage — the mid-end's own soundness predicate, published so the
/// BACKENDS can rest on exactly the same theorem the passes do (`0b6c37e`).
///
/// The LLVM tier's call-site `!noalias` fact is the first consumer:
/// a call that does not take an exhaustive region's token provably
/// cannot touch its memory, which is the claim `7935cbd` declined for want
/// of a theorem. Keeping one definition is the point — an emitter that
/// re-derived this would be free to drift from the passes, and an
/// unenforced asymmetry in the fact rig is exactly how `430f5a4`'s miscompile
/// happened.
pub fn exhaustive_regions(m: &Module, f: &crate::ir::Function) -> std::collections::HashSet<u32> {
    let view = ModView {
        types: &m.types,
        sigs: &m.sigs,
    };
    memopt::exhaustive_regions(f, &view)
}

/// Read-only module context passes see beside the function they own.
pub(crate) struct ModView<'a> {
    pub types: &'a TypeInterner,
    pub sigs: &'a crate::entity::PrimaryMap<SigId, SigData>,
}

/// Run one function pass under the manager: snapshot facts, run,
/// audit invalidations, compact, optionally verify, swap. Returns
/// whether the pass changed anything.
pub(crate) fn run_managed<P>(
    m: &mut Module,
    func: FuncId,
    pass_name: &str,
    verify_each: bool,
    pass: P,
) -> Result<bool, VerifyError>
where
    P: FnOnce(&mut Function, &ModView, &mut PassCtx) -> bool,
{
    run_managed_counted(m, func, pass_name, verify_each, pass).map(|(changed, _)| changed)
}

pub(crate) fn run_managed_counted<P>(
    m: &mut Module,
    func: FuncId,
    pass_name: &str,
    verify_each: bool,
    pass: P,
) -> Result<(bool, usize), VerifyError>
where
    P: FnOnce(&mut Function, &ModView, &mut PassCtx) -> bool,
{
    let before: Vec<FactData> = m.funcs[func].facts.values().copied().collect();
    let mut ctx = PassCtx::default();
    let changed = {
        let Module {
            ref types,
            ref sigs,
            ref mut funcs,
            ..
        } = *m;
        let view = ModView { types, sigs };
        pass(&mut funcs[func], &view, &mut ctx)
    };
    if !changed {
        return Ok((false, 0));
    }
    let f = &m.funcs[func];
    let mut custody_scans = 0usize;
    let mut inv_seen = vec![false; before.len()];
    for &(fid, _) in ctx.invalidations() {
        custody_scans += 1;
        if let Some(slot) = inv_seen.get_mut(fid.index()) {
            *slot = true;
        }
    }
    // (1) Pre-compact audit: a pre-existing fact changed or removed by
    // the pass itself needs an explicit invalidation (D2).
    for (idx, old) in before.iter().enumerate() {
        let id = crate::facts::FactId::new(idx as u32);
        let intact = f.facts.get(id).is_some_and(|now| now == old);
        if intact {
            continue;
        }
        custody_scans += 1;
        if !inv_seen[idx] {
            return Err(VerifyError {
                class: ErrClass::DroppedFact,
                func: f.name.clone(),
                msg: format!(
                    "pass `{pass_name}` dropped or changed fact {id} ({}) without a justified \
                     invalidation — facts are semantics, not metadata (D2)",
                    old.kind.keyword()
                ),
                dump: crate::print::print_function(m, f),
            });
        }
    }
    // (2) Compact: batch invariant repair. Facts whose operands died
    // are dropped here — the legitimate value-deleted loss.
    let out = compact::compact(f);
    // (3) Invalidation honesty: `ValueDeleted` claims must be true —
    // the old fact's subject must NOT have survived compaction.
    for &(id, why) in ctx.invalidations() {
        if why != Invalidation::ValueDeleted {
            continue;
        }
        custody_scans += 1;
        let Some(old) = before.get(id.index()) else {
            continue; // invalidating a fact minted by this same pass
        };
        if out.mapped(old.kind.subject()).is_some() {
            return Err(VerifyError {
                class: ErrClass::DroppedFact,
                func: f.name.clone(),
                msg: format!(
                    "pass `{pass_name}` invalidated fact {id} as value-deleted, but its subject \
                     value still exists"
                ),
                dump: crate::print::print_function(m, f),
            });
        }
    }
    if verify_each {
        verify_function(m, &out.func)?;
    }
    m.funcs[func] = out.func;
    Ok((true, custody_scans))
}

/// The mid-end pipeline: bottom-up over the call graph (CGSCC order),
/// each function fully optimized before its callers consider inlining
/// it (amendment 4's callee-simplify-before-inline, by construction).
pub fn optimize_module(m: &mut Module, opts: &Options) -> Result<OptStats, VerifyError> {
    let mut stats = OptStats {
        rule_table_len: crate::peephole_rules::RULES.len(),
        funcs: m.funcs.len(),
        insts_before: count_insts(m),
        ..OptStats::default()
    };
    let th = &opts.thresholds;
    let ve = opts.verify_each;
    let mut ctx = PhaseCtx::start(&mut stats);
    let order = inline::bottom_up_order_counted(m, &mut stats.inline_work().order_insts);
    for fid in order {
        optimize_one(m, fid, ve, th, &mut stats, inline::Scope::all(), &mut ctx)?;
    }
    // Dead-function elimination: after inlining, callee bodies with no
    // remaining reference are ballast the backend would still compile.
    // Roots: exported functions and `@main` (the driver's entry shim
    // imports it after the mid-end). References: `Aux::Callee` edges —
    // both `call` and `func.addr` (task entries stay live). A module
    // with no root at all (a library shape) skips DFE wholesale.
    dead_function_elim(m, &mut stats);
    stats.insts_after = count_insts(m);
    // The pipeline's own gate: whatever the per-pass setting, the
    // optimized module verifies before any backend sees it.
    verify_module(m)?;
    Ok(stats)
}

/// What one step of the pipeline keeps across functions: a step is one
/// run of [`optimize_one`] over a fixed set of functions (no function is
/// added, removed or renamed inside it). [`optimize_one`] reports every
/// pass's possible change to its function through [`PhaseCtx::changed`],
/// so nothing kept here outlives the body it was read from.
#[derive(Default)]
pub(crate) struct PhaseCtx {
    /// licm's and hdrprom's write sets (wolf-lang#1413).
    pub(crate) ws: memopt::WriteSetCache,
    /// Built on the first inline request in a step that permits inlining.
    census: Option<inline::Census>,
}

impl PhaseCtx {
    pub(crate) fn start(stats: &mut OptStats) -> Self {
        stats.census.push(CensusWork::default());
        Self::default()
    }

    fn census(&mut self, m: &Module, stats: &mut OptStats) -> &inline::Census {
        let work = stats.inline_work();
        self.census
            .get_or_insert_with(|| inline::Census::new(m, work))
    }

    pub(crate) fn bottom_up_order(
        &mut self,
        m: &Module,
        verify_each: bool,
        stats: &mut OptStats,
    ) -> Vec<FuncId> {
        let order = self.census(m, stats).bottom_up_order();
        if verify_each {
            let mut ignored = 0usize;
            assert_eq!(
                order,
                inline::bottom_up_order_counted(m, &mut ignored),
                "census bottom_up_order differs from fresh walk"
            );
        }
        order
    }

    /// `fid`'s body changed when `committed` is true: drop cached write
    /// sets that read it and refresh its direct-call census contribution.
    fn changed(&mut self, m: &Module, fid: FuncId, committed: bool, stats: &mut OptStats) {
        if !committed {
            return;
        }
        self.ws.changed(fid);
        if let Some(census) = &mut self.census {
            let work = stats.inline_work();
            census.replace(fid, &m.funcs[fid], work);
        }
    }
}

/// One function's full pass sequence, in the fixed order — the unit
/// both [`optimize_module`] and the whole-program phase drive. The
/// only difference between them is the inliner's [`inline::Scope`].
///
/// Callee-simplify-before-inline holds by construction: the CGSCC
/// order means a function was already simplified in its own visit when
/// a caller reaches here, and the first visit simplifies before
/// anything else looks at it.
fn optimize_one(
    m: &mut Module,
    fid: FuncId,
    ve: bool,
    th: &Thresholds,
    stats: &mut OptStats,
    scope: inline::Scope<'_>,
    ctx: &mut PhaseCtx,
) -> Result<bool, VerifyError> {
    Ok(optimize_one_tracked(m, fid, ve, th, stats, scope, ctx, false)?.0)
}

/// [`optimize_one`], tracking whether every purely intraprocedural pass
/// (`simplify`, `memopt`, `rangeopt`, `sink`, `coalesce`, `loopcse`) has
/// already returned `false` on the exact unmodified body. When
/// `intraproc_clean` is true on entry, redundant re-runs of those passes
/// before any mutation are skipped; the returned pair is
/// `(any_changed, ends_intraproc_clean)`.
#[allow(clippy::too_many_arguments)]
fn optimize_one_tracked(
    m: &mut Module,
    fid: FuncId,
    ve: bool,
    th: &Thresholds,
    stats: &mut OptStats,
    scope: inline::Scope<'_>,
    ctx: &mut PhaseCtx,
    intraproc_clean: bool,
) -> Result<(bool, bool), VerifyError> {
    let mut any_changed = false;
    // True iff `simplify::run` has already returned `false` on the exact
    // current unmodified `m.funcs[fid]`.
    let mut simplified_clean = intraproc_clean;
    // True iff all 6 intraprocedural passes (`simplify`, `memopt`,
    // `rangeopt`, `sink`, `coalesce`, `loopcse`) have already returned
    // `false` on the exact current unmodified `m.funcs[fid]`.
    let mut clean_all_intra = intraproc_clean;
    let progress_function = m.funcs[fid].name.clone();
    let progress_unit = scope
        .homes
        .map(|h| h.home_of(&progress_function))
        .unwrap_or("package")
        .to_string();
    if !simplified_clean {
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/simplify",
            &progress_function,
        );
        let changed = simplify::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
        if changed {
            simplified_clean = false;
            clean_all_intra = false;
        } else {
            simplified_clean = true;
        }
    }
    let _progress =
        wolf_span::progress::span("pass", &progress_unit, "midend/inline", &progress_function);
    let inlined = if scope
        .allow
        .is_some_and(std::collections::BTreeSet::is_empty)
    {
        false
    } else {
        let census = ctx.census(m, stats);
        inline::run_with_census(m, fid, ve, th, stats, scope, census)?
    };
    any_changed |= inlined;
    ctx.changed(m, fid, inlined, stats);
    drop(_progress);
    if inlined {
        simplified_clean = false;
        clean_all_intra = false;
    }
    if !simplified_clean {
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/simplify",
            &progress_function,
        );
        let changed = simplify::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
        if changed {
            simplified_clean = false;
            clean_all_intra = false;
        } else {
            simplified_clean = true;
        }
    }
    let mut mutated_after_s2 = false;
    if !clean_all_intra {
        let _progress =
            wolf_span::progress::span("pass", &progress_unit, "midend/memopt", &progress_function);
        let changed = memopt::run(m, fid, ve, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if changed {
            simplified_clean = false;
        }
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/rangeopt",
            &progress_function,
        );
        let changed = rangeopt::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if changed {
            simplified_clean = false;
        }
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
        let _progress =
            wolf_span::progress::span("pass", &progress_unit, "midend/sink", &progress_function);
        let changed = sink::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if changed {
            simplified_clean = false;
        }
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/coalesce",
            &progress_function,
        );
        let changed = coalesce::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if changed {
            simplified_clean = false;
        }
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
    }
    let _progress =
        wolf_span::progress::span("pass", &progress_unit, "midend/licm", &progress_function);
    let hoisted = licm::run(m, fid, ve, stats, &mut ctx.ws)?;
    any_changed |= hoisted;
    mutated_after_s2 |= hoisted;
    if hoisted {
        simplified_clean = false;
        clean_all_intra = false;
    }
    ctx.changed(m, fid, hoisted, stats);
    drop(_progress);
    if hoisted {
        // A hoisted invariant is exactly what the versioner asks for
        // (`a3f537f`): a bounds guard whose condition licm just moved out
        // of the loop is a versioning candidate rangeopt could not
        // see on its first visit — the guard's value was defined
        // in-loop then. One re-visit, only when licm changed
        // something (D4: the pipeline stays a fixed count of passes
        // per shape, not a wall-clock fixpoint).
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/rangeopt",
            &progress_function,
        );
        let changed = rangeopt::revisit(m, fid, ve, th, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
    }
    // Header promotion after licm: what licm could not hoist (the
    // foreign-token conservatism) is exactly this pass's candidate
    // set, and its preheader loads must not be re-considered by licm
    // in the same visit (`d27b5c9`).
    let _progress =
        wolf_span::progress::span("pass", &progress_unit, "midend/hdrprom", &progress_function);
    let changed = hdrprom::run(m, fid, ve, th, stats, &mut ctx.ws)?;
    any_changed |= changed;
    mutated_after_s2 |= changed;
    if changed {
        simplified_clean = false;
        clean_all_intra = false;
    }
    ctx.changed(m, fid, changed, stats);
    drop(_progress);
    if !clean_all_intra {
        let _progress =
            wolf_span::progress::span("pass", &progress_unit, "midend/loopcse", &progress_function);
        let changed = loopcse::run(m, fid, ve, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if changed {
            simplified_clean = false;
        }
        ctx.changed(m, fid, changed, stats);
        drop(_progress);
    }
    if !simplified_clean {
        let _progress = wolf_span::progress::span(
            "pass",
            &progress_unit,
            "midend/simplify",
            &progress_function,
        );
        let changed = simplify::run(m, fid, ve, th, stats)?;
        any_changed |= changed;
        mutated_after_s2 |= changed;
        if !changed {
            simplified_clean = true;
        }
        drop(_progress);
        ctx.changed(m, fid, changed, stats);
    }
    let ends_clean = clean_all_intra || (!mutated_after_s2 && simplified_clean);
    Ok((any_changed, ends_clean))
}

/// The functions a module's roots reach — its exports and `@main` (the
/// driver's entry shim imports `main`) — over the edges dead-function
/// elimination keeps: every `Aux::Callee` (a `call` or a `func.addr`, so
/// a task entry is reached) and every slot of a vtable a reached
/// function's `data.addr` loads. `None` is a module with no root at all
/// (a library shape), where nothing can be said to be unreached.
///
/// wolf-lang#779 (wolf-lang#778): public so the entry shim decides "the program
/// reaches a call that makes the signal hub (or can park)" by this walk
/// on every tier. Until wolf-lang#779 the dev tier, which runs no mid-end, read
/// every function the module held, so a program that imported
/// `std.signal` and reached no hub call still made the hub before `main`.
pub fn live_functions(m: &Module) -> Option<std::collections::HashSet<FuncId>> {
    use std::collections::{HashMap, HashSet};
    let by_name: HashMap<&str, FuncId> = m
        .funcs
        .iter()
        .map(|(id, f)| (f.name.as_str(), id))
        .collect();
    let mut live: HashSet<FuncId> = HashSet::new();
    let mut work: Vec<FuncId> = m
        .funcs
        .iter()
        .filter(|(_, f)| f.export || f.name == "main")
        .map(|(id, _)| id)
        .collect();
    if work.is_empty() {
        return None;
    }
    let mut seen_data = vec![false; m.data.len()];
    while let Some(fid) = work.pop() {
        if !live.insert(fid) {
            continue;
        }
        let f = &m.funcs[fid];
        for &b in &f.layout {
            for &inst in &f.blocks[b].insts {
                if let crate::ir::Aux::Callee(ef) = f.insts[inst].aux
                    && let Some(&cid) = by_name.get(f.ext_funcs[ef].name.as_str())
                {
                    work.push(cid);
                }
                // `de9b737`: a `data.addr` of a vtable keeps every slot shim
                // live — the table's slots relocate against them, and a
                // table a live function loads IS a use of each target
                // exactly as a `func.addr` would be.
                if let crate::ir::Aux::Data(di) = f.insts[inst].aux
                    && let Some(seen) = seen_data.get_mut(di as usize)
                    && !*seen
                {
                    *seen = true;
                    if let Some(d) = m.data.get(di as usize) {
                        for fname in &d.funcs {
                            if let Some(&cid) = by_name.get(fname.as_str()) {
                                work.push(cid);
                            }
                        }
                    }
                }
            }
        }
    }
    Some(live)
}

fn dead_function_elim(m: &mut Module, stats: &mut OptStats) {
    let Some(live) = live_functions(m) else {
        return; // no root: a library-shaped module — keep everything
    };
    if live.len() == m.funcs.len() {
        return;
    }
    // FuncIds are positional: rebuild the function table with only the
    // live ones, in the original order (nothing else in a Module keys
    // on FuncId — callees resolve by NAME).
    let mut funcs = crate::entity::PrimaryMap::new();
    let old = std::mem::replace(&mut m.funcs, crate::entity::PrimaryMap::new());
    for (id, f) in old.into_entries() {
        if live.contains(&id) {
            funcs.push(f);
        } else {
            stats.funcs_removed += 1;
        }
    }
    m.funcs = funcs;
}

/// Run ONE pass by name — the test/debug surface. Per-pass snapshots
/// are reviewed artifacts (the repository's convention); the pipeline itself uses
/// the fixed order in [`optimize_module`].
pub fn run_named_pass(
    m: &mut Module,
    func: FuncId,
    name: &str,
    opts: &Options,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    let th = &opts.thresholds;
    let ve = opts.verify_each;
    match name {
        "simplify" => simplify::run(m, func, ve, th, stats),
        "inline" => {
            stats.census.push(CensusWork::default());
            inline::run(m, func, ve, th, stats, inline::Scope::all())
        }
        "memopt" => memopt::run(m, func, ve, stats),
        "rangeopt" => rangeopt::run(m, func, ve, th, stats),
        "sink" => sink::run(m, func, ve, th, stats),
        "coalesce" => coalesce::run(m, func, ve, th, stats),
        "licm" => licm::run(m, func, ve, stats, &mut memopt::WriteSetCache::default()),
        "hdrprom" => hdrprom::run(
            m,
            func,
            ve,
            th,
            stats,
            &mut memopt::WriteSetCache::default(),
        ),
        "loopcse" => loopcse::run(m, func, ve, stats),
        other => panic!("unknown mid-end pass `{other}`"),
    }
}

fn count_insts(m: &Module) -> usize {
    m.funcs
        .values()
        .map(|f| {
            f.layout
                .iter()
                .map(|&b| f.blocks[b].insts.len())
                .sum::<usize>()
        })
        .sum()
}

/// Facts referencing `v` (subject or operand) — passes deleting a
/// definition consult this to record honest invalidations.
/// Dense table marking every value referenced by any fact in `f`
/// (subject, noalias peer, scaled-deref count, or `Just::Op` witness).
pub(crate) fn fact_mentioned_values(f: &Function) -> Vec<bool> {
    use crate::facts::{DerefSize, FactKind, Just};
    let mut mentioned = vec![false; f.values.len()];
    if f.facts.is_empty() {
        return mentioned;
    }
    let mut mark = |v: crate::ir::Value| {
        if let Some(slot) = mentioned.get_mut(v.index()) {
            *slot = true;
        }
    };
    for fd in f.facts.values() {
        mark(fd.kind.subject());
        if let FactKind::Noalias(_, b) = fd.kind {
            mark(b);
        }
        if let FactKind::Deref(_, DerefSize::Scaled { count, .. }) = fd.kind {
            mark(count);
        }
        if let Just::Op(o) = fd.just {
            mark(o);
        }
    }
    mentioned
}

/// Index every fact in `f` by each value it mentions (matching
/// `fact_mentioned_values`), in a single linear pass over `f.facts`.
pub(crate) fn facts_by_value(
    f: &Function,
) -> std::collections::HashMap<crate::ir::Value, Vec<crate::facts::FactId>> {
    use crate::facts::{DerefSize, FactKind, Just};
    let mut map: std::collections::HashMap<crate::ir::Value, Vec<crate::facts::FactId>> =
        std::collections::HashMap::new();
    if f.facts.is_empty() {
        return map;
    }
    for (id, fd) in f.facts.iter() {
        let mut add = |v: crate::ir::Value| {
            let list = map.entry(v).or_default();
            if list.last() != Some(&id) {
                list.push(id);
            }
        };
        add(fd.kind.subject());
        if let FactKind::Noalias(_, b) = fd.kind {
            add(b);
        }
        if let FactKind::Deref(_, DerefSize::Scaled { count, .. }) = fd.kind {
            add(count);
        }
        if let Just::Op(o) = fd.just {
            add(o);
        }
    }
    map
}

/// The pass manager's audit, tested with passes that lie (wolf-lang#1188):
/// a fact about a live subject cannot be given up without a true reason.
#[cfg(test)]
mod custody_tests {
    use super::*;
    use crate::facts::FactKind;
    use crate::ops::Opcode;

    /// `%a` and `%b` live to the end; `%y` is used by nothing but its fact.
    const SRC: &str = "fn @f(mut ptr, ptr, i64) -> i64 {\n  \
        fact noalias %a %b : excl.mut\n  \
        fact noalias %a %y : excl.mut\n\
        b0(%a: ptr, %b: ptr, %n: i64):\n  \
        %y = ptr.off %b, %n, 8\n  \
        ret %n\n\
        }\n";

    /// Run `pass` under the manager: how many facts are left, or the
    /// refusal.
    fn managed(
        pass: impl FnOnce(&mut Function, &mut PassCtx) -> bool,
    ) -> Result<usize, VerifyError> {
        let mut m = crate::parse_module(SRC).expect("fixture parses");
        verify_module(&m).expect("fixture verifies");
        let fid = m.funcs.keys().next().expect("one function");
        run_managed(&mut m, fid, "probe", true, |f, _view, ctx| pass(f, ctx))?;
        Ok(m.funcs[fid].facts.iter().count())
    }

    fn refusal(result: Result<usize, VerifyError>, says: &str) {
        let err = result.expect_err("the pass manager must refuse this pass");
        assert_eq!(err.class, ErrClass::DroppedFact);
        assert!(err.msg.contains(says), "{}", err.msg);
    }

    #[test]
    fn false_deleted_claim_is_refused() {
        let got = managed(|f, ctx| {
            let id = f.facts.keys().next().expect("a fact");
            ctx.invalidate(id, Invalidation::ValueDeleted);
            true
        });
        refusal(got, "its subject value still exists");
    }

    #[test]
    fn silent_drop_is_refused() {
        let got = managed(|f, _ctx| {
            f.facts = crate::entity::PrimaryMap::new();
            true
        });
        refusal(got, "without a justified invalidation");
    }

    #[test]
    fn silent_change_is_refused() {
        let got = managed(|f, _ctx| {
            let id = f.facts.keys().next().expect("a fact");
            let FactKind::Noalias(a, b) = f.facts[id].kind else {
                panic!("a noalias fact");
            };
            f.facts[id].kind = FactKind::Noalias(b, a);
            true
        });
        refusal(got, "without a justified invalidation");
    }

    /// A fact whose OTHER pointer died needs no claim: compaction drops it.
    /// The fact about two live pointers stays.
    #[test]
    fn dead_other_pointer_is_accepted() {
        let got = managed(|f, _ctx| {
            let b = f.entry().expect("a body");
            let insts = f.blocks[b].insts.clone();
            let kept = insts
                .into_iter()
                .filter(|&i| f.insts[i].op != Opcode::PtrOff)
                .collect();
            f.blocks[b].insts = kept;
            true
        });
        assert_eq!(got.expect("an honest loss"), 1);
    }
}
