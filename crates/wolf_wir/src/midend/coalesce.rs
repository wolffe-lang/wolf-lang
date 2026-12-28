//! Bump-allocation coalescing (amendment 2): consecutive constant-size
//! allocations from ONE region fuse into a single `region.alloc`, the
//! followers becoming `ptr.off`s at 16-aligned offsets — one runtime
//! bump instead of k (frees need no accounting: the region frees
//! wholesale, riding the region effect token as ever).
//!
//! Adjacency is judged on the TOKEN CHAIN inside one block: the next
//! allocation must consume the previous one's token directly, with no
//! CALL anywhere between them in program order. The token gives the
//! semantic barrier (anything consuming the chain breaks the run);
//! the no-call rule is the schedule-point conservatism (spec/07):
//! every runtime call is a potential scheduling decision, and the
//! allocator's observable state must not change across one. A spawn
//! is a call — no coalescing across spawn edges, by construction.
//!
//! The fused chunks keep the runtime's 16-byte alignment contract
//! (report 10 delta 2): offsets are multiples of 16.

use std::collections::HashMap;

use crate::entity::EntityRef;
use crate::facts::{FactData, FactKind, Just};
use crate::ir::{Aux, Block, FuncId, Inst, Module, Value};
use crate::ops::Opcode;
use crate::types::TypeData;
use crate::verify::{Invalidation, VerifyError};

use super::analysis;
use super::{OptStats, Thresholds, run_managed_counted};

#[derive(Clone, Copy)]
enum InstAction {
    Keep,
    Prepend(Inst),
    Replace2(Inst, Inst),
}

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    let max = th.coalesce_max_bytes;
    let mut fused_total = 0usize;
    let (changed, custody) =
        run_managed_counted(m, fid, "coalesce", verify_each, |f, view, ctx| {
            let init_insts = f.insts.len();
            let mut actions: Vec<InstAction> = Vec::new();
            let mut block_dirty: Vec<bool> = Vec::new();
            let mut dirty_blocks: Vec<Block> = Vec::new();
            let mut repl: HashMap<Value, Value> = HashMap::new();
            let mut follower_leader: HashMap<Value, Value> = HashMap::new();
            let mut changed = false;

            let blocks: Vec<Block> = f.layout.clone();
            for b in blocks {
                // Find runs: leader alloc + followers chained directly off
                // its token, same handle, const sizes, no call between.
                let insts = f.blocks[b].insts.clone();
                let mut i = 0usize;
                while i < insts.len() {
                    let leader = insts[i];
                    if !is_const_alloc(f, leader) {
                        i += 1;
                        continue;
                    }
                    let largs = f.vpool.get(f.insts[leader].args);
                    let (handle, lsize) =
                        (largs[0], analysis::const_int(f, largs[1]).expect("const"));
                    let lres = f.vpool.get(f.insts[leader].results);
                    let (lp, mut chain_tok) = (lres[0], lres[1]);
                    let mut run: Vec<(Inst, i64)> = Vec::new();
                    let mut total = (lsize as u64).div_ceil(16) * 16;
                    let mut j = i + 1;
                    while j < insts.len() {
                        let cand = insts[j];
                        let op = f.insts[cand].op;
                        if op.is_call() {
                            break; // schedule point — hard barrier
                        }
                        let cargs = f.vpool.get(f.insts[cand].args);
                        if is_const_alloc(f, cand) && cargs[0] == handle && cargs[2] == chain_tok {
                            let sz = analysis::const_int(f, cargs[1]).expect("const");
                            let padded = (sz as u64).div_ceil(16) * 16;
                            if total + padded > max {
                                break;
                            }
                            run.push((cand, total as i64));
                            total += padded;
                            chain_tok = f.vpool.get(f.insts[cand].results)[1];
                            j += 1;
                            continue;
                        }
                        // Anything else that consumes the current chain
                        // token ends the run (stores, frees, freezes...).
                        if cargs.contains(&chain_tok) {
                            break;
                        }
                        j += 1;
                    }
                    if run.is_empty() {
                        i += 1;
                        continue;
                    }
                    // Fuse: grow the leader, rewrite followers in exact original
                    // instruction/value creation order, batching block rebuilds,
                    // use replacement, and fact custody across all runs.
                    if !changed {
                        changed = true;
                        actions = vec![InstAction::Keep; init_insts];
                        block_dirty = vec![false; f.blocks.len()];
                    }
                    if !block_dirty[b.index()] {
                        block_dirty[b.index()] = true;
                        dirty_blocks.push(b);
                    }
                    fused_total += run.len();
                    let region = match view.types.get(f.value_ty(chain_tok)) {
                        TypeData::Mem(r) => r.as_u32(),
                        _ => unreachable!("alloc token is a mem token"),
                    };
                    let _ = region;
                    // Leader size := total. Mint the constant right before
                    // the leader without shifting `f.blocks[b].insts` mid-scan.
                    let (_, sz_vals) = f.append_inst(
                        b,
                        Opcode::Iconst,
                        &[],
                        &[crate::types::I64],
                        Aux::Int(total as i64),
                    );
                    let szv = sz_vals[0];
                    let szi = f.blocks[b].insts.pop().expect("appended");
                    actions[leader.index()] = InstAction::Prepend(szi);
                    let largs_list = f.insts[leader].args;
                    f.vpool.set(largs_list, 1, szv);
                    // Followers: ptr.off at their run offsets; tokens
                    // splice through.
                    for &(fa, off) in &run {
                        let fargs = f.vpool.get(f.insts[fa].args);
                        let fres = f.vpool.get(f.insts[fa].results);
                        let (p_old, m_out) = (fres[0], fres[1]);
                        let m_in = fargs[2];
                        let (_, off_vals) = f.append_inst(
                            b,
                            Opcode::Iconst,
                            &[],
                            &[crate::types::I64],
                            Aux::Int(off),
                        );
                        let offv = off_vals[0];
                        let offi = f.blocks[b].insts.pop().expect("appended");
                        let (_, p_vals) = f.append_inst(
                            b,
                            Opcode::PtrOff,
                            &[lp, offv],
                            &[crate::types::PTR],
                            Aux::Scale(1),
                        );
                        let p_new = p_vals[0];
                        let pi = f.blocks[b].insts.pop().expect("appended");
                        actions[fa.index()] = InstAction::Replace2(offi, pi);
                        repl.insert(p_old, p_new);
                        repl.insert(m_out, m_in);
                        follower_leader.insert(p_old, lp);
                    }
                    i = j;
                }
            }

            if !changed {
                return false;
            }

            // Single-pass instruction rebuild for touched blocks.
            for b in dirty_blocks {
                let old = std::mem::take(&mut f.blocks[b].insts);
                stats.coalesce_inst_scans += old.len();
                let mut rebuilt: Vec<Inst> = Vec::with_capacity(old.len() + 4);
                for inst in old {
                    match actions[inst.index()] {
                        InstAction::Keep => rebuilt.push(inst),
                        InstAction::Prepend(szi) => {
                            rebuilt.push(szi);
                            rebuilt.push(inst);
                        }
                        InstAction::Replace2(offi, pi) => {
                            rebuilt.push(offi);
                            rebuilt.push(pi);
                        }
                    }
                }
                f.blocks[b].insts = rebuilt;
            }

            for &b_scan in &f.layout {
                stats.coalesce_inst_scans += f.blocks[b_scan].insts.len();
            }
            analysis::replace_uses(f, &repl);

            // Fact custody: follower facts re-cite their run's leader in one pass.
            let ids: Vec<_> = f.facts.keys().collect();
            stats.coalesce_inst_scans += ids.len();
            for id in ids {
                let fd = f.facts[id];
                match fd.kind {
                    FactKind::Region(p, r) => {
                        if let Some(&lp) = follower_leader.get(&p) {
                            ctx.invalidate(id, Invalidation::ValueDeleted);
                            f.facts[id] = FactData {
                                kind: FactKind::Region(analysis::resolve(&repl, p), r),
                                just: Just::Op(lp),
                                span: fd.span,
                            };
                        }
                    }
                    FactKind::Deref(p, size) => {
                        if let Some(&lp) = follower_leader.get(&p) {
                            ctx.invalidate(id, Invalidation::ValueDeleted);
                            f.facts[id] = FactData {
                                kind: FactKind::Deref(analysis::resolve(&repl, p), size),
                                just: Just::Op(lp),
                                span: fd.span,
                            };
                        }
                    }
                    FactKind::Noalias(x, y) if repl.contains_key(&x) || repl.contains_key(&y) => {
                        ctx.invalidate(id, Invalidation::ValueDeleted);
                        f.facts[id] = FactData {
                            kind: FactKind::Noalias(
                                analysis::resolve(&repl, x),
                                analysis::resolve(&repl, y),
                            ),
                            just: fd.just,
                            span: fd.span,
                        };
                    }
                    _ => {}
                }
            }
            true
        })?;
    stats.custody_scans += custody;
    if changed {
        stats.allocs_coalesced += fused_total;
    }
    Ok(changed)
}

fn is_const_alloc(f: &crate::ir::Function, inst: Inst) -> bool {
    if f.insts[inst].op != Opcode::RegionAlloc {
        return false;
    }
    let args = f.vpool.get(f.insts[inst].args);
    analysis::const_int(f, args[1]).is_some_and(|n| n >= 0)
}
