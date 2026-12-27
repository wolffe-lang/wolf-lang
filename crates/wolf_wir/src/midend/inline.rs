//! Inlining (`c055bf8` target 2): bottom-up over the module call graph, all
//! thresholds in the ONE tunable table, callee-simplify-before-inline
//! by pipeline construction (amendment 4's CGSCC order — a function is
//! fully optimized in its own visit before any caller looks at it).
//!
//! Fact preservation under inlining is the correctness crux (the
//! historical LLVM restrict-scope failure this design routes around):
//! - region identity lives in TYPES, so the rewrite is mechanical:
//!   a callee's formal regions (its token parameters) bind to the
//!   caller's actual regions at the call site; callee-internal regions
//!   (its own `region.new`/`stack.alloc`) mint FRESH caller region ids;
//! - noalias and range facts are timeless value claims and copy over
//!   with their justifications;
//! - theorem-justified deref/frozen facts are CALL-SCOPED claims (the
//!   c04 theorem held for the call's duration) and are conservatively
//!   dropped — op-justified ones re-derive structurally and copy.
//!
//! The verifier re-checks every imported fact after the splice.
//!
//! Error-union calls inline like any call — values, no unwinding.
//!
//! Callees with effect-token parameters (every `mut` parameter carries
//! one) inline under the usual budget when their body is a single block,
//! and when it has more blocks only when the body is acyclic and at or
//! under `Thresholds::inline_token_blocks_max` (wolf-lang#978). The splice
//! rebuilds each token chain's version per block ([`chain_versions`]),
//! giving a block's copy a parameter where two versions meet, and maps the
//! call's token results to the versions at each `ret`; a multi-return
//! callee passes them to its join continuation beside the return values.
//! Multi-block pure/eu callees inline freely with the same join. Recursive
//! and SCC-internal calls never inline.
//!
//! There is also a [`Scope`]: which callees this run may CONSIDER at all.
//! The whole-program pipeline uses it twice — the module phase sees
//! only same-module callees (thin-LTO's per-module optimization), the
//! cross-cluster phase sees its cluster's members plus the bodies the
//! summary-driven import decision brought in. [`Scope::all`] is the
//! `c055bf8` behaviour verbatim (every module function), which is what the
//! plain [`super::optimize_module`] pipeline still passes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::entity::EntityRef;
use crate::facts::{FactKind, Just};
use crate::ir::{Aux, Block, ExtFunc, FuncId, Function, Inst, Module, Value};
use crate::ops::Opcode;
use crate::types::{RegionId, TypeData, TypeId};
use crate::verify::VerifyError;

use super::analysis;
use super::summary::Homes;
use super::{OptStats, Thresholds, run_managed};

/// Which callees one inline run may consider, and how to account for
/// the ones it accepts.
#[derive(Clone, Copy, Default)]
pub(crate) struct Scope<'a> {
    /// Callee names the run may consider; `None` = every module
    /// function (the `c055bf8` whole-module behaviour).
    pub allow: Option<&'a BTreeSet<String>>,
    /// Names imported from ANOTHER cluster: accepting one is a
    /// cross-cluster inline (the whole-program evidence counter).
    pub imported: Option<&'a BTreeSet<String>>,
    /// Home modules, for the cross-module counter.
    pub homes: Option<&'a Homes>,
    /// PGO (`9f7bdfe`): callee name → normalized `hot=` rank, for the bodies
    /// a profile matched. **Absence is unknown, not cold**: a name
    /// missing from this map (or a `None` map, the default) takes the
    /// unprofiled budget exactly, which is what makes a stale or
    /// partial profile incapable of pessimizing a build below the
    /// no-profile one.
    ///
    /// Function granularity, deliberately: per-SITE hotness would need
    /// the caller's own record, and the caller's body — hence its
    /// hash — is what inlining is in the middle of changing. The block
    /// counts do reach LLVM as branch weights, where the body is final
    /// and the match is exact.
    pub hot: Option<&'a BTreeMap<String, u32>>,
}

impl Scope<'_> {
    /// Every module function is a candidate — `c055bf8`'s posture.
    pub(crate) fn all() -> Scope<'static> {
        Scope::default()
    }

    fn allows(&self, name: &str) -> bool {
        self.allow.is_none_or(|a| a.contains(name))
    }

    /// The callee's hotness rank, or `None` for "unknown".
    fn hotness(&self, name: &str) -> Option<u32> {
        self.hot?.get(name).copied()
    }
}

/// Bottom-up (callees-first) traversal order of the module call graph.
/// Deterministic: DFS post-order from each function in id order.
/// Each DFS frame keeps its remaining callees so every function body is
/// scanned at most once per traversal (wolf-lang#1415).
pub(super) fn bottom_up_order_counted(m: &Module, walked: &mut usize) -> Vec<FuncId> {
    let by_name: HashMap<&str, FuncId> = m
        .funcs
        .iter()
        .map(|(id, f)| (f.name.as_str(), id))
        .collect();
    let mut order = Vec::new();
    let mut seen: HashSet<FuncId> = HashSet::new();
    let mut frame = |fid| (fid, callee_ids(m, fid, &by_name, walked).into_iter());
    for root in m.funcs.keys() {
        if !seen.insert(root) {
            continue;
        }
        let mut stack = vec![frame(root)];
        while let Some((fid, callees)) = stack.last_mut() {
            if let Some(c) = callees.next() {
                if seen.insert(c) {
                    stack.push(frame(c));
                }
            } else {
                order.push(*fid);
                stack.pop();
            }
        }
    }
    order
}

fn callee_ids(
    m: &Module,
    fid: FuncId,
    by_name: &HashMap<&str, FuncId>,
    walked: &mut usize,
) -> Vec<FuncId> {
    let f = &m.funcs[fid];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            *walked += 1;
            if f.insts[inst].op != Opcode::Call {
                continue;
            }
            let Aux::Callee(ef) = f.insts[inst].aux else {
                continue;
            };
            if let Some(&cid) = by_name.get(f.ext_funcs[ef].name.as_str())
                && cid != fid
                && seen.insert(cid)
            {
                out.push(cid);
            }
        }
    }
    out
}

/// Does `f` call itself directly? (The inliner's own no-self-inlining
/// rule, asked of a callee: wolf-lang#315's forwarder guard.)
fn calls_itself(f: &Function) -> bool {
    f.layout.iter().any(|&b| {
        f.blocks[b].insts.iter().any(|&inst| {
            f.insts[inst].op == Opcode::Call
                && matches!(f.insts[inst].aux, Aux::Callee(ef) if f.ext_funcs[ef].name == f.name)
        })
    })
}

/// wolf-lang#470 (found by wolf-lang#473): do two of the callee's token formals
/// bind to ONE caller region at this site? `add2(mut r.a, mut r.b)` off
/// a `mut` parameter does — both fields live in the parameter's slot —
/// and so does every element claim EG2 admits (`add2(mut xs[0], mut
/// xs[1])`: two addresses in one list buffer). The places are disjoint
/// (the mem tier proved it), so the out-of-line call is sound; but the
/// callee threads one token chain per formal, and a splice would bind
/// both chains to the caller's single token, which the callee's stores
/// then consume twice (token linearity). Such a call stays a call.
fn formals_share_a_region(m: &Module, callee: &Function, caller: &Function, call: Inst) -> bool {
    let entry = callee.entry().expect("verified callee");
    let cargs = caller.vpool.get(caller.insts[call].args);
    let mut seen: HashSet<RegionId> = HashSet::new();
    for (&p, &a) in callee.block_params(entry).iter().zip(&cargs) {
        if let (TypeData::Mem(_), TypeData::Mem(ra)) = (
            m.types.get(callee.value_ty(p)),
            m.types.get(caller.value_ty(a)),
        ) && !seen.insert(*ra)
        {
            return true;
        }
    }
    false
}

/// One prepared call-site splice.
struct Plan {
    block: Block,
    call: Inst,
    callee: Function,
    /// Callee TypeId → caller TypeId (token types re-regioned).
    ty_map: HashMap<TypeId, TypeId>,
    /// Callee RegionId → caller RegionId (for region facts).
    region_map: HashMap<RegionId, RegionId>,
}

/// Name index and direct-call counts read by the single-use rule
/// (wolf-lang#1414). Names and ids are fixed for one pipeline step.
/// `calls[f]` records every internal direct call in `f`'s layout so
/// replacing a body subtracts its old contribution and scans only the
/// replacement body.
pub(super) struct Census {
    by_name: HashMap<String, FuncId>,
    site_count: Vec<u32>,
    calls: Vec<Vec<FuncId>>,
}

impl Census {
    pub(super) fn new(m: &Module, work: &mut super::CensusWork) -> Self {
        let mut by_name = HashMap::with_capacity(m.funcs.len());
        for (id, f) in m.funcs.iter() {
            work.names += 1;
            by_name.insert(f.name.clone(), id);
        }
        let mut census = Self {
            by_name,
            site_count: vec![0; m.funcs.len()],
            calls: vec![Vec::new(); m.funcs.len()],
        };
        for (id, f) in m.funcs.iter() {
            census.replace(id, f, work);
        }
        census
    }

    pub(super) fn replace(&mut self, fid: FuncId, f: &Function, work: &mut super::CensusWork) {
        let calls = &mut self.calls[fid.index()];
        for cid in calls.drain(..) {
            self.site_count[cid.index()] -= 1;
        }
        for &b in &f.layout {
            for &inst in &f.blocks[b].insts {
                work.insts += 1;
                if f.insts[inst].op == Opcode::Call
                    && let Aux::Callee(ef) = f.insts[inst].aux
                    && let Some(&cid) = self.by_name.get(&f.ext_funcs[ef].name)
                {
                    self.site_count[cid.index()] += 1;
                    calls.push(cid);
                }
            }
        }
    }

    /// Bottom-up (callees-first) traversal order using the census's
    /// incrementally maintained direct-call lists — identical to
    /// [`bottom_up_order_counted`] without re-scanning function bodies.
    pub(super) fn bottom_up_order(&self) -> Vec<FuncId> {
        let n = self.calls.len();
        let mut order = Vec::with_capacity(n);
        let mut seen = vec![false; n];
        let mut stack: Vec<(usize, usize)> = Vec::new();
        for root in 0..n {
            if seen[root] {
                continue;
            }
            seen[root] = true;
            stack.push((root, 0));
            while let Some((u, pos)) = stack.last_mut() {
                let u = *u;
                if *pos < self.calls[u].len() {
                    let c = self.calls[u][*pos].index();
                    *pos += 1;
                    if !seen[c] {
                        seen[c] = true;
                        stack.push((c, 0));
                    }
                } else {
                    order.push(FuncId::new(u as u32));
                    stack.pop();
                }
            }
        }
        order
    }

    /// Independent oracle checked under `verify_each`: compares the
    /// incremental index and site counts against a fresh module walk.
    fn verify(&self, m: &Module, caller: &str) {
        let by_name: HashMap<String, FuncId> =
            m.funcs.iter().map(|(id, f)| (f.name.clone(), id)).collect();
        assert_eq!(self.by_name, by_name, "inline name index for `{caller}`");
        let mut sites = vec![0u32; m.funcs.len()];
        for f in m.funcs.values() {
            for &b in &f.layout {
                for &inst in &f.blocks[b].insts {
                    if f.insts[inst].op == Opcode::Call
                        && let Aux::Callee(ef) = f.insts[inst].aux
                        && let Some(&cid) = by_name.get(&f.ext_funcs[ef].name)
                    {
                        sites[cid.index()] += 1;
                    }
                }
            }
        }
        for (id, f) in m.funcs.iter() {
            assert_eq!(
                self.site_count[id.index()],
                sites[id.index()],
                "inline census for `{caller}`: sites of `{}`",
                f.name
            );
        }
    }
}

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
    scope: Scope<'_>,
) -> Result<bool, VerifyError> {
    let census = Census::new(m, stats.inline_work());
    run_with_census(m, fid, verify_each, th, stats, scope, &census)
}

pub(super) fn run_with_census(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
    scope: Scope<'_>,
    census: &Census,
) -> Result<bool, VerifyError> {
    // ---- phase 1: decide (immutable module) ------------------------------
    if verify_each {
        census.verify(m, &m.funcs[fid].name);
    }
    let caller = &m.funcs[fid];
    // c28 [ct.attr.barrier]: a consttime function is an inlining
    // boundary in BOTH directions — its body is the unit the verified
    // contract attaches to, and the membrane rule needs its call
    // sites to stay visible. Nothing is inlined into it.
    if caller.consttime.is_some() {
        return Ok(false);
    }
    // wolf-lang#315 (#300): a fn-value forwarder (`{target}.fv`, the shim a
    // static callable record's slot holds — `[abi.native.closure]`)
    // exists to make one call. A small target dissolving into it is a
    // win (the call's marshaling goes); a RECURSIVE target is not —
    // one level of the recursion unrolls into the forwarder and stays
    // alive behind the table for as long as the table is
    // (`rows/inferred_private.lu` went 196 -> 322 lines the day the
    // forwarder appeared). The forwarder keeps calling such a target.
    let forwarder = caller.name.ends_with(".fv");
    // Fast skip: only build CFG/dominators/loops when at least one
    // direct call in the caller can be considered by `decide`.
    let has_candidate = caller.layout.iter().any(|&b| {
        caller.blocks[b].insts.iter().any(|&inst| {
            if caller.insts[inst].op != Opcode::Call {
                return false;
            }
            let Aux::Callee(ef) = caller.insts[inst].aux else {
                return false;
            };
            let name = &caller.ext_funcs[ef].name;
            let Some(&cid) = census.by_name.get(name) else {
                return false;
            };
            if cid == fid || !scope.allows(name) {
                return false;
            }
            let callee = &m.funcs[cid];
            m.sigs[callee.sig].variadic.is_none()
                && callee.consttime.is_none()
                && !callee.cold
        })
    });
    if !has_candidate {
        return Ok(false);
    }
    let cfg = analysis::cfg(caller);
    let doms = analysis::dominators(&cfg);
    let loops = analysis::loops(caller, &cfg, &doms);
    let mut accepted: Vec<(Block, Inst, FuncId)> = Vec::new();
    for &b in &cfg.rpo {
        for &inst in &caller.blocks[b].insts {
            if caller.insts[inst].op != Opcode::Call {
                continue;
            }
            let Aux::Callee(ef) = caller.insts[inst].aux else {
                continue;
            };
            let name = &caller.ext_funcs[ef].name;
            let Some(&cid) = census.by_name.get(name) else {
                continue; // external — including every __wolf_rt_* seam
            };
            if cid == fid {
                continue; // no self-inlining
            }
            if !scope.allows(name) {
                continue; // outside this run's cluster/module horizon
            }
            let hot = scope.hotness(name);
            let callee = &m.funcs[cid];
            if m.sigs[callee.sig].variadic.is_some() {
                continue; // the incoming save area belongs to its own invocation
            }
            if callee.consttime.is_some() || callee.cold {
                // A requested cold body must not dissolve into hot callers.
                continue;
            }
            if forwarder && calls_itself(callee) {
                continue; // wolf-lang#315: a forwarder never unrolls a recursion
            }
            if formals_share_a_region(m, callee, caller, inst) {
                continue; // wolf-lang#470: two callee chains, one caller chain
            }
            if decide(
                m,
                callee,
                caller,
                inst,
                &loops,
                b,
                census.site_count[cid.index()],
                th,
                hot,
            ) {
                accepted.push((b, inst, cid));
            }
        }
    }
    if accepted.is_empty() {
        return Ok(false);
    }
    // Whole-program accounting: a call the module phase could
    // not even see is the win the summaries bought.
    let mut cross_module = 0usize;
    let mut cross_cluster = 0usize;
    {
        let caller_home = scope
            .homes
            .map(|h| h.home_of(&m.funcs[fid].name).to_string());
        for &(_, _, cid) in &accepted {
            let callee_name = &m.funcs[cid].name;
            if let (Some(home), Some(homes)) = (&caller_home, scope.homes)
                && homes.home_of(callee_name) != home.as_str()
            {
                cross_module += 1;
            }
            if scope.imported.is_some_and(|i| i.contains(callee_name)) {
                cross_cluster += 1;
            }
        }
    }
    // ---- phase 1.5: prepare (needs &mut m.types) --------------------------
    // Fresh caller region ids: allocated past everything the caller or
    // any accepted callee copy mentions.
    let mut next_region = {
        let mut mx = 0u32;
        let bump = |f: &Function, types: &crate::types::TypeInterner| {
            let mut m = 0u32;
            for v in f.values.values() {
                if let TypeData::Mem(r) = types.get(v.ty) {
                    m = m.max(r.as_u32() + 1);
                }
            }
            for fd in f.facts.values() {
                if let FactKind::Region(_, r) = fd.kind {
                    m = m.max(r.as_u32() + 1);
                }
            }
            m
        };
        mx = mx.max(bump(&m.funcs[fid], &m.types));
        for &(_, _, cid) in &accepted {
            mx = mx.max(bump(&m.funcs[cid], &m.types));
        }
        mx
    };
    let mut plans: Vec<Plan> = Vec::new();
    for (block, call, cid) in accepted {
        let callee = m.funcs[cid].clone();
        // Formal-region binding: the callee's entry token params bind
        // to the regions of the caller's token arguments, pairwise in
        // signature order.
        let mut region_map: HashMap<RegionId, RegionId> = HashMap::new();
        {
            let caller = &m.funcs[fid];
            let entry = callee.entry().expect("verified callee");
            let cargs = caller.vpool.get(caller.insts[call].args);
            for (&p, &a) in callee.block_params(entry).iter().zip(&cargs) {
                if let (TypeData::Mem(rf), TypeData::Mem(ra)) = (
                    m.types.get(callee.value_ty(p)).clone(),
                    m.types.get(caller.value_ty(a)).clone(),
                ) {
                    region_map.insert(rf, ra);
                }
            }
        }
        // Callee-internal regions: fresh ids, in first-appearance order.
        let mut callee_regions: Vec<RegionId> = Vec::new();
        for v in callee.values.values() {
            if let TypeData::Mem(r) = m.types.get(v.ty)
                && !callee_regions.contains(r)
            {
                callee_regions.push(*r);
            }
        }
        for r in callee_regions {
            region_map.entry(r).or_insert_with(|| {
                let nr = RegionId::new(next_region);
                next_region += 1;
                nr
            });
        }
        // Pre-intern the remapped token types.
        let mut ty_map: HashMap<TypeId, TypeId> = HashMap::new();
        for v in callee.values.values() {
            if let TypeData::Mem(r) = m.types.get(v.ty).clone() {
                let nt = m.types.mem(region_map[&r]);
                ty_map.insert(v.ty, nt);
            }
        }
        plans.push(Plan {
            block,
            call,
            callee,
            ty_map,
            region_map,
        });
    }
    // Apply in reverse site order so positions inside one block stay
    // valid (a later splice never moves an earlier site).
    plans.sort_by_key(|p| (p.block, position_of(&m.funcs[fid], p.block, p.call)));
    plans.reverse();
    let n = plans.len();
    let changed = run_managed(m, fid, "inline", verify_each, move |f, view, _ctx| {
        for plan in &plans {
            splice(f, view, plan);
        }
        true
    })?;
    if changed {
        stats.inlined_calls += n;
        stats.cross_module_inlined += cross_module;
        stats.cross_cluster_inlined += cross_cluster;
    }
    Ok(changed)
}

fn position_of(f: &Function, b: Block, inst: Inst) -> usize {
    f.blocks[b]
        .insts
        .iter()
        .position(|&i| i == inst)
        .expect("call site in its block")
}

/// The size/benefit decision, every knob from the table.
///
/// `hot` is the callee's normalized hotness rank when a profile
/// matched its body, `None` when it did not. The unprofiled path
/// (`None`) is the `c055bf8` decision verbatim, character for character —
/// that equality is what the never-required posture means in code.
#[allow(clippy::too_many_arguments)]
fn decide(
    m: &Module,
    callee: &Function,
    caller: &Function,
    call: Inst,
    loops: &analysis::Loops,
    site_block: Block,
    module_sites: u32,
    th: &Thresholds,
    hot: Option<u32>,
) -> bool {
    let size: usize = callee
        .layout
        .iter()
        .map(|&b| callee.blocks[b].insts.len())
        .sum();
    let size = size as u32;
    // Token-parameter callees with more than one block: only small,
    // acyclic ones (wolf-lang#978); `splice` rebuilds each chain's version
    // per block, joining where two versions meet, and passes the final
    // versions at every `ret`.
    let entry = callee.entry().expect("verified callee");
    let has_token_params = callee
        .block_params(entry)
        .iter()
        .any(|&p| m.types.is_token(callee.value_ty(p)));
    if has_token_params
        && callee.layout.len() > 1
        && (size > th.inline_token_blocks_max || !acyclic(callee))
    {
        return false;
    }
    if size <= th.inline_always {
        return true;
    }
    let depth = loops.depth.get(&site_block).copied().unwrap_or(0);
    let const_args = caller
        .vpool
        .get(caller.insts[call].args)
        .into_iter()
        .filter(|&a| analysis::const_int(caller, a).is_some())
        .count() as u32;
    let read_params = m.sigs[callee.sig]
        .params
        .iter()
        .filter(|p| p.mode == crate::ir::Mode::Read)
        .count() as u32;
    let mut budget = th.inline_max
        + depth * th.inline_depth_bonus
        + (const_args + read_params) * th.inline_const_arg_bonus;
    if module_sites == 1 {
        budget = budget.max(th.inline_single_use);
    }
    // PGO (`9f7bdfe`), both directions neutral by default — see the note on
    // [`Thresholds`]. `hot == None` is UNKNOWN and takes neither arm,
    // which is what keeps a partial profile from pessimizing the half
    // it does not cover.
    match hot {
        // PROVEN cold: a record exists and this body never executed,
        // so inlining it spends code size on an untaken path.
        Some(0) => budget = budget.saturating_sub(th.inline_cold_penalty),
        Some(h) if h >= th.hot_rank => budget += th.inline_hot_bonus,
        _ => {}
    }
    size <= budget
}

/// Splice one prepared callee copy over its call site.
fn splice(f: &mut Function, view: &super::ModView, plan: &Plan) {
    let callee = &plan.callee;
    let b = plan.block;
    let pos = position_of(f, b, plan.call);
    let call_args = f.vpool.get(f.insts[plan.call].args);
    let call_results = f.vpool.get(f.insts[plan.call].results);
    let call_span = f.srcspan(plan.call);
    f.span_cursor = call_span; // inlined code inherits the call span (`8a5747d`)

    // Continuation: the tail of the caller block after the call.
    let tail: Vec<Inst> = f.blocks[b].insts[pos + 1..].to_vec();
    f.blocks[b].insts.truncate(pos);

    let remap_ty = |t: TypeId| plan.ty_map.get(&t).copied().unwrap_or(t);

    // The callee's token chains, in the order the call's token results
    // follow its declared ones, and each chain's version in every block
    // (wolf-lang#978, [`chain_versions`]).
    let declared: usize = view.sigs[callee.sig].results.len();
    let entry = callee.entry().expect("verified callee");
    let chains: Vec<(Value, TypeId)> = if call_results.len() > declared {
        callee
            .block_params(entry)
            .into_iter()
            .filter(|&p| view.types.is_token(remap_ty(callee.value_ty(p))))
            .map(|p| (p, callee.value_ty(p)))
            .collect()
    } else {
        Vec::new()
    };
    let versions = chain_versions(callee, &chains);

    // Create the callee's blocks in the caller (params included; the
    // entry copy receives the call arguments via a jmp). A block that two
    // versions of a chain reach, with no parameter for it, gets one.
    let mut bmap: HashMap<Block, Block> = HashMap::new();
    let mut vmap: HashMap<Value, Value> = HashMap::new();
    let mut joins: HashMap<(Block, usize), Value> = HashMap::new();
    for &cb in &callee.layout {
        let mut ptys: Vec<TypeId> = callee
            .block_params(cb)
            .iter()
            .map(|&p| remap_ty(callee.value_ty(p)))
            .collect();
        let added: Vec<usize> = (0..chains.len())
            .filter(|&k| versions.at_entry(cb, k, &chains) == Ver::Join(cb))
            .collect();
        for &k in &added {
            ptys.push(remap_ty(chains[k].1));
        }
        let nb = f.make_block(&ptys);
        let params = f.block_params(nb);
        for (&old, &new) in callee.block_params(cb).iter().zip(&params) {
            vmap.insert(old, new);
        }
        let base = callee.block_params(cb).len();
        for (i, &k) in added.iter().enumerate() {
            joins.insert((cb, k), params[base + i]);
        }
        bmap.insert(cb, nb);
    }

    // The continuation block. Multi-ret callees pass their results, then
    // each token chain's final version, as continuation parameters;
    // single-ret callees map results directly.
    let ret_sites: Vec<Inst> = callee
        .layout
        .iter()
        .flat_map(|&cb| callee.blocks[cb].insts.iter().copied())
        .filter(|&i| callee.insts[i].op == Opcode::Ret)
        .collect();
    let multi_ret = ret_sites.len() > 1;
    let cont = if multi_ret {
        let ptys: Vec<TypeId> = call_results.iter().map(|&v| f.value_ty(v)).collect();
        f.make_block(&ptys)
    } else {
        f.make_block(&[])
    };
    // Each `ret`, with its copy's block and its mapped values: joined to
    // `cont` once every block is copied.
    let mut rets: Vec<(Block, Vec<Value>, Block, Inst)> = Vec::new();
    f.blocks[cont].insts = tail;

    // Callee ext-func imports, deduplicated into the caller.
    let mut ef_cache: HashMap<u32, ExtFunc> = HashMap::new();

    // Copy instructions.
    let mut final_repl: HashMap<Value, Value> = HashMap::new();
    for &cb in &callee.layout {
        let nb = bmap[&cb];
        for &ci in &callee.blocks[cb].insts {
            let data = callee.insts[ci];
            let args: Vec<Value> = callee
                .vpool
                .get(data.args)
                .into_iter()
                .map(|v| vmap[&v])
                .collect();
            if data.op == Opcode::Ret {
                // ret → jmp cont(...), after the copy (see `rets`).
                rets.push((nb, args, cb, ci));
                continue;
            }
            let result_tys: Vec<TypeId> = callee
                .vpool
                .get(data.results)
                .into_iter()
                .map(|v| remap_ty(callee.value_ty(v)))
                .collect();
            let aux = match data.aux {
                Aux::Jump(bc) => {
                    let mut eargs: Vec<Value> = callee
                        .vpool
                        .get(bc.args)
                        .into_iter()
                        .map(|v| vmap[&v])
                        .collect();
                    eargs.extend(join_args(&versions, &chains, cb, bc.block, &vmap, &joins));
                    Aux::Jump(f.block_call(bmap[&bc.block], &eargs))
                }
                Aux::Br(t, e) => {
                    let nt = {
                        let mut eargs: Vec<Value> = callee
                            .vpool
                            .get(t.args)
                            .into_iter()
                            .map(|v| vmap[&v])
                            .collect();
                        eargs.extend(join_args(&versions, &chains, cb, t.block, &vmap, &joins));
                        f.block_call(bmap[&t.block], &eargs)
                    };
                    let ne = {
                        let mut eargs: Vec<Value> = callee
                            .vpool
                            .get(e.args)
                            .into_iter()
                            .map(|v| vmap[&v])
                            .collect();
                        eargs.extend(join_args(&versions, &chains, cb, e.block, &vmap, &joins));
                        f.block_call(bmap[&e.block], &eargs)
                    };
                    Aux::Br(nt, ne)
                }
                Aux::Callee(ef) => {
                    let nef = *ef_cache.entry(ef.as_u32()).or_insert_with(|| {
                        let efd = &callee.ext_funcs[ef];
                        f.import_func(efd.name.clone(), efd.sig)
                    });
                    Aux::Callee(nef)
                }
                other => other,
            };
            let (_, results) = f.append_inst(nb, data.op, &args, &result_tys, aux);
            for (old, new) in callee.vpool.get(data.results).into_iter().zip(results) {
                vmap.insert(old, new);
            }
        }
    }

    // ret → jmp cont. A multi-ret callee passes its declared values and
    // each chain's final version at that `ret`; a single-ret callee maps
    // the call's declared results to the returned values and its token
    // results to the final versions.
    for (nb, args, cb, _ret) in rets {
        let finals: Vec<Value> = (0..chains.len())
            .map(|k| resolve(versions.at_end(cb, k, &chains), k, &vmap, &joins))
            .collect();
        if multi_ret {
            let mut eargs = args[..declared.min(args.len())].to_vec();
            eargs.extend(finals);
            let edge = f.block_call(cont, &eargs);
            f.append_inst(nb, Opcode::Jmp, &[], &[], Aux::Jump(edge));
        } else {
            for (&res, &val) in call_results[..declared].iter().zip(&args) {
                final_repl.insert(res, val);
            }
            for (&tok_res, &fin) in call_results[declared..].iter().zip(&finals) {
                final_repl.insert(tok_res, fin);
            }
            let edge = f.block_call(cont, &[]);
            f.append_inst(nb, Opcode::Jmp, &[], &[], Aux::Jump(edge));
        }
    }

    // Rewire the caller block into the entry copy.
    let entry_copy = bmap[&callee.entry().expect("verified callee")];
    let edge = f.block_call(entry_copy, &call_args);
    f.append_inst(b, Opcode::Jmp, &[], &[], Aux::Jump(edge));

    // Callee facts, per the custody policy.
    for fd in callee.facts.values() {
        let keep = match (fd.kind, fd.just) {
            (FactKind::Noalias(..), _) => true,
            (FactKind::Range(..), _) => true,
            (FactKind::Region(..), _) => true,
            (FactKind::Deref(..) | FactKind::Frozen(..), Just::DefOp | Just::Op(_)) => true,
            (FactKind::Deref(..) | FactKind::Frozen(..), Just::Theorem(_)) => false,
            // `ceca1d1` mints Range only; a summary-justified deref/frozen
            // has no minting site and no custody story — refuse.
            (FactKind::Deref(..) | FactKind::Frozen(..), Just::Summary(_)) => false,
            // `62da7cf` mints Noalias only; same rule.
            (FactKind::Deref(..) | FactKind::Frozen(..), Just::Guard(_)) => false,
        };
        if !keep {
            continue;
        }
        let Some(mut nfd) = super::compact::remap_fact(fd, &vmap) else {
            continue;
        };
        if let FactKind::Region(v, r) = nfd.kind {
            nfd.kind = FactKind::Region(v, plan.region_map[&r]);
        }
        f.add_fact(nfd);
    }

    // Replace the call's result values everywhere (the tail moved to
    // `cont`, and dominated uses elsewhere see the same map). For
    // multi-ret callees every result, declared and token, comes from
    // cont's params.
    if multi_ret {
        for (i, &res) in call_results.iter().enumerate() {
            final_repl.insert(res, f.block_params(cont)[i]);
        }
    }
    analysis::replace_uses(f, &final_repl);
    f.span_cursor = None;
    // The call instruction itself was dropped with the block truncate.
}

/// A token chain's version at a point of the callee: a callee value, or
/// the parameter a block's copy gains when two versions reach it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ver {
    Val(Value),
    Join(Block),
}

/// Each chain's version at the entry and at the end of every reachable
/// block (wolf-lang#978). Tokens are linear SSA values, and WIR gives a
/// block a parameter for a chain only when something after the join
/// consumes it: a helper whose `if` consumes the chain on one arm and
/// then returns reaches its `ret` with two versions and no parameter.
/// `decide` admits a multi-block token callee only when its body is
/// acyclic, so one pass in reverse postorder sees every predecessor
/// first: a block's version is its own parameter of the chain's type,
/// else the one version all its predecessors end with, else a join.
struct Versions {
    entry: HashMap<(Block, usize), Ver>,
    end: HashMap<(Block, usize), Ver>,
}

impl Versions {
    /// An unreachable block's version is the chain's entry parameter:
    /// its copy never runs, and the parameter's type is the chain's.
    fn at_entry(&self, b: Block, k: usize, chains: &[(Value, TypeId)]) -> Ver {
        self.entry
            .get(&(b, k))
            .copied()
            .unwrap_or(Ver::Val(chains[k].0))
    }
    fn at_end(&self, b: Block, k: usize, chains: &[(Value, TypeId)]) -> Ver {
        self.end
            .get(&(b, k))
            .copied()
            .unwrap_or(Ver::Val(chains[k].0))
    }
}

fn chain_versions(callee: &Function, chains: &[(Value, TypeId)]) -> Versions {
    let mut v = Versions {
        entry: HashMap::new(),
        end: HashMap::new(),
    };
    if chains.is_empty() {
        return v;
    }
    let entry = callee.entry().expect("verified callee");
    let cfg = analysis::cfg(callee);
    for &b in &cfg.rpo {
        for (k, &(p, t)) in chains.iter().enumerate() {
            let at_entry = if b == entry {
                Ver::Val(p)
            } else if let Some(&bp) = callee
                .block_params(b)
                .iter()
                .rev()
                .find(|&&x| callee.value_ty(x) == t)
            {
                Ver::Val(bp)
            } else {
                let mut seen: Vec<Ver> = cfg
                    .preds
                    .get(&b)
                    .into_iter()
                    .flatten()
                    .filter(|pb| cfg.reachable.contains(pb))
                    .map(|&pb| v.at_end(pb, k, chains))
                    .collect();
                seen.dedup();
                match seen.as_slice() {
                    [one] => *one,
                    [] => Ver::Val(p),
                    _ if seen.iter().all(|x| *x == seen[0]) => seen[0],
                    _ => Ver::Join(b),
                }
            };
            let mut at_end = at_entry;
            for &ci in &callee.blocks[b].insts {
                for r in callee.vpool.get(callee.insts[ci].results) {
                    if callee.value_ty(r) == t {
                        at_end = Ver::Val(r);
                    }
                }
            }
            v.entry.insert((b, k), at_entry);
            v.end.insert((b, k), at_end);
        }
    }
    v
}

/// A version's value in the caller: the copy of a callee value, or the
/// join parameter a block's copy gained.
fn resolve(
    ver: Ver,
    k: usize,
    vmap: &HashMap<Value, Value>,
    joins: &HashMap<(Block, usize), Value>,
) -> Value {
    match ver {
        Ver::Val(x) => vmap[&x],
        Ver::Join(b) => joins[&(b, k)],
    }
}

/// The extra arguments an edge from `from` to `to` passes: for each chain
/// `to`'s copy joins, `from`'s version at its end.
fn join_args(
    versions: &Versions,
    chains: &[(Value, TypeId)],
    from: Block,
    to: Block,
    vmap: &HashMap<Value, Value>,
    joins: &HashMap<(Block, usize), Value>,
) -> Vec<Value> {
    (0..chains.len())
        .filter(|&k| versions.at_entry(to, k, chains) == Ver::Join(to))
        .map(|k| resolve(versions.at_end(from, k, chains), k, vmap, joins))
        .collect()
}

/// Whether `f`'s reachable blocks form no cycle: no edge runs from a block
/// to one at or before it in reverse postorder.
fn acyclic(f: &Function) -> bool {
    let cfg = analysis::cfg(f);
    let index: HashMap<Block, usize> = cfg.rpo.iter().enumerate().map(|(i, &b)| (b, i)).collect();
    cfg.rpo.iter().all(|b| {
        cfg.preds
            .get(b)
            .into_iter()
            .flatten()
            .filter(|pb| cfg.reachable.contains(pb))
            .all(|pb| index.get(pb).is_some_and(|&i| i < index[b]))
    })
}
