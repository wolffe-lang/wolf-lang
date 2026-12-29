//! Region-aware memory optimization (`c055bf8` target 3 — the moat pass's
//! analysis half). The AA oracle's strongest answers are STRUCTURAL
//! here: effect tokens are per-region operands, so a load keyed by its
//! (token-version, address) pair is redundant exactly when the same
//! pair is available from a dominator — and a call that does not
//! consume a region's token PROVABLY cannot touch that region, so
//! availability rides across opaque calls for free. That is the
//! "holy grail" hoist (`read`-param and frozen loads CSE across
//! calls) falling out of the token discipline rather than a points-to
//! analysis; most may-alias queries never reach an oracle because the
//! chains never meet (reports/01 fact 2, mechanized).
//!
//! # Where that theorem stops: foreign roots (`430f5a4`, wolf-lang#83)
//!
//! "No token ⇒ no effect" holds for a region whose ROOT this function
//! owns or received: `region.new` and `stack.alloc` mint storage
//! nobody else can name, and a `mem.rN` entry parameter is a region
//! the caller lent — in both cases the only way to reach the memory is
//! through a token, and tokens are linear.
//!
//! It is FALSE for `region.foreign`. A foreign root names storage the
//! RUNTIME owns, and any function can mint its own root over it: a
//! callee writes a caller's container buffers while holding none of the
//! caller's tokens (`@stencil` in the kernel suite does exactly this).
//! The token is not exhaustive across a call boundary, so a call KILLS
//! every availability entry keyed on a foreign region's token. That
//! costs the cross-call CSE for container traffic only; every other
//! region keeps the full theorem.
//!
//! `7935cbd` declined the matching LLVM call-site fact for this reason and
//! recorded the hazard; `430f5a4` audited it, found no source-level dynamic
//! witness (see the note in `docs/backlog.md` on what blocks one today,
//! and why that is a lowering accident rather than a theorem), and
//! enforces the conservatism here so nothing rests on the accident.
//!
//! # The same hole, one door over (`0b6c37e`, wolf-lang#92)
//!
//! "The runtime owns it" is not the only way memory becomes reachable
//! without its token. A LOCAL region whose POINTER escaped is reachable
//! the same way: tokenless runtime seams (`__wolf_rt_print_str`-class)
//! take raw pointers and can write through them. `dse_dying_regions`
//! has refused to touch an escaped region since `c055bf8`;
//! `rle_and_forward` forwarded across one, which is the identical
//! hazard class as `430f5a4`'s and was a real gap rather than a tidiness
//! complaint.
//!
//! Both rules now key on ONE predicate, [`exhaustive_regions`], stated
//! once so nothing can drift: a call kills availability keyed on any
//! region whose token is not exhaustive, and so does entering a loop
//! whose body contains a call. `licm` asks the same question, and so —
//! deliberately — does the LLVM tier's call-site `!noalias` fact, which
//! is the half of `7935cbd`'s declined fact that has a theorem
//! (`wolf_wir::midend::exhaustive_regions` is public for exactly that).
//!
//! Clients shipped here:
//! - redundant-load elimination and store-to-load forwarding,
//!   dominator-scoped, keyed by (token version, address, type);
//! - dead-store elimination into DYING regions: a function-local
//!   region (rooted at `region.new`/`stack.alloc`, never an entry
//!   parameter — that memory is caller-visible) whose token chain
//!   feeds no load and no call is write-only; every store into it is
//!   unobservable and dies, `region.free` acting as bulk-dead-store.
//!
//! Store motion via token reordering is deliberately NOT here (v0
//! delta, recorded): reordering against calls would need schedule-
//! point reasoning (spec/07) — conservatism first.

use std::collections::{HashMap, HashSet};

use crate::entity::EntityRef;
use crate::ir::{Aux, Block, FuncId, Function, Inst, Module, Value};
use crate::ops::{ForeignRole, Opcode};
use crate::types::{TypeData, TypeId};
use crate::verify::{Invalidation, PassCtx, VerifyError};

use super::analysis;
use super::{ModView, OptStats, run_managed};

mod stack;

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    let (has_load, has_store) = {
        let f = &m.funcs[fid];
        let mut load = false;
        let mut store = false;
        for &b in &f.layout {
            for &i in &f.blocks[b].insts {
                match f.insts[i].op {
                    Opcode::Load => load = true,
                    Opcode::Store => store = true,
                    _ => {}
                }
                if load && store {
                    break;
                }
            }
            if load && store {
                break;
            }
        }
        (load, store)
    };
    if !has_load && !has_store {
        return Ok(false);
    }
    run_managed(m, fid, "memopt", verify_each, |f, view, ctx| {
        let mut changed = false;
        if has_load {
            let foreign = foreign_roles(f, view);
            let exhaustive = exhaustive_regions_counted(f, view, &mut stats.region_escape_insts);
            changed |= rle_and_forward(f, view, &foreign, &exhaustive, stats);
        }
        if has_store {
            changed |= dse_dying_regions(f, view, ctx, stats);
        }
        changed
    })
}

/// The regions this function roots with `region.foreign`, each with
/// its role (`430f5a4`). These are the regions whose tokens are NOT
/// exhaustive; every other region's is, so this map is exactly the
/// scope of both conservatism rules:
///
/// 1. a CALL may write foreign storage while consuming none of its
///    tokens (the callee mints its own root);
/// 2. two roots with the SAME role name the same class of storage, so
///    a store through one is a write the other's token does not
///    version — region identity is not the aliasing unit here, the
///    role is (the same rule the LLVM tier's scope classes follow).
pub(crate) fn foreign_roles(f: &Function, view: &ModView) -> HashMap<u32, ForeignRole> {
    let mut out = HashMap::new();
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            if f.insts[inst].op != Opcode::RegionForeign {
                continue;
            }
            if let Some(tok) = f.vpool.first(f.insts[inst].results)
                && let TypeData::Mem(r) = view.types.get(f.value_ty(tok))
                && let Aux::Int(code) = f.insts[inst].aux
                && let Some(role) = ForeignRole::from_code(code)
            {
                out.insert(crate::entity::EntityRef::as_u32(*r), role);
            }
        }
    }
    out
}

/// A function's foreign WRITE SET (`a3f537f`, the a5 licensor — #91's
/// signature-propagation absorbed exactly this far): the set of its
/// entry parameters it may store foreign storage through, or Unknown.
///
/// `Params(p)` is a THEOREM-BACKED claim: every store to foreign
/// storage anywhere in this function's transitive body (through its
/// own insts and its known callees) lands through a pointer chain
/// rooted at one of the listed entry parameters. The chain discipline
/// is the object graph the c04 mode theorems cover — `ptr.off` hops
/// plus the header→data-field load (a load whose TOKEN is the foreign
/// HEADER role): a container's header and buffer are one exclusive
/// graph under a `mut` mode, which is exactly why E1002 refuses the
/// same List as `mut` and `read` at one call. An element load is NOT a
/// chain hop, deliberately: a container of views could launder a
/// pointer to storage OUTSIDE the graph, and a store through it must
/// stay Unknown.
///
/// Everything unprovable is `Unknown`: external callees (no body in
/// the module), `call.ind` (no summary edge by design, `18931bc`), rc
/// traffic, stores whose chain does not root at an entry param, and
/// any op this walker has not classified. The rule is
/// binding — no fact without a proof — so the default is the blocking
/// answer, and the negative witnesses pin it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteSet {
    /// May store foreign storage only through these entry params
    /// (indices into the entry block's parameter list).
    Params(Vec<usize>),
    /// No bounded write set — blocks every license.
    Unknown,
}

/// Trace a pointer value to the entry parameter whose object graph it
/// addresses (the `a3f537f` chain discipline above), or `None`.
pub(crate) fn chain_root(
    f: &Function,
    view: &ModView,
    foreign: &HashMap<u32, ForeignRole>,
    mut v: Value,
) -> Option<Value> {
    let entry = *f.layout.first()?;
    loop {
        match f.values[v].def {
            crate::ir::ValueDef::Param(b, _) => {
                return if b == entry { Some(v) } else { None };
            }
            crate::ir::ValueDef::Result(inst, _) => match f.insts[inst].op {
                Opcode::PtrOff => v = f.vpool.at(f.insts[inst].args, 0),
                Opcode::Load => {
                    // Two hops stay inside the exclusive graph: the
                    // handle-slot deref (a `mut` param arrives as a
                    // pointer to the caller's handle cell — a
                    // NON-foreign region token, the lent slot) and the
                    // header→data-field load (foreign HEADER role).
                    // BUFFER-role loads are excluded deliberately:
                    // element cells are the only cells that can hold
                    // borrowed outside pointers today (views), and a
                    // chain through one would launder storage the
                    // theorem does not cover.
                    let args = f.insts[inst].args;
                    let tok = f.vpool.get_at(args, 1)?;
                    match token_role(f, view, foreign, tok) {
                        Some(ForeignRole::Header) | None => v = f.vpool.at(args, 0),
                        Some(ForeignRole::Buffer) => return None,
                    }
                }
                _ => return None,
            },
        }
    }
}

/// Compute every function's [`WriteSet`] by sweeping the whole module
/// until nothing changes (cycles and external callees are `Unknown`).
/// The answers [`WriteSetCache`] must give: it is checked against this
/// under `verify_each`.
fn write_sets(m: &Module) -> HashMap<String, WriteSet> {
    let view = ModView {
        types: &m.types,
        sigs: &m.sigs,
    };
    let mut out: HashMap<String, WriteSet> = HashMap::new();
    // Fixpoint by repeated sweeps (bounded by function count): a
    // callee later in the map order resolves on the next sweep. Names
    // resolve like the inliner's — by function name.
    let names: HashMap<&str, &Function> = m.funcs.values().map(|f| (f.name.as_str(), f)).collect();
    let mut changed = true;
    let mut rounds = 0usize;
    while changed && rounds <= m.funcs.len() {
        changed = false;
        rounds += 1;
        for f in m.funcs.values() {
            if out.contains_key(&f.name) {
                continue;
            }
            // None: depends on an unresolved callee — next sweep.
            let callee_of = |n: &str| match (names.get(n), out.get(n)) {
                (None, _) => Callee::External,
                (Some(_), None) => Callee::Pending,
                (Some(_), Some(ws)) => Callee::Known(ws),
            };
            if let Some(ws) = write_set_of(f, &view, callee_of) {
                out.insert(f.name.clone(), ws);
                changed = true;
            }
        }
    }
    // Anything unresolved (cycles) is Unknown.
    for f in m.funcs.values() {
        out.entry(f.name.clone()).or_insert(WriteSet::Unknown);
    }
    out
}

/// Instructions in `f`'s reachable layout.
fn body_len(f: &Function) -> usize {
    f.layout.iter().map(|&b| f.blocks[b].insts.len()).sum()
}

/// The write sets licm and hdrprom read, for one step of the pipeline
/// (one run of `optimize_one` over a fixed set of functions).
///
/// [`WriteSetCache::answers`] gives, for every name a pass looks up,
/// what [`write_sets`] gives for it on the module as it stands, and
/// computes nothing else (wolf-lang#1413): the names are the callees of
/// calls inside `fid`'s natural loops, the only ones licm and hdrprom
/// read, so a function without such a call costs no write-set work.
/// They are evaluated callees-first, and every answer is kept for the
/// rest of the step until a body it read changes. The caller reports
/// every body it may have changed through [`WriteSetCache::changed`]
/// before the next request.
#[derive(Default)]
pub(crate) struct WriteSetCache {
    /// Name to id over the step's functions, built on the first request
    /// (a step adds, removes and renames no function).
    index: Option<HashMap<String, FuncId>>,
    /// The answers kept.
    known: HashMap<FuncId, WriteSet>,
    /// For each function, the functions whose kept answer read its body
    /// or its answer — the ones a change to it invalidates.
    readers: HashMap<FuncId, HashSet<FuncId>>,
}

impl WriteSetCache {
    /// The write sets `fid`'s licm or hdrprom may look up for an already
    /// computed loop tree. Under `verify_each`, every answer is checked
    /// against [`write_sets`].
    pub(crate) fn answers_for_loops(
        &mut self,
        m: &Module,
        fid: FuncId,
        loops: &analysis::Loops,
        verify_each: bool,
        stats: &mut OptStats,
    ) -> HashMap<String, WriteSet> {
        stats.ws_requests += 1;
        let wanted = loop_callees_from_loops(&m.funcs[fid], loops);
        let mut out = HashMap::new();
        if wanted.is_empty() {
            return out;
        }
        let index = self
            .index
            .get_or_insert_with(|| m.funcs.iter().map(|(id, f)| (f.name.clone(), id)).collect());
        for name in wanted {
            // A callee outside the module has no entry, as in the sweep.
            let Some(&root) = index.get(&name) else {
                continue;
            };
            solve(m, index, &mut self.known, &mut self.readers, root, stats);
            out.insert(name, self.known[&root].clone());
        }
        if verify_each {
            let all = write_sets(m);
            for (name, ws) in &out {
                assert_eq!(
                    all.get(name),
                    Some(ws),
                    "write-set cache: `{name}` for `{}` differs from the whole-module sweep \
                     (wolf-lang#1413)",
                    m.funcs[fid].name
                );
            }
        }
        out
    }

    /// `fid`'s body may have changed since the last request: its answer
    /// goes, and so does every kept answer that read it.
    pub(crate) fn changed(&mut self, fid: FuncId) {
        let mut stack = vec![fid];
        while let Some(g) = stack.pop() {
            self.known.remove(&g);
            if let Some(readers) = self.readers.remove(&g) {
                stack.extend(readers);
            }
        }
    }
}

/// The callees of every `call` inside `loops`: the only names licm's and
/// hdrprom's licensing look up in a write-set map (`load_licensed`'s and
/// `try_loop`'s in-loop calls).
fn loop_callees_from_loops(
    f: &Function,
    loops: &analysis::Loops,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for l in &loops.loops {
        for &b in &l.blocks {
            for &inst in &f.blocks[b].insts {
                if f.insts[inst].op == Opcode::Call
                    && let Aux::Callee(ef) = f.insts[inst].aux
                {
                    out.insert(f.ext_funcs[ef].name.clone());
                }
            }
        }
    }
    out
}

/// Local write-set pre-check of a single function body without inspecting any
/// in-module callee bodies.
enum LocalScan {
    /// Provably `WriteSet::Unknown` regardless of every in-module callee
    /// (external call, indirect call, rc op, unrooted foreign store, or
    /// unclassified op). Needs no `readers` edges.
    Unknown,
    /// No locally-blocking ops. If `callees` is empty, `local_params` is
    /// already the final `WriteSet::Params`.
    Pending {
        local_params: Vec<usize>,
        callees: Vec<FuncId>,
    },
}

fn is_harmless_write_set_op(op: Opcode) -> bool {
    super::analysis::is_removable(op)
        || matches!(
            op,
            Opcode::IaddChk
                | Opcode::IsubChk
                | Opcode::ImulChk
                | Opcode::IdivChk
                | Opcode::IremChk
                | Opcode::UaddChk
                | Opcode::UsubChk
                | Opcode::UmulChk
                | Opcode::UdivChk
                | Opcode::UremChk
                | Opcode::Jmp
                | Opcode::Br
                | Opcode::Ret
                | Opcode::Trap
                | Opcode::RegionNew
                | Opcode::RegionAlloc
                | Opcode::RegionFree
                | Opcode::RegionForeign
                | Opcode::StackAlloc
        )
}

fn local_write_set_scan(
    f: &Function,
    view: &ModView,
    index: &HashMap<String, FuncId>,
) -> LocalScan {
    let Some(&entry) = f.layout.first() else {
        return LocalScan::Pending {
            local_params: Vec::new(),
            callees: Vec::new(),
        };
    };
    let entry_params = f.blocks[entry].params;
    let root_index = |root: Value| f.vpool.iter(entry_params).position(|p| p == root);
    let mut foreign: Option<HashMap<u32, ForeignRole>> = None;
    let mut local_params: Vec<usize> = Vec::new();
    let mut callees: Vec<FuncId> = Vec::new();
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            let op = f.insts[inst].op;
            match op {
                Opcode::Store => {
                    let args = f.insts[inst].args;
                    let Some(tok) = f.vpool.get_at(args, 2) else {
                        return LocalScan::Unknown;
                    };
                    let froles = foreign.get_or_insert_with(|| foreign_roles(f, view));
                    if token_role(f, view, froles, tok).is_none() {
                        continue;
                    }
                    let Some(root) = chain_root(f, view, froles, f.vpool.at(args, 1)) else {
                        return LocalScan::Unknown;
                    };
                    let Some(ix) = root_index(root) else {
                        return LocalScan::Unknown;
                    };
                    if !local_params.contains(&ix) {
                        local_params.push(ix);
                    }
                }
                Opcode::Call => {
                    let Aux::Callee(ef) = f.insts[inst].aux else {
                        return LocalScan::Unknown;
                    };
                    let Some(&cid) = index.get(f.ext_funcs[ef].name.as_str()) else {
                        return LocalScan::Unknown;
                    };
                    if !callees.contains(&cid) {
                        callees.push(cid);
                    }
                }
                Opcode::CallInd
                | Opcode::VaArg
                | Opcode::VaEnd
                | Opcode::RcDup
                | Opcode::RcDrop => {
                    return LocalScan::Unknown;
                }
                _ => {
                    if !is_harmless_write_set_op(op) {
                        return LocalScan::Unknown;
                    }
                }
            }
        }
    }
    local_params.sort_unstable();
    LocalScan::Pending {
        local_params,
        callees,
    }
}

/// Make sure `root`'s write set is in `known`: check each function locally
/// before exploring its callees, short-circuit as soon as any callee is
/// `Unknown` or closes a cycle on `open`, and only visit remaining callees
/// when needed. Because `WriteSet::Unknown` is absorbing in [`write_sets`],
/// this gives the exact same answer while avoiding dead transitive walks.
fn solve(
    m: &Module,
    index: &HashMap<String, FuncId>,
    known: &mut HashMap<FuncId, WriteSet>,
    readers: &mut HashMap<FuncId, HashSet<FuncId>>,
    root: FuncId,
    stats: &mut OptStats,
) {
    if known.contains_key(&root) {
        return;
    }
    let view = ModView {
        types: &m.types,
        sigs: &m.sigs,
    };
    stats.ws_bodies += 1;
    stats.ws_insts += body_len(&m.funcs[root]);
    let root_callees = match local_write_set_scan(&m.funcs[root], &view, index) {
        LocalScan::Unknown => {
            known.insert(root, WriteSet::Unknown);
            return;
        }
        LocalScan::Pending {
            local_params,
            callees,
        } => {
            if callees.is_empty() {
                known.insert(root, WriteSet::Params(local_params));
                return;
            }
            callees
        }
    };
    let mut open: HashSet<FuncId> = HashSet::new();
    open.insert(root);
    let mut stack: Vec<(FuncId, Vec<FuncId>, usize)> = vec![(root, root_callees, 0)];
    while let Some(top) = stack.last_mut() {
        if top.2 < top.1.len() {
            let g = top.0;
            let c = top.1[top.2];
            if open.contains(&c) {
                if c != g {
                    readers.entry(c).or_default().insert(g);
                }
                known.insert(g, WriteSet::Unknown);
                open.remove(&g);
                stack.pop();
                continue;
            }
            if let Some(ws) = known.get(&c) {
                if matches!(ws, WriteSet::Unknown) {
                    readers.entry(c).or_default().insert(g);
                    known.insert(g, WriteSet::Unknown);
                    open.remove(&g);
                    stack.pop();
                } else {
                    top.2 += 1;
                }
                continue;
            }
            stats.ws_bodies += 1;
            stats.ws_insts += body_len(&m.funcs[c]);
            match local_write_set_scan(&m.funcs[c], &view, index) {
                LocalScan::Unknown => {
                    known.insert(c, WriteSet::Unknown);
                    readers.entry(c).or_default().insert(g);
                    known.insert(g, WriteSet::Unknown);
                    open.remove(&g);
                    stack.pop();
                }
                LocalScan::Pending {
                    local_params,
                    callees,
                } => {
                    if callees.is_empty() {
                        known.insert(c, WriteSet::Params(local_params));
                        top.2 += 1;
                    } else {
                        // Leave `top.2` on `c` so `g` inspects `known[&c]`
                        // as soon as `c` finishes and short-circuits on Unknown.
                        open.insert(c);
                        stack.push((c, callees, 0));
                    }
                }
            }
            continue;
        }
        let (g, callees, _) = stack.pop().expect("nonempty");
        let f = &m.funcs[g];
        let callee_of = |n: &str| match index.get(n) {
            None => Callee::External,
            Some(id) => known.get(id).map_or(Callee::Pending, Callee::Known),
        };
        let ws = write_set_of(f, &view, callee_of).unwrap_or(WriteSet::Unknown);
        open.remove(&g);
        for c in callees {
            readers.entry(c).or_default().insert(g);
        }
        known.insert(g, ws);
    }
}

/// What a write-set evaluation knows about one callee name.
enum Callee<'a> {
    /// No body in this module.
    External,
    /// In this module, its write set not known yet.
    Pending,
    /// In this module, with this write set.
    Known(&'a WriteSet),
}

/// One function's write set given its callees' (None = a callee in
/// this module is not resolved yet).
fn write_set_of<'a>(
    f: &Function,
    view: &ModView,
    callee_of: impl Fn(&str) -> Callee<'a>,
) -> Option<WriteSet> {
    let foreign = foreign_roles(f, view);
    let Some(&entry) = f.layout.first() else {
        return Some(WriteSet::Params(Vec::new()));
    };
    let entry_params = f.blocks[entry].params;
    let root_index = |root: Value| f.vpool.iter(entry_params).position(|p| p == root);
    let mut params: Vec<usize> = Vec::new();
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            let op = f.insts[inst].op;
            let args = f.insts[inst].args;
            match op {
                Opcode::Store => {
                    // Only stores to FOREIGN storage concern callers;
                    // a store through a local region token stays this
                    // function's private business.
                    let Some(tok) = f.vpool.get_at(args, 2) else {
                        return Some(WriteSet::Unknown);
                    };
                    if token_role(f, view, &foreign, tok).is_none() {
                        continue;
                    }
                    let Some(root) = chain_root(f, view, &foreign, f.vpool.at(args, 1)) else {
                        return Some(WriteSet::Unknown);
                    };
                    let Some(ix) = root_index(root) else {
                        return Some(WriteSet::Unknown);
                    };
                    if !params.contains(&ix) {
                        params.push(ix);
                    }
                }
                Opcode::Call => {
                    let crate::ir::Aux::Callee(ef) = f.insts[inst].aux else {
                        return Some(WriteSet::Unknown);
                    };
                    match callee_of(f.ext_funcs[ef].name.as_str()) {
                        Callee::External => return Some(WriteSet::Unknown),
                        Callee::Pending => return None, // not resolved yet
                        Callee::Known(WriteSet::Unknown) => return Some(WriteSet::Unknown),
                        Callee::Known(WriteSet::Params(cps)) => {
                            for &ci in cps {
                                let Some(arg) = f.vpool.get_at(args, ci) else {
                                    return Some(WriteSet::Unknown);
                                };
                                let Some(root) = chain_root(f, view, &foreign, arg) else {
                                    return Some(WriteSet::Unknown);
                                };
                                let Some(ix) = root_index(root) else {
                                    return Some(WriteSet::Unknown);
                                };
                                if !params.contains(&ix) {
                                    params.push(ix);
                                }
                            }
                        }
                    }
                }
                Opcode::CallInd
                | Opcode::VaArg
                | Opcode::VaEnd
                | Opcode::RcDup
                | Opcode::RcDrop => {
                    return Some(WriteSet::Unknown);
                }
                _ => {
                    if !is_harmless_write_set_op(op) {
                        return Some(WriteSet::Unknown);
                    }
                }
            }
        }
    }
    params.sort_unstable();
    Some(WriteSet::Params(params))
}

/// Which foreign roles a set of blocks can write WITHOUT versioning any
/// foreign token those blocks carry (`430f5a4`). A call writes every role (it
/// mints its own roots); a store through a foreign token writes that
/// role for every OTHER root of it. Shared with `licm`, which asks the
/// same question about a loop body.
pub(crate) fn blocked_roles<'a>(
    f: &Function,
    view: &ModView,
    foreign: &HashMap<u32, ForeignRole>,
    blocks: impl IntoIterator<Item = &'a crate::ir::Block>,
) -> HashSet<ForeignRole> {
    let mut out = HashSet::new();
    if foreign.is_empty() {
        return out;
    }
    for &b in blocks {
        for &i in &f.blocks[b].insts {
            match f.insts[i].op {
                Opcode::Call | Opcode::CallInd | Opcode::VaArg | Opcode::VaEnd => {
                    out.extend(ForeignRole::ALL);
                }
                Opcode::Store => {
                    let args = f.vpool.get(f.insts[i].args);
                    if let Some(&tok) = args.get(2)
                        && let Some(role) = token_role(f, view, foreign, tok)
                    {
                        out.insert(role);
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// The regions whose token is EXHAUSTIVE — names every operation that
/// can reach their storage (`0b6c37e`, wolf-lang#92/#91).
///
/// This is the predicate BOTH conservatism rules and the LLVM tier's
/// call-site `!noalias` fact rest on, so it is stated once, here, and
/// deliberately errs small. A region qualifies when all four hold:
///
/// 1. **This function roots it**, at `region.new` or `stack.alloc`, OR
///    it is an entry-parameter region the caller lent. A
///    `region.foreign` root is the RUNTIME's and is never exhaustive
///    (`430f5a4`): any function may mint its own root over the same bytes.
///    A lent region qualifies only when NO pointer-typed entry
///    parameter escapes — the `(ptr, mem.rK)` pairing that says which
///    pointer belongs to which lent region is a lowering convention,
///    not a verified fact, so the question is asked once over all of
///    them rather than per region on the strength of adjacency.
/// 2. **No pointer into it escapes.** Tokenless runtime seams take raw
///    pointers (`__wolf_rt_print_str`-class), so a region whose address
///    reached a call, a store value, a return, an aggregate or a block
///    argument is reachable WITHOUT its token. `dse` has guarded this
///    since `c055bf8`; `rle_and_forward` did not, which is #92 — the same
///    hazard class as `430f5a4`'s, one door over.
/// 3. **Its handle is used only to allocate and free.** A `region.new`
///    handle is not a data pointer, so rule 2's provenance sweep does
///    not see it, but handing it to `__wolf_rt_region_ambient_enter`
///    lets a callee place allocations inside — the region stops being
///    this frame's private business.
/// 4. It is not also a foreign root (region ids are per function and
///    disjoint by construction, so this is a belt-and-braces read).
///
/// What it buys: for a region in this set, a call that does not take
/// its token provably cannot touch its memory. That is the theorem `7935cbd`
/// went looking for and could not have for FOREIGN regions; it holds
/// for these, and only for these.
pub(crate) fn exhaustive_regions(f: &Function, view: &ModView) -> HashSet<u32> {
    exhaustive_regions_counted(f, view, &mut 0)
}

pub(crate) fn exhaustive_regions_counted(
    f: &Function,
    view: &ModView,
    insts_walked: &mut usize,
) -> HashSet<u32> {
    let region_of = |ty: TypeId| -> Option<u32> {
        match view.types.get(ty) {
            TypeData::Mem(r) => Some(crate::entity::EntityRef::as_u32(*r)),
            _ => None,
        }
    };
    // Rule 1 & Rule 4: locally rooted regions, `region.new` handles, and
    // foreign roots collected in one pass.
    let mut rooted: HashSet<u32> = HashSet::new();
    let mut handles: Vec<(Value, u32)> = Vec::new();
    let mut foreign: HashSet<u32> = HashSet::new();
    for &b in &f.layout {
        for &i in &f.blocks[b].insts {
            let data = &f.insts[i];
            match data.op {
                Opcode::RegionNew => {
                    if let Some(tok) = f.vpool.get_at(data.results, 1)
                        && let Some(r) = region_of(f.value_ty(tok))
                    {
                        rooted.insert(r);
                        handles.push((f.vpool.at(data.results, 0), r));
                    }
                }
                Opcode::StackAlloc => {
                    if let Some(tok) = f.vpool.get_at(data.results, 1)
                        && let Some(r) = region_of(f.value_ty(tok))
                    {
                        rooted.insert(r);
                    }
                }
                Opcode::RegionForeign => {
                    if let Some(tok) = f.vpool.first(data.results)
                        && let Some(r) = region_of(f.value_ty(tok))
                        && let Aux::Int(code) = data.aux
                        && ForeignRole::from_code(code).is_some()
                    {
                        foreign.insert(r);
                    }
                }
                _ => {}
            }
        }
    }
    // Rule 3: a handle may only reach `region.alloc`/`region.free`, in
    // the handle position (operand 0 of both).
    if !handles.is_empty() {
        let mut handle_slot: Vec<u32> = vec![u32::MAX; f.values.len()];
        for (slot, &(h, _)) in handles.iter().enumerate() {
            handle_slot[h.index()] = slot as u32;
        }
        for &b in &f.layout {
            for &i in &f.blocks[b].insts {
                let data = &f.insts[i];
                let op = data.op;
                for (pos, a) in f.vpool.iter(data.args).enumerate() {
                    let s = handle_slot[a.index()];
                    if s == u32::MAX {
                        continue;
                    }
                    let ok = pos == 0 && matches!(op, Opcode::RegionAlloc | Opcode::RegionFree);
                    if !ok {
                        rooted.remove(&handles[s as usize].1);
                    }
                }
                // A handle riding a branch edge leaves this function's
                // sight exactly like any other escape.
                match data.aux {
                    Aux::Jump(bc) => {
                        for v in f.vpool.iter(bc.args) {
                            let s = handle_slot[v.index()];
                            if s != u32::MAX {
                                rooted.remove(&handles[s as usize].1);
                            }
                        }
                    }
                    Aux::Br(t, e) => {
                        for bc in [t, e] {
                            for v in f.vpool.iter(bc.args) {
                                let s = handle_slot[v.index()];
                                if s != u32::MAX {
                                    rooted.remove(&handles[s as usize].1);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // Rule 2: single multi-region escape sweep over all surviving rooted
    // regions.
    let escaped = analysis::escaped_regions_counted(f, view.types, &rooted, insts_walked);
    let mut out = rooted;
    for r in escaped {
        out.remove(&r);
    }
    // Lent regions: exhaustive together or not at all. Skip the pointer
    // escape walk when the entry block carries no lent `mem` parameters.
    if let Some(entry) = f.entry() {
        let params = f.blocks[entry].params;
        let has_mem = f
            .vpool
            .iter(params)
            .any(|p| region_of(f.value_ty(p)).is_some());
        if has_mem && !entry_ptrs_escape(f, entry) {
            for p in f.vpool.iter(params) {
                if let Some(r) = region_of(f.value_ty(p)) {
                    out.insert(r);
                }
            }
        }
    }
    // Rule 4, spelled out rather than argued: region ids are per
    // function and disjoint by construction, so a foreign root cannot
    // reach the set above — but this predicate is a SOUNDNESS gate for
    // two passes and a backend fact, and the one thing `430f5a4` established
    // is that a foreign root reaching a disjointness claim is how the
    // miscompile happens. Cheap check, no reliance on the argument.
    if !foreign.is_empty() {
        out.retain(|r| !foreign.contains(r));
    }
    out
}

/// Does any pointer-typed ENTRY parameter escape? Same escape rules as
/// [`analysis::escaped_regions_counted`] — a pointer is safe in a load/store
/// ADDRESS position, as a `ptr.off` base, and under `icmp`; anywhere
/// else (a call argument, a stored value, a return, an aggregate, a
/// block argument) it is published, and a tokenless seam can then write
/// the caller's memory without naming the token that roots it.
fn entry_ptrs_escape(f: &Function, entry: Block) -> bool {
    let mut ptrs = vec![false; f.values.len()];
    let mut count = 0usize;
    for p in f.vpool.iter(f.blocks[entry].params) {
        if f.value_ty(p) == crate::types::PTR {
            ptrs[p.index()] = true;
            count += 1;
        }
    }
    if count == 0 {
        return false;
    }
    // Close over `ptr.off` first, to a fixpoint: `f.layout` is block
    // order, which is not guaranteed to be a def-before-use order, so
    // a single forward sweep could miss a derived pointer.
    loop {
        let before = count;
        for &b in &f.layout {
            for &i in &f.blocks[b].insts {
                let data = &f.insts[i];
                if data.op == Opcode::PtrOff && ptrs[f.vpool.at(data.args, 0).index()] {
                    let dst = f.vpool.at(data.results, 0).index();
                    if !ptrs[dst] {
                        ptrs[dst] = true;
                        count += 1;
                    }
                }
            }
        }
        if count == before {
            break;
        }
    }
    for &b in &f.layout {
        for &i in &f.blocks[b].insts {
            let data = &f.insts[i];
            match data.op {
                // args = (addr, token): the address position is safe.
                // Provenance, closed above; comparing addresses reveals
                // nothing loadable.
                Opcode::Load | Opcode::PtrOff | Opcode::Icmp => {}
                // args = (value, addr, token): only the VALUE publishes.
                Opcode::Store => {
                    if ptrs[f.vpool.at(data.args, 0).index()] {
                        return true;
                    }
                }
                _ => {
                    if f.vpool.iter(data.args).any(|v| ptrs[v.index()]) {
                        return true;
                    }
                }
            }
            match data.aux {
                Aux::Jump(bc) => {
                    if f.vpool.iter(bc.args).any(|v| ptrs[v.index()]) {
                        return true;
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        if f.vpool.iter(bc.args).any(|v| ptrs[v.index()]) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// `v`'s foreign role, if `v` is a token naming a foreign region.
pub(crate) fn token_role(
    f: &Function,
    view: &ModView,
    foreign: &HashMap<u32, ForeignRole>,
    v: Value,
) -> Option<ForeignRole> {
    match view.types.get(f.value_ty(v)) {
        TypeData::Mem(r) => foreign.get(&crate::entity::EntityRef::as_u32(*r)).copied(),
        _ => None,
    }
}

/// Where an availability entry came from (metrics only).
#[derive(Clone, Copy)]
enum Src {
    Load,
    Store,
}

/// Redundant-load elimination + store-to-load forwarding, dominator-
/// scoped: an entry only fires when its defining block dominates the
/// use site (RPO guarantees dominators are visited first).
fn rle_and_forward(
    f: &mut Function,
    view: &ModView,
    foreign: &HashMap<u32, ForeignRole>,
    exhaustive: &HashSet<u32>,
    stats: &mut OptStats,
) -> bool {
    let cfg = analysis::cfg(f);
    let doms = analysis::dominators(&cfg);
    // The kill below is a LINEAR scan in RPO, and a back edge is not
    // linear: a call in a loop body runs before the header's second
    // visit, so an entry minted in the preheader is stale inside the
    // loop even though nothing killed it on the way there (`430f5a4` —
    // `licm`'s witness caught this in `memopt` first). Entering a loop
    // header therefore kills whatever that loop's body can write
    // without versioning a token; entries minted INSIDE the body are
    // re-minted every iteration and handled by the linear scan.
    let mut header_kill: HashMap<Block, (HashSet<ForeignRole>, bool)> = HashMap::new();
    if analysis::has_possible_loop(f) {
        let loops = analysis::loops(f, &cfg, &doms);
        for l in &loops.loops {
            let roles = blocked_roles(f, view, foreign, l.blocks.iter());
            let has_call = l
                .blocks
                .iter()
                .any(|&b| f.blocks[b].insts.iter().any(|&i| f.insts[i].op.is_call()));
            let e = header_kill
                .entry(l.header)
                .or_insert((HashSet::new(), false));
            e.0.extend(roles);
            e.1 |= has_call;
        }
        header_kill.retain(|_, (roles, has_call)| !roles.is_empty() || *has_call);
    }
    type AvailMap = HashMap<(Value, Value, TypeId), (Value, Block, Src)>;
    // Partition availability by invalidation domain so calls, foreign stores,
    // and loop headers clear only affected buckets instead of scanning
    // surviving exhaustive entries:
    // - `avail_exh`: exhaustive local regions (and non-Mem) — never killed by
    //   calls, foreign stores, or loop headers;
    // - `avail_foreign`: foreign regions keyed by `ForeignRole` (never in
    //   `exhaustive`) — killed per role by foreign stores/headers and cleared
    //   wholesale by calls;
    // - `avail_nonexh_local`: non-exhaustive non-foreign regions (escaped local
    //   regions) — cleared wholesale by calls and call-bearing loop headers.
    let mut avail_exh: AvailMap = HashMap::new();
    let mut avail_foreign: HashMap<ForeignRole, AvailMap> = HashMap::new();
    let mut avail_nonexh_local: AvailMap = HashMap::new();
    let has_fact = super::fact_mentioned_values(f);
    let mut repl: HashMap<Value, Value> = HashMap::new();
    let mut changed = false;
    for &b in &cfg.rpo {
        if let Some((roles, has_call)) = header_kill.get(&b) {
            // The back-edge argument for the #92 guard: a call in the body
            // runs before the header's second visit, so an entry minted in
            // the preheader over a NON-exhaustive region (every foreign one
            // among them) is stale inside the loop even though the linear
            // scan never passed the call on the way in.
            if *has_call {
                stats.memopt_avail_scans += avail_nonexh_local.len();
                avail_nonexh_local.clear();
                for bucket in avail_foreign.values() {
                    stats.memopt_avail_scans += bucket.len();
                }
                avail_foreign.clear();
            } else {
                for role in roles {
                    if let Some(dropped) = avail_foreign.remove(role) {
                        stats.memopt_avail_scans += dropped.len();
                    }
                }
            }
        }
        let insts = std::mem::take(&mut f.blocks[b].insts);
        let mut kept: Vec<Inst> = Vec::with_capacity(insts.len());
        for inst in insts {
            // Resolve operands eagerly so keys are canonical.
            if !repl.is_empty() {
                let args_list = f.insts[inst].args;
                for i in 0..args_list.len() {
                    let v = f.vpool.at(args_list, i);
                    let r = analysis::resolve(&repl, v);
                    if r != v {
                        f.vpool.set(args_list, i, r);
                    }
                }
                match f.insts[inst].aux {
                    Aux::Jump(bc) => resolve_edge(f, bc, &repl),
                    Aux::Br(t, e) => {
                        resolve_edge(f, t, &repl);
                        resolve_edge(f, e, &repl);
                    }
                    _ => {}
                }
            }
            let op = f.insts[inst].op;
            match op {
                Opcode::Load => {
                    let args_list = f.insts[inst].args;
                    let (p, tok) = (f.vpool.at(args_list, 0), f.vpool.at(args_list, 1));
                    let res = f.vpool.at(f.insts[inst].results, 0);
                    let ty = f.value_ty(res);
                    let role = token_role(f, view, foreign, tok);
                    let is_exh = role.is_none()
                        && match view.types.get(f.value_ty(tok)) {
                            TypeData::Mem(r) => {
                                exhaustive.contains(&crate::entity::EntityRef::as_u32(*r))
                            }
                            _ => true,
                        };
                    let hit = if let Some(role) = role {
                        avail_foreign.get(&role).and_then(|m| m.get(&(tok, p, ty)))
                    } else if is_exh {
                        avail_exh.get(&(tok, p, ty)).or_else(|| {
                            let old = stack::earlier(f, view, exhaustive, &has_fact, inst)?;
                            avail_exh
                                .get(&(old, p, ty))
                                .filter(|v| matches!(v.2, Src::Store))
                        })
                    } else {
                        avail_nonexh_local.get(&(tok, p, ty))
                    };
                    if let Some((val, src)) = stack::reaching(hit, &doms, b) {
                        repl.insert(res, val);
                        match src {
                            Src::Load => stats.loads_eliminated += 1,
                            Src::Store => stats.stores_forwarded += 1,
                        }
                        changed = true;
                        continue; // load dropped
                    }
                    if let Some(role) = role {
                        avail_foreign
                            .entry(role)
                            .or_default()
                            .insert((tok, p, ty), (res, b, Src::Load));
                    } else if is_exh {
                        avail_exh.insert((tok, p, ty), (res, b, Src::Load));
                    } else {
                        avail_nonexh_local.insert((tok, p, ty), (res, b, Src::Load));
                    }
                }
                Opcode::Store => {
                    let args_list = f.insts[inst].args;
                    let (v, p, tok) = (
                        f.vpool.at(args_list, 0),
                        f.vpool.at(args_list, 1),
                        f.vpool.at(args_list, 2),
                    );
                    let ty = f.value_ty(v);
                    let m2 = f.vpool.at(f.insts[inst].results, 0);
                    // A store into foreign storage is a write EVERY
                    // same-role foreign root can see (`430f5a4`), and the
                    // other roots' chains do not version against it —
                    // so their entries die here, by hand. For a local
                    // region the version keying below is the whole
                    // story.
                    if let Some(role) = token_role(f, view, foreign, tok)
                        && let Some(dropped) = avail_foreign.remove(&role)
                    {
                        stats.memopt_avail_scans += dropped.len();
                    }
                    // The stored value is available at the successor
                    // version; the consumed version's entries go stale
                    // by keying (no future op can name it).
                    if let Some(role) = token_role(f, view, foreign, m2) {
                        avail_foreign
                            .entry(role)
                            .or_default()
                            .insert((m2, p, ty), (v, b, Src::Store));
                    } else if match view.types.get(f.value_ty(m2)) {
                        TypeData::Mem(r) => {
                            exhaustive.contains(&crate::entity::EntityRef::as_u32(*r))
                        }
                        _ => true,
                    } {
                        avail_exh.insert((m2, p, ty), (v, b, Src::Store));
                    } else {
                        avail_nonexh_local.insert((m2, p, ty), (v, b, Src::Store));
                    }
                }
                // A call rides over exactly the regions whose token is
                // EXHAUSTIVE, and no others (`0b6c37e`, #92 — this used to
                // drop only the FOREIGN entries, which was `430f5a4`'s rule
                // and half the story).
                //
                // - foreign regions: never exhaustive. The callee mints
                //   its own root over the same runtime memory (`430f5a4`).
                // - a local region whose pointer ESCAPED: reachable
                //   through a raw pointer with no token operand, which
                //   is how `__wolf_rt_print_str`-class seams work.
                //   `dse_dying_regions` has refused to touch these
                //   since `c055bf8`; this pass forwarded across them, which
                //   is the same hazard class one door over (#92).
                // - everything else: no token, no effect. That is the
                //   token discipline's whole dividend and it survives
                //   intact.
                Opcode::Call | Opcode::CallInd | Opcode::VaArg | Opcode::VaEnd => {
                    stats.memopt_avail_scans += avail_nonexh_local.len();
                    avail_nonexh_local.clear();
                    for bucket in avail_foreign.values() {
                        stats.memopt_avail_scans += bucket.len();
                    }
                    avail_foreign.clear();
                }
                _ => {}
            }
            kept.push(inst);
        }
        f.blocks[b].insts = kept;
    }
    if !repl.is_empty() {
        analysis::replace_uses(f, &repl);
    }
    changed
}

fn resolve_edge(f: &mut Function, bc: crate::ir::BlockCall, repl: &HashMap<Value, Value>) {
    for i in 0..bc.args.len() {
        let v = f.vpool.at(bc.args, i);
        let r = analysis::resolve(repl, v);
        if r != v {
            f.vpool.set(bc.args, i, r);
        }
    }
}

/// Dead-store elimination into dying regions. Per region: find the
/// chain root; if it is a local allocation and NO load reads the
/// region's tokens and NO call consumes one, every store on the chain
/// is unobservable — delete them all, splicing each consumed token to
/// its successor's uses.
fn dse_dying_regions(
    f: &mut Function,
    view: &ModView,
    ctx: &mut PassCtx,
    stats: &mut OptStats,
) -> bool {
    // Region id -> (has local root, observed by load/call, params seen).
    #[derive(Default)]
    struct RegionUse {
        local_root: bool,
        entry_root: bool,
        observed: bool,
        frozen: bool,
        stores: Vec<Inst>,
    }
    let mut regions: HashMap<u32, RegionUse> = HashMap::new();
    let region_of = |view: &ModView, ty: TypeId| -> Option<u32> {
        match view.types.get(ty) {
            TypeData::Mem(r) => Some(crate::entity::EntityRef::as_u32(*r)),
            _ => None,
        }
    };
    if let Some(entry) = f.entry() {
        for p in f.vpool.iter(f.blocks[entry].params) {
            if let Some(r) = region_of(view, f.value_ty(p)) {
                regions.entry(r).or_default().entry_root = true;
            }
        }
    }
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            let data = &f.insts[inst];
            let op = data.op;
            match op {
                Opcode::RegionNew | Opcode::StackAlloc => {
                    if let Some(tok) = f.vpool.get_at(data.results, 1)
                        && let Some(r) = region_of(view, f.value_ty(tok))
                    {
                        regions.entry(r).or_default().local_root = true;
                    }
                }
                // A foreign region's storage OUTLIVES the frame (`c7b7f02`:
                // the runtime owns it), so its stores are observable
                // exactly like a caller's — an entry root, never dying.
                Opcode::RegionForeign => {
                    if let Some(tok) = f.vpool.first(data.results)
                        && let Some(r) = region_of(view, f.value_ty(tok))
                    {
                        regions.entry(r).or_default().entry_root = true;
                    }
                }
                Opcode::Load => {
                    if let Some(r) = region_of(view, f.value_ty(f.vpool.at(data.args, 1))) {
                        regions.entry(r).or_default().observed = true;
                    }
                }
                Opcode::Call | Opcode::CallInd | Opcode::VaArg | Opcode::VaEnd => {
                    for a in f.vpool.iter(data.args) {
                        if let Some(r) = region_of(view, f.value_ty(a)) {
                            regions.entry(r).or_default().observed = true;
                        }
                    }
                }
                Opcode::SyncFreeze | Opcode::RcDup | Opcode::RcDrop => {
                    // Frozen/shared chains: leave untouched (freezing
                    // implies later reads; rc implies shared owners).
                    for a in f.vpool.iter(data.args) {
                        if let Some(r) = region_of(view, f.value_ty(a)) {
                            regions.entry(r).or_default().frozen = true;
                        }
                    }
                }
                Opcode::Store => {
                    if let Some(r) = region_of(view, f.value_ty(f.vpool.at(data.args, 2))) {
                        regions.entry(r).or_default().stores.push(inst);
                    }
                }
                _ => {}
            }
        }
    }
    let candidates: HashSet<u32> = regions
        .iter()
        .filter(|(_, u)| {
            u.local_root && !u.entry_root && !u.observed && !u.frozen && !u.stores.is_empty()
        })
        .map(|(&r, _)| r)
        .collect();
    if candidates.is_empty() {
        return false;
    }
    // Tokenless read seams (`__wolf_rt_print_str`-class calls take
    // raw pointers): a region whose pointer ESCAPED is readable
    // without its token — not dying, stores stay.
    let escaped = analysis::escaped_regions_counted(
        f,
        view.types,
        &candidates,
        &mut stats.region_escape_insts,
    );
    let mut dying: Vec<u32> = candidates
        .into_iter()
        .filter(|r| !escaped.contains(r))
        .collect();
    dying.sort_unstable();
    if dying.is_empty() {
        return false;
    }
    let facts_by_val = super::facts_by_value(f);
    let mut is_dead = vec![false; f.insts.len()];
    let mut repl: HashMap<Value, Value> = HashMap::new();
    for r in dying {
        for &st in &regions[&r].stores {
            let consumed = f.vpool.at(f.insts[st].args, 2);
            let succ = f.vpool.at(f.insts[st].results, 0);
            repl.insert(succ, consumed);
            if let Some(ids) = facts_by_val.get(&succ) {
                for &id in ids {
                    ctx.invalidate(id, Invalidation::ValueDeleted);
                }
            }
            is_dead[st.index()] = true;
            stats.dead_stores += 1;
        }
    }
    for i in 0..f.layout.len() {
        let b = f.layout[i];
        f.blocks[b].insts.retain(|inst| !is_dead[inst.index()]);
    }
    analysis::replace_uses(f, &repl);
    true
}
