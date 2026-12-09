//! ABI lowering v0 (`6bfff9a`) — the backend-INDEPENDENT call-boundary
//! contract, done once (QBE's lesson, report 04: ABI lowering belongs
//! in the backend layer). `wolf_codegen_clif` executes these plans
//! mechanically today; the owned Tier-F backend (c12) consumes the
//! same plans verbatim. No ABI knowledge may live inside a backend
//! crate beyond plan execution.
//!
//! # The two conventions
//!
//! **`wolf-abi-3`** ([`Conv::Wolf`], spec/04 `[abi.native]`) — the
//! internal convention, versioned and unstable
//! ([`CONVENTION_VERSION`]). v0 is deliberately conservative: SysV-
//! shaped register usage (so Cranelift can express it) plus the
//! wolf-specific rules that must be stable now:
//!
//! - **Internal symbols are mangled** ([`crate::mangle`], which folds
//!   [`CONVENTION_VERSION`] into its hash): nothing links across the C
//!   membrane by accident — the membrane is nominal, not conventional.
//!   Changing the convention version changes every symbol, so stale
//!   objects fail to link rather than silently miscompiling (D7).
//! - **By-value aggregates ≤ 2 eightbytes scalarize into registers**
//!   regardless of C classification corner cases — internal layout
//!   owes C nothing (`[abi.native.layout]`). Larger aggregates
//!   pass by reference (params) or through a caller-allocated out-slot
//!   (results). The out-slot pointer is a PLAIN trailing parameter —
//!   not C's `sret` (no pointer-returned-in-`%rax` obligation).
//! - **Error unions** (`[abi.err.repr]`): the discriminant rides
//!   the FIRST INTEGER return register whenever the union returns —
//!   in registers when the whole union fits two eightbytes
//!   ([`RetPass::Split`], tag first: the layout puts it at offset 0),
//!   else out-slot with the discriminant alone in a register
//!   ([`RetPass::Sret`] `disc_in_reg: true`). Either way `?` is a
//!   compare-and-branch on a register value — never a memory reload,
//!   never a landing pad.
//! - **Mode-carrying parameters** at the boundary (the table,
//!   realized in WIR sigs before this module ever runs): `mut` = one
//!   pointer + one region token (the token erases here —
//!   [`ParamPass::Token`]); `take` and read/`val` pass by value under
//!   the rules above.
//! - **No shadow space, no unwind tables, ever** (`[abi.native.
//!   nounwind]`): every control transfer is a call, return, branch, or
//!   trap.
//!
//! **C SysV x86-64** ([`Conv::C`], spec/04 `[abi.c]`, psABI +
//! qbe/doc/abi.txt) — the membrane convention for `extern "c"` imports
//! and `export`ed wolf functions. Classification is INTEGER/SSE/MEMORY
//! over eightbytes with the recursive two-eightbyte merge; > 2
//! eightbytes ⇒ MEMORY ([`ParamPass::Memory`]: byval stack argument;
//! [`RetPass::Sret`]: true C sret — pointer in `%rdi`, returned in
//! `%rax`). WIR aggregate layout is natural/C-like (`super::layout`),
//! so no unaligned-field ⇒ MEMORY demotions arise in v0's type
//! universe; `repr(c)`-specific layouts (packed, bitfields) are the
//! importer campaign's (c10), and bitfields are a compile error until
//! then (report 06 §8).
//!
//! # Per-target seam (c13)
//!
//! The module boundary IS the c13 seam ([`CTarget`]). Implemented:
//! - **sysv-x64** (linux/freebsd x86-64): the `6bfff9a` classification
//!   above.
//! - **apple-arm64** (macOS aarch64, `7a77edd`): AAPCS64 with the Apple
//!   deltas — 8 GP + 8 FP argument registers; composites ≤ 16 bytes
//!   in GP registers; HFAs (1–4 same-type float members) in FP
//!   registers member-wise, exempt from the 16-byte cap; larger
//!   composites indirect (pointer to a caller-owned copy, never
//!   byval); `x8` sret not drawn from the argument eight; argument
//!   packing (stack args at natural alignment) executed by
//!   cranelift's `AppleAarch64` convention. Register-exhaustion
//!   corners a backend cannot express are refusal-by-shape
//!   ([`SigPlan::refusals`]) — loud, never silently wrong. `char`
//!   signedness and varargs deltas stay c10's (varargs refused).
//!
//! Still documented stubs, per report 06's ABI table:
//! - **aapcs64** (linux aarch64): apple-arm64 minus the packing rule
//!   and with C.8's even-register alignment — ~80% shared with the
//!   `7a77edd` plan (the follow-on files against the `7a77edd` contract).
//! - **win64** (windows x86-64; BRING-UP contract at wolf-lang#207,
//!   [`CTarget::Win64`]): scalars and pointers direct — the 4 register
//!   slots shared across GP/XMM and the shadow space for C calls
//!   (never for wolf-native — `[abi.native.call]`) are cranelift's
//!   `WindowsFastcall`; aggregates by value (bits-in-register at
//!   1/2/4/8 bytes, by reference otherwise) are refusal-by-shape
//!   until the wolf-lang#207 and #218 campaign lands them against cl.exe.
//!
//! # Reserved divergence room (spec/04 `[abi.native.unstable]`)
//!
//! Documented so Tier-F/Tier-R can cash these in without a design
//! round: multi-value returns beyond two registers, callee-save
//! retuning per target contract file (`[abi.native.call]`), niche-
//! packed passing (`[abi.native.niche]`), and variadic *calls* through
//! the membrane (`%al` = SSE-count; inexpressible in Cranelift, so the
//! debug tier refuses them honestly — c10 owns the surface anyway).
//!
//! # What cannot cross the membrane
//!
//! Error unions are not `repr(c)`-expressible: an `export`ed `!T`
//! function is a front-end error (E1201 with a flatten fix-it,
//! `[abi.err.row]`) — [`plan_sig`] with [`Conv::C`] over an eu
//! signature is therefore a caller bug and panics in debug builds.

pub mod variadic;

use wolf_wir::ir::SigData;
use wolf_wir::types::{TypeData, TypeId, TypeInterner};

use crate::layout;

/// The wolf-native convention version. Part of every mangled symbol's
/// hash ([`crate::mangle`]): bumping it invalidates every previously
/// compiled object at link grain — caches rebuild, nothing silently
/// miscompiles (D7). The `0a68e8c` driver additionally folds this string
/// into its rebuild keys; until then the wolfi interface hash pins the
/// toolchain version, which can only change together with this one.
///
/// History: `wolf-abi-0` was `6bfff9a`'s initial version. `8a5747d` bumped to
/// `wolf-abi-1` when the mangling scheme changed to fold the full
/// module path into every symbol (issue #26) — a mangling change IS a
/// symbol-contract change, and the `6bfff9a` rule says any such change must
/// invalidate stale objects at link grain rather than let two schemes
/// coexist in one link. `7a77edd` bumped to `wolf-abi-2` when the plan
/// became per-target (macOS/aarch64 joins; `[abi.c.targets]`): the
/// convention now carries target-dependent lowering, so objects from
/// different toolchain pins must refuse to link rather than meet a
/// plan they were not compiled under (the D7 letter). wolf-lang#1177
/// bumped to `wolf-abi-3` with the 32-byte `List` header: compiled code
/// reads the header's region at a new offset and hands the runtime the
/// element size, so objects from before it must not link with objects
/// from after it.
pub const CONVENTION_VERSION: &str = "wolf-abi-3";

/// Which convention a signature crosses under.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conv {
    /// `wolf-abi-3`: internal calls (mangled symbols).
    Wolf,
    /// The platform C convention — SysV on x86-64 linux, Apple-arm64
    /// (AAPCS64 + Apple deltas) on macOS aarch64 ([`CTarget`]) — the
    /// explicit membrane (`extern "c"` / `export`).
    C,
}

/// The per-target C lowering contract a plan executes against
/// (spec/04 `[abi.c.targets]`; the c13 seam this module's doc
/// promised, first cashed at `7a77edd`). The WOLF plan is target-uniform —
/// both sides of an internal call come from this compiler — so the
/// target only steers [`Conv::C`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CTarget {
    /// SysV AMD64 classification (linux/freebsd x86-64) — the `6bfff9a`
    /// implementation.
    SysvX64,
    /// AAPCS64 with the Apple deltas (macOS aarch64), `7a77edd`: 8 GP + 8
    /// FP argument registers; composites ≤ 16 bytes in GP registers;
    /// HFAs (1–4 same-type float members) in FP registers, one per
    /// member, even past 16 bytes; larger composites INDIRECT (a
    /// pointer to a caller-owned copy — never SysV's byval stack);
    /// the `x8` indirect-result register NOT drawn from the argument
    /// eight. Apple's argument-packing rule (stack arguments at
    /// natural alignment, not 8-byte slots) is executed by
    /// cranelift's `AppleAarch64` convention underneath the plan.
    AppleArm64,
    /// The MSVC x64 convention (windows x86-64), wolf-lang#207's BRING-UP
    /// contract: scalars and pointers cross directly — the four
    /// position-indexed slots (RCX/RDX/R8/R9 ⊕ XMM0–XMM3) and the
    /// caller's 32-byte shadow space are executed by cranelift's
    /// `WindowsFastcall` convention underneath the plan. Aggregates
    /// by value are REFUSED BY SHAPE at this bring-up (win64 passes
    /// 1/2/4/8-byte composites as their bits in a register and every
    /// other size by pointer to a caller-owned copy, returns beyond
    /// 8 bytes via a hidden pointer): that lowering lands with the
    /// wolf-lang#207 and #218 campaign's cl.exe differential, never as a plan
    /// guessed here and executed silently.
    Win64,
}

/// Register class of one eightbyte (SysV vocabulary; wolf-native v0
/// reuses it deliberately — `[abi.native.call]`'s divergence room is
/// reserved, not spent).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RegClass {
    Int,
    Sse,
}

/// One eightbyte of a scalarized aggregate: where its bytes live in
/// the value's layout, which register class carries it, and how many
/// of its bytes are meaningful (trailing eightbytes of odd-sized
/// aggregates carry fewer than 8; bytes beyond `bytes` are undefined
/// in the register, exactly like C).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unit {
    pub offset: u32,
    pub class: RegClass,
    pub bytes: u8,
}

/// How one parameter position crosses the boundary.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ParamPass {
    /// Effect token: erased, crosses as nothing.
    Token,
    /// One scalar, directly in its class register (or the stack once
    /// registers exhaust — the register/stack split is the executing
    /// backend's, per target).
    Direct(TypeId),
    /// Aggregate scalarized into ≤ 2 eightbyte units.
    Split(Vec<Unit>),
    /// Aggregate in memory: `Conv::Wolf` passes a pointer to it;
    /// `Conv::C` passes it byval on the stack (psABI MEMORY class).
    Memory,
}

/// How one result position crosses the boundary.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RetPass {
    /// Effect token: erased.
    Token,
    /// One scalar in its class return register.
    Direct(TypeId),
    /// Aggregate in ≤ 2 return registers (eu: tag is unit 0 — the
    /// discriminant IS in the first INTEGER return register).
    Split(Vec<Unit>),
    /// Caller-allocated out-slot. `Conv::C`: true sret (pointer in
    /// `%rdi`, returned in `%rax`). `Conv::Wolf`: a plain trailing
    /// pointer parameter; `disc_in_reg` additionally returns the
    /// error-union discriminant as an `i64` in the first INTEGER
    /// return register (`[abi.err.repr]`'s big-payload case).
    Sret { disc_in_reg: bool },
}

/// The complete plan for one signature under one convention.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SigPlan {
    pub conv: Conv,
    pub params: Vec<ParamPass>,
    pub rets: Vec<RetPass>,
    /// Shapes this target's contract reaches but the executing
    /// backend cannot express — refusal-by-shape, NEVER a silently
    /// wrong lowering (`7a77edd`'s HFA-exhaustion clause). Empty on every
    /// plan the backends execute; a backend seeing an entry refuses
    /// the whole signature by name.
    pub refusals: Vec<String>,
}

impl SigPlan {
    /// Does any result use an out-slot?
    pub fn has_sret(&self) -> bool {
        self.rets.iter().any(|r| matches!(r, RetPass::Sret { .. }))
    }
}

/// Scalar register class of a non-aggregate, non-token type.
fn scalar_class(types: &TypeInterner, ty: TypeId) -> Option<RegClass> {
    Some(match types.get(ty) {
        TypeData::I8
        | TypeData::I16
        | TypeData::I32
        | TypeData::I64
        | TypeData::Bool
        | TypeData::Ptr => RegClass::Int,
        TypeData::F32 | TypeData::F64 => RegClass::Sse,
        TypeData::Mem(_)
        | TypeData::Io
        | TypeData::Agg(_)
        | TypeData::Eu { .. }
        | TypeData::Union(_) => return None,
    })
}

fn is_agg(types: &TypeInterner, ty: TypeId) -> bool {
    matches!(
        types.get(ty),
        TypeData::Agg(_) | TypeData::Eu { .. } | TypeData::Union(_)
    )
}

/// Recursively record every scalar leaf's `(offset, class, size)`.
fn scalar_leaves(types: &TypeInterner, ty: TypeId, base: u32, out: &mut Vec<(u32, RegClass, u32)>) {
    let fields: Vec<TypeId> = match types.get(ty) {
        TypeData::Agg(fs) => fs.clone(),
        TypeData::Eu { .. } => layout::eu_fields(types, ty),
        // wolf-lang#870: a union slot is one INTEGER leaf of its whole size —
        // its bytes may hold any member (a float among them), so the
        // eightbytes it covers are integer units, moved as bits.
        TypeData::Union(_) => {
            let size = layout::layout_of(types, ty).expect("union layout").size;
            out.push((base, RegClass::Int, size));
            return;
        }
        _ => {
            if let Some(class) = scalar_class(types, ty) {
                let size = layout::layout_of(types, ty).expect("scalar layout").size;
                out.push((base, class, size));
            }
            return;
        }
    };
    let offs = layout::field_offsets(types, &fields).expect("aggregate layout");
    for (f, off) in fields.iter().zip(offs) {
        scalar_leaves(types, *f, base + off, out);
    }
}

/// SysV-style eightbyte classification of an aggregate/eu type:
/// `Some(units)` when it fits two eightbytes (fields merged per
/// eightbyte — any INTEGER makes the eightbyte INTEGER, all-SSE stays
/// SSE), `None` for MEMORY (> 2 eightbytes). Also the wolf-native
/// scalarization shape — v0 reuses the classification wholesale
/// (divergence room reserved, not spent).
pub fn classify_units(types: &TypeInterner, ty: TypeId) -> Option<Vec<Unit>> {
    let size = layout::layout_of(types, ty)?.size;
    if size > 16 {
        return None;
    }
    let mut leaves = Vec::new();
    scalar_leaves(types, ty, 0, &mut leaves);
    let n_units = size.div_ceil(8).max(1) as usize;
    let mut units = Vec::with_capacity(n_units);
    for i in 0..n_units as u32 {
        let lo = i * 8;
        let hi = lo + 8;
        let mut class = None;
        let mut covered = 0u32;
        for &(off, c, sz) in &leaves {
            if off >= hi || off + sz <= lo {
                continue;
            }
            class = Some(match (class, c) {
                (None, c) | (Some(RegClass::Sse), c) => c,
                (Some(RegClass::Int), _) => RegClass::Int,
            });
            covered = covered.max((off + sz).min(hi) - lo);
        }
        // An eightbyte no field covers (padding only) is INTEGER; it
        // can only arise interior to a two-eightbyte aggregate.
        units.push(Unit {
            offset: lo,
            class: class.unwrap_or(RegClass::Int),
            bytes: covered.max(1) as u8,
        });
    }
    Some(units)
}

/// AAPCS64 HFA detection (`[abi.c.targets]`, `7a77edd`): a Homogeneous
/// Floating-point Aggregate — every scalar leaf the SAME float type,
/// 1 to 4 of them, packed back-to-back (same-type floats under
/// natural layout always are) — passes/returns in FP registers, one
/// per member, EXEMPT from the 16-byte composite cap ({f64 × 4} rides
/// v0–v3). `Some(units)` with one Sse unit per member, else `None`.
/// (HVAs — vector members — cannot be spelled in the v0 type
/// universe; nothing to detect.)
fn hfa_units(types: &TypeInterner, ty: TypeId) -> Option<Vec<Unit>> {
    let mut leaves = Vec::new();
    scalar_leaves(types, ty, 0, &mut leaves);
    if leaves.is_empty() || leaves.len() > 4 {
        return None;
    }
    let (_, c0, size) = leaves[0];
    if c0 != RegClass::Sse {
        return None;
    }
    let homogeneous = leaves
        .iter()
        .enumerate()
        .all(|(i, &(off, c, sz))| c == RegClass::Sse && sz == size && off == i as u32 * size);
    if !homogeneous {
        return None;
    }
    // The aggregate's own size must be exactly the members' (no
    // trailing padding — true for same-type float members, asserted
    // rather than assumed).
    if layout::layout_of(types, ty)?.size != leaves.len() as u32 * size {
        return None;
    }
    Some(
        leaves
            .iter()
            .map(|&(off, _, sz)| Unit {
                offset: off,
                class: RegClass::Sse,
                bytes: sz as u8,
            })
            .collect(),
    )
}

/// [`classify_units`] with every unit forced INTEGER — the AAPCS64
/// rule for a non-HFA composite ≤ 16 bytes: the WHOLE thing rides GP
/// registers, float fields included (contrast SysV's per-eightbyte
/// SSE classification).
fn gp_units(types: &TypeInterner, ty: TypeId) -> Option<Vec<Unit>> {
    Some(
        classify_units(types, ty)?
            .into_iter()
            .map(|u| Unit {
                class: RegClass::Int,
                ..u
            })
            .collect(),
    )
}

/// The [`Conv::C`] plan for [`CTarget::AppleArm64`] (`[abi.c.targets]`
/// Apple-arm64, `7a77edd`). Register budget: 8 GP + 8 FP; `x8` (the
/// indirect-result register) is NOT drawn from the argument eight, so
/// an sret consumes nothing here (the SysV `%rdi` delta). Composites:
/// HFA → FP registers (member-wise); ≤ 16 bytes → GP registers;
/// larger → INDIRECT (a pointer to a caller-owned copy — AAPCS64
/// B.4, not SysV byval). The exhaustion corners — a composite whose
/// registers are spent goes to the stack AS A WHOLE under C, a shape
/// cranelift's arm64 surface cannot express — are refusal-by-shape:
/// recorded in [`SigPlan::refusals`], loud at the backend, never
/// silently wrong.
fn plan_sig_c_arm64(types: &TypeInterner, sig: &SigData) -> SigPlan {
    let mut refusals = Vec::new();
    let rets: Vec<RetPass> = sig
        .results
        .iter()
        .map(|&r| {
            if types.is_token(r) {
                RetPass::Token
            } else if is_agg(types, r) {
                debug_assert!(
                    !matches!(types.get(r), TypeData::Eu { .. }),
                    "error unions never cross the C membrane (E1201)"
                );
                if let Some(units) = hfa_units(types, r) {
                    // v0–v3: cranelift returns up to 8 per class.
                    RetPass::Split(units)
                } else if let Some(units) = gp_units(types, r) {
                    // x0/x1.
                    RetPass::Split(units)
                } else {
                    // Memory via x8 (StructReturn — no GP argument
                    // register consumed).
                    RetPass::Sret {
                        disc_in_reg: matches!(types.get(r), TypeData::Eu { .. }),
                    }
                }
            } else {
                RetPass::Direct(r)
            }
        })
        .collect();
    let mut gp_left: i32 = 8;
    let mut fp_left: i32 = 8;
    let params = sig
        .params
        .iter()
        .map(|p| {
            if types.is_token(p.ty) {
                return ParamPass::Token;
            }
            if is_agg(types, p.ty) {
                debug_assert!(
                    !matches!(types.get(p.ty), TypeData::Eu { .. }),
                    "error unions never cross the C membrane (E1201)"
                );
                if let Some(units) = hfa_units(types, p.ty) {
                    let n = units.len() as i32;
                    if n <= fp_left {
                        fp_left -= n;
                        return ParamPass::Split(units);
                    }
                    // C copies the whole HFA to the stack once FP
                    // registers are spent; inexpressible here — the
                    // named refusal-by-shape (witnessed in tests).
                    refusals.push(format!(
                        "an HFA argument past FP-register exhaustion \
                         ({n} float member(s), {fp_left} register(s) left) — \
                         AAPCS64 stacks the whole aggregate, which this \
                         backend cannot express (s59 named refusal)"
                    ));
                    return ParamPass::Memory;
                }
                if let Some(units) = gp_units(types, p.ty) {
                    let n = units.len() as i32;
                    if n <= gp_left {
                        gp_left -= n;
                        return ParamPass::Split(units);
                    }
                    refusals.push(format!(
                        "a composite argument past GP-register exhaustion \
                         ({n} eightbyte(s), {gp_left} register(s) left) — \
                         AAPCS64 stacks the whole aggregate, which this \
                         backend cannot express (s59 named refusal)"
                    ));
                    return ParamPass::Memory;
                }
                // > 16 bytes, non-HFA: indirect — the pointer is an
                // ordinary GP scalar (stack-spilled like one when the
                // registers are gone, which matches C).
                gp_left -= 1;
                return ParamPass::Memory;
            }
            match scalar_class(types, p.ty) {
                Some(RegClass::Int) => gp_left -= 1,
                Some(RegClass::Sse) => fp_left -= 1,
                None => {}
            }
            ParamPass::Direct(p.ty)
        })
        .collect();
    SigPlan {
        conv: Conv::C,
        params,
        rets,
        refusals,
    }
}

/// Plan one signature under one convention for one C target. Tokens
/// erase; scalars pass direct; aggregates split or go to memory per
/// the module contract. `target` steers [`Conv::C`] only — the wolf
/// plan is target-uniform (both sides of an internal call come from
/// this compiler; cranelift's default convention carries the units
/// consistently on either host).
///
/// Panics (debug builds) when an error union meets [`Conv::C`]: rows
/// never cross the membrane (`[abi.err.row]` — the front end rejects
/// with E1201 before any backend runs).
pub fn plan_sig(types: &TypeInterner, sig: &SigData, conv: Conv, target: CTarget) -> SigPlan {
    match (conv, target) {
        (Conv::C, CTarget::AppleArm64) => plan_sig_c_arm64(types, sig),
        (Conv::C, CTarget::Win64) => plan_sig_c_win64(types, sig),
        _ => plan_sig_sysv(types, sig, conv),
    }
}

/// The [`Conv::C`] plan for [`CTarget::Win64`] (`[abi.c.targets]`
/// win64, the wolf-lang#207 bring-up). Scalars and pointers pass direct — the
/// slot assignment and shadow space are cranelift's `WindowsFastcall`
/// business, not the plan's. Every aggregate crossing by value, in
/// either direction, is refusal-by-shape ([`SigPlan::refusals`]):
/// loud at the backend, never a SysV split executed under a
/// convention that wants bits-in-a-register or a pointer instead.
/// The rt symbol contract is scalar/pointer-only, so compiled wolf
/// programs never meet the refusal; hand-declared `extern "c"`
/// signatures with composites do, by name.
fn plan_sig_c_win64(types: &TypeInterner, sig: &SigData) -> SigPlan {
    let mut refusals = Vec::new();
    let rets: Vec<RetPass> = sig
        .results
        .iter()
        .map(|&r| {
            if types.is_token(r) {
                RetPass::Token
            } else if is_agg(types, r) {
                let size = layout::layout_of(types, r).map_or(0, |l| l.size);
                refusals.push(format!(
                    "win64 C membrane: an aggregate result by value ({size} bytes) is not \
                     lowered at the s60a bring-up — scalars and pointers only (the MSVC x64 \
                     aggregate rules land with the s60 campaign)"
                ));
                RetPass::Sret { disc_in_reg: false }
            } else {
                RetPass::Direct(r)
            }
        })
        .collect();
    let params = sig
        .params
        .iter()
        .map(|p| {
            if types.is_token(p.ty) {
                ParamPass::Token
            } else if is_agg(types, p.ty) {
                let size = layout::layout_of(types, p.ty).map_or(0, |l| l.size);
                refusals.push(format!(
                    "win64 C membrane: an aggregate parameter by value ({size} bytes) is not \
                     lowered at the s60a bring-up — scalars and pointers only (the MSVC x64 \
                     aggregate rules land with the s60 campaign)"
                ));
                ParamPass::Memory
            } else {
                ParamPass::Direct(p.ty)
            }
        })
        .collect();
    SigPlan {
        conv: Conv::C,
        params,
        rets,
        refusals,
    }
}

/// The `6bfff9a` plan: wolf-abi (any target) and SysV x86-64 C.
fn plan_sig_sysv(types: &TypeInterner, sig: &SigData, conv: Conv) -> SigPlan {
    let plan_agg = |ty: TypeId| -> Option<Vec<Unit>> {
        if conv == Conv::C {
            debug_assert!(
                !matches!(types.get(ty), TypeData::Eu { .. }),
                "error unions never cross the C membrane (E1201)"
            );
        }
        classify_units(types, ty)
    };
    let rets: Vec<RetPass> = sig
        .results
        .iter()
        .map(|&r| {
            if types.is_token(r) {
                RetPass::Token
            } else if is_agg(types, r) {
                // Split returns always fit: ≤ 2 units per class never
                // exceed the two INTEGER + two SSE return registers.
                match plan_agg(r) {
                    Some(units) => RetPass::Split(units),
                    None => RetPass::Sret {
                        disc_in_reg: matches!(types.get(r), TypeData::Eu { .. }),
                    },
                }
            } else {
                RetPass::Direct(r)
            }
        })
        .collect();
    // psABI argument-register accounting (`Conv::C` only): when an
    // aggregate's units no longer ALL fit in registers, the aggregate
    // reverts WHOLESALE to memory — never one eightbyte in a register
    // and one on the stack (QBE's "don't think in pushes" table).
    // Scalars need no accounting: an exhausted scalar spills to the
    // stack identically either way. wolf-abi-3 deliberately skips the
    // demotion (internal layout owes C nothing — the executing
    // backend's splitting IS the convention there).
    let mut int_left: i32 = if conv == Conv::C {
        // A C sret pointer consumes `%rdi` before any argument.
        6 - rets
            .iter()
            .filter(|r| matches!(r, RetPass::Sret { .. }))
            .count() as i32
    } else {
        i32::MAX
    };
    let mut sse_left: i32 = if conv == Conv::C { 8 } else { i32::MAX };
    let params = sig
        .params
        .iter()
        .map(|p| {
            if types.is_token(p.ty) {
                ParamPass::Token
            } else if is_agg(types, p.ty) {
                match plan_agg(p.ty) {
                    Some(units) => {
                        let ints = units.iter().filter(|u| u.class == RegClass::Int).count() as i32;
                        let sses = units.iter().filter(|u| u.class == RegClass::Sse).count() as i32;
                        if ints <= int_left && sses <= sse_left {
                            int_left -= ints;
                            sse_left -= sses;
                            ParamPass::Split(units)
                        } else {
                            ParamPass::Memory
                        }
                    }
                    None => ParamPass::Memory,
                }
            } else {
                match scalar_class(types, p.ty) {
                    Some(RegClass::Int) => int_left = (int_left - 1).max(0),
                    Some(RegClass::Sse) => sse_left = (sse_left - 1).max(0),
                    None => {}
                }
                ParamPass::Direct(p.ty)
            }
        })
        .collect();
    SigPlan {
        conv,
        params,
        rets,
        refusals: Vec::new(),
    }
}

/// A WIR callee in the `c.` namespace → its unmangled C symbol. The
/// lowerer emits two kinds: the modelled five of `import c` (the
/// oracle's set — native truth since `6bfff9a`) and, since wolf-lang#549
/// (`[abi.c.import]`, wolf-lang#521), every bodyless `extern "c" fn`
/// the program declares, under its declared prototype. The namespace
/// IS the membrane: a name without `c.`, or one that is not a C
/// identifier, is never a C symbol.
pub fn c_import_symbol(callee: &str) -> Option<&str> {
    let name = callee.strip_prefix("c.")?;
    let mut chars = name.chars();
    let head = chars.next()?;
    ((head.is_ascii_alphabetic() || head == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some(name)
}

/// [`c_import_symbol`], asked of a whole module: a callee the module
/// DEFINES as a wolf function is never a C import, whatever its
/// spelling (wolf-lang#620). WIR names are module-path qualified
/// (`[abi.c.export]`'s neighbour, `8a5747d`), so a function `go` in a
/// module whose path is `c` — a child directory `c/`, or a dependency
/// under the alias `c` — is `c.go`, the membrane's own spelling. Both
/// backends ask this before the membrane, and lowering refuses the one
/// program that would need both readings of one name (an imported C
/// function and a module-`c` function sharing it).
pub fn c_import_symbol_in<'a>(m: &wolf_wir::ir::Module, callee: &'a str) -> Option<&'a str> {
    let sym = c_import_symbol(callee)?;
    (!m.funcs.values().any(|f| f.name == callee)).then_some(sym)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wolf_wir::ir::{Module, Param};
    use wolf_wir::types;

    /// wolf-lang#1185: the spec's `[abi.native.unstable]` names the native
    /// convention's version string, and it must be the one this compiler
    /// folds into every mangled symbol.
    #[test]
    fn the_spec_names_the_convention_version_the_compiler_mangles_with() {
        let spec = include_str!("../../../spec/04-abi.md");
        let at = spec
            .find("`[abi.native.unstable]`")
            .expect("spec/04-abi.md has [abi.native.unstable]");
        let clause = &spec[at..at + spec[at..].find("\n- ").unwrap_or(spec.len() - at)];
        let named = clause
            .split('`')
            .find(|w| w.starts_with("wolf-abi-"))
            .expect("[abi.native.unstable] names a wolf-abi version");
        assert_eq!(
            named, CONVENTION_VERSION,
            "spec/04-abi.md [abi.native.unstable]"
        );
    }

    #[test]
    fn scalars_pass_direct_and_tokens_erase() {
        let mut m = Module::new();
        let io = types::IO;
        let sig = m.make_sig(
            vec![
                Param::val(types::I32),
                Param::val(io),
                Param::val(types::F64),
            ],
            vec![types::I64],
        );
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::SysvX64);
        assert_eq!(
            plan.params,
            vec![
                ParamPass::Direct(types::I32),
                ParamPass::Token,
                ParamPass::Direct(types::F64),
            ]
        );
        assert_eq!(plan.rets, vec![RetPass::Direct(types::I64)]);
        assert!(!plan.has_sret());
    }

    #[test]
    fn small_aggregates_scalarize_with_sysv_classes() {
        let mut m = Module::new();
        // {i32, i32}: one INTEGER eightbyte.
        let ii = m.types.intern(TypeData::Agg(vec![types::I32, types::I32]));
        assert_eq!(
            classify_units(&m.types, ii),
            Some(vec![Unit {
                offset: 0,
                class: RegClass::Int,
                bytes: 8
            }])
        );
        // {f32, f32}: one SSE eightbyte.
        let ff = m.types.intern(TypeData::Agg(vec![types::F32, types::F32]));
        assert_eq!(
            classify_units(&m.types, ff),
            Some(vec![Unit {
                offset: 0,
                class: RegClass::Sse,
                bytes: 8
            }])
        );
        // {f64, i64}: SSE then INTEGER.
        let fi = m.types.intern(TypeData::Agg(vec![types::F64, types::I64]));
        assert_eq!(
            classify_units(&m.types, fi),
            Some(vec![
                Unit {
                    offset: 0,
                    class: RegClass::Sse,
                    bytes: 8
                },
                Unit {
                    offset: 8,
                    class: RegClass::Int,
                    bytes: 8
                },
            ])
        );
        // {i32, f32}: INTEGER wins the merged eightbyte.
        let mixed = m.types.intern(TypeData::Agg(vec![types::I32, types::F32]));
        assert_eq!(
            classify_units(&m.types, mixed),
            Some(vec![Unit {
                offset: 0,
                class: RegClass::Int,
                bytes: 8
            }])
        );
        // {i8, i8, i8}: 3 meaningful bytes in one INTEGER eightbyte.
        let bbb = m
            .types
            .intern(TypeData::Agg(vec![types::I8, types::I8, types::I8]));
        assert_eq!(
            classify_units(&m.types, bbb),
            Some(vec![Unit {
                offset: 0,
                class: RegClass::Int,
                bytes: 3
            }])
        );
        // Nested {{i32, i32}, f64}: two eightbytes, INT then SSE.
        let nested = m.types.intern(TypeData::Agg(vec![ii, types::F64]));
        assert_eq!(
            classify_units(&m.types, nested),
            Some(vec![
                Unit {
                    offset: 0,
                    class: RegClass::Int,
                    bytes: 8
                },
                Unit {
                    offset: 8,
                    class: RegClass::Sse,
                    bytes: 8
                },
            ])
        );
    }

    #[test]
    fn three_eightbytes_are_memory_class() {
        let mut m = Module::new();
        let big = m
            .types
            .intern(TypeData::Agg(vec![types::I64, types::I64, types::I64]));
        assert_eq!(classify_units(&m.types, big), None);
        let sig = m.make_sig(vec![Param::val(big)], vec![big]);
        for conv in [Conv::Wolf, Conv::C] {
            let plan = plan_sig(&m.types, &m.sigs[sig], conv, CTarget::SysvX64);
            assert_eq!(plan.params, vec![ParamPass::Memory]);
            assert_eq!(plan.rets, vec![RetPass::Sret { disc_in_reg: false }]);
        }
    }

    #[test]
    fn eu_returns_put_the_discriminant_in_the_first_int_register() {
        let mut m = Module::new();
        // eu{i64}: {tag i64, ok i64} = 16 bytes — both in registers,
        // tag first (`?` branches on %rax).
        let small = m.types.eu(Some(types::I64), vec![]);
        let sig = m.make_sig(vec![], vec![small]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::SysvX64);
        let RetPass::Split(units) = &plan.rets[0] else {
            panic!("small eu returns in registers, got {:?}", plan.rets[0]);
        };
        assert_eq!(units[0].offset, 0);
        assert_eq!(units[0].class, RegClass::Int);
        // eu{i64, i64}: 24 bytes — out-slot, discriminant STILL in a
        // register.
        let big = m.types.eu(Some(types::I64), vec![types::I64]);
        let sig = m.make_sig(vec![], vec![big]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::SysvX64);
        assert_eq!(plan.rets, vec![RetPass::Sret { disc_in_reg: true }]);
        assert!(plan.has_sret());
    }

    #[test]
    fn c_aggregates_revert_wholesale_when_registers_exhaust() {
        let mut m = Module::new();
        let ll = m.types.intern(TypeData::Agg(vec![types::I64, types::I64]));
        // Five scalars leave one INTEGER register: the two-eightbyte
        // aggregate no longer fits and reverts WHOLESALE under C —
        // while wolf-abi-3 keeps splitting (layout freedom).
        let mut params = vec![Param::val(types::I64); 5];
        params.push(Param::val(ll));
        let sig = m.make_sig(params, vec![types::I64]);
        let c = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::SysvX64);
        assert_eq!(c.params[5], ParamPass::Memory);
        let w = plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::SysvX64);
        assert!(matches!(w.params[5], ParamPass::Split(_)));
        // A C sret consumes `%rdi`: four scalars + sret leave one reg.
        let big = m
            .types
            .intern(TypeData::Agg(vec![types::I64, types::I64, types::I64]));
        let mut params = vec![Param::val(types::I64); 4];
        params.push(Param::val(ll));
        let sig = m.make_sig(params, vec![big]);
        let c = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::SysvX64);
        assert_eq!(c.rets[0], RetPass::Sret { disc_in_reg: false });
        assert_eq!(c.params[4], ParamPass::Memory);
    }

    #[test]
    fn exhausted_scalar_bank_does_not_demote_other_class_aggregate() {
        let mut m = Module::new();
        let float_pair = m.types.intern(TypeData::Agg(vec![types::F64, types::F64]));
        let int_pair = m.types.intern(TypeData::Agg(vec![types::I64, types::I64]));
        for (scalar, count, aggregate) in [(types::I64, 7, float_pair), (types::F64, 9, int_pair)] {
            let mut params = vec![Param::val(scalar); count];
            params.push(Param::val(aggregate));
            let sig = m.make_sig(params, vec![]);
            let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::SysvX64);
            assert!(matches!(plan.params.last(), Some(ParamPass::Split(_))));
        }
    }

    #[test]
    fn convention_version_participates_in_mangling() {
        let mut m = Module::new();
        let sig = m.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        let now = crate::mangle_versioned(&m, "f", sig, CONVENTION_VERSION);
        assert_eq!(now, crate::mangle(&m, "f", sig));
        let bumped = crate::mangle_versioned(&m, "f", sig, "wolf-abi-4");
        assert_ne!(
            now, bumped,
            "a convention bump must invalidate every symbol (D7)"
        );
    }

    /// The Apple-arm64 C plan (`7a77edd`, `[abi.c.targets]`): HFAs ride FP
    /// registers member-wise (the 16-byte cap does not apply); mixed
    /// composites ≤ 16 bytes ride GP registers WHOLLY (float fields
    /// included — the delta from SysV's per-eightbyte SSE classes);
    /// larger composites go indirect; the `x8` sret consumes no
    /// argument register.
    /// The win64 bring-up contract (wolf-lang#207): scalars and pointers cross
    /// direct with no register accounting in the plan (cranelift's
    /// `WindowsFastcall` owns the slots); any aggregate by value, in
    /// either direction, is refusal-by-shape — named, never a SysV
    /// split executed under the wrong convention. The wolf plan is
    /// untouched by the target.
    #[test]
    fn win64_scalars_direct_and_aggregates_refused_by_shape() {
        let mut m = Module::new();
        let sig = m.make_sig(
            vec![
                Param::val(types::I64),
                Param::val(types::F64),
                Param::val(types::PTR),
                Param::val(types::IO),
                Param::val(types::I64),
                Param::val(types::I64),
            ],
            vec![types::I32],
        );
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::Win64);
        assert!(plan.refusals.is_empty());
        assert_eq!(
            plan.params,
            vec![
                ParamPass::Direct(types::I64),
                ParamPass::Direct(types::F64),
                ParamPass::Direct(types::PTR),
                ParamPass::Token,
                ParamPass::Direct(types::I64),
                ParamPass::Direct(types::I64),
            ]
        );
        assert_eq!(plan.rets, vec![RetPass::Direct(types::I32)]);

        // {i64, i64}: SysV splits it; win64 refuses it by shape.
        let pair = m.types.intern(TypeData::Agg(vec![types::I64, types::I64]));
        let sig = m.make_sig(vec![Param::val(pair)], vec![pair]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::Win64);
        assert_eq!(
            plan.refusals.len(),
            2,
            "one per crossing: {:?}",
            plan.refusals
        );
        assert!(
            plan.refusals
                .iter()
                .all(|r| r.contains("win64") && r.contains("16 bytes"))
        );
        // The wolf plan does not see the target at all.
        let w = plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::Win64);
        assert_eq!(
            w,
            plan_sig(&m.types, &m.sigs[sig], Conv::Wolf, CTarget::SysvX64)
        );
    }

    #[test]
    fn apple_arm64_hfa_and_gp_classification() {
        let mut m = Module::new();
        // {f64, f64, f64, f64}: HFA-4 — v0..v3 BOTH directions
        // (SysV: 32 bytes = MEMORY/sret; the load-bearing delta).
        let d4 = m.types.intern(TypeData::Agg(vec![
            types::F64,
            types::F64,
            types::F64,
            types::F64,
        ]));
        let sig = m.make_sig(vec![Param::val(d4)], vec![d4]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert!(plan.refusals.is_empty());
        let ParamPass::Split(units) = &plan.params[0] else {
            panic!("HFA-4 param rides registers, got {:?}", plan.params[0]);
        };
        assert_eq!(units.len(), 4);
        assert!(
            units
                .iter()
                .enumerate()
                .all(|(i, u)| u.class == RegClass::Sse && u.bytes == 8 && u.offset == i as u32 * 8)
        );
        assert!(
            matches!(&plan.rets[0], RetPass::Split(us) if us.len() == 4),
            "HFA-4 RETURNS in v0..v3 too, got {:?}",
            plan.rets[0]
        );
        // {f32, f32}: HFA-2 as two s-registers, NOT one merged
        // eightbyte (SysV packs both floats into one SSE eightbyte —
        // the other load-bearing delta).
        let ff = m.types.intern(TypeData::Agg(vec![types::F32, types::F32]));
        let sig = m.make_sig(vec![Param::val(ff)], vec![ff]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        let ParamPass::Split(units) = &plan.params[0] else {
            panic!("HFA-2 rides registers");
        };
        assert_eq!(units.len(), 2, "one register PER MEMBER");
        assert!(
            units
                .iter()
                .all(|u| u.class == RegClass::Sse && u.bytes == 4)
        );
        assert_eq!(units[1].offset, 4);
        // {f64, i64}: mixed — NOT an HFA; ≤ 16 bytes ⇒ two GP
        // registers, the float field in x-regs (SysV would put it in
        // SSE).
        let di = m.types.intern(TypeData::Agg(vec![types::F64, types::I64]));
        let sig = m.make_sig(vec![Param::val(di)], vec![di]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        let ParamPass::Split(units) = &plan.params[0] else {
            panic!("mixed 16-byte composite rides GP registers");
        };
        assert!(units.iter().all(|u| u.class == RegClass::Int));
        // {i64, i64, i64}: 24 bytes, not an HFA ⇒ INDIRECT param
        // (pointer), sret return via x8.
        let lll = m
            .types
            .intern(TypeData::Agg(vec![types::I64, types::I64, types::I64]));
        let sig = m.make_sig(vec![Param::val(lll)], vec![lll]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert_eq!(plan.params[0], ParamPass::Memory);
        assert_eq!(plan.rets[0], RetPass::Sret { disc_in_reg: false });
        // {f64 × 5}: 40 bytes and NOT an HFA (5 members) ⇒ indirect.
        let d5 = m.types.intern(TypeData::Agg(vec![types::F64; 5]));
        let sig = m.make_sig(vec![Param::val(d5)], vec![]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert_eq!(plan.params[0], ParamPass::Memory);
        assert!(plan.refusals.is_empty());
    }

    /// `x8` is NOT drawn from the argument eight (the sret delta from
    /// SysV's `%rdi`): eight GP scalars still all ride registers when
    /// the result goes out through x8.
    #[test]
    fn apple_arm64_sret_consumes_no_argument_register() {
        let mut m = Module::new();
        let big = m
            .types
            .intern(TypeData::Agg(vec![types::I64, types::I64, types::I64]));
        let ll = m.types.intern(TypeData::Agg(vec![types::I64, types::I64]));
        // 6 scalars + a 2-eightbyte composite = exactly 8 GP regs —
        // legal ONLY because x8 is separate (SysV demotes here).
        let mut params = vec![Param::val(types::I64); 6];
        params.push(Param::val(ll));
        let sig = m.make_sig(params, vec![big]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert_eq!(plan.rets[0], RetPass::Sret { disc_in_reg: false });
        assert!(
            matches!(&plan.params[6], ParamPass::Split(us) if us.len() == 2),
            "the composite still fits: x8 consumed nothing"
        );
        assert!(plan.refusals.is_empty());
    }

    /// The named refusal-by-shape (`7a77edd`): a composite argument past its
    /// register class's exhaustion is copied to the stack AS A WHOLE
    /// under AAPCS64 — a shape the executing backend cannot express —
    /// so the plan records a refusal instead of lowering it wrong.
    /// Loud either way, never silently divergent (the contract's
    /// HFA/HVA clause).
    #[test]
    fn apple_arm64_register_exhaustion_refuses_by_shape() {
        let mut m = Module::new();
        // 7 GP scalars leave one register; a 2-eightbyte composite
        // must NOT split across x7 and the stack.
        let ll = m.types.intern(TypeData::Agg(vec![types::I64, types::I64]));
        let mut params = vec![Param::val(types::I64); 7];
        params.push(Param::val(ll));
        let sig = m.make_sig(params, vec![]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert_eq!(plan.refusals.len(), 1, "{:?}", plan.refusals);
        assert!(plan.refusals[0].contains("GP-register exhaustion"));
        // 7 FP scalars leave one v-register; an HFA-2 must not split.
        let ff = m.types.intern(TypeData::Agg(vec![types::F32, types::F32]));
        let mut params = vec![Param::val(types::F64); 7];
        params.push(Param::val(ff));
        let sig = m.make_sig(params, vec![]);
        let plan = plan_sig(&m.types, &m.sigs[sig], Conv::C, CTarget::AppleArm64);
        assert_eq!(plan.refusals.len(), 1, "{:?}", plan.refusals);
        assert!(plan.refusals[0].contains("HFA argument past FP-register exhaustion"));
        // The wolf convention never rations registers: the same
        // signatures plan clean internally on the same target.
        let sig2 = m.make_sig(vec![Param::val(ll); 12], vec![]);
        let plan = plan_sig(&m.types, &m.sigs[sig2], Conv::Wolf, CTarget::AppleArm64);
        assert!(plan.refusals.is_empty());
    }

    #[test]
    fn the_c_namespace_is_the_membrane() {
        for (callee, sym) in [
            ("c.malloc", "malloc"),
            ("c.calloc", "calloc"),
            ("c.free", "free"),
            ("c.memset", "memset"),
            ("c.memcpy", "memcpy"),
            // wolf-lang#549: a hand-declared `extern "c" fn`.
            ("c.labs", "labs"),
            ("c.kw_outb", "kw_outb"),
            ("c._start2", "_start2"),
        ] {
            assert_eq!(c_import_symbol(callee), Some(sym));
        }
        assert_eq!(
            c_import_symbol("malloc"),
            None,
            "the namespace is the membrane"
        );
        for not_c in ["c.", "c.9lives", "c.geo.area", "c.a-b", "c.Point.show"] {
            assert_eq!(
                c_import_symbol(not_c),
                None,
                "{not_c} is not a C identifier"
            );
        }
    }

    /// wolf-lang#620: a module function spelled like the membrane is
    /// the module's — `c.go` from a module named `c` links as a wolf
    /// symbol; with no such definition the spelling is the membrane's.
    #[test]
    fn a_module_named_c_is_not_the_membrane() {
        let mut m = Module::new();
        let sig = m.make_sig(vec![Param::val(types::I64)], vec![types::I64]);
        assert_eq!(c_import_symbol_in(&m, "c.go"), Some("go"));
        m.add_func(wolf_wir::ir::Function::new("c.go", sig));
        assert_eq!(c_import_symbol_in(&m, "c.go"), None);
        assert_eq!(c_import_symbol_in(&m, "c.labs"), Some("labs"));
        assert_eq!(c_import_symbol_in(&m, "go"), None);
    }
}
