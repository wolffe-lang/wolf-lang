//! Interprocedural range facts (`ceca1d1`): ranges for values a function did
//! not compute — a callee's return, a parameter's meet over its call
//! sites, and a container whose loads inherit what its stores provably
//! put in.
//!
//! # Posture (both addenda)
//!
//! X3 is locked: checked arithmetic stays, and **no range fact is
//! minted without a proof**. Everything here is built so the fast path
//! exists only where the proof does:
//!
//! - the analysis is WHOLE-PROGRAM (the release tier is whole-program)
//!   and runs on the final bodies of the phase, so what it proves
//!   is what the backend sees;
//! - every unprovable shape poisons, at fact-COLLECTION time: a store
//!   the scan cannot attribute, a container reaching an external
//!   `decl` it does not know, a `call.ind` (`18931bc`: an indirect call
//!   contributes no summary edge — so here it KILLS), an exported or
//!   address-taken function's parameters (the C membrane and function
//!   pointers can deliver anything);
//! - a value the scan has no provenance rule for (an `eu.ok`, a call
//!   result other than `__wolf_rt_list32_new`, any op without an arm) is
//!   the top, `Other`, never the bottom `Unset`, so a join with it
//!   proves nothing (wolf-lang#1205: left `Unset`, the join took the
//!   fresh list on its other edge for the whole value);
//! - a stack slot handed to a call exposes every container whose header
//!   was stored anywhere in it, at any offset (wolf-lang#1207: the
//!   channel looked only at the slot's base, so a list in a struct
//!   field or tuple element handed `mut` to a callee kept the caller's
//!   stale stores);
//! - a `wrapping[T]` value needs no special kill because the value
//!   EVALUATOR is honest: a `*.wrap` op whose mathematical range does
//!   not fit its type evaluates to the full type bounds — the
//!   wrap-form hole (treating a wrap form as monotone
//!   "because the pass mints the same opcode for forms it has
//!   proved") cannot recur, because nothing here reasons from opcode
//!   identity to a claim the math does not make.
//!
//! # Provenance and audit
//!
//! Facts mint as [`Just::Summary`] carrying the first 8 bytes of the
//! summary-index digest the fixpoint read, so a fact in a bare dump
//! names the exact proof context. Per-function verification is
//! shape-only for this tag (one function cannot see the program);
//! [`reverify`] is the semantic check — it recomputes the analysis on
//! the current module and demands every summary-justified fact be
//! implied by a fresh proof. The whole-program phase runs it under
//! `verify_each`.
//!
//! # The container channel, concretely
//!
//! The lowering gives a `List` one shape (`c7b7f02`/`77466a3`): a header pointer
//! `hdr`; `load.ptr hdr` is the element buffer; `ptr.off hdr, 8|16`
//! are len/cap; element access is `ptr.off buffer, idx, esize` +
//! `load`/`store`; growth pushes cross `__wolf_rt_list32_push(hdr,
//! esize, slot, …)` with the pushed value in a fresh stack slot. Two lists
//! from two `__wolf_rt_list32_new` calls own disjoint buffers (runtime
//! allocation semantics — the same tier of knowledge as "push appends
//! the slot's value"). The channel keys groups by their root — a
//! local `list_new` site or a parameter — and the meet of every
//! attributable store bounds every attributable load. Any store or
//! escape the walk cannot attribute poisons: the group (an escape) or
//! the whole function (an unattributable buffer store).
//!
//! A `mut` parameter is a pointer to the CALLER's slot holding the
//! header. Handed straight on to a module call it is the container
//! rooted at that parameter, so what the callee writes reaches every
//! caller up the chain (pass 2 closes the chain, widening what is
//! still moving); a pointer stored into it replaces the caller's
//! container, which then holds anything. wolf-lang#940 is what
//! happened when the channel read the relay as no container at all:
//! pack's `feed_all(mut keys, …)` relayed to `feed`, the only store
//! left on the caller's key list was a constant 7, and the release
//! tier decoded every key as 7.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::entity::EntityRef;
use crate::facts::{FactData, FactKind, Just};
use crate::ir::{Aux, Block, FuncId, Function, Module, Value, ValueDef};
use crate::ops::Opcode;

use super::analysis;

/// Fixed widening bound (D4: count-fixed, never wall-clock): SCC
/// members iterate this many passes, then widen to type bounds.
pub const WIDEN_PASSES: usize = 3;

type Rng = (i128, i128);

/// A container group's identity inside one function.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Root {
    /// The k-th `__wolf_rt_list32_new` call site, in RPO order — the
    /// summary's `a<k>` site id.
    Local(u32),
    /// The container reachable from parameter `i` (directly for a
    /// `ptr` param used as a header, through one load for a `mut`
    /// param holding a header slot).
    Param(u32),
}

/// What the meet over a group's stores knows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Meet {
    /// No attributable store yet (an empty container's loads never
    /// execute, so an empty meet stays grantable — the bounds guard
    /// is the loads' own problem).
    Empty,
    Range(Rng),
    Poison,
}

impl Meet {
    fn join(self, r: Option<Rng>) -> Meet {
        match (self, r) {
            (Meet::Poison, _) | (_, None) => Meet::Poison,
            (Meet::Empty, Some(r)) => Meet::Range(r),
            (Meet::Range((lo, hi)), Some((l2, h2))) => Meet::Range((lo.min(l2), hi.max(h2))),
        }
    }
    fn poison(&mut self) {
        *self = Meet::Poison;
    }
}

/// A value's provenance, for store/load attribution. The lattice is
/// Unset < specific < Other; block-parameter origins are the meet of
/// their incoming edges, iterated to a fixpoint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Origin {
    Unset,
    /// A `stack.alloc` result — slot stores are benign.
    Stack(u32),
    /// A `mut` parameter: a pointer to a slot holding a header.
    MutSlot(u32),
    /// A container header (root).
    Hdr(Root),
    /// The element buffer of a container (root).
    Data(Root),
    /// An element address inside a container (root).
    Elem(Root),
    /// A len/cap field address of some header — benign.
    HdrField,
    /// `data.addr` module data — benign.
    Const,
    /// Anything else.
    Other,
}

fn meet_origin(a: Origin, b: Origin) -> Origin {
    use Origin::*;
    match (a, b) {
        (Unset, x) | (x, Unset) => x,
        (x, y) if x == y => x,
        _ => Other,
    }
}

/// One module-level call site, with what flows through it.
#[derive(Clone, Debug)]
struct CallSite {
    callee: String,
    /// Per argument: a container root flowing as a header (directly,
    /// or as a `mut` slot holding one), an evaluated integer range, or
    /// opaque.
    args: Vec<ArgFlow>,
}

#[derive(Clone, Copy, Debug)]
enum ArgFlow {
    Container(Root),
    Int(Option<Rng>),
    Opaque,
}

/// What one function looks like to the fixpoint.
#[derive(Clone, Debug, Default)]
struct Local {
    /// Store meet per group, from attributable element stores and
    /// whitelisted pushes.
    meets: BTreeMap<Root, Meet>,
    /// Element-load result values per group.
    loads: BTreeMap<Root, Vec<Value>>,
    /// Module-function call sites.
    calls: Vec<CallSite>,
    /// Integer entry parameters: (position, value).
    int_params: Vec<(u32, Value)>,
    /// Entry parameters that reach a container group (position →
    /// root), for grant injection.
    param_roots: BTreeMap<u32, Root>,
    /// An unattributable store on a buffer-shaped address, or a raw
    /// escape the walk cannot classify: no container fact anywhere in
    /// this function, and callers treat every passed container as
    /// clobbered unbounded.
    dirty: bool,
    /// Per-param container effect, for callers: does this function
    /// (directly) write the container reachable from param i, and
    /// within what range? Closed transitively in pass 2.
    writes: BTreeMap<u32, Meet>,
    /// Params whose container is READ (loads observed) — used only
    /// for reporting; reads never kill.
    reads: BTreeSet<u32>,
}

impl Local {
    /// The group rooted at `r` may hold anything: no fact on it here,
    /// and when it is a parameter's, every caller's container passed
    /// there is clobbered unbounded.
    fn kill(&mut self, r: Root) {
        self.meets.entry(r).or_insert(Meet::Empty).poison();
        if let Root::Param(p) = r {
            self.writes.entry(p).or_insert(Meet::Empty).poison();
        }
    }
}

/// wolf-lang#1205 (rule 1): the ops the provenance fixpoint in [`scan`] has a
/// rule for. Every other op's results are `Origin::Other`.
fn has_provenance_rule(f: &Function, inst: &crate::ir::InstData) -> bool {
    match inst.op {
        Opcode::StackAlloc
        | Opcode::DataAddr
        | Opcode::Load
        | Opcode::PtrOff
        | Opcode::Jmp
        | Opcode::Br => true,
        Opcode::Call => {
            matches!(inst.aux, Aux::Callee(ef) if f.ext_funcs[ef].name == "__wolf_rt_list32_new")
        }
        _ => false,
    }
}

/// wolf-lang#1207 (rule 2): slot `s` reaches a call. Kill every container
/// whose header was stored anywhere in it, or in a slot whose pointer it
/// holds (transitively), except `keep`, the header the call's argument flow
/// carries at the slot's base.
fn kill_slot_contents(
    lf: &mut Local,
    s: u32,
    keep: Option<Root>,
    slot_roots: &HashMap<u32, BTreeSet<Root>>,
    slot_links: &HashMap<u32, BTreeSet<u32>>,
) {
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut todo = vec![s];
    while let Some(u) = todo.pop() {
        if !seen.insert(u) {
            continue;
        }
        if let Some(rs) = slot_roots.get(&u) {
            for &r in rs {
                if u == s && Some(r) == keep {
                    continue;
                }
                lf.kill(r);
            }
        }
        if let Some(ls) = slot_links.get(&u) {
            todo.extend(ls.iter().copied());
        }
    }
}

/// The whole-program result the minter and the summary emitter read.
#[derive(Clone, Debug, Default)]
pub struct Ipr {
    /// Per function: return range (post-fixpoint; None = unbounded).
    pub rets: BTreeMap<String, Option<(i128, i128)>>,
    /// Per function: integer-parameter ranges by position.
    pub args: BTreeMap<String, BTreeMap<u32, (i128, i128)>>,
    /// Per function: local container store-meets by site id (`a<k>`)
    /// — the summary's `stores=` field. Poisoned groups are absent.
    pub stores: BTreeMap<String, BTreeMap<u32, (i128, i128)>>,
    /// Per function: granted element ranges for param-rooted groups.
    pub grants: BTreeMap<String, BTreeMap<u32, (i128, i128)>>,
    /// Local-rooted element ranges (function → root site → range).
    pub local_elems: BTreeMap<String, BTreeMap<u32, (i128, i128)>>,
}

/// The work the analysis does, counted so a row can hold it to the size of
/// the program (wolf-lang#1415). `OptStats::ipr` carries it.
#[derive(Clone, Debug, Default)]
pub struct IprWork {
    /// Analyses run ([`analyze`], and the one each summary runs).
    pub runs: usize,
    /// Function names compared by a linear search while looking a
    /// callee up by name. None since the analysis indexes functions by
    /// name.
    pub name_compares: usize,
    /// Call sites the argument meets examine: the self-recursion repair
    /// and the grants, each over the sites into the function it meets.
    pub site_visits: usize,
    /// Instructions scanned to find a stack slot's prior store within
    /// its block.
    pub slot_scans: usize,
}

/// The runtime entry points the container channel understands. Any
/// OTHER external `decl` receiving a container-linked value poisons
/// the group (`import c` and the whole unknown world live behind the
/// same door).
fn whitelisted_rt(name: &str) -> bool {
    matches!(name, "__wolf_rt_list32_new" | "__wolf_rt_list32_push")
}

fn int_bounds(m: &Module, f: &Function, v: Value) -> Option<Rng> {
    m.types.int_bounds(f.value_ty(v))
}

fn sat_add(a: i128, b: i128) -> i128 {
    a.saturating_add(b)
}
fn sat_sub(a: i128, b: i128) -> i128 {
    a.saturating_sub(b)
}
fn sat_mul(a: i128, b: i128) -> i128 {
    a.saturating_mul(b)
}

/// Param-free abstract evaluation of `v`'s runtime range. `rets` maps
/// callee → known return range (the bottom-up fixpoint's current
/// knowledge). Honest by construction: a `wrap` form whose
/// mathematical range escapes its type evaluates to full type bounds;
/// block parameters evaluate to type bounds (the `76820c5` in-function
/// machinery owns loop-carried precision, not this pass).
fn eval(
    m: &Module,
    f: &Function,
    rets: &BTreeMap<String, Option<Rng>>,
    memo: &mut HashMap<Value, Option<Rng>>,
    v: Value,
    depth: usize,
) -> Option<Rng> {
    if let Some(r) = memo.get(&v) {
        return *r;
    }
    if depth == 0 {
        return int_bounds(m, f, v);
    }
    let out = eval_inner(m, f, rets, memo, v, depth);
    // Clip to the type: every value inhabits its type.
    let clipped = match (out, int_bounds(m, f, v)) {
        (Some((lo, hi)), Some((tlo, thi))) => Some((lo.max(tlo), hi.min(thi))),
        (r, _) => r,
    };
    memo.insert(v, clipped);
    clipped
}

fn eval_inner(
    m: &Module,
    f: &Function,
    rets: &BTreeMap<String, Option<Rng>>,
    memo: &mut HashMap<Value, Option<Rng>>,
    v: Value,
    depth: usize,
) -> Option<Rng> {
    let tb = int_bounds(m, f, v);
    let ValueDef::Result(i, pos) = f.values[v].def else {
        return tb; // block parameter: type bounds (see the doc)
    };
    let inst = &f.insts[i];
    let args = inst.args;
    let mut ev = |x: Value| eval(m, f, rets, memo, x, depth - 1);
    match inst.op {
        Opcode::Iconst => match inst.aux {
            Aux::Int(n) => Some((n as i128, n as i128)),
            _ => tb,
        },
        Opcode::Band => {
            // A non-negative constant mask bounds the result whatever
            // the other operand is (sound for wrap inputs too — the
            // mask applies to the machine value).
            let c0 = analysis::const_int(f, f.vpool.at(args, 0));
            let c1 = analysis::const_int(f, f.vpool.at(args, 1));
            match (c0, c1) {
                (_, Some(c)) | (Some(c), _) if c >= 0 => Some((0, c as i128)),
                _ => tb,
            }
        }
        Opcode::Zext => {
            let a0 = f.vpool.at(args, 0);
            let (flo, fhi) = ev(a0)?;
            let _ = (flo, fhi);
            // The operand's UNSIGNED width bounds the result; its own
            // signed eval may straddle, so take the type width of the
            // source.
            let src_bits = m.types.int_bounds(f.value_ty(a0));
            match src_bits {
                // i8 zext: [0, 255], etc. — the source type's unsigned
                // ceiling is (hi - lo) when lo < 0 (two's complement
                // width), else hi.
                Some((slo, shi)) if slo < 0 => Some((0, sat_add(sat_sub(shi, slo), 0))),
                Some((_, shi)) => Some((0, shi)),
                None => tb,
            }
        }
        Opcode::IaddChk | Opcode::UaddChk | Opcode::IaddWrap => {
            let (alo, ahi) = ev(f.vpool.at(args, 0))?;
            let (blo, bhi) = ev(f.vpool.at(args, 1))?;
            let r = (sat_add(alo, blo), sat_add(ahi, bhi));
            fit_or(tb, r, inst.op == Opcode::IaddWrap)
        }
        Opcode::IsubChk | Opcode::UsubChk | Opcode::IsubWrap => {
            let (alo, ahi) = ev(f.vpool.at(args, 0))?;
            let (blo, bhi) = ev(f.vpool.at(args, 1))?;
            let r = (sat_sub(alo, bhi), sat_sub(ahi, blo));
            fit_or(tb, r, inst.op == Opcode::IsubWrap)
        }
        Opcode::ImulChk | Opcode::UmulChk | Opcode::ImulWrap => {
            let (alo, ahi) = ev(f.vpool.at(args, 0))?;
            let (blo, bhi) = ev(f.vpool.at(args, 1))?;
            let c = [
                sat_mul(alo, blo),
                sat_mul(alo, bhi),
                sat_mul(ahi, blo),
                sat_mul(ahi, bhi),
            ];
            let r = (
                *c.iter().min().expect("nonempty"),
                *c.iter().max().expect("nonempty"),
            );
            fit_or(tb, r, inst.op == Opcode::ImulWrap)
        }
        Opcode::Call => {
            if pos == 0
                && let Aux::Callee(ef) = inst.aux
            {
                let name = f.ext_funcs[ef].name.as_str();
                if let Some(r) = rets.get(name) {
                    return match (*r, tb) {
                        (Some((lo, hi)), Some((tlo, thi))) => Some((lo.max(tlo), hi.min(thi))),
                        (r, _) => r,
                    };
                }
            }
            tb
        }
        _ => tb,
    }
}

/// For a checked op the machine result IS the mathematical one (it
/// trapped otherwise), so the math range stands. For a wrap op the
/// math range stands only when it FITS the type — otherwise the
/// honest answer is the full type bounds (no fact without a proof).
fn fit_or(tb: Option<Rng>, r: Rng, is_wrap: bool) -> Option<Rng> {
    match tb {
        Some((tlo, thi)) => {
            if !is_wrap || (r.0 >= tlo && r.1 <= thi) {
                Some((r.0.max(tlo), r.1.min(thi)))
            } else {
                Some((tlo, thi))
            }
        }
        None => Some(r),
    }
}

/// Origin propagation to a fixpoint (block params meet their incoming
/// edge arguments), then one attribution walk.
fn scan(m: &Module, f: &Function, index: &FuncIndex, work: &mut IprWork) -> Local {
    let mut o: Vec<Origin> = vec![Origin::Unset; f.values.len()];
    #[inline]
    fn set_origin(o: &mut [Origin], v: Value, x: Origin) -> bool {
        let cur = o[v.index()];
        let nw = meet_origin(cur, x);
        if nw != cur {
            o[v.index()] = nw;
            true
        } else {
            false
        }
    }
    let single_block = f.layout.len() == 1 && f.blocks.len() == 1;
    let rpo_owned: Vec<Block>;
    let rpo: &[Block] = if single_block {
        &f.layout
    } else {
        rpo_owned = crate::print::reachable_rpo(f);
        &rpo_owned
    };
    let mut local_seq: HashMap<u32, u32> = HashMap::new(); // inst idx → a<k>
    let mut locals = 0u32;
    // Entry params: tentative container roots; demoted to Other the
    // moment a use is not header-shaped (conservatism is a fixpoint
    // property here: demotion re-runs until stable).
    let entry_params_list = f.entry().map(|e| f.blocks[e].params).unwrap_or_default();
    let param_modes = &m.sigs[f.sig].params;
    for (i, v) in f.vpool.iter(entry_params_list).enumerate() {
        if f.value_ty(v) != crate::types::PTR {
            continue;
        }
        match param_modes.get(i).map(|p| p.mode) {
            // `mut` passes a pointer TO a header slot; the header
            // appears through `load.ptr param`.
            Some(crate::ir::Mode::Mut) => {
                set_origin(&mut o, v, Origin::MutSlot(i as u32));
            }
            // A by-value/read pointer param IS the header.
            _ => {
                set_origin(&mut o, v, Origin::Hdr(Root::Param(i as u32)));
            }
        }
    }
    // `mut` params are pointers to a slot holding the header; the
    // pattern below (load.ptr on a param) yields Hdr(Param) — start
    // them as Stack-like so `load.ptr param` maps to Hdr. A direct
    // `ptr` param IS the header. Both shapes appear in the corpus;
    // the demotion pass sorts out which one a given param is: a
    // header param used as a slot (or vice versa) demotes to Other.
    let mut last_store: HashMap<Value, Value> = HashMap::new();
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 32 {
        changed = false;
        rounds += 1;
        for &b in rpo {
            last_store.clear();
            for &ii in &f.blocks[b].insts {
                let inst = &f.insts[ii];
                let args = inst.args;
                let results = inst.results;
                match inst.op {
                    Opcode::StackAlloc => {
                        if let Some(r0) = f.vpool.first(results) {
                            changed |= set_origin(&mut o, r0, Origin::Stack(ii.as_u32()));
                        }
                    }
                    Opcode::DataAddr => {
                        if let Some(r0) = f.vpool.first(results) {
                            changed |= set_origin(&mut o, r0, Origin::Const);
                        }
                    }
                    Opcode::Call => {
                        if let Aux::Callee(ef) = inst.aux
                            && f.ext_funcs[ef].name == "__wolf_rt_list32_new"
                            && let Some(r0) = f.vpool.first(results)
                        {
                            let seq = *local_seq.entry(ii.as_u32()).or_insert_with(|| {
                                let k = locals;
                                locals += 1;
                                k
                            });
                            changed |= set_origin(&mut o, r0, Origin::Hdr(Root::Local(seq)));
                        }
                    }
                    Opcode::Store => {
                        last_store.insert(f.vpool.at(args, 1), f.vpool.at(args, 0));
                    }
                    Opcode::Load => {
                        let a0 = f.vpool.at(args, 0);
                        let base = o[a0.index()];
                        if let Some(r0) = f.vpool.first(results) {
                            let is_ptr = f.value_ty(r0) == crate::types::PTR;
                            let x = match base {
                                // data = load.ptr hdr (field 0)
                                Origin::Hdr(r) if is_ptr => Origin::Data(r),
                                // hdr = load.ptr (mut param slot)
                                Origin::MutSlot(pi) if is_ptr => Origin::Hdr(Root::Param(pi)),
                                // hdr = load.ptr (local slot a header
                                // was stored into, same block) — the
                                // optimistic read that closes the
                                // loop-carried mut-slot cycle; a slot
                                // with no same-block dominating store
                                // stays Other (conservative).
                                Origin::Stack(_) if is_ptr => {
                                    work.slot_scans += 1;
                                    match last_store.get(&a0).map(|&v| o[v.index()]) {
                                        Some(Origin::Hdr(r)) => Origin::Hdr(r),
                                        _ => Origin::Other,
                                    }
                                }
                                Origin::HdrField => Origin::Other,
                                Origin::Unset => Origin::Unset,
                                _ => Origin::Other,
                            };
                            changed |= set_origin(&mut o, r0, x);
                        }
                    }
                    Opcode::PtrOff => {
                        let a0 = f.vpool.at(args, 0);
                        let a1 = f.vpool.at(args, 1);
                        let base = o[a0.index()];
                        let k = analysis::const_int(f, a1);
                        if let Some(r0) = f.vpool.first(results) {
                            let scale = match inst.aux {
                                Aux::Scale(s) => s,
                                _ => 1,
                            };
                            let x = if k == Some(0) && scale == 1 {
                                // A zero BYTE offset is the identity —
                                // the `62da7cf` versioner's guarded subject
                                // copies are exactly ptr.off(base,0,1),
                                // and an identity hop must not demote a
                                // data pointer to an element address
                                // (the store through it would become
                                // unattributable and poison the whole
                                // container's channel). The scale is
                                // the discriminator: a zero-INDEX
                                // element access (scale > 1) is still
                                // an element address — keying on the
                                // offset alone cost a5's `src[0]` its
                                // `ceca1d1` range fact (the load stopped
                                // classifying as Elem) and made
                                // `dst[0] = …` stores unattributable
                                // (three checked adds back in the hot
                                // loop; ritual 1.011x → 0.603x).
                                base
                            } else {
                                match base {
                                    Origin::Hdr(_)
                                        if scale == 1 && matches!(k, Some(8) | Some(16)) =>
                                    {
                                        Origin::HdrField
                                    }
                                    Origin::Hdr(_) => Origin::Other,
                                    Origin::Data(r) => Origin::Elem(r),
                                    Origin::Stack(s) => Origin::Stack(s),
                                    Origin::Const => Origin::Const,
                                    Origin::Unset => Origin::Unset,
                                    _ => Origin::Other,
                                }
                            };
                            changed |= set_origin(&mut o, r0, x);
                        }
                    }
                    Opcode::Jmp => {
                        if let Aux::Jump(edge) = inst.aux {
                            let params = f.blocks[edge.block].params;
                            for (p, a) in f.vpool.iter(params).zip(f.vpool.iter(edge.args)) {
                                let ao = o[a.index()];
                                if ao != Origin::Unset {
                                    changed |= set_origin(&mut o, p, ao);
                                }
                            }
                        }
                    }
                    Opcode::Br => {
                        if let Aux::Br(t, e) = inst.aux {
                            for edge in [t, e] {
                                let params = f.blocks[edge.block].params;
                                for (p, a) in f.vpool.iter(params).zip(f.vpool.iter(edge.args)) {
                                    let ao = o[a.index()];
                                    if ao != Origin::Unset {
                                        changed |= set_origin(&mut o, p, ao);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                // wolf-lang#1205 (rule 1): a value this scan has no provenance
                // rule for is `Other`, the lattice's top, from the round it is
                // reached. `Unset` is only "not reached yet": left there, an
                // `eu.ok` or a call result other than `__wolf_rt_list32_new` met a
                // fresh header at a join as if its edge were not there, and the
                // join's loads were proved from the fresh list's stores alone.
                if !has_provenance_rule(f, inst) {
                    for r in f.vpool.iter(results) {
                        changed |= set_origin(&mut o, r, Origin::Other);
                    }
                }
            }
        }
    }
    // Attribution walk.
    let _ = locals;
    let mut lf = Local::default();
    let origin = |v: Value| o[v.index()];
    // wolf-lang#1207 (rule 2): per stack slot, every container header (or
    // interior pointer, or `mut` parameter slot) stored anywhere in it, at any
    // offset and in any block, and every slot whose pointer is stored in it.
    let mut slot_roots: HashMap<u32, BTreeSet<Root>> = HashMap::new();
    let mut slot_links: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    for &b in rpo {
        for &ii in &f.blocks[b].insts {
            if f.insts[ii].op != Opcode::Store {
                continue;
            }
            let args = f.insts[ii].args;
            let Origin::Stack(s) = origin(f.vpool.at(args, 1)) else {
                continue;
            };
            match origin(f.vpool.at(args, 0)) {
                Origin::Hdr(r) | Origin::Data(r) | Origin::Elem(r) => {
                    slot_roots.entry(s).or_default().insert(r);
                }
                Origin::MutSlot(p) => {
                    slot_roots.entry(s).or_default().insert(Root::Param(p));
                }
                Origin::Stack(t) => {
                    slot_links.entry(s).or_default().insert(t);
                }
                _ => {}
            }
        }
    }
    // First: integer entry params.
    for (i, v) in f.vpool.iter(entry_params_list).enumerate() {
        if int_bounds(m, f, v).is_some() {
            lf.int_params.push((i as u32, v));
        }
    }
    // Return evaluation happens in the fixpoint (needs rets) — here we
    // only note the returned values.
    let mut memo: HashMap<Value, Option<Rng>> = HashMap::new();
    let empty_rets: BTreeMap<String, Option<Rng>> = BTreeMap::new();
    for &b in rpo {
        last_store.clear();
        for &ii in &f.blocks[b].insts {
            let inst = &f.insts[ii];
            let args = inst.args;
            // wolf-lang#1207 (rule 2): a stack slot handed to a call exposes
            // every container stored anywhere in it, and in the slots it
            // points to: the callee can write each one, or replace it. Each
            // dies, but for the header at the slot's base that a module call's
            // argument flow carries (`slot_header`, the `mut` argument pattern
            // wolf-lang#940's channel follows). The runtime entries the channel
            // models (`whitelisted_rt`) are read below instead.
            if matches!(inst.op, Opcode::Call | Opcode::CallInd)
                && !matches!(inst.aux, Aux::Callee(ef) if whitelisted_rt(&f.ext_funcs[ef].name))
            {
                let module_call = inst.op == Opcode::Call
                    && matches!(inst.aux, Aux::Callee(ef)
                        if index.get(&f.ext_funcs[ef].name).is_some());
                for a in f.vpool.iter(args) {
                    let Origin::Stack(s) = origin(a) else {
                        continue;
                    };
                    let keep = if module_call {
                        slot_header(&last_store, a, &o, work)
                    } else {
                        None
                    };
                    kill_slot_contents(&mut lf, s, keep, &slot_roots, &slot_links);
                }
            }
            match inst.op {
                Opcode::Store => {
                    // Store [val, addr, tok].
                    let a0 = f.vpool.at(args, 0);
                    let a1 = f.vpool.at(args, 1);
                    let addr = origin(a1);
                    match addr {
                        Origin::Elem(r) => {
                            let vr = eval(m, f, &empty_rets, &mut memo, a0, 8);
                            let e = lf.meets.entry(r).or_insert(Meet::Empty);
                            *e = e.join(vr);
                            if let Root::Param(p) = r {
                                let w = lf.writes.entry(p).or_insert(Meet::Empty);
                                *w = w.join(vr);
                            }
                        }
                        // wolf-lang#940: a pointer stored into a `mut`
                        // parameter's slot REPLACES the container the
                        // caller passed (`keys = fresh`). After the
                        // call the caller reloads its slot and reads a
                        // list it never saw a store into, so the
                        // container reachable from param p is written
                        // with anything — for every caller, and for
                        // this function's own later loads.
                        Origin::MutSlot(p) if f.value_ty(a0) == crate::types::PTR => {
                            lf.kill(Root::Param(p));
                            if let Origin::Hdr(r) = origin(a0) {
                                // The stored header's identity escapes
                                // into the caller's slot.
                                lf.kill(r);
                            }
                        }
                        Origin::Stack(_) | Origin::HdrField | Origin::Const => {}
                        // A store of a HEADER into a stack slot is the
                        // `mut` argument pattern; benign as a store —
                        // the slot's flow is handled at call sites.
                        _ if matches!(origin(a0), Origin::Hdr(_)) => {
                            if !matches!(addr, Origin::Stack(_)) {
                                // A header stored somewhere the walk
                                // cannot name: identity escapes.
                                if let Origin::Hdr(r) = origin(a0) {
                                    lf.meets.entry(r).or_insert(Meet::Empty).poison();
                                } else {
                                    lf.dirty = true;
                                }
                            }
                        }
                        Origin::Unset | Origin::Other => {
                            // An unattributable store: if it could be a
                            // buffer, every fact here dies.
                            lf.dirty = true;
                        }
                        _ => {}
                    }
                    last_store.insert(a1, a0);
                }
                Opcode::Load => {
                    let addr = origin(f.vpool.at(args, 0));
                    if let Origin::Elem(r) = addr
                        && let Some(r0) = f.vpool.first(inst.results)
                        && int_bounds(m, f, r0).is_some()
                    {
                        lf.loads.entry(r).or_default().push(r0);
                        if let Root::Param(p) = r {
                            lf.reads.insert(p);
                        }
                    }
                }
                Opcode::CallInd => {
                    // `18931bc`: no summary edge — anything container-linked
                    // through an indirect call dies, loudly.
                    for a in f.vpool.iter(args) {
                        if let Some(r) = reached_root(&last_store, a, &o, work) {
                            lf.kill(r);
                        }
                    }
                }
                Opcode::Call => {
                    let Aux::Callee(ef) = inst.aux else { continue };
                    let name = &f.ext_funcs[ef].name;
                    let is_module_fn = index.get(name).is_some();
                    if is_module_fn {
                        let mut flows = Vec::with_capacity(args.len());
                        for a in f.vpool.iter(args) {
                            let flow = match origin(a) {
                                Origin::Hdr(r) => ArgFlow::Container(r),
                                // wolf-lang#940: this function's own
                                // `mut` parameter handed straight on
                                // (`feed_all` relaying `mut keys` to
                                // `feed`) is the container rooted at
                                // that parameter. Read as opaque, every
                                // write the callee makes through it was
                                // lost to this function's callers.
                                Origin::MutSlot(p) => ArgFlow::Container(Root::Param(p)),
                                Origin::Stack(_) => {
                                    // A slot: if a header was stored
                                    // into it in this block before the
                                    // call, the callee sees that
                                    // container through a mut param.
                                    match slot_header(&last_store, a, &o, work) {
                                        Some(r) => ArgFlow::Container(r),
                                        None => ArgFlow::Opaque,
                                    }
                                }
                                Origin::Data(r) | Origin::Elem(r) => {
                                    // Raw interior pointers across a
                                    // call: identity laundering — kill.
                                    lf.meets.entry(r).or_insert(Meet::Empty).poison();
                                    ArgFlow::Opaque
                                }
                                _ => {
                                    if int_bounds(m, f, a).is_some() {
                                        ArgFlow::Int(eval(m, f, &empty_rets, &mut memo, a, 8))
                                    } else {
                                        ArgFlow::Opaque
                                    }
                                }
                            };
                            flows.push(flow);
                        }
                        lf.calls.push(CallSite {
                            callee: name.clone(),
                            args: flows,
                        });
                    } else if whitelisted_rt(name) {
                        if name == "__wolf_rt_list32_push" {
                            // push(hdr, esize, slot, …): the pushed value
                            // is the slot's dominating store in this
                            // block.
                            let hdr = origin(f.vpool.at(args, 0));
                            let Origin::Hdr(r) = hdr else {
                                lf.dirty = true;
                                continue;
                            };
                            work.slot_scans += 1;
                            match last_store.get(&f.vpool.at(args, 2)).copied() {
                                Some(v) => {
                                    let vr = eval(m, f, &empty_rets, &mut memo, v, 8);
                                    let e = lf.meets.entry(r).or_insert(Meet::Empty);
                                    *e = e.join(vr);
                                    if let Root::Param(p) = r {
                                        let w = lf.writes.entry(p).or_insert(Meet::Empty);
                                        *w = w.join(vr);
                                    }
                                }
                                None => {
                                    lf.meets.entry(r).or_insert(Meet::Empty).poison();
                                    if let Root::Param(p) = r {
                                        lf.writes.entry(p).or_insert(Meet::Empty).poison();
                                    }
                                }
                            }
                        }
                        // list_new handled in origin pass.
                    } else {
                        // Unknown external: any container-linked
                        // argument dies (import c and the whole world).
                        for a in f.vpool.iter(args) {
                            if let Some(r) = reached_root(&last_store, a, &o, work) {
                                lf.kill(r);
                            }
                        }
                    }
                }
                Opcode::Ret => {
                    // Returned headers escape identity.
                    for a in f.vpool.iter(args) {
                        if let Origin::Hdr(r) | Origin::Data(r) | Origin::Elem(r) = origin(a) {
                            lf.meets.entry(r).or_insert(Meet::Empty).poison();
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Param roots that survived with clean usage: single pass over `o`
    // collects every parameter root appearing as `Origin::Hdr(Root::Param(i))`.
    let n_params = entry_params_list.len();
    let mut param_hdr_seen = vec![false; n_params];
    for &orig in &o {
        if let Origin::Hdr(Root::Param(p)) = orig
            && (p as usize) < n_params
        {
            param_hdr_seen[p as usize] = true;
        }
    }
    for (i, seen) in param_hdr_seen.into_iter().enumerate() {
        if seen {
            let i = i as u32;
            lf.param_roots.insert(i, Root::Param(i));
        }
    }
    lf
}

/// The container header stored into `slot` before the current instruction
/// in the same block (the `mut` argument pattern).
#[inline]
fn slot_header(
    last_store: &HashMap<Value, Value>,
    slot: Value,
    o: &[Origin],
    work: &mut IprWork,
) -> Option<Root> {
    work.slot_scans += 1;
    let v = *last_store.get(&slot)?;
    match o[v.index()] {
        Origin::Hdr(r) => Some(r),
        _ => None,
    }
}

/// The container a call argument reaches, for the kills at a call the
/// channel cannot see into: a header or a pointer into one, this
/// function's own `mut` parameter slot (the container rooted at that
/// parameter, wolf-lang#940), or a stack slot a header was stored
/// into before the call.
#[inline]
fn reached_root(
    last_store: &HashMap<Value, Value>,
    a: Value,
    o: &[Origin],
    work: &mut IprWork,
) -> Option<Root> {
    match o[a.index()] {
        Origin::Hdr(r) | Origin::Data(r) | Origin::Elem(r) => Some(r),
        Origin::MutSlot(p) => Some(Root::Param(p)),
        Origin::Stack(_) => slot_header(last_store, a, o, work),
        _ => None,
    }
}

/// Run the whole-program analysis. `digest_prefix` is the provenance
/// tag every minted fact carries.
pub fn analyze(m: &Module) -> Ipr {
    analyze_counted(m, &mut IprWork::default())
}

/// [`analyze`], counting its work into `work` (wolf-lang#1415).
pub(crate) fn analyze_counted(m: &Module, work: &mut IprWork) -> Ipr {
    work.runs += 1;
    let index = FuncIndex::new(m);
    // ---- local scans ---------------------------------------------------
    let mut locals: BTreeMap<String, Local> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (_, f) in m.funcs.iter() {
        locals.insert(f.name.clone(), scan(m, f, &index, work));
        order.push(f.name.clone());
    }
    order.sort();
    // Flags the grant pass needs.
    let mut exported: BTreeSet<String> = BTreeSet::new();
    let mut address_taken: BTreeSet<String> = BTreeSet::new();
    for (_, f) in m.funcs.iter() {
        if f.export || f.name == "main" {
            exported.insert(f.name.clone());
        }
        for &b in &f.layout {
            for &ii in &f.blocks[b].insts {
                if f.insts[ii].op == Opcode::FuncAddr
                    && let Aux::Callee(ef) = f.insts[ii].aux
                {
                    address_taken.insert(f.ext_funcs[ef].name.clone());
                }
            }
        }
    }
    for d in &m.data {
        for fname in &d.funcs {
            address_taken.insert(fname.clone());
        }
    }

    // ---- pass 2: close argw transitively (bottom-up, widened) ----------
    // A module call passing container root R at param j inherits the
    // callee's writes[j]; iterate WIDEN_PASSES, then widen whatever is
    // still moving to Poison until nothing moves. One round carries an
    // effect one call hop, so a chain of `mut` relays longer than
    // WIDEN_PASSES (wolf-lang#940: main → feed_all → feed is two)
    // would otherwise stop short of its root caller, and that caller's
    // loads would be proved from the stores it can see.
    for _ in 0..WIDEN_PASSES {
        if !close_writes(&mut locals, &order, false) {
            break;
        }
    }
    while close_writes(&mut locals, &order, true) {}

    // ---- pass 3: return ranges bottom-up (widened) ---------------------
    let mut rets: BTreeMap<String, Option<Rng>> = BTreeMap::new();
    for pass in 0..WIDEN_PASSES {
        let mut changed = false;
        for name in &order {
            let Some(fid) = index.get(name) else { continue };
            let f = &m.funcs[fid];
            let mut memo = HashMap::new();
            let mut joined: Option<Option<Rng>> = None;
            for &b in &f.layout {
                for &ii in &f.blocks[b].insts {
                    if f.insts[ii].op != Opcode::Ret {
                        continue;
                    }
                    let Some(rv) = f.vpool.first(f.insts[ii].args) else {
                        continue;
                    };
                    if int_bounds(m, f, rv).is_none() {
                        continue;
                    }
                    let r = eval(m, f, &rets, &mut memo, rv, 8);
                    joined = Some(match joined {
                        None => r,
                        Some(None) => None,
                        Some(Some((lo, hi))) => r.map(|(l2, h2)| (lo.min(l2), hi.max(h2))),
                    });
                }
            }
            // Full-type-bounds is "unbounded" — normalize to None so
            // no consumer (the summary's `ret=` field above all)
            // mistakes the absence of information for a fact.
            let joined = joined.flatten().filter(|&(lo, hi)| {
                let tb = ret_type_bounds(m, f);
                tb != Some((lo, hi))
            });
            let prev = rets.insert(name.clone(), joined);
            if pass == 0 || prev != Some(joined) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // ---- pass 4: parameter ranges top-down (param-free, single pass) ---
    // Entry/exported/address-taken params stay unknown. The evaluator is
    // param-free, so the incoming call-site meet converges in one pass.
    let mut args: BTreeMap<String, BTreeMap<u32, Rng>> = BTreeMap::new();
    {
        let mut incoming: HashMap<&str, BTreeMap<u32, Option<Rng>>> = HashMap::new();
        for name in &order {
            for cs in &locals[name].calls {
                let entry = incoming.entry(cs.callee.as_str()).or_default();
                for (j, af) in cs.args.iter().enumerate() {
                    let j = j as u32;
                    let r = match af {
                        ArgFlow::Int(r) => *r,
                        _ => None,
                    };
                    let slot = entry.entry(j).or_insert(Some((i128::MAX, i128::MIN)));
                    *slot = match (*slot, r) {
                        (None, _) | (_, None) => None,
                        (Some((lo, hi)), Some((l2, h2))) => {
                            if lo > hi {
                                Some((l2, h2))
                            } else {
                                Some((lo.min(l2), hi.max(h2)))
                            }
                        }
                    };
                }
            }
        }
        for name in &order {
            if exported.contains(name) || address_taken.contains(name) {
                continue;
            }
            let Some(inc) = incoming.get(name.as_str()) else {
                continue;
            };
            let mut per: BTreeMap<u32, Rng> = BTreeMap::new();
            for (&j, r) in inc {
                if let Some((lo, hi)) = r
                    && lo <= hi
                {
                    per.insert(j, (*lo, *hi));
                }
            }
            if !per.is_empty() {
                args.insert(name.clone(), per);
            }
        }
    }

    // ---- self-recursive pass-through repair ---------------------------
    // The generic top-down meet above treats a recursive call's
    // argument opaquely (param-free eval → None) and so loses e3's
    // shape. Repair the exact provable case: for a function whose ONLY
    // callers are itself and non-recursive sites, an argument position
    // fed at every self-site by the parameter ITSELF (identity
    // pass-through) takes the meet of the non-self sites alone.
    //
    // wolf-lang#1415: the sites into each function, listed once in the
    // order the nested walk over every caller's calls met them (callers in
    // arena order), so each meet reads only its own function's sites.
    let sites_into = sites_by_callee(m.funcs.values().map(|g| g.name.as_str()), &locals);
    {
        let mut self_ok: BTreeMap<String, BTreeMap<u32, Rng>> = BTreeMap::new();
        // Non-self incoming meets.
        let mut outer: BTreeMap<String, BTreeMap<u32, Option<Rng>>> = BTreeMap::new();
        let mut self_pass: BTreeMap<String, BTreeMap<u32, bool>> = BTreeMap::new();
        for name in &order {
            let Some(fid) = index.get(name) else { continue };
            let f = &m.funcs[fid];
            let entry_params: Vec<Value> = f.entry().map(|e| f.block_params(e)).unwrap_or_default();
            for &(caller, cs) in sites_into.get(name.as_str()).map_or(&[][..], Vec::as_slice) {
                work.site_visits += 1;
                for (j, af) in cs.args.iter().enumerate() {
                    let j = j as u32;
                    if caller == name.as_str() {
                        // Self site: identity pass-through?
                        let is_id = matches!(af, ArgFlow::Int(_)) && {
                            // Re-derive: the flow was evaluated;
                            // identity means the argument VALUE is
                            // the entry parameter at position j.
                            // The Local scan does not keep values,
                            // so re-scan this site.
                            self_site_passes_param(m, f, &entry_params, j)
                        };
                        let e = self_pass
                            .entry(name.clone())
                            .or_default()
                            .entry(j)
                            .or_insert(true);
                        *e = *e && is_id;
                    } else {
                        let r = match af {
                            ArgFlow::Int(r) => *r,
                            _ => None,
                        };
                        let slot = outer
                            .entry(name.clone())
                            .or_default()
                            .entry(j)
                            .or_insert(Some((i128::MAX, i128::MIN)));
                        *slot = match (*slot, r) {
                            (None, _) | (_, None) => None,
                            (Some((lo, hi)), Some((l2, h2))) => {
                                if lo > hi {
                                    Some((l2, h2))
                                } else {
                                    Some((lo.min(l2), hi.max(h2)))
                                }
                            }
                        };
                    }
                }
            }
            let (Some(outer_j), Some(self_j)) = (outer.get(name), self_pass.get(name)) else {
                continue;
            };
            for (&j, &ok) in self_j {
                if !ok {
                    continue;
                }
                if exported.contains(name) || address_taken.contains(name) {
                    continue;
                }
                if let Some(Some((lo, hi))) = outer_j.get(&j)
                    && lo <= hi
                {
                    self_ok
                        .entry(name.clone())
                        .or_default()
                        .insert(j, (*lo, *hi));
                }
            }
        }
        for (name, per) in self_ok {
            let e = args.entry(name).or_default();
            for (j, r) in per {
                e.insert(j, r);
            }
        }
    }

    // ---- pass 5: grants (container ranges for param roots) -------------
    // The sites into each function by caller name, the order this meet
    // walked every site in (wolf-lang#1415).
    let sites_into_by_name = sites_by_callee(order.iter().map(String::as_str), &locals);
    let mut grants: BTreeMap<String, BTreeMap<u32, Rng>> = BTreeMap::new();
    for name in &order {
        if exported.contains(name) || address_taken.contains(name) {
            continue;
        }
        if locals[name].dirty {
            continue;
        }
        let param_roots: Vec<u32> = locals[name].param_roots.keys().copied().collect();
        if param_roots.is_empty() {
            continue;
        }
        // Meet per param over every call site in the program.
        let mut per: BTreeMap<u32, Option<Rng>> = param_roots
            .iter()
            .map(|&p| (p, Some((i128::MAX, i128::MIN))))
            .collect();
        let mut any_site = false;
        for &(caller, cs) in sites_into_by_name
            .get(name.as_str())
            .map_or(&[][..], Vec::as_slice)
        {
            work.site_visits += 1;
            any_site = true;
            // Frame check at this site: every param the callee
            // WRITES must be a distinct local root from every
            // param we grant on.
            for (&p, slot) in per.iter_mut() {
                let granted = grant_at_site(&locals[caller], cs, p, &locals[name]);
                *slot = match (*slot, granted) {
                    (None, _) | (_, None) => None,
                    (Some((lo, hi)), Some((l2, h2))) => {
                        if lo > hi {
                            Some((l2, h2))
                        } else {
                            Some((lo.min(l2), hi.max(h2)))
                        }
                    }
                };
            }
        }
        if !any_site {
            continue;
        }
        let mut out: BTreeMap<u32, Rng> = BTreeMap::new();
        for (p, r) in per {
            if let Some((lo, hi)) = r
                && lo <= hi
            {
                out.insert(p, (lo, hi));
            }
        }
        if !out.is_empty() {
            grants.insert(name.clone(), out);
        }
    }

    // ---- results -------------------------------------------------------
    let mut ipr = Ipr::default();
    for name in &order {
        ipr.rets
            .insert(name.clone(), rets.get(name).copied().flatten());
        if let Some(a) = args.get(name) {
            ipr.args.insert(name.clone(), a.clone());
        }
        if let Some(g) = grants.get(name) {
            ipr.grants.insert(name.clone(), g.clone());
        }
        let lf = &locals[name];
        let mut stores: BTreeMap<u32, Rng> = BTreeMap::new();
        let mut elems: BTreeMap<u32, Rng> = BTreeMap::new();
        for (root, meet) in &lf.meets {
            if let (Root::Local(k), Meet::Range(r)) = (root, meet) {
                stores.insert(*k, *r);
                if !lf.dirty {
                    elems.insert(*k, *r);
                }
            }
        }
        if !stores.is_empty() {
            ipr.stores.insert(name.clone(), stores);
        }
        if !elems.is_empty() {
            ipr.local_elems.insert(name.clone(), elems);
        }
    }
    ipr
}

/// One round of pass 2: every module call passing container root R at
/// param j joins the callee's `writes[j]` as the round began into R's
/// meet (and, for a parameter root, into this function's own
/// `writes`). Answers whether any `writes` entry moved. With `widen`
/// an entry that would move goes straight to Poison, so the rounds
/// that follow are bounded by the number of entries (each widens at
/// most once; D4: a count, never a clock).
fn close_writes(locals: &mut BTreeMap<String, Local>, order: &[String], widen: bool) -> bool {
    let snapshot: HashMap<String, BTreeMap<u32, Meet>> = locals
        .iter()
        .filter(|(_, l)| !l.writes.is_empty())
        .map(|(k, l)| (k.clone(), l.writes.clone()))
        .collect();
    let dirty_set: std::collections::HashSet<String> = locals
        .iter()
        .filter(|(_, l)| l.dirty)
        .map(|(k, _)| k.clone())
        .collect();
    if snapshot.is_empty() && dirty_set.is_empty() {
        return false;
    }
    let mut moved = false;
    for name in order {
        let lf = locals.get_mut(name).expect("scanned");
        if lf.calls.is_empty() {
            continue;
        }
        let calls = std::mem::take(&mut lf.calls);
        for cs in &calls {
            let callee_writes = snapshot.get(&cs.callee);
            let callee_dirty = dirty_set.contains(&cs.callee);
            if callee_writes.is_none() && !callee_dirty {
                continue;
            }
            for (j, af) in cs.args.iter().enumerate() {
                let ArgFlow::Container(r) = af else { continue };
                let effect = if callee_dirty {
                    Meet::Poison
                } else {
                    callee_writes
                        .and_then(|w| w.get(&(j as u32)).copied())
                        .unwrap_or(Meet::Empty)
                };
                let add = match effect {
                    Meet::Empty => continue,
                    Meet::Range(rr) => Some(rr),
                    Meet::Poison => None,
                };
                let e = lf.meets.entry(*r).or_insert(Meet::Empty);
                *e = e.join(add);
                if let Root::Param(p) = r {
                    let w = lf.writes.entry(*p).or_insert(Meet::Empty);
                    let next = w.join(add);
                    if next != *w {
                        moved = true;
                        *w = if widen { Meet::Poison } else { next };
                    }
                }
            }
        }
        lf.calls = calls;
    }
    moved
}

/// Can `cs` (a call in `caller` to a function whose Local is `callee`)
/// grant an element range for the callee's param-root `p`? Sound iff
/// the argument at `p` is a clean LOCAL group of the caller with a
/// known meet, and every param the callee writes is passed a local
/// group with a DIFFERENT root (distinct `list_new` allocations own
/// disjoint buffers).
fn grant_at_site(caller: &Local, cs: &CallSite, p: u32, callee: &Local) -> Option<Rng> {
    let ArgFlow::Container(Root::Local(gk)) = cs.args.get(p as usize)? else {
        return None;
    };
    let meet = caller
        .meets
        .get(&Root::Local(*gk))
        .copied()
        .unwrap_or(Meet::Empty);
    let granted = match meet {
        Meet::Range(r) => r,
        // An empty container's loads never execute — grant the empty
        // range's neutral: nothing to grant, but nothing unsound; use
        // the full-empty sentinel by refusing (no loads will need it).
        Meet::Empty => return None,
        Meet::Poison => return None,
    };
    for (&wp, wmeet) in &callee.writes {
        if matches!(wmeet, Meet::Empty) {
            continue;
        }
        // The callee writes param wp's container: the argument there
        // must be a local root distinct from ours.
        match cs.args.get(wp as usize) {
            Some(ArgFlow::Container(Root::Local(ok))) if ok != gk => {}
            _ => return None,
        }
    }
    Some(granted)
}

/// Does every self-recursive call site of `f` pass parameter `j`'s own
/// value at position `j`?
fn self_site_passes_param(m: &Module, f: &Function, entry_params: &[Value], j: u32) -> bool {
    let Some(&pj) = entry_params.get(j as usize) else {
        return false;
    };
    let mut all = true;
    let mut any = false;
    for &b in &f.layout {
        for &ii in &f.blocks[b].insts {
            let inst = &f.insts[ii];
            if inst.op != Opcode::Call {
                continue;
            }
            let Aux::Callee(ef) = inst.aux else { continue };
            if f.ext_funcs[ef].name != f.name {
                continue;
            }
            any = true;
            let args = f.vpool.get(inst.args);
            all &= args.get(j as usize).copied() == Some(pj);
        }
    }
    let _ = m;
    any && all
}

/// The int bounds of the function's (first) return value type, read
/// off any `ret` site.
fn ret_type_bounds(m: &Module, f: &Function) -> Option<Rng> {
    for &b in &f.layout {
        for &ii in &f.blocks[b].insts {
            if f.insts[ii].op == Opcode::Ret
                && let Some(rv) = f.vpool.first(f.insts[ii].args)
            {
                return int_bounds(m, f, rv);
            }
        }
    }
    None
}

/// The module's functions by name, built once per analysis, mint or
/// re-verification (wolf-lang#1415): a callee is found without comparing
/// its name against every function. A repeated name keeps its first
/// function, as the linear search it replaces did.
struct FuncIndex(HashMap<String, FuncId>);

impl FuncIndex {
    fn new(m: &Module) -> FuncIndex {
        let mut ids = HashMap::new();
        for (id, f) in m.funcs.iter() {
            ids.entry(f.name.clone()).or_insert(id);
        }
        FuncIndex(ids)
    }

    fn get(&self, name: &str) -> Option<FuncId> {
        self.0.get(name).copied()
    }
}

/// Every call site, grouped by callee: for each callee, its sites as
/// `(caller, site)` in the order a walk over `callers`, then each
/// caller's calls, meets them.
fn sites_by_callee<'a>(
    callers: impl Iterator<Item = &'a str>,
    locals: &'a BTreeMap<String, Local>,
) -> HashMap<&'a str, Vec<(&'a str, &'a CallSite)>> {
    let mut out: HashMap<&str, Vec<(&str, &CallSite)>> = HashMap::new();
    for caller in callers {
        for cs in &locals[caller].calls {
            out.entry(cs.callee.as_str())
                .or_default()
                .push((caller, cs));
        }
    }
    out
}

/// Mint the facts `ipr` proves, tagged with `digest_prefix`. Returns
/// the functions that gained at least one fact (the phase re-runs the
/// pipeline on exactly these). A fact is minted only when strictly
/// narrower than the subject's type bounds and not already implied by
/// an existing fact on the same value.
pub fn mint(m: &mut Module, ipr: &Ipr, digest_prefix: u64) -> (Vec<FuncId>, usize) {
    let index = FuncIndex::new(m);
    let mut touched: BTreeSet<FuncId> = BTreeSet::new();
    let mut total = 0usize;
    let names: Vec<(FuncId, String)> = m.funcs.iter().map(|(id, f)| (id, f.name.clone())).collect();
    for (fid, name) in &names {
        let fid = *fid;
        // 1. call results from callee return ranges.
        let mut plan: Vec<(Value, Rng)> = Vec::new();
        {
            let f = &m.funcs[fid];
            for &b in &f.layout {
                for &ii in &f.blocks[b].insts {
                    if f.insts[ii].op != Opcode::Call {
                        continue;
                    }
                    let Aux::Callee(ef) = f.insts[ii].aux else {
                        continue;
                    };
                    let callee = &f.ext_funcs[ef].name;
                    let Some(Some(r)) = ipr.rets.get(callee) else {
                        continue;
                    };
                    let Some(r0) = f.vpool.first(f.insts[ii].results) else {
                        continue;
                    };
                    if m.types.int_bounds(f.value_ty(r0)).is_some() {
                        plan.push((r0, *r));
                    }
                }
            }
            // 2. entry parameter ranges.
            if let Some(per) = ipr.args.get(name)
                && let Some(e) = f.entry()
            {
                let params = f.blocks[e].params;
                for (&j, &r) in per {
                    if let Some(pv) = f.vpool.get_at(params, j as usize)
                        && m.types.int_bounds(f.value_ty(pv)).is_some()
                    {
                        plan.push((pv, r));
                    }
                }
            }
            // 3. container element loads: only scan when this function
            // actually has local-element or granted-param ranges to mint.
            let local_elems = ipr.local_elems.get(name);
            let grants = ipr.grants.get(name);
            if local_elems.is_some() || grants.is_some() {
                let lf = scan(m, f, &index, &mut IprWork::default());
                for (root, loads) in &lf.loads {
                    let range = match root {
                        Root::Local(k) => local_elems.and_then(|e| e.get(k)).copied(),
                        Root::Param(p) => grants.and_then(|g| g.get(p)).copied(),
                    };
                    let Some(r) = range else { continue };
                    for &lv in loads {
                        plan.push((lv, r));
                    }
                }
            }
        }
        if plan.is_empty() {
            continue;
        }
        // Apply, filtered.
        let f = &mut m.funcs[fid];
        let mut existing: HashMap<Value, Vec<Rng>> = HashMap::new();
        for fd in f.facts.values() {
            if let FactKind::Range(v2, l2, h2) = fd.kind {
                existing.entry(v2).or_default().push((l2, h2));
            }
        }
        for (v, (lo, hi)) in plan {
            let Some((tlo, thi)) = m.types.int_bounds(f.value_ty(v)) else {
                continue;
            };
            let (lo, hi) = (lo.max(tlo), hi.min(thi));
            if lo <= tlo && hi >= thi {
                continue; // not narrower than the type
            }
            let implied = existing
                .get(&v)
                .is_some_and(|rs| rs.iter().any(|&(l2, h2)| l2 >= lo && h2 <= hi));
            if implied {
                continue;
            }
            let kind = FactKind::Range(v, lo, hi);
            f.add_fact(FactData::new(kind, Just::Summary(digest_prefix)));
            existing.entry(v).or_default().push((lo, hi));
            total += 1;
            touched.insert(fid);
        }
    }
    (touched.into_iter().collect(), total)
}

/// The mint-time audit (the whole-program half of verification for
/// [`Just::Summary`] facts): recompute the analysis on the module AS
/// MINTED and demand every summary-justified fact be implied by a
/// fresh proof. Run BEFORE any pass consumes the facts: a fact may
/// feed an optimization that folds away its own proof's source (a
/// callee whose ret-fact lets its call sites const-fold, reshaping
/// the callee's returns), after which the fact persists as a verified
/// ENTITY — the same custody model as a c04 theorem fact, whose proof
/// WIR never re-derives either. The per-function verifier keeps the
/// shape checks forever; THIS check owns the proof, at the one moment
/// the proof and the module agree. (Found the hard way: running it
/// post-re-opt ICEd on `resolve/same_name` when a ret-fact's own
/// consumption erased its re-derivability.)
pub fn reverify(m: &Module) -> Result<(), (String, String)> {
    let ipr = analyze(m);
    let index = FuncIndex::new(m);
    // Rebuild the full mint plan value-set per function.
    for (_, f) in m.funcs.iter() {
        let mut proven: HashMap<Value, Rng> = HashMap::new();
        for &b in &f.layout {
            for &ii in &f.blocks[b].insts {
                if f.insts[ii].op != Opcode::Call {
                    continue;
                }
                let Aux::Callee(ef) = f.insts[ii].aux else {
                    continue;
                };
                if let Some(Some(r)) = ipr.rets.get(&f.ext_funcs[ef].name)
                    && let Some(&r0) = f.vpool.get(f.insts[ii].results).to_vec().first()
                {
                    proven.insert(r0, *r);
                }
            }
        }
        if let Some(per) = ipr.args.get(&f.name)
            && let Some(e) = f.entry()
        {
            let params = f.block_params(e);
            for (&j, &r) in per {
                if let Some(&pv) = params.get(j as usize) {
                    proven.insert(pv, r);
                }
            }
        }
        let local_elems = ipr.local_elems.get(&f.name);
        let grants = ipr.grants.get(&f.name);
        if local_elems.is_some() || grants.is_some() {
            let lf = scan(m, f, &index, &mut IprWork::default());
            for (root, loads) in &lf.loads {
                let range = match root {
                    Root::Local(k) => local_elems.and_then(|e| e.get(k)).copied(),
                    Root::Param(p) => grants.and_then(|g| g.get(p)).copied(),
                };
                if let Some(r) = range {
                    for &lv in loads {
                        proven.insert(lv, r);
                    }
                }
            }
        }
        let mut memo = HashMap::new();
        for fd in f.facts.values() {
            let Just::Summary(_) = fd.just else { continue };
            let FactKind::Range(v, lo, hi) = fd.kind else {
                return Err((
                    f.name.clone(),
                    "summary justification on a non-range fact".to_string(),
                ));
            };
            if let Some(&(plo, phi)) = proven.get(&v)
                && plo >= lo
                && phi <= hi
            {
                continue;
            }
            // A pass may FOLD the subject after minting — a call
            // result becomes the constant its ret-fact enabled, a
            // load forwards — and the def-shape lookup above then
            // misses. The fact is still checkable: the local
            // evaluator's range for the subject must imply it.
            if let Some((elo, ehi)) = eval(m, f, &ipr.rets, &mut memo, v, 8)
                && elo >= lo
                && ehi <= hi
            {
                continue;
            }
            return Err((
                f.name.clone(),
                format!("summary range fact on {v:?} has no current proof"),
            ));
        }
    }
    Ok(())
}
