//! Region-bounded allocation sinking / stack promotion (amendment 1 —
//! the moat pass). A whole small region whose lifetime is dominated
//! and whose contents provably never escape promotes to the frame:
//!
//! ```text
//! %h, %m0 = region.new            %h, %m0 = stack.alloc TOTAL
//! %p, %m1 = region.alloc %h,N,%m0     %p = ptr.off %h, OFF, 1
//! ...                          ⇒  ...
//! region.free %h, %mk             (free deleted — frame lifetime)
//! ```
//!
//! Every runtime call disappears from the region's lifecycle; the
//! backend's entry-block alloca discipline means a promoted region
//! inside a loop reuses ONE frame slab per activation (exactly the b3
//! request-churn shape; b1's unbounded tree region must NOT promote —
//! the size gate holds it back).
//!
//! Applicability (all checked, conservatively):
//! - the handle's only uses are `region.alloc` and exactly one
//!   `region.free`; no freeze, no rc, no call ever sees the handle;
//! - every allocation size is a constant; the 16-aligned total fits
//!   the table's `sink_max_bytes`;
//! - no pointer into the region ESCAPES (calls — including every
//!   spawn seam, which is how "no sinking across spawn edges" holds —
//!   stores-as-value, returns, aggregates, block args);
//! - no call consumes the region's tokens (tokenless read seams are
//!   covered by the escape rule; token-carrying calls by this one);
//! - each `region.alloc` executes at most once per `region.new`
//!   activation (same innermost loop, dominated by the root — the
//!   static-offset licence);
//! - the `region.free` exists (dominated lifetime, no leak-on-branch
//!   shapes in v0) and is unique.
//!
//! Fact custody: `region`/`deref` facts about promoted pointers are
//! REWRITTEN to the stack region and re-justified against the slab
//! allocation (`: op %slab`); the old region's facts are invalidated
//! as region-retired (`RegionFreed` — the region ceased to exist).

use std::collections::{HashMap, HashSet};

use crate::entity::EntityRef;
use crate::facts::{FactData, FactKind, Just};
use crate::ir::{Aux, Block, FuncId, Function, Inst, Module, Value};
use crate::ops::Opcode;
use crate::print::block_succs;
use crate::types::{RegionId, TypeData, TypeId};
use crate::verify::{Invalidation, PassCtx, VerifyError};

use super::analysis;
use super::{OptStats, Thresholds, run_managed};

/// Intermediate promoted-region specification before interning fresh
/// `mem.rN` types on `&mut m.types`.
struct Proto {
    new_inst: Inst,
    new_block: Block,
    free_inst: Inst,
    free_block: Block,
    /// `(alloc inst, its block, byte offset in the slab)`.
    allocs: Vec<(Inst, Block, u64)>,
    total: u64,
    old_region: u32,
    /// `(ambient inst, its block)`.
    ambient: Vec<(Inst, Block)>,
}

/// One promotable region, fully analyzed.
struct Candidate {
    new_inst: Inst,
    new_block: Block,
    free_inst: Inst,
    free_block: Block,
    /// `(alloc inst, its block, byte offset in the slab)`.
    allocs: Vec<(Inst, Block, u64)>,
    total: u64,
    /// The retired region.
    old_region: u32,
    /// `fa1ede7`: the `__wolf_rt_region_ambient_enter`/`leave` calls that
    /// opened this region for container placement. They retire with the
    /// region — which analysis only permits after proving the region's
    /// extent CANNOT have allocated through the ambient slot (see
    /// `no_ambient_allocation`). A promoted region's handle is a frame
    /// pointer, not a `Region *`, so leaving an enter behind would hand
    /// `wolf_rt` a stack address to bump-allocate in.
    ambient: Vec<(Inst, Block)>,
    /// Pre-interned `mem.rFRESH` for the slab's token chain.
    new_mem_ty: TypeId,
    new_region: RegionId,
}

/// Per-`region.new` state gathered in a single linear pass over the CFG.
struct RawCandidate {
    new_inst: Inst,
    new_block: Block,
    handle: Value,
    region: u32,
    ambient: Vec<(Inst, Block)>,
    allocs: Vec<(Inst, Block)>,
    frees: Vec<(Inst, Block)>,
    has_other_chain_use: bool,
    rejected: bool,
}

/// The `fa1ede7` ambient-region seam's symbol names (see
/// `wolf_rt::native`'s ambient-region note).
const AMBIENT_ENTER: &str = "__wolf_rt_region_ambient_enter";
const AMBIENT_LEAVE: &str = "__wolf_rt_region_ambient_leave";

const NONE_U32: u32 = u32::MAX;
const MULTI_U32: u32 = u32::MAX - 1;

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    {
        let f = &m.funcs[fid];
        let has_region_new = f.layout.iter().any(|&b| {
            f.blocks[b]
                .insts
                .iter()
                .any(|&i| f.insts[i].op == Opcode::RegionNew)
        });
        if !has_region_new {
            return Ok(false);
        }
    }
    // ---- analyze (immutable) ---------------------------------------------
    let mut next_region = {
        let f = &m.funcs[fid];
        let mut mx = 0u32;
        for v in f.values.values() {
            if let TypeData::Mem(r) = m.types.get(v.ty) {
                mx = mx.max(r.as_u32() + 1);
            }
        }
        for fd in f.facts.values() {
            if let FactKind::Region(_, r) = fd.kind {
                mx = mx.max(r.as_u32() + 1);
            }
        }
        mx
    };
    let proto: Vec<Proto> = {
        let f = &m.funcs[fid];
        let view = super::ModView {
            types: &m.types,
            sigs: &m.sigs,
        };
        analyze_all_regions(f, &view, th, stats)
    };
    if proto.is_empty() {
        return Ok(false);
    }
    // ---- prepare types (needs &mut m.types) --------------------------------
    let mut cands: Vec<Candidate> = Vec::with_capacity(proto.len());
    for p in proto {
        let new_region = RegionId::new(next_region);
        next_region += 1;
        let new_mem_ty = m.types.mem(new_region);
        cands.push(Candidate {
            new_inst: p.new_inst,
            new_block: p.new_block,
            free_inst: p.free_inst,
            free_block: p.free_block,
            allocs: p.allocs,
            total: p.total,
            old_region: p.old_region,
            ambient: p.ambient,
            new_mem_ty,
            new_region,
        });
    }
    let n_regions = cands.len();
    let n_allocs: usize = cands.iter().map(|c| c.allocs.len()).sum();
    let cands_ref = &cands;
    let changed = run_managed(m, fid, "sink", verify_each, |f, view, ctx| {
        promote_all(f, view, ctx, cands_ref, stats);
        true
    })?;
    if changed {
        stats.regions_promoted += n_regions;
        stats.allocs_promoted += n_allocs;
    }
    Ok(changed)
}

#[inline]
fn record_owner(slot: &mut u32, key: usize, ci: usize, multi: &mut HashMap<usize, Vec<usize>>) {
    let cur = *slot;
    if cur == NONE_U32 {
        *slot = ci as u32;
    } else if cur == MULTI_U32 {
        let v = multi.entry(key).or_default();
        if !v.contains(&ci) {
            v.push(ci);
        }
    } else if cur as usize != ci {
        *slot = MULTI_U32;
        multi.insert(key, vec![cur as usize, ci]);
    }
}

#[inline]
fn is_ambient_for(
    ambient_of: &[u32],
    cand_ambient: &[(Inst, Block)],
    inst: Inst,
    ci: usize,
) -> bool {
    let tag = ambient_of[inst.index()];
    if tag == NONE_U32 {
        false
    } else if tag == MULTI_U32 {
        cand_ambient.iter().any(|&(ai, _)| ai == inst)
    } else {
        tag as usize == ci
    }
}

#[inline]
fn mark_touched(touched: &mut Vec<(usize, bool, bool)>, ci: usize, handle: bool, chain: bool) {
    for entry in touched.iter_mut() {
        if entry.0 == ci {
            entry.1 |= handle;
            entry.2 |= chain;
            return;
        }
    }
    touched.push((ci, handle, chain));
}

/// Analyze every `region.new` in `f` in shared linear passes over the CFG.
fn analyze_all_regions(
    f: &Function,
    view: &super::ModView,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Vec<Proto> {
    let cfg = analysis::cfg(f);
    let doms = analysis::dominators(&cfg);
    let has_back_edge = cfg.has_back_edge();
    let n_blocks = f.blocks.len();
    let mut innermost_hdr: Vec<Option<Block>> = vec![None; n_blocks];
    if has_back_edge {
        let loops = analysis::loops(f, &cfg, &doms);
        let mut innermost_size = vec![usize::MAX; n_blocks];
        for l in &loops.loops {
            let sz = l.blocks.len();
            for &b in &l.blocks {
                if sz < innermost_size[b.index()] {
                    innermost_size[b.index()] = sz;
                    innermost_hdr[b.index()] = Some(l.header);
                }
            }
        }
    }

    // Pre-classify external callees once for O(1) ambient-bracket recognition.
    let mut ext_kind: Vec<u8> = vec![0; f.ext_funcs.len()];
    for (ef, data) in f.ext_funcs.iter() {
        if data.name == AMBIENT_ENTER {
            ext_kind[ef.index()] = 1;
        } else if data.name == AMBIENT_LEAVE {
            ext_kind[ef.index()] = 2;
        }
    }

    // Pass 1: discover every reachable `region.new`, ambient enter/leave calls,
    // and per-block call counts in one CFG scan.
    let mut raw: Vec<RawCandidate> = Vec::new();
    let mut handle_cand: Vec<u32> = vec![NONE_U32; f.values.len()];
    let mut region_cand: HashMap<u32, usize> = HashMap::new();
    let mut dup_regions: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut block_call_count: Vec<usize> = vec![0; n_blocks];
    let mut enter_insts: Vec<(Inst, Block)> = Vec::new();
    let mut leave_insts: Vec<(Inst, Block)> = Vec::new();

    for &b in &cfg.rpo {
        let mut calls = 0usize;
        for &inst in &f.blocks[b].insts {
            stats.sink_inst_scans += 1;
            let data = &f.insts[inst];
            if data.op.is_call() {
                calls += 1;
            }
            if data.op == Opcode::RegionNew {
                let results = f.vpool.get(data.results);
                let (h, tok) = (results[0], results[1]);
                if let TypeData::Mem(r) = view.types.get(f.value_ty(tok)) {
                    let region = r.as_u32();
                    let ci = raw.len();
                    raw.push(RawCandidate {
                        new_inst: inst,
                        new_block: b,
                        handle: h,
                        region,
                        ambient: Vec::new(),
                        allocs: Vec::new(),
                        frees: Vec::new(),
                        has_other_chain_use: false,
                        rejected: false,
                    });
                    handle_cand[h.index()] = ci as u32;
                    if let Some(&prev) = region_cand.get(&region) {
                        dup_regions
                            .entry(region)
                            .or_insert_with(|| vec![prev])
                            .push(ci);
                    } else {
                        region_cand.insert(region, ci);
                    }
                }
            }
            if let Aux::Callee(ef) = data.aux {
                match ext_kind[ef.index()] {
                    1 => enter_insts.push((inst, b)),
                    2 => leave_insts.push((inst, b)),
                    _ => {}
                }
            }
        }
        block_call_count[b.index()] = calls;
    }
    if raw.is_empty() {
        return Vec::new();
    }

    // Match ambient enter/leave brackets across all candidates without
    // rescanning the CFG (RPO-order independent, matching the original two
    // ambient passes).
    let mut ambient_of: Vec<u32> = vec![NONE_U32; f.insts.len()];
    if !enter_insts.is_empty() {
        let mut saved_owner: Vec<u32> = vec![NONE_U32; f.values.len()];
        let mut saved_multi: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut ambient_multi: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut matched_any = false;
        let mut seen_ci: Vec<usize> = Vec::new();
        for &(inst, b) in &enter_insts {
            seen_ci.clear();
            for a in f.vpool.iter(f.insts[inst].args) {
                let tag = handle_cand[a.index()];
                if tag != NONE_U32 {
                    let ci = tag as usize;
                    if !seen_ci.contains(&ci) {
                        seen_ci.push(ci);
                    }
                }
            }
            for &ci in &seen_ci {
                matched_any = true;
                raw[ci].ambient.push((inst, b));
                record_owner(
                    &mut ambient_of[inst.index()],
                    inst.index(),
                    ci,
                    &mut ambient_multi,
                );
                for rv in f.vpool.iter(f.insts[inst].results) {
                    record_owner(
                        &mut saved_owner[rv.index()],
                        rv.index(),
                        ci,
                        &mut saved_multi,
                    );
                }
            }
        }
        if matched_any {
            for &(inst, b) in &leave_insts {
                seen_ci.clear();
                for a in f.vpool.iter(f.insts[inst].args) {
                    let tag = saved_owner[a.index()];
                    if tag == NONE_U32 {
                        continue;
                    }
                    if tag == MULTI_U32 {
                        if let Some(list) = saved_multi.get(&a.index()) {
                            for &ci in list {
                                if !seen_ci.contains(&ci) {
                                    seen_ci.push(ci);
                                }
                            }
                        }
                    } else {
                        let ci = tag as usize;
                        if !seen_ci.contains(&ci) {
                            seen_ci.push(ci);
                        }
                    }
                }
                for &ci in &seen_ci {
                    raw[ci].ambient.push((inst, b));
                    record_owner(
                        &mut ambient_of[inst.index()],
                        inst.index(),
                        ci,
                        &mut ambient_multi,
                    );
                }
            }
        }
    }

    // Pass 2: single combined handle + token-chain applicability scan across
    // all candidates simultaneously.
    let mut touched: Vec<(usize, bool, bool)> = Vec::new();
    for &b in &cfg.rpo {
        for &inst in &f.blocks[b].insts {
            stats.sink_inst_scans += 1;
            let data = &f.insts[inst];
            let op = data.op;
            let args = data.args;
            touched.clear();
            for a in f.vpool.iter(args) {
                let htag = handle_cand[a.index()];
                if htag != NONE_U32 {
                    mark_touched(&mut touched, htag as usize, true, false);
                }
                if let TypeData::Mem(r) = view.types.get(f.value_ty(a)) {
                    let reg = r.as_u32();
                    if let Some(list) = dup_regions.get(&reg) {
                        for &ci in list {
                            mark_touched(&mut touched, ci, false, true);
                        }
                    } else if let Some(&ci) = region_cand.get(&reg) {
                        mark_touched(&mut touched, ci, false, true);
                    }
                }
            }
            for &(ci, touches_handle, touches_chain) in &touched {
                if raw[ci].rejected || is_ambient_for(&ambient_of, &raw[ci].ambient, inst, ci) {
                    continue;
                }
                match op {
                    Opcode::RegionAlloc if touches_handle => raw[ci].allocs.push((inst, b)),
                    Opcode::RegionFree if touches_handle => raw[ci].frees.push((inst, b)),
                    Opcode::Load | Opcode::Store => {
                        if op == Opcode::Store && f.vpool.at(args, 0) == raw[ci].handle {
                            raw[ci].rejected = true;
                        }
                        if touches_chain && inst != raw[ci].new_inst {
                            raw[ci].has_other_chain_use = true;
                        }
                    }
                    _ if touches_handle || touches_chain => raw[ci].rejected = true,
                    _ => {}
                }
            }
            // Handle in a branch edge: conservative escape.
            match data.aux {
                Aux::Jump(bc) => {
                    for a in f.vpool.iter(bc.args) {
                        let htag = handle_cand[a.index()];
                        if htag != NONE_U32
                            && !is_ambient_for(
                                &ambient_of,
                                &raw[htag as usize].ambient,
                                inst,
                                htag as usize,
                            )
                        {
                            raw[htag as usize].rejected = true;
                        }
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for a in f.vpool.iter(bc.args) {
                            let htag = handle_cand[a.index()];
                            if htag != NONE_U32
                                && !is_ambient_for(
                                    &ambient_of,
                                    &raw[htag as usize].ambient,
                                    inst,
                                    htag as usize,
                                )
                            {
                                raw[htag as usize].rejected = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Pass 3: per-candidate structural checks (unique free, layout & size
    // budget, dominance, loop home, ambient extent) and one batched escape
    // check across all surviving non-empty candidates.
    let mut in_cycle: Option<Vec<bool>> = None;
    let mut amb_scratch = AmbientScratch::new(n_blocks);
    let mut prelim: Vec<Proto> = Vec::new();
    let mut escape_cands: HashSet<u32> = HashSet::new();

    for r in raw {
        if r.rejected || r.frees.len() != 1 {
            continue;
        }
        let (free_inst, free_block) = r.frees[0];
        if r.allocs.is_empty() {
            if r.has_other_chain_use {
                continue;
            }
            if !r.ambient.is_empty() {
                let cyc = in_cycle.get_or_insert_with(|| compute_in_cycle(f, &cfg, has_back_edge));
                if !no_ambient_allocation(
                    f,
                    &cfg,
                    &doms,
                    cyc,
                    &block_call_count,
                    r.new_block,
                    free_block,
                    &r.ambient,
                    &mut amb_scratch,
                ) {
                    continue;
                }
            }
            prelim.push(Proto {
                new_inst: r.new_inst,
                new_block: r.new_block,
                free_inst,
                free_block,
                allocs: Vec::new(),
                total: 0,
                old_region: r.region,
                ambient: r.ambient,
            });
            continue;
        }

        // Non-empty region: constant sizes, 16-aligned layout, loop home,
        // budget, and dominated lifetime.
        if !doms.dominates(r.new_block, free_block) {
            continue;
        }
        let home = innermost_hdr[r.new_block.index()];
        let mut laid: Vec<(Inst, Block, u64)> = Vec::with_capacity(r.allocs.len());
        let mut total: u64 = 0;
        let mut ok = true;
        for (inst, b) in r.allocs {
            if innermost_hdr[b.index()] != home || !doms.dominates(r.new_block, b) {
                ok = false;
                break;
            }
            let args = f.vpool.get(f.insts[inst].args);
            let Some(size) = analysis::const_int(f, args[1]) else {
                ok = false;
                break;
            };
            if size < 0 {
                ok = false;
                break;
            }
            laid.push((inst, b, total));
            total += (size as u64).div_ceil(16) * 16;
        }
        if !ok || total == 0 || total > th.sink_max_bytes {
            continue;
        }
        if !r.ambient.is_empty() {
            let cyc = in_cycle.get_or_insert_with(|| compute_in_cycle(f, &cfg, has_back_edge));
            if !no_ambient_allocation(
                f,
                &cfg,
                &doms,
                cyc,
                &block_call_count,
                r.new_block,
                free_block,
                &r.ambient,
                &mut amb_scratch,
            ) {
                continue;
            }
        }
        escape_cands.insert(r.region);
        prelim.push(Proto {
            new_inst: r.new_inst,
            new_block: r.new_block,
            free_inst,
            free_block,
            allocs: laid,
            total,
            old_region: r.region,
            ambient: r.ambient,
        });
    }

    if escape_cands.is_empty() {
        return prelim;
    }
    let escaped =
        analysis::escaped_regions_counted(f, view.types, &escape_cands, &mut stats.sink_inst_scans);
    if escaped.is_empty() {
        return prelim;
    }
    prelim
        .into_iter()
        .filter(|p| p.allocs.is_empty() || !escaped.contains(&p.old_region))
        .collect()
}

/// Reusable scratch buffers for stamped ambient-extent reachability checks.
struct AmbientScratch {
    fwd_stamp: Vec<u32>,
    bwd_stamp: Vec<u32>,
    epoch: u32,
    work: Vec<Block>,
    amb_counts: HashMap<Block, usize>,
}

impl AmbientScratch {
    fn new(n_blocks: usize) -> Self {
        Self {
            fwd_stamp: vec![0; n_blocks],
            bwd_stamp: vec![0; n_blocks],
            epoch: 0,
            work: Vec::new(),
            amb_counts: HashMap::new(),
        }
    }

    fn next_epoch(&mut self) -> u32 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.fwd_stamp.fill(0);
            self.bwd_stamp.fill(0);
            self.epoch = 1;
        }
        self.epoch
    }
}

/// Mark every reachable block that lies on at least one directed cycle
/// (non-trivial SCC or self-loop), in O(V + E) via iterative Tarjan SCC.
fn compute_in_cycle(f: &Function, cfg: &analysis::Cfg, has_back_edge: bool) -> Vec<bool> {
    let n = f.blocks.len();
    let mut in_cycle = vec![false; n];
    if !has_back_edge {
        return in_cycle;
    }
    let mut index = vec![0u32; n];
    let mut low = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<Block> = Vec::new();
    let mut dfs_stack: Vec<(Block, usize)> = Vec::new();
    let mut next_idx = 1u32;

    for &start in &cfg.rpo {
        if index[start.index()] != 0 {
            continue;
        }
        index[start.index()] = next_idx;
        low[start.index()] = next_idx;
        next_idx += 1;
        tarjan_stack.push(start);
        on_stack[start.index()] = true;
        dfs_stack.push((start, 0));

        while let Some((b, edge_i)) = dfs_stack.last().copied() {
            let (ns, succs) = block_succs(f, b);
            if edge_i < ns {
                dfs_stack.last_mut().expect("nonempty").1 += 1;
                let s = succs[edge_i];
                if !cfg.is_reachable(s) {
                    continue;
                }
                if s == b {
                    in_cycle[b.index()] = true;
                }
                if index[s.index()] == 0 {
                    index[s.index()] = next_idx;
                    low[s.index()] = next_idx;
                    next_idx += 1;
                    tarjan_stack.push(s);
                    on_stack[s.index()] = true;
                    dfs_stack.push((s, 0));
                } else if on_stack[s.index()] {
                    low[b.index()] = low[b.index()].min(index[s.index()]);
                }
            } else {
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    low[parent.index()] = low[parent.index()].min(low[b.index()]);
                }
                if low[b.index()] == index[b.index()] {
                    let len = tarjan_stack.len();
                    let mut pos = len;
                    while pos > 0 {
                        pos -= 1;
                        let w = tarjan_stack[pos];
                        on_stack[w.index()] = false;
                        if w == b {
                            break;
                        }
                    }
                    if len - pos > 1 {
                        for &w in &tarjan_stack[pos..len] {
                            in_cycle[w.index()] = true;
                        }
                    }
                    tarjan_stack.truncate(pos);
                }
            }
        }
    }
    in_cycle
}

/// Can anything in the region's EXTENT have allocated through the
/// ambient slot? (`fa1ede7` — only asked when the region carries an ambient
/// bracket.)
///
/// The extent is every block reachable from `new_block` that also reaches
/// `free_block`. Within that set, an opaque `call` outside `ambient` may
/// have bump-allocated container storage through the ambient slot.
///
/// When `new_block` dominates `free_block` and does not lie on any cycle,
/// every block in `from_new ∩ to_free` is visited by a backward walk from
/// `free_block` that stops at `new_block`, touching only the region's own
/// extent.
#[allow(clippy::too_many_arguments)]
fn no_ambient_allocation(
    f: &Function,
    cfg: &analysis::Cfg,
    doms: &analysis::Doms,
    in_cycle: &[bool],
    block_call_count: &[usize],
    new_block: Block,
    free_block: Block,
    ambient: &[(Inst, Block)],
    scratch: &mut AmbientScratch,
) -> bool {
    let use_map = ambient.len() > 4;
    if use_map {
        scratch.amb_counts.clear();
        for &(ai, ab) in ambient {
            if f.insts[ai].op.is_call() {
                *scratch.amb_counts.entry(ab).or_insert(0) += 1;
            }
        }
    }
    let has_foreign_call = |b: Block, amb_counts: &HashMap<Block, usize>| -> bool {
        let total_calls = block_call_count[b.index()];
        if total_calls == 0 {
            return false;
        }
        let amb_calls = if use_map {
            amb_counts.get(&b).copied().unwrap_or(0)
        } else {
            let mut c = 0usize;
            for &(ai, ab) in ambient {
                if ab == b && f.insts[ai].op.is_call() {
                    c += 1;
                }
            }
            c
        };
        total_calls > amb_calls
    };

    let epoch = scratch.next_epoch();
    if !in_cycle[new_block.index()] && doms.dominates(new_block, free_block) {
        scratch.work.clear();
        scratch.bwd_stamp[free_block.index()] = epoch;
        scratch.work.push(free_block);
        while let Some(b) = scratch.work.pop() {
            if has_foreign_call(b, &scratch.amb_counts) {
                return false;
            }
            if b == new_block {
                continue;
            }
            for &p in cfg.preds(b) {
                if scratch.bwd_stamp[p.index()] != epoch {
                    scratch.bwd_stamp[p.index()] = epoch;
                    scratch.work.push(p);
                }
            }
        }
        return true;
    }

    // General cyclic / non-dominated extent: forward reachability from
    // `new_block` intersected with backward reachability to `free_block`.
    scratch.work.clear();
    scratch.fwd_stamp[new_block.index()] = epoch;
    scratch.work.push(new_block);
    while let Some(b) = scratch.work.pop() {
        let (ns, succs) = block_succs(f, b);
        for &s in &succs[..ns] {
            if cfg.is_reachable(s) && scratch.fwd_stamp[s.index()] != epoch {
                scratch.fwd_stamp[s.index()] = epoch;
                scratch.work.push(s);
            }
        }
    }
    if scratch.fwd_stamp[free_block.index()] != epoch {
        return true;
    }
    scratch.work.clear();
    scratch.bwd_stamp[free_block.index()] = epoch;
    scratch.work.push(free_block);
    while let Some(b) = scratch.work.pop() {
        if scratch.fwd_stamp[b.index()] == epoch && has_foreign_call(b, &scratch.amb_counts) {
            return false;
        }
        for &p in cfg.preds(b) {
            if scratch.bwd_stamp[p.index()] != epoch {
                scratch.bwd_stamp[p.index()] = epoch;
                scratch.work.push(p);
            }
        }
    }
    true
}

#[derive(Clone, Copy)]
enum InstAction {
    Keep,
    Delete,
    Prepend(Inst),
    Replace2(Inst, Inst),
}

/// Apply all promotions in batched linear passes while preserving exact
/// instruction/value creation order and fact custody.
fn promote_all(
    f: &mut Function,
    view: &super::ModView,
    ctx: &mut PassCtx,
    cands: &[Candidate],
    stats: &mut OptStats,
) {
    let init_insts = f.insts.len();
    let mut actions: Vec<InstAction> = vec![InstAction::Keep; init_insts];
    let mut block_dirty: Vec<bool> = vec![false; f.blocks.len()];
    let mut dirty_blocks: Vec<Block> = Vec::new();
    let mut mark_dirty = |b: Block| {
        if !block_dirty[b.index()] {
            block_dirty[b.index()] = true;
            dirty_blocks.push(b);
        }
    };

    let mut region_retype: HashMap<u32, TypeId> = HashMap::new();
    let mut region_fact_rewrite: HashMap<u32, (RegionId, Value)> = HashMap::new();
    let mut ptr_to_slab: HashMap<Value, Value> = HashMap::new();
    let mut repl: HashMap<Value, Value> = HashMap::new();

    for c in cands {
        for &(ai, ab) in &c.ambient {
            actions[ai.index()] = InstAction::Delete;
            mark_dirty(ab);
        }
        if c.allocs.is_empty() {
            actions[c.new_inst.index()] = InstAction::Delete;
            mark_dirty(c.new_block);
            actions[c.free_inst.index()] = InstAction::Delete;
            mark_dirty(c.free_block);
            continue;
        }
        let slab = f.vpool.at(f.insts[c.new_inst].results, 0);
        // Allocate `Iconst(total)` in exact candidate order, immediately
        // popping from the block tail so the block's original inst slice stays
        // intact for the single-pass rebuild below.
        let (_, sz_vals) = f.append_inst(
            c.new_block,
            Opcode::Iconst,
            &[],
            &[crate::types::I64],
            Aux::Int(c.total as i64),
        );
        let sz = sz_vals[0];
        let szi = f.blocks[c.new_block].insts.pop().expect("just appended");
        {
            let args = f.vpool.intern(&[sz]);
            let data = &mut f.insts[c.new_inst];
            data.op = Opcode::StackAlloc;
            data.args = args;
            data.aux = Aux::None;
        }
        actions[c.new_inst.index()] = InstAction::Prepend(szi);
        mark_dirty(c.new_block);

        region_retype.insert(c.old_region, c.new_mem_ty);
        region_fact_rewrite.insert(c.old_region, (c.new_region, slab));

        for &(alloc, ab, off) in &c.allocs {
            let aargs = f.vpool.get(f.insts[alloc].args);
            let ares = f.vpool.get(f.insts[alloc].results);
            let (p_old, m_out) = (ares[0], ares[1]);
            let m_in = aargs[2];
            let (_, off_vals) = f.append_inst(
                ab,
                Opcode::Iconst,
                &[],
                &[crate::types::I64],
                Aux::Int(off as i64),
            );
            let offv = off_vals[0];
            let offi = f.blocks[ab].insts.pop().expect("appended");
            let (_, p_vals) = f.append_inst(
                ab,
                Opcode::PtrOff,
                &[slab, offv],
                &[crate::types::PTR],
                Aux::Scale(1),
            );
            let p_new = p_vals[0];
            let pi = f.blocks[ab].insts.pop().expect("appended");
            actions[alloc.index()] = InstAction::Replace2(offi, pi);
            mark_dirty(ab);
            repl.insert(p_old, p_new);
            repl.insert(m_out, m_in);
            ptr_to_slab.insert(p_old, slab);
        }

        actions[c.free_inst.index()] = InstAction::Delete;
        mark_dirty(c.free_block);
    }

    // Single-pass instruction rebuild for every touched block.
    for b in dirty_blocks {
        let old = std::mem::take(&mut f.blocks[b].insts);
        stats.sink_inst_scans += old.len();
        let mut rebuilt: Vec<Inst> = Vec::with_capacity(old.len() + 4);
        for inst in old {
            match actions[inst.index()] {
                InstAction::Keep => rebuilt.push(inst),
                InstAction::Delete => {}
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

    // Retype every token on any promoted region chain in one pass.
    if !region_retype.is_empty() {
        let n_vals = f.values.len();
        for vi in 0..n_vals {
            let v = Value::new(vi as u32);
            if let TypeData::Mem(r) = view.types.get(f.value_ty(v))
                && let Some(&new_ty) = region_retype.get(&r.as_u32())
            {
                f.values[v].ty = new_ty;
            }
        }
    }

    if !repl.is_empty() {
        for &b in &f.layout {
            stats.sink_inst_scans += f.blocks[b].insts.len();
        }
        analysis::replace_uses(f, &repl);
    }

    // Fact custody: rewrite region/deref/noalias facts onto their promoted
    // slabs in one pass.
    if !region_fact_rewrite.is_empty() {
        let ids: Vec<_> = f.facts.keys().collect();
        for id in ids {
            let fd = f.facts[id];
            match fd.kind {
                FactKind::Region(p, r) => {
                    if let Some(&(new_region, slab)) = region_fact_rewrite.get(&r.as_u32()) {
                        let np = analysis::resolve(&repl, p);
                        ctx.invalidate(id, Invalidation::RegionFreed);
                        f.facts[id] = FactData {
                            kind: FactKind::Region(np, new_region),
                            just: Just::Op(slab),
                            span: fd.span,
                        };
                    }
                }
                FactKind::Deref(p, size) => {
                    if let Some(&slab) = ptr_to_slab.get(&p) {
                        let np = analysis::resolve(&repl, p);
                        ctx.invalidate(id, Invalidation::RegionFreed);
                        f.facts[id] = FactData {
                            kind: FactKind::Deref(np, size),
                            just: Just::Op(slab),
                            span: fd.span,
                        };
                    }
                }
                FactKind::Noalias(a, b) if repl.contains_key(&a) || repl.contains_key(&b) => {
                    let (na, nb) = (analysis::resolve(&repl, a), analysis::resolve(&repl, b));
                    ctx.invalidate(id, Invalidation::RegionFreed);
                    f.facts[id] = FactData {
                        kind: FactKind::Noalias(na, nb),
                        just: fd.just,
                        span: fd.span,
                    };
                }
                _ => {}
            }
        }
    }
}
