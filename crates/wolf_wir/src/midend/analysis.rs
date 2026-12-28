//! Shared function analyses for the mid-end (`c055bf8`): reachable-RPO CFG,
//! dominators, natural loops, constant lookup, and use rewriting.
//!
//! Deferred invariant maintenance (the egg discipline, reports/04
//! carry #7): none of these structures is repaired incrementally.
//! A pass computes what it needs at entry, mutates freely, and the
//! pass boundary rebuilds the function in batch (`compact`) — CFG,
//! value numbering, and layout come back canonical there, never
//! mid-pass.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::entity::EntityRef;
use crate::ir::{Aux, Block, Function, Inst, Value, ValueDef};
use crate::ops::Opcode;
use crate::print::block_succs;
use crate::types::TypeInterner;

/// Reachable control flow: RPO order and dense predecessor lists.
pub(crate) struct Cfg {
    /// Reachable blocks in reverse postorder; entry first.
    pub rpo: Vec<Block>,
    preds_vec: Vec<Vec<Block>>,
    reachable_vec: Vec<bool>,
}

impl Cfg {
    #[inline]
    pub fn preds(&self, b: Block) -> &[Block] {
        self.preds_vec.get(b.index()).map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub fn is_reachable(&self, b: Block) -> bool {
        self.reachable_vec.get(b.index()).copied().unwrap_or(false)
    }

    /// True if any reachable edge `p -> b` goes backward or self-loops in RPO.
    /// Every natural-loop back-edge satisfies `rpo_pos[p] >= rpo_pos[b]`, so
    /// `false` guarantees the CFG has no natural loops.
    pub fn has_back_edge(&self) -> bool {
        let mut pos = vec![u32::MAX; self.reachable_vec.len()];
        for (i, &b) in self.rpo.iter().enumerate() {
            pos[b.index()] = i as u32;
        }
        for (i, &b) in self.rpo.iter().enumerate() {
            let bi = i as u32;
            for &p in self.preds(b) {
                if pos[p.index()] >= bi {
                    return true;
                }
            }
        }
        false
    }
}

pub(crate) fn cfg(f: &Function) -> Cfg {
    let n_blocks = f.blocks.len();
    let mut post: Vec<Block> = Vec::with_capacity(f.layout.len());
    let mut seen = vec![false; n_blocks];
    if let Some(entry) = f.entry() {
        let mut stack: Vec<(Block, usize)> = vec![(entry, 0)];
        seen[entry.index()] = true;
        while let Some((b, i)) = stack.last().copied() {
            let (ns, succs) = block_succs(f, b);
            if i < ns {
                stack.last_mut().expect("nonempty").1 += 1;
                // Visit successors in reverse order so `post.reverse()` yields
                // the exact same canonical RPO as `succs.reverse()`.
                let s = succs[ns - 1 - i];
                if f.blocks.contains(s) && !seen[s.index()] {
                    seen[s.index()] = true;
                    stack.push((s, 0));
                }
            } else {
                post.push(b);
                stack.pop();
            }
        }
    }
    post.reverse();
    let mut preds_vec: Vec<Vec<Block>> = vec![Vec::new(); n_blocks];
    for &b in &post {
        let (ns, succs) = block_succs(f, b);
        for &s in &succs[..ns] {
            if s.index() < n_blocks && seen[s.index()] {
                preds_vec[s.index()].push(b);
            }
        }
    }
    Cfg {
        rpo: post,
        preds_vec,
        reachable_vec: seen,
    }
}

/// Immediate dominators (Cooper–Harvey–Kennedy over RPO), stored densely
/// by block index.
pub(crate) struct Doms {
    /// Immediate dominator per block (`u32::MAX` = absent; entry maps to itself).
    idom: Vec<u32>,
    /// Each block of the dominator tree's (preorder, postorder) numbers
    /// (1-based; `(0, 0)` = absent): `a` dominates `b` exactly when `b`'s
    /// span sits inside `a`'s, so a dominance test is two comparisons, not
    /// a walk up the tree (wolf-lang#983).
    span: Vec<(u32, u32)>,
}

impl Doms {
    #[inline]
    pub fn idom(&self, b: Block) -> Option<Block> {
        let d = *self.idom.get(b.index())?;
        if d == u32::MAX || d == b.as_u32() {
            None
        } else {
            Some(Block::new(d))
        }
    }

    /// `b`'s preorder number in the dominator tree, when it is in the
    /// tree: along one dominator chain, deeper blocks number higher.
    #[inline]
    pub fn preorder(&self, b: Block) -> Option<u32> {
        let (pre, _) = *self.span.get(b.index())?;
        (pre != 0).then_some(pre)
    }

    /// Does `a` dominate `b`? (Reflexive.)
    #[inline]
    pub fn dominates(&self, a: Block, b: Block) -> bool {
        if a == b {
            return true;
        }
        let (apre, apost) = self.span.get(a.index()).copied().unwrap_or((0, 0));
        let (bpre, bpost) = self.span.get(b.index()).copied().unwrap_or((0, 0));
        if apre != 0 && bpre != 0 {
            return apre < bpre && bpost < apost;
        }
        // A block outside the tree: the walk, which answers false.
        let mut cur = b;
        loop {
            if cur == a {
                return true;
            }
            match self.idom(cur) {
                Some(d) => cur = d,
                None => return false,
            }
        }
    }
}

pub(crate) fn dominators(cfg: &Cfg) -> Doms {
    let n = cfg.reachable_vec.len();
    let Some(&entry) = cfg.rpo.first() else {
        return Doms {
            idom: Vec::new(),
            span: Vec::new(),
        };
    };
    let mut idom = vec![u32::MAX; n];
    if cfg.rpo.len() == 1 {
        idom[entry.index()] = entry.as_u32();
        let mut span = vec![(0u32, 0u32); n];
        span[entry.index()] = (1, 2);
        return Doms { idom, span };
    }
    let mut order = vec![u32::MAX; n];
    for (i, &b) in cfg.rpo.iter().enumerate() {
        order[b.index()] = i as u32;
    }
    idom[entry.index()] = entry.as_u32();
    let intersect = |idom: &[u32], mut a: u32, mut b: u32| -> u32 {
        while a != b {
            while order[a as usize] > order[b as usize] {
                a = idom[a as usize];
            }
            while order[b as usize] > order[a as usize] {
                b = idom[b as usize];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in cfg.rpo.iter().skip(1) {
            let mut new_idom = u32::MAX;
            for &p in cfg.preds(b) {
                let pu = p.as_u32();
                if idom[pu as usize] == u32::MAX {
                    continue;
                }
                new_idom = if new_idom == u32::MAX {
                    pu
                } else {
                    intersect(&idom, new_idom, pu)
                };
            }
            if new_idom != u32::MAX && idom[b.index()] != new_idom {
                idom[b.index()] = new_idom;
                changed = true;
            }
        }
    }
    let span = tree_spans(&cfg.rpo, &idom, entry);
    Doms { idom, span }
}

/// Preorder and postorder numbers over the dominator tree rooted at
/// `entry`, by an explicit stack over flat child-linked lists (no inner
/// `Vec` allocations, no recursion).
fn tree_spans(rpo: &[Block], idom: &[u32], entry: Block) -> Vec<(u32, u32)> {
    let n = idom.len();
    let mut first_child = vec![u32::MAX; n];
    let mut next_sibling = vec![u32::MAX; n];
    for &b in rpo.iter().rev() {
        let bu = b.as_u32();
        let d = idom[bu as usize];
        if d != u32::MAX && d != bu {
            next_sibling[bu as usize] = first_child[d as usize];
            first_child[d as usize] = bu;
        }
    }
    let mut span = vec![(0u32, 0u32); n];
    let mut clock = 1u32;
    let eu = entry.as_u32();
    span[eu as usize].0 = clock;
    let mut stack: Vec<(u32, u32)> = Vec::with_capacity(rpo.len().min(64));
    stack.push((eu, first_child[eu as usize]));
    while let Some(top) = stack.last_mut() {
        let child = top.1;
        if child != u32::MAX {
            top.1 = next_sibling[child as usize];
            clock += 1;
            span[child as usize].0 = clock;
            stack.push((child, first_child[child as usize]));
        } else {
            let node = top.0;
            clock += 1;
            span[node as usize].1 = clock;
            stack.pop();
        }
    }
    span
}

/// One natural loop: all back edges to one header, bodies merged.
///
/// `blocks` is an ORDERED set (#503). Passes walk it to collect
/// candidates — rangeopt's versioner builds its guard chain in the
/// order it meets the loop's bounds guards — and a `HashSet` here
/// handed every such walk a per-process random order (`RandomState`),
/// so two builds of one program with one compiler emitted the guards
/// in different orders, the bodies hashed differently, and dedup,
/// clustering and the LLVM text all followed. Block ids are dense in
/// layout order after compaction, so id order is layout order.
pub(crate) struct NaturalLoop {
    pub header: Block,
    pub blocks: BTreeSet<Block>,
}

pub(crate) struct Loops {
    /// Innermost-first (post-order by containment is not guaranteed;
    /// consumers filter by block-set size when nesting matters).
    pub loops: Vec<NaturalLoop>,
    /// Loop nesting depth per block index (0 = not in any loop).
    depth_vec: Vec<u32>,
}

impl Loops {
    #[inline]
    pub fn depth(&self, b: Block) -> u32 {
        self.depth_vec.get(b.index()).copied().unwrap_or(0)
    }
}

pub(crate) fn loops(f: &Function, cfg: &Cfg, doms: &Doms) -> Loops {
    if !has_possible_loop(f) {
        return Loops {
            loops: Vec::new(),
            depth_vec: Vec::new(),
        };
    }
    let mut by_header: BTreeMap<Block, BTreeSet<Block>> = BTreeMap::new();
    for &b in &cfg.rpo {
        let (ns, succs) = block_succs(f, b);
        for &s in &succs[..ns] {
            if cfg.is_reachable(s) && doms.dominates(s, b) {
                // b -> s is a back edge; collect the natural loop.
                let body = by_header.entry(s).or_default();
                body.insert(s);
                let mut stack = vec![b];
                while let Some(x) = stack.pop() {
                    if body.insert(x) {
                        for &p in cfg.preds(x) {
                            stack.push(p);
                        }
                    }
                }
            }
        }
    }
    if by_header.is_empty() {
        return Loops {
            loops: Vec::new(),
            depth_vec: Vec::new(),
        };
    }
    let mut loops: Vec<NaturalLoop> = by_header
        .into_iter()
        .map(|(header, blocks)| NaturalLoop { header, blocks })
        .collect();
    // Deterministic order: by header id; innermost (smallest) first on ties.
    loops.sort_by_key(|l| (l.blocks.len(), l.header));
    let mut depth_vec = vec![0u32; f.blocks.len()];
    for l in &loops {
        for &b in &l.blocks {
            depth_vec[b.index()] += 1;
        }
    }
    Loops { loops, depth_vec }
}

// ------------------------------------------------------------ values ----

/// The instruction defining `v`, if it is an instruction result.
pub(crate) fn def_inst(f: &Function, v: Value) -> Option<Inst> {
    match f.values[v].def {
        ValueDef::Result(i, _) => Some(i),
        ValueDef::Param(..) => None,
    }
}

/// The `iconst` payload of `v`, if that is its definition.
pub(crate) fn const_int(f: &Function, v: Value) -> Option<i64> {
    let i = def_inst(f, v)?;
    match (f.insts[i].op, f.insts[i].aux) {
        (Opcode::Iconst, Aux::Int(n)) => Some(n),
        _ => None,
    }
}

/// The `bconst` payload of `v`, if that is its definition.
pub(crate) fn const_bool(f: &Function, v: Value) -> Option<bool> {
    let i = def_inst(f, v)?;
    match (f.insts[i].op, f.insts[i].aux) {
        (Opcode::Bconst, Aux::Bool(b)) => Some(b),
        _ => None,
    }
}

/// Resolve a replacement map transitively (a→b, b→c ⇒ a→c).
pub(crate) fn resolve(map: &HashMap<Value, Value>, mut v: Value) -> Value {
    let mut hops = 0;
    while let Some(&n) = map.get(&v) {
        v = n;
        hops += 1;
        debug_assert!(hops < 1_000_000, "replacement cycle");
    }
    v
}

/// Resolve a dense replacement table transitively (`u32::MAX` = unmapped).
#[inline]
pub(crate) fn resolve_dense(map: &[u32], mut v: Value) -> Value {
    let mut hops = 0;
    loop {
        let n = map.get(v.index()).copied().unwrap_or(u32::MAX);
        if n == u32::MAX {
            return v;
        }
        v = Value::new(n);
        hops += 1;
        debug_assert!(hops < 1_000_000, "replacement cycle");
    }
}

/// Rewrite every use in the (reachable) layout through `map`:
/// instruction operands and branch-edge arguments. Facts are NOT
/// rewritten here — fact changes are pass decisions, recorded against
/// the pass context (D2).
pub(crate) fn replace_uses(f: &mut Function, map: &HashMap<Value, Value>) {
    if map.is_empty() {
        return;
    }
    let mut dense = vec![u32::MAX; f.values.len()];
    for (&k, &v) in map {
        if k.index() < dense.len() {
            dense[k.index()] = v.as_u32();
        }
    }
    replace_uses_dense(f, &dense);
}

/// Rewrite every use in `f.layout` through a dense replacement table
/// (`u32::MAX` = unmapped), with zero heap allocations.
pub(crate) fn replace_uses_dense(f: &mut Function, map: &[u32]) {
    for bi in 0..f.layout.len() {
        let b = f.layout[bi];
        let n_insts = f.blocks[b].insts.len();
        for ii in 0..n_insts {
            let inst = f.blocks[b].insts[ii];
            let args = f.insts[inst].args;
            for i in 0..args.len() {
                let v = f.vpool.at(args, i);
                let r = resolve_dense(map, v);
                if r != v {
                    f.vpool.set(args, i, r);
                }
            }
            match f.insts[inst].aux {
                Aux::Jump(bc) => {
                    for i in 0..bc.args.len() {
                        let v = f.vpool.at(bc.args, i);
                        let r = resolve_dense(map, v);
                        if r != v {
                            f.vpool.set(bc.args, i, r);
                        }
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for i in 0..bc.args.len() {
                            let v = f.vpool.at(bc.args, i);
                            let r = resolve_dense(map, v);
                            if r != v {
                                f.vpool.set(bc.args, i, r);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

// ------------------------------------------------------------ op sets ----

/// Ops GVN may hash-cons: pure values, where two instructions with
/// identical operands and payload produce identical results — and, for
/// the checked family, identical trap behavior (deduplication keeps
/// the surviving check, so the verdict is unchanged; X3 holds).
pub(crate) fn is_gvn_pure(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Iconst
            | Opcode::Fconst
            | Opcode::Bconst
            | Opcode::IaddChk
            | Opcode::IsubChk
            | Opcode::ImulChk
            | Opcode::IdivChk
            | Opcode::IremChk
            | Opcode::IaddWrap
            | Opcode::IsubWrap
            | Opcode::ImulWrap
            | Opcode::IaddSat
            | Opcode::IsubSat
            | Opcode::ImulSat
            | Opcode::UaddChk
            | Opcode::UsubChk
            | Opcode::UmulChk
            | Opcode::UdivChk
            | Opcode::UremChk
            | Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Shl
            | Opcode::Lshr
            | Opcode::Ashr
            | Opcode::Fadd
            | Opcode::Fsub
            | Opcode::Fmul
            | Opcode::Fdiv
            | Opcode::Frem
            | Opcode::Fneg
            | Opcode::Fma
            | Opcode::Fpromote
            | Opcode::Icmp
            | Opcode::Fcmp
            | Opcode::Sext
            | Opcode::Zext
            | Opcode::Itrunc
            | Opcode::F64Bits
            | Opcode::F64FromBits
            | Opcode::PtrOff
            | Opcode::PtrToInt
            | Opcode::PtrFromInt
            | Opcode::AggMake
            | Opcode::AggGet
            | Opcode::DataAddr
            | Opcode::FuncAddr
            | Opcode::EuMakeOk
            | Opcode::EuMakeErr
            | Opcode::EuIsErr
            | Opcode::EuOk
            | Opcode::EuErr
            | Opcode::UnionMake
            | Opcode::UnionView
    )
}

/// Ops DCE may remove when their results are unused: pure AND
/// trap-free. The checked family is deliberately ABSENT — removing a
/// dead `iadd.chk` would remove a potential trap, changing the
/// verdict (X3: traps are observable outcomes). Range-proven checks
/// are first rewritten to `*.wrap` by the range pass; the wrap form
/// then dies here.
pub(crate) fn is_removable(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Iconst
            | Opcode::Fconst
            | Opcode::Bconst
            | Opcode::IaddWrap
            | Opcode::IsubWrap
            | Opcode::ImulWrap
            | Opcode::IaddSat
            | Opcode::IsubSat
            | Opcode::ImulSat
            | Opcode::Band
            | Opcode::Bor
            | Opcode::Bxor
            | Opcode::Shl
            | Opcode::Lshr
            | Opcode::Ashr
            | Opcode::Fadd
            | Opcode::Fsub
            | Opcode::Fmul
            | Opcode::Fdiv
            | Opcode::Frem
            | Opcode::Fneg
            | Opcode::Fma
            | Opcode::Fpromote
            | Opcode::Icmp
            | Opcode::Fcmp
            | Opcode::Sext
            | Opcode::Zext
            | Opcode::Itrunc
            | Opcode::F64Bits
            | Opcode::F64FromBits
            | Opcode::PtrOff
            | Opcode::PtrToInt
            | Opcode::PtrFromInt
            | Opcode::AggMake
            | Opcode::AggGet
            | Opcode::DataAddr
            | Opcode::FuncAddr
            | Opcode::EuMakeOk
            | Opcode::EuMakeErr
            | Opcode::EuIsErr
            | Opcode::EuOk
            | Opcode::EuErr
            | Opcode::UnionMake
            | Opcode::UnionView
            // A dead load is removable: safe-tier WIR loads cannot
            // trap (a live token is structural proof of validity),
            // and reading memory has no effect.
            | Opcode::Load
    )
}

/// Pointer provenance + escape for one region: the pointers minted by
/// its allocations (closed over `ptr.off`), and whether any of them
/// ESCAPES — is seen anywhere other than a load/store ADDRESS position
/// or a further `ptr.off` base. Escape is what makes a region
/// externally observable even without its token: runtime read shims
/// (`__wolf_rt_print_str`-class calls) take raw pointers with no token
/// operand, so a region whose pointer reached ANY call, store-value,
/// return, aggregate, or block argument must be treated as read (and,
/// for spawn seams, as crossing a schedule point — the conc
/// conservatism barrier).
pub(crate) struct RegionPtrs {
    pub escapes: bool,
}

/// Fast check: can `f` possibly contain a natural loop?
/// A single-block function has a natural loop only if its terminator branches
/// back to that block.
pub(crate) fn has_possible_loop(f: &Function) -> bool {
    match f.layout.as_slice() {
        [] => false,
        &[b] => {
            let Some(&term) = f.blocks[b].insts.last() else {
                return false;
            };
            match f.insts[term].aux {
                Aux::Jump(bc) => bc.block == b,
                Aux::Br(t, e) => t.block == b || e.block == b,
                _ => false,
            }
        }
        _ => true,
    }
}

/// Find every candidate region whose allocation pointer (closed over
/// `ptr.off`) escapes, in at most two linear sweeps over `f.layout`.
/// Matches [`region_pointers`] for every region in `candidates`.
pub(crate) fn escaped_regions_counted(
    f: &Function,
    types: &TypeInterner,
    candidates: &HashSet<u32>,
    insts_walked: &mut usize,
) -> HashSet<u32> {
    use crate::entity::EntityRef;
    use crate::types::TypeData;
    if candidates.is_empty() {
        return HashSet::new();
    }
    let mut cand_vec: Vec<u32> = Vec::with_capacity(candidates.len());
    let mut cand_slot: HashMap<u32, u32> = HashMap::with_capacity(candidates.len());
    for &r in candidates {
        let slot = cand_vec.len() as u32;
        cand_vec.push(r);
        cand_slot.insert(r, slot);
    }
    let mut ptr_slot: Vec<u32> = vec![u32::MAX; f.values.len()];
    let mut any_ptr = false;
    // Sweep 1: seed allocation pointers and close over `ptr.off` in
    // layout order (matching `region_pointers`).
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            *insts_walked += 1;
            let data = &f.insts[inst];
            match data.op {
                Opcode::RegionAlloc | Opcode::StackAlloc => {
                    if let Some(tok) = f.vpool.get_at(data.results, 1)
                        && let TypeData::Mem(r) = types.get(f.value_ty(tok))
                        && let Some(&slot) = cand_slot.get(&r.as_u32())
                    {
                        ptr_slot[f.vpool.at(data.results, 0).index()] = slot;
                        any_ptr = true;
                    }
                }
                Opcode::PtrOff => {
                    let s = ptr_slot[f.vpool.at(data.args, 0).index()];
                    if s != u32::MAX {
                        ptr_slot[f.vpool.at(data.results, 0).index()] = s;
                    }
                }
                _ => {}
            }
        }
    }
    if !any_ptr {
        return HashSet::new();
    }
    // Sweep 2: escape scan over all candidate regions simultaneously.
    let mut escaped = vec![false; cand_vec.len()];
    let mut remaining = cand_vec.len();
    'scan: for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            *insts_walked += 1;
            let data = &f.insts[inst];
            match data.op {
                Opcode::Load | Opcode::PtrOff | Opcode::Icmp => {}
                Opcode::Store => {
                    let s = ptr_slot[f.vpool.at(data.args, 0).index()];
                    if s != u32::MAX && !escaped[s as usize] {
                        escaped[s as usize] = true;
                        remaining -= 1;
                    }
                }
                _ => {
                    for v in f.vpool.iter(data.args) {
                        let s = ptr_slot[v.index()];
                        if s != u32::MAX && !escaped[s as usize] {
                            escaped[s as usize] = true;
                            remaining -= 1;
                        }
                    }
                }
            }
            match data.aux {
                Aux::Jump(bc) => {
                    for v in f.vpool.iter(bc.args) {
                        let s = ptr_slot[v.index()];
                        if s != u32::MAX && !escaped[s as usize] {
                            escaped[s as usize] = true;
                            remaining -= 1;
                        }
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for v in f.vpool.iter(bc.args) {
                            let s = ptr_slot[v.index()];
                            if s != u32::MAX && !escaped[s as usize] {
                                escaped[s as usize] = true;
                                remaining -= 1;
                            }
                        }
                    }
                }
                _ => {}
            }
            if remaining == 0 {
                break 'scan;
            }
        }
    }
    let mut out = HashSet::new();
    for (slot, is_esc) in escaped.into_iter().enumerate() {
        if is_esc {
            out.insert(cand_vec[slot]);
        }
    }
    out
}

pub(crate) fn region_pointers(f: &Function, types: &TypeInterner, region: u32) -> RegionPtrs {
    use crate::entity::EntityRef;
    use crate::types::TypeData;
    let mut ptrs = vec![false; f.values.len()];
    let mut any_ptr = false;
    // Seed: allocation pointer results whose token result mints the
    // region; close over ptr.off in layout order (defs precede uses,
    // so one forward sweep suffices per SSA dominance).
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            let data = &f.insts[inst];
            match data.op {
                Opcode::RegionAlloc | Opcode::StackAlloc => {
                    if let Some(tok) = f.vpool.get_at(data.results, 1)
                        && let TypeData::Mem(r) = types.get(f.value_ty(tok))
                        && r.as_u32() == region
                    {
                        ptrs[f.vpool.at(data.results, 0).index()] = true;
                        any_ptr = true;
                    }
                }
                Opcode::PtrOff => {
                    if ptrs[f.vpool.at(data.args, 0).index()] {
                        ptrs[f.vpool.at(data.results, 0).index()] = true;
                    }
                }
                _ => {}
            }
        }
    }
    if !any_ptr {
        return RegionPtrs { escapes: false };
    }
    // Escape scan.
    let mut escapes = false;
    'scan: for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            let data = &f.insts[inst];
            match data.op {
                Opcode::Load | Opcode::PtrOff | Opcode::Icmp => {}
                Opcode::Store => {
                    if ptrs[f.vpool.at(data.args, 0).index()] {
                        escapes = true;
                        break 'scan;
                    }
                }
                _ => {
                    if f.vpool.iter(data.args).any(|v| ptrs[v.index()]) {
                        escapes = true;
                        break 'scan;
                    }
                }
            }
            match data.aux {
                Aux::Jump(bc) => {
                    if f.vpool.iter(bc.args).any(|v| ptrs[v.index()]) {
                        escapes = true;
                        break 'scan;
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        if f.vpool.iter(bc.args).any(|v| ptrs[v.index()]) {
                            escapes = true;
                            break 'scan;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    RegionPtrs { escapes }
}
