//! LICM (`c055bf8` target 5): loop-invariant loads and pure trap-free ops
//! hoist to the preheader.
//!
//! A load hoists when its address AND its token are defined outside
//! the loop. An outside-defined token is the whole analysis (the fact
//! made it a lookup): if anything in the loop stored to that region,
//! the loop body would consume the token and mint successors — the
//! outside definition could not be the load's operand. Frozen tokens
//! (`sync.freeze` results, never invalidated) are the special case
//! that needs no case: they satisfy the same test forever.
//!
//! # The one region where that argument fails (`430f5a4`, wolf-lang#83)
//!
//! "Anything that wrote this region would have consumed the token"
//! assumes the token names every writer. A `region.foreign` root does
//! not: it names storage the RUNTIME owns, and a callee mints its own
//! root over the same bytes rather than receiving one (`@stencil`).
//! So a call inside the loop can write foreign memory while leaving the
//! loop's foreign token defined outside it, and the load would hoist
//! over a write it cannot see.
//!
//! The rule: a load on a FOREIGN token does not hoist out of a loop
//! that contains a call.
//!
//! # The same argument, one door over (`0b6c37e`, wolf-lang#92)
//!
//! "The runtime owns it" is not the only way memory becomes reachable
//! without its token. A LOCAL region whose pointer ESCAPED is reachable
//! the same way — tokenless runtime seams take raw pointers, and a call
//! in the loop body can write through one while the loop's token sits
//! outside, untouched. `memopt`'s `dse` has guarded escape since `c055bf8`;
//! nothing here did.
//!
//! So the rule generalizes: a load does not hoist out of a loop
//! containing a call unless its region's token is EXHAUSTIVE
//! ([`super::memopt::exhaustive_regions`] — rooted here or lent, no
//! pointer escaped, no handle handed out). Foreign roots are never
//! exhaustive, so the `430f5a4` rule is the special case rather than the
//! whole story. Regions that ARE exhaustive are untouched, which is the
//! token discipline's dividend and why the conservatism stays narrow.
//!
//! Speculation is safe by construction: safe-tier WIR loads cannot
//! trap (a live token is structural validity — reports/01), so a load
//! that ran conditionally may run unconditionally in the preheader.
//! Checked arithmetic, by the same coin, does NOT hoist (X3: running
//! a maybe-skipped check unconditionally could ADD a trap — verdicts
//! are sacred); the range pass rewrites proven checks to wrap forms,
//! which hoist here like any pure op.
//!
//! Induction-variable simplification beyond the canonical header-
//! parameter shape is deliberately absent — LLVM's indvars stays
//! rented (non-target); the wrap rewrites are what unlock it.
//!
//! # The license the theorems always offered (`a3f537f`, #98's a5 half)
//!
//! Both conservatisms above answer "could ANYTHING in this loop write
//! the storage this load reads?" with role- and call-granularity. But
//! the c04 mode theorems are finer: a callee whose WRITE SET is
//! provably confined to the object graphs of its `mut` parameters
//! ([`super::memopt::WriteSetCache`], #91 absorbed exactly this far)
//! cannot write a load whose chain roots at a DIFFERENT entry
//! parameter — `mut` is exclusive, which is the theorem G7 records as
//! "buffer disjointness is a checker theorem nobody spends". So a
//! foreign-token load with a param-rooted chain is LICENSED past a
//! call (or a same-role store) when every foreign write in the loop —
//! direct or through a known callee — lands through a different,
//! `excl.mut`-backed entry parameter. Anything unprovable (an external
//! or indirect callee, rc traffic, an unrooted chain) licenses
//! nothing, and the negative witnesses pin that.

use std::collections::HashSet;

use crate::entity::EntityRef;
use crate::facts::{FactKind, Just};
use crate::ir::{Aux, Block, FuncId, Inst, Module, Value, ValueDef};
use crate::ops::{ForeignRole, Opcode};
use crate::verify::VerifyError;

use super::analysis;
use super::{OptStats, run_managed};

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    stats: &mut OptStats,
    ws: &mut super::memopt::WriteSetCache,
) -> Result<bool, VerifyError> {
    if !analysis::has_possible_loop(&m.funcs[fid]) {
        stats.ws_requests += 1;
        return Ok(false);
    }
    let (cfg, loops) = {
        let f = &m.funcs[fid];
        let cfg = analysis::cfg(f);
        let doms = analysis::dominators(&cfg);
        let loops = analysis::loops(f, &cfg, &doms);
        (cfg, loops)
    };
    if loops.loops.is_empty() {
        stats.ws_requests += 1;
        return Ok(false);
    }
    let wsets = ws.answers_for_loops(m, fid, &loops, verify_each, stats);
    run_managed(m, fid, "licm", verify_each, |f, view, _ctx| {
        let foreign = super::memopt::foreign_roles(f, view);
        let mut exhaustive: Option<HashSet<u32>> = None;
        let mut inst_block: Vec<Block> = vec![Block::new(0); f.insts.len()];
        for &b in &f.layout {
            for &i in &f.blocks[b].insts {
                inst_block[i.index()] = b;
            }
        }
        // wolf-lang#388 (#146's second half): the subjects of a guard-justified
        // noalias fact are the versioner's identity `ptr.off` copies,
        // defined in the fast preheader so the claim is confined to
        // the path the guard proved. They are pure and their operands
        // are invariant, so an enclosing loop would hoist them out of
        // the guarded region — past the guard's taken edge, where the
        // verifier refuses them (`[fact-just]`) and where simplify's
        // GVN then folds a SECOND versioned loop's copy onto them,
        // carrying one guard's claim onto another guard's path
        // (`sc_muladd`: a nested versioned loop, then a sequential
        // one). A subject never moves; everything else may.
        let guard_subjects: HashSet<Value> = f
            .facts
            .values()
            .filter_map(|fd| match (fd.kind, fd.just) {
                (FactKind::Noalias(a, b), Just::Guard(_)) => Some([a, b]),
                _ => None,
            })
            .flatten()
            .collect();
        let mut changed = false;
        let mut in_loop = vec![false; f.blocks.len()];
        let mut is_hoisted = vec![false; f.insts.len()];
        // Outermost-first (larger loops first) so hoisted code can
        // cascade outward across the fixpoint iterations of the
        // pipeline (one round per pass run — D4 budgets).
        let mut order: Vec<usize> = (0..loops.loops.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(loops.loops[i].blocks.len()));
        for li in order {
            let l = &loops.loops[li];
            // Preheader: the unique out-of-loop predecessor of the
            // header, jumping straight at it.
            let preds = cfg.preds(l.header);
            let outside: Vec<Block> = preds
                .iter()
                .copied()
                .filter(|p| !l.blocks.contains(p))
                .collect();
            let [ph] = outside[..] else { continue };
            let Some(&term) = f.blocks[ph].insts.last() else {
                continue;
            };
            if !matches!(f.insts[term].aux, Aux::Jump(_)) {
                continue; // a br into the header: no clean landing pad
            }
            for &b in &l.blocks {
                in_loop[b.index()] = true;
            }
            // What in this loop can write foreign storage WITHOUT
            // versioning a foreign token the loop carries (`430f5a4`):
            // - any call (the callee mints its own root over the same
            //   runtime memory and never names the caller's token);
            // - a store through some OTHER same-role foreign root,
            //   whose chain is a different chain entirely.
            // Either one blocks a foreign-token load from hoisting,
            // however loop-invariant that token looks. Local regions
            // are untouched: there the token really is exhaustive.
            let blocked: HashSet<ForeignRole> =
                super::memopt::blocked_roles(f, view, &foreign, l.blocks.iter());
            // The #92 half (`0b6c37e`): the same argument, for a LOCAL region
            // whose pointer escaped. A tokenless seam takes a raw
            // pointer and can write through it, so a call in the body
            // is a write the loop's outside-defined token never sees —
            // exactly the foreign case, with escape standing in for
            // "the runtime owns it".
            let body_has_call = l
                .blocks
                .iter()
                .any(|&b| f.blocks[b].insts.iter().any(|&i| f.insts[i].op.is_call()));
            // One sweep per loop: collect hoistable instructions in
            // deterministic block order.
            let mut hoist: Vec<(Block, Inst)> = Vec::new();
            let mut hoisted_vals: HashSet<Value> = HashSet::new();
            for &b in &cfg.rpo {
                stats.licm_block_visits += 1;
                if !in_loop[b.index()] {
                    continue;
                }
                for &inst in &f.blocks[b].insts {
                    let op = f.insts[inst].op;
                    let invariant_ok = match op {
                        Opcode::Load => true,
                        _ => analysis::is_removable(op) && op != Opcode::Load,
                    };
                    if !invariant_ok || op.is_terminator() {
                        continue;
                    }
                    if !guard_subjects.is_empty()
                        && f.vpool
                            .iter(f.insts[inst].results)
                            .any(|r| guard_subjects.contains(&r))
                    {
                        continue;
                    }
                    let args = f.insts[inst].args;
                    if op == Opcode::Load
                        && let Some(tok) = f.vpool.get_at(args, 1)
                        && let Some(role) = super::memopt::token_role(f, view, &foreign, tok)
                        && blocked.contains(&role)
                        && !load_licensed(f, view, &foreign, &l.blocks, inst, &wsets)
                    {
                        continue;
                    }
                    if op == Opcode::Load
                        && body_has_call
                        && let Some(tok) = f.vpool.get_at(args, 1)
                        && let crate::types::TypeData::Mem(r) = view.types.get(f.value_ty(tok))
                    {
                        let exh = exhaustive
                            .get_or_insert_with(|| super::memopt::exhaustive_regions(f, view));
                        if !exh.contains(&r.as_u32())
                            && !(super::memopt::token_role(f, view, &foreign, tok).is_some()
                                && load_licensed(f, view, &foreign, &l.blocks, inst, &wsets))
                        {
                            continue;
                        }
                    }
                    let all_invariant = f.vpool.iter(args).all(|a| {
                        stats.licm_def_scans += 1;
                        let in_l = match f.values[a].def {
                            ValueDef::Param(def_b, _) => in_loop[def_b.index()],
                            ValueDef::Result(def_i, _) => {
                                in_loop[inst_block[def_i.index()].index()]
                            }
                        };
                        !in_l || hoisted_vals.contains(&a)
                    });
                    if !all_invariant {
                        continue;
                    }
                    hoist.push((b, inst));
                    for r in f.vpool.iter(f.insts[inst].results) {
                        hoisted_vals.insert(r);
                    }
                }
            }
            for &b in &l.blocks {
                in_loop[b.index()] = false;
            }
            if hoist.is_empty() {
                continue;
            }
            // Move: remove from source blocks in one batch and splice
            // before the preheader's terminator in collected order
            // (defs before uses by construction).
            let mut touched_blocks: Vec<Block> = Vec::new();
            for &(b, inst) in &hoist {
                is_hoisted[inst.index()] = true;
                inst_block[inst.index()] = ph;
                if touched_blocks.last() != Some(&b) {
                    touched_blocks.push(b);
                }
                match f.insts[inst].op {
                    Opcode::Load => stats.loads_hoisted += 1,
                    _ => stats.invariants_hoisted += 1,
                }
            }
            for b in touched_blocks {
                f.blocks[b].insts.retain(|i| !is_hoisted[i.index()]);
            }
            let tpos = f.blocks[ph].insts.len() - 1;
            f.blocks[ph]
                .insts
                .splice(tpos..tpos, hoist.iter().map(|&(_, inst)| inst));
            for &(_, inst) in &hoist {
                is_hoisted[inst.index()] = false;
            }
            changed = true;
        }
        changed
    })
}

/// Is this foreign-token load licensed to hoist past everything in
/// `blocks` (`a3f537f`)? True iff the load's address chain roots at an
/// entry parameter and EVERY foreign write in the blocks — a direct
/// store or a call with a known write set — lands through a different
/// entry parameter carrying the `excl.mut` theorem. See the module
/// doc; the default is No.
fn load_licensed(
    f: &crate::ir::Function,
    view: &super::ModView,
    foreign: &std::collections::HashMap<u32, crate::ops::ForeignRole>,
    blocks: &std::collections::BTreeSet<Block>,
    load: Inst,
    wsets: &std::collections::HashMap<String, super::memopt::WriteSet>,
) -> bool {
    let addr = f.vpool.get(f.insts[load].args)[0];
    let Some(root) = super::memopt::chain_root(f, view, foreign, addr) else {
        return false;
    };
    // One writer check, shared by the store and call arms: the write
    // chain must root at a DIFFERENT entry param that carries the
    // exclusivity theorem.
    let disjoint_writer = |wv: Value| -> bool {
        match super::memopt::chain_root(f, view, foreign, wv) {
            Some(wroot) => wroot != root && super::memopt::param_excl_mut(f, wroot),
            None => false,
        }
    };
    for &b in blocks {
        for &i in &f.blocks[b].insts {
            let args = f.vpool.get(f.insts[i].args);
            match f.insts[i].op {
                Opcode::Store => {
                    let Some(&tok) = args.get(2) else {
                        return false;
                    };
                    if super::memopt::token_role(f, view, foreign, tok).is_none() {
                        continue; // a local-region store: different memory
                    }
                    if !disjoint_writer(args[1]) {
                        return false;
                    }
                }
                Opcode::Call => {
                    let Aux::Callee(ef) = f.insts[i].aux else {
                        return false;
                    };
                    match wsets.get(f.ext_funcs[ef].name.as_str()) {
                        Some(super::memopt::WriteSet::Params(ps)) => {
                            for &pi in ps {
                                let Some(&arg) = args.get(pi) else {
                                    return false;
                                };
                                if !disjoint_writer(arg) {
                                    return false;
                                }
                            }
                        }
                        _ => return false, // external, indirect, unknown
                    }
                }
                Opcode::CallInd
                | Opcode::VaArg
                | Opcode::VaEnd
                | Opcode::RcDup
                | Opcode::RcDrop => return false,
                _ => {}
            }
        }
    }
    true
}
