//! Pass-boundary compaction — the batch half of deferred invariant
//! maintenance (`c055bf8` target 1, the egg discipline).
//!
//! Passes mutate in place and may leave garbage behind: instructions
//! dropped from blocks, blocks made unreachable by branch folding,
//! values with no remaining definition. The arenas are append-only
//! (LIFO rollback is construction-time machinery, not pass machinery),
//! so the repair is a REBUILD: reachable blocks in RPO, instructions
//! in layout order, values renumbered densely, facts remapped in
//! order. The result is exactly what the verifier and the canonical
//! printer want — `check_layout`'s block/layout bijection holds again,
//! and unreachable code is gone rather than lingering unverifiable.
//!
//! Facts whose operands did not survive (their defining code was
//! removed) are DROPPED here and reported to the manager, which treats
//! them as value-deleted invalidations — the one legitimate loss the
//! D2 contract names. Everything else is copied bit-for-bit modulo
//! the value renumbering.

use crate::entity::EntityRef;
use crate::facts::{DerefSize, FactData, FactKind, Just};
use crate::ir::{Aux, Block, Function, Value};
use crate::types::TypeId;

use super::analysis;

/// The value renumbering and fact disposition of one compaction.
pub(crate) struct CompactOut {
    pub func: Function,
    /// Dense old-value-index -> new-value-u32 (`u32::MAX` = dropped).
    vmap: Vec<u32>,
}

impl CompactOut {
    #[inline]
    pub fn mapped(&self, v: Value) -> Option<Value> {
        let nv = *self.vmap.get(v.index())?;
        (nv != u32::MAX).then_some(Value::new(nv))
    }
}

/// Rebuild `f` reachable-only, canonical-order, densely numbered.
pub(crate) fn compact(f: &Function) -> CompactOut {
    let cfg = analysis::cfg(f);
    let mut nf = Function::new(f.name.clone(), f.sig);
    nf.export = f.export;
    nf.ret_ext = f.ret_ext;
    nf.src_file = f.src_file;
    // c28: the constant-time contract survives every pass ([ct.attr.carry]).
    nf.consttime = f.consttime.clone();
    // wolf-lang#576 [abi.link.section]: so does the function's placement.
    nf.section = f.section.clone();
    nf.cold = f.cold;
    nf.code_home = f.code_home.clone();
    // Callee table: copied wholesale so `ExtFunc` ids stay stable and
    // `Aux::Callee` payloads copy verbatim.
    for ef in f.ext_funcs.values() {
        nf.ext_funcs.push(ef.clone());
    }
    let mut vmap = vec![u32::MAX; f.values.len()];
    // Blocks first (branches may point forward or backward).
    let mut bmap = vec![u32::MAX; f.blocks.len()];
    let mut tys_buf: Vec<TypeId> = Vec::new();
    for &b in &cfg.rpo {
        let params = f.blocks[b].params;
        tys_buf.clear();
        tys_buf.extend(f.vpool.iter(params).map(|v| f.value_ty(v)));
        let nb = nf.make_block(&tys_buf);
        let nparams = nf.blocks[nb].params;
        for (i, old) in f.vpool.iter(params).enumerate() {
            vmap[old.index()] = nf.vpool.at(nparams, i).as_u32();
        }
        bmap[b.index()] = nb.as_u32();
    }
    // Instructions, in order, reusing scratch buffers across the whole body.
    let mut args_buf: Vec<Value> = Vec::new();
    let mut eargs_buf: Vec<Value> = Vec::new();
    let mut eargs_buf2: Vec<Value> = Vec::new();
    for &b in &cfg.rpo {
        let nb = Block::new(bmap[b.index()]);
        for &inst in &f.blocks[b].insts {
            let data = f.insts[inst];
            args_buf.clear();
            for v in f.vpool.iter(data.args) {
                let nv = vmap[v.index()];
                debug_assert_ne!(nv, u32::MAX, "operand defined in reachable code");
                args_buf.push(Value::new(nv));
            }
            tys_buf.clear();
            for v in f.vpool.iter(data.results) {
                tys_buf.push(f.value_ty(v));
            }
            let aux = match data.aux {
                Aux::Jump(bc) => {
                    eargs_buf.clear();
                    for v in f.vpool.iter(bc.args) {
                        let nv = vmap[v.index()];
                        debug_assert_ne!(nv, u32::MAX, "edge arg defined");
                        eargs_buf.push(Value::new(nv));
                    }
                    Aux::Jump(nf.block_call(Block::new(bmap[bc.block.index()]), &eargs_buf))
                }
                Aux::Br(t, e) => {
                    eargs_buf.clear();
                    for v in f.vpool.iter(t.args) {
                        let nv = vmap[v.index()];
                        debug_assert_ne!(nv, u32::MAX, "edge arg defined");
                        eargs_buf.push(Value::new(nv));
                    }
                    eargs_buf2.clear();
                    for v in f.vpool.iter(e.args) {
                        let nv = vmap[v.index()];
                        debug_assert_ne!(nv, u32::MAX, "edge arg defined");
                        eargs_buf2.push(Value::new(nv));
                    }
                    let nt = nf.block_call(Block::new(bmap[t.block.index()]), &eargs_buf);
                    let ne = nf.block_call(Block::new(bmap[e.block.index()]), &eargs_buf2);
                    Aux::Br(nt, ne)
                }
                other => other,
            };
            nf.span_cursor = f.srcspan(inst);
            let (_, first_val) = nf.append_inst_noalloc(nb, data.op, &args_buf, &tys_buf, aux);
            for (k, old) in f.vpool.iter(data.results).enumerate() {
                vmap[old.index()] = first_val + k as u32;
            }
        }
    }
    nf.span_cursor = None;
    // Facts, remapped in order; a fact any of whose operands died is
    // dropped — the manager audits that as a value-deleted loss.
    for fd in f.facts.values() {
        if let Some(nfd) = remap_fact_dense(fd, &vmap) {
            nf.add_fact(nfd);
        }
    }
    // Debug aux: named bindings whose values survived.
    for dv in &f.debug_vars {
        let nv = vmap.get(dv.val.index()).copied().unwrap_or(u32::MAX);
        if nv != u32::MAX
            && let Some(pieces) = dv
                .pieces
                .iter()
                .map(|(value, offset)| {
                    let pv = vmap.get(value.index()).copied().unwrap_or(u32::MAX);
                    (pv != u32::MAX).then_some((Value::new(pv), *offset))
                })
                .collect::<Option<Vec<_>>>()
        {
            nf.debug_vars.push(crate::ir::DebugVarData {
                val: Value::new(nv),
                pieces,
                ..dv.clone()
            });
        }
    }
    CompactOut { func: nf, vmap }
}

/// Remap one fact through a dense value map (`u32::MAX` = dropped);
/// `None` if any operand died.
fn remap_fact_dense(fd: &FactData, vmap: &[u32]) -> Option<FactData> {
    remap_fact_with(fd, |v| {
        let nv = *vmap.get(v.index())?;
        (nv != u32::MAX).then_some(Value::new(nv))
    })
}

/// Remap one fact through a value map; `None` if any operand died.
pub(crate) fn remap_fact(
    fd: &FactData,
    vmap: &std::collections::HashMap<Value, Value>,
) -> Option<FactData> {
    remap_fact_with(fd, |v| vmap.get(&v).copied())
}

fn remap_fact_with(fd: &FactData, mv: impl Fn(Value) -> Option<Value>) -> Option<FactData> {
    let kind = match fd.kind {
        FactKind::Noalias(a, b) => FactKind::Noalias(mv(a)?, mv(b)?),
        FactKind::Deref(v, DerefSize::Const(n)) => FactKind::Deref(mv(v)?, DerefSize::Const(n)),
        FactKind::Deref(v, DerefSize::Scaled { elem, count }) => FactKind::Deref(
            mv(v)?,
            DerefSize::Scaled {
                elem,
                count: mv(count)?,
            },
        ),
        FactKind::Range(v, lo, hi) => FactKind::Range(mv(v)?, lo, hi),
        FactKind::Region(v, r) => FactKind::Region(mv(v)?, r),
        FactKind::Frozen(v) => FactKind::Frozen(mv(v)?),
    };
    let just = match fd.just {
        Just::Op(v) => Just::Op(mv(v)?),
        // A guard justification names a value the same way `: op` does
        // — an unmapped guard would point a caller-side fact at a
        // stale value, so it remaps or the fact drops.
        Just::Guard(v) => Just::Guard(mv(v)?),
        other => other,
    };
    Some(FactData {
        kind,
        just,
        span: fd.span,
    })
}

#[cfg(test)]
mod debug_piece_tests {
    use super::*;
    use crate::{
        ir::{Module, Param},
        types,
    };

    #[test]
    fn split_debug_locations_follow_value_renumbering() {
        let mut module = Module::new();
        let sig = module.make_sig(vec![Param::val(types::PTR), Param::val(types::I64)], vec![]);
        let mut f = Function::new("view", sig);
        let dead = f.make_block(&[types::PTR, types::I64]);
        let live = f.make_block(&[types::PTR, types::I64]);
        f.layout = vec![live];
        let params = f.block_params(live);
        f.add_debug_var("bytes", params[0], true);
        f.debug_vars[0].pieces.push((params[1], 8));
        let result = compact(&f);
        let mapped = result.mapped(params[1]).expect("live param mapped");
        assert_ne!(mapped, params[1], "the test must actually renumber");
        assert_eq!(result.func.debug_vars[0].pieces, [(mapped, 8)]);
        f.debug_vars[0].pieces[0].0 = f.block_params(dead)[1];
        assert!(
            compact(&f).func.debug_vars.is_empty(),
            "a missing piece cannot leave a bogus location"
        );
    }
}

/// A pass that leaves a use of a value nothing reachable defines must stop
/// the build that ships, not only one with debug assertions: a later pass
/// could drop the use and hide the fault. `cargo test --release` runs these
/// without debug assertions.
#[cfg(test)]
mod undefined_value_tests {
    use super::*;
    use crate::{
        ir::{Module, Param},
        ops::Opcode,
        types,
    };

    /// One reachable block, and a value only an unreachable block defines.
    fn with_dead_value() -> (Function, Block, Value) {
        let mut module = Module::new();
        let sig = module.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        let mut f = Function::new("undefined", sig);
        let live = f.make_block(&[types::I64]);
        let dead = f.make_block(&[types::I64]);
        f.layout = vec![live];
        let v = f.block_params(dead)[0];
        (f, live, v)
    }

    #[test]
    #[should_panic(expected = "operand defined in reachable code")]
    fn an_undefined_operand_stops_every_build() {
        let (mut f, live, v) = with_dead_value();
        f.append_inst(live, Opcode::Ret, &[v], &[], Aux::None);
        compact(&f);
    }

    #[test]
    #[should_panic(expected = "edge arg defined")]
    fn an_undefined_jump_argument_stops_every_build() {
        let (mut f, live, v) = with_dead_value();
        let next = f.make_block(&[types::I64]);
        f.layout.push(next);
        let to = f.block_call(next, &[v]);
        f.append_inst(live, Opcode::Jmp, &[], &[], Aux::Jump(to));
        compact(&f);
    }

    #[test]
    #[should_panic(expected = "edge arg defined")]
    fn an_undefined_then_argument_stops_every_build() {
        branch_with(true);
    }

    #[test]
    #[should_panic(expected = "edge arg defined")]
    fn an_undefined_else_argument_stops_every_build() {
        branch_with(false);
    }

    fn branch_with(in_then: bool) {
        let (mut f, live, v) = with_dead_value();
        let ok = f.block_params(live)[0];
        let next = f.make_block(&[types::I64]);
        f.layout.push(next);
        let (_, cond) = f.append_inst(live, Opcode::Bconst, &[], &[types::BOOL], Aux::Bool(true));
        let t = f.block_call(next, &[if in_then { v } else { ok }]);
        let e = f.block_call(next, &[if in_then { ok } else { v }]);
        f.append_inst(live, Opcode::Br, &[cond[0]], &[], Aux::Br(t, e));
        compact(&f);
    }
}
