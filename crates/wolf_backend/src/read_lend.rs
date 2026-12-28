//! Copy elision for a large aggregate lent from an exclusive address.
//!
//! `Lowerer::read_mut_ref` rebuilds a snapshot with `load_flat`. The
//! native ABI already passes aggregates larger than sixteen bytes by
//! pointer. At the last backend boundary we can use the original
//! address instead, without changing WIR's value semantics: the rebuilt
//! value has exactly one use, a read argument of an internal call;
//! every field is still the original byte at that point; and the
//! source is an exclusive `mut` parameter, suspended until the call
//! returns ([mem.tier0.mode.read], [mem.tier0.excl.1]).
//!
//! A write or a call that can run between the first load and the call
//! keeps the snapshot: an instruction that is a call of any kind or makes
//! a memory token (every store, allocation and reference-count operation
//! does), in the loads' block after the first load, in any block on a
//! path from there to the call's block, or in the call's block before the
//! call. The loads and the rebuilt value are in one block; the call may be
//! in a later one (an argument with a short-circuit `||` after the
//! struct, say), but never in a block on a cycle that avoids the loads'
//! block, where a later turn would read the address after a write. So do
//! a second use, a non-exclusive source, a consuming argument, a
//! C/unknown callee, and calls carrying any `mut` argument. This last
//! restriction is deliberately conservative: a Copy aggregate may be
//! read alongside a conflicting `mut` argument's pre-call value.
//! The analysis runs after optimization, independently on each emitted
//! function. No pointer view escapes into WIR or changes its SSA rules.

use std::collections::{HashMap, HashSet};
use wolf_wir::entity::EntityRef;
use wolf_wir::ir::{Aux, Block, ExtFunc, Function, Inst, Mode, Module, Value, ValueDef};
use wolf_wir::ops::Opcode;
use wolf_wir::types::TypeData;

use crate::layout::{field_offsets, layout_of};

/// Aggregate SSA values that may use their source address for one read call.
pub fn borrowed_aggregates(m: &Module, f: &Function) -> HashMap<Value, Value> {
    borrowed_aggregates_impl(m, f, None, &mut 0)
}

/// [`borrowed_aggregates`] using a precomputed set of non-exported module
/// function names so per-function backend lowering stays linear in module size.
pub fn borrowed_aggregates_with_internal(
    m: &Module,
    f: &Function,
    internal_funcs: &HashSet<String>,
) -> HashMap<Value, Value> {
    borrowed_aggregates_impl(m, f, Some(internal_funcs), &mut 0)
}

#[cfg(test)]
fn borrowed_aggregates_counted(
    m: &Module,
    f: &Function,
    func_scans: &mut usize,
) -> HashMap<Value, Value> {
    borrowed_aggregates_impl(m, f, None, func_scans)
}

fn borrowed_aggregates_impl(
    m: &Module,
    f: &Function,
    internal_funcs: Option<&HashSet<String>>,
    func_scans: &mut usize,
) -> HashMap<Value, Value> {
    // Only an exclusive `mut` parameter of `f` can be the root address.
    let Some(&entry_block) = f.layout.first() else {
        return HashMap::new();
    };
    if !m.sigs[f.sig].params.iter().any(|p| p.mode == Mode::Mut) {
        return HashMap::new();
    }

    // Fast prefilter: find calls that could possibly lend a rebuilt >16B
    // aggregate. This avoids scanning `m.funcs` or building use/barrier/CFG
    // tables for functions with no candidate calls.
    let mut ext_internal: Vec<Option<bool>> = Vec::new();
    let mut candidates: Vec<(Block, usize, Inst)> = Vec::new();
    for &block in &f.layout {
        for (i, &inst) in f.blocks[block].insts.iter().enumerate() {
            let data = f.insts[inst];
            if data.op != Opcode::Call {
                continue;
            }
            let Aux::Callee(ext) = data.aux else {
                continue;
            };
            let callee = &f.ext_funcs[ext];
            let sig = &m.sigs[callee.sig];
            if sig.params.iter().any(|p| p.mode == Mode::Mut) {
                continue;
            }
            let has_candidate_arg = f
                .vpool
                .iter(data.args)
                .zip(&sig.params)
                .any(|(v, param)| is_candidate_arg(m, f, v, param));
            if !has_candidate_arg {
                continue;
            }
            if !is_internal_callee(
                m,
                ext,
                &callee.name,
                internal_funcs,
                &mut ext_internal,
                func_scans,
            ) {
                continue;
            }
            candidates.push((block, i, inst));
        }
    }
    if candidates.is_empty() {
        return HashMap::new();
    }

    let mut uses = vec![0u32; f.values.len()];
    let mut positions: Vec<Option<(Block, usize)>> = vec![None; f.insts.len()];
    for &block in &f.layout {
        for (i, &inst) in f.blocks[block].insts.iter().enumerate() {
            positions[inst.index()] = Some((block, i));
            let data = f.insts[inst];
            for v in f.vpool.iter(data.args) {
                uses[v.index()] = uses[v.index()].saturating_add(1);
            }
            match data.aux {
                Aux::Jump(a) => {
                    for v in f.vpool.iter(a.args) {
                        uses[v.index()] = uses[v.index()].saturating_add(1);
                    }
                }
                Aux::Br(a, b) => {
                    for v in f.vpool.iter(a.args) {
                        uses[v.index()] = uses[v.index()].saturating_add(1);
                    }
                    for v in f.vpool.iter(b.args) {
                        uses[v.index()] = uses[v.index()].saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }

    // Prefix counts of barriers per block (built lazily on first root match)
    // make the no-intervening-effect check constant time even for the
    // 400-field witness (or several arguments).
    let mut barriers: Option<Vec<Vec<u32>>> = None;
    let mut edges: Option<(Edges, Edges)> = None;
    let mut out = HashMap::new();
    for (block, i, inst) in candidates {
        let data = f.insts[inst];
        let Aux::Callee(ext) = data.aux else {
            continue;
        };
        let sig = &m.sigs[f.ext_funcs[ext].sig];
        for (v, param) in f.vpool.iter(data.args).zip(&sig.params) {
            if uses[v.index()] != 1 || !is_candidate_arg(m, f, v, param) {
                continue;
            }
            let ValueDef::Result(made, 0) = f.values[v].def else {
                continue;
            };
            let Some((home, _)) = positions[made.index()] else {
                continue;
            };
            let Some(image) = image(m, f, v, home, &positions, &uses) else {
                continue;
            };
            let ValueDef::Param(entry, idx) = f.values[image.root].def else {
                continue;
            };
            if entry != entry_block || m.sigs[f.sig].params[idx as usize].mode != Mode::Mut {
                continue;
            }
            let bar = barriers.get_or_insert_with(|| build_barriers(m, f));
            let clear = if home == block {
                image.first < i && bar[block.index()][image.first] == bar[block.index()][i]
            } else {
                let (succs, preds) = edges.get_or_insert_with(|| block_edges(f));
                clear_between(succs, preds, bar, (home, image.first), (block, i))
            };
            if clear {
                out.extend(image.views);
            }
        }
    }
    out
}

fn is_candidate_arg(m: &Module, f: &Function, v: Value, param: &wolf_wir::ir::Param) -> bool {
    if param.mode != Mode::Val || !matches!(m.types.get(param.ty), TypeData::Agg(_)) {
        return false;
    }
    let ValueDef::Result(made, 0) = f.values[v].def else {
        return false;
    };
    if f.insts[made].op != Opcode::AggMake {
        return false;
    }
    layout_of(&m.types, param.ty).is_some_and(|l| l.size > 16)
}

fn is_internal_callee(
    m: &Module,
    ext: ExtFunc,
    callee_name: &str,
    internal_funcs: Option<&HashSet<String>>,
    ext_internal: &mut Vec<Option<bool>>,
    func_scans: &mut usize,
) -> bool {
    if let Some(set) = internal_funcs {
        return set.contains(callee_name);
    }
    let idx = ext.index();
    if idx < ext_internal.len()
        && let Some(known) = ext_internal[idx]
    {
        return known;
    }
    let is_int = m.funcs.values().any(|g| {
        *func_scans += 1;
        g.name == callee_name && !g.export
    });
    if idx >= ext_internal.len() {
        ext_internal.resize(idx + 1, None);
    }
    ext_internal[idx] = Some(is_int);
    is_int
}

fn build_barriers(m: &Module, f: &Function) -> Vec<Vec<u32>> {
    let mut barriers = vec![Vec::new(); f.blocks.len()];
    for &block in &f.layout {
        let insts = &f.blocks[block].insts;
        let mut prefix = Vec::with_capacity(insts.len() + 1);
        prefix.push(0u32);
        let mut count = 0u32;
        for &inst in insts {
            count += u32::from(is_barrier(m, f, inst));
            prefix.push(count);
        }
        barriers[block.index()] = prefix;
    }
    barriers
}

/// A call of any kind, a region's free, or an instruction that makes a
/// memory token: every other write (store, allocation, reference count,
/// freeze) mints its region's next token, so an instruction that makes
/// none writes nothing.
fn is_barrier(m: &Module, f: &Function, inst: Inst) -> bool {
    let data = f.insts[inst];
    data.op.is_call()
        || data.op == Opcode::RegionFree
        || f.vpool
            .iter(data.results)
            .any(|r| m.types.is_token(f.value_ty(r)))
}

/// Successor and predecessor blocks, from each block's terminator.
type Edges = Vec<Vec<Block>>;

fn block_edges(f: &Function) -> (Edges, Edges) {
    let n = f.blocks.len();
    let mut succs: Edges = vec![Vec::new(); n];
    let mut preds: Edges = vec![Vec::new(); n];
    for &block in &f.layout {
        let Some(&last) = f.blocks[block].insts.last() else {
            continue;
        };
        match f.insts[last].aux {
            Aux::Jump(a) => {
                succs[block.index()].push(a.block);
                preds[a.block.index()].push(block);
            }
            Aux::Br(a, b) => {
                succs[block.index()].push(a.block);
                succs[block.index()].push(b.block);
                preds[a.block.index()].push(block);
                preds[b.block.index()].push(block);
            }
            _ => {}
        }
    }
    (succs, preds)
}

/// The blocks reachable through `map` from `start`, never entering `avoid`.
fn reach(map: &Edges, start: &[Block], avoid: Block) -> Vec<bool> {
    let mut seen = vec![false; map.len()];
    let mut work: Vec<Block> = start.iter().copied().filter(|&b| b != avoid).collect();
    while let Some(b) = work.pop() {
        let bi = b.index();
        if seen[bi] {
            continue;
        }
        seen[bi] = true;
        for &n in &map[bi] {
            if n != avoid && !seen[n.index()] {
                work.push(n);
            }
        }
    }
    seen
}

/// No barrier between instruction `from.1` of block `from.0` (the first
/// load) and instruction `to.1` of block `to.0` (the call) on any path
/// that does not run the loads again; and the call's block is on no cycle
/// that avoids the loads' block.
fn clear_between(
    succs: &Edges,
    preds: &Edges,
    barriers: &[Vec<u32>],
    from: (Block, usize),
    to: (Block, usize),
) -> bool {
    let (home, first) = from;
    let (call_block, at) = to;
    let tail = &barriers[home.index()];
    if tail[tail.len() - 1] != tail[first] || barriers[call_block.index()][at] != 0 {
        return false;
    }
    let forward = reach(succs, &succs[home.index()], home);
    let back = reach(preds, &preds[call_block.index()], home);
    if !forward[call_block.index()] || back[call_block.index()] {
        return false;
    }
    forward
        .iter()
        .zip(&back)
        .enumerate()
        .filter(|&(_, (&f, &b))| f && b)
        .all(|(bi, _)| barriers[bi].last() == Some(&0))
}

struct Image {
    root: Value,
    offset: u64,
    first: usize,
    ptr: Value,
    views: Vec<(Value, Value)>,
}

/// Recognize only an exact, naturally laid-out reconstruction. Layout
/// equality is essential: `mut` spill layout and ABI layout must agree,
/// including nested fields and padding. Reordered or mixed loads stay
/// copies, as do loads from another block than the rebuilt value's, and a
/// field whose value was forwarded from a store instead of loaded.
fn image(
    m: &Module,
    f: &Function,
    v: Value,
    block: Block,
    positions: &[Option<(Block, usize)>],
    uses: &[u32],
) -> Option<Image> {
    let ValueDef::Result(inst, 0) = f.values[v].def else {
        return None;
    };
    let (at, pos) = positions[inst.index()]?;
    if at != block {
        return None;
    }
    let data = f.insts[inst];
    if data.op == Opcode::Load && data.aux == Aux::None {
        let ptr = f.vpool.at(data.args, 0);
        let (root, offset) = address(f, ptr)?;
        return Some(Image {
            root,
            offset,
            first: pos,
            ptr,
            views: vec![],
        });
    }
    if data.op != Opcode::AggMake {
        return None;
    }
    let TypeData::Agg(fields) = m.types.get(f.value_ty(v)) else {
        return None;
    };
    let offsets = field_offsets(&m.types, fields)?;
    let mut parts = f.vpool.iter(data.args).zip(offsets);
    let (first, off) = parts.next()?;
    if off != 0 {
        return None;
    }
    let mut result = image(m, f, first, block, positions, uses)?;
    for (field, off) in parts {
        let part = image(m, f, field, block, positions, uses)?;
        if part.root != result.root || part.offset != result.offset.checked_add(off as u64)? {
            return None;
        }
        result.first = result.first.min(part.first);
        result.views.extend(part.views);
    }
    // Multiple uses can need this node's snapshot after the call; its
    // parent can still borrow, but this node must retain its own slot.
    if uses[v.index()] == 1 {
        result.views.push((v, result.ptr));
    }
    Some(result)
}

fn address(f: &Function, mut ptr: Value) -> Option<(Value, u64)> {
    let mut offset = 0u64;
    // Each step follows an SSA operand backwards, so this terminates.
    while let ValueDef::Result(inst, 0) = f.values[ptr].def {
        let data = f.insts[inst];
        if data.op != Opcode::PtrOff {
            break;
        }
        let Aux::Scale(scale) = data.aux else {
            return None;
        };
        let base = f.vpool.at(data.args, 0);
        let idx = f.vpool.at(data.args, 1);
        let ValueDef::Result(k, 0) = f.values[idx].def else {
            return None;
        };
        if f.insts[k].op != Opcode::Iconst {
            return None;
        }
        let Aux::Int(n) = f.insts[k].aux else {
            return None;
        };
        offset = offset.checked_add(u64::try_from(n).ok()?.checked_mul(scale)?)?;
        ptr = base;
    }
    Some((ptr, offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(before: &str, after: &str) -> String {
        format!(
            "decl @reader({{i64, i64, i64}}) -> i64
             fn @reader({{i64, i64, i64}}) -> i64 {{
             b0(%0: {{i64, i64, i64}}):
               %1 = agg.get %0, 0
               ret %1
             }}
             fn @caller(mut ptr, mem.r0) -> i64 {{
             b0(%0: ptr, %1: mem.r0):
               %2 = iconst.i64 8
               %3 = ptr.off %0, %2, 1
               %4 = iconst.i64 16
               %5 = ptr.off %0, %4, 1
               %6 = load.i64 %0, %1
               %7 = load.i64 %3, %1
               %8 = load.i64 %5, %1
               %9 = agg.make %6, %7, %8
               {before}
               %10 = call @reader(%9)
               {after}
               ret %10
             }}"
        )
    }

    fn count(src: &str) -> usize {
        let m = wolf_wir::parse_module(src).expect("parse");
        wolf_wir::verify_module(&m).expect("verify");
        let f = m.funcs.values().find(|f| f.name == "caller").unwrap();
        borrowed_aggregates(&m, f).len()
    }

    #[test]
    fn lends_the_exclusive_address_until_the_read_call_returns() {
        assert_eq!(count(&fixture("", "%11 = store.i64 %10, %0, %1")), 1);
    }

    #[test]
    fn keeps_a_snapshot_used_again_after_the_call() {
        assert_eq!(count(&fixture("", "%11 = agg.get %9, 1")), 0);
    }

    #[test]
    fn keeps_a_snapshot_across_an_intervening_write() {
        assert_eq!(count(&fixture("%11 = store.i64 %2, %0, %1", "")), 0);
    }

    #[test]
    fn keeps_a_snapshot_without_exclusive_provenance() {
        let src = fixture("", "").replace("@caller(mut ptr", "@caller(ptr");
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn keeps_reordered_fields() {
        let src = fixture("", "").replace("agg.make %6, %7, %8", "agg.make %8, %7, %6");
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn keeps_small_register_arguments() {
        let src = fixture("", "")
            .replace("{i64, i64, i64}", "{i64, i64}")
            .replace("agg.make %6, %7, %8", "agg.make %6, %7");
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn lends_nested_aggregates_with_matching_layout() {
        let src = fixture("", "")
            .replace("{i64, i64, i64}", "{i64, {i64, i64}}")
            .replace(
                "%9 = agg.make %6, %7, %8",
                "%inner = agg.make %7, %8\n%9 = agg.make %6, %inner",
            );
        assert_eq!(count(&src), 2);
    }

    #[test]
    fn keeps_a_snapshot_across_an_opaque_call() {
        let src = format!("decl @opaque()\n{}", fixture("call @opaque()", ""));
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn keeps_a_snapshot_when_fields_span_a_write() {
        let src = fixture("", "")
            .replace(
                "%7 = load.i64 %3, %1",
                "%write = store.i64 %2, %0, %1\n%7 = load.i64 %3, %write",
            )
            .replace("%8 = load.i64 %5, %1", "%8 = load.i64 %5, %write");
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn counts_uses_on_branch_edges() {
        let src = fixture("", "jmp b1(%9)\nb1(%again: {i64, i64, i64}):");
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn does_not_lend_into_a_call_with_a_mut_argument() {
        let src = fixture("", "")
            .replace(
                "@reader({i64, i64, i64})",
                "@reader({i64, i64, i64}, mut ptr, mem.r0)",
            )
            .replace(
                "b0(%0: {i64, i64, i64}):",
                "b0(%0: {i64, i64, i64}, %ptr: ptr, %tok: mem.r0):",
            )
            .replace(
                "%10 = call @reader(%9)",
                "%10, %end = call @reader(%9, %0, %1)",
            );
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn does_not_change_take_or_external_calls() {
        let src = fixture("", "").replace("@reader({i64", "@reader(take {i64");
        assert_eq!(count(&src), 0);
        let src = fixture("", "").replace("call @reader", "call @external");
        let src = format!("decl @external({{i64, i64, i64}}) -> i64\n{src}");
        assert_eq!(count(&src), 0);
    }

    /// A caller whose call comes after a short-circuit `||`: `{mid}` sits
    /// in the branch that is not short-circuited, `{join}` in the join
    /// block before the call.
    fn across(mid: &str, join: &str) -> String {
        format!(
            "decl @reader({{i64, i64, i64}}, bool) -> i64
             decl @opaque()
             fn @reader({{i64, i64, i64}}, bool) -> i64 {{
             b0(%0: {{i64, i64, i64}}, %f: bool):
               %1 = agg.get %0, 0
               ret %1
             }}
             fn @caller(mut ptr, mem.r0, bool, bool) -> i64 {{
             b0(%0: ptr, %1: mem.r0, %p: bool, %q: bool):
               %2 = iconst.i64 8
               %3 = ptr.off %0, %2, 1
               %4 = iconst.i64 16
               %5 = ptr.off %0, %4, 1
               %6 = load.i64 %0, %1
               %7 = load.i64 %3, %1
               %8 = load.i64 %5, %1
               %9 = agg.make %6, %7, %8
               %t = bconst true
               br %p, b2(%t), b1
             b1:
               {mid}
               jmp b2(%q)
             b2(%f: bool):
               {join}
               %10 = call @reader(%9, %f)
               ret %10
             }}"
        )
    }

    #[test]
    fn lends_across_the_blocks_of_a_short_circuit_argument() {
        assert_eq!(count(&across("", "")), 1);
    }

    #[test]
    fn lends_past_a_comparison_in_the_same_block() {
        let src = fixture("", "")
            .replace(
                "@reader({i64, i64, i64}) -> i64",
                "@reader({i64, i64, i64}, bool) -> i64",
            )
            .replace(
                "b0(%0: {i64, i64, i64}):",
                "b0(%0: {i64, i64, i64}, %f: bool):",
            )
            .replace(
                "%10 = call @reader(%9)",
                "%cmp = icmp.slt %6, %7\n%10 = call @reader(%9, %cmp)",
            );
        assert_eq!(count(&src), 1);
    }

    #[test]
    fn keeps_a_snapshot_when_one_path_writes() {
        assert_eq!(count(&across("%w = store.i64 %2, %0, %1", "")), 0);
    }

    #[test]
    fn keeps_a_snapshot_when_one_path_calls() {
        assert_eq!(count(&across("call @opaque()", "")), 0);
    }

    #[test]
    fn keeps_a_snapshot_when_the_join_writes_before_the_call() {
        assert_eq!(count(&across("", "%w = store.i64 %2, %0, %1")), 0);
    }

    /// The call's block is a loop that does not pass through the loads'
    /// block: a later turn's call would read the address after the write
    /// that follows the first call.
    #[test]
    fn keeps_a_snapshot_when_the_call_is_in_a_loop() {
        let src = "decl @reader({i64, i64, i64}) -> i64
             fn @reader({i64, i64, i64}) -> i64 {
             b0(%0: {i64, i64, i64}):
               %1 = agg.get %0, 0
               ret %1
             }
             fn @caller(mut ptr, mem.r0, bool) -> i64 {
             b0(%0: ptr, %1: mem.r0, %p: bool):
               %2 = iconst.i64 8
               %3 = ptr.off %0, %2, 1
               %4 = iconst.i64 16
               %5 = ptr.off %0, %4, 1
               %6 = load.i64 %0, %1
               %7 = load.i64 %3, %1
               %8 = load.i64 %5, %1
               %9 = agg.make %6, %7, %8
               jmp b1(%1)
             b1(%tk: mem.r0):
               %10 = call @reader(%9)
               %w = store.i64 %10, %0, %tk
               br %p, b1(%w), b2
             b2:
               ret %10
             }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn does_not_lend_across_blocks_into_a_call_with_a_mut_argument() {
        let src = across("", "")
            .replace(
                "@reader({i64, i64, i64}, bool) -> i64",
                "@reader({i64, i64, i64}, bool, mut ptr, mem.r0) -> i64",
            )
            .replace(
                "b0(%0: {i64, i64, i64}, %f: bool):",
                "b0(%0: {i64, i64, i64}, %f: bool, %ptr: ptr, %tok: mem.r0):",
            )
            .replace(
                "%10 = call @reader(%9, %f)",
                "%10, %end = call @reader(%9, %f, %0, %1)",
            );
        assert_eq!(count(&src), 0);
    }

    #[test]
    fn borrowed_aggregates_func_lookups_grow_linearly_across_module() {
        let run = |n: usize| {
            let mut src = String::from("decl @__wolf_rt_ext(i64) -> i64\n");
            for k in 0..n {
                src += &format!("decl @f{k}(mut ptr, mem.r0, i64) -> i64\n");
            }
            for k in 0..n {
                src += &format!(
                    "fn @f{k}(mut ptr, mem.r0, i64) -> i64 {{\n\
                     b0(%p: ptr, %m: mem.r0, %x: i64):\n  \
                     %r = call @__wolf_rt_ext(%x)\n  \
                     ret %r\n\
                     }}\n"
                );
            }
            let m = wolf_wir::parse_module(&src).expect("parses");
            let mut scans = 0usize;
            for f in m.funcs.values() {
                let _ = borrowed_aggregates_counted(&m, f, &mut scans);
            }
            scans
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large * 4 <= small.max(1) * 9,
            "doubling module functions must not quadruple read_lend func scans (64: {small}, 128: {large})"
        );
    }

    #[test]
    fn borrowed_aggregates_with_internal_skips_module_scans_for_large_aggs() {
        let run = |n: usize| {
            let mut src = String::from(
                "decl @reader({i64, i64, i64}) -> i64\n\
                 fn @reader({i64, i64, i64}) -> i64 {\n\
                 b0(%0: {i64, i64, i64}):\n  \
                 %1 = agg.get %0, 0\n  \
                 ret %1\n\
                 }\n",
            );
            for k in 0..n {
                src += &format!("decl @caller{k}(mut ptr, mem.r0) -> i64\n");
            }
            for k in 0..n {
                src += &format!(
                    "fn @caller{k}(mut ptr, mem.r0) -> i64 {{\n\
                     b0(%0: ptr, %1: mem.r0):\n  \
                     %2 = iconst.i64 8\n  \
                     %3 = ptr.off %0, %2, 1\n  \
                     %4 = iconst.i64 16\n  \
                     %5 = ptr.off %0, %4, 1\n  \
                     %6 = load.i64 %0, %1\n  \
                     %7 = load.i64 %3, %1\n  \
                     %8 = load.i64 %5, %1\n  \
                     %9 = agg.make %6, %7, %8\n  \
                     %10 = call @reader(%9)\n  \
                     ret %10\n\
                     }}\n"
                );
            }
            let m = wolf_wir::parse_module(&src).expect("parses");
            let internal: HashSet<String> = m
                .funcs
                .values()
                .filter(|f| !f.export)
                .map(|f| f.name.clone())
                .collect();
            let mut scans = 0usize;
            let mut borrowed = 0usize;
            for f in m.funcs.values() {
                borrowed += borrowed_aggregates_impl(&m, f, Some(&internal), &mut scans).len();
            }
            assert_eq!(borrowed, n);
            scans
        };
        assert_eq!(run(64), 0);
        assert_eq!(run(128), 0);
    }
}
