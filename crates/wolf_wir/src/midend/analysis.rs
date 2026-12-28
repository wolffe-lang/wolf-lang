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

use crate::ir::{Aux, Block, Function, Inst, Value, ValueDef};
use crate::ops::Opcode;
use crate::print::successors;
use crate::types::TypeInterner;

/// Reachable control flow: RPO order and predecessor lists.
pub(crate) struct Cfg {
    /// Reachable blocks in reverse postorder; entry first.
    pub rpo: Vec<Block>,
    pub preds: HashMap<Block, Vec<Block>>,
    pub reachable: HashSet<Block>,
}

pub(crate) fn cfg(f: &Function) -> Cfg {
    let mut post: Vec<Block> = Vec::new();
    let mut seen: HashSet<Block> = HashSet::new();
    if let Some(entry) = f.entry() {
        let mut stack: Vec<(Block, usize)> = vec![(entry, 0)];
        seen.insert(entry);
        while let Some((b, i)) = stack.last().copied() {
            let mut succs = successors(f, b);
            succs.reverse();
            if i < succs.len() {
                stack.last_mut().expect("nonempty").1 += 1;
                let s = succs[i];
                if f.blocks.contains(s) && seen.insert(s) {
                    stack.push((s, 0));
                }
            } else {
                post.push(b);
                stack.pop();
            }
        }
    }
    post.reverse();
    let mut preds: HashMap<Block, Vec<Block>> = HashMap::new();
    for &b in &post {
        preds.entry(b).or_default();
        for s in successors(f, b) {
            if seen.contains(&s) {
                preds.entry(s).or_default().push(b);
            }
        }
    }
    Cfg {
        rpo: post,
        preds,
        reachable: seen,
    }
}

/// Immediate dominators (Cooper–Harvey–Kennedy over RPO).
pub(crate) struct Doms {
    idom: HashMap<Block, Block>,
    /// Each block of the dominator tree's (preorder, postorder) numbers:
    /// `a` dominates `b` exactly when `b`'s span sits inside `a`'s, so
    /// a dominance test is two comparisons, not a walk up the tree
    /// (wolf-lang#983).
    span: HashMap<Block, (u32, u32)>,
}

impl Doms {
    pub fn idom(&self, b: Block) -> Option<Block> {
        let d = *self.idom.get(&b)?;
        if d == b { None } else { Some(d) }
    }

    /// `b`'s preorder number in the dominator tree, when it is in the
    /// tree: along one dominator chain, deeper blocks number higher.
    pub fn preorder(&self, b: Block) -> Option<u32> {
        self.span.get(&b).map(|s| s.0)
    }

    /// Does `a` dominate `b`? (Reflexive.)
    pub fn dominates(&self, a: Block, b: Block) -> bool {
        if a == b {
            return true;
        }
        if let (Some(&(apre, apost)), Some(&(bpre, bpost))) = (self.span.get(&a), self.span.get(&b))
        {
            return apre < bpre && bpost < apost;
        }
        // A block outside the tree: the walk, which answers false.
        let mut cur = b;
        loop {
            if cur == a {
                return true;
            }
            match self.idom.get(&cur) {
                Some(&d) if d != cur => cur = d,
                _ => return false,
            }
        }
    }
}

pub(crate) fn dominators(cfg: &Cfg) -> Doms {
    let mut order: HashMap<Block, usize> = HashMap::new();
    for (i, &b) in cfg.rpo.iter().enumerate() {
        order.insert(b, i);
    }
    let mut idom: HashMap<Block, Block> = HashMap::new();
    let Some(&entry) = cfg.rpo.first() else {
        return Doms {
            idom,
            span: HashMap::new(),
        };
    };
    idom.insert(entry, entry);
    let intersect = |idom: &HashMap<Block, Block>, mut a: Block, mut b: Block| -> Block {
        while a != b {
            while order[&a] > order[&b] {
                a = idom[&a];
            }
            while order[&b] > order[&a] {
                b = idom[&b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in cfg.rpo.iter().skip(1) {
            let mut new_idom: Option<Block> = None;
            for &p in &cfg.preds[&b] {
                if !idom.contains_key(&p) {
                    continue;
                }
                new_idom = Some(match new_idom {
                    None => p,
                    Some(cur) => intersect(&idom, cur, p),
                });
            }
            if let Some(ni) = new_idom
                && idom.get(&b) != Some(&ni)
            {
                idom.insert(b, ni);
                changed = true;
            }
        }
    }
    let span = tree_spans(&idom, entry);
    Doms { idom, span }
}

/// Preorder and postorder numbers over the dominator tree rooted at
/// `entry`, by an explicit stack (a deep tree must not recurse).
fn tree_spans(idom: &HashMap<Block, Block>, entry: Block) -> HashMap<Block, (u32, u32)> {
    let mut kids: HashMap<Block, Vec<Block>> = HashMap::new();
    for (&b, &d) in idom {
        if b != d {
            kids.entry(d).or_default().push(b);
        }
    }
    let mut span: HashMap<Block, (u32, u32)> = HashMap::new();
    let mut clock = 0u32;
    let mut stack: Vec<(Block, usize)> = vec![(entry, 0)];
    span.insert(entry, (clock, 0));
    while let Some(top) = stack.last_mut() {
        let (b, next) = (top.0, top.1);
        match kids.get(&b).and_then(|k| k.get(next)) {
            Some(&c) => {
                top.1 += 1;
                clock += 1;
                span.insert(c, (clock, 0));
                stack.push((c, 0));
            }
            None => {
                clock += 1;
                if let Some(s) = span.get_mut(&b) {
                    s.1 = clock;
                }
                stack.pop();
            }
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
    /// Loop nesting depth per block (0 = not in any loop).
    pub depth: HashMap<Block, u32>,
}

pub(crate) fn loops(f: &Function, cfg: &Cfg, doms: &Doms) -> Loops {
    let mut by_header: BTreeMap<Block, BTreeSet<Block>> = BTreeMap::new();
    for &b in &cfg.rpo {
        for s in successors(f, b) {
            if cfg.reachable.contains(&s) && doms.dominates(s, b) {
                // b -> s is a back edge; collect the natural loop.
                let body = by_header.entry(s).or_default();
                body.insert(s);
                let mut stack = vec![b];
                while let Some(x) = stack.pop() {
                    if body.insert(x) {
                        for &p in cfg.preds.get(&x).map(|v| v.as_slice()).unwrap_or(&[]) {
                            stack.push(p);
                        }
                    }
                }
            }
        }
    }
    let mut loops: Vec<NaturalLoop> = by_header
        .into_iter()
        .map(|(header, blocks)| NaturalLoop { header, blocks })
        .collect();
    // Deterministic order: by header id; innermost (smallest) first on ties.
    loops.sort_by_key(|l| (l.blocks.len(), l.header));
    let mut depth: HashMap<Block, u32> = HashMap::new();
    for l in &loops {
        for &b in &l.blocks {
            *depth.entry(b).or_insert(0) += 1;
        }
    }
    Loops { loops, depth }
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

/// Rewrite every use in the (reachable) layout through `map`:
/// instruction operands and branch-edge arguments. Facts are NOT
/// rewritten here — fact changes are pass decisions, recorded against
/// the pass context (D2).
pub(crate) fn replace_uses(f: &mut Function, map: &HashMap<Value, Value>) {
    if map.is_empty() {
        return;
    }
    let blocks: Vec<Block> = f.layout.clone();
    for b in blocks {
        let insts = f.blocks[b].insts.clone();
        for inst in insts {
            let args = f.insts[inst].args;
            for (i, v) in f.vpool.get(args).into_iter().enumerate() {
                let r = resolve(map, v);
                if r != v {
                    f.vpool.set(args, i, r);
                }
            }
            match f.insts[inst].aux {
                Aux::Jump(bc) => {
                    for (i, v) in f.vpool.get(bc.args).into_iter().enumerate() {
                        let r = resolve(map, v);
                        if r != v {
                            f.vpool.set(bc.args, i, r);
                        }
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for (i, v) in f.vpool.get(bc.args).into_iter().enumerate() {
                            let r = resolve(map, v);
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
