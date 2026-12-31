//! Value-range analysis on e-SSA/π-node ranges, with the X3 claw-back
//! clients (`c055bf8` target 4 + amendment 3).
//!
//! # The e-SSA/π form, without materialization
//!
//! Classic ABCD materializes a π node per branch edge; WIR's block
//! parameters make that redundant for ANALYSIS: a refinement from
//! `br (icmp.CC a b), bT, bF` holds throughout every block dominated
//! by the taken edge whenever the edge target has that edge as its
//! only entry. The analysis therefore keys refinements by
//! (edge-target block, value) and intersects them along a query
//! block's dominator chain — the π environment IS the dominator path.
//! Ranges seed from `iconst` payloads, `range` FACTS (the lowering's channel:
//! the input, not a re-derivation — D2), checked-op postconditions,
//! and induction lower bounds (a header parameter whose back-edge
//! argument is a positive-step checked increment never descends below
//! its entry value).
//!
//! # Loop-carried parameters (`76820c5`)
//!
//! The checked-arithmetic decision held X3 on the argument that checked arithmetic's measured cost
//! was an optimizer gap rather than a semantics problem, and named the
//! gap: a loop that sums bounded values could not prove its
//! accumulator safe, because an accumulator is not an induction
//! variable — its step is a value, not a constant, so the
//! monotonicity rule above says nothing about it. A header parameter
//! is therefore bounded by the MEET of three independent rules, each
//! sound alone:
//!
//! - **monotonicity**, as above, and now CHECKED-only. A `wrap` form
//!   carries no trap and therefore no floor, and `wrapping[T]`
//!   arithmetic lowers to the same opcode this pass mints — the two
//!   are indistinguishable at the opcode, so the stronger reading was
//!   a claim about programs it had not seen.
//! - **trip-scaled accumulation**: `v ± d` once per iteration, with
//!   `d` bounded and the iteration count bounded, bounds `v` by
//!   `entry + trip · extreme(d)`. This is the rule the summation
//!   needed. It also recovers the wrap case the first rule gave up,
//!   honestly: when the whole computed span fits the type, no
//!   intermediate could have wrapped, and that is the same sentence
//!   read as an induction.
//! - **join**: a parameter IS one of its incoming arguments, so a
//!   back-edge argument bounded by its own defining op — a mask, a
//!   remainder — bounds the parameter. `acc = (acc + x) & 0xFFFFF` is
//!   the checksum idiom, and the mask is what makes it finite.
//!
//! The trip bound itself is read off any constant-step induction
//! variable of the same header: it starts at or above its entry floor,
//! advances by exactly `s > 0`, and sits at or below the guard's
//! refinement where the advance is computed. Where nothing bounds the
//! guard's limit, the bound does not close — and that is the demand
//! the versioning client below answers.
//!
//! # Clients
//!
//! - **Check elimination** (X3's claw-back): an overflow check whose
//!   operand ranges prove the result in-bounds rewrites to the wrap
//!   form (identical value when no overflow is possible; the trap arm
//!   was unreachable). Signed and unsigned families both. Division
//!   checks have no unchecked twin in the closed op set and stay.
//! - **Branch folding by ranges**: a `br` whose comparison is decided
//!   by refined ranges becomes a `jmp` — a bounds check dominated by
//!   a proving comparison dies here, trap arm and all.
//! - **Branch folding by RELATION** (`c7b7f02`): intervals cannot prove
//!   `i <u n` from `i <s n`, because the fact is relational and an
//!   interval domain forgets relations the moment it abstracts. So the
//!   π seeding keeps the comparison itself alongside the ranges it
//!   implies: the condition that held on the edge into a single-entry
//!   block, over the same operand PAIR, decides a later comparison
//!   over that pair whenever the two orderings agree (same domain, or
//!   both operands provably non-negative — and the interval channel
//!   supplies exactly that non-negativity). This is what discharges
//!   `l[i]`'s bounds check inside `while i < l.len`, which is the
//!   shape the container work of `c7b7f02` made common.
//! - **Branch folding by relation, AFFINE** (`7935cbd`, wolf-lang#82's
//!   sibling finding): a stencil's guard is `i < len - 1` and its
//!   indices are `i - 1`, `i`, `i + 1` — every one an affine offset
//!   away from the pair the guard related, so the same-pair rule
//!   proves none of them. The channel therefore decomposes both sides
//!   of every comparison into `base + constant` and reasons about the
//!   DIFFERENCE of the two bases: a known `bx + p CC by + q` pins an
//!   interval on `d = bx - by`, and a query `bx + k1 cc by + k2` is
//!   decided by that interval. A decomposition step is admitted only
//!   when the machine result IS the mathematical one: a `chk` op has
//!   already trapped otherwise (and a use is dominated by its def),
//!   and a `wrap` op is admitted only when the interval channel
//!   proves it cannot wrap. The same decomposition runs BACKWARD at π
//!   seeding time — refining `len - 1` refines `len` — which is how an
//!   opaque loaded length becomes non-negative inside the loop, the
//!   precondition for crossing between the signed and unsigned
//!   orderings at all.
//! - **Loop-level check versioning** (amendment 3, demand-driven —
//!   the ≥80% backstop): an innermost, call-free loop with remaining
//!   eliminable-class checks gets a guarded fast copy; the guard
//!   bounds the loop-invariant limit so the SAME π machinery proves
//!   the fast copy's checks away on the next analysis round. The slow
//!   copy keeps every check — behavior is identical on both paths,
//!   only the proven-impossible traps are gone from the hot one.
//!   Loops containing calls never version (schedule points, spec/07).
//!   With `76820c5`'s trip-scaled rule underneath it, this client now fires
//!   for REDUCTIONS as well as scaled indices: `n <= K` above the loop
//!   bounds the trip count, which bounds the sum. The fast copy is not
//!   unchecked arithmetic — it is arithmetic whose check was
//!   discharged once, outside — and the distinction is the whole
//!   difference between an optimization and a change of semantics.
//! - **An index at an offset**: a loop over part of a list reads
//!   `b[off + j]` for `j < n`. No interval or affine step relates a sum
//!   of two unknown values to the length, so the versioner asks for
//!   `0 <= off`, `off <= len` and `n <= len - off` in front of the loop,
//!   and [`RangeCx::offset_within`] reads the sum off those three: it is
//!   below `len` and cannot overflow. The guard subtracts because
//!   `off + n` could wrap, and `len - off` between the first two cannot.
//!
//! The hot-loop elimination RATE is measured here (`loop_checks_seen`
//! / `loop_checks_eliminated`) — the empirical defense of
//! checked-in-release, reported per commit.

use std::collections::{HashMap, HashSet};

use crate::entity::EntityRef;
use crate::facts::{FactData, FactKind, Just};
use crate::ir::{Aux, Block, BlockCall, FuncId, Function, Inst, Module, Value, ValueDef};
use crate::ops::{IntCc, Opcode};
use crate::verify::VerifyError;

use super::analysis::{self, Doms};
use super::{ModView, OptStats, Thresholds, run_managed};

type Range = (i128, i128);

/// How many constant-offset steps [`RangeCx::affine_of`] walks. Two is
/// enough for every shape the container work produces (`len - 1`,
/// `i + 1`); the bound is what keeps the analysis D4-budgeted.
const AFFINE_DEPTH: usize = 4;

/// Stand-in for ±∞ in difference intervals — far outside any integer
/// type's range, and far enough from i128's own bounds that the
/// interval algebra cannot overflow.
const INF: i128 = 1i128 << 100;

thread_local! {
    /// The pass's oracle mode (spec A.3.2), on for a run with
    /// `verify_each`: every range context the run builds checks each
    /// memoized π chain against the full walk. Off, a query costs what
    /// the memo costs, which is what row S4 measures.
    static ORACLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    run_with_metrics(m, fid, verify_each, th, stats, true)
}

/// [`run`] as a REVISIT (`a3f537f`): licm just hoisted something, so a
/// guard the first visit saw as loop-defined may now be a versioning
/// candidate. Metrics are NOT recounted — a remaining check re-seen
/// is not a new check, and the X3 rate's denominator counts each
/// check once, on the first visit.
pub(crate) fn revisit(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    run_with_metrics(m, fid, verify_each, th, stats, false)
}

fn run_with_metrics(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
    count_metrics: bool,
) -> Result<bool, VerifyError> {
    // Fast skip: a function with neither overflow candidates nor conditional
    // branches has nothing for elimination or versioning to touch.
    {
        let f = &m.funcs[fid];
        let has_work = f.layout.iter().any(|&b| {
            f.blocks[b]
                .insts
                .iter()
                .any(|&i| overflow_candidate(f.insts[i].op) || f.insts[i].op == Opcode::Br)
        });
        if !has_work {
            return Ok(false);
        }
    }
    let oracle = ORACLE.replace(verify_each);
    let result = run_managed(m, fid, "rangeopt", verify_each, |f, view, _ctx| {
        let mut changed = false;
        // Round 1: eliminate what the current ranges prove; count the
        // hot-loop candidates while we are at it.
        let (c, remaining, snap) = eliminate_round(f, view, stats, count_metrics);
        changed |= c;
        // Demand-driven versioning: only for candidates the direct
        // round could not prove. Reuse Round 1's snapshot when Round 1
        // left `f` untouched.
        let twins = version_loops(f, view, th, stats, &remaining, (!c).then_some(snap));
        if !twins.is_empty() {
            changed = true;
            // Round 2: the guards are dominating branches now; the
            // same machinery proves the fast copies' checks.
            let (c, _, _) = eliminate_round(f, view, stats, false);
            changed |= c;
            // Metric honesty: an original whose FAST twin lost its
            // check counts as eliminated on the hot path — overflow
            // twins in the check bucket, bounds twins in the bounds
            // bucket (the original keeps its op; the twin's tells
            // whether round 2 rewrote it).
            for (orig, twin) in twins {
                if overflow_candidate(f.insts[orig].op) {
                    if !overflow_candidate(f.insts[twin].op) {
                        stats.loop_checks_eliminated += 1;
                    }
                } else if f.insts[twin].op == Opcode::Jmp {
                    stats.bounds_checks_eliminated += 1;
                }
            }
        }
        changed
    });
    ORACLE.set(oracle);
    result
}

// ------------------------------------------------------------ ranges ----

/// Pre-decoded `br (icmp.cc a, b)` site with at least one single-entry target.
struct BranchSite {
    pos: usize,
    block: Block,
    cc: IntCc,
    a: Value,
    b: Value,
    targets: [(Block, bool); 2],
    target_count: u8,
}

/// A comparison `n <=s room` whose right side is `room = limit - off`: the
/// room a list of length `limit` has from `off` on.
#[derive(Clone, Copy)]
struct OffsetRoom {
    n: Value,
    limit: Value,
    room: Value,
}

/// Immutable per-function tables shared by the baseline `RangeCx` and every
/// versioning what-if `RangeCx` built against the same snapshot of `f`.
struct StaticCx {
    /// Dense instruction -> block (`u32::MAX` = unplaced).
    place: Vec<u32>,
    /// Dense block -> incoming `(pred_block, BlockCall)`.
    edges_into: Vec<Vec<(Block, BlockCall)>>,
    /// Dense block -> RPO position (`u32::MAX` = unreachable).
    rpo_pos: Vec<u32>,
    /// Seeded `range` facts: `(value, intersected_range)`.
    fact_base: Vec<(Value, Range)>,
    /// Pre-decoded refinable branch sites in RPO order.
    branch_sites: Vec<BranchSite>,
    /// Per offset `off`, every `(n, m)` some branch compares as
    /// `n <=s m - off`: what [`RangeCx::offset_within`] tries.
    offset_rooms: HashMap<Value, Vec<OffsetRoom>>,
    /// Total `Br` terminators in `cfg.rpo` (for branch work accounting on full seeds).
    total_branches: usize,
    /// Transitive syntactic add/sub constant-offset base per value index
    /// (`syn_base[affine_of(v).0] == syn_base[v]` always).
    syn_base: Vec<u32>,
}

impl StaticCx {
    fn new(f: &Function, view: &ModView, cfg: &analysis::Cfg) -> Self {
        let mut place = vec![u32::MAX; f.insts.len()];
        let mut syn_base: Vec<u32> = (0..f.values.len() as u32).collect();
        let mut rpo_pos = vec![u32::MAX; f.blocks.len()];
        let mut branch_sites: Vec<BranchSite> = Vec::new();
        let mut offset_rooms: HashMap<Value, Vec<OffsetRoom>> = HashMap::new();
        let mut total_branches = 0usize;
        for (pos, &b) in cfg.rpo.iter().enumerate() {
            rpo_pos[b.index()] = pos as u32;
            for &inst in &f.blocks[b].insts {
                place[inst.index()] = b.as_u32();
                let data = &f.insts[inst];
                if matches!(
                    data.op,
                    Opcode::IaddChk | Opcode::IaddWrap | Opcode::IsubChk | Opcode::IsubWrap
                ) && data.args.len() >= 2
                    && !data.results.is_empty()
                {
                    let a0 = f.vpool.at(data.args, 0);
                    let a1 = f.vpool.at(data.args, 1);
                    let res = f.vpool.at(data.results, 0);
                    if analysis::const_int(f, a1).is_some()
                        && view.types.int_bits(f.value_ty(a0))
                            == view.types.int_bits(f.value_ty(res))
                    {
                        syn_base[res.index()] = syn_base[a0.index()];
                    }
                }
            }
            let Some(&term) = f.blocks[b].insts.last() else {
                continue;
            };
            let Aux::Br(t, e) = f.insts[term].aux else {
                continue;
            };
            total_branches += 1;
            let cond = f.vpool.at(f.insts[term].args, 0);
            let Some(ci) = analysis::def_inst(f, cond) else {
                continue;
            };
            if f.insts[ci].op != Opcode::Icmp {
                continue;
            }
            let Aux::IntCc(cc) = f.insts[ci].aux else {
                continue;
            };
            let a = f.vpool.at(f.insts[ci].args, 0);
            let bb = f.vpool.at(f.insts[ci].args, 1);
            if cc == IntCc::Sle
                && let Some(si) = analysis::def_inst(f, bb)
                && matches!(f.insts[si].op, Opcode::IsubChk | Opcode::IsubWrap)
            {
                let limit = f.vpool.at(f.insts[si].args, 0);
                let off = f.vpool.at(f.insts[si].args, 1);
                offset_rooms.entry(off).or_default().push(OffsetRoom {
                    n: a,
                    limit,
                    room: bb,
                });
            }
            let dummy = Block::new(0);
            let mut targets = [(dummy, false); 2];
            let mut target_count = 0u8;
            if t.block != e.block {
                for (edge, holds) in [(t, true), (e, false)] {
                    let target = edge.block;
                    if target == b {
                        continue;
                    }
                    let preds = cfg.preds(target);
                    if preds.len() == 1 && preds[0] == b {
                        targets[target_count as usize] = (target, holds);
                        target_count += 1;
                    }
                }
            }
            if target_count > 0 {
                branch_sites.push(BranchSite {
                    pos,
                    block: b,
                    cc,
                    a,
                    b: bb,
                    targets,
                    target_count,
                });
            }
        }
        let mut edges_into: Vec<Vec<(Block, BlockCall)>> = vec![Vec::new(); f.blocks.len()];
        for &pb in &f.layout {
            let Some(&term) = f.blocks[pb].insts.last() else {
                continue;
            };
            match f.insts[term].aux {
                Aux::Jump(bc) => edges_into[bc.block.index()].push((pb, bc)),
                Aux::Br(t, e) => {
                    edges_into[t.block.index()].push((pb, t));
                    edges_into[e.block.index()].push((pb, e));
                }
                _ => {}
            }
        }
        let mut fact_map: HashMap<Value, Range> = HashMap::new();
        for fd in f.facts.values() {
            if let FactKind::Range(v, lo, hi) = fd.kind {
                let e = fact_map.entry(v).or_insert((i128::MIN, i128::MAX));
                e.0 = e.0.max(lo);
                e.1 = e.1.min(hi);
            }
        }
        let fact_base: Vec<(Value, Range)> = fact_map.into_iter().collect();
        StaticCx {
            place,
            edges_into,
            rpo_pos,
            fact_base,
            branch_sites,
            offset_rooms,
            total_branches,
            syn_base,
        }
    }

    #[inline]
    fn placed(&self, inst: Inst) -> Option<Block> {
        let b = *self.place.get(inst.index())?;
        (b != u32::MAX).then_some(Block::new(b))
    }

    #[inline]
    fn rpo_pos_of(&self, b: Block) -> Option<usize> {
        let p = *self.rpo_pos.get(b.index())?;
        (p != u32::MAX).then_some(p as usize)
    }

    #[inline]
    fn syn_base_of(&self, v: Value) -> Value {
        Value::new(self.syn_base.get(v.index()).copied().unwrap_or(v.as_u32()))
    }
}

/// Snapshot of Round 1's graph & static context so `version_loops` can reuse
/// it directly when Round 1 made no edits.
struct RoundSnap {
    cfg: analysis::Cfg,
    doms: Doms,
    loops: analysis::Loops,
    st: StaticCx,
}

#[derive(Clone)]
struct RangeCx<'a> {
    f: &'a Function,
    view: &'a ModView<'a>,
    doms: &'a Doms,
    st: &'a StaticCx,
    /// Refinements per single-entry branch target: (block, value) → range.
    pi: HashMap<(Block, Value), Range>,
    /// True iff `pi` holds at least one refinement for `v` (O(1) fast-path
    /// in `chain_pi` when a value has no π refinements anywhere).
    has_pi: Vec<bool>,
    /// The RELATION that held on the edge into a single-entry target,
    /// as `(cc, a, b)` already oriented to the taken edge (`c7b7f02`).
    rel: HashMap<Block, Vec<(IntCc, Value, Value)>>,
    /// The blocks holding a relation over each unordered pair of values,
    /// in the order they first got one: what [`Self::decide_rel`] reads
    /// instead of walking the whole chain (wolf-lang#983).
    pair_rel: HashMap<(Value, Value), Vec<Block>>,
    pair_rel_seen: HashSet<((Value, Value), Block)>,
    /// The blocks holding a relation touching each syntactic affine base:
    /// what [`Self::decide_rel_affine`] reads instead of walking the whole
    /// dominator chain.
    base_rel: HashMap<Value, Vec<Block>>,
    base_rel_seen: HashSet<(Value, Block)>,
    /// The blocks holding a relation over each unordered pair of syntactic
    /// affine bases, enabling O(min(deg(a), deg(b))) direct + 1-hop lookup.
    base_pair_rel: HashMap<(Value, Value), Vec<Block>>,
    base_pair_rel_seen: HashSet<((Value, Value), Block)>,
    /// Range per value at its DEF site (memoized; π information from
    /// the def block's dominator chain propagates through arithmetic).
    base: HashMap<Value, Range>,
    /// Affine decomposition memo (`7935cbd`): `v == affine[v].0 +
    /// affine[v].1` as MATHEMATICAL integers on every execution that
    /// reaches v's definition.
    affine: HashMap<Value, (Value, i128)>,
    /// Hypothetical overrides (versioning what-if queries).
    hypo: HashMap<Value, Range>,
    /// Hypothetical RELATIONS (versioning what-if queries): held as
    /// if a dominating guard edge carried them, at every block.
    axioms: Vec<(IntCc, Value, Value)>,
    /// Recursion guard.
    visiting: HashSet<Value>,
    frontier: usize,
    /// The π entries for a value on a complete block's dominator chain,
    /// intersected, from the block up to the value's defining block (or
    /// the root): what [`Self::range_at`] and [`Self::pi_at`] read instead
    /// of walking the whole chain per query (wolf-lang#983).
    cum: HashMap<(Block, Value), Range>,
    /// Values with a π entry at a block their definition does not
    /// dominate (none in verified SSA): their chain walks go to the root.
    stray: HashSet<Value>,
    /// Oracle mode ([`ORACLE`]) as the context was built.
    oracle: bool,
    /// Trip-count bounds per loop header (`76820c5`), memoized: how many
    /// times the header's back edges can be traversed.
    trip: HashMap<Block, Option<i128>>,
    /// Recursion guard for the above.
    trip_busy: HashSet<Block>,
    /// Sound dependency tracking on `self.hypo` (active only when `track_taint`
    /// is true during iteration 0 of `version_one`'s K-ladder).
    track_taint: bool,
    taint: bool,
    pi_tainted: HashSet<(Block, Value)>,
    cum_tainted: HashSet<(Block, Value)>,
    base_tainted: HashSet<Value>,
    affine_tainted: HashSet<Value>,
    trip_tainted: HashSet<Block>,
    /// The work this context did (wolf-lang#983), added to the pass's
    /// `OptStats` when the context is done.
    work: RangeWork,
}

/// One range context's counted work; see `OptStats::range_seeds` and its
/// neighbours.
#[derive(Clone, Default)]
struct RangeWork {
    seeds: usize,
    branches: usize,
    chain_steps: usize,
    rel_steps: usize,
    edge_steps: usize,
}

impl RangeWork {
    fn add_to(&self, stats: &mut OptStats) {
        stats.range_seeds += self.seeds;
        stats.range_branches += self.branches;
        stats.range_chain_steps += self.chain_steps;
        stats.range_rel_steps += self.rel_steps;
        stats.range_edge_steps += self.edge_steps;
    }
}

fn type_bounds(cx: &RangeCx, v: Value) -> Option<Range> {
    cx.view.types.int_bounds(cx.f.value_ty(v))
}

impl<'a> RangeCx<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new_unseeded(
        f: &'a Function,
        view: &'a ModView<'a>,
        doms: &'a Doms,
        st: &'a StaticCx,
        hypo: HashMap<Value, Range>,
        axioms: Vec<(IntCc, Value, Value)>,
        track_taint: bool,
        count_edges: bool,
    ) -> RangeCx<'a> {
        let mut base = HashMap::with_capacity(st.fact_base.len());
        for &(v, r) in &st.fact_base {
            base.insert(v, r);
        }
        RangeCx {
            f,
            view,
            doms,
            st,
            pi: HashMap::new(),
            has_pi: vec![false; f.values.len()],
            rel: HashMap::new(),
            pair_rel: HashMap::new(),
            pair_rel_seen: HashSet::new(),
            base_rel: HashMap::new(),
            base_rel_seen: HashSet::new(),
            base_pair_rel: HashMap::new(),
            base_pair_rel_seen: HashSet::new(),
            base,
            affine: HashMap::new(),
            hypo,
            axioms,
            visiting: HashSet::new(),
            frontier: 0,
            cum: HashMap::new(),
            stray: HashSet::new(),
            oracle: ORACLE.get(),
            trip: HashMap::new(),
            trip_busy: HashSet::new(),
            track_taint,
            taint: false,
            pi_tainted: HashSet::new(),
            cum_tainted: HashSet::new(),
            base_tainted: HashSet::new(),
            affine_tainted: HashSet::new(),
            trip_tainted: HashSet::new(),
            work: RangeWork {
                seeds: 1,
                edge_steps: if count_edges { f.layout.len() } else { 0 },
                ..RangeWork::default()
            },
        }
    }

    fn new(
        f: &'a Function,
        view: &'a ModView<'a>,
        doms: &'a Doms,
        st: &'a StaticCx,
    ) -> RangeCx<'a> {
        let mut cx = Self::new_unseeded(f, view, doms, st, HashMap::new(), Vec::new(), false, true);
        cx.finish_seed_all();
        cx
    }

    #[allow(clippy::too_many_arguments)]
    fn with_hypo_scoped(
        f: &'a Function,
        view: &'a ModView<'a>,
        doms: &'a Doms,
        st: &'a StaticCx,
        hypo: HashMap<Value, Range>,
        axioms: Vec<(IntCc, Value, Value)>,
        reaches: Option<&[bool]>,
        scoped_sites: Option<&[usize]>,
        track_taint: bool,
    ) -> (RangeCx<'a>, Option<usize>) {
        let mut cx = Self::new_unseeded(f, view, doms, st, hypo, axioms, track_taint, false);
        let first_tainted = cx.finish_seed_scoped(reaches, scoped_sites);
        (cx, first_tainted)
    }

    fn reset_derived_memos(&mut self) {
        self.base.clear();
        for &(v, r) in &self.st.fact_base {
            self.base.insert(v, r);
        }
        self.affine.clear();
        self.trip.clear();
        if self.track_taint {
            self.base_tainted.clear();
            self.affine_tainted.clear();
            self.trip_tainted.clear();
        }
    }

    fn finish_seed_all(&mut self) {
        self.work.branches += self.st.total_branches;
        for si in 0..self.st.branch_sites.len() {
            let site = &self.st.branch_sites[si];
            self.frontier = site.pos;
            let (b, cc, a, bb, tc, targets) = (
                site.block,
                site.cc,
                site.a,
                site.b,
                site.target_count as usize,
                site.targets,
            );
            for &(target, holds) in &targets[..tc] {
                self.refine_edge(b, target, cc, holds, a, bb);
            }
        }
        self.frontier = usize::MAX;
        self.reset_derived_memos();
    }

    fn finish_seed_scoped(
        &mut self,
        reaches: Option<&[bool]>,
        scoped_sites: Option<&[usize]>,
    ) -> Option<usize> {
        let mut first_tainted: Option<usize> = None;
        match scoped_sites {
            Some(indices) => {
                for (local_i, &si) in indices.iter().enumerate() {
                    let site = &self.st.branch_sites[si];
                    self.frontier = site.pos;
                    self.work.branches += 1;
                    let (b, cc, a, bb, tc, targets) = (
                        site.block,
                        site.cc,
                        site.a,
                        site.b,
                        site.target_count as usize,
                        site.targets,
                    );
                    let mut site_tainted = false;
                    for &(target, holds) in &targets[..tc] {
                        if reaches.is_some_and(|r| !r[target.index()]) {
                            continue;
                        }
                        self.taint = false;
                        self.refine_edge(b, target, cc, holds, a, bb);
                        site_tainted |= self.taint;
                    }
                    if site_tainted && first_tainted.is_none() {
                        first_tainted = Some(local_i);
                    }
                }
            }
            None => {
                self.work.branches += self.st.total_branches;
                for si in 0..self.st.branch_sites.len() {
                    let site = &self.st.branch_sites[si];
                    self.frontier = site.pos;
                    let (b, cc, a, bb, tc, targets) = (
                        site.block,
                        site.cc,
                        site.a,
                        site.b,
                        site.target_count as usize,
                        site.targets,
                    );
                    for &(target, holds) in &targets[..tc] {
                        self.refine_edge(b, target, cc, holds, a, bb);
                    }
                }
            }
        }
        self.frontier = usize::MAX;
        self.reset_derived_memos();
        first_tainted
    }

    /// Seed only a prefix `scoped_sites[..limit]` (without `hypo`) so later
    /// K-ladder iterations can clone this prefix and only seed `[limit..]`.
    fn seed_prefix(&mut self, reaches: &[bool], scoped_sites: &[usize]) {
        for &si in scoped_sites {
            let site = &self.st.branch_sites[si];
            self.frontier = site.pos;
            self.work.branches += 1;
            let (b, cc, a, bb, tc, targets) = (
                site.block,
                site.cc,
                site.a,
                site.b,
                site.target_count as usize,
                site.targets,
            );
            for &(target, holds) in &targets[..tc] {
                if !reaches[target.index()] {
                    continue;
                }
                self.refine_edge(b, target, cc, holds, a, bb);
            }
        }
        // Reset derived memos (keeping `pi`, `rel`, `pair_rel`, `base_rel`,
        // `stray`, and `cum` for blocks <= frontier).
        self.reset_derived_memos();
        self.work = RangeWork::default();
    }

    fn seed_suffix_from_prefix(
        &mut self,
        reaches: &[bool],
        scoped_sites: &[usize],
        hypo: HashMap<Value, Range>,
    ) {
        self.hypo = hypo;
        self.work.seeds = 1;
        for &si in scoped_sites {
            let site = &self.st.branch_sites[si];
            self.frontier = site.pos;
            self.work.branches += 1;
            let (b, cc, a, bb, tc, targets) = (
                site.block,
                site.cc,
                site.a,
                site.b,
                site.target_count as usize,
                site.targets,
            );
            for &(target, holds) in &targets[..tc] {
                if !reaches[target.index()] {
                    continue;
                }
                self.refine_edge(b, target, cc, holds, a, bb);
            }
        }
        self.frontier = usize::MAX;
        self.reset_derived_memos();
    }

    fn refine_edge(
        &mut self,
        at: Block,
        target: Block,
        cc: IntCc,
        holds: bool,
        a: Value,
        b: Value,
    ) {
        // Effective condition on the taken edge.
        let cc = if holds {
            cc
        } else {
            match cc {
                IntCc::Eq => IntCc::Ne,
                IntCc::Ne => IntCc::Eq,
                IntCc::Slt => IntCc::Sge,
                IntCc::Sle => IntCc::Sgt,
                IntCc::Sgt => IntCc::Sle,
                IntCc::Sge => IntCc::Slt,
                IntCc::Ult => IntCc::Uge,
                IntCc::Ule => IntCc::Ugt,
                IntCc::Ugt => IntCc::Ule,
                IntCc::Uge => IntCc::Ult,
            }
        };
        // The relation itself, kept whole: the interval projection
        // below loses it, and it is the only thing that can prove a
        // later comparison over the same pair.
        self.add_rel(target, (cc, a, b));
        // Operand ranges AS OBSERVED AT THE BRANCH (dominating π
        // entries are already seeded — RPO order): a guard like
        // `n <= K` upstream tightens what `i < n` proves here.
        let saved_taint = self.taint;
        self.taint = false;
        let ra = self.range_at(a, at);
        let rb = self.range_at(b, at);
        let (Some(ra), Some(rb)) = (ra, rb) else {
            self.taint |= saved_taint;
            return;
        };
        // Unsigned conditions refine in the signed domain only when
        // both sides are known non-negative.
        let nonneg = ra.0 >= 0 && rb.0 >= 0;
        // Collected first, applied below: an affine subject refines its
        // BASE too (`7935cbd`), and computing the decomposition needs `self`.
        let mut puts: Vec<(Value, Range)> = Vec::new();
        let mut put = |v: Value, r: Range| puts.push((v, r));
        match cc {
            IntCc::Eq => {
                put(a, rb);
                put(b, ra);
            }
            IntCc::Ne => {}
            IntCc::Slt => {
                put(a, (i128::MIN, rb.1 - 1));
                put(b, (ra.0 + 1, i128::MAX));
            }
            IntCc::Sle => {
                put(a, (i128::MIN, rb.1));
                put(b, (ra.0, i128::MAX));
            }
            IntCc::Sgt => {
                put(a, (rb.0 + 1, i128::MAX));
                put(b, (i128::MIN, ra.1 - 1));
            }
            IntCc::Sge => {
                put(a, (rb.0, i128::MAX));
                put(b, (i128::MIN, ra.1));
            }
            IntCc::Ult if nonneg => {
                put(a, (i128::MIN, rb.1 - 1));
                put(b, (ra.0 + 1, i128::MAX));
            }
            IntCc::Ule if nonneg => {
                put(a, (i128::MIN, rb.1));
                put(b, (ra.0, i128::MAX));
            }
            IntCc::Ugt if nonneg => {
                put(a, (rb.0 + 1, i128::MAX));
                put(b, (i128::MIN, ra.1 - 1));
            }
            IntCc::Uge if nonneg => {
                put(a, (rb.0, i128::MAX));
                put(b, (i128::MIN, ra.1));
            }
            _ => {}
        }
        // Backward through the affine channel: refining `len - 1`
        // refines `len` by the same interval, shifted. The identity is
        // exact (see `affine_of`) and the subject's def dominates this
        // branch, so the shifted refinement holds wherever the edge's
        // does.
        for k in 0..puts.len() {
            let (v, r) = puts[k];
            let (base, off) = self.affine_of(v);
            if base != v && off != 0 {
                puts.push((base, (r.0.saturating_sub(off), r.1.saturating_sub(off))));
            }
        }
        let edge_taint = self.taint;
        for (v, r) in puts {
            if !self
                .def_block(v)
                .is_some_and(|d| self.doms.dominates(d, target))
            {
                self.stray.insert(v);
            }
            let e = self.pi.entry((target, v)).or_insert((i128::MIN, i128::MAX));
            e.0 = e.0.max(r.0);
            e.1 = e.1.min(r.1);
            if let Some(slot) = self.has_pi.get_mut(v.index()) {
                *slot = true;
            }
            if self.track_taint && edge_taint {
                self.pi_tainted.insert((target, v));
            }
        }
        self.taint = saved_taint || edge_taint;
    }

    /// Decompose `v` into `base + offset` over constant-offset add/sub
    /// chains, where the equality holds over the MATHEMATICAL integers
    /// on every execution that reaches v's definition.
    ///
    /// A `chk` step is free: had the mathematical result not been
    /// representable the op would have trapped, and a use is dominated
    /// by its def — so on any execution that observes `v`, no wrap
    /// happened. A `wrap` step (which this very pass mints, so refusing
    /// it would make the analysis weaker on its own second round) is
    /// admitted only when the interval channel proves the mathematical
    /// result in range at the def site. Everything else stops the walk:
    /// `(v, 0)` is always a true decomposition.
    fn affine_of(&mut self, v: Value) -> (Value, i128) {
        if let Some(&r) = self.affine.get(&v) {
            if self.track_taint && self.affine_tainted.contains(&v) {
                self.taint = true;
            }
            return r;
        }
        let saved_taint = self.taint;
        self.taint = false;
        let bits = self.view.types.int_bits(self.f.value_ty(v));
        let mut base = v;
        let mut off: i128 = 0;
        for _ in 0..AFFINE_DEPTH {
            let Some(inst) = analysis::def_inst(self.f, base) else {
                break;
            };
            let op = self.f.insts[inst].op;
            let sign: i128 = match op {
                Opcode::IaddChk | Opcode::IaddWrap => 1,
                Opcode::IsubChk | Opcode::IsubWrap => -1,
                _ => break,
            };
            let args = self.f.insts[inst].args;
            let a0 = self.f.vpool.at(args, 0);
            let a1 = self.f.vpool.at(args, 1);
            let Some(c) = analysis::const_int(self.f, a1) else {
                break;
            };
            // One width throughout: an offset means nothing across a
            // truncation, and the operand type is the result type here.
            if self.view.types.int_bits(self.f.value_ty(a0)) != bits {
                break;
            }
            if matches!(op, Opcode::IaddWrap | Opcode::IsubWrap)
                && !self.wrap_is_exact(inst, a0, sign * c as i128)
            {
                break;
            }
            base = a0;
            off += sign * c as i128;
        }
        let r = (base, off);
        self.affine.insert(v, r);
        let mine = self.taint;
        if self.track_taint && mine {
            self.affine_tainted.insert(v);
        }
        self.taint = saved_taint || mine;
        r
    }

    /// Does `x + delta` provably stay inside its type at `inst`'s
    /// block? (The wrap-form admission test for [`Self::affine_of`].)
    fn wrap_is_exact(&mut self, inst: Inst, x: Value, delta: i128) -> bool {
        let Some((tlo, thi)) = self.view.types.int_bounds(self.f.value_ty(x)) else {
            return false;
        };
        let r = match self.st.placed(inst) {
            Some(b) => self.range_at(x, b),
            None => self.def_range(x),
        };
        let Some(r) = r else { return false };
        r.0 + delta >= tlo && r.1 + delta <= thi
    }

    /// Context-free range of a value (its def, seeded facts, induction
    /// lower bounds; operands queried at the def's own block so π
    /// information propagates through arithmetic).
    fn def_range(&mut self, v: Value) -> Option<Range> {
        if let Some(&r) = self.hypo.get(&v) {
            if self.track_taint {
                self.taint = true;
            }
            return Some(r);
        }
        if let Some(&r) = self.base.get(&v) {
            if self.track_taint && self.base_tainted.contains(&v) {
                self.taint = true;
            }
            return Some(r);
        }
        let tb = type_bounds(self, v)?;
        if !self.visiting.insert(v) {
            return Some(tb); // cycle (loop-carried): type bounds
        }
        let saved_taint = self.taint;
        self.taint = false;
        let r = self.def_range_inner(v, tb);
        self.visiting.remove(&v);
        let r = (r.0.max(tb.0), r.1.min(tb.1));
        self.base.insert(v, r);
        let mine = self.taint;
        if self.track_taint && mine {
            self.base_tainted.insert(v);
        }
        self.taint = saved_taint || mine;
        Some(r)
    }

    fn def_range_inner(&mut self, v: Value, tb: Range) -> Range {
        match self.f.values[v].def {
            ValueDef::Param(b, i) => self.param_range(v, b, i, tb),
            ValueDef::Result(inst, _) => self.result_range(v, inst, tb),
        }
    }

    /// Every (block, argument) pair flowing into parameter `idx` of
    /// `b`, split into entry edges and back edges.
    fn incoming(&mut self, b: Block, idx: u16) -> (Vec<Value>, Vec<(Block, Value)>) {
        let mut entry_args: Vec<Value> = Vec::new();
        let mut back_args: Vec<(Block, Value)> = Vec::new();
        let edges = self
            .st
            .edges_into
            .get(b.index())
            .map_or(&[][..], Vec::as_slice);
        for &(pb, bc) in edges {
            self.work.edge_steps += 1;
            let Some(arg) = self.f.vpool.get_at(bc.args, idx as usize) else {
                continue;
            };
            if self.doms.dominates(b, pb) {
                back_args.push((pb, arg));
            } else {
                entry_args.push(arg);
            }
        }
        (entry_args, back_args)
    }

    /// A loop-carried parameter's range, as the MEET of three
    /// independent over-approximations (each sound on its own, so
    /// intersecting them is sound):
    ///
    /// - **monotonicity** — a checked constant-step increment never
    ///   descends below its entry floor, because the descent it would
    ///   need is the wrap a checked op traps on instead;
    /// - **trip-scaled accumulation** (`76820c5`) — a parameter incremented
    ///   once per iteration by a BOUNDED (not necessarily constant)
    ///   delta cannot travel further than the trip count times that
    ///   delta's extreme. This is the rule a summation needs: `acc =
    ///   acc + (i & 1023)` over a loop of 100000 lands in
    ///   `0..=102_300_000`, and the accumulator's own overflow check
    ///   dies on the ranges rather than on a promise;
    /// - **join** — the parameter is one of its incoming arguments, so
    ///   an argument whose defining op bounds it outright (a mask, a
    ///   remainder) bounds the parameter too.
    fn param_range(&mut self, v: Value, b: Block, idx: u16, tb: Range) -> Range {
        let (entry_args, back_args) = self.incoming(b, idx);
        if entry_args.is_empty() {
            return tb;
        }
        // Entry bound: meet of entry arguments' ranges.
        let mut elo = i128::MAX;
        let mut ehi = i128::MIN;
        for &a in &entry_args {
            let Some(r) = self.def_range(a) else {
                return tb;
            };
            elo = elo.min(r.0);
            ehi = ehi.max(r.1);
        }
        // No back edges: an ordinary join/pass-through parameter IS
        // the merge of its incoming arguments.
        if back_args.is_empty() {
            return (elo, ehi);
        }
        let mut r = tb;
        let mut meet = |x: Option<Range>| {
            if let Some(x) = x {
                r = (r.0.max(x.0), r.1.min(x.1));
            }
        };
        let mono = self.mono_range(v, &back_args, elo, ehi, tb);
        meet(mono);
        let acc = self.accum_range(v, b, &back_args, elo, ehi, tb);
        meet(acc);
        let join = self.join_range(&back_args, elo, ehi);
        meet(join);
        if r.0 > r.1 { tb } else { r }
    }

    /// Monotone constant-step induction. **Checked forms only**: a
    /// checked op traps rather than wrapping, so "never descends below
    /// the entry floor" is a theorem about it. A wrap form carries no
    /// such postcondition — user `wrapping[T]` arithmetic lowers to the
    /// same opcode — and monotonicity claimed from one would be a
    /// proof this pass has no right to. The bounded-trip rule below
    /// recovers the wrap case honestly, when it can.
    fn mono_range(
        &mut self,
        v: Value,
        back: &[(Block, Value)],
        elo: i128,
        ehi: i128,
        tb: Range,
    ) -> Option<Range> {
        let mut pos = true;
        let mut neg = true;
        for &(_, a) in back {
            let ai = analysis::def_inst(self.f, a)?;
            let op = self.f.insts[ai].op;
            if !matches!(op, Opcode::IaddChk | Opcode::IsubChk) {
                return None;
            }
            let args = self.f.insts[ai].args;
            if self.f.vpool.at(args, 0) != v {
                return None;
            }
            let step = analysis::const_int(self.f, self.f.vpool.at(args, 1))?;
            let step = if op == Opcode::IsubChk { -step } else { step };
            if step <= 0 {
                pos = false;
            }
            if step >= 0 {
                neg = false;
            }
        }
        if pos {
            Some((elo, tb.1))
        } else if neg {
            Some((tb.0, ehi))
        } else {
            None
        }
    }

    /// The trip-scaled accumulator bound (`76820c5`, the first mechanism).
    ///
    /// Every back edge feeds `v ± d` where `d` is bounded but need not
    /// be constant, so after `k` iterations `v = entry + Σ d_i` with
    /// `k ≤ trip`. The bound is `entry + trip · extreme(d)` on each
    /// side. For CHECKED increments the machine value equals that
    /// mathematical one on every execution that reaches the use (an
    /// intermediate that did not fit would have trapped first). For
    /// WRAP increments there is no such postcondition, so the rule is
    /// admitted only when the whole computed span fits the type — in
    /// which case no intermediate could have wrapped, which is the
    /// same statement read as an induction.
    fn accum_range(
        &mut self,
        v: Value,
        header: Block,
        back: &[(Block, Value)],
        elo: i128,
        ehi: i128,
        tb: Range,
    ) -> Option<Range> {
        // Quick shape check before asking for `trip_bound`: avoids
        // unnecessary trip queries and spurious hypo-taint on non-accumulators.
        let mut wrapping = false;
        for &(_, a) in back {
            let ai = analysis::def_inst(self.f, a)?;
            // Unsigned checked ops are deliberately absent: their trap
            // boundary is `u64::MAX`, so their result can be negative
            // read as a signed interval, and this whole channel is
            // signed.
            match self.f.insts[ai].op {
                Opcode::IaddChk | Opcode::IsubChk => {}
                Opcode::IaddWrap | Opcode::IsubWrap => wrapping = true,
                _ => return None,
            }
            if self.f.vpool.at(self.f.insts[ai].args, 0) != v {
                return None;
            }
        }
        let trip = self.trip_bound(header)?;
        let mut dlo = i128::MAX;
        let mut dhi = i128::MIN;
        for &(_, a) in back {
            let ai = analysis::def_inst(self.f, a)?;
            let sign: i128 = match self.f.insts[ai].op {
                Opcode::IaddChk | Opcode::IaddWrap => 1,
                Opcode::IsubChk | Opcode::IsubWrap => -1,
                _ => return None,
            };
            let delta = self.f.vpool.at(self.f.insts[ai].args, 1);
            // The delta AT THE INCREMENT'S OWN BLOCK: the loop guard's
            // π refinement is what bounds a delta that is itself the
            // induction variable (`acc = acc + i`).
            let d = match self.st.placed(ai) {
                Some(b) => self.range_at(delta, b)?,
                None => self.def_range(delta)?,
            };
            let (clo, chi) = if sign > 0 { (d.0, d.1) } else { (-d.1, -d.0) };
            dlo = dlo.min(clo);
            dhi = dhi.max(chi);
        }
        let lo = elo.checked_add(trip.checked_mul(dlo.min(0))?)?;
        let hi = ehi.checked_add(trip.checked_mul(dhi.max(0))?)?;
        if lo > hi {
            return None;
        }
        if wrapping && (lo < tb.0 || hi > tb.1) {
            return None;
        }
        Some((lo, hi))
    }

    /// The join rule: a parameter takes one of its incoming arguments'
    /// values, so an argument bounded by its own defining op bounds the
    /// parameter. `acc = (acc + x) & 0xFFFFF` is the shape — the mask
    /// is what makes a checksum accumulator finite.
    fn join_range(&mut self, back: &[(Block, Value)], elo: i128, ehi: i128) -> Option<Range> {
        let mut lo = elo;
        let mut hi = ehi;
        for &(_, a) in back {
            let r = self.selfbound(a)?;
            lo = lo.min(r.0);
            hi = hi.max(r.1);
        }
        Some((lo, hi))
    }

    /// The range of a value whose defining op bounds it WITHOUT
    /// consulting operand ranges. The restriction is the point: a
    /// general query here would recurse through the very parameter
    /// being computed, hit the cycle guard, and MEMOIZE type bounds for
    /// a loop-carried value that later rounds could have done better on.
    fn selfbound(&mut self, v: Value) -> Option<Range> {
        let inst = analysis::def_inst(self.f, v)?;
        if !matches!(
            self.f.insts[inst].op,
            Opcode::Iconst | Opcode::Band | Opcode::IremChk | Opcode::UremChk | Opcode::Lshr
        ) {
            return None;
        }
        self.def_range(v)
    }

    /// An upper bound on how many times the back edges of the loop
    /// headed at `h` can be traversed (`76820c5`), or `None` when none is
    /// derivable.
    fn trip_bound(&mut self, h: Block) -> Option<i128> {
        if let Some(&t) = self.trip.get(&h) {
            if self.track_taint && self.trip_tainted.contains(&h) {
                self.taint = true;
            }
            return t;
        }
        // A trip query asks for the induction variable's range, which
        // asks for the trip count. The guard cuts that cycle: the
        // inner query answers from the π environment alone, which is
        // exactly the information the bound is built from.
        if !self.trip_busy.insert(h) {
            return None;
        }
        let saved_taint = self.taint;
        self.taint = false;
        let mut best: Option<i128> = None;
        let params = self.f.blocks[h].params;
        for i in 0..params.len() {
            let j = self.f.vpool.at(params, i);
            if let Some(t) = self.trip_from_iv(h, j, i as u16) {
                best = Some(best.map_or(t, |b: i128| b.min(t)));
            }
        }
        self.trip_busy.remove(&h);
        self.trip.insert(h, best);
        let mine = self.taint;
        if self.track_taint && mine {
            self.trip_tainted.insert(h);
        }
        self.taint = saved_taint || mine;
        best
    }

    /// The trip bound read off one induction variable: `j` starts at or
    /// above `elo`, advances by exactly `s > 0` per traversal, and sits
    /// at or below `hi` at the point the advance is computed — so the
    /// traversal count cannot exceed `(hi - elo) / s + 1`.
    fn trip_from_iv(&mut self, h: Block, j: Value, idx: u16) -> Option<i128> {
        let (entry, back) = self.incoming(h, idx);
        if entry.is_empty() || back.is_empty() {
            return None;
        }
        let jtb = type_bounds(self, j)?;
        let mut elo = i128::MAX;
        for &a in &entry {
            elo = elo.min(self.def_range(a)?.0);
        }
        let mut step: Option<i128> = None;
        let mut hi = i128::MIN;
        for &(from, a) in &back {
            let ai = analysis::def_inst(self.f, a)?;
            let op = self.f.insts[ai].op;
            let sign: i128 = match op {
                Opcode::IaddChk | Opcode::IaddWrap => 1,
                Opcode::IsubChk | Opcode::IsubWrap => -1,
                _ => return None,
            };
            let args = self.f.insts[ai].args;
            if self.f.vpool.at(args, 0) != j {
                return None;
            }
            let s = sign * analysis::const_int(self.f, self.f.vpool.at(args, 1))? as i128;
            if s <= 0 {
                return None;
            }
            if *step.get_or_insert(s) != s {
                return None;
            }
            let r = self.pi_at(j, from)?;
            // A wrap-form advance only counts if it provably does not
            // wrap: a wrapped step restarts the variable at the bottom
            // of the type and the count below would be a fiction.
            if matches!(op, Opcode::IaddWrap | Opcode::IsubWrap) && r.1.checked_add(s)? > jtb.1 {
                return None;
            }
            hi = hi.max(r.1);
        }
        let s = step?;
        if elo == i128::MAX || hi == i128::MIN {
            return None;
        }
        let span = hi.checked_sub(elo)?;
        if span < 0 {
            return Some(0);
        }
        Some(span / s + 1)
    }

    fn result_range(&mut self, v: Value, inst: Inst, tb: Range) -> Range {
        let op = self.f.insts[inst].op;
        let args = self.f.insts[inst].args;
        let aux = self.f.insts[inst].aux;
        // Operand ranges as observed AT THE DEF SITE: π refinements on
        // the def block's dominator chain flow through arithmetic
        // (this is what makes the π environment e-SSA-strength without
        // materialized π nodes).
        let home = self.st.placed(inst);
        let ar = |cx: &mut Self, i: usize| {
            let arg = cx.f.vpool.at(args, i);
            match home {
                Some(b) => cx.range_at(arg, b),
                None => cx.def_range(arg),
            }
        };
        match op {
            Opcode::Iconst => match aux {
                Aux::Int(n) => (n as i128, n as i128),
                _ => tb,
            },
            // Checked ops: on every execution that continues, the
            // mathematical result was representable — the interval
            // arithmetic meet with type bounds is exact.
            Opcode::IaddChk | Opcode::UaddChk => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                (a.0 + b.0, a.1 + b.1)
            }
            Opcode::IsubChk | Opcode::UsubChk => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                (a.0 - b.1, a.1 - b.0)
            }
            Opcode::ImulChk | Opcode::UmulChk => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                let c = [a.0 * b.0, a.0 * b.1, a.1 * b.0, a.1 * b.1];
                (
                    c.iter().copied().min().expect("nonempty"),
                    c.iter().copied().max().expect("nonempty"),
                )
            }
            // Wrap forms: no trap means no free postcondition, so the
            // interval is the mathematical one only when it provably
            // fits. It often does — this pass mints wrap forms out of
            // checks it proved, and refusing to read them back would
            // make the analysis weaker on its own second round.
            Opcode::IaddWrap | Opcode::IsubWrap | Opcode::ImulWrap => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                let cand = match op {
                    Opcode::IaddWrap => (a.0 + b.0, a.1 + b.1),
                    Opcode::IsubWrap => (a.0 - b.1, a.1 - b.0),
                    _ => {
                        let c = [a.0 * b.0, a.0 * b.1, a.1 * b.0, a.1 * b.1];
                        (
                            c.iter().copied().min().expect("nonempty"),
                            c.iter().copied().max().expect("nonempty"),
                        )
                    }
                };
                if cand.0 >= tb.0 && cand.1 <= tb.1 {
                    cand
                } else {
                    tb
                }
            }
            Opcode::IremChk => match analysis::const_int(self.f, self.f.vpool.at(args, 1)) {
                Some(c) if c > 0 => (-(c as i128 - 1), c as i128 - 1),
                _ => tb,
            },
            Opcode::UremChk => match analysis::const_int(self.f, self.f.vpool.at(args, 1)) {
                Some(c) if c > 0 => (0, c as i128 - 1),
                _ => tb,
            },
            Opcode::UdivChk => {
                // Unsigned divide by a positive constant shrinks
                // non-negative dividends.
                let (Some(a), Some(_)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                match analysis::const_int(self.f, self.f.vpool.at(args, 1)) {
                    Some(c) if c > 0 && a.0 >= 0 => (0, a.1 / c as i128),
                    _ => tb,
                }
            }
            Opcode::IaddSat => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                ((a.0 + b.0).clamp(tb.0, tb.1), (a.1 + b.1).clamp(tb.0, tb.1))
            }
            Opcode::IsubSat => {
                let (Some(a), Some(b)) = (ar(self, 0), ar(self, 1)) else {
                    return tb;
                };
                ((a.0 - b.1).clamp(tb.0, tb.1), (a.1 - b.0).clamp(tb.0, tb.1))
            }
            Opcode::Band => {
                // x & mask with a non-negative constant mask. AND
                // cannot increase a non-negative operand, so when the
                // other side's range is known non-negative the result
                // is bounded by BOTH halves: min(hi(x), mask). This is
                // what lets a byte proven < 128 decide the UTF-8
                // continuation probe `(b & 192) != 128` — [0,127]
                // against 128 is disjoint where [0,192] is not.
                let (c0, c1) = (
                    analysis::const_int(self.f, self.f.vpool.at(args, 0)),
                    analysis::const_int(self.f, self.f.vpool.at(args, 1)),
                );
                let (mask, other_ix) = match (c0, c1) {
                    (Some(m), _) => (Some(m), 1),
                    (_, Some(m)) => (Some(m), 0),
                    _ => (None, 0),
                };
                match mask {
                    Some(m) if m >= 0 => {
                        let hi = ar(self, other_ix)
                            .filter(|r| r.0 >= 0)
                            .map(|r| r.1.min(m as i128))
                            .unwrap_or(m as i128);
                        (0, hi)
                    }
                    _ => tb,
                }
            }
            // A logical shift reads its operand as UNSIGNED bits
            // (wolf-lang#600): `x >> s` lies in [0, (2^bits - 1) >> s],
            // whatever x's signed range says. `tb` is the SIGNED bound
            // pair of the width, and `tb.1 >> s` halved the true maximum
            // — `a >> 63` was [0, 0], so `a >> 63 == 1` was deleted. The
            // bound reads no operand range, as before: `selfbound` admits
            // Lshr on exactly that promise.
            Opcode::Lshr => match analysis::const_int(self.f, self.f.vpool.at(args, 1)) {
                Some(sh) if sh > 0 => {
                    let bits = self.view.types.int_bits(self.f.value_ty(v)).unwrap_or(64);
                    let sh = (sh as u32) & (bits - 1);
                    if sh == 0 {
                        tb
                    } else {
                        (0, ((1i128 << bits) - 1) >> sh)
                    }
                }
                _ => tb,
            },
            Opcode::Sext => ar(self, 0).unwrap_or(tb),
            Opcode::Zext => {
                let Some(a) = ar(self, 0) else { return tb };
                if a.0 >= 0 {
                    a
                } else {
                    let sbits = self
                        .view
                        .types
                        .int_bits(self.f.value_ty(self.f.vpool.at(args, 0)))
                        .unwrap_or(64);
                    (0, (1i128 << sbits) - 1)
                }
            }
            Opcode::Itrunc => {
                let Some(a) = ar(self, 0) else { return tb };
                if a.0 >= tb.0 && a.1 <= tb.1 { a } else { tb }
            }
            _ => tb,
        }
    }

    /// Range of `v` as observed inside `block`: def range intersected
    /// with every π refinement on the dominator chain.
    fn range_at(&mut self, v: Value, block: Block) -> Option<Range> {
        let r = self.def_range(v)?;
        let p = self.chain_pi(v, block);
        Some((r.0.max(p.0), r.1.min(p.1)))
    }

    /// The π-ONLY view of `v` inside `block`: type bounds intersected
    /// with the refinements on `block`'s dominator chain, without ever
    /// consulting `v`'s own definition.
    ///
    /// [`Self::trip_bound`] needs exactly this. The upper bound it
    /// wants is the loop guard's, and asking [`Self::range_at`] for it
    /// would recurse into the induction variable's definition — whose
    /// own range is one of the things the trip bound is computed FOR.
    /// The cycle guard would answer that query with type bounds and
    /// then memoize the answer, so the ordering of the first query
    /// would decide the precision of every later one.
    fn pi_at(&mut self, v: Value, block: Block) -> Option<Range> {
        let r = match self.hypo.get(&v) {
            Some(&h) => {
                if self.track_taint {
                    self.taint = true;
                }
                h
            }
            None => type_bounds(self, v)?,
        };
        let p = self.chain_pi(v, block);
        Some((r.0.max(p.0), r.1.min(p.1)))
    }

    /// Every π refinement of `v` on `block`'s dominator chain,
    /// intersected (the whole range when there are none). The walk stops
    /// at a memoized block, at `v`'s defining block (no entry for `v`
    /// sits above it, see [`Self::stray`]), or at the root; every
    /// complete block it passes is memoized on the way down.
    fn chain_pi(&mut self, v: Value, block: Block) -> Range {
        if !self.has_pi.get(v.index()).copied().unwrap_or(false) {
            if self.oracle {
                assert_eq!(
                    (i128::MIN, i128::MAX),
                    self.chain_pi_walk(v, block),
                    "rangeopt: has_pi missed a π entry for {v:?} at {block:?}"
                );
            }
            return (i128::MIN, i128::MAX);
        }
        let stop = if self.stray.contains(&v) {
            None
        } else {
            self.def_block(v)
        };
        let saved_taint = self.taint;
        let mut chain_taint = false;
        let mut path: Vec<Block> = Vec::new();
        let mut acc: Range = (i128::MIN, i128::MAX);
        let mut cur = Some(block);
        while let Some(b) = cur {
            if let Some(&m) = self.cum.get(&(b, v)) {
                if self.track_taint && self.cum_tainted.contains(&(b, v)) {
                    chain_taint = true;
                }
                acc = m;
                break;
            }
            self.work.chain_steps += 1;
            path.push(b);
            if Some(b) == stop {
                break;
            }
            cur = self.doms.idom(b);
        }
        for &b in path.iter().rev() {
            if let Some(&(lo, hi)) = self.pi.get(&(b, v)) {
                if self.track_taint && self.pi_tainted.contains(&(b, v)) {
                    chain_taint = true;
                }
                acc = (acc.0.max(lo), acc.1.min(hi));
            }
            if self.st.rpo_pos_of(b).is_some_and(|p| p <= self.frontier) {
                self.cum.insert((b, v), acc);
                if self.track_taint && chain_taint {
                    self.cum_tainted.insert((b, v));
                }
            }
        }
        self.taint = saved_taint || chain_taint;
        if self.oracle {
            assert_eq!(
                acc,
                self.chain_pi_walk(v, block),
                "rangeopt: the memoized π chain of {v:?} at {block:?} differs from the walk"
            );
        }
        acc
    }

    /// [`Self::chain_pi`] the long way, uncounted: the whole chain to the
    /// root. Oracle mode checks every answer against it.
    fn chain_pi_walk(&self, v: Value, block: Block) -> Range {
        let mut acc: Range = (i128::MIN, i128::MAX);
        let mut cur = Some(block);
        while let Some(b) = cur {
            if let Some(&(lo, hi)) = self.pi.get(&(b, v)) {
                acc = (acc.0.max(lo), acc.1.min(hi));
            }
            cur = self.doms.idom(b);
        }
        acc
    }

    /// The block defining `v`, when it is one the context placed.
    fn def_block(&self, v: Value) -> Option<Block> {
        match self.f.values[v].def {
            ValueDef::Param(b, _) => Some(b),
            ValueDef::Result(inst, _) => self.st.placed(inst),
        }
    }

    /// Is `icmp.cc a, b` decided by a comparison over the SAME pair
    /// that held on the way into `block` (`c7b7f02`)? Walks the dominator
    /// chain, newest first, and stops at the first relation that
    /// decides — a relation that does not decide is no reason to stop
    /// looking at the ones above it.
    fn decide_rel(&mut self, cc: IntCc, a: Value, b: Value, block: Block) -> Option<bool> {
        // Crossing between the signed and unsigned orderings is sound
        // exactly when both operands sit in the non-negative half,
        // where the two agree. The interval channel answers that, and
        // in the shape this exists for it answers YES: `i` is an
        // induction variable from 0, and the very edge that carries
        // `i < n` refines `n` to at least `i`'s floor plus one.
        let mut nonneg: Option<bool> = None;
        // The axioms (what-if guards) hold everywhere; then the real
        // relations over this pair along the dominator chain, newest
        // first.
        let mut known: Vec<(IntCc, Value, Value)> = self.axioms.clone();
        known.extend(self.pair_relations(a, b, block));
        for (kcc, ka, kb) in known {
            let oriented = if (ka, kb) == (a, b) {
                kcc
            } else if (ka, kb) == (b, a) {
                swap_cc(kcc)
            } else {
                continue;
            };
            let (kmask, kdom) = cc_mask(oriented);
            let (qmask, qdom) = cc_mask(cc);
            let same_domain = match (kdom, qdom) {
                (None, _) | (_, None) => true,
                (Some(x), Some(y)) => x == y,
            };
            if !same_domain {
                let both_nonneg = *nonneg.get_or_insert_with(|| {
                    let ra = self.range_at(a, block);
                    let rb = self.range_at(b, block);
                    matches!((ra, rb), (Some(ra), Some(rb)) if ra.0 >= 0 && rb.0 >= 0)
                });
                if !both_nonneg {
                    continue;
                }
            }
            if kmask & !qmask == 0 {
                return Some(true);
            }
            if kmask & qmask == 0 {
                return Some(false);
            }
        }
        None
    }

    /// Is `x + y` an index `off + j` inside a list, by a room test above
    /// `block`? One operand is the offset and the other the counter. With
    /// `0 <= off`, `0 <= limit`, `0 <= j`, `j < n` and `n <= limit - off`,
    /// the subtraction is exact, so `0 <= off + j < limit` over the
    /// mathematical integers: the addition does not overflow, whichever
    /// form it has, and the index is below `limit`. `limit`: the length
    /// asked about, or any (for the overflow check alone).
    fn offset_within(&mut self, x: Value, y: Value, limit: Option<Value>, block: Block) -> bool {
        for (off, j) in [(x, y), (y, x)] {
            let st = self.st;
            for g in st.offset_rooms.get(&off).map_or(&[][..], Vec::as_slice) {
                self.work.rel_steps += 1;
                if limit.is_none_or(|m| m == g.limit)
                    && self.nonneg_at(off, block)
                    && self.nonneg_at(g.limit, block)
                    && self.nonneg_at(j, block)
                    && self.decide_rel(IntCc::Slt, j, g.n, block) == Some(true)
                    && self.decide_rel(IntCc::Sle, g.n, g.room, block) == Some(true)
                {
                    return true;
                }
            }
        }
        false
    }

    fn nonneg_at(&mut self, v: Value, block: Block) -> bool {
        self.range_at(v, block).is_some_and(|r| r.0 >= 0)
    }

    /// [`Self::offset_within`] for a bounds test `off + j <u limit`.
    fn decide_offset(&mut self, cc: IntCc, a: Value, b: Value, block: Block) -> Option<bool> {
        if cc != IntCc::Ult {
            return None;
        }
        let (x, y) = signed_sum(self.f, a)?;
        self.offset_within(x, y, Some(b), block).then_some(true)
    }

    /// Every relation over the pair `{a, b}` on `block`'s dominator chain,
    /// newest block first and each block's in its order: exactly the
    /// relations a walk up the chain meets over this pair, read from the
    /// pair's own blocks (wolf-lang#983). Oracle mode checks every answer
    /// against the walk.
    fn pair_relations(&mut self, a: Value, b: Value, block: Block) -> Vec<(IntCc, Value, Value)> {
        let mut on_chain: Vec<Block> = Vec::new();
        for &x in self
            .pair_rel
            .get(&pair_key(a, b))
            .map_or(&[][..], Vec::as_slice)
        {
            self.work.rel_steps += 1;
            if self.doms.dominates(x, block) {
                on_chain.push(x);
            }
        }
        // Deepest first. Along one chain a deeper block has the higher
        // preorder; the only chain block outside the tree is `block`.
        on_chain.sort_by_key(|&x| std::cmp::Reverse(self.doms.preorder(x).unwrap_or(u32::MAX)));
        let mut out = Vec::new();
        for x in on_chain {
            for &(kcc, ka, kb) in self.rel.get(&x).map_or(&[][..], Vec::as_slice) {
                if (ka, kb) == (a, b) || (ka, kb) == (b, a) {
                    out.push((kcc, ka, kb));
                }
            }
        }
        if self.oracle {
            assert_eq!(
                out,
                self.pair_relations_walk(a, b, block),
                "rangeopt: the indexed relations over {a:?}, {b:?} at {block:?} differ from the walk"
            );
        }
        out
    }

    /// [`Self::pair_relations`] the long way, uncounted.
    fn pair_relations_walk(&self, a: Value, b: Value, block: Block) -> Vec<(IntCc, Value, Value)> {
        let mut out = Vec::new();
        let mut cur = Some(block);
        while let Some(bb) = cur {
            for &(kcc, ka, kb) in self.rel.get(&bb).map_or(&[][..], Vec::as_slice) {
                if (ka, kb) == (a, b) || (ka, kb) == (b, a) {
                    out.push((kcc, ka, kb));
                }
            }
            cur = self.doms.idom(bb);
        }
        out
    }

    /// Record a relation that holds on the way into `at`.
    fn add_rel(&mut self, at: Block, r: (IntCc, Value, Value)) {
        self.rel.entry(at).or_default().push(r);
        let pk = pair_key(r.1, r.2);
        if self.pair_rel_seen.insert((pk, at)) {
            self.pair_rel.entry(pk).or_default().push(at);
        }
        let s1 = self.st.syn_base_of(r.1);
        let s2 = self.st.syn_base_of(r.2);
        if self.base_rel_seen.insert((s1, at)) {
            self.base_rel.entry(s1).or_default().push(at);
        }
        if s2 != s1 {
            if self.base_rel_seen.insert((s2, at)) {
                self.base_rel.entry(s2).or_default().push(at);
            }
            let bpk = pair_key(s1, s2);
            if self.base_pair_rel_seen.insert((bpk, at)) {
                self.base_pair_rel.entry(bpk).or_default().push(at);
            }
        }
    }

    /// The affine generalization (`7935cbd`): decide `a cc b` from known
    /// relations over the same pair of affine BASES, by intervals on
    /// the bases' difference. Uses `base_pair_rel` and the lower-degree
    /// endpoint's `base_rel` so work is O(min(deg(sba), deg(sbb))) instead
    /// of scanning high-degree shared bases or walking the dominator chain.
    fn decide_rel_affine(&mut self, cc: IntCc, a: Value, b: Value, block: Block) -> Option<bool> {
        let (ba, ka) = self.affine_of(a);
        let (bb, kb) = self.affine_of(b);
        if ba == bb {
            return None; // same base: pure arithmetic, the intervals own it
        }
        let qcc = self.signed_view(cc, a, b, block)?;
        let target = kb.checked_sub(ka)?;
        let sba = self.st.syn_base_of(ba);
        let sbb = self.st.syn_base_of(bb);
        // Step 1: direct syntactic-base pair blocks.
        let mut cand_blocks: Vec<Block> = Vec::new();
        if let Some(bs) = self.base_pair_rel.get(&pair_key(sba, sbb)) {
            for &at in bs {
                self.work.rel_steps += 1;
                if self.doms.dominates(at, block) && !cand_blocks.contains(&at) {
                    cand_blocks.push(at);
                }
            }
        }
        // Step 2: expand from the lower-degree endpoint `first_s` to find
        // candidate intermediate syntactic bases `sm`, then look up only
        // `base_pair_rel[(sm, other_s)]`.
        let deg_a = self.base_rel.get(&sba).map_or(0, Vec::len);
        let deg_b = self.base_rel.get(&sbb).map_or(0, Vec::len);
        let (first_s, other_s) = if deg_a <= deg_b {
            (sba, sbb)
        } else {
            (sbb, sba)
        };
        let mut mids: Vec<Value> = Vec::new();
        for &(_, ax, ay) in &self.axioms {
            let sx = self.st.syn_base_of(ax);
            let sy = self.st.syn_base_of(ay);
            if sx == first_s && sy != first_s && sy != other_s && !mids.contains(&sy) {
                mids.push(sy);
            } else if sy == first_s && sx != first_s && sx != other_s && !mids.contains(&sx) {
                mids.push(sx);
            }
        }
        if let Some(bs) = self.base_rel.get(&first_s) {
            for &at in bs {
                self.work.rel_steps += 1;
                if !self.doms.dominates(at, block) {
                    continue;
                }
                if !cand_blocks.contains(&at) {
                    cand_blocks.push(at);
                }
                if let Some(rs) = self.rel.get(&at) {
                    for &(_, rx, ry) in rs {
                        let sx = self.st.syn_base_of(rx);
                        let sy = self.st.syn_base_of(ry);
                        if sx == first_s && sy != first_s && sy != other_s && !mids.contains(&sy) {
                            mids.push(sy);
                        } else if sy == first_s
                            && sx != first_s
                            && sx != other_s
                            && !mids.contains(&sx)
                        {
                            mids.push(sx);
                        }
                    }
                }
            }
        }
        for sm in mids {
            if let Some(bs) = self.base_pair_rel.get(&pair_key(sm, other_s)) {
                for &at in bs {
                    self.work.rel_steps += 1;
                    if self.doms.dominates(at, block) && !cand_blocks.contains(&at) {
                        cand_blocks.push(at);
                    }
                }
            }
        }
        let mut knowns: Vec<(IntCc, Value, Value)> = self.axioms.clone();
        for at in cand_blocks {
            if let Some(rs) = self.rel.get(&at) {
                knowns.extend_from_slice(rs);
            }
        }
        let ans = self.eval_affine_knowns(qcc, ba, bb, target, block, &knowns);
        if self.oracle {
            let mut full_knowns: Vec<(IntCc, Value, Value)> = self.axioms.clone();
            let mut cur = Some(block);
            while let Some(at) = cur {
                if let Some(rs) = self.rel.get(&at) {
                    full_knowns.extend_from_slice(rs);
                }
                cur = self.doms.idom(at);
            }
            let expected = self.eval_affine_knowns(qcc, ba, bb, target, block, &full_knowns);
            assert_eq!(
                ans, expected,
                "rangeopt: base-indexed decide_rel_affine differs from full chain walk"
            );
        }
        ans
    }

    fn eval_affine_knowns(
        &mut self,
        qcc: IntCc,
        ba: Value,
        bb: Value,
        target: i128,
        block: Block,
        knowns: &[(IntCc, Value, Value)],
    ) -> Option<bool> {
        let mut d: Range = (-INF, INF);
        let mut from_ba: Vec<(Value, Range)> = Vec::new();
        let mut to_bb: HashMap<Value, Range> = HashMap::new();
        for &(kcc, x, y) in knowns {
            // Fast syntactic filter before `signed_view` / `affine_of`:
            let sx = self.st.syn_base_of(x);
            let sy = self.st.syn_base_of(y);
            let sba = self.st.syn_base_of(ba);
            let sbb = self.st.syn_base_of(bb);
            if sx != sba && sx != sbb && sy != sba && sy != sbb {
                continue;
            }
            let Some(kcc) = self.signed_view(kcc, x, y, block) else {
                continue;
            };
            let (bx, kx) = self.affine_of(x);
            let (by, ky) = self.affine_of(y);
            if bx == by {
                continue;
            }
            if bx != ba && bx != bb && by != ba && by != bb {
                continue;
            }
            let Some(c) = ky.checked_sub(kx) else {
                continue;
            };
            let Some(iv) = diff_interval(kcc, c) else {
                continue;
            };
            // Direct edge over (ba, bb).
            if (bx, by) == (ba, bb) {
                d = (d.0.max(iv.0), d.1.min(iv.1));
                if d.0 > d.1 {
                    return None;
                }
            } else if (by, bx) == (ba, bb) {
                d = (d.0.max(-iv.1), d.1.min(-iv.0));
                if d.0 > d.1 {
                    return None;
                }
            } else if bx == ba {
                from_ba.push((by, iv));
            } else if by == ba {
                from_ba.push((bx, (-iv.1, -iv.0)));
            } else if by == bb {
                let e = to_bb.entry(bx).or_insert((-INF, INF));
                e.0 = e.0.max(iv.0);
                e.1 = e.1.min(iv.1);
            } else if bx == bb {
                let e = to_bb.entry(by).or_insert((-INF, INF));
                e.0 = e.0.max(-iv.1);
                e.1 = e.1.min(-iv.0);
            }
        }
        // Difference-bound 1-hop step (#98): d(ba, bb) = d(ba, bm) + d(bm, bb).
        // Interval addition, each link individually signed-viewed above.
        // Deliberately bounded at a single hop: the stencil class needs
        // exactly one, and a closure that grows becomes a solver this pass
        // must not be.
        for (bm, first) in from_ba {
            let Some(&second) = to_bb.get(&bm) else {
                continue;
            };
            let sum = (first.0 + second.0, first.1 + second.1);
            d = (d.0.max(sum.0), d.1.min(sum.1));
            if d.0 > d.1 {
                return None; // contradiction: claim nothing, ever
            }
        }
        decide_cc(qcc, d, (target, target))
    }

    /// `cc` read in the SIGNED ordering, or `None` when it cannot be:
    /// an unsigned condition agrees with the signed one exactly on the
    /// non-negative half, and that is what the interval channel is
    /// asked for here.
    fn signed_view(&mut self, cc: IntCc, a: Value, b: Value, block: Block) -> Option<IntCc> {
        let signed = match cc {
            IntCc::Ult => IntCc::Slt,
            IntCc::Ule => IntCc::Sle,
            IntCc::Ugt => IntCc::Sgt,
            IntCc::Uge => IntCc::Sge,
            other => return Some(other),
        };
        let ra = self.range_at(a, block)?;
        let rb = self.range_at(b, block)?;
        (ra.0 >= 0 && rb.0 >= 0).then_some(signed)
    }
}

/// An unordered pair of values, as a map key.
fn pair_key(a: Value, b: Value) -> (Value, Value) {
    if a <= b { (a, b) } else { (b, a) }
}

/// The interval a relation `d CC c` pins on `d` (signed conditions
/// only — [`RangeCx::signed_view`] is the gate).
fn diff_interval(cc: IntCc, c: i128) -> Option<Range> {
    Some(match cc {
        IntCc::Slt => (-INF, c - 1),
        IntCc::Sle => (-INF, c),
        IntCc::Sgt => (c + 1, INF),
        IntCc::Sge => (c, INF),
        IntCc::Eq => (c, c),
        // `!=` admits two intervals; an interval domain cannot hold it.
        _ => return None,
    })
}

// ---------------------------------------------- the ordering algebra ----

const ORD_LT: u8 = 1;
const ORD_EQ: u8 = 2;
const ORD_GT: u8 = 4;

/// The outcomes a condition admits, and the ordering it reads them
/// in (`None` for equality, which both orderings agree on).
fn cc_mask(cc: IntCc) -> (u8, Option<bool>) {
    match cc {
        IntCc::Eq => (ORD_EQ, None),
        IntCc::Ne => (ORD_LT | ORD_GT, None),
        IntCc::Slt => (ORD_LT, Some(true)),
        IntCc::Sle => (ORD_LT | ORD_EQ, Some(true)),
        IntCc::Sgt => (ORD_GT, Some(true)),
        IntCc::Sge => (ORD_GT | ORD_EQ, Some(true)),
        IntCc::Ult => (ORD_LT, Some(false)),
        IntCc::Ule => (ORD_LT | ORD_EQ, Some(false)),
        IntCc::Ugt => (ORD_GT, Some(false)),
        IntCc::Uge => (ORD_GT | ORD_EQ, Some(false)),
    }
}

/// The same condition read with its operands exchanged.
fn swap_cc(cc: IntCc) -> IntCc {
    match cc {
        IntCc::Eq => IntCc::Eq,
        IntCc::Ne => IntCc::Ne,
        IntCc::Slt => IntCc::Sgt,
        IntCc::Sle => IntCc::Sge,
        IntCc::Sgt => IntCc::Slt,
        IntCc::Sge => IntCc::Sle,
        IntCc::Ult => IntCc::Ugt,
        IntCc::Ule => IntCc::Uge,
        IntCc::Ugt => IntCc::Ult,
        IntCc::Uge => IntCc::Ule,
    }
}

/// Is this `br` the guard of a bounds check — the false arm being a
/// block that does nothing but `trap.bounds`? Structural, so it stays
/// true however the check was spelled.
fn bounds_guard(f: &Function, inst: Inst) -> bool {
    let Aux::Br(_, e) = f.insts[inst].aux else {
        return false;
    };
    let insts = &f.blocks[e.block].insts;
    match insts.first() {
        Some(&i) => matches!(
            (f.insts[i].op, f.insts[i].aux),
            (Opcode::Trap, Aux::Trap(crate::ops::TrapKind::Bounds))
        ),
        None => false,
    }
}

// ----------------------------------------------------- elimination ----

fn overflow_candidate(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::IaddChk
            | Opcode::IsubChk
            | Opcode::ImulChk
            | Opcode::UaddChk
            | Opcode::UsubChk
            | Opcode::UmulChk
    )
}

fn wrap_form(op: Opcode) -> Opcode {
    match op {
        Opcode::IaddChk | Opcode::UaddChk => Opcode::IaddWrap,
        Opcode::IsubChk | Opcode::UsubChk => Opcode::IsubWrap,
        Opcode::ImulChk | Opcode::UmulChk => Opcode::ImulWrap,
        other => other,
    }
}

/// The operands of `v` when a signed addition defines it.
fn signed_sum(f: &Function, v: Value) -> Option<(Value, Value)> {
    let inst = analysis::def_inst(f, v)?;
    let args = f.insts[inst].args;
    matches!(f.insts[inst].op, Opcode::IaddChk | Opcode::IaddWrap)
        .then(|| (f.vpool.at(args, 0), f.vpool.at(args, 1)))
}

/// Is the check provably trap-free given operand ranges at its block?
fn provable(cx: &mut RangeCx, view: &ModView, f: &Function, inst: Inst, b: Block) -> bool {
    let op = f.insts[inst].op;
    let args = f.insts[inst].args;
    let res = f.vpool.at(f.insts[inst].results, 0);
    let Some((tlo, thi)) = view.types.int_bounds(f.value_ty(res)) else {
        return false;
    };
    let bits = view.types.int_bits(f.value_ty(res)).unwrap_or(64);
    let umax: i128 = if bits >= 64 {
        u64::MAX as i128
    } else {
        (1i128 << bits) - 1
    };
    let (Some(a), Some(bb)) = (
        cx.range_at(f.vpool.at(args, 0), b),
        cx.range_at(f.vpool.at(args, 1), b),
    ) else {
        return false;
    };
    match op {
        Opcode::IaddChk => {
            (a.0 + bb.0 >= tlo && a.1 + bb.1 <= thi)
                || cx.offset_within(f.vpool.at(args, 0), f.vpool.at(args, 1), None, b)
        }
        Opcode::IsubChk => a.0 - bb.1 >= tlo && a.1 - bb.0 <= thi,
        Opcode::ImulChk => {
            let c = [a.0 * bb.0, a.0 * bb.1, a.1 * bb.0, a.1 * bb.1];
            c.iter().all(|&x| x >= tlo && x <= thi)
        }
        // Unsigned: the signed ranges must pin both operands into the
        // non-negative half so signed and unsigned agree, then the
        // unsigned bound is checked.
        Opcode::UaddChk => a.0 >= 0 && bb.0 >= 0 && a.1 + bb.1 <= umax,
        Opcode::UsubChk => a.0 >= 0 && bb.0 >= 0 && a.0 >= bb.1,
        Opcode::UmulChk => a.0 >= 0 && bb.0 >= 0 && a.1 * bb.1 <= umax,
        _ => false,
    }
}

/// The relation a just-proven check rewrite establishes (`a3f537f`): with
/// no overflow possible, `x + y` is EXACT, so a sign on one operand's
/// range orders the result against the other operand.
fn record_rewrite_relation(cx: &mut RangeCx, f: &Function, inst: Inst, b: Block) {
    let op = f.insts[inst].op;
    let args = f.insts[inst].args;
    let res = f.vpool.at(f.insts[inst].results, 0);
    let (x, y) = (f.vpool.at(args, 0), f.vpool.at(args, 1));
    let mut out: Vec<(IntCc, Value, Value)> = Vec::new();
    let sign_at = |cx: &mut RangeCx, v: Value| -> Option<std::cmp::Ordering> {
        let r = cx.range_at(v, b)?;
        if r.0 >= 0 {
            Some(std::cmp::Ordering::Greater)
        } else if r.1 <= 0 {
            Some(std::cmp::Ordering::Less)
        } else {
            None
        }
    };
    match op {
        Opcode::IaddChk | Opcode::UaddChk => {
            match sign_at(cx, y) {
                Some(std::cmp::Ordering::Greater) => out.push((IntCc::Sge, res, x)),
                Some(std::cmp::Ordering::Less) => out.push((IntCc::Sle, res, x)),
                _ => {}
            }
            match sign_at(cx, x) {
                Some(std::cmp::Ordering::Greater) => out.push((IntCc::Sge, res, y)),
                Some(std::cmp::Ordering::Less) => out.push((IntCc::Sle, res, y)),
                _ => {}
            }
        }
        Opcode::IsubChk | Opcode::UsubChk => match sign_at(cx, y) {
            Some(std::cmp::Ordering::Greater) => out.push((IntCc::Sle, res, x)),
            Some(std::cmp::Ordering::Less) => out.push((IntCc::Sge, res, x)),
            _ => {}
        },
        _ => {}
    }
    if !out.is_empty() {
        for r in out {
            cx.add_rel(b, r);
        }
    }
}

/// One elimination round. Returns (changed, unproven candidates in
/// call-free innermost loops → slot for their future clone twin, snapshot).
fn eliminate_round(
    f: &mut Function,
    view: &ModView,
    stats: &mut OptStats,
    count_metrics: bool,
) -> (bool, HashMap<Inst, Option<Inst>>, RoundSnap) {
    let cfg = analysis::cfg(f);
    let doms = analysis::dominators(&cfg);
    let loops = analysis::loops(f, &cfg, &doms);
    let st = StaticCx::new(f, view, &cfg);
    let mut cx = RangeCx::new(f, view, &doms, &st);
    let mut rewrites: Vec<Inst> = Vec::new();
    let mut branch_jmps: Vec<(Inst, bool)> = Vec::new();
    let mut remaining: HashMap<Inst, Option<Inst>> = HashMap::new();
    for &b in &cfg.rpo {
        let in_loop = loops.depth(b) > 0;
        for &inst in &f.blocks[b].insts {
            let op = f.insts[inst].op;
            if overflow_candidate(op) {
                let ok = provable(&mut cx, view, f, inst, b);
                if count_metrics && in_loop {
                    stats.loop_checks_seen += 1;
                }
                if ok {
                    rewrites.push(inst);
                    // The proof just made is a RELATION the branch
                    // folder can spend (`a3f537f`, d2's skeleton): a
                    // no-overflow `x + y` with `y >= 0` is EXACTLY
                    // `result >= x` — recorded where later
                    // comparisons in dominated positions will walk.
                    // Keyed on the proof, never the opcode: a user's
                    // `wrapping[T]` op minted the same wrap form and
                    // proves nothing (the wrap-form hole; this
                    // records only what `provable` established).
                    record_rewrite_relation(&mut cx, f, inst, b);
                    if count_metrics && in_loop {
                        stats.loop_checks_eliminated += 1;
                    }
                } else if in_loop {
                    remaining.insert(inst, None);
                }
            } else if op == Opcode::Br {
                // Range-decided branches: the dominating comparison
                // proves this one.
                let is_bounds = bounds_guard(f, inst);
                if count_metrics && is_bounds {
                    stats.bounds_checks_seen += 1;
                }
                let cond = f.vpool.at(f.insts[inst].args, 0);
                if let Some(ci) = analysis::def_inst(f, cond)
                    && f.insts[ci].op == Opcode::Icmp
                    && let Aux::IntCc(cc) = f.insts[ci].aux
                {
                    let cargs = f.insts[ci].args;
                    let (x, y) = (f.vpool.at(cargs, 0), f.vpool.at(cargs, 1));
                    let by_range = match (cx.range_at(x, b), cx.range_at(y, b)) {
                        (Some(ra), Some(rb)) => decide_cc(cc, ra, rb),
                        _ => None,
                    };
                    // Intervals first (cheap, and they subsume the
                    // relational answer when they can give one), then
                    // the relation over the same pair, then the same
                    // relation read through affine offsets (`7935cbd`).
                    let decided = by_range
                        .or_else(|| cx.decide_rel(cc, x, y, b))
                        .or_else(|| cx.decide_rel_affine(cc, x, y, b))
                        .or_else(|| cx.decide_offset(cc, x, y, b));
                    if let Some(decided) = decided {
                        branch_jmps.push((inst, decided));
                        if count_metrics && is_bounds && decided {
                            stats.bounds_checks_eliminated += 1;
                        }
                    } else if in_loop && is_bounds {
                        // An undecided bounds guard in a loop is a
                        // versioning candidate (#98): the guard it
                        // wants is a relation between two loop-
                        // invariant values, and version_one can ASK
                        // for that relation at the loop's door.
                        remaining.insert(inst, None);
                    }
                }
            }
        }
    }
    cx.work.add_to(stats);
    let changed = !rewrites.is_empty() || !branch_jmps.is_empty();
    for inst in rewrites {
        let op = f.insts[inst].op;
        f.insts[inst].op = wrap_form(op);
        stats.checks_rewritten += 1;
    }
    for (inst, taken) in branch_jmps {
        let Aux::Br(t, e) = f.insts[inst].aux else {
            continue;
        };
        let edge = if taken { t } else { e };
        let empty = f.vpool.intern(&[]);
        let data = &mut f.insts[inst];
        data.op = Opcode::Jmp;
        data.args = empty;
        data.aux = Aux::Jump(edge);
        stats.branch_folds += 1;
    }
    (
        changed,
        remaining,
        RoundSnap {
            cfg,
            doms,
            loops,
            st,
        },
    )
}

/// Ranges decide a comparison when the intervals are disjoint or
/// nested appropriately.
fn decide_cc(cc: IntCc, a: Range, b: Range) -> Option<bool> {
    let signed = |lt: bool| -> Option<bool> {
        if a.1 < b.0 {
            Some(lt)
        } else if a.0 >= b.1 && !lt && a.0 > b.1 {
            Some(!lt)
        } else {
            None
        }
    };
    match cc {
        IntCc::Slt => {
            if a.1 < b.0 {
                Some(true)
            } else if a.0 >= b.1 {
                Some(false)
            } else {
                None
            }
        }
        IntCc::Sle => {
            if a.1 <= b.0 {
                Some(true)
            } else if a.0 > b.1 {
                Some(false)
            } else {
                None
            }
        }
        IntCc::Sgt => decide_cc(IntCc::Slt, b, a),
        IntCc::Sge => decide_cc(IntCc::Sle, b, a),
        IntCc::Eq => {
            if a.0 == a.1 && b.0 == b.1 && a.0 == b.0 {
                Some(true)
            } else if a.1 < b.0 || b.1 < a.0 {
                Some(false)
            } else {
                None
            }
        }
        IntCc::Ne => decide_cc(IntCc::Eq, a, b).map(|x| !x),
        // Unsigned versions: only when both are known non-negative.
        IntCc::Ult if a.0 >= 0 && b.0 >= 0 => decide_cc(IntCc::Slt, a, b),
        IntCc::Ule if a.0 >= 0 && b.0 >= 0 => decide_cc(IntCc::Sle, a, b),
        IntCc::Ugt if a.0 >= 0 && b.0 >= 0 => decide_cc(IntCc::Sgt, a, b),
        IntCc::Uge if a.0 >= 0 && b.0 >= 0 => decide_cc(IntCc::Sge, a, b),
        _ => {
            let _ = signed;
            None
        }
    }
}

// ------------------------------------------------------ versioning ----

/// Doc anchor for the metric (referenced from the crate root).
pub const HOT_LOOP_NOTE: &str = "hot-loop overflow checks: eliminated / seen, the acceptance rate";

/// Demand-driven loop versioning (amendment 3). For each innermost,
/// call-free, single-entry, single-exit-target loop with unproven
/// checks: derive a bound K on the loop-invariant guard limit `n`
/// such that `n <= K` makes the checks provable, clone the loop
/// behind an `icmp.sle n, K` guard, and let the next elimination
/// round prove the fast copy (the guard is an ordinary dominating
/// branch — the π machinery needs nothing new). Returns
/// (original candidate, fast twin) pairs for metric accounting.
///
/// Block-parameter SSA gives loop-closed form for free: live-outs
/// flow through the exit target's parameters, and the clone's exit
/// edges feed the same parameters. Loops with any other out-of-loop
/// use of a loop-defined value are rejected. Loops containing calls
/// never version (schedule points, spec/07 — spawn edges included).
fn version_loops(
    f: &mut Function,
    view: &ModView,
    th: &Thresholds,
    stats: &mut OptStats,
    remaining: &HashMap<Inst, Option<Inst>>,
    reuse: Option<RoundSnap>,
) -> Vec<(Inst, Inst)> {
    if remaining.is_empty() {
        return Vec::new();
    }
    let RoundSnap {
        cfg,
        doms,
        loops,
        st,
    } = match reuse {
        Some(snap) => snap,
        None => {
            let cfg = analysis::cfg(f);
            let doms = analysis::dominators(&cfg);
            let loops = analysis::loops(f, &cfg, &doms);
            let st = StaticCx::new(f, view, &cfg);
            RoundSnap {
                cfg,
                doms,
                loops,
                st,
            }
        }
    };
    let mut twins: Vec<(Inst, Inst)> = Vec::new();
    // Innermost loops: contain no other loop's header besides their own.
    // `analysis::loops` merges back-edges by header, so every loop has a
    // unique header block; indexing header -> block count checks each
    // loop in O(|l.blocks|) instead of scanning all N loop headers.
    let mut header_size = vec![u32::MAX; f.blocks.len()];
    for l in &loops.loops {
        let hi = l.header.index();
        header_size[hi] = header_size[hi].min(l.blocks.len() as u32);
    }
    let mut plans: Vec<(usize, Vec<Inst>)> = Vec::new();
    for (li, l) in loops.loops.iter().enumerate() {
        let l_len = l.blocks.len() as u32;
        let mut innermost = true;
        for &b in &l.blocks {
            if b == l.header {
                continue;
            }
            stats.range_header_checks += 1;
            if header_size[b.index()] < l_len {
                innermost = false;
                break;
            }
        }
        if !innermost {
            continue;
        }
        let size: usize = l.blocks.iter().map(|&b| f.blocks[b].insts.len()).sum();
        if size as u32 > th.version_max_insts {
            continue;
        }
        let cands: Vec<Inst> = l
            .blocks
            .iter()
            .flat_map(|&b| f.blocks[b].insts.iter().copied())
            .filter(|i| remaining.contains_key(i))
            .collect();
        if (cands.len() as u32) < th.version_min_checks {
            continue;
        }
        // Call-free (schedule-point conservatism).
        let has_call = l
            .blocks
            .iter()
            .any(|&b| f.blocks[b].insts.iter().any(|&i| f.insts[i].op.is_call()));
        if has_call {
            continue;
        }
        // Root-free (wolf-lang#425). The clone copies every instruction
        // with its result types, so a token ROOT inside the loop (the
        // `region.foreign` an inlined callee mints at its call site, a
        // `region.new`, a `stack.alloc`) would come out twice for one
        // region, and `[region-root]` rightly refuses two roots. The
        // twin cannot share the original: the original sits in the slow
        // copy and dominates nothing in the fast one. Such a loop keeps
        // its checks; before this it did not compile at all.
        let has_root = l.blocks.iter().any(|&b| {
            f.blocks[b].insts.iter().any(|&i| {
                matches!(
                    f.insts[i].op,
                    Opcode::RegionForeign | Opcode::RegionNew | Opcode::StackAlloc
                )
            })
        });
        if has_root {
            continue;
        }
        plans.push((li, cands));
    }
    stats.range_max_candidates = stats.range_max_candidates.max(plans.len());
    // Spec A.6.1's cap on candidates per function (wolf-lang#983): each
    // candidate runs what-ifs of its own over the branches that can reach
    // its loop, so the round's work still grows with candidates times that
    // region. Past the cap, loops keep their checks: the earliest
    // candidates, in the loop analysis's order, are the ones versioned.
    // Every candidate left out is counted.
    let cap = th.version_max_candidates as usize;
    if plans.len() > cap {
        stats.range_cap_hits += plans.len() - cap;
        plans.truncate(cap);
    }
    for (li, cands) in plans {
        let l = &loops.loops[li];
        if let Some((pairs, minted)) = version_one(f, view, &cfg, &doms, &st, l, &cands, stats) {
            stats.loops_versioned += 1;
            stats.noalias_guards += minted;
            twins.extend(pairs);
        }
    }
    twins
}

/// One buffer pair the overlap guard separates (`62da7cf`): the loop
/// writes one container chain and reads another, with each buffer's
/// header — and therefore its len — loop-invariant at version time.
struct OverlapPair {
    write_base: Value,
    write_len: Value,
    write_scale: u64,
    read_base: Value,
    read_len: Value,
    read_scale: u64,
}

/// `62da7cf`: detect the two-chain read/write shape the overlap guard can
/// version. Fail-closed on everything the shape does not pin:
///
/// - every Buffer-role access in the loop must classify as
///   `ptr.off(base, idx, scale)` with `base` the result of a
///   Header-role load whose address is defined outside the loop (an
///   unclassifiable access laundering a pointer means no plan);
/// - no in-loop store outside the classified buffers (a header store
///   — a push, a len update — would move the extent under the guard);
/// - exactly one written base; up to two (write, read) pairs — more
///   is a widening decision for a future sprint;
/// - per base, one access scale, and a len read STRUCTURALLY: the
///   outside-the-loop `load.i64` off the same header at the smallest
///   constant field offset — the same len every lowered bounds check
///   guards this container's accesses against. The extent needs no
///   per-access re-proof: safe-tier lowering confines every container
///   access to `idx <u len` (the check either still runs on the fast
///   path or was folded because the compiler PROVED it), so
///   `[base, base + len·scale)` covers every access by construction.
///   That invariant is the mint's semantic ground (custody: the
///   verifier audits shape; hand-written WIR owns its claims exactly
///   as it already does for theorem tags).
/// - the len VALUE the extent is built from is one of those loads that
///   holds the len CURRENT at the loop entry (#146): its block
///   dominates the preheader `ph` (the guard chain is spliced after
///   `ph`, so anything else is a dominance break the verifier refuses),
///   and no path from the load to the end of `ph` crosses an
///   instruction that could move a header field — a store under any
///   role but Buffer, a call, or any other token-consuming op
///   ([`header_kill`]). Trunk before wolf-lang#388 took the FIRST such load in
///   layout order. A load inside an earlier loop's branch (#146's
///   in-place `push`) broke dominance and ICE'd; a load ABOVE an
///   in-place grow dominates, reads the stale len, and an extent built
///   from a stale 0 passes the overlap guard on a totally aliased pair.
///   Only the field OFFSET is chosen across every load; the value is
///   chosen among the current ones, so a current load of a different
///   field never stands in for a stale len. No current load: no plan.
fn overlap_pairs(
    f: &Function,
    view: &ModView,
    l: &analysis::NaturalLoop,
    ph: Block,
) -> Option<Vec<OverlapPair>> {
    use super::memopt::{foreign_roles, token_role};
    use crate::ops::ForeignRole;
    let foreign = foreign_roles(f, view);
    // The CURRENT graph (version_one's rule, #142): an earlier version
    // in this round may have minted blocks the caller's snapshot lacks.
    let cur = analysis::cfg(f);
    let cdoms = analysis::dominators(&cur);
    let mut in_loop_inst = vec![false; f.insts.len()];
    for &b in &l.blocks {
        for &i in &f.blocks[b].insts {
            in_loop_inst[i.index()] = true;
        }
    }
    let defined_in_loop = |v: Value| -> bool {
        match f.values[v].def {
            ValueDef::Param(b, _) => l.blocks.contains(&b),
            ValueDef::Result(i, _) => in_loop_inst.get(i.index()).copied().unwrap_or(false),
        }
    };
    // Classify every in-loop access; reject the loop on any store the
    // classification does not cover.
    let mut reads: Vec<(Value, u64)> = Vec::new();
    let mut writes: Vec<(Value, u64)> = Vec::new();
    for &b in &l.blocks {
        for &inst in &f.blocks[b].insts {
            let data = f.insts[inst];
            let (addr, tok, is_store) = match data.op {
                Opcode::Load => {
                    let a = f.vpool.get(data.args);
                    (a[0], *a.get(1)?, false)
                }
                Opcode::Store => {
                    let a = f.vpool.get(data.args);
                    (a[1], *a.get(2)?, true)
                }
                _ => continue,
            };
            let role = token_role(f, view, &foreign, tok);
            if !matches!(role, Some(ForeignRole::Buffer)) {
                if is_store {
                    // A non-buffer in-loop store could move a header
                    // field the guard's extent was read from.
                    return None;
                }
                continue;
            }
            let ValueDef::Result(ai, 0) = f.values[addr].def else {
                return None;
            };
            if f.insts[ai].op != Opcode::PtrOff {
                return None;
            }
            let aargs = f.vpool.get(f.insts[ai].args);
            let base = aargs[0];
            let Aux::Scale(scale) = f.insts[ai].aux else {
                return None;
            };
            if defined_in_loop(base) {
                return None;
            }
            if is_store {
                writes.push((base, scale));
            } else {
                reads.push((base, scale));
            }
        }
    }
    if writes.is_empty() || reads.is_empty() {
        return None;
    }
    // Per base: the defining Header-role load names the header; the
    // header's smallest-constant-offset outside-the-loop `load.i64`
    // names the len.
    let base_len = |base: Value| -> Option<Value> {
        let ValueDef::Result(bi, 0) = f.values[base].def else {
            return None;
        };
        if f.insts[bi].op != Opcode::Load {
            return None;
        }
        let bargs = f.vpool.get(f.insts[bi].args);
        let (hdr, btok) = (bargs[0], *bargs.get(1)?);
        if !matches!(
            token_role(f, view, &foreign, btok),
            Some(ForeignRole::Header)
        ) {
            return None;
        }
        if defined_in_loop(hdr) || defined_in_loop(base) {
            return None;
        }
        // (k, the load, its block) for every len-shaped load outside
        // the loop; the offset is fixed across all of them, the value
        // only among the current ones (#146).
        let mut lens: Vec<(i64, Inst, Value, Block)> = Vec::new();
        for &lb in &f.layout {
            if l.blocks.contains(&lb) {
                continue;
            }
            for &li in &f.blocks[lb].insts {
                let ld = f.insts[li];
                if ld.op != Opcode::Load {
                    continue;
                }
                let largs = f.vpool.get(ld.args);
                let Some(&ltok) = largs.get(1) else { continue };
                if !matches!(
                    token_role(f, view, &foreign, ltok),
                    Some(ForeignRole::Header)
                ) {
                    continue;
                }
                let lres = f.vpool.get(ld.results)[0];
                if f.value_ty(lres) != crate::types::I64 {
                    continue;
                }
                let ValueDef::Result(pi, 0) = f.values[largs[0]].def else {
                    continue;
                };
                if f.insts[pi].op != Opcode::PtrOff {
                    continue;
                }
                let pargs = f.vpool.get(f.insts[pi].args);
                if pargs[0] != hdr {
                    continue;
                }
                let ValueDef::Result(ki, 0) = f.values[pargs[1]].def else {
                    continue;
                };
                if f.insts[ki].op != Opcode::Iconst {
                    continue;
                }
                let Aux::Int(k) = f.insts[ki].aux else {
                    continue;
                };
                if k <= 0 {
                    continue;
                }
                lens.push((k, li, lres, lb));
            }
        }
        let kmin = lens.iter().map(|&(k, ..)| k).min()?;
        lens.iter()
            .find(|&&(k, li, _, lb)| {
                k == kmin && len_is_current(f, view, &foreign, &cur, &cdoms, li, lb, ph)
            })
            .map(|&(_, _, v, _)| v)
    };
    let coherent = |accs: &[(Value, u64)], base: Value| -> Option<u64> {
        let mut found: Option<u64> = None;
        for &(b, sc) in accs {
            if b != base {
                continue;
            }
            match found {
                None => found = Some(sc),
                Some(fs) if fs == sc => {}
                _ => return None,
            }
        }
        found
    };
    let wbase = writes[0].0;
    if writes.iter().any(|&(b, _)| b != wbase) {
        return None;
    }
    let wscale = coherent(&writes, wbase)?;
    let wlen = base_len(wbase)?;
    // One base per LIST, not per value: two blocks of the loop that each
    // touch a list load its buffer pointer apart, and licm hoists both
    // loads here before anything merges them (wolf-lang#1188). A second
    // pointer to the written list is that list (wolf-lang#1455: a guard
    // of a buffer against itself never passes), and a second pointer to a
    // read list repeats its pair. Either is left out, and keeps no claim.
    let mut rbases: Vec<Value> = Vec::new();
    for &(b, _) in &reads {
        if !same_buffer(f, b, wbase) && !rbases.iter().any(|&r| same_buffer(f, b, r)) {
            rbases.push(b);
        }
    }
    // The cap: up to two pairs (a2 and daxpy are one each); more is a
    // widening decision for a future sprint.
    if rbases.is_empty() || rbases.len() > 2 {
        return None;
    }
    let mut pairs = Vec::new();
    for rb in rbases {
        let rscale = coherent(&reads, rb)?;
        let rlen = base_len(rb)?;
        pairs.push(OverlapPair {
            write_base: wbase,
            write_len: wlen,
            write_scale: wscale,
            read_base: rb,
            read_len: rlen,
            read_scale: rscale,
        });
    }
    Some(pairs)
}

/// Do `a` and `b` name one buffer: the same value, or loads of the same
/// cell? The address is compared by structure through the ops a header
/// address is built from. Tokens are not compared: the answer only ever
/// withholds a claim, and two loads of one cell are not evidence of two
/// lists whatever ran between them.
fn same_buffer(f: &Function, a: Value, b: Value) -> bool {
    fn same(f: &Function, a: Value, b: Value, depth: u32) -> bool {
        if a == b {
            return true;
        }
        let (Some(ia), Some(ib)) = (analysis::def_inst(f, a), analysis::def_inst(f, b)) else {
            return false;
        };
        let (da, db) = (f.insts[ia], f.insts[ib]);
        if depth == 0 || da.op != db.op || da.aux != db.aux || f.value_ty(a) != f.value_ty(b) {
            return false;
        }
        let (xs, ys) = (f.vpool.get(da.args), f.vpool.get(db.args));
        match da.op {
            Opcode::Iconst => true,
            Opcode::Load => same(f, xs[0], ys[0], depth - 1),
            Opcode::PtrOff => same(f, xs[0], ys[0], depth - 1) && same(f, xs[1], ys[1], depth - 1),
            _ => false,
        }
    }
    same(f, a, b, 16)
}

/// Could `inst` move a container header field? Fail-closed: a store
/// under any role but Buffer, any call, and any other op that consumes
/// an effect token (allocation, rc, region and sync traffic) all count.
/// Loads never do.
fn header_kill(
    f: &Function,
    view: &ModView,
    foreign: &HashMap<u32, crate::ops::ForeignRole>,
    inst: Inst,
) -> bool {
    use super::memopt::token_role;
    use crate::ops::ForeignRole;
    let data = f.insts[inst];
    match data.op {
        Opcode::Load => false,
        Opcode::Store => {
            let tok = f.vpool.get(data.args).get(2).copied();
            !tok.is_some_and(|t| {
                matches!(token_role(f, view, foreign, t), Some(ForeignRole::Buffer))
            })
        }
        op if op.is_call() => true,
        _ => f
            .vpool
            .get(data.args)
            .into_iter()
            .any(|v| view.types.is_token(f.value_ty(v))),
    }
}

/// #146: does the load `li` in block `lb` hold the value CURRENT at the
/// end of the preheader `ph`? It must dominate `ph`, and no instruction
/// on any path from just after it to the end of `ph` may be a
/// [`header_kill`]. The path set is every block reachable from `lb`'s
/// successors without re-entering `lb` that also reaches `ph` without
/// passing `lb` — re-entering `lb` re-executes the load, which is then
/// a fresh read, not this one.
#[allow(
    clippy::too_many_arguments,
    reason = "one predicate over the pass's shared context"
)]
fn len_is_current(
    f: &Function,
    view: &ModView,
    foreign: &HashMap<u32, crate::ops::ForeignRole>,
    cur: &analysis::Cfg,
    cdoms: &Doms,
    li: Inst,
    lb: Block,
    ph: Block,
) -> bool {
    use std::collections::HashSet;
    if !cur.is_reachable(lb) || !cdoms.dominates(lb, ph) {
        return false;
    }
    let insts = &f.blocks[lb].insts;
    let Some(pos) = insts.iter().position(|&i| i == li) else {
        return false;
    };
    if insts[pos + 1..]
        .iter()
        .any(|&i| header_kill(f, view, foreign, i))
    {
        return false;
    }
    if lb == ph {
        return true;
    }
    let mut fwd: HashSet<Block> = HashSet::new();
    let mut work: Vec<Block> = crate::print::successors(f, lb);
    while let Some(b) = work.pop() {
        if b == lb || !fwd.insert(b) {
            continue;
        }
        work.extend(crate::print::successors(f, b));
    }
    let mut back: HashSet<Block> = HashSet::new();
    let mut work: Vec<Block> = vec![ph];
    while let Some(b) = work.pop() {
        if b == lb || !back.insert(b) {
            continue;
        }
        work.extend(cur.preds(b).iter().copied());
    }
    fwd.intersection(&back).all(|&b| {
        !f.blocks[b]
            .insts
            .iter()
            .any(|&i| header_kill(f, view, foreign, i))
    })
}

/// The block holding candidate `c`: the context's placement table, which
/// covers every block of the snapshot the candidates come from, else the
/// first layout block holding it (wolf-lang#983: an O(1) lookup, not a
/// scan of the function per candidate per what-if).
fn placed(cx: &RangeCx, f: &Function, c: Inst) -> Block {
    let found = cx.st.placed(c);
    debug_assert_eq!(
        found.or_else(|| layout_block(f, c)),
        layout_block(f, c),
        "rangeopt: the placement map and the layout disagree on {c:?}"
    );
    found
        .or_else(|| layout_block(f, c))
        .expect("candidate placed")
}

fn layout_block(f: &Function, c: Inst) -> Option<Block> {
    f.layout
        .iter()
        .copied()
        .find(|&bb| f.blocks[bb].insts.contains(&c))
}

/// Every block in `cfg` that can reach any block of `l` (backwards DFS over
/// `cfg.preds`). Closed under dominance, SSA use-def, incoming edges, and
/// single-entry branch predecessors, so no branch outside it can affect any
/// query inside `l`.
fn blocks_reaching_loop(
    cfg: &analysis::Cfg,
    n_blocks: usize,
    l: &analysis::NaturalLoop,
) -> Vec<bool> {
    let mut reaches = vec![false; n_blocks];
    let mut stack: Vec<Block> = Vec::with_capacity(l.blocks.len());
    for &b in &l.blocks {
        if b.index() < n_blocks && !reaches[b.index()] {
            reaches[b.index()] = true;
            stack.push(b);
        }
    }
    while let Some(b) = stack.pop() {
        for &p in cfg.preds(b) {
            if p.index() < n_blocks && !reaches[p.index()] {
                reaches[p.index()] = true;
                stack.push(p);
            }
        }
    }
    reaches
}

/// Version one loop; `None` when a structural precondition fails.
#[allow(
    clippy::too_many_arguments,
    reason = "shared immutable snapshot tables across loop versioning candidates"
)]
fn version_one(
    f: &mut Function,
    view: &ModView,
    cfg: &analysis::Cfg,
    doms: &Doms,
    st: &StaticCx,
    l: &analysis::NaturalLoop,
    cands: &[Inst],
    stats: &mut OptStats,
) -> Option<(Vec<(Inst, Inst)>, usize)> {
    // The CFG as it stands NOW — not the snapshot the plans were made
    // against. version_loops versions several loops in one round, and
    // an earlier version_one minted blocks (guard chain, fast/slow
    // preheaders, the fast clone) the snapshot cannot see. Every
    // STRUCTURAL question below — the header's outside predecessor,
    // the exit's predecessors, which outside blocks use this loop's
    // values — must be asked of the current graph, or a later loop's
    // live-outs (its memory token among them) miss their loop-closed
    // routing and the verifier rightly refuses the result (#142: a
    // dominance break, or the same token consumed twice on one path).
    // `cfg`/`doms`/`st` stay for the RANGE queries only: a matched set
    // over the original blocks, where every candidate lives.
    let cur = analysis::cfg(f);
    // Single entry: one outside predecessor of the header, ending in a
    // plain jmp (the clean guard landing pad).
    let outside: Vec<Block> = cur
        .preds(l.header)
        .iter()
        .copied()
        .filter(|p| !l.blocks.contains(p))
        .collect();
    let [ph] = outside[..] else { return None };
    let &pterm = f.blocks[ph].insts.last()?;
    let Aux::Jump(entry_edge) = f.insts[pterm].aux else {
        return None;
    };
    if entry_edge.block != l.header {
        return None;
    }
    // Loop-shape discipline: ONE exit target, all of whose
    // predecessors are loop blocks.
    let mut in_loop_inst = vec![false; f.insts.len()];
    for &b in &l.blocks {
        for &i in &f.blocks[b].insts {
            in_loop_inst[i.index()] = true;
        }
    }
    let defined_in_loop = |f: &Function, v: Value| -> bool {
        match f.values[v].def {
            ValueDef::Param(b, _) => l.blocks.contains(&b),
            ValueDef::Result(i, _) => in_loop_inst.get(i.index()).copied().unwrap_or(false),
        }
    };
    // A trap target is not an exit: it is a check's own failure arm
    // (no params, no successors), and both copies keep pointing at
    // it. Without this a loop containing a bounds GUARD — a br whose
    // false arm traps — always had two exit targets and never
    // versioned, which is why the K machinery only ever fired for
    // chk ops (they trap in the op, no CFG edge). #98's shape.
    let is_trap_target = |f: &Function, b: Block| -> bool {
        f.blocks[b]
            .insts
            .first()
            .is_some_and(|&i| f.insts[i].op == Opcode::Trap)
    };
    let mut exits: Vec<Block> = Vec::new();
    for &b in &l.blocks {
        let Some(&term) = f.blocks[b].insts.last() else {
            continue;
        };
        let check = |bc: crate::ir::BlockCall, exits: &mut Vec<Block>| {
            if !l.blocks.contains(&bc.block)
                && !is_trap_target(f, bc.block)
                && !exits.contains(&bc.block)
            {
                exits.push(bc.block);
            }
        };
        match f.insts[term].aux {
            Aux::Jump(bc) => check(bc, &mut exits),
            Aux::Br(t, e) => {
                check(t, &mut exits);
                check(e, &mut exits);
            }
            _ => {}
        }
    }
    let [exit_bb] = exits[..] else { return None };
    if cur.preds(exit_bb).iter().any(|p| !l.blocks.contains(p)) {
        return None;
    }
    // Live-outs: loop-defined values used anywhere outside the loop.
    let mut live_out: Vec<Value> = Vec::new();
    for &b in &cur.rpo {
        if l.blocks.contains(&b) {
            continue;
        }
        for &inst in &f.blocks[b].insts {
            let note = |v: Value, lo: &mut Vec<Value>| {
                if defined_in_loop(f, v) && !lo.contains(&v) {
                    lo.push(v);
                }
            };
            for v in f.vpool.iter(f.insts[inst].args) {
                note(v, &mut live_out);
            }
            match f.insts[inst].aux {
                Aux::Jump(bc) => {
                    for v in f.vpool.iter(bc.args) {
                        note(v, &mut live_out);
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for v in f.vpool.iter(bc.args) {
                            note(v, &mut live_out);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    live_out.sort();
    // The invariant limit: the header's own guard comparison, one side
    // defined outside the loop.
    let &hterm = f.blocks[l.header].insts.last()?;
    let Aux::Br(..) = f.insts[hterm].aux else {
        return None;
    };
    let cond = f.vpool.at(f.insts[hterm].args, 0);
    let ci = analysis::def_inst(f, cond)?;
    if f.insts[ci].op != Opcode::Icmp {
        return None;
    }
    let cargs = f.insts[ci].args;
    let n = f.vpool.iter(cargs).find(|&v| !defined_in_loop(f, v))?;
    let n_ty = f.value_ty(n);
    let (tlo, thi) = view.types.int_bounds(n_ty)?;
    // Two candidate classes, two guard mechanisms (#98): overflow
    // checks want a constant bound K on the header limit; bounds
    // guards want a RELATION between the header limit and their own
    // loop-invariant limit.
    let chk_cands: Vec<Inst> = cands
        .iter()
        .copied()
        .filter(|&c| overflow_candidate(f.insts[c].op))
        .collect();
    let bg_cands: Vec<Inst> = cands
        .iter()
        .copied()
        .filter(|&c| !overflow_candidate(f.insts[c].op))
        .collect();
    // Restrict what-if π seeding to blocks that can reach `l` (and targets
    // inside that cone).
    let reaches = blocks_reaching_loop(cfg, st.rpo_pos.len(), l);
    let scoped_sites: Vec<usize> = st
        .branch_sites
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            reaches[s.block.index()]
                && (0..s.target_count as usize).any(|ti| reaches[s.targets[ti].0.index()])
        })
        .map(|(i, _)| i)
        .collect();
    // K search: a bounded power-of-two ladder of what-if queries
    // (demand-driven, iteration-count bounded — D4). Prefer the
    // LARGEST K proving every candidate; fall back to the largest
    // proving any. Iteration 0 tracks whether any candidate query or
    // branch refinement depended on `hypo[n]`: if no candidate read
    // `hypo[n]`, all 48 K values yield the exact same result; otherwise
    // iterations 1..48 reuse the untainted prefix before the first
    // branch that touched `hypo[n]`.
    let mut best: Option<(i128, usize)> = None;
    let mut k_try = thi / 2;
    let oracle_mode = ORACLE.get();
    if !chk_cands.is_empty() && k_try > tlo.max(1) {
        let hypo0: HashMap<Value, Range> = [(n, (tlo, k_try))].into_iter().collect();
        let (mut cx0, first_tainted) = RangeCx::with_hypo_scoped(
            f,
            view,
            doms,
            st,
            hypo0,
            Vec::new(),
            Some(&reaches),
            Some(&scoped_sites),
            true,
        );
        let mut proven0 = 0usize;
        let mut any_cand_tainted = false;
        for &c in &chk_cands {
            cx0.taint = false;
            let b = placed(&cx0, f, c);
            if provable(&mut cx0, view, f, c, b) {
                proven0 += 1;
            }
            any_cand_tainted |= cx0.taint;
        }
        cx0.work.add_to(stats);
        if oracle_mode {
            let (mut full_cx, _) = RangeCx::with_hypo_scoped(
                f,
                view,
                doms,
                st,
                [(n, (tlo, k_try))].into_iter().collect(),
                Vec::new(),
                None,
                None,
                false,
            );
            let full_proven = chk_cands
                .iter()
                .filter(|&&c| {
                    let b = placed(&full_cx, f, c);
                    provable(&mut full_cx, view, f, c, b)
                })
                .count();
            assert_eq!(
                proven0, full_proven,
                "rangeopt: loop-scoped what-if differs from full-function what-if"
            );
        }
        if proven0 == chk_cands.len() {
            best = Some((k_try, proven0));
        } else {
            if proven0 > 0 {
                best = Some((k_try, proven0));
            }
            if any_cand_tainted {
                let split = first_tainted.unwrap_or(scoped_sites.len());
                let prefix_cx = if split > 0 {
                    let mut p = RangeCx::new_unseeded(
                        f,
                        view,
                        doms,
                        st,
                        HashMap::new(),
                        Vec::new(),
                        false,
                        false,
                    );
                    p.seed_prefix(&reaches, &scoped_sites[..split]);
                    Some(p)
                } else {
                    None
                };
                k_try /= 2;
                for _ in 1..48 {
                    if k_try <= tlo.max(1) {
                        break;
                    }
                    let hypo: HashMap<Value, Range> = [(n, (tlo, k_try))].into_iter().collect();
                    let mut cx = match &prefix_cx {
                        Some(p) => {
                            let mut c = p.clone();
                            c.seed_suffix_from_prefix(&reaches, &scoped_sites[split..], hypo);
                            c
                        }
                        None => {
                            RangeCx::with_hypo_scoped(
                                f,
                                view,
                                doms,
                                st,
                                hypo,
                                Vec::new(),
                                Some(&reaches),
                                Some(&scoped_sites),
                                false,
                            )
                            .0
                        }
                    };
                    let proven = chk_cands
                        .iter()
                        .filter(|&&c| {
                            let b = placed(&cx, f, c);
                            provable(&mut cx, view, f, c, b)
                        })
                        .count();
                    cx.work.add_to(stats);
                    if proven == chk_cands.len() {
                        best = Some((k_try, proven));
                        break; // all proven at the largest K so far — take it
                    }
                    if proven > 0 && best.is_none_or(|(_, p)| proven > p) {
                        best = Some((k_try, proven));
                    }
                    k_try /= 2;
                }
            } else if oracle_mode {
                // Oracle check: verify that an untainted candidate set truly
                // yields the same `proven` even at the tightest K on the ladder.
                let mut k_min = k_try;
                for _ in 1..48 {
                    if k_min / 2 <= tlo.max(1) {
                        break;
                    }
                    k_min /= 2;
                }
                let (mut chk_cx, _) = RangeCx::with_hypo_scoped(
                    f,
                    view,
                    doms,
                    st,
                    [(n, (tlo, k_min))].into_iter().collect(),
                    Vec::new(),
                    Some(&reaches),
                    Some(&scoped_sites),
                    false,
                );
                let proven_min = chk_cands
                    .iter()
                    .filter(|&&c| {
                        let b = placed(&chk_cx, f, c);
                        provable(&mut chk_cx, view, f, c, b)
                    })
                    .count();
                assert_eq!(
                    proven0, proven_min,
                    "rangeopt: untainted K-ladder early exit changed proven count ({proven0} vs {proven_min})"
                );
            }
        }
    }
    // Relation plans (#98): a bounds guard comparing a loop-varying
    // index against a loop-invariant limit `m` is provable on a path
    // where `0 <= m` and `n <= m` are guard edges — the what-if asks
    // whether the difference-bound closure then decides it, and the
    // guards materialize below exactly as hypothesized.
    let mut rel_plans: Vec<Value> = Vec::new();
    // Offset plans, `(off, m)`: the index is `off + j` and the guards are
    // `0 <= off`, `off <= m`, `n <= m - off`.
    let mut offset_plans: Vec<(Value, Value)> = Vec::new();
    for &bg in &bg_cands {
        let cond = f.vpool.at(f.insts[bg].args, 0);
        let Some(ci) = analysis::def_inst(f, cond) else {
            continue;
        };
        if f.insts[ci].op != Opcode::Icmp {
            continue;
        }
        let Aux::IntCc(gcc) = f.insts[ci].aux else {
            continue;
        };
        let gargs = f.insts[ci].args;
        let (x, y) = (f.vpool.at(gargs, 0), f.vpool.at(gargs, 1));
        let dl = (defined_in_loop(f, x), defined_in_loop(f, y));
        let m = match dl {
            (true, false) => y,
            (false, true) => x,
            _ => continue,
        };
        if m == n {
            continue;
        }
        if f.value_ty(m) != n_ty {
            continue;
        }
        let hypo: HashMap<Value, Range> = [(m, (0, INF))].into_iter().collect();
        let axioms = vec![(IntCc::Sle, n, m)];
        let (mut cx, _) = RangeCx::with_hypo_scoped(
            f,
            view,
            doms,
            st,
            hypo,
            axioms,
            Some(&reaches),
            Some(&scoped_sites),
            false,
        );
        let b = placed(&cx, f, bg);
        let decided = match (cx.range_at(x, b), cx.range_at(y, b)) {
            (Some(ra), Some(rb)) => decide_cc(gcc, ra, rb),
            _ => None,
        }
        .or_else(|| cx.decide_rel(gcc, x, y, b))
        .or_else(|| cx.decide_rel_affine(gcc, x, y, b));
        cx.work.add_to(stats);
        if decided == Some(true) {
            if !rel_plans.contains(&m) {
                rel_plans.push(m);
            }
            continue;
        }
        // What `offset_within` needs of the loop itself; the guards
        // supply the rest.
        if gcc != IntCc::Ult || m != y {
            continue;
        }
        let Some((p, q)) = signed_sum(f, x) else {
            continue;
        };
        let (off, j) = match (defined_in_loop(f, p), defined_in_loop(f, q)) {
            (false, true) => (p, q),
            (true, false) => (q, p),
            _ => continue,
        };
        if offset_plans.contains(&(off, m)) {
            continue;
        }
        let (mut cx, _) = RangeCx::with_hypo_scoped(
            f,
            view,
            doms,
            st,
            HashMap::new(),
            Vec::new(),
            Some(&reaches),
            Some(&scoped_sites),
            false,
        );
        let fits = cx.nonneg_at(j, b) && cx.decide_rel(IntCc::Slt, j, n, b) == Some(true);
        cx.work.add_to(stats);
        if fits {
            offset_plans.push((off, m));
        }
    }
    if best.is_none() && rel_plans.is_empty() && offset_plans.is_empty() {
        return None;
    }
    let k = best.map(|(k, _)| k);
    // `62da7cf`: the overlap plan RIDES a loop the check plans already
    // version — it never versions alone. Detected against the
    // pre-version CFG; the guard blocks join the chain below.
    let overlap = overlap_pairs(f, view, l, ph).unwrap_or_default();
    // The fast preheader exists BEFORE the clone so the noalias
    // subjects — identity `ptr.off` copies of the two bases, defined
    // only on the guarded path — can seed the clone's value map:
    // every fast-copy use of a base rewrites to the guarded copy,
    // while the slow path keeps the originals. A fact on the SHARED
    // base values would flow to the aliasing path; the copies are
    // what make the claim structurally confined to where the guard
    // proved it. (If a future fold learns `ptr.off x, 0, 1 = x`, the
    // facts retire honestly via ValueDeleted and the witness gates
    // catch the rot — fail-safe, not fail-silent.)
    let fp = f.make_block(&[]);
    let mut base_copies: HashMap<Value, Value> = HashMap::new();
    if !overlap.is_empty() {
        let (_, zv) = f.append_inst(fp, Opcode::Iconst, &[], &[crate::types::I64], Aux::Int(0));
        for pr in &overlap {
            for base in [pr.write_base, pr.read_base] {
                if let std::collections::hash_map::Entry::Vacant(e) = base_copies.entry(base) {
                    let (_, cv) = f.append_inst(
                        fp,
                        Opcode::PtrOff,
                        &[base, zv[0]],
                        &[crate::types::PTR],
                        Aux::Scale(1),
                    );
                    e.insert(cv[0]);
                }
            }
        }
    }
    // ---- loop-closed form: route live-outs through exit params -----------
    if !live_out.is_empty() {
        use crate::ir::ValueData;
        let old_params = f.block_params(exit_bb);
        let base = old_params.len() as u16;
        let mut new_params: Vec<Value> = Vec::new();
        for (i, &v) in live_out.iter().enumerate() {
            let p = f.values.push(ValueData {
                ty: f.value_ty(v),
                def: ValueDef::Param(exit_bb, base + i as u16),
            });
            new_params.push(p);
        }
        let mut all = old_params.clone();
        all.extend(new_params.iter().copied());
        f.blocks[exit_bb].params = f.vpool.intern(&all);
        // Extend every loop→exit edge with the live-out values.
        for &b in &l.blocks {
            let Some(&term) = f.blocks[b].insts.last() else {
                continue;
            };
            let extend = |f: &mut Function, bc: crate::ir::BlockCall| -> crate::ir::BlockCall {
                if bc.block != exit_bb {
                    return bc;
                }
                let mut args = f.vpool.get(bc.args);
                args.extend(live_out.iter().copied());
                f.block_call(exit_bb, &args)
            };
            match f.insts[term].aux {
                Aux::Jump(bc) => {
                    let nbc = extend(f, bc);
                    f.insts[term].aux = Aux::Jump(nbc);
                }
                Aux::Br(t, e) => {
                    let nt = extend(f, t);
                    let ne = extend(f, e);
                    f.insts[term].aux = Aux::Br(nt, ne);
                }
                _ => {}
            }
        }
        // Rewrite every OUTSIDE use to the corresponding exit param.
        let rewrite: HashMap<Value, Value> = live_out
            .iter()
            .copied()
            .zip(new_params.iter().copied())
            .collect();
        for &b in &cur.rpo {
            if l.blocks.contains(&b) {
                continue;
            }
            for &inst in &f.blocks[b].insts.clone() {
                let args_list = f.insts[inst].args;
                for (i, v) in f.vpool.get(args_list).into_iter().enumerate() {
                    if let Some(&np) = rewrite.get(&v) {
                        f.vpool.set(args_list, i, np);
                    }
                }
                match f.insts[inst].aux {
                    Aux::Jump(bc) => {
                        for (i, v) in f.vpool.get(bc.args).into_iter().enumerate() {
                            if let Some(&np) = rewrite.get(&v) {
                                f.vpool.set(bc.args, i, np);
                            }
                        }
                    }
                    Aux::Br(t, e) => {
                        for bc in [t, e] {
                            for (i, v) in f.vpool.get(bc.args).into_iter().enumerate() {
                                if let Some(&np) = rewrite.get(&v) {
                                    f.vpool.set(bc.args, i, np);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // ---- clone ----------------------------------------------------------
    let loop_blocks: Vec<Block> = cur
        .rpo
        .iter()
        .copied()
        .filter(|b| l.blocks.contains(b))
        .collect();
    let mut bmap: HashMap<Block, Block> = HashMap::new();
    let mut vmap: HashMap<Value, Value> = base_copies.clone();
    for &lb in &loop_blocks {
        let ptys: Vec<_> = f.block_params(lb).iter().map(|&p| f.value_ty(p)).collect();
        let nb = f.make_block(&ptys);
        for (&old, &new) in f.block_params(lb).iter().zip(&f.block_params(nb)) {
            vmap.insert(old, new);
        }
        bmap.insert(lb, nb);
    }
    let mut twin: Vec<(Inst, Inst)> = Vec::new();
    for &lb in &loop_blocks {
        let nb = bmap[&lb];
        let insts = f.blocks[lb].insts.clone();
        for inst in insts {
            let data = f.insts[inst];
            let args: Vec<Value> = f
                .vpool
                .get(data.args)
                .into_iter()
                .map(|v| vmap.get(&v).copied().unwrap_or(v))
                .collect();
            let rtys: Vec<_> = f
                .vpool
                .get(data.results)
                .into_iter()
                .map(|v| f.value_ty(v))
                .collect();
            let aux = match data.aux {
                Aux::Jump(bc) => {
                    let eargs: Vec<Value> = f
                        .vpool
                        .get(bc.args)
                        .into_iter()
                        .map(|v| vmap.get(&v).copied().unwrap_or(v))
                        .collect();
                    let tgt = bmap.get(&bc.block).copied().unwrap_or(bc.block);
                    Aux::Jump(f.block_call(tgt, &eargs))
                }
                Aux::Br(t, e) => {
                    let mk = |bc: crate::ir::BlockCall, f: &mut Function| {
                        let eargs: Vec<Value> = f
                            .vpool
                            .get(bc.args)
                            .into_iter()
                            .map(|v| vmap.get(&v).copied().unwrap_or(v))
                            .collect();
                        let tgt = bmap.get(&bc.block).copied().unwrap_or(bc.block);
                        f.block_call(tgt, &eargs)
                    };
                    let nt = mk(t, f);
                    let ne = mk(e, f);
                    Aux::Br(nt, ne)
                }
                other => other,
            };
            f.span_cursor = f.srcspan(inst);
            let (ni, results) = f.append_inst(nb, data.op, &args, &rtys, aux);
            for (old, new) in f.vpool.get(data.results).into_iter().zip(results) {
                vmap.insert(old, new);
            }
            if cands.contains(&inst) {
                twin.push((inst, ni));
            }
        }
    }
    f.span_cursor = None;
    // ---- guards -----------------------------------------------------------
    // A CHAIN of paramless guard blocks. Every taken edge has a
    // single-entry target — a π seeding point dominating the whole
    // fast loop. The chain ends at FP (fast preheader); every failing
    // edge targets SP (slow preheader). FP and SP are the ONLY blocks
    // that pass the loop entry arguments — the memory token among
    // them — so any path consumes the token exactly once, whichever
    // way the guards decide (token linearity; a chain whose guards
    // carried the token in their own edge args consumed it once per
    // guard on one path, and the verifier rightly refused). Guards:
    //   K plan:        `%k = iconst K;  icmp.sle n, %k`
    //   each rel plan: `%z = iconst 0;  icmp.sle %z, m`   (0 <= m)
    //                  `icmp.sle n, m`                    (n <= m)
    //   each offset plan: `%z = iconst 0;  icmp.sle %z, off`
    //                  `icmp.sle off, m`
    //                  `%r = isub.wrap m, off;  icmp.sle n, %r`
    // — exactly the hypotheses the what-ifs installed, nothing more.
    let entry_args: Vec<Value> = f.vpool.get(entry_edge.args);
    let fast_entry = f.block_call(bmap[&l.header], &entry_args);
    f.append_inst(fp, Opcode::Jmp, &[], &[], Aux::Jump(fast_entry));
    let sp = f.make_block(&[]);
    let slow_entry = f.block_call(l.header, &entry_args);
    f.append_inst(sp, Opcode::Jmp, &[], &[], Aux::Jump(slow_entry));
    let mut chain: Vec<(Block, Value)> = Vec::new();
    if let Some(k) = k {
        let g = f.make_block(&[]);
        let (_, kv) = f.append_inst(g, Opcode::Iconst, &[], &[n_ty], Aux::Int(k as i64));
        let (_, cv) = f.append_inst(
            g,
            Opcode::Icmp,
            &[n, kv[0]],
            &[crate::types::BOOL],
            Aux::IntCc(IntCc::Sle),
        );
        chain.push((g, cv[0]));
    }
    for &m in &rel_plans {
        let g0 = f.make_block(&[]);
        let (_, zv) = f.append_inst(g0, Opcode::Iconst, &[], &[n_ty], Aux::Int(0));
        let (_, c0) = f.append_inst(
            g0,
            Opcode::Icmp,
            &[zv[0], m],
            &[crate::types::BOOL],
            Aux::IntCc(IntCc::Sle),
        );
        chain.push((g0, c0[0]));
        let g1 = f.make_block(&[]);
        let (_, c1) = f.append_inst(
            g1,
            Opcode::Icmp,
            &[n, m],
            &[crate::types::BOOL],
            Aux::IntCc(IntCc::Sle),
        );
        chain.push((g1, c1[0]));
    }
    for &(off, m) in &offset_plans {
        let sle = |f: &mut Function, g: Block, a: Value, b: Value| {
            let aux = Aux::IntCc(IntCc::Sle);
            f.append_inst(g, Opcode::Icmp, &[a, b], &[crate::types::BOOL], aux)
                .1[0]
        };
        let g0 = f.make_block(&[]);
        let (_, zv) = f.append_inst(g0, Opcode::Iconst, &[], &[n_ty], Aux::Int(0));
        let c0 = sle(f, g0, zv[0], off);
        chain.push((g0, c0));
        let g1 = f.make_block(&[]);
        let c1 = sle(f, g1, off, m);
        chain.push((g1, c1));
        let g2 = f.make_block(&[]);
        let (_, room) = f.append_inst(g2, Opcode::IsubWrap, &[m, off], &[n_ty], Aux::None);
        let c2 = sle(f, g2, n, room[0]);
        chain.push((g2, c2));
    }
    // Overlap guards (`62da7cf`): per pair, one block computing
    //   end_w = ptr.off(w, len_w, scale_w); end_r = ptr.off(r, len_r, scale_r)
    //   taken  ⟺  end_w <=u r  ||  end_r <=u w
    // — the ranges the loop's own bounds guards confine every access
    // to are disjoint, so the fast path's accesses cannot alias. The
    // taken edge IS the proof the minted fact cites.
    let mut minted = 0usize;
    for pr in &overlap {
        let g = f.make_block(&[]);
        let (_, ew) = f.append_inst(
            g,
            Opcode::PtrOff,
            &[pr.write_base, pr.write_len],
            &[crate::types::PTR],
            Aux::Scale(pr.write_scale),
        );
        let (_, er) = f.append_inst(
            g,
            Opcode::PtrOff,
            &[pr.read_base, pr.read_len],
            &[crate::types::PTR],
            Aux::Scale(pr.read_scale),
        );
        let (_, c1) = f.append_inst(
            g,
            Opcode::Icmp,
            &[ew[0], pr.read_base],
            &[crate::types::BOOL],
            Aux::IntCc(IntCc::Ule),
        );
        let (_, c2) = f.append_inst(
            g,
            Opcode::Icmp,
            &[er[0], pr.write_base],
            &[crate::types::BOOL],
            Aux::IntCc(IntCc::Ule),
        );
        let (_, cv) = f.append_inst(
            g,
            Opcode::Bor,
            &[c1[0], c2[0]],
            &[crate::types::BOOL],
            Aux::None,
        );
        chain.push((g, cv[0]));
        f.add_fact(FactData::new(
            FactKind::Noalias(base_copies[&pr.write_base], base_copies[&pr.read_base]),
            Just::Guard(cv[0]),
        ));
        minted += 1;
    }
    debug_assert!(!chain.is_empty(), "versioned with no guard to stand on");
    for (i, &(g, cond)) in chain.iter().enumerate() {
        let next = chain.get(i + 1).map(|&(nb, _)| nb).unwrap_or(fp);
        let fast = f.block_call(next, &[]);
        let slow = f.block_call(sp, &[]);
        f.append_inst(g, Opcode::Br, &[cond], &[], Aux::Br(fast, slow));
    }
    // Retarget the entry edge at the chain's head.
    let g_edge = f.block_call(chain[0].0, &[]);
    f.insts[pterm].aux = Aux::Jump(g_edge);
    Some((twin, minted))
}
