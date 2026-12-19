//! Find an earlier version of a private stack slot that still holds a field.
//! Return its token, not the value: availability and the dominance check
//! remain authoritative, including all existing call and loop kills.
use super::{Block, Function, HashSet, Inst, ModView, Opcode, Src, TypeData, Value, analysis};
use crate::entity::EntityRef;
use crate::ir::Aux;
use crate::types::I64;

// Both walks are bounded: a long spill or a deep address must not turn
// every load into another linear walk of the function. Eight covers
// small records and nested offsets; a miss just leaves the load alone.
const LIMIT: usize = 8;

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Type,
    Root,
    Escape,
    Join,
    Producer,
    Offset,
    Bounds,
    Budget,
    Overlap,
}

/// The byte interval of one ordinary i64 access. Only accept offsets
/// relative to a single constant-size stack allocation in this chain.
fn cell(f: &Function, mut p: Value, token: Value) -> Result<(Value, std::ops::Range<i64>), Stop> {
    let mut off = 0i64;
    for hops in 0..=LIMIT {
        let i = analysis::def_inst(f, p).ok_or(Stop::Root)?;
        let data = &f.insts[i];
        let args = f.vpool.get(data.args);
        match data.op {
            Opcode::StackAlloc => {
                let tok = f.vpool.get(data.results)[1];
                if f.value_ty(tok) != f.value_ty(token) {
                    return Err(Stop::Root);
                }
                let size = analysis::const_int(f, args[0]).ok_or(Stop::Root)?;
                let end = off.checked_add(8).ok_or(Stop::Bounds)?;
                if end > size {
                    return Err(Stop::Bounds);
                }
                return Ok((p, off..end));
            }
            Opcode::PtrOff if hops < LIMIT => {
                let Aux::Scale(scale) = data.aux else {
                    return Err(Stop::Offset);
                };
                let index = analysis::const_int(f, args[1]).ok_or(Stop::Offset)?;
                if index < 0 {
                    return Err(Stop::Bounds);
                }
                let step = index
                    .checked_mul(i64::try_from(scale).map_err(|_| Stop::Offset)?)
                    .ok_or(Stop::Offset)?;
                off = off.checked_add(step).ok_or(Stop::Offset)?;
                p = args[0];
            }
            Opcode::PtrOff => return Err(Stop::Budget),
            _ => return Err(Stop::Root),
        }
    }
    unreachable!()
}

fn source_token(
    f: &Function,
    view: &ModView,
    exhaustive: &HashSet<u32>,
    load: Inst,
) -> Result<Value, Stop> {
    let args = f.vpool.get(f.insts[load].args);
    let (p, mut tok) = (args[0], args[1]);
    let TypeData::Mem(r) = view.types.get(f.value_ty(tok)) else {
        return Err(Stop::Root);
    };
    let (root, read) = match cell(f, p, tok) {
        Err(Stop::Root) if analysis::def_inst(f, p).is_none() => {
            let i = analysis::def_inst(f, tok).ok_or(Stop::Root)?;
            return f.vpool.get(f.insts[i].args).get(2).copied().ok_or(Stop::Root);
        }
        other => other?,
    };
    // A tokenless user of an escaped pointer can also write the slot.
    // Conversely, even on a private chain, never look through a call
    // result or a block parameter to guess an earlier version.
    if !exhaustive.contains(&r.as_u32()) {
        return Err(Stop::Escape);
    }
    for skipped in 0..=LIMIT {
        let i = analysis::def_inst(f, tok).ok_or(Stop::Join)?;
        if f.insts[i].op != Opcode::Store {
            return Err(Stop::Producer);
        }
        let store = f.vpool.get(f.insts[i].args);
        if f.value_ty(store[0]) != I64 {
            return Err(Stop::Type);
        }
        if store[1] == p {
            return Ok(tok);
        }
        if skipped == LIMIT {
            return Err(Stop::Budget);
        }
        let (other, write) = cell(f, store[1], tok)?;
        if other != root {
            return Err(Stop::Root);
        }
        if read.start < write.end && write.start < read.end {
            return Err(Stop::Overlap);
        }
        tok = store[2];
    }
    unreachable!()
}

pub(super) fn earlier(
    f: &Function,
    view: &ModView,
    exhaustive: &HashSet<u32>,
    load: Inst,
) -> Option<Value> {
    let result = f.vpool.get(f.insts[load].results)[0];
    if f.value_ty(result) != I64 {
        return None;
    }
    let token = source_token(f, view, exhaustive, load).ok()?;
    super::super::facts_on(f, result)
        .is_empty()
        .then_some(token)
}

/// A sibling branch can be earlier in RPO without reaching this load.
pub(super) fn reaching(
    hit: Option<&(Value, Block, Src)>,
    doms: &analysis::Doms,
    at: Block,
) -> Option<(Value, Src)> {
    let &(value, owner, source) = hit?;
    doms.dominates(owner, at).then_some((value, source))
}

#[cfg(test)]
mod tests;
