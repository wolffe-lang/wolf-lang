//! WIR — the mid-level SSA IR that is the product.
//!
//! The crate ships the data model, the textual format, and the verifier:
//!
//! - **Flat arenas** ([`entity`]): u32 newtype indices, all per-entity
//!   data in side tables, packed operand lists, LIFO delete
//!   (truncate-to-mark) for the builder's speculative construction. No pointer
//!   graphs, no `Rc`, no interior mutability.
//! - **Block parameters, not φs** ([`ir`]): blocks declare typed
//!   parameters, branches pass argument lists, function params are the
//!   entry block's params. No φ instruction exists (D1).
//! - **A closed op set** ([`ops`]): checked arithmetic traps in both
//!   tiers (X3); loads/stores/calls thread `mem`/`io` effect tokens as
//!   OPERANDS; there is no unwind-shaped terminator — `region.*`,
//!   `rc.*`, `sync.*`, `eu.*` mnemonics are reserved for s26/s27.
//! - **Facts as first-class semantics** ([`facts`]): noalias edges,
//!   dereferenceability, value ranges, region identity, and frozen
//!   immutability are function-level ENTITIES with justification tags
//!   and analysis spans. There is no metadata channel: nothing a pass
//!   may silently drop, nothing a backend may ignore-and-miscompile —
//!   the structural answer to the Rust/LLVM noalias fiasco (D2).
//! - **Textual round-trip** ([`print`], [`parse`]): canonical printing
//!   (RPO blocks, defs in layout order, sorted facts) reaches a
//!   byte-identical `print → parse → print` fixpoint; dumps diff
//!   cleanly and D8 content-hashing has a stable input. The grammar is
//!   documented in `wolf_wir/text.md`.
//! - **The verifier** ([`verify`]): SSA/block-param well-formedness,
//!   type checking, linear effect tokens, and FACT CONSISTENCY — a
//!   module whose facts don't hold is rejected with a deterministic
//!   diagnostic naming the fact and its justification, offending
//!   function dumped inline. [`verify::run_pass`] is the pass-manager
//!   contract stub: a pass that loses a fact on a live value without a
//!   justified invalidation fails verify-after-pass.
//!
//! It adds **construction**:
//!
//! - **The builder** ([`build`]): Braun on-the-fly SSA — `def_var`/
//!   `use_var`, incomplete-block sealing with on-demand block
//!   parameters (no dominance-frontier pass), trivial-param removal
//!   with cascades — plus the Click §5 peephole gauntlet at every
//!   `ins()`: constant fold (checked ops fold to `trap` on provable
//!   overflow, X3 exactly), the data-driven identity table
//!   ([`peephole_rules`]), scope-stacked GVN hash-consing, LIFO
//!   arena rollback on every hit. Effect tokens are ordinary Braun
//!   variables (one `mem` chain per region + one `io`), giving
//!   store→load forwarding and redundant-load GVN through use-def
//!   alone.
//! - **Typed-HIR lowering** ([`lower`]): scalar expression bodies,
//!   `let`/`var`/assignment, calls, `if`/`while`/`loop` with
//!   `break`/`continue`, `assert`, casts. Anything beyond the current
//!   surface refuses with an honest `NotYet` naming its owner (error
//!   unions/`match`/`for`/`defer`/receivers the control lowering, closures/concurrency
//!   c05).
//!
//! Lowering then covers the MEMORY STORY:
//!
//! - **The memory family goes live**: `region.new`/`region.alloc`/
//!   `region.free` (wholesale free CONSUMES the token — no live token,
//!   no loads: use-after-free is a verifier structural error),
//!   `sync.freeze` (the frozen token is never invalidated and never
//!   consumable), token-threaded `rc.dup`/`rc.drop`, and `stack.alloc`
//!   (one-slot regions: stack provenance, the promotion landing
//!   pad). Only `sync.transfer` and `eu.*` stay reserved.
//! - **The unsigned decision** (recorded in [`ops`]): one integer type
//!   per width; the checked family grows `uadd.chk`/`usub.chk`/
//!   `umul.chk`/`udiv.chk`/`urem.chk` — signedness is an op property.
//! - **Pointer-shaped `mut`**: a `mut` param lowers to (ptr, `mem.rK`
//!   token) with FORMAL regions bound per call site (verified
//!   substitution); `mut` args spill to `stack.alloc` slots and
//!   reload. By-value aggregates (`agg.make`/`agg.get`) carry
//!   structs/tuples; `region`/`in`/`freeze` sugar lowers to the ops.
//! - **Facts translation** (the c04 handoff): `excl.mut` entry facts
//!   (pairwise noalias + deref), `excl.field` noalias between spilled
//!   call-site slots, op-derived `region`/`deref` facts on
//!   allocations, `frozen` citing its `sync.freeze` point, and `range`
//!   postconditions on checked remainders (X3's claw-back) — every
//!   one held to its justification by the verifier (D2): region-fact
//!   forgery, deref overclaims, stale-token reads (token order), dual
//!   token roots, and frozen-token consumption are rejection classes.
//!
//! Error-union and control lowering came next; unsafe-tier WIR ops
//! (`ptr.assume_prov`/`assume.noalias`/`prov.retag`) were deferred out
//! of the memory lowering — recorded in the campaign closeout.

pub mod build;
pub mod ct;
pub mod debug;
pub mod entity;
pub mod facts;
pub mod hash;
pub mod ir;
pub mod lower;
pub mod midend;
pub mod ops;
pub mod parse;
pub mod peephole_rules;
pub mod print;
pub mod profile;
pub mod types;
pub mod verify;

pub use build::{Const, FuncBuilder, InsOut, Stats, Var};

/// wolf-lang#564 (`[mem.unsafe.volatile]`): the volatile intrinsics. A volatile
/// access is a token-threaded `call` to one of these names, never a
/// `load`/`store` opcode, so every mid-end pass treats it as the opaque
/// effect it is; the backends expand it in place to one aligned access
/// of the width and import no symbol. No user function can collide:
/// a wolf identifier has no dots, and module functions mangle.
pub const VOLATILE_PREFIX: &str = "wolf.volatile.";

/// The (load, store) intrinsic names for a pointee of `size` bytes.
pub fn volatile_intrinsics(size: u64) -> Option<(&'static str, &'static str)> {
    Some(match size {
        1 => ("wolf.volatile.load.i8", "wolf.volatile.store.i8"),
        2 => ("wolf.volatile.load.i16", "wolf.volatile.store.i16"),
        4 => ("wolf.volatile.load.i32", "wolf.volatile.store.i32"),
        8 => ("wolf.volatile.load.i64", "wolf.volatile.store.i64"),
        _ => return None,
    })
}

/// What a backend needs from a callee name: `Some((is_store, width in
/// bytes))` for a volatile intrinsic, `None` for any other callee.
pub fn volatile_intrinsic(name: &str) -> Option<(bool, u32)> {
    let rest = name.strip_prefix(VOLATILE_PREFIX)?;
    let (store, ty) = if let Some(t) = rest.strip_prefix("load.") {
        (false, t)
    } else {
        (true, rest.strip_prefix("store.")?)
    };
    let width = match ty {
        "i8" => 1,
        "i16" => 2,
        "i32" => 4,
        "i64" => 8,
        _ => return None,
    };
    Some((store, width))
}

/// wolf-lang#593 (`[conc.mm.atomic.raw]`, `[conc.mm.fence]`): the atomic and
/// fence intrinsics, in wolf-lang#564's shape. An atomic operation is a
/// token-threaded `call` to `wolf.atomic.<op>.i<bits>.<order>` (a CAS
/// carries its failure order too: `….<success>.<failure>`), a fence a
/// call to `wolf.fence.<order>`; every mid-end pass treats the call as
/// the opaque effect it is, and the backends expand it in place to the
/// instruction(s) — nothing is imported. The order travels in the name
/// because it is a compile-time mark (`[conc.mm.atomic.order]`).
pub const ATOMIC_PREFIX: &str = "wolf.atomic.";
pub const FENCE_PREFIX: &str = "wolf.fence.";

pub use wolf_ast::atomic::{AtomicOp, Order};

/// One decoded atomic intrinsic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicIntrinsic {
    pub op: AtomicOp,
    /// The access width in bytes (1, 2, 4, 8).
    pub width: u32,
    pub order: Order,
    /// A CAS's failure order; `None` for every other operation.
    pub failure: Option<Order>,
}

impl AtomicIntrinsic {
    /// The intrinsic's callee name.
    pub fn name(&self) -> String {
        let mut n = format!(
            "{ATOMIC_PREFIX}{}.i{}.{}",
            self.op.short(),
            self.width * 8,
            self.order.mark()
        );
        if let Some(f) = self.failure {
            n.push('.');
            n.push_str(f.mark());
        }
        n
    }
}

/// Decode an atomic intrinsic's callee name; `None` for any other.
pub fn atomic_intrinsic(name: &str) -> Option<AtomicIntrinsic> {
    let rest = name.strip_prefix(ATOMIC_PREFIX)?;
    let mut parts = rest.split('.');
    let op = AtomicOp::from_short(parts.next()?)?;
    let width = match parts.next()? {
        "i8" => 1,
        "i16" => 2,
        "i32" => 4,
        "i64" => 8,
        _ => return None,
    };
    let order = Order::from_mark(parts.next()?)?;
    let failure = match parts.next() {
        Some(f) => Some(Order::from_mark(f)?),
        None => None,
    };
    if parts.next().is_some() || failure.is_some() != (op == AtomicOp::Cas) {
        return None;
    }
    Some(AtomicIntrinsic {
        op,
        width,
        order,
        failure,
    })
}

/// The fence intrinsic's callee name for `o`.
pub fn fence_intrinsic_name(o: Order) -> String {
    format!("{FENCE_PREFIX}{}", o.mark())
}

/// Decode a fence intrinsic's callee name; `None` for any other.
pub fn fence_intrinsic(name: &str) -> Option<Order> {
    Order::from_mark(name.strip_prefix(FENCE_PREFIX)?)
}

pub use ct::{CtSink, CtViolation, check_module as ct_check_module};
pub use facts::{DerefSize, FactData, FactId, FactKind, Just, Theorem};
pub use hash::sha256_hex;
pub use ir::{
    Aux, Block, BlockCall, CtContract, DataDecl, ExtFunc, ExtFuncData, FuncId, Function, Inst,
    InstData, Mode, Module, Param, SigData, SigId, Value, ValueData, ValueDef,
};
pub use lower::{
    Build, SurveyReason, lower_package, lower_package_survey, lower_package_with_assertion_details,
    lower_package_with_facts,
};
pub use ops::{FloatCc, IntCc, Opcode};
pub use parse::{ParseError, parse_module};
pub use print::{block_order, print_module, print_selected, print_statics};
pub use profile::{Profile, ProfileError, WPROF_VERSION};
pub use types::{RegionId, TypeData, TypeId, TypeInterner};
pub use verify::{
    ErrClass, Invalidation, PassCtx, VerifyError, run_pass, verify_function, verify_module,
};

#[cfg(test)]
mod atomic_intrinsic_tests {
    use super::*;

    #[test]
    fn every_intrinsic_round_trips() {
        for op in AtomicOp::ALL {
            for width in [1, 2, 4, 8] {
                for order in Order::ALL {
                    let failure = (op == AtomicOp::Cas).then_some(Order::Relaxed);
                    let i = AtomicIntrinsic {
                        op,
                        width,
                        order,
                        failure,
                    };
                    assert_eq!(atomic_intrinsic(&i.name()), Some(i), "{}", i.name());
                }
            }
        }
        for o in Order::ALL {
            assert_eq!(fence_intrinsic(&fence_intrinsic_name(o)), Some(o));
        }
        assert_eq!(atomic_intrinsic("wolf.atomic.cas.i64.seq_cst"), None);
        assert_eq!(
            atomic_intrinsic("wolf.atomic.add.i64.seq_cst.relaxed"),
            None
        );
        assert_eq!(atomic_intrinsic("wolf.volatile.load.i8"), None);
    }
}
