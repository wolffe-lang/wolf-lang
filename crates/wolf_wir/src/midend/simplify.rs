//! Simplify (`c055bf8` target 4, amendment 4): constant folding, the ONE
//! declarative identity table, dominator-scoped GVN, branch folding,
//! trivial block-parameter removal, and trap-free DCE — applied
//! EAGERLY (the aegraph evidence: eager application loses ~0.1%
//! against full e-graph extraction, X11 owns revisiting that), to a
//! FIXED iteration budget (D4: reproducible builds).
//!
//! The rule table is [`crate::peephole_rules::RULES`] — the same rows
//! the construction-time peephole applies. This pass exists because
//! inlining and constant propagation expose redexes construction
//! never saw; the discipline is that a rewrite is a ROW, and both
//! consumers interpret the same table.
//!
//! X3 throughout: checked ops fold to their trap kind on provable
//! overflow (the trap IS the outcome); identity rows are trap-free by
//! table construction; GVN dedup of checked ops preserves the
//! surviving check; DCE never removes a live check (`is_removable`
//! excludes the checked family — the range pass must prove a check
//! away before it can die).

use std::collections::HashMap;

use crate::entity::{EntityRef, SmallList};
use crate::facts::{FactId, Just};
use crate::ir::{Aux, Block, FuncId, Function, Inst, Module, Value, ValueDef};
use crate::ops::{IntCc, Opcode, TrapKind};
use crate::peephole_rules::{self, Rewrite};
use crate::types::{TypeId, TypeInterner};
use crate::verify::{Invalidation, PassCtx, VerifyError};

use super::analysis::{self, is_removable};
use super::{OptStats, Thresholds, run_managed_counted};

pub(crate) fn run(
    m: &mut Module,
    fid: FuncId,
    verify_each: bool,
    th: &Thresholds,
    stats: &mut OptStats,
) -> Result<bool, VerifyError> {
    let iters = th.simplify_iters;
    let (changed, custody) =
        run_managed_counted(m, fid, "simplify", verify_each, |f, view, ctx| {
            let mut fact_idx = FactIndex::new(f, stats);
            let mut changed = false;
            for _ in 0..iters {
                let (gvn_changed, branch_folded, cfg) =
                    gvn_fold_round(f, view.types, ctx, &mut fact_idx, stats);
                let mut round = gvn_changed;
                round |= trivial_params(
                    f,
                    (!branch_folded).then_some(&cfg),
                    ctx,
                    &mut fact_idx,
                    stats,
                );
                round |= dce(f, ctx, &mut fact_idx, stats);
                changed |= round;
                if !round {
                    break;
                }
            }
            changed
        })?;
    stats.custody_scans += custody;
    Ok(changed)
}

/// Subject-indexed fact lookup and guard-value membership built once per
/// `simplify::run` invocation.
struct FactIndex {
    by_subject: HashMap<Value, Vec<FactId>>,
    guards: Vec<bool>,
}

impl FactIndex {
    fn new(f: &Function, stats: &mut OptStats) -> Self {
        if f.facts.is_empty() {
            return Self {
                by_subject: HashMap::new(),
                guards: Vec::new(),
            };
        }
        stats.fact_retire_scans += f.facts.len();
        let mut by_subject: HashMap<Value, Vec<FactId>> = HashMap::new();
        let mut guards = vec![false; f.values.len()];
        for (id, fd) in f.facts.iter() {
            by_subject.entry(fd.kind.subject()).or_default().push(id);
            if let Just::Guard(g) = fd.just
                && g.index() < guards.len()
            {
                guards[g.index()] = true;
            }
        }
        Self { by_subject, guards }
    }

    #[inline]
    fn is_guard(&self, v: Value) -> bool {
        !self.guards.is_empty() && self.guards.get(v.index()).copied().unwrap_or(false)
    }

    /// Retire all facts whose subject is `v` (`ValueDeleted`).
    /// The definition of `v` goes away, and a replacement value carries its
    /// own facts. Only facts whose SUBJECT is `v` are claimed. A fact that
    /// names `v` in another role (a `noalias`'s second pointer, a scaled
    /// deref's count, a cited op) still has a live subject: compaction
    /// drops it for its dead operand, and claiming it here would be false
    /// (wolf-lang#1188).
    #[inline]
    fn retire(&mut self, v: Value, ctx: &mut PassCtx, stats: &mut OptStats) {
        if self.by_subject.is_empty() {
            return;
        }
        if let Some(ids) = self.by_subject.remove(&v) {
            stats.fact_retire_scans += ids.len();
            for id in ids {
                ctx.invalidate(id, Invalidation::ValueDeleted);
            }
        }
    }
}

/// GVN key: opcode + resolved operands + payload + result types (the
/// types disambiguate `iconst.i32 0` from `iconst.i64 0` and the
/// conversion family). Stack-backed for up to 4 operands/results.
#[derive(PartialEq, Eq, Hash)]
struct Key {
    op: Opcode,
    args: SmallList<Value>,
    aux: AuxKey,
    result_tys: SmallList<TypeId>,
}

/// `Aux` with edge payloads excluded (terminators are never GVN'd).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum AuxKey {
    None,
    Int(i64),
    FloatBits(u64),
    Bool(bool),
    IntCc(IntCc),
    FloatCc(crate::ops::FloatCc),
    Scale(u64),
    Data(u32),
    Callee(u32),
}

fn aux_key(f: &Function, aux: Aux, callee_ids: &mut HashMap<String, u32>) -> Option<AuxKey> {
    Some(match aux {
        Aux::None => AuxKey::None,
        Aux::Int(n) => AuxKey::Int(n),
        Aux::FloatBits(b) => AuxKey::FloatBits(b),
        Aux::Bool(b) => AuxKey::Bool(b),
        Aux::IntCc(cc) => AuxKey::IntCc(cc),
        Aux::FloatCc(cc) => AuxKey::FloatCc(cc),
        Aux::Scale(s) => AuxKey::Scale(s),
        Aux::Data(d) => AuxKey::Data(d),
        // `func.addr` payload: keyed by callee NAME (ExtFunc ids are
        // function-local but names are the identity).
        Aux::Callee(ef) => {
            let name = f.ext_funcs[ef].name.as_str();
            let id = if let Some(&id) = callee_ids.get(name) {
                id
            } else {
                let next = callee_ids.len() as u32;
                callee_ids.insert(name.to_string(), next);
                next
            };
            AuxKey::Callee(id)
        }
        // A `call.ind` is a call — no value key, never merged.
        Aux::Sig(..) | Aux::Jump(..) | Aux::Br(..) | Aux::Trap(..) => return None,
    })
}

/// What a fold decided.
enum Fold {
    None,
    Int(i64),
    Bool(bool),
    /// Two integer results, in order.
    Pair(i64, i64),
    /// Replace the result with an existing value.
    Value(Value),
    /// X3: the op provably traps — the block ends here, with the kind.
    Trap(TrapKind),
}

/// One eager rewrite round over the dominator-tree preorder.
/// Returns `(changed, branch_folded, cfg)`.
fn gvn_fold_round(
    f: &mut Function,
    types: &TypeInterner,
    ctx: &mut PassCtx,
    fact_idx: &mut FactIndex,
    stats: &mut OptStats,
) -> (bool, bool, analysis::Cfg) {
    let cfg = analysis::cfg(f);
    let doms = analysis::dominators(&cfg);
    // Dominator-tree preorder: RPO itself is a valid preorder for
    // dominance-scoped tables (every dominator precedes its dominated
    // blocks in RPO).
    let mut table: HashMap<Key, (Block, SmallList<Value>)> = HashMap::new();
    let mut callee_ids: HashMap<String, u32> = HashMap::new();
    let mut repl = vec![u32::MAX; f.values.len()];
    let mut has_repl = false;
    let mut changed = false;
    let mut branch_folded = false;

    for bi in 0..cfg.rpo.len() {
        let b = cfg.rpo[bi];
        let insts = std::mem::take(&mut f.blocks[b].insts);
        let mut kept: Vec<Inst> = Vec::with_capacity(insts.len());
        let mut trap: Option<TrapKind> = None;
        for inst in insts {
            // Resolve operands through the replacement map, in place.
            if has_repl {
                let args_list = f.insts[inst].args;
                for i in 0..args_list.len() {
                    let v = f.vpool.at(args_list, i);
                    let r = analysis::resolve_dense(&repl, v);
                    if r != v {
                        f.vpool.set(args_list, i, r);
                        changed = true;
                    }
                }
                match f.insts[inst].aux {
                    Aux::Jump(bc) => resolve_edge_dense(f, bc, &repl, &mut changed),
                    Aux::Br(t, e) => {
                        resolve_edge_dense(f, t, &repl, &mut changed);
                        resolve_edge_dense(f, e, &repl, &mut changed);
                    }
                    _ => {}
                }
            }
            let op = f.insts[inst].op;
            if op.is_terminator() {
                if fold_branch(f, inst) {
                    stats.branch_folds += 1;
                    changed = true;
                    branch_folded = true;
                }
                kept.push(inst);
                continue;
            }
            // (1) Constant folding — X3 rules identical to the
            // construction-time gauntlet.
            match fold_inst(f, types, inst) {
                Fold::Int(n) => {
                    morph_int_const(f, inst, n);
                    stats.folds += 1;
                    changed = true;
                    kept.push(inst);
                    continue;
                }
                Fold::Bool(v) => {
                    morph_const(f, inst, Aux::Bool(v), Opcode::Bconst);
                    stats.folds += 1;
                    changed = true;
                    kept.push(inst);
                    continue;
                }
                Fold::Pair(first, second) => {
                    // Two results cannot become one `iconst` in place: two
                    // new ones stand where the instruction stood.
                    let old = f.vpool.get(f.insts[inst].results);
                    for (old, n) in old.into_iter().zip([first, second]) {
                        let ty = f.value_ty(old);
                        let (ni, new) = f.append_inst(b, Opcode::Iconst, &[], &[ty], Aux::Int(n));
                        kept.push(ni);
                        repl[old.index()] = new[0].as_u32();
                        fact_idx.retire(old, ctx, stats);
                    }
                    // `append_inst` also listed them in the block, whose list
                    // is `kept` once this round is done.
                    f.blocks[b].insts.clear();
                    has_repl = true;
                    stats.folds += 1;
                    changed = true;
                    continue; // inst dropped
                }
                Fold::Value(v) => {
                    let res0 = f.vpool.at(f.insts[inst].results, 0);
                    repl[res0.index()] = v.as_u32();
                    has_repl = true;
                    fact_idx.retire(res0, ctx, stats);
                    stats.folds += 1;
                    changed = true;
                    continue; // inst dropped
                }
                Fold::Trap(kind) => {
                    trap = Some(kind);
                    stats.folds += 1;
                    changed = true;
                    branch_folded = true;
                    break; // the block ends here
                }
                Fold::None => {}
            }
            // (2) The declarative identity table (one table, eager).
            let args_list = f.insts[inst].args;
            if args_list.len() == 2 {
                let a0 = f.vpool.at(args_list, 0);
                let a1 = f.vpool.at(args_list, 1);
                let same = a0 == a1;
                let lc = analysis::const_int(f, a0);
                let rc = analysis::const_int(f, a1);
                if let Some(rw) = peephole_rules::match_rules(op, same, lc, rc) {
                    let res0 = f.vpool.at(f.insts[inst].results, 0);
                    match rw {
                        Rewrite::Lhs => {
                            repl[res0.index()] = a0.as_u32();
                            has_repl = true;
                            fact_idx.retire(res0, ctx, stats);
                            stats.rule_hits += 1;
                            changed = true;
                            continue;
                        }
                        Rewrite::Rhs => {
                            repl[res0.index()] = a1.as_u32();
                            has_repl = true;
                            fact_idx.retire(res0, ctx, stats);
                            stats.rule_hits += 1;
                            changed = true;
                            continue;
                        }
                        Rewrite::ConstInt(n) => {
                            morph_int_const(f, inst, n);
                            stats.rule_hits += 1;
                            changed = true;
                            kept.push(inst);
                            continue;
                        }
                        Rewrite::ConstBool(v) => {
                            morph_const(f, inst, Aux::Bool(v), Opcode::Bconst);
                            stats.rule_hits += 1;
                            changed = true;
                            kept.push(inst);
                            continue;
                        }
                    }
                }
                // The same-operand `icmp` family rides beside the table.
                if op == Opcode::Icmp
                    && same
                    && let Aux::IntCc(cc) = f.insts[inst].aux
                {
                    morph_const(
                        f,
                        inst,
                        Aux::Bool(peephole_rules::icmp_same(cc)),
                        Opcode::Bconst,
                    );
                    stats.rule_hits += 1;
                    changed = true;
                    kept.push(inst);
                    continue;
                }
            }
            // (3) Dominator-scoped value numbering over pure ops.
            let op = f.insts[inst].op; // may have been morphed above
            if analysis::is_gvn_pure(op)
                && let Some(ak) = aux_key(f, f.insts[inst].aux, &mut callee_ids)
            {
                let res_list = f.insts[inst].results;
                let res0 = f.vpool.at(res_list, 0);
                // A guard a fact cites feeds exactly one branch, and the verifier
                // holds it to that. Two equal guards in one chain would merge into
                // a value feeding two, so a cited guard is never numbered: neither
                // replaced nor offered as a replacement (wolf-lang#1188).
                if fact_idx.is_guard(res0) {
                    kept.push(inst);
                    continue;
                }
                let result_tys: SmallList<TypeId> = if res_list.len() <= 4 {
                    let mut buf = [TypeId::new(0); 4];
                    for (i, v) in f.vpool.iter(res_list).enumerate() {
                        buf[i] = f.value_ty(v);
                    }
                    SmallList::Inline(buf, res_list.len())
                } else {
                    SmallList::Heap(f.vpool.iter(res_list).map(|v| f.value_ty(v)).collect())
                };
                let key = Key {
                    op,
                    args: f.vpool.small(f.insts[inst].args),
                    aux: ak,
                    result_tys,
                };
                if let Some(&(pb, ref prev)) = table.get(&key) {
                    // A hit only counts when the previous definition
                    // dominates this use site (RPO order guarantees
                    // dominators come first, not that every earlier
                    // block dominates).
                    if doms.dominates(pb, b) {
                        for (old, &new) in f.vpool.iter(res_list).zip(prev.iter()) {
                            repl[old.index()] = new.as_u32();
                            fact_idx.retire(old, ctx, stats);
                        }
                        has_repl = true;
                        stats.gvn_hits += 1;
                        changed = true;
                        continue;
                    }
                }
                table.insert(key, (b, f.vpool.small(res_list)));
            }
            kept.push(inst);
        }
        f.blocks[b].insts = kept;
        if let Some(kind) = trap {
            f.append_inst(b, Opcode::Trap, &[], &[], Aux::Trap(kind));
        }
    }
    if has_repl {
        analysis::replace_uses_dense(f, &mut repl);
    }
    (changed, branch_folded, cfg)
}

fn resolve_edge_dense(
    f: &mut Function,
    bc: crate::ir::BlockCall,
    repl: &[u32],
    changed: &mut bool,
) {
    for i in 0..bc.args.len() {
        let v = f.vpool.at(bc.args, i);
        let r = analysis::resolve_dense(repl, v);
        if r != v {
            f.vpool.set(bc.args, i, r);
            *changed = true;
        }
    }
}

/// Rewrite an instruction into a constant in place (same result value,
/// same type — folding never changes types).
fn morph_const(f: &mut Function, inst: Inst, aux: Aux, op: Opcode) {
    let empty = f.vpool.intern(&[]);
    let data = &mut f.insts[inst];
    data.op = op;
    data.args = empty;
    data.aux = aux;
}

/// Rewrite an instruction into an INTEGER constant — unless its result
/// is bool-typed, where the constant must be `bconst` (wolf-lang#194: the
/// bitwise identity table is type-blind, and `bxor x, x` over bools —
/// a product arm's folded `!cond` — must not mint an `iconst.bool`,
/// which the verifier rejects).
fn morph_int_const(f: &mut Function, inst: Inst, n: i64) {
    let res0 = f.vpool.at(f.insts[inst].results, 0);
    if f.value_ty(res0) == crate::types::BOOL {
        morph_const(f, inst, Aux::Bool(n != 0), Opcode::Bconst);
    } else {
        morph_const(f, inst, Aux::Int(n), Opcode::Iconst);
    }
}

/// `br` on a constant → `jmp` down the taken edge; `br` with two
/// identical edges → `jmp`.
fn fold_branch(f: &mut Function, inst: Inst) -> bool {
    let Aux::Br(t, e) = f.insts[inst].aux else {
        return false;
    };
    let cond = f.vpool.at(f.insts[inst].args, 0);
    let taken = match analysis::const_bool(f, cond) {
        Some(true) => t,
        Some(false) => e,
        None => {
            if t == e {
                t
            } else {
                return false;
            }
        }
    };
    let empty = f.vpool.intern(&[]);
    let data = &mut f.insts[inst];
    data.op = Opcode::Jmp;
    data.args = empty;
    data.aux = Aux::Jump(taken);
    true
}

fn wrap_to(v: i128, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1i128 << bits;
    let mut r = v.rem_euclid(m);
    if r >= m / 2 {
        r -= m;
    }
    r as i64
}

/// Constant folding — the same X3 semantics as the construction-time
/// gauntlet in [`crate::build`]: checked ops fold to their trap kind
/// on provable overflow; float identities are never speculated.
fn fold_inst(f: &Function, types: &TypeInterner, inst: Inst) -> Fold {
    let data = &f.insts[inst];
    let args = data.args;
    let results = data.results;
    let arg = |i: usize| f.vpool.at(args, i);
    let res0 = || f.vpool.at(results, 0);
    let cst = |v: Value| analysis::const_int(f, v);
    let ints = || -> Option<(i64, i64)> { Some((cst(arg(0))?, cst(arg(1))?)) };
    let bits_of = |v: Value| types.int_bits(f.value_ty(v));
    let bounds_of = |v: Value| types.int_bounds(f.value_ty(v));
    match data.op {
        Opcode::IaddChk | Opcode::IsubChk | Opcode::ImulChk => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let r = match data.op {
                Opcode::IaddChk => (a as i128) + (b as i128),
                Opcode::IsubChk => (a as i128) - (b as i128),
                _ => (a as i128) * (b as i128),
            };
            let (lo, hi) = bounds_of(res0()).expect("int op");
            if r < lo || r > hi {
                Fold::Trap(TrapKind::Overflow)
            } else {
                Fold::Int(r as i64)
            }
        }
        Opcode::IdivChk | Opcode::IremChk => {
            if cst(arg(1)) == Some(0) {
                return Fold::Trap(TrapKind::DivZero);
            }
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let (lo, _) = bounds_of(res0()).expect("int op");
            if (a as i128) == lo && b == -1 {
                return Fold::Trap(TrapKind::Overflow);
            }
            Fold::Int(if data.op == Opcode::IdivChk {
                a / b
            } else {
                a % b
            })
        }
        Opcode::UaddChk | Opcode::UsubChk | Opcode::UmulChk | Opcode::UdivChk | Opcode::UremChk => {
            if matches!(data.op, Opcode::UdivChk | Opcode::UremChk) && cst(arg(1)) == Some(0) {
                return Fold::Trap(TrapKind::DivZero);
            }
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let bits = bits_of(res0()).expect("int op");
            let mask: u128 = if bits >= 64 {
                u64::MAX as u128
            } else {
                (1u128 << bits) - 1
            };
            let (ua, ub) = ((a as u64 as u128) & mask, (b as u64 as u128) & mask);
            let r: u128 = match data.op {
                Opcode::UaddChk => ua + ub,
                Opcode::UsubChk => {
                    if ua < ub {
                        return Fold::Trap(TrapKind::Overflow);
                    }
                    ua - ub
                }
                Opcode::UmulChk => ua * ub,
                _ => {
                    if ub == 0 {
                        return Fold::Trap(TrapKind::DivZero);
                    }
                    if data.op == Opcode::UdivChk {
                        ua / ub
                    } else {
                        ua % ub
                    }
                }
            };
            if r > mask {
                Fold::Trap(TrapKind::Overflow)
            } else {
                Fold::Int(wrap_to(r as i128, bits))
            }
        }
        Opcode::IaddWrap | Opcode::IsubWrap | Opcode::ImulWrap => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let bits = bits_of(res0()).expect("int op");
            let r = match data.op {
                Opcode::IaddWrap => (a as i128).wrapping_add(b as i128),
                Opcode::IsubWrap => (a as i128).wrapping_sub(b as i128),
                _ => (a as i128).wrapping_mul(b as i128),
            };
            Fold::Int(wrap_to(r, bits))
        }
        Opcode::UmulWide => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let product = u128::from(a as u64) * u128::from(b as u64);
            Fold::Pair(product as i64, (product >> 64) as i64)
        }
        Opcode::IaddSat | Opcode::IsubSat | Opcode::ImulSat => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let (lo, hi) = bounds_of(res0()).expect("int op");
            let r = match data.op {
                Opcode::IaddSat => (a as i128) + (b as i128),
                Opcode::IsubSat => (a as i128) - (b as i128),
                _ => (a as i128) * (b as i128),
            };
            Fold::Int(r.clamp(lo, hi) as i64)
        }
        Opcode::Band | Opcode::Bor | Opcode::Bxor => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            Fold::Int(match data.op {
                Opcode::Band => a & b,
                Opcode::Bor => a | b,
                _ => a ^ b,
            })
        }
        Opcode::Shl | Opcode::Lshr | Opcode::Ashr => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let bits = bits_of(res0()).expect("int op");
            let sh = (b as u32) & (bits - 1);
            Fold::Int(match data.op {
                Opcode::Shl => wrap_to((a as i128) << sh, bits),
                Opcode::Ashr => a >> sh,
                _ => {
                    let mask = if bits >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                    wrap_to(i128::from(((a as u64) & mask) >> sh), bits)
                }
            })
        }
        Opcode::Icmp => {
            let Some((a, b)) = ints() else {
                return Fold::None;
            };
            let Aux::IntCc(cc) = data.aux else {
                return Fold::None;
            };
            let (ua, ub) = (a as u64, b as u64);
            Fold::Bool(match cc {
                IntCc::Eq => a == b,
                IntCc::Ne => a != b,
                IntCc::Slt => a < b,
                IntCc::Sle => a <= b,
                IntCc::Sgt => a > b,
                IntCc::Sge => a >= b,
                IntCc::Ult => ua < ub,
                IntCc::Ule => ua <= ub,
                IntCc::Ugt => ua > ub,
                IntCc::Uge => ua >= ub,
            })
        }
        Opcode::Sext => {
            // `iconst` payloads are sign-extended already.
            match cst(arg(0)) {
                Some(n) => Fold::Int(n),
                None => Fold::None,
            }
        }
        Opcode::Zext => {
            let a0 = arg(0);
            let Some(n) = cst(a0) else { return Fold::None };
            let sbits = bits_of(a0).expect("int op");
            let mask = if sbits >= 64 {
                u64::MAX
            } else {
                (1u64 << sbits) - 1
            };
            Fold::Int(((n as u64) & mask) as i64)
        }
        Opcode::Itrunc => {
            let Some(n) = cst(arg(0)) else {
                return Fold::None;
            };
            let bits = bits_of(res0()).expect("int op");
            Fold::Int(wrap_to(n as i128, bits))
        }
        Opcode::AggGet => {
            // `agg.get.K` over a visible `agg.make` → the field value.
            let Aux::Int(k) = data.aux else {
                return Fold::None;
            };
            let Some(src) = analysis::def_inst(f, arg(0)) else {
                return Fold::None;
            };
            if f.insts[src].op != Opcode::AggMake {
                return Fold::None;
            }
            match f.vpool.get_at(f.insts[src].args, k as usize) {
                Some(v) => Fold::Value(v),
                None => Fold::None,
            }
        }
        Opcode::UnionView => {
            // `union.view` of a visible `union.make` of the SAME member
            // type → the member value (wolf-lang#870). Another member's view
            // reads the bytes as written and never folds.
            let Some(src) = analysis::def_inst(f, arg(0)) else {
                return Fold::None;
            };
            if f.insts[src].op != Opcode::UnionMake {
                return Fold::None;
            }
            match f.vpool.first(f.insts[src].args) {
                Some(v) if f.value_ty(v) == f.value_ty(res0()) => Fold::Value(v),
                _ => Fold::None,
            }
        }
        Opcode::EuIsErr => {
            let Some(src) = analysis::def_inst(f, arg(0)) else {
                return Fold::None;
            };
            match f.insts[src].op {
                Opcode::EuMakeOk => Fold::Bool(false),
                Opcode::EuMakeErr => Fold::Bool(true),
                _ => Fold::None,
            }
        }
        Opcode::EuOk => {
            let Some(src) = analysis::def_inst(f, arg(0)) else {
                return Fold::None;
            };
            if f.insts[src].op != Opcode::EuMakeOk {
                return Fold::None;
            }
            match f.vpool.first(f.insts[src].args) {
                Some(v) => Fold::Value(v),
                None => Fold::None,
            }
        }
        Opcode::EuErr => {
            let Some(src) = analysis::def_inst(f, arg(0)) else {
                return Fold::None;
            };
            if f.insts[src].op != Opcode::EuMakeErr {
                return Fold::None;
            }
            let mk = f.insts[src].args;
            match data.aux {
                Aux::None => Fold::Value(f.vpool.at(mk, 0)),
                Aux::Int(k) => match f.vpool.get_at(mk, k as usize + 1) {
                    Some(v) => Fold::Value(v),
                    None => Fold::None,
                },
                _ => Fold::None,
            }
        }
        _ => Fold::None,
    }
}

/// Braun-style trivial block-parameter removal: a non-entry parameter
/// whose incoming arguments are all one value (or the parameter
/// itself, on self edges) IS that value.
fn trivial_params(
    f: &mut Function,
    existing_cfg: Option<&analysis::Cfg>,
    ctx: &mut PassCtx,
    fact_idx: &mut FactIndex,
    stats: &mut OptStats,
) -> bool {
    let entry = f.entry();
    let has_non_entry_params = f
        .layout
        .iter()
        .any(|&b| Some(b) != entry && !f.blocks[b].params.is_empty());
    if !has_non_entry_params {
        return false;
    }
    let owned_cfg;
    let cfg = match existing_cfg {
        Some(c) => c,
        None => {
            owned_cfg = analysis::cfg(f);
            &owned_cfg
        }
    };
    #[derive(Clone, Copy)]
    enum Incoming {
        Empty,
        One(Value),
        Many,
    }
    let mut changed = false;
    let mut param_off = vec![0usize; f.blocks.len()];
    let mut states: Vec<(bool, Incoming)> = Vec::new();
    let mut repl = vec![u32::MAX; f.values.len()];
    let mut drop_by_block: HashMap<Block, Vec<usize>> = HashMap::new();
    let mut kept_buf: Vec<Value> = Vec::new();
    loop {
        let mut total_params = 0usize;
        for &b in &cfg.rpo {
            if Some(b) == entry {
                continue;
            }
            let n = f.blocks[b].params.len();
            if n > 0 {
                param_off[b.index()] = total_params;
                total_params += n;
            }
        }
        if total_params == 0 {
            return changed;
        }
        states.clear();
        states.resize(total_params, (false, Incoming::Empty));
        for &b in &cfg.rpo {
            let Some(&term) = f.blocks[b].insts.last() else {
                continue;
            };
            let mut observe = |bc: crate::ir::BlockCall| {
                if !cfg.is_reachable(bc.block) || Some(bc.block) == entry {
                    return;
                }
                let bparams = f.blocks[bc.block].params;
                if bparams.is_empty() {
                    return;
                }
                let base = param_off[bc.block.index()];
                for (i, v) in f.vpool.iter(bc.args).enumerate() {
                    let p = f.vpool.at(bparams, i);
                    let slot = &mut states[base + i];
                    slot.0 = true;
                    if v != p {
                        slot.1 = match slot.1 {
                            Incoming::Empty => Incoming::One(v),
                            Incoming::One(prev) if prev == v => Incoming::One(prev),
                            _ => Incoming::Many,
                        };
                    }
                }
            };
            match f.insts[term].aux {
                Aux::Jump(bc) => observe(bc),
                Aux::Br(t, e) => {
                    observe(t);
                    observe(e);
                }
                _ => {}
            }
        }
        drop_by_block.clear();
        let mut any_trivial = false;
        let mut repl_keys: Vec<Value> = Vec::new();
        for &b in &cfg.rpo {
            if Some(b) == entry {
                continue;
            }
            let bparams = f.blocks[b].params;
            if bparams.is_empty() {
                continue;
            }
            let base = param_off[b.index()];
            for i in 0..bparams.len() {
                let (seen_any, st) = states[base + i];
                if seen_any && let Incoming::One(rep) = st {
                    let p = f.vpool.at(bparams, i);
                    repl[p.index()] = rep.as_u32();
                    repl_keys.push(p);
                    drop_by_block.entry(b).or_default().push(i);
                    any_trivial = true;
                }
            }
        }
        if !any_trivial {
            return changed;
        }
        // Remove the parameters and shrink every incoming edge.
        for (&b, idxs) in &drop_by_block {
            let bparams = f.blocks[b].params;
            kept_buf.clear();
            let mut drop_cursor = 0usize;
            for i in 0..bparams.len() {
                let p = f.vpool.at(bparams, i);
                if drop_cursor < idxs.len() && idxs[drop_cursor] == i {
                    drop_cursor += 1;
                    stats.trivial_params += 1;
                    fact_idx.retire(p, ctx, stats);
                } else {
                    kept_buf.push(p);
                }
            }
            f.blocks[b].params = f.vpool.intern(&kept_buf);
        }
        // Rebuild every edge into the shrunken blocks.
        for bi in 0..f.layout.len() {
            let b = f.layout[bi];
            let Some(&term) = f.blocks[b].insts.last() else {
                continue;
            };
            let rebuild = |f: &mut Function,
                           bc: crate::ir::BlockCall,
                           buf: &mut Vec<Value>|
             -> crate::ir::BlockCall {
                match drop_by_block.get(&bc.block) {
                    None => bc,
                    Some(idxs) => {
                        buf.clear();
                        let mut drop_cursor = 0usize;
                        for i in 0..bc.args.len() {
                            if drop_cursor < idxs.len() && idxs[drop_cursor] == i {
                                drop_cursor += 1;
                            } else {
                                buf.push(f.vpool.at(bc.args, i));
                            }
                        }
                        f.block_call(bc.block, buf)
                    }
                }
            };
            match f.insts[term].aux {
                Aux::Jump(bc) => {
                    let nbc = rebuild(f, bc, &mut kept_buf);
                    f.insts[term].aux = Aux::Jump(nbc);
                }
                Aux::Br(t, e) => {
                    let nt = rebuild(f, t, &mut kept_buf);
                    let ne = rebuild(f, e, &mut kept_buf);
                    f.insts[term].aux = Aux::Br(nt, ne);
                }
                _ => {}
            }
        }
        analysis::replace_uses_dense(f, &mut repl);
        for p in repl_keys {
            repl[p.index()] = u32::MAX;
        }
        changed = true;
        // A removed parameter can make another trivial; loop.
    }
}

/// Trap-free dead-code elimination: remove pure, non-trapping
/// instructions whose results are all unused, using dense use counts
/// and an O(N) worklist. Never touches the checked family (X3: a dead
/// check still checks).
fn dce(
    f: &mut Function,
    ctx: &mut PassCtx,
    fact_idx: &mut FactIndex,
    stats: &mut OptStats,
) -> bool {
    let mut uses = vec![0u32; f.values.len()];
    let mut in_layout = vec![false; f.insts.len()];
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            in_layout[inst.index()] = true;
            let data = &f.insts[inst];
            for v in f.vpool.iter(data.args) {
                uses[v.index()] += 1;
            }
            match data.aux {
                Aux::Jump(bc) => {
                    for v in f.vpool.iter(bc.args) {
                        uses[v.index()] += 1;
                    }
                }
                Aux::Br(t, e) => {
                    for bc in [t, e] {
                        for v in f.vpool.iter(bc.args) {
                            uses[v.index()] += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let can_remove = |f: &Function, inst: Inst, uses: &[u32]| -> bool {
        let data = &f.insts[inst];
        is_removable(data.op)
            && !data.results.is_empty()
            && f.vpool.iter(data.results).all(|v| uses[v.index()] == 0)
    };
    let mut dead_inst = vec![false; f.insts.len()];
    let mut worklist: Vec<Inst> = Vec::new();
    for &b in f.layout.iter().rev() {
        for &inst in f.blocks[b].insts.iter().rev() {
            stats.dce_inst_visits += 1;
            if can_remove(f, inst, &uses) {
                dead_inst[inst.index()] = true;
                worklist.push(inst);
            }
        }
    }
    if worklist.is_empty() {
        return false;
    }
    while let Some(inst) = worklist.pop() {
        let data = &f.insts[inst];
        for v in f.vpool.iter(data.results) {
            fact_idx.retire(v, ctx, stats);
        }
        stats.dce_removed += 1;
        for a in f.vpool.iter(data.args) {
            let c = &mut uses[a.index()];
            *c = c.saturating_sub(1);
            if *c == 0
                && let ValueDef::Result(def_i, _) = f.values[a].def
                && in_layout[def_i.index()]
                && !dead_inst[def_i.index()]
                && can_remove(f, def_i, &uses)
            {
                stats.dce_inst_visits += 1;
                dead_inst[def_i.index()] = true;
                worklist.push(def_i);
            }
        }
    }
    for bi in 0..f.layout.len() {
        let b = f.layout[bi];
        f.blocks[b].insts.retain(|i| !dead_inst[i.index()]);
    }
    true
}
