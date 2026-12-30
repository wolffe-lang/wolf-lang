//! The WIR verifier — the compiler's own test oracle.
//!
//! Structural SSA/block-parameter well-formedness (defs dominate uses,
//! block-argument arity/type agreement, terminator discipline, linear
//! effect tokens), type checking over the closed op set, and FACT
//! consistency: facts are semantics (D2), so a module whose facts are
//! inconsistent is REJECTED with a diagnostic naming the fact and its
//! justification. There is no way to state an unverified aliasing
//! claim in safe-tier WIR — `noalias` only accepts checker-theorem
//! citations, and op-derived facts are re-derived locally.
//!
//! Verifier failures are compiler-internal diagnostics: deterministic
//! messages in canonical textual coordinates, with the offending
//! function dumped inline.

use crate::entity::EntityRef;
use crate::facts::{DerefSize, FactKind, Just, Theorem};
use crate::ir::{Aux, Block, BlockCall, FuncId, Function, Inst, Module, Value, ValueDef};
use crate::ops::{ForeignRole, IntCc, Opcode};
use crate::print::{
    Canon, block_succs, canonicalize, print_function, reachable_rpo, render_fact, render_inst,
};
use crate::types::TypeData;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

/// The rejection classes. One red test per class.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ErrClass {
    /// Missing entry block, empty layout, or a block outside it.
    Layout,
    /// Entry block parameters disagree with the function signature.
    EntrySig,
    /// A block without exactly one trailing terminator.
    Terminator,
    /// A reserved mnemonic (`sync.transfer`) used before its
    /// semantics land (c05 concurrency).
    ReservedOp,
    /// An instruction is ill-typed.
    Type,
    /// An integer constant that does not fit its type.
    ConstRange,
    /// A call site disagrees with its callee's signature (or callee
    /// signatures conflict across the module).
    CallSig,
    /// Branch argument count disagrees with the target's parameters.
    BlockArgArity,
    /// Branch argument types disagree with the target's parameters.
    BlockArgType,
    /// A block unreachable from the entry.
    Unreachable,
    /// A value use not dominated by its definition.
    Dominance,
    /// An effect token consumed more than once ON ONE PATH (the chain
    /// is a spine per execution; defer duplication legitimately
    /// consumes one value on mutually exclusive edges).
    TokenLinearity,
    /// An effect token read (by a load) at a point reachable after its
    /// consumption — use-after-free and stale-token reads are
    /// STRUCTURAL errors (temporal safety by linearity).
    TokenOrder,
    /// A region with two token roots (entry param vs `region.new` /
    /// `stack.alloc`), or a minted region colliding with an existing
    /// one.
    RegionRoot,
    /// A frozen token (from `sync.freeze`) in a consuming position:
    /// stores/frees through frozen data are unrepresentable.
    FrozenToken,
    /// A fact whose operands have the wrong types (or don't exist).
    FactType,
    /// A range fact that is empty or not implied by its deriving op.
    FactRange,
    /// A noalias fact that is trivially violated (same value twice).
    FactNoalias,
    /// A deref fact citing an op that is not an allocation.
    FactDeref,
    /// A justification tag that cannot justify this fact kind.
    FactJust,
    /// A pass dropped a fact on a still-live value without a justified
    /// invalidation (D2: passes may rely on facts, never drop them).
    DroppedFact,
}

impl ErrClass {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrClass::Layout => "layout",
            ErrClass::EntrySig => "entry-sig",
            ErrClass::Terminator => "terminator",
            ErrClass::ReservedOp => "reserved-op",
            ErrClass::Type => "type",
            ErrClass::ConstRange => "const-range",
            ErrClass::CallSig => "call-sig",
            ErrClass::BlockArgArity => "block-arg-arity",
            ErrClass::BlockArgType => "block-arg-type",
            ErrClass::Unreachable => "unreachable-block",
            ErrClass::Dominance => "dominance",
            ErrClass::TokenLinearity => "token-linearity",
            ErrClass::TokenOrder => "token-order",
            ErrClass::RegionRoot => "region-root",
            ErrClass::FrozenToken => "frozen-token",
            ErrClass::FactType => "fact-type",
            ErrClass::FactRange => "fact-range",
            ErrClass::FactNoalias => "fact-noalias",
            ErrClass::FactDeref => "fact-deref",
            ErrClass::FactJust => "fact-just",
            ErrClass::DroppedFact => "dropped-fact",
        }
    }
}

/// A deterministic verifier failure: class, message in canonical
/// textual coordinates, and the offending function dumped inline.
#[derive(Clone, Debug)]
pub struct VerifyError {
    pub class: ErrClass,
    pub func: String,
    pub msg: String,
    pub dump: String,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "wir verify error [{}] in @{}: {}",
            self.class.as_str(),
            self.func,
            self.msg
        )?;
        writeln!(f, "--- offending function ---")?;
        write!(f, "{}", self.dump)
    }
}

impl std::error::Error for VerifyError {}

type VResult = Result<(), VerifyError>;

struct Verifier<'a> {
    m: &'a Module,
    f: &'a Function,
    /// Reachable blocks in reverse postorder.
    rpo: Vec<Block>,
    /// inst.index() -> (block.as_u32(), position within block); u32::MAX = unplaced.
    place: Vec<(u32, u32)>,
    /// Dominator tree Euler tour (pre, post) indexed by Block::index(); populated by check_dominance.
    dom_span: RefCell<Vec<(u32, u32)>>,
    /// Predecessor lists indexed by Block::index(); populated by check_dominance.
    preds: RefCell<Vec<Vec<Block>>>,
    /// True if any CFG edge goes backward or self-loops in RPO.
    has_back_edge: Cell<bool>,
    dom_steps: Cell<usize>,
    reach_steps: Cell<usize>,
    token_checks: Cell<usize>,
    guard_scans: Cell<usize>,
}

impl<'a> Verifier<'a> {
    #[inline]
    fn place_of(&self, inst: Inst) -> Option<(Block, usize)> {
        let &(b, pos) = self.place.get(inst.index())?;
        (b != u32::MAX).then_some((Block::new(b), pos as usize))
    }

    fn canon(&self) -> Canon {
        canonicalize(self.f)
    }

    fn fail(&self, class: ErrClass, msg: impl Into<String>) -> VerifyError {
        VerifyError {
            class,
            func: self.f.name.clone(),
            msg: msg.into(),
            dump: print_function(self.m, self.f),
        }
    }

    fn at_inst(&self, inst: Inst) -> String {
        let canon = self.canon();
        let block = self
            .place_of(inst)
            .map(|(b, _)| canon.block(b))
            .unwrap_or_else(|| "b?".into());
        format!("{block}: `{}`", render_inst(self.m, self.f, &canon, inst))
    }

    fn ty(&self, v: Value) -> String {
        self.m.types.display(self.f.value_ty(v))
    }

    // ---- structure -----------------------------------------------------

    fn check_layout(&self) -> VResult {
        if self.f.layout.is_empty() {
            return Err(self.fail(ErrClass::Layout, "function has no blocks"));
        }
        let mut seen = vec![false; self.f.blocks.len()];
        for &b in &self.f.layout {
            if !self.f.blocks.contains(b) {
                return Err(self.fail(ErrClass::Layout, "layout names a block that does not exist"));
            }
            if seen[b.index()] {
                return Err(self.fail(
                    ErrClass::Layout,
                    format!(
                        "block {} appears twice in the layout",
                        self.canon().block(b)
                    ),
                ));
            }
            seen[b.index()] = true;
        }
        for b in self.f.blocks.keys() {
            if !seen[b.index()] {
                return Err(self.fail(
                    ErrClass::Layout,
                    format!("block {} is not in the layout", self.canon().block(b)),
                ));
            }
        }
        Ok(())
    }

    fn check_entry_sig(&self) -> VResult {
        let sig = &self.m.sigs[self.f.sig];
        if let Some(fixed) = sig.variadic {
            let n = sig
                .params
                .iter()
                .filter(|p| !self.m.types.is_token(p.ty))
                .count();
            if !self.f.export || fixed as usize != n {
                return Err(self.fail(
                    ErrClass::EntrySig,
                    "a variadic definition must be an export with exactly its fixed parameters",
                ));
            }
        }
        for &t in &sig.results {
            if self.m.types.is_token(t) {
                return Err(self.fail(
                    ErrClass::Type,
                    "signature results may not be effect tokens (calls mint their own successor tokens)",
                ));
            }
        }
        let entry = self.f.entry().expect("layout checked");
        let params = self.f.blocks[entry].params;
        if params.len() != sig.params.len() {
            return Err(self.fail(
                ErrClass::EntrySig,
                format!(
                    "entry block has {} parameter(s), signature has {}",
                    params.len(),
                    sig.params.len()
                ),
            ));
        }
        for (i, (v, p)) in self.f.vpool.iter(params).zip(&sig.params).enumerate() {
            if self.f.value_ty(v) != p.ty {
                return Err(self.fail(
                    ErrClass::EntrySig,
                    format!(
                        "entry parameter {i} has type {}, signature says {}",
                        self.ty(v),
                        self.m.types.display(p.ty)
                    ),
                ));
            }
        }
        Ok(())
    }

    fn check_terminators(&self) -> VResult {
        for &b in &self.f.layout {
            let insts = &self.f.blocks[b].insts;
            let Some((&last, rest)) = insts.split_last() else {
                return Err(self.fail(
                    ErrClass::Terminator,
                    format!(
                        "block {} is empty (needs a terminator)",
                        self.canon().block(b)
                    ),
                ));
            };
            if !self.f.insts[last].op.is_terminator() {
                return Err(self.fail(
                    ErrClass::Terminator,
                    format!(
                        "block {} does not end with a terminator ({})",
                        self.canon().block(b),
                        self.at_inst(last)
                    ),
                ));
            }
            for &i in rest {
                if self.f.insts[i].op.is_terminator() {
                    return Err(self.fail(
                        ErrClass::Terminator,
                        format!("terminator before the end of a block: {}", self.at_inst(i)),
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_reserved(&self) -> VResult {
        for &b in &self.f.layout {
            for &inst in &self.f.blocks[b].insts {
                let op = self.f.insts[inst].op;
                if op.is_reserved() {
                    return Err(self.fail(
                        ErrClass::ReservedOp,
                        format!(
                            "`{}` is reserved until its semantics land: {}",
                            op.base_mnemonic(),
                            self.at_inst(inst)
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_reachability(&self) -> VResult {
        if self.rpo.len() == self.f.layout.len() {
            return Ok(());
        }
        let mut reachable = vec![false; self.f.blocks.len()];
        for &b in &self.rpo {
            reachable[b.index()] = true;
        }
        for &b in &self.f.layout {
            if !reachable[b.index()] {
                return Err(self.fail(
                    ErrClass::Unreachable,
                    format!(
                        "block {} is unreachable from the entry",
                        self.canon().block(b)
                    ),
                ));
            }
        }
        Ok(())
    }

    // ---- types ---------------------------------------------------------

    #[inline]
    fn results(&self, inst: Inst) -> crate::entity::SmallList<Value> {
        self.f.vpool.small(self.f.insts[inst].results)
    }

    #[inline]
    fn args(&self, inst: Inst) -> crate::entity::SmallList<Value> {
        self.f.vpool.small(self.f.insts[inst].args)
    }

    fn type_err(&self, inst: Inst, msg: &str) -> VerifyError {
        self.fail(ErrClass::Type, format!("{}: {msg}", self.at_inst(inst)))
    }

    /// wolf-lang#573: a load/store's immediate, when present, is a guaranteed
    /// alignment below natural — a power of two from 1 to 4.
    fn check_under_align(&self, inst: Inst, aux: Aux) -> VResult {
        match aux {
            Aux::None => Ok(()),
            Aux::Int(a) if (1..=4).contains(&a) && (a as u64).is_power_of_two() => Ok(()),
            _ => Err(self.type_err(
                inst,
                "a load/store immediate is an alignment of 1, 2 or 4 bytes",
            )),
        }
    }

    #[inline]
    fn expect_counts(&self, inst: Inst, nargs: usize, nresults: usize) -> VResult {
        let a = self.f.insts[inst].args.len();
        let r = self.f.insts[inst].results.len();
        if a != nargs {
            return Err(self.type_err(inst, &format!("expected {nargs} operand(s), found {a}")));
        }
        if r != nresults {
            return Err(self.type_err(inst, &format!("expected {nresults} result(s), found {r}")));
        }
        Ok(())
    }

    fn check_edge(&self, inst: Inst, edge: BlockCall) -> VResult {
        if !self.f.blocks.contains(edge.block) {
            return Err(self.fail(
                ErrClass::Layout,
                format!(
                    "{}: branch to a block that does not exist",
                    self.at_inst(inst)
                ),
            ));
        }
        let params = self.f.blocks[edge.block].params;
        let args = edge.args;
        if params.len() != args.len() {
            return Err(self.fail(
                ErrClass::BlockArgArity,
                format!(
                    "{}: {} expects {} argument(s), {} passed",
                    self.at_inst(inst),
                    self.canon().block(edge.block),
                    params.len(),
                    args.len()
                ),
            ));
        }
        for (i, (p, a)) in self
            .f
            .vpool
            .iter(params)
            .zip(self.f.vpool.iter(args))
            .enumerate()
        {
            if self.f.value_ty(p) != self.f.value_ty(a) {
                return Err(self.fail(
                    ErrClass::BlockArgType,
                    format!(
                        "{}: argument {i} to {} has type {}, parameter wants {}",
                        self.at_inst(inst),
                        self.canon().block(edge.block),
                        self.ty(a),
                        self.ty(p)
                    ),
                ));
            }
        }
        Ok(())
    }

    fn check_inst_types(&self, inst: Inst) -> VResult {
        let data = &self.f.insts[inst];
        let args = self.args(inst);
        let results = self.results(inst);
        let types = &self.m.types;
        let int = |v: Value| types.is_int(self.f.value_ty(v));
        let float = |v: Value| types.is_float(self.f.value_ty(v));
        match data.op {
            Opcode::Iconst => {
                self.expect_counts(inst, 0, 1)?;
                let ty = self.f.value_ty(results[0]);
                let Some((lo, hi)) = types.int_bounds(ty) else {
                    return Err(self.type_err(inst, "iconst result must be an integer type"));
                };
                let Aux::Int(v) = data.aux else {
                    return Err(self.type_err(inst, "iconst without an integer payload"));
                };
                if (v as i128) < lo || (v as i128) > hi {
                    return Err(self.fail(
                        ErrClass::ConstRange,
                        format!(
                            "{}: constant {v} does not fit {}",
                            self.at_inst(inst),
                            types.display(ty)
                        ),
                    ));
                }
            }
            Opcode::Fconst => {
                self.expect_counts(inst, 0, 1)?;
                let ty = self.f.value_ty(results[0]);
                if !types.is_float(ty) {
                    return Err(self.type_err(inst, "fconst result must be a float type"));
                }
                if let (TypeData::F32, Aux::FloatBits(bits)) = (types.get(ty), data.aux)
                    && bits >> 32 != 0
                {
                    return Err(self.type_err(inst, "f32 constant carries more than 32 bits"));
                }
            }
            Opcode::Bconst => {
                self.expect_counts(inst, 0, 1)?;
                if self.f.value_ty(results[0]) != crate::types::BOOL {
                    return Err(self.type_err(inst, "bconst result must be bool"));
                }
            }
            Opcode::IaddChk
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
            | Opcode::Shl
            | Opcode::Lshr
            | Opcode::Ashr => {
                self.expect_counts(inst, 2, 1)?;
                if !int(args[0]) || !int(args[1]) {
                    return Err(self.type_err(inst, "integer op needs integer operands"));
                }
                self.same_tys(inst, &[args[0], args[1], results[0]])?;
            }
            Opcode::Band | Opcode::Bor | Opcode::Bxor => {
                // `62da7cf`: bool operands are admitted — a bool is an
                // i8-shaped flag (the icmp equality precedent), and
                // and/or/xor on flags are exactly as meaningful as on
                // i8. The overlap guard's disjunction is `bor` of two
                // compare results. Mixed bool/int stays refused by
                // `same_tys`.
                self.expect_counts(inst, 2, 1)?;
                let bool_op = |v: Value| self.f.value_ty(v) == crate::types::BOOL;
                let both_bool = bool_op(args[0]) && bool_op(args[1]);
                if !both_bool && (!int(args[0]) || !int(args[1])) {
                    return Err(self.type_err(inst, "integer op needs integer operands"));
                }
                self.same_tys(inst, &[args[0], args[1], results[0]])?;
            }
            Opcode::Fadd | Opcode::Fsub | Opcode::Fmul | Opcode::Fdiv | Opcode::Frem => {
                self.expect_counts(inst, 2, 1)?;
                if !float(args[0]) || !float(args[1]) {
                    return Err(self.type_err(inst, "float op needs float operands"));
                }
                self.same_tys(inst, &[args[0], args[1], results[0]])?;
            }
            Opcode::Fpromote => {
                self.expect_counts(inst, 1, 1)?;
                if self.f.value_ty(args[0]) != crate::types::F32
                    || self.f.value_ty(results[0]) != crate::types::F64
                {
                    return Err(self.type_err(inst, "fpromote requires f32 -> f64"));
                }
            }
            Opcode::VaStart => {
                self.expect_counts(inst, 0, 1)?;
                if !self.f.export
                    || self.m.sigs[self.f.sig].variadic.is_none()
                    || self.f.value_ty(results[0]) != crate::types::PTR
                    || data.aux != Aux::None
                {
                    return Err(
                        self.type_err(inst, "va.start requires a variadic export and returns ptr")
                    );
                }
            }
            Opcode::VaEnd => {
                self.expect_counts(inst, 2, 1)?;
                let token = self.f.value_ty(args[1]);
                if self.f.value_ty(args[0]) != crate::types::PTR
                    || !matches!(types.get(token), TypeData::Mem(_))
                    || self.f.value_ty(results[0]) != token
                    || data.aux != Aux::None
                {
                    return Err(
                        self.type_err(inst, "va.end needs ptr + mem and returns successor mem")
                    );
                }
            }
            Opcode::VaArg => {
                self.expect_counts(inst, 2, 2)?;
                let token = self.f.value_ty(args[1]);
                let result = self.f.value_ty(results[0]);
                let supported = matches!(
                    types.get(result),
                    TypeData::I32 | TypeData::I64 | TypeData::F64 | TypeData::Ptr
                ) || matches!(types.get(result), TypeData::Agg(fields) if !fields.is_empty());
                if self.f.value_ty(args[0]) != crate::types::PTR
                    || !matches!(types.get(token), TypeData::Mem(_))
                    || self.f.value_ty(results[1]) != token
                    || !supported
                    || data.aux != Aux::None
                {
                    return Err(self.type_err(
                        inst,
                        "va.arg needs ptr + mem and returns a promoted C value + successor mem",
                    ));
                }
            }
            Opcode::Fneg => {
                self.expect_counts(inst, 1, 1)?;
                if !float(args[0]) {
                    return Err(self.type_err(inst, "float op needs float operands"));
                }
                self.same_tys(inst, &[args[0], results[0]])?;
            }
            Opcode::Fma => {
                self.expect_counts(inst, 3, 1)?;
                if !float(args[0]) {
                    return Err(self.type_err(inst, "float op needs float operands"));
                }
                self.same_tys(inst, &[args[0], args[1], args[2], results[0]])?;
            }
            Opcode::Icmp => {
                self.expect_counts(inst, 2, 1)?;
                // `ba5dcf8` (wolf-lang#100): `bool` operands are admitted for
                // the EQUALITY conditions only. A `bool` is an i8-shaped
                // flag with two inhabitants, so `eq`/`ne` are exactly as
                // meaningful as on `i8`; an ORDER on it would be a claim
                // the surface never makes (`<` on `bool` does not
                // typecheck), so the verifier refuses to represent one.
                let bool_op = |v: Value| self.f.value_ty(v) == crate::types::BOOL;
                let equality = matches!(data.aux, Aux::IntCc(IntCc::Eq | IntCc::Ne));
                let both_bool = bool_op(args[0]) && bool_op(args[1]);
                if both_bool && !equality {
                    return Err(self.type_err(inst, "icmp on bool operands must be `eq` or `ne`"));
                }
                // `62da7cf`: pointer operands are admitted for EQUALITY and
                // the UNSIGNED orders — an address ordered as unsigned
                // is exactly the overlap-guard comparison, while a
                // signed order on an address would be a claim about a
                // sign bit no pointer has (the bool rule's own style).
                let ptr_op = |v: Value| self.f.value_ty(v) == crate::types::PTR;
                let both_ptr = ptr_op(args[0]) && ptr_op(args[1]);
                if both_ptr
                    && !matches!(
                        data.aux,
                        Aux::IntCc(
                            IntCc::Eq
                                | IntCc::Ne
                                | IntCc::Ult
                                | IntCc::Ule
                                | IntCc::Ugt
                                | IntCc::Uge
                        )
                    )
                {
                    return Err(
                        self.type_err(inst, "icmp on ptr operands must be unsigned or equality")
                    );
                }
                if !both_bool && !both_ptr && (!int(args[0]) || !int(args[1])) {
                    return Err(self.type_err(inst, "icmp needs integer or bool operands"));
                }
                if self.f.value_ty(args[0]) != self.f.value_ty(args[1]) {
                    return Err(self.type_err(inst, "icmp operands must share a type"));
                }
                if self.f.value_ty(results[0]) != crate::types::BOOL {
                    return Err(self.type_err(inst, "compare results are bool"));
                }
            }
            Opcode::Fcmp => {
                self.expect_counts(inst, 2, 1)?;
                if !float(args[0]) || !float(args[1]) {
                    return Err(self.type_err(inst, "fcmp needs float operands"));
                }
                if self.f.value_ty(args[0]) != self.f.value_ty(args[1]) {
                    return Err(self.type_err(inst, "fcmp operands must share a type"));
                }
                if self.f.value_ty(results[0]) != crate::types::BOOL {
                    return Err(self.type_err(inst, "compare results are bool"));
                }
            }
            Opcode::Sext | Opcode::Zext | Opcode::Itrunc => {
                self.expect_counts(inst, 1, 1)?;
                // The bool -> int bridge: `zext` from `bool` is the ONE
                // conversion whose source is not an integer type, and
                // it is the only way a one-bit value reaches a word
                // (a channel's `bool` payload on its wire, `dae8ea0`; a
                // `reuse_port` option crossing to a runtime shim,
                // wolf-lang#240). It is `zext` alone — sign-extending a truth
                // value is meaningless, and `itrunc` TO bool is not a
                // conversion but a compare (`icmp.ne %w, 0`, which is
                // what the lowering emits coming back).
                let src = self.f.value_ty(args[0]);
                let from = if data.op == Opcode::Zext && src == crate::types::BOOL {
                    1
                } else {
                    match types.int_bits(src) {
                        Some(b) => b,
                        None => {
                            return Err(
                                self.type_err(inst, "integer conversion needs integer types")
                            );
                        }
                    }
                };
                let Some(to) = types.int_bits(self.f.value_ty(results[0])) else {
                    return Err(self.type_err(inst, "integer conversion needs integer types"));
                };
                let ok = if data.op == Opcode::Itrunc {
                    to < from
                } else {
                    to > from
                };
                if !ok {
                    return Err(
                        self.type_err(inst, "conversion must change width in the right direction")
                    );
                }
            }
            Opcode::Sitofp | Opcode::Uitofp => {
                // int → float: integer source, float result.
                self.expect_counts(inst, 1, 1)?;
                if types.int_bits(self.f.value_ty(args[0])).is_none() {
                    return Err(self.type_err(inst, "int→float conversion needs an integer source"));
                }
                if !types.is_float(self.f.value_ty(results[0])) {
                    return Err(self.type_err(inst, "int→float conversion produces a float"));
                }
            }
            Opcode::FtosiChk | Opcode::FtouiChk => {
                // float → int: float source, integer result; the
                // out-of-range/NaN trap is the backend's, not a typing
                // rule.
                self.expect_counts(inst, 1, 1)?;
                if !types.is_float(self.f.value_ty(args[0])) {
                    return Err(self.type_err(inst, "float→int conversion needs a float source"));
                }
                if types.int_bits(self.f.value_ty(results[0])).is_none() {
                    return Err(self.type_err(inst, "float→int conversion produces an integer"));
                }
            }
            Opcode::F64Bits | Opcode::F64FromBits => {
                // `[type.float.bits]`: one f64 and one i64, 64 bits each way.
                self.expect_counts(inst, 1, 1)?;
                let (from, to) = if data.op == Opcode::F64Bits {
                    (crate::types::F64, crate::types::I64)
                } else {
                    (crate::types::I64, crate::types::F64)
                };
                if self.f.value_ty(args[0]) != from || self.f.value_ty(results[0]) != to {
                    return Err(
                        self.type_err(inst, "f64.bits is f64 to i64, f64.from_bits i64 to f64")
                    );
                }
            }
            Opcode::UmulWide => {
                // `[type.wrap.wide]`: two words in, two words out.
                self.expect_counts(inst, 2, 2)?;
                let word = |v: &Value| self.f.value_ty(*v) == crate::types::I64;
                if !args.iter().chain(&results).all(word) {
                    return Err(self.type_err(inst, "umul.wide is i64, i64 to i64, i64"));
                }
            }
            Opcode::PtrToInt => {
                // wolf-lang#565: `*T as int`, `addr`, `expose` — a pointer in, its
                // address out as one machine word.
                self.expect_counts(inst, 1, 1)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "ptr.to_int needs a ptr operand"));
                }
                if self.f.value_ty(results[0]) != crate::types::I64 {
                    return Err(self.type_err(inst, "ptr.to_int produces an i64"));
                }
            }
            Opcode::PtrFromInt => {
                // wolf-lang#565: `int as *T`, `with_exposed` — an address in, a
                // pointer with exposed provenance out.
                self.expect_counts(inst, 1, 1)?;
                if self.f.value_ty(args[0]) != crate::types::I64 {
                    return Err(self.type_err(inst, "ptr.from_int needs an i64 operand"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "ptr.from_int produces a ptr"));
                }
            }
            Opcode::PtrOff => {
                self.expect_counts(inst, 2, 1)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "ptr.off base must be ptr"));
                }
                if self.f.value_ty(args[1]) != crate::types::I64 {
                    return Err(self.type_err(inst, "ptr.off index must be i64"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "ptr.off result must be ptr"));
                }
                if !matches!(data.aux, Aux::Scale(s) if s > 0) {
                    return Err(self.type_err(inst, "ptr.off scale must be a positive constant"));
                }
            }
            Opcode::Load => {
                self.expect_counts(inst, 2, 1)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "load address must be ptr"));
                }
                if !matches!(types.get(self.f.value_ty(args[1])), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "load needs a mem token operand"));
                }
                let rty = self.f.value_ty(results[0]);
                // wolf-lang#870: a union slot loads as one blob (`load.union`);
                // aggregates still load field-wise.
                if types.is_token(rty) || matches!(types.get(rty), TypeData::Agg(_)) {
                    return Err(self.type_err(inst, "load result must be a scalar or a union"));
                }
                self.check_under_align(inst, data.aux)?;
            }
            Opcode::Store => {
                self.expect_counts(inst, 3, 1)?;
                let vty = self.f.value_ty(args[0]);
                if types.is_token(vty) || matches!(types.get(vty), TypeData::Agg(_)) {
                    return Err(self.type_err(inst, "store value must be a scalar or a union"));
                }
                if self.f.value_ty(args[1]) != crate::types::PTR {
                    return Err(self.type_err(inst, "store address must be ptr"));
                }
                if !matches!(types.get(self.f.value_ty(args[2])), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "store needs a mem token operand"));
                }
                if self.f.value_ty(results[0]) != self.f.value_ty(args[2]) {
                    return Err(
                        self.type_err(inst, "store result must be the successor of its mem token")
                    );
                }
                self.check_under_align(inst, data.aux)?;
            }
            Opcode::AggMake => {
                if results.len() != 1 {
                    return Err(self.type_err(inst, "agg.make has one result"));
                }
                let TypeData::Agg(fields) = types.get(self.f.value_ty(results[0])) else {
                    return Err(self.type_err(inst, "agg.make result must be an aggregate"));
                };
                if fields.len() != args.len() {
                    return Err(self.type_err(inst, "agg.make field count mismatch"));
                }
                for (&fty, &a) in fields.iter().zip(args.iter()) {
                    if fty != self.f.value_ty(a) {
                        return Err(self.type_err(inst, "agg.make field type mismatch"));
                    }
                }
            }
            Opcode::AggGet => {
                self.expect_counts(inst, 1, 1)?;
                let TypeData::Agg(fields) = types.get(self.f.value_ty(args[0])) else {
                    return Err(self.type_err(inst, "agg.get needs an aggregate operand"));
                };
                let Aux::Int(k) = data.aux else {
                    return Err(self.type_err(inst, "agg.get needs a field index"));
                };
                let Some(&fty) = usize::try_from(k).ok().and_then(|k| fields.get(k)) else {
                    return Err(self.type_err(inst, "agg.get field index out of range"));
                };
                if fty != self.f.value_ty(results[0]) {
                    return Err(self.type_err(inst, "agg.get result type mismatch"));
                }
            }
            // ---- union slots (wolf-lang#870) -----------------------------------
            Opcode::UnionMake => {
                self.expect_counts(inst, 1, 1)?;
                let Some(members) = types.union_members(self.f.value_ty(results[0])) else {
                    return Err(self.type_err(inst, "union.make's result must be a union slot"));
                };
                if !members.contains(&self.f.value_ty(args[0])) {
                    return Err(self.type_err(
                        inst,
                        "union.make's operand must have one of the union's member types",
                    ));
                }
            }
            Opcode::UnionView => {
                self.expect_counts(inst, 1, 1)?;
                let Some(members) = types.union_members(self.f.value_ty(args[0])) else {
                    return Err(self.type_err(inst, "union.view's operand must be a union slot"));
                };
                if !members.contains(&self.f.value_ty(results[0])) {
                    return Err(self.type_err(
                        inst,
                        "union.view's result must have one of the union's member types",
                    ));
                }
            }
            Opcode::DataAddr => {
                self.expect_counts(inst, 0, 1)?;
                let Aux::Data(idx) = data.aux else {
                    return Err(self.type_err(inst, "data.addr without a data payload"));
                };
                if self.m.data.get(idx as usize).is_none() {
                    return Err(self.type_err(inst, "data.addr names a missing data declaration"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "data.addr result must be ptr"));
                }
            }
            Opcode::FuncAddr => {
                self.expect_counts(inst, 0, 1)?;
                let Aux::Callee(ef) = data.aux else {
                    return Err(self.type_err(inst, "func.addr without a callee"));
                };
                if !self.f.ext_funcs.contains(ef) {
                    return Err(self.type_err(inst, "func.addr of an unknown callee"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "func.addr result must be ptr"));
                }
                if self.m.sigs[self.f.ext_funcs[ef].sig].variadic.is_some() {
                    return Err(
                        self.type_err(inst, "a variadic function cannot be a function value")
                    );
                }
            }
            Opcode::Call => {
                let Aux::Callee(ef) = data.aux else {
                    return Err(self.type_err(inst, "call without a callee"));
                };
                if !self.f.ext_funcs.contains(ef) {
                    return Err(self.type_err(inst, "call to an unknown callee"));
                }
                let sig = &self.m.sigs[self.f.ext_funcs[ef].sig];
                let name = &self.f.ext_funcs[ef].name;
                let call_err = |msg: String| {
                    self.fail(ErrClass::CallSig, format!("{}: {msg}", self.at_inst(inst)))
                };
                for &t in &sig.results {
                    if self.m.types.is_token(t) {
                        return Err(call_err(format!(
                            "`@{name}` declares token results; calls mint their own successor tokens"
                        )));
                    }
                }
                if args.len() != sig.params.len() {
                    return Err(call_err(format!(
                        "`@{name}` takes {} argument(s), {} passed",
                        sig.params.len(),
                        args.len()
                    )));
                }
                // A callee sig's `mem.rF` params name FORMAL regions:
                // each binds to the caller's actual region,
                // CONSISTENTLY — the substitution is checked, and the
                // successor results must come back under it.
                let mut subst: Vec<(u32, crate::types::RegionId)> = Vec::new();
                let mut succ_tokens: Vec<crate::types::TypeId> = Vec::new();
                for (i, (p, &a)) in sig.params.iter().zip(args.iter()).enumerate() {
                    let aty = self.f.value_ty(a);
                    match (self.m.types.get(p.ty), self.m.types.get(aty)) {
                        (TypeData::Mem(f), TypeData::Mem(actual)) => {
                            let f = f.as_u32();
                            let actual = *actual;
                            if let Some(&(_, prev)) = subst.iter().find(|&&(rf, _)| rf == f)
                                && prev != actual
                            {
                                return Err(call_err(format!(
                                    "token argument {i} binds `@{name}`'s formal region r{f} to {actual}, but it is already bound to {prev}",
                                )));
                            }
                            subst.push((f, actual));
                            succ_tokens.push(aty);
                        }
                        _ if p.ty == aty => {
                            if matches!(self.m.types.get(p.ty), TypeData::Io) {
                                succ_tokens.push(p.ty);
                            }
                        }
                        _ => {
                            return Err(call_err(format!(
                                "argument {i} has type {}, `@{name}` wants {}",
                                self.ty(a),
                                self.m.types.display(p.ty)
                            )));
                        }
                    }
                }
                let want_len = sig.results.len() + succ_tokens.len();
                if results.len() != want_len {
                    return Err(call_err(format!(
                        "`@{name}` produces {} result(s) (declared results + successor tokens), {} bound",
                        want_len,
                        results.len()
                    )));
                }
                for (i, (&w, &r)) in sig
                    .results
                    .iter()
                    .chain(succ_tokens.iter())
                    .zip(results.iter())
                    .enumerate()
                {
                    if w != self.f.value_ty(r) {
                        return Err(call_err(format!(
                            "result {i} has type {}, `@{name}` produces {}",
                            self.ty(r),
                            self.m.types.display(w)
                        )));
                    }
                }
            }
            Opcode::CallInd => {
                // `call` minus the name (`18931bc`): operand 0 is the callee
                // ptr, the sig rides in Aux::Sig, and the sig is
                // BY-VALUE TOKEN-FREE — fn types carry no modes and no
                // region tokens, so there is no formal-region
                // substitution and no successor minting here at all.
                let Aux::Sig(sigid) = data.aux else {
                    return Err(self.type_err(inst, "call.ind without a signature"));
                };
                if !self.m.sigs.contains(sigid) {
                    return Err(self.type_err(inst, "call.ind names a missing signature"));
                }
                let sig = &self.m.sigs[sigid];
                if sig.variadic.is_some() {
                    return Err(self.type_err(inst, "call.ind cannot carry a C variadic signature"));
                }
                let call_err = |msg: String| {
                    self.fail(ErrClass::CallSig, format!("{}: {msg}", self.at_inst(inst)))
                };
                let Some(&callee) = args.first() else {
                    return Err(call_err("call.ind needs a callee operand".to_string()));
                };
                if self.f.value_ty(callee) != crate::types::PTR {
                    return Err(call_err(format!(
                        "call.ind callee must be ptr, got {}",
                        self.ty(callee)
                    )));
                }
                for (i, p) in sig.params.iter().enumerate() {
                    if p.mode != crate::ir::Mode::Val {
                        return Err(call_err(format!(
                            "call.ind sigs are by-value (param {i} carries a mode; fn types carry none)"
                        )));
                    }
                    if self.m.types.is_token(p.ty) {
                        return Err(call_err(format!(
                            "call.ind sigs are token-free (param {i} is a token; fn types carry none)"
                        )));
                    }
                }
                for &t in &sig.results {
                    if self.m.types.is_token(t) {
                        return Err(call_err(
                            "call.ind sigs are token-free (a result is a token)".to_string(),
                        ));
                    }
                }
                let cargs = &args[1..];
                if cargs.len() != sig.params.len() {
                    return Err(call_err(format!(
                        "the signature takes {} argument(s), {} passed",
                        sig.params.len(),
                        cargs.len()
                    )));
                }
                for (i, (p, &a)) in sig.params.iter().zip(cargs).enumerate() {
                    if p.ty != self.f.value_ty(a) {
                        return Err(call_err(format!(
                            "argument {i} has type {}, the signature wants {}",
                            self.ty(a),
                            self.m.types.display(p.ty)
                        )));
                    }
                }
                if results.len() != sig.results.len() {
                    return Err(call_err(format!(
                        "the signature produces {} result(s), {} bound",
                        sig.results.len(),
                        results.len()
                    )));
                }
                for (i, (&w, &r)) in sig.results.iter().zip(results.iter()).enumerate() {
                    if w != self.f.value_ty(r) {
                        return Err(call_err(format!(
                            "result {i} has type {}, the signature produces {}",
                            self.ty(r),
                            self.m.types.display(w)
                        )));
                    }
                }
            }
            Opcode::Jmp => {
                self.expect_counts(inst, 0, 0)?;
                let Aux::Jump(edge) = data.aux else {
                    return Err(self.type_err(inst, "jmp without a target"));
                };
                self.check_edge(inst, edge)?;
            }
            Opcode::Br => {
                self.expect_counts(inst, 1, 0)?;
                if self.f.value_ty(args[0]) != crate::types::BOOL {
                    return Err(self.type_err(inst, "br condition must be bool"));
                }
                let Aux::Br(t, e) = data.aux else {
                    return Err(self.type_err(inst, "br without targets"));
                };
                self.check_edge(inst, t)?;
                self.check_edge(inst, e)?;
            }
            Opcode::Ret => {
                let sig = &self.m.sigs[self.f.sig];
                if args.len() != sig.results.len() {
                    return Err(self.type_err(
                        inst,
                        &format!(
                            "ret carries {} value(s), signature returns {}",
                            args.len(),
                            sig.results.len()
                        ),
                    ));
                }
                for (i, (&want, &a)) in sig.results.iter().zip(args.iter()).enumerate() {
                    if want != self.f.value_ty(a) {
                        return Err(self.type_err(
                            inst,
                            &format!(
                                "ret value {i} has type {}, signature returns {}",
                                self.ty(a),
                                self.m.types.display(want)
                            ),
                        ));
                    }
                }
            }
            Opcode::Trap => {
                self.expect_counts(inst, 0, 0)?;
            }
            // ---- the memory family ---------------------------
            Opcode::RegionNew => {
                self.expect_counts(inst, 0, 2)?;
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(
                        self.type_err(inst, "region.new's first result is the arena handle (ptr)")
                    );
                }
                if !matches!(types.get(self.f.value_ty(results[1])), TypeData::Mem(_)) {
                    return Err(self.type_err(
                        inst,
                        "region.new's second result is the region's first mem token",
                    ));
                }
            }
            Opcode::RegionAlloc => {
                self.expect_counts(inst, 3, 2)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "region.alloc's handle must be ptr"));
                }
                if self.f.value_ty(args[1]) != crate::types::I64 {
                    return Err(self.type_err(inst, "region.alloc's size must be i64"));
                }
                let tok = self.f.value_ty(args[2]);
                if !matches!(types.get(tok), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "region.alloc needs a mem token operand"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "region.alloc's first result must be ptr"));
                }
                if self.f.value_ty(results[1]) != tok {
                    return Err(self.type_err(
                        inst,
                        "region.alloc's second result must be the successor of its mem token",
                    ));
                }
            }
            Opcode::RegionFree => {
                self.expect_counts(inst, 2, 0)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "region.free's handle must be ptr"));
                }
                if !matches!(types.get(self.f.value_ty(args[1])), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "region.free needs a mem token operand"));
                }
            }
            Opcode::RcDup | Opcode::RcDrop => {
                self.expect_counts(inst, 2, 1)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "rc ops take a ptr to the cell"));
                }
                let tok = self.f.value_ty(args[1]);
                if !matches!(types.get(tok), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "rc ops need a mem token operand"));
                }
                if self.f.value_ty(results[0]) != tok {
                    return Err(
                        self.type_err(inst, "rc ops produce the successor of their mem token")
                    );
                }
            }
            Opcode::SyncFreeze => {
                self.expect_counts(inst, 2, 1)?;
                if self.f.value_ty(args[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "sync.freeze's handle must be ptr"));
                }
                let tok = self.f.value_ty(args[1]);
                if !matches!(types.get(tok), TypeData::Mem(_)) {
                    return Err(self.type_err(inst, "sync.freeze needs a mem token operand"));
                }
                if self.f.value_ty(results[0]) != tok {
                    return Err(self.type_err(
                        inst,
                        "sync.freeze produces the frozen token of the same region",
                    ));
                }
            }
            Opcode::StackAlloc => {
                self.expect_counts(inst, 1, 2)?;
                if self.f.value_ty(args[0]) != crate::types::I64 {
                    return Err(self.type_err(inst, "stack.alloc's size must be i64"));
                }
                let ValueDef::Result(di, 0) = self.f.values[args[0]].def else {
                    return Err(self.type_err(inst, "stack.alloc's size must be an iconst"));
                };
                if self.f.insts[di].op != Opcode::Iconst {
                    return Err(self.type_err(inst, "stack.alloc's size must be an iconst"));
                }
                if self.f.value_ty(results[0]) != crate::types::PTR {
                    return Err(self.type_err(inst, "stack.alloc's first result must be ptr"));
                }
                if !matches!(types.get(self.f.value_ty(results[1])), TypeData::Mem(_)) {
                    return Err(
                        self.type_err(inst, "stack.alloc's second result is the slot's mem token")
                    );
                }
            }
            Opcode::RegionForeign => {
                self.expect_counts(inst, 0, 1)?;
                if !matches!(types.get(self.f.value_ty(results[0])), TypeData::Mem(_)) {
                    return Err(self.type_err(
                        inst,
                        "region.foreign's only result is the foreign region's mem token",
                    ));
                }
                // The role immediate is a CLOSED set (`430f5a4`): it is the
                // only thing that decides whether two foreign roots may
                // alias, so an unknown one has no answer to give.
                let Aux::Int(code) = self.f.insts[inst].aux else {
                    return Err(self.type_err(
                        inst,
                        "region.foreign carries a role immediate (0 = header, 1 = buffer)",
                    ));
                };
                if ForeignRole::from_code(code).is_none() {
                    return Err(self.type_err(
                        inst,
                        "region.foreign's role must be 0 (header) or 1 (buffer)",
                    ));
                }
            }
            // ---- error unions ---------------------------
            Opcode::EuMakeOk => {
                if results.len() != 1 {
                    return Err(self.type_err(inst, "eu.make.ok produces exactly one result"));
                }
                let TypeData::Eu { ok, .. } = types.get(self.f.value_ty(results[0])) else {
                    return Err(
                        self.type_err(inst, "eu.make.ok's result must be an error-union type")
                    );
                };
                match ok {
                    Some(t) => {
                        if args.len() != 1 {
                            return Err(self.type_err(
                                inst,
                                "eu.make.ok takes exactly the ok payload as its operand",
                            ));
                        }
                        if self.f.value_ty(args[0]) != *t {
                            return Err(self.type_err(
                                inst,
                                "eu.make.ok's operand must have the union's ok type",
                            ));
                        }
                    }
                    None => {
                        if !args.is_empty() {
                            return Err(self.type_err(
                                inst,
                                "eu.make.ok over a unit ok half takes no operand",
                            ));
                        }
                    }
                }
            }
            Opcode::EuMakeErr => {
                if results.len() != 1 {
                    return Err(self.type_err(inst, "eu.make.err produces exactly one result"));
                }
                let TypeData::Eu { slots, .. } = types.get(self.f.value_ty(results[0])).clone()
                else {
                    return Err(
                        self.type_err(inst, "eu.make.err's result must be an error-union type")
                    );
                };
                if args.is_empty() {
                    return Err(self.type_err(inst, "eu.make.err takes the error tag (i64) first"));
                }
                if self.f.value_ty(args[0]) != crate::types::I64 {
                    return Err(self.type_err(inst, "eu.make.err's tag operand must be i64"));
                }
                if args.len() - 1 > slots.len() {
                    return Err(self.type_err(
                        inst,
                        "eu.make.err passes more payloads than the union has slots",
                    ));
                }
                for (i, &a) in args[1..].iter().enumerate() {
                    if self.f.value_ty(a) != slots[i] {
                        return Err(self.type_err(
                            inst,
                            &format!("eu.make.err's payload {i} does not match slot {i}'s type"),
                        ));
                    }
                }
            }
            Opcode::EuIsErr => {
                self.expect_counts(inst, 1, 1)?;
                if !matches!(types.get(self.f.value_ty(args[0])), TypeData::Eu { .. }) {
                    return Err(self.type_err(inst, "eu.is_err's operand must be an error union"));
                }
                if self.f.value_ty(results[0]) != crate::types::BOOL {
                    return Err(self.type_err(inst, "eu.is_err's result must be bool"));
                }
            }
            Opcode::EuOk => {
                self.expect_counts(inst, 1, 1)?;
                let TypeData::Eu { ok, .. } = types.get(self.f.value_ty(args[0])) else {
                    return Err(self.type_err(inst, "eu.ok's operand must be an error union"));
                };
                let Some(t) = ok else {
                    return Err(self.type_err(inst, "eu.ok on a unit ok half extracts nothing"));
                };
                if self.f.value_ty(results[0]) != *t {
                    return Err(self.type_err(inst, "eu.ok's result must have the ok type"));
                }
            }
            Opcode::EuErr => {
                self.expect_counts(inst, 1, 1)?;
                let TypeData::Eu { slots, .. } = types.get(self.f.value_ty(args[0])).clone() else {
                    return Err(self.type_err(inst, "eu.err's operand must be an error union"));
                };
                match data.aux {
                    Aux::None => {
                        if self.f.value_ty(results[0]) != crate::types::I64 {
                            return Err(self.type_err(inst, "eu.err's tag result must be i64"));
                        }
                    }
                    Aux::Int(k) => {
                        let Some(&slot) = usize::try_from(k).ok().and_then(|k| slots.get(k)) else {
                            return Err(self.type_err(
                                inst,
                                &format!(
                                    "eu.err names slot {k}, but the union has {} slot(s)",
                                    slots.len()
                                ),
                            ));
                        };
                        if self.f.value_ty(results[0]) != slot {
                            return Err(self.type_err(
                                inst,
                                &format!("eu.err's result must have slot {k}'s type"),
                            ));
                        }
                    }
                    _ => {
                        return Err(self.type_err(inst, "eu.err carries no such payload"));
                    }
                }
            }
            _ => {
                debug_assert!(data.op.is_reserved(), "unhandled opcode in type check");
            }
        }
        Ok(())
    }

    fn same_tys(&self, inst: Inst, vals: &[Value]) -> VResult {
        let first = self.f.value_ty(vals[0]);
        for &v in &vals[1..] {
            if self.f.value_ty(v) != first {
                return Err(self.type_err(inst, "operand/result types must agree"));
            }
        }
        Ok(())
    }

    // ---- dominance -----------------------------------------------------

    fn check_dominance(&self) -> VResult {
        // Reachability already verified: every block is reachable, and
        // `self.rpo` is an RPO.
        let rpo = &self.rpo;
        let nb = self.f.blocks.len();
        let mut rpo_num = vec![usize::MAX; nb];
        for (i, &b) in rpo.iter().enumerate() {
            rpo_num[b.index()] = i;
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        let mut pred_blocks: Vec<Vec<Block>> = vec![Vec::new(); nb];
        let mut has_back_edge = false;
        for &b in rpo {
            let bi = b.index();
            let bp = rpo_num[bi];
            let (n, succs) = block_succs(self.f, b);
            for &s in &succs[..n] {
                let si = s.index();
                if rpo_num[si] <= bp {
                    has_back_edge = true;
                }
                preds[si].push(bi);
                pred_blocks[si].push(b);
            }
        }
        let entry = self.f.entry().expect("layout checked").index();
        // Cooper–Harvey–Kennedy iterative idoms over dense block indices.
        let mut idom = vec![usize::MAX; nb];
        idom[entry] = entry;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in rpo.iter().skip(1) {
                let bi = b.index();
                let mut new_idom = usize::MAX;
                for &p in &preds[bi] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect_dense(&idom, &rpo_num, new_idom, p)
                    };
                }
                if new_idom != usize::MAX && idom[bi] != new_idom {
                    idom[bi] = new_idom;
                    changed = true;
                }
            }
        }
        // Build Euler tour (pre, post) spans over the dominator tree for O(1) dominance queries.
        let mut kids: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for (bi, &d) in idom.iter().enumerate() {
            if d != usize::MAX && bi != d {
                kids[d].push(bi);
            }
        }
        let mut span = vec![(0u32, 0u32); nb];
        let mut clock = 0u32;
        let mut stack: Vec<(usize, usize)> = vec![(entry, 0)];
        span[entry].0 = clock;
        while let Some(top) = stack.last_mut() {
            let (b, next) = (top.0, top.1);
            if next < kids[b].len() {
                let c = kids[b][next];
                top.1 += 1;
                clock += 1;
                span[c].0 = clock;
                stack.push((c, 0));
            } else {
                clock += 1;
                span[b].1 = clock;
                stack.pop();
            }
        }
        let dominates = |a: Block, b: Block| -> bool {
            self.dom_steps.set(self.dom_steps.get() + 1);
            if a == b {
                return true;
            }
            let (apre, apost) = span[a.index()];
            let (bpre, bpost) = span[b.index()];
            apre < bpre && bpost < apost
        };
        let check_use = |b: Block, pos: usize, inst: Inst, v: Value| -> VResult {
            let ok = match self.f.values[v].def {
                // A value's `def` records where it was BORN, and
                // for a block parameter that record survives the
                // parameter's removal — the Braun trivial-φ test
                // drops params, and a use the rewrite missed
                // would otherwise pass a dominance test against
                // a slot nothing occupies any more (`810973c`, #66:
                // exactly that reached the printer, which named
                // the value and could not define it). So require
                // the parameter to still BE the block's
                // parameter at that index.
                ValueDef::Param(db, di) => {
                    self.f.vpool.get_at(self.f.blocks[db].params, di as usize) == Some(v)
                        && dominates(db, b)
                }
                ValueDef::Result(di, _) => match self.place_of(di) {
                    Some((db, dk)) => {
                        if db == b {
                            dk < pos
                        } else {
                            dominates(db, b)
                        }
                    }
                    None => false,
                },
            };
            if !ok {
                return Err(self.fail(
                    ErrClass::Dominance,
                    format!(
                        "{}: {} is not dominated by its definition",
                        self.at_inst(inst),
                        self.canon().value(v)
                    ),
                ));
            }
            Ok(())
        };
        // Check every use without allocating a per-instruction Vec.
        for &b in rpo {
            for (pos, &inst) in self.f.blocks[b].insts.iter().enumerate() {
                let data = &self.f.insts[inst];
                for v in self.f.vpool.iter(data.args) {
                    check_use(b, pos, inst, v)?;
                }
                match data.aux {
                    Aux::Jump(e) => {
                        for v in self.f.vpool.iter(e.args) {
                            check_use(b, pos, inst, v)?;
                        }
                    }
                    Aux::Br(t, e) => {
                        for v in self.f.vpool.iter(t.args) {
                            check_use(b, pos, inst, v)?;
                        }
                        for v in self.f.vpool.iter(e.args) {
                            check_use(b, pos, inst, v)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        *self.dom_span.borrow_mut() = span;
        *self.preds.borrow_mut() = pred_blocks;
        self.has_back_edge.set(has_back_edge);
        Ok(())
    }

    // ---- token linearity ----------------------------------------------

    /// Visit the distinct token operands `inst` CONSUMES along with whether
    /// consumption happens at the instruction itself (`None`) or on specific
    /// branch/jump outgoing edge targets (`Some((len, targets))`), avoiding
    /// quadratic rescanning on wide calls/edges.
    fn for_each_consumed_token(
        &self,
        inst: Inst,
        mut f: impl FnMut(Value, Option<(u8, [Block; 2])>) -> VResult,
    ) -> VResult {
        let data = &self.f.insts[inst];
        let is_tok = |v: Value| self.m.types.is_token(self.f.value_ty(v));
        let dummy = Block::new(0);
        match data.op {
            Opcode::Store | Opcode::RegionAlloc => {
                if let Some(tok) = self.f.vpool.get_at(data.args, 2)
                    && is_tok(tok)
                {
                    f(tok, None)?;
                }
            }
            Opcode::RegionFree
            | Opcode::RcDup
            | Opcode::RcDrop
            | Opcode::SyncFreeze
            | Opcode::VaArg
            | Opcode::VaEnd => {
                if let Some(tok) = self.f.vpool.get_at(data.args, 1)
                    && is_tok(tok)
                {
                    f(tok, None)?;
                }
            }
            Opcode::Call => {
                let mut toks: Vec<Value> = self
                    .f
                    .vpool
                    .iter(data.args)
                    .filter(|&a| is_tok(a))
                    .collect();
                if toks.len() > 1 {
                    let mut seen: HashSet<Value> = HashSet::with_capacity(toks.len());
                    toks.retain(|&v| seen.insert(v));
                }
                for a in toks {
                    f(a, None)?;
                }
            }
            Opcode::Jmp => {
                if let Aux::Jump(e) = data.aux {
                    let mut toks: Vec<Value> =
                        self.f.vpool.iter(e.args).filter(|&a| is_tok(a)).collect();
                    if toks.len() > 1 {
                        let mut seen: HashSet<Value> = HashSet::with_capacity(toks.len());
                        toks.retain(|&v| seen.insert(v));
                    }
                    let edge = Some((1u8, [e.block, dummy]));
                    for a in toks {
                        f(a, edge)?;
                    }
                }
            }
            Opcode::Br => {
                if let Aux::Br(t, e) = data.aux {
                    // A `br` may pass one token along one or BOTH of its edges;
                    // preserve encounter order while deduplicating in O(k).
                    let mut order: Vec<Value> = Vec::new();
                    let mut mask: HashMap<Value, u8> = HashMap::new();
                    for a in self.f.vpool.iter(t.args) {
                        if is_tok(a) {
                            let entry = mask.entry(a).or_insert_with(|| {
                                order.push(a);
                                0
                            });
                            *entry |= 1;
                        }
                    }
                    for a in self.f.vpool.iter(e.args) {
                        if is_tok(a) {
                            let entry = mask.entry(a).or_insert_with(|| {
                                order.push(a);
                                0
                            });
                            *entry |= 2;
                        }
                    }
                    for a in order {
                        let edge = match mask[&a] {
                            1 => Some((1u8, [t.block, dummy])),
                            2 => Some((1u8, [e.block, dummy])),
                            _ => Some((2u8, [t.block, e.block])),
                        };
                        f(a, edge)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Check both token linearity (no token consumed twice on one path) and
    /// token order (no load reading a token after it is consumed), without
    /// repeating shared-path walks per token or allocating per-`(from, avoid)`
    /// bitsets.
    ///
    /// Linearity is PER PATH: a token may have several consumers when they
    /// sit on mutually exclusive paths, and reaching one again through the
    /// token's defining block does not count, because re-entering it
    /// redefines the value. A token passed as a branch-edge argument is
    /// consumed ON that edge, iff it is taken. Locating it at the branch
    /// instead put it BEFORE the edge decision and rejected valid
    /// loop-closed token routing (#142: the header `br` passes the current
    /// token to the exit target while the body arm consumes it).
    ///
    /// For reducible CFGs, every query "does `s` reach `v` in `G \ {d}`" for
    /// `s, v in D(d) \ {d}` reduces exactly to reachability from
    /// `s_hat = top_loop_below(s, d).unwrap_or(s)` to `v` in the single
    /// back-edge-free DAG `G_fwd` (computed once per function alongside
    /// Tarjan's loop-nesting forest and 4-DFS reachability intervals). Any
    /// rare false positive surviving the 4-interval / 2D prefix-min filter is
    /// resolved via grouped pruned BFS on `G_fwd`. Irreducible CFGs fall back
    /// to an exact SCC-pruned 2-color backward BFS on `G \ {d}`.
    fn check_tokens(&self) -> VResult {
        #[derive(Clone, Copy)]
        struct ConsumeSite {
            inst: Inst,
            blk: Block,
            pos: usize,
            edge: Option<(u8, [Block; 2])>,
        }

        let mut consumed: HashMap<Value, Vec<ConsumeSite>> = HashMap::new();
        let mut consumed_order: Vec<Value> = Vec::new();
        for &b in &self.f.layout {
            for (pos, &inst) in self.f.blocks[b].insts.iter().enumerate() {
                self.for_each_consumed_token(inst, |tok, edge| {
                    if let ValueDef::Result(di, _) = self.f.values[tok].def
                        && self.f.insts[di].op == Opcode::SyncFreeze
                    {
                        return Err(self.fail(
                            ErrClass::FrozenToken,
                            format!(
                                "frozen token {} (from {}) used in a consuming position: {}",
                                self.canon().value(tok),
                                self.at_inst(di),
                                self.at_inst(inst)
                            ),
                        ));
                    }
                    consumed
                        .entry(tok)
                        .or_insert_with(|| {
                            consumed_order.push(tok);
                            Vec::new()
                        })
                        .push(ConsumeSite {
                            inst,
                            blk: b,
                            pos,
                            edge,
                        });
                    Ok(())
                })?;
            }
        }
        if consumed.is_empty() {
            return Ok(());
        }

        let dom_span = self.dom_span.borrow();
        let preds = self.preds.borrow();
        let nb = self.f.blocks.len();
        let dummy_inst = Inst::new(0);
        let dominates = |a: usize, b: usize| -> bool {
            a == b || (dom_span[a].0 < dom_span[b].0 && dom_span[b].1 < dom_span[a].1)
        };

        // ---- 1. TokenLinearity (checked across all tokens before TokenOrder) ----
        let mut seen_blk_stamp = vec![0u32; nb];
        let mut seen_blk_inst = vec![dummy_inst; nb];
        let mut epoch = 0u32;
        let mut lin_cands: Vec<Value> = Vec::new();
        for &tok in &consumed_order {
            let sites = &consumed[&tok];
            if sites.len() < 2 {
                continue;
            }
            epoch = epoch.wrapping_add(1);
            if epoch == 0 {
                seen_blk_stamp.fill(0);
                epoch = 1;
            }
            let def_idx = self.def_block_of(tok).index();
            let mut any_start = false;
            for site in sites {
                let bi = site.blk.index();
                if seen_blk_stamp[bi] == epoch {
                    let prev = seen_blk_inst[bi];
                    return Err(self.fail(
                        ErrClass::TokenLinearity,
                        format!(
                            "effect token {} consumed twice on one path: by {} and by {}",
                            self.canon().value(tok),
                            self.at_inst(prev),
                            self.at_inst(site.inst)
                        ),
                    ));
                }
                seen_blk_stamp[bi] = epoch;
                seen_blk_inst[bi] = site.inst;
                if !any_start {
                    match site.edge {
                        None => {
                            let (ns, succs) = block_succs(self.f, site.blk);
                            any_start = succs[..ns].iter().any(|&s| {
                                let si = s.index();
                                si != def_idx && dominates(def_idx, si)
                            });
                        }
                        Some((len, ts)) => {
                            any_start = ts[..len as usize].iter().any(|&t| {
                                let ti = t.index();
                                ti != def_idx && dominates(def_idx, ti)
                            });
                        }
                    }
                }
            }
            if any_start {
                lin_cands.push(tok);
            }
        }

        // Lazily construct the shared function-wide reachability oracle only
        // when at least one token actually has a cross-block query.
        let mut oracle: Option<TokenReachOracle> = None;

        if !lin_cands.is_empty() {
            let orc = oracle.get_or_insert_with(|| {
                TokenReachOracle::build(
                    self.f,
                    &self.rpo,
                    &dom_span,
                    &preds,
                    self.has_back_edge.get(),
                    &self.reach_steps,
                )
            });
            match &orc.kind {
                OracleKind::Reducible(dag) => {
                    struct MultiLinSurv {
                        tok: Value,
                        starts: Vec<(usize, usize, Inst)>,
                    }
                    // Single-start survivors grouped by effective start block `s_hat`.
                    let mut single_by_start: HashMap<usize, Vec<(Value, usize, Inst)>> =
                        HashMap::new();
                    let mut single_start_order: Vec<usize> = Vec::new();
                    // Multi-start surviving tokens handled via one pruned 2-color BFS each.
                    let mut multi_surv: Vec<MultiLinSurv> = Vec::new();

                    for &tok in &lin_cands {
                        let sites = &consumed[&tok];
                        let def_idx = self.def_block_of(tok).index();
                        epoch = epoch.wrapping_add(1);
                        if epoch == 0 {
                            seen_blk_stamp.fill(0);
                            epoch = 1;
                        }
                        let mut targets: Vec<(usize, Inst)> = Vec::with_capacity(sites.len());
                        for site in sites {
                            let bi = site.blk.index();
                            seen_blk_stamp[bi] = epoch;
                            seen_blk_inst[bi] = site.inst;
                            targets.push((bi, site.inst));
                        }
                        let filter = TargetFilter::new(dag, &targets);
                        let mut surv: Vec<(usize, usize, Inst)> = Vec::new();
                        for site in sites {
                            self.token_checks.set(self.token_checks.get() + 1);
                            let cb = site.blk.index();
                            let (n_raw, raw_starts) = match site.edge {
                                None => block_succs(self.f, site.blk),
                                Some((len, ts)) => (len as usize, ts),
                            };
                            for &raw in &raw_starts[..n_raw] {
                                let ri = raw.index();
                                if ri == def_idx || !dominates(def_idx, ri) {
                                    continue;
                                }
                                let s_hat = dag.effective_start(ri, def_idx, &dom_span);
                                // Immediate O(1) hit if `s_hat` is another consumer's block.
                                if seen_blk_stamp[s_hat] == epoch
                                    && seen_blk_inst[s_hat] != site.inst
                                {
                                    return Err(self.fail(
                                        ErrClass::TokenLinearity,
                                        format!(
                                            "effect token {} consumed twice on one path: by {} and by {}",
                                            self.canon().value(tok),
                                            self.at_inst(site.inst),
                                            self.at_inst(seen_blk_inst[s_hat])
                                        ),
                                    ));
                                }
                                if filter.may_reach_any(dag, s_hat, Some(cb)) {
                                    surv.push((s_hat, cb, site.inst));
                                }
                            }
                        }
                        if surv.len() == 1 {
                            let (s_hat, cb, cinst) = surv[0];
                            single_by_start
                                .entry(s_hat)
                                .or_insert_with(|| {
                                    single_start_order.push(s_hat);
                                    Vec::new()
                                })
                                .push((tok, cb, cinst));
                        } else if surv.len() > 1 {
                            multi_surv.push(MultiLinSurv { tok, starts: surv });
                        }
                    }

                    // Resolve grouped single-start survivors (one pruned forward BFS per unique `s_hat`).
                    if !single_start_order.is_empty() {
                        let mut rstamp = vec![0u32; nb];
                        let mut repoch = 0u32;
                        let mut q: Vec<usize> = Vec::new();
                        for s_hat in single_start_order {
                            let group = &single_by_start[&s_hat];
                            let mut min_p1 = u32::MAX;
                            let mut min_p2 = u32::MAX;
                            let mut max_rp1 = 0u32;
                            let mut max_rp2 = 0u32;
                            for &(tok, cb, _) in group {
                                for site in &consumed[&tok] {
                                    let bi = site.blk.index();
                                    if bi == cb {
                                        continue;
                                    }
                                    min_p1 = min_p1.min(dag.post1[bi]);
                                    min_p2 = min_p2.min(dag.post2[bi]);
                                    max_rp1 = max_rp1.max(dag.rpost1[bi]);
                                    max_rp2 = max_rp2.max(dag.rpost2[bi]);
                                }
                            }
                            if min_p1 == u32::MAX {
                                continue;
                            }
                            repoch = repoch.wrapping_add(1);
                            if repoch == 0 {
                                rstamp.fill(0);
                                repoch = 1;
                            }
                            dag.pruned_fwd_bfs(
                                s_hat,
                                min_p1,
                                min_p2,
                                max_rp1,
                                max_rp2,
                                &mut rstamp,
                                repoch,
                                &mut q,
                                &self.reach_steps,
                            );
                            for &(tok, cb, cinst) in group {
                                for site in &consumed[&tok] {
                                    let bi = site.blk.index();
                                    if bi != cb && rstamp[bi] == repoch {
                                        return Err(self.fail(
                                            ErrClass::TokenLinearity,
                                            format!(
                                                "effect token {} consumed twice on one path: by {} and by {}",
                                                self.canon().value(tok),
                                                self.at_inst(cinst),
                                                self.at_inst(site.inst)
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                    }

                    // Resolve rare multi-start survivors via one pruned 2-color backward BFS per token.
                    if !multi_surv.is_empty() {
                        let mut stamp_c = vec![0u32; nb];
                        let mut c1 = vec![dummy_inst; nb];
                        let mut c2: Vec<Option<Inst>> = vec![None; nb];
                        let mut q: Vec<(usize, Inst)> = Vec::new();
                        let mut c_epoch = 0u32;
                        for MultiLinSurv { tok, starts: surv } in multi_surv {
                            c_epoch = c_epoch.wrapping_add(1);
                            if c_epoch == 0 {
                                stamp_c.fill(0);
                                c_epoch = 1;
                            }
                            let mut max_p1 = 0u32;
                            let mut max_p2 = 0u32;
                            let mut min_rp1 = u32::MAX;
                            let mut min_rp2 = u32::MAX;
                            for &(s_hat, _, _) in &surv {
                                max_p1 = max_p1.max(dag.post1[s_hat]);
                                max_p2 = max_p2.max(dag.post2[s_hat]);
                                min_rp1 = min_rp1.min(dag.rpost1[s_hat]);
                                min_rp2 = min_rp2.min(dag.rpost2[s_hat]);
                            }
                            q.clear();
                            for site in &consumed[&tok] {
                                let bi = site.blk.index();
                                if dag.post1[bi] <= max_p1
                                    && dag.post2[bi] <= max_p2
                                    && dag.rpost1[bi] >= min_rp1
                                    && dag.rpost2[bi] >= min_rp2
                                {
                                    stamp_c[bi] = c_epoch;
                                    c1[bi] = site.inst;
                                    c2[bi] = None;
                                    q.push((bi, site.inst));
                                }
                            }
                            let mut head = 0usize;
                            while head < q.len() {
                                let (v, color) = q[head];
                                head += 1;
                                self.reach_steps.set(self.reach_steps.get() + 1);
                                for &p in &dag.fwd_preds[v] {
                                    if dag.post1[p] > max_p1
                                        || dag.post2[p] > max_p2
                                        || dag.rpost1[p] < min_rp1
                                        || dag.rpost2[p] < min_rp2
                                    {
                                        continue;
                                    }
                                    if stamp_c[p] != c_epoch {
                                        stamp_c[p] = c_epoch;
                                        c1[p] = color;
                                        c2[p] = None;
                                        q.push((p, color));
                                    } else if c1[p] != color && c2[p].is_none() {
                                        c2[p] = Some(color);
                                        q.push((p, color));
                                    }
                                }
                            }
                            for (s_hat, _, cinst) in surv {
                                if stamp_c[s_hat] != c_epoch {
                                    continue;
                                }
                                let other = if c1[s_hat] != cinst {
                                    Some(c1[s_hat])
                                } else {
                                    c2[s_hat]
                                };
                                if let Some(b) = other {
                                    return Err(self.fail(
                                        ErrClass::TokenLinearity,
                                        format!(
                                            "effect token {} consumed twice on one path: by {} and by {}",
                                            self.canon().value(tok),
                                            self.at_inst(cinst),
                                            self.at_inst(b)
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
                OracleKind::Irreducible(scc_dag) => {
                    let mut stamp_c = vec![0u32; nb];
                    let mut c1 = vec![dummy_inst; nb];
                    let mut c2: Vec<Option<Inst>> = vec![None; nb];
                    let mut q: Vec<(usize, Inst)> = Vec::new();
                    let mut c_epoch = 0u32;
                    for &tok in &lin_cands {
                        let sites = &consumed[&tok];
                        let def_idx = self.def_block_of(tok).index();
                        let targets: Vec<(usize, Inst)> =
                            sites.iter().map(|s| (s.blk.index(), s.inst)).collect();
                        let scc_filter = SccTargetFilter::new(scc_dag, &targets);
                        let mut surv: Vec<(usize, Inst)> = Vec::new();
                        for site in sites {
                            self.token_checks.set(self.token_checks.get() + 1);
                            let cb = site.blk.index();
                            let (n_raw, raw_starts) = match site.edge {
                                None => block_succs(self.f, site.blk),
                                Some((len, ts)) => (len as usize, ts),
                            };
                            for &raw in &raw_starts[..n_raw] {
                                let ri = raw.index();
                                if ri != def_idx
                                    && dominates(def_idx, ri)
                                    && scc_filter.may_reach_any(scc_dag, ri, Some(cb))
                                {
                                    surv.push((ri, site.inst));
                                }
                            }
                        }
                        if surv.is_empty() {
                            continue;
                        }
                        c_epoch = c_epoch.wrapping_add(1);
                        if c_epoch == 0 {
                            stamp_c.fill(0);
                            c_epoch = 1;
                        }
                        q.clear();
                        for site in sites {
                            let bi = site.blk.index();
                            if bi != def_idx {
                                stamp_c[bi] = c_epoch;
                                c1[bi] = site.inst;
                                c2[bi] = None;
                                q.push((bi, site.inst));
                            }
                        }
                        let mut head = 0usize;
                        while head < q.len() {
                            let (v, color) = q[head];
                            head += 1;
                            self.reach_steps.set(self.reach_steps.get() + 1);
                            for &p in &preds[v] {
                                let pi = p.index();
                                if pi == def_idx || !dominates(def_idx, pi) {
                                    continue;
                                }
                                if stamp_c[pi] != c_epoch {
                                    stamp_c[pi] = c_epoch;
                                    c1[pi] = color;
                                    c2[pi] = None;
                                    q.push((pi, color));
                                } else if c1[pi] != color && c2[pi].is_none() {
                                    c2[pi] = Some(color);
                                    q.push((pi, color));
                                }
                            }
                        }
                        for (start, cinst) in surv {
                            if stamp_c[start] != c_epoch {
                                continue;
                            }
                            let other = if c1[start] != cinst {
                                Some(c1[start])
                            } else {
                                c2[start]
                            };
                            if let Some(b) = other {
                                return Err(self.fail(
                                    ErrClass::TokenLinearity,
                                    format!(
                                        "effect token {} consumed twice on one path: by {} and by {}",
                                        self.canon().value(tok),
                                        self.at_inst(cinst),
                                        self.at_inst(b)
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }

        // ---- 2. TokenOrder: no Load reading a token after consumption ----
        let mut loads_by_tok: HashMap<Value, Vec<(Block, usize, Inst)>> = HashMap::new();
        for &b in &self.f.layout {
            for (pos, &inst) in self.f.blocks[b].insts.iter().enumerate() {
                if self.f.insts[inst].op != Opcode::Load {
                    continue;
                }
                let Some(tok) = self.f.vpool.get_at(self.f.insts[inst].args, 1) else {
                    continue;
                };
                if consumed.contains_key(&tok) {
                    loads_by_tok.entry(tok).or_default().push((b, pos, inst));
                }
            }
        }
        if loads_by_tok.is_empty() {
            return Ok(());
        }

        let mut in_blk_stamp = vec![0u32; nb];
        let mut in_blk_cpos = vec![0usize; nb];
        let mut in_blk_cinst = vec![dummy_inst; nb];
        let mut l_epoch = 0u32;
        // Distinct cross-block load blocks (excluding `def_block`) per token
        // that also has at least one post-consumption start in `D(d) \ {d}`.
        let mut ord_cands: Vec<(Value, Vec<(usize, Inst)>)> = Vec::new();
        let mut ld_blk_stamp = vec![0u32; nb];

        for &tok in &consumed_order {
            let Some(loads) = loads_by_tok.get(&tok) else {
                continue;
            };
            let sites = &consumed[&tok];
            let def_idx = self.def_block_of(tok).index();
            l_epoch = l_epoch.wrapping_add(1);
            if l_epoch == 0 {
                in_blk_stamp.fill(0);
                ld_blk_stamp.fill(0);
                l_epoch = 1;
            }

            let mut any_start = false;
            for site in sites {
                if site.edge.is_none() {
                    let ci = site.blk.index();
                    in_blk_stamp[ci] = l_epoch;
                    in_blk_cpos[ci] = site.pos;
                    in_blk_cinst[ci] = site.inst;
                }
                if !any_start {
                    match site.edge {
                        None => {
                            let (ns, succs) = block_succs(self.f, site.blk);
                            any_start = succs[..ns].iter().any(|&s| {
                                let si = s.index();
                                si != def_idx && dominates(def_idx, si)
                            });
                        }
                        Some((len, ts)) => {
                            any_start = ts[..len as usize].iter().any(|&t| {
                                let ti = t.index();
                                ti != def_idx && dominates(def_idx, ti)
                            });
                        }
                    }
                }
            }

            let mut cross_loads: Vec<(usize, Inst)> = Vec::new();
            for &(lb, lpos, linst) in loads {
                self.token_checks.set(self.token_checks.get() + 1);
                let li = lb.index();
                if in_blk_stamp[li] == l_epoch && in_blk_cpos[li] < lpos {
                    return Err(self.fail(
                        ErrClass::TokenOrder,
                        format!(
                            "token {} is read by {} after being consumed by {} — no live token, no loads",
                            self.canon().value(tok),
                            self.at_inst(linst),
                            self.at_inst(in_blk_cinst[li])
                        ),
                    ));
                }
                if any_start && li != def_idx && ld_blk_stamp[li] != l_epoch {
                    ld_blk_stamp[li] = l_epoch;
                    cross_loads.push((li, linst));
                }
            }
            if any_start && !cross_loads.is_empty() {
                ord_cands.push((tok, cross_loads));
            }
        }

        if ord_cands.is_empty() {
            return Ok(());
        }

        let orc = oracle.get_or_insert_with(|| {
            TokenReachOracle::build(
                self.f,
                &self.rpo,
                &dom_span,
                &preds,
                self.has_back_edge.get(),
                &self.reach_steps,
            )
        });
        match &orc.kind {
            OracleKind::Reducible(dag) => {
                struct MultiOrdSurv {
                    tok: Value,
                    cross_loads: Vec<(usize, Inst)>,
                    starts: Vec<(usize, Option<usize>, Inst)>,
                }
                // Single-load-block survivors: `(s_hat, lb, tok, cinst, linst)`.
                let mut pair_surv: Vec<(usize, usize, Value, Inst, Inst)> = Vec::new();
                // Multi-load-block survivors: handled via one pruned 2-color BFS each.
                let mut multi_surv: Vec<MultiOrdSurv> = Vec::new();

                for (tok, cross_loads) in ord_cands {
                    let sites = &consumed[&tok];
                    let def_idx = self.def_block_of(tok).index();
                    if cross_loads.len() == 1 {
                        let (lb, linst) = cross_loads[0];
                        for site in sites {
                            self.token_checks.set(self.token_checks.get() + 1);
                            let exclude = site.edge.is_none().then_some(site.blk.index());
                            if exclude == Some(lb) {
                                continue;
                            }
                            let (n_raw, raw_starts) = match site.edge {
                                None => block_succs(self.f, site.blk),
                                Some((len, ts)) => (len as usize, ts),
                            };
                            for &raw in &raw_starts[..n_raw] {
                                let ri = raw.index();
                                if ri == def_idx || !dominates(def_idx, ri) {
                                    continue;
                                }
                                let s_hat = dag.effective_start(ri, def_idx, &dom_span);
                                if s_hat == lb {
                                    return Err(self.fail(
                                        ErrClass::TokenOrder,
                                        format!(
                                            "token {} is read by {} after being consumed by {} — no live token, no loads",
                                            self.canon().value(tok),
                                            self.at_inst(linst),
                                            self.at_inst(site.inst)
                                        ),
                                    ));
                                }
                                if dag.maybe_reaches(s_hat, lb) {
                                    pair_surv.push((s_hat, lb, tok, site.inst, linst));
                                }
                            }
                        }
                    } else {
                        l_epoch = l_epoch.wrapping_add(1);
                        if l_epoch == 0 {
                            ld_blk_stamp.fill(0);
                            l_epoch = 1;
                        }
                        for &(lb, linst) in &cross_loads {
                            ld_blk_stamp[lb] = l_epoch;
                            in_blk_cinst[lb] = linst;
                        }
                        let filter = TargetFilter::new(dag, &cross_loads);
                        let mut surv: Vec<(usize, Option<usize>, Inst)> = Vec::new();
                        for site in sites {
                            self.token_checks.set(self.token_checks.get() + 1);
                            let exclude = site.edge.is_none().then_some(site.blk.index());
                            let (n_raw, raw_starts) = match site.edge {
                                None => block_succs(self.f, site.blk),
                                Some((len, ts)) => (len as usize, ts),
                            };
                            for &raw in &raw_starts[..n_raw] {
                                let ri = raw.index();
                                if ri == def_idx || !dominates(def_idx, ri) {
                                    continue;
                                }
                                let s_hat = dag.effective_start(ri, def_idx, &dom_span);
                                if ld_blk_stamp[s_hat] == l_epoch && exclude != Some(s_hat) {
                                    return Err(self.fail(
                                        ErrClass::TokenOrder,
                                        format!(
                                            "token {} is read by {} after being consumed by {} — no live token, no loads",
                                            self.canon().value(tok),
                                            self.at_inst(in_blk_cinst[s_hat]),
                                            self.at_inst(site.inst)
                                        ),
                                    ));
                                }
                                if filter.may_reach_any(dag, s_hat, exclude) {
                                    surv.push((s_hat, exclude, site.inst));
                                }
                            }
                        }
                        if !surv.is_empty() {
                            multi_surv.push(MultiOrdSurv {
                                tok,
                                cross_loads,
                                starts: surv,
                            });
                        }
                    }
                }

                // Resolve grouped single-load-block survivors: choose whichever side
                // has fewer distinct blocks so shared starts or shared targets walk once.
                if !pair_surv.is_empty() {
                    let mut uniq_s: HashSet<usize> = HashSet::new();
                    let mut uniq_l: HashSet<usize> = HashSet::new();
                    for &(s_hat, lb, _, _, _) in &pair_surv {
                        uniq_s.insert(s_hat);
                        uniq_l.insert(lb);
                    }
                    let mut rstamp = vec![0u32; nb];
                    let mut repoch = 0u32;
                    let mut q: Vec<usize> = Vec::new();
                    if uniq_s.len() <= uniq_l.len() {
                        let mut by_s: HashMap<usize, Vec<(usize, Value, Inst, Inst)>> =
                            HashMap::new();
                        let mut order_s: Vec<usize> = Vec::new();
                        for (s_hat, lb, tok, cinst, linst) in pair_surv {
                            by_s.entry(s_hat)
                                .or_insert_with(|| {
                                    order_s.push(s_hat);
                                    Vec::new()
                                })
                                .push((lb, tok, cinst, linst));
                        }
                        for s_hat in order_s {
                            let group = &by_s[&s_hat];
                            let mut min_p1 = u32::MAX;
                            let mut min_p2 = u32::MAX;
                            let mut max_rp1 = 0u32;
                            let mut max_rp2 = 0u32;
                            for &(lb, _, _, _) in group {
                                min_p1 = min_p1.min(dag.post1[lb]);
                                min_p2 = min_p2.min(dag.post2[lb]);
                                max_rp1 = max_rp1.max(dag.rpost1[lb]);
                                max_rp2 = max_rp2.max(dag.rpost2[lb]);
                            }
                            repoch = repoch.wrapping_add(1);
                            if repoch == 0 {
                                rstamp.fill(0);
                                repoch = 1;
                            }
                            dag.pruned_fwd_bfs(
                                s_hat,
                                min_p1,
                                min_p2,
                                max_rp1,
                                max_rp2,
                                &mut rstamp,
                                repoch,
                                &mut q,
                                &self.reach_steps,
                            );
                            for &(lb, tok, cinst, linst) in group {
                                if rstamp[lb] == repoch {
                                    return Err(self.fail(
                                        ErrClass::TokenOrder,
                                        format!(
                                            "token {} is read by {} after being consumed by {} — no live token, no loads",
                                            self.canon().value(tok),
                                            self.at_inst(linst),
                                            self.at_inst(cinst)
                                        ),
                                    ));
                                }
                            }
                        }
                    } else {
                        let mut by_l: HashMap<usize, Vec<(usize, Value, Inst, Inst)>> =
                            HashMap::new();
                        let mut order_l: Vec<usize> = Vec::new();
                        for (s_hat, lb, tok, cinst, linst) in pair_surv {
                            by_l.entry(lb)
                                .or_insert_with(|| {
                                    order_l.push(lb);
                                    Vec::new()
                                })
                                .push((s_hat, tok, cinst, linst));
                        }
                        for lb in order_l {
                            let group = &by_l[&lb];
                            let mut max_p1 = 0u32;
                            let mut max_p2 = 0u32;
                            let mut min_rp1 = u32::MAX;
                            let mut min_rp2 = u32::MAX;
                            for &(s_hat, _, _, _) in group {
                                max_p1 = max_p1.max(dag.post1[s_hat]);
                                max_p2 = max_p2.max(dag.post2[s_hat]);
                                min_rp1 = min_rp1.min(dag.rpost1[s_hat]);
                                min_rp2 = min_rp2.min(dag.rpost2[s_hat]);
                            }
                            repoch = repoch.wrapping_add(1);
                            if repoch == 0 {
                                rstamp.fill(0);
                                repoch = 1;
                            }
                            dag.pruned_bwd_bfs(
                                lb,
                                max_p1,
                                max_p2,
                                min_rp1,
                                min_rp2,
                                &mut rstamp,
                                repoch,
                                &mut q,
                                &self.reach_steps,
                            );
                            for &(s_hat, tok, cinst, linst) in group {
                                if rstamp[s_hat] == repoch {
                                    return Err(self.fail(
                                        ErrClass::TokenOrder,
                                        format!(
                                            "token {} is read by {} after being consumed by {} — no live token, no loads",
                                            self.canon().value(tok),
                                            self.at_inst(linst),
                                            self.at_inst(cinst)
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }

                // Resolve rare multi-load-block survivors via one pruned 2-color backward BFS per token.
                if !multi_surv.is_empty() {
                    let mut stamp_l = vec![0u32; nb];
                    let mut l1 = vec![(0usize, dummy_inst); nb];
                    let mut l2: Vec<Option<(usize, Inst)>> = vec![None; nb];
                    let mut q: Vec<(usize, usize, Inst)> = Vec::new();
                    let mut m_epoch = 0u32;
                    for MultiOrdSurv {
                        tok,
                        cross_loads,
                        starts: surv,
                    } in multi_surv
                    {
                        m_epoch = m_epoch.wrapping_add(1);
                        if m_epoch == 0 {
                            stamp_l.fill(0);
                            m_epoch = 1;
                        }
                        let mut max_p1 = 0u32;
                        let mut max_p2 = 0u32;
                        let mut min_rp1 = u32::MAX;
                        let mut min_rp2 = u32::MAX;
                        for &(s_hat, _, _) in &surv {
                            max_p1 = max_p1.max(dag.post1[s_hat]);
                            max_p2 = max_p2.max(dag.post2[s_hat]);
                            min_rp1 = min_rp1.min(dag.rpost1[s_hat]);
                            min_rp2 = min_rp2.min(dag.rpost2[s_hat]);
                        }
                        q.clear();
                        for (lb, linst) in cross_loads {
                            if dag.post1[lb] <= max_p1
                                && dag.post2[lb] <= max_p2
                                && dag.rpost1[lb] >= min_rp1
                                && dag.rpost2[lb] >= min_rp2
                            {
                                stamp_l[lb] = m_epoch;
                                l1[lb] = (lb, linst);
                                l2[lb] = None;
                                q.push((lb, lb, linst));
                            }
                        }
                        let mut head = 0usize;
                        while head < q.len() {
                            let (v, src_blk, src_inst) = q[head];
                            head += 1;
                            self.reach_steps.set(self.reach_steps.get() + 1);
                            for &p in &dag.fwd_preds[v] {
                                if dag.post1[p] > max_p1
                                    || dag.post2[p] > max_p2
                                    || dag.rpost1[p] < min_rp1
                                    || dag.rpost2[p] < min_rp2
                                {
                                    continue;
                                }
                                if stamp_l[p] != m_epoch {
                                    stamp_l[p] = m_epoch;
                                    l1[p] = (src_blk, src_inst);
                                    l2[p] = None;
                                    q.push((p, src_blk, src_inst));
                                } else if l1[p].0 != src_blk && l2[p].is_none() {
                                    l2[p] = Some((src_blk, src_inst));
                                    q.push((p, src_blk, src_inst));
                                }
                            }
                        }
                        for (s_hat, exclude, cinst) in surv {
                            if stamp_l[s_hat] != m_epoch {
                                continue;
                            }
                            let hit = match exclude {
                                None => Some(l1[s_hat].1),
                                Some(ex) if l1[s_hat].0 != ex => Some(l1[s_hat].1),
                                Some(_) => l2[s_hat].map(|(_, inst)| inst),
                            };
                            if let Some(linst) = hit {
                                return Err(self.fail(
                                    ErrClass::TokenOrder,
                                    format!(
                                        "token {} is read by {} after being consumed by {} — no live token, no loads",
                                        self.canon().value(tok),
                                        self.at_inst(linst),
                                        self.at_inst(cinst)
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            OracleKind::Irreducible(scc_dag) => {
                let mut stamp_l = vec![0u32; nb];
                let mut l1 = vec![(0usize, dummy_inst); nb];
                let mut l2: Vec<Option<(usize, Inst)>> = vec![None; nb];
                let mut q: Vec<(usize, usize, Inst)> = Vec::new();
                let mut m_epoch = 0u32;
                for (tok, cross_loads) in ord_cands {
                    let sites = &consumed[&tok];
                    let def_idx = self.def_block_of(tok).index();
                    let scc_filter = SccTargetFilter::new(scc_dag, &cross_loads);
                    let mut surv: Vec<(usize, Option<usize>, Inst)> = Vec::new();
                    for site in sites {
                        self.token_checks.set(self.token_checks.get() + 1);
                        let exclude = site.edge.is_none().then_some(site.blk.index());
                        let (n_raw, raw_starts) = match site.edge {
                            None => block_succs(self.f, site.blk),
                            Some((len, ts)) => (len as usize, ts),
                        };
                        for &raw in &raw_starts[..n_raw] {
                            let ri = raw.index();
                            if ri != def_idx
                                && dominates(def_idx, ri)
                                && scc_filter.may_reach_any(scc_dag, ri, exclude)
                            {
                                surv.push((ri, exclude, site.inst));
                            }
                        }
                    }
                    if surv.is_empty() {
                        continue;
                    }
                    m_epoch = m_epoch.wrapping_add(1);
                    if m_epoch == 0 {
                        stamp_l.fill(0);
                        m_epoch = 1;
                    }
                    q.clear();
                    for (lb, linst) in cross_loads {
                        stamp_l[lb] = m_epoch;
                        l1[lb] = (lb, linst);
                        l2[lb] = None;
                        q.push((lb, lb, linst));
                    }
                    let mut head = 0usize;
                    while head < q.len() {
                        let (v, src_blk, src_inst) = q[head];
                        head += 1;
                        self.reach_steps.set(self.reach_steps.get() + 1);
                        for &p in &preds[v] {
                            let pi = p.index();
                            if pi == def_idx || !dominates(def_idx, pi) {
                                continue;
                            }
                            if stamp_l[pi] != m_epoch {
                                stamp_l[pi] = m_epoch;
                                l1[pi] = (src_blk, src_inst);
                                l2[pi] = None;
                                q.push((pi, src_blk, src_inst));
                            } else if l1[pi].0 != src_blk && l2[pi].is_none() {
                                l2[pi] = Some((src_blk, src_inst));
                                q.push((pi, src_blk, src_inst));
                            }
                        }
                    }
                    for (start, exclude, cinst) in surv {
                        if stamp_l[start] != m_epoch {
                            continue;
                        }
                        let hit = match exclude {
                            None => Some(l1[start].1),
                            Some(ex) if l1[start].0 != ex => Some(l1[start].1),
                            Some(_) => l2[start].map(|(_, inst)| inst),
                        };
                        if let Some(linst) = hit {
                            return Err(self.fail(
                                ErrClass::TokenOrder,
                                format!(
                                    "token {} is read by {} after being consumed by {} — no live token, no loads",
                                    self.canon().value(tok),
                                    self.at_inst(linst),
                                    self.at_inst(cinst)
                                ),
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The block a value is defined in.
    fn def_block_of(&self, v: Value) -> Block {
        match self.f.values[v].def {
            ValueDef::Param(db, _) => db,
            ValueDef::Result(di, _) => self.place_of(di).map(|(db, _)| db).expect("placed"),
        }
    }

    /// One token ROOT per region: a region's token chain begins at
    /// exactly one of an entry token parameter, a `region.new`, or a
    /// `stack.alloc` — two roots would let unrelated chains forge each
    /// other's provenance.
    fn check_region_roots(&self) -> VResult {
        #[derive(Clone, Copy)]
        enum RootLoc {
            EntryParam(Value),
            Inst(Inst),
        }
        let describe = |loc: RootLoc| match loc {
            RootLoc::EntryParam(v) => format!("entry parameter {}", self.canon().value(v)),
            RootLoc::Inst(i) => self.at_inst(i),
        };
        let mut roots: HashMap<u32, RootLoc> = HashMap::new();
        let entry = self.f.entry().expect("layout checked");
        for v in self.f.vpool.iter(self.f.blocks[entry].params) {
            if let TypeData::Mem(r) = self.m.types.get(self.f.value_ty(v))
                && let Some(prev) = roots.insert(r.as_u32(), RootLoc::EntryParam(v))
            {
                return Err(self.fail(
                    ErrClass::RegionRoot,
                    format!(
                        "region {r} has two token roots: {} and another entry parameter",
                        describe(prev)
                    ),
                ));
            }
        }
        for &b in &self.f.layout {
            for &inst in &self.f.blocks[b].insts {
                let op = self.f.insts[inst].op;
                let tok_ix = match op {
                    Opcode::RegionNew | Opcode::StackAlloc => 1,
                    Opcode::RegionForeign => 0,
                    _ => continue,
                };
                let Some(tok) = self.f.vpool.get_at(self.f.insts[inst].results, tok_ix) else {
                    continue;
                };
                let TypeData::Mem(r) = self.m.types.get(self.f.value_ty(tok)) else {
                    continue;
                };
                if let Some(prev) = roots.insert(r.as_u32(), RootLoc::Inst(inst)) {
                    return Err(self.fail(
                        ErrClass::RegionRoot,
                        format!(
                            "region {r} has two token roots: {} and {}",
                            describe(prev),
                            self.at_inst(inst)
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    // ---- facts ---------------------------------------------------------

    /// If `v` is the pointer result of an allocation op, the op and the
    /// region its token result mints.
    fn alloc_region_of(&self, v: Value) -> Option<(Inst, crate::types::RegionId)> {
        let ValueDef::Result(di, 0) = self.f.values[v].def else {
            return None;
        };
        if !matches!(
            self.f.insts[di].op,
            Opcode::RegionAlloc | Opcode::StackAlloc
        ) {
            return None;
        }
        let tok = *self.results(di).get(1)?;
        match self.m.types.get(self.f.value_ty(tok)) {
            TypeData::Mem(r) => Some((di, *r)),
            _ => None,
        }
    }

    /// The terminal base of a `ptr.off` chain: peel offsets until the
    /// value is not a `ptr.off` result.
    fn chain_base(&self, mut v: Value) -> Value {
        for _ in 0..64 {
            match self.f.values[v].def {
                ValueDef::Result(di, 0) if self.f.insts[di].op == Opcode::PtrOff => {
                    v = self.args(di)[0];
                }
                _ => return v,
            }
        }
        v
    }

    /// `62da7cf`: the shape audit for a guard-justified `noalias` fact —
    /// custody, not proof. The versioner that minted the fact owns the
    /// extent arithmetic (as c04 owns a theorem tag); this check pins
    /// what one function CAN see:
    ///
    /// - the guard is `bor(ule(endA, baseB), ule(endB, baseA))` over
    ///   pointers, each end at least one `ptr.off` step off its base —
    ///   the operand-identity half (a guard over unrelated pointers
    ///   justifies nothing);
    /// - each fact subject derives from a distinct guard base by
    ///   `ptr.off` steps alone;
    /// - the subjects are defined in blocks dominated by the guard
    ///   branch's TAKEN edge, whose target has the guard block as its
    ///   only predecessor — so the fact exists only where the check
    ///   passed. A forged fact — wrong dominance, unrelated operands —
    ///   is refused: the negatives are pinned in `verify_red`.
    fn check_guarded_noalias(
        &self,
        id: crate::facts::FactId,
        a: Value,
        b: Value,
        c: Value,
        br_by_cond: &mut Option<HashMap<Value, Vec<(Block, Block)>>>,
    ) -> VResult {
        if self.f.value_ty(c) != crate::types::BOOL {
            return Err(self.fact_fail(ErrClass::FactJust, id, "guard must be a bool value"));
        }
        let ValueDef::Result(bi, 0) = self.f.values[c].def else {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "guard must be the result of a `bor` of two pointer compares",
            ));
        };
        if self.f.insts[bi].op != Opcode::Bor {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "guard must be the result of a `bor` of two pointer compares",
            ));
        }
        let bargs = self.args(bi);
        let mut ends_bases: Vec<(Value, Value)> = Vec::new();
        for &cv in &bargs {
            let ValueDef::Result(ci, 0) = self.f.values[cv].def else {
                return Err(self.fact_fail(
                    ErrClass::FactJust,
                    id,
                    "guard arm must be an `icmp.ule` over pointers",
                ));
            };
            let ok = self.f.insts[ci].op == Opcode::Icmp
                && matches!(self.f.insts[ci].aux, Aux::IntCc(IntCc::Ule));
            if !ok {
                return Err(self.fact_fail(
                    ErrClass::FactJust,
                    id,
                    "guard arm must be an `icmp.ule` over pointers",
                ));
            }
            let cargs = self.args(ci);
            if self.f.value_ty(cargs[0]) != crate::types::PTR {
                return Err(self.fact_fail(
                    ErrClass::FactJust,
                    id,
                    "guard arm must be an `icmp.ule` over pointers",
                ));
            }
            ends_bases.push((cargs[0], cargs[1]));
        }
        let [(end0, r0), (end1, r1)] = ends_bases[..] else {
            return Err(self.fact_fail(ErrClass::FactJust, id, "guard must have two arms"));
        };
        // Arms: ule(endA, baseB) and ule(endB, baseA) — each end must
        // actually step off its base (a zero-hop "end" guards nothing).
        let (base_a, base_b) = (r1, r0);
        if base_a == base_b
            || end0 == base_a
            || end1 == base_b
            || self.chain_base(end0) != base_a
            || self.chain_base(end1) != base_b
        {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "guard operands do not tie the compared extents to the fact subjects' bases",
            ));
        }
        // One subject per base, ptr.off-derived.
        let sides_ok = (self.derived_from(a, base_a) && self.derived_from(b, base_b))
            || (self.derived_from(a, base_b) && self.derived_from(b, base_a));
        if !sides_ok {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "guard operands do not tie the compared extents to the fact subjects' bases",
            ));
        }
        // Dominance: the unique br on the guard's taken edge.
        let br_map = br_by_cond.get_or_insert_with(|| {
            let mut map: HashMap<Value, Vec<(Block, Block)>> = HashMap::new();
            for &bb in &self.rpo {
                self.guard_scans.set(self.guard_scans.get() + 1);
                let Some(&term) = self.f.blocks[bb].insts.last() else {
                    continue;
                };
                if self.f.insts[term].op == Opcode::Br
                    && let Some(cond) = self.f.vpool.first(self.f.insts[term].args)
                    && let Aux::Br(t, _) = self.f.insts[term].aux
                {
                    map.entry(cond).or_default().push((bb, t.block));
                }
            }
            map
        });
        let takens = br_map.get(&c).map_or(&[][..], Vec::as_slice);
        let &[(gb, taken)] = takens else {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "guard must feed exactly one branch",
            ));
        };
        let preds = self.preds.borrow();
        let taken_preds = preds.get(taken.index()).map_or(&[][..], Vec::as_slice);
        if taken_preds.is_empty() || taken_preds.iter().any(|&p| p != gb) {
            return Err(self.fact_fail(
                ErrClass::FactJust,
                id,
                "the guard's taken edge must be the target's only entry",
            ));
        }
        let def_block = |v: Value| -> Option<Block> {
            match self.f.values[v].def {
                ValueDef::Param(bb, _) => Some(bb),
                ValueDef::Result(ii, _) => self.place_of(ii).map(|(bb, _)| bb),
            }
        };
        let span = self.dom_span.borrow();
        let dominates = |x: Block, y: Block| -> bool {
            if x == y {
                return true;
            }
            let (xpre, xpost) = span[x.index()];
            let (ypre, ypost) = span[y.index()];
            xpre < ypre && ypost < xpost
        };
        for subj in [a, b] {
            let Some(db) = def_block(subj) else {
                return Err(self.fact_fail(
                    ErrClass::FactJust,
                    id,
                    "guarded subjects must be defined in reachable blocks",
                ));
            };
            if !dominates(taken, db) {
                return Err(self.fact_fail(
                    ErrClass::FactJust,
                    id,
                    "guarded subjects must be defined under the guard's taken edge",
                ));
            }
        }
        Ok(())
    }

    /// Is `v` equal to `base`, or derived from it through `ptr.off`
    /// steps (structural provenance inheritance)?
    fn derived_from(&self, mut v: Value, base: Value) -> bool {
        for _ in 0..64 {
            if v == base {
                return true;
            }
            match self.f.values[v].def {
                ValueDef::Result(di, 0) if self.f.insts[di].op == Opcode::PtrOff => {
                    v = self.f.vpool.at(self.f.insts[di].args, 0);
                }
                _ => return false,
            }
        }
        false
    }

    fn fact_fail(&self, class: ErrClass, fact: crate::facts::FactId, msg: &str) -> VerifyError {
        let canon = self.canon();
        let rendered = render_fact(&canon, &self.f.facts[fact]);
        self.fail(class, format!("`{rendered}`: {msg}"))
    }

    fn check_facts(&self) -> VResult {
        let mut br_by_cond: Option<HashMap<Value, Vec<(Block, Block)>>> = None;
        for (id, fd) in self.f.facts.iter() {
            // Operands must be real values.
            let mut operands = vec![fd.kind.subject()];
            if let FactKind::Noalias(_, b) = fd.kind {
                operands.push(b);
            }
            if let FactKind::Deref(_, DerefSize::Scaled { count, .. }) = fd.kind {
                operands.push(count);
            }
            if let Just::Op(v) | Just::Guard(v) = fd.just {
                operands.push(v);
            }
            for v in operands {
                if !self.f.values.contains(v) {
                    return Err(self.fact_fail(
                        ErrClass::FactType,
                        id,
                        "fact references a value that does not exist",
                    ));
                }
            }
            let is_ptr = |v: Value| self.f.value_ty(v) == crate::types::PTR;
            match fd.kind {
                FactKind::Noalias(a, b) => {
                    if !is_ptr(a) || !is_ptr(b) {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "noalias operands must be pointers",
                        ));
                    }
                    if a == b {
                        return Err(self.fact_fail(
                            ErrClass::FactNoalias,
                            id,
                            "a pointer always aliases itself",
                        ));
                    }
                    match fd.just {
                        Just::Theorem(
                            Theorem::ExclMut | Theorem::FrozenRead | Theorem::ExclField,
                        ) => {}
                        Just::Guard(c) => {
                            self.check_guarded_noalias(id, a, b, c, &mut br_by_cond)?;
                        }
                        _ => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "noalias must cite a checker theorem or a guard — there is no way to state an unverified aliasing claim in safe-tier WIR",
                            ));
                        }
                    }
                }
                FactKind::Deref(v, size) => {
                    if !is_ptr(v) {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "deref subject must be a pointer",
                        ));
                    }
                    if let DerefSize::Scaled { count, .. } = size
                        && !self.m.types.is_int(self.f.value_ty(count))
                    {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "deref count must be an integer value",
                        ));
                    }
                    match fd.just {
                        Just::Theorem(_) => {}
                        Just::Summary(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "summary justifications mint range facts only",
                            ));
                        }
                        Just::Guard(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "guard justifications mint noalias facts only",
                            ));
                        }
                        Just::DefOp | Just::Op(_) => {
                            let cited = match fd.just {
                                Just::Op(c) => c,
                                _ => v,
                            };
                            let ValueDef::Result(di, _) = self.f.values[cited].def else {
                                return Err(self.fact_fail(
                                    ErrClass::FactDeref,
                                    id,
                                    "deref fact cites a block parameter, not an allocation op",
                                ));
                            };
                            let op = self.f.insts[di].op;
                            if !matches!(op, Opcode::RegionAlloc | Opcode::StackAlloc) {
                                return Err(self.fact_fail(
                                    ErrClass::FactDeref,
                                    id,
                                    "deref fact cites a non-allocation op (`region.alloc`/`stack.alloc`)",
                                ));
                            }
                            // The claim may not exceed the allocation:
                            // re-derive against the size operand when it
                            // is a constant.
                            let size_arg = match op {
                                Opcode::RegionAlloc => self.args(di).get(1).copied(),
                                _ => self.args(di).first().copied(),
                            };
                            let alloc_size = size_arg.and_then(|s| match self.f.values[s].def {
                                ValueDef::Result(si, 0)
                                    if self.f.insts[si].op == Opcode::Iconst =>
                                {
                                    match self.f.insts[si].aux {
                                        Aux::Int(n) => Some(n),
                                        _ => None,
                                    }
                                }
                                _ => None,
                            });
                            if let (DerefSize::Const(n), Some(k)) = (size, alloc_size)
                                && (k < 0 || n > k as u64)
                            {
                                return Err(self.fact_fail(
                                    ErrClass::FactDeref,
                                    id,
                                    "deref fact claims more bytes than the cited allocation provides",
                                ));
                            }
                        }
                    }
                }
                FactKind::Range(v, lo, hi) => {
                    let Some((tlo, thi)) = self.m.types.int_bounds(self.f.value_ty(v)) else {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "range subject must be an integer value",
                        ));
                    };
                    if lo > hi {
                        return Err(self.fact_fail(
                            ErrClass::FactRange,
                            id,
                            "empty range (lo > hi) is unsatisfiable",
                        ));
                    }
                    match fd.just {
                        Just::Theorem(_) => {}
                        // `ceca1d1`: proved by the whole-program range
                        // analysis. One function cannot re-derive a
                        // whole-program proof, so this check is
                        // SHAPE-ONLY here (integer subject, non-empty
                        // — already above); the semantic re-derivation
                        // is `midend::interproc::reverify`, run under
                        // `verify_each` in the whole-program phase.
                        Just::Summary(_) => {}
                        Just::Op(_) | Just::Guard(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "range facts cite their own defining op (`: op`) or a theorem",
                            ));
                        }
                        Just::DefOp => {
                            // Re-derive the output range from the def.
                            let ValueDef::Result(di, _) = self.f.values[v].def else {
                                return Err(self.fact_fail(
                                    ErrClass::FactJust,
                                    id,
                                    "op-justified range on a block parameter (cite a checker theorem instead)",
                                ));
                            };
                            let const_of = |val: Value| -> Option<i64> {
                                match self.f.values[val].def {
                                    ValueDef::Result(si, 0)
                                        if self.f.insts[si].op == Opcode::Iconst =>
                                    {
                                        match self.f.insts[si].aux {
                                            Aux::Int(n) => Some(n),
                                            _ => None,
                                        }
                                    }
                                    _ => None,
                                }
                            };
                            let (dlo, dhi) = match (self.f.insts[di].op, self.f.insts[di].aux) {
                                (Opcode::Iconst, Aux::Int(c)) => (c as i128, c as i128),
                                // Remainder postconditions (X3's
                                // claw-back): a no-trap `irem.chk` by a
                                // positive constant c lands in
                                // -(c-1)..=c-1; `urem.chk` in 0..=c-1.
                                (Opcode::IremChk, _) => {
                                    match self.args(di).get(1).and_then(|&d| const_of(d)) {
                                        Some(c) if c > 0 => (-(c as i128 - 1), c as i128 - 1),
                                        _ => (tlo, thi),
                                    }
                                }
                                (Opcode::UremChk, _) => {
                                    match self.args(di).get(1).and_then(|&d| const_of(d)) {
                                        Some(c) if c > 0 => (0, c as i128 - 1),
                                        _ => (tlo, thi),
                                    }
                                }
                                // Checked ops cannot wrap, so their
                                // results stay within type bounds —
                                // that is all that is derivable
                                // locally without operand ranges.
                                _ => (tlo, thi),
                            };
                            if dlo < lo || dhi > hi {
                                return Err(self.fact_fail(
                                    ErrClass::FactRange,
                                    id,
                                    "range is not implied by the defining op",
                                ));
                            }
                        }
                    }
                }
                FactKind::Region(v, r) => {
                    if !is_ptr(v) {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "region subject must be a pointer",
                        ));
                    }
                    match fd.just {
                        Just::Theorem(Theorem::RegionAlloc) => {}
                        Just::Summary(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "summary justifications mint range facts only",
                            ));
                        }
                        Just::Guard(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "guard justifications mint noalias facts only",
                            ));
                        }
                        Just::DefOp | Just::Op(_) => {
                            // Op-derived region identity is PROVENANCE,
                            // re-derived structurally: the cited op must
                            // be an allocation minting exactly region r,
                            // and the subject must be its pointer result
                            // or a `ptr.off`-derived pointer from it —
                            // cross-region forgery is a rejection.
                            let cited = match fd.just {
                                Just::Op(c) => c,
                                _ => v,
                            };
                            let Some((di, minted)) = self.alloc_region_of(cited) else {
                                return Err(self.fact_fail(
                                    ErrClass::FactJust,
                                    id,
                                    "op-derived region facts must cite a `region.alloc`/`stack.alloc` pointer result",
                                ));
                            };
                            if minted != r {
                                return Err(self.fact_fail(
                                    ErrClass::FactJust,
                                    id,
                                    "region fact names a different region than the cited allocation mints — provenance cannot be forged in safe-tier WIR",
                                ));
                            }
                            let ptr_result = self.results(di)[0];
                            if !self.derived_from(v, ptr_result) {
                                return Err(self.fact_fail(
                                    ErrClass::FactJust,
                                    id,
                                    "region fact subject is not derived from the cited allocation's pointer",
                                ));
                            }
                        }
                        Just::Theorem(_) => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "region facts cite the region.alloc theorem or their allocating op",
                            ));
                        }
                    }
                }
                FactKind::Frozen(v) => {
                    if !is_ptr(v) {
                        return Err(self.fact_fail(
                            ErrClass::FactType,
                            id,
                            "frozen subject must be a pointer",
                        ));
                    }
                    match fd.just {
                        Just::Theorem(Theorem::FrozenRead) => {}
                        Just::Op(c) => {
                            // Deep immutability by a freeze point: the
                            // cited value must be a sync.freeze result.
                            let frozen_by_op = matches!(
                                self.f.values[c].def,
                                ValueDef::Result(di, _)
                                    if self.f.insts[di].op == Opcode::SyncFreeze
                            );
                            if !frozen_by_op {
                                return Err(self.fact_fail(
                                    ErrClass::FactJust,
                                    id,
                                    "op-justified frozen facts must cite a `sync.freeze` result",
                                ));
                            }
                        }
                        _ => {
                            return Err(self.fact_fail(
                                ErrClass::FactJust,
                                id,
                                "frozen facts cite the frozen.read theorem or a `sync.freeze` point",
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn intersect_dense(idom: &[usize], rpo_num: &[usize], mut a: usize, mut b: usize) -> usize {
    while a != b {
        while rpo_num[a] > rpo_num[b] {
            a = idom[a];
        }
        while rpo_num[b] > rpo_num[a] {
            b = idom[b];
        }
    }
    a
}

// ---- shared token reachability oracle ----------------------------------

struct TokenReachOracle {
    kind: OracleKind,
}

enum OracleKind {
    Reducible(Box<ReducibleDag>),
    Irreducible(SccDag),
}

struct ReducibleDag {
    fwd_succs: Vec<([usize; 2], u8)>,
    fwd_preds: Vec<Vec<usize>>,
    post1: Vec<u32>,
    min1: Vec<u32>,
    post2: Vec<u32>,
    min2: Vec<u32>,
    rpost1: Vec<u32>,
    rmin1: Vec<u32>,
    rpost2: Vec<u32>,
    rmin2: Vec<u32>,
    is_loop_hdr: Vec<bool>,
    loop_parent: Vec<usize>,
    /// Binary lifting table over `loop_parent`, built only when loop depth > 8.
    loop_up: Vec<Vec<usize>>,
}

struct SccDag {
    scc_id: Vec<usize>,
    post1: Vec<u32>,
    min1: Vec<u32>,
    post2: Vec<u32>,
}

struct TargetFilter {
    xs: Vec<u32>,
    pref1: Vec<(u32, usize)>,
    pref2: Vec<(u32, usize)>,
}

struct SccTargetFilter {
    xs: Vec<u32>,
    pref1: Vec<(u32, usize)>,
    pref2: Vec<(u32, usize)>,
}

impl TargetFilter {
    fn new(dag: &ReducibleDag, targets: &[(usize, Inst)]) -> Self {
        let mut pts: Vec<(u32, u32, usize)> = targets
            .iter()
            .map(|&(bi, _)| (dag.post1[bi], dag.post2[bi], bi))
            .collect();
        pts.sort_unstable_by_key(|&(x, y, bi)| (x, y, bi));
        let mut xs = Vec::with_capacity(pts.len());
        let mut pref1 = Vec::with_capacity(pts.len());
        let mut pref2 = Vec::with_capacity(pts.len());
        let mut best1 = (u32::MAX, usize::MAX);
        let mut best2 = (u32::MAX, usize::MAX);
        for (x, y, bi) in pts {
            if y < best1.0 {
                if best1.1 != bi {
                    best2 = best1;
                }
                best1 = (y, bi);
            } else if bi != best1.1 && y < best2.0 {
                best2 = (y, bi);
            }
            xs.push(x);
            pref1.push(best1);
            pref2.push(best2);
        }
        Self { xs, pref1, pref2 }
    }

    fn may_reach_any(&self, dag: &ReducibleDag, s_hat: usize, exclude: Option<usize>) -> bool {
        let ux = dag.post1[s_hat];
        let uy = dag.post2[s_hat];
        let idx = self.xs.partition_point(|&x| x <= ux);
        if idx == 0 || self.xs[idx - 1] < dag.min1[s_hat] {
            return false;
        }
        let (y1, b1) = self.pref1[idx - 1];
        if Some(b1) != exclude {
            return y1 <= uy;
        }
        let (y2, b2) = self.pref2[idx - 1];
        b2 != usize::MAX && y2 <= uy
    }
}

impl SccTargetFilter {
    fn new(dag: &SccDag, targets: &[(usize, Inst)]) -> Self {
        let mut pts: Vec<(u32, u32, usize)> = targets
            .iter()
            .map(|&(bi, _)| {
                let sc = dag.scc_id[bi];
                (dag.post1[sc], dag.post2[sc], bi)
            })
            .collect();
        pts.sort_unstable_by_key(|&(x, y, bi)| (x, y, bi));
        let mut xs = Vec::with_capacity(pts.len());
        let mut pref1 = Vec::with_capacity(pts.len());
        let mut pref2 = Vec::with_capacity(pts.len());
        let mut best1 = (u32::MAX, usize::MAX);
        let mut best2 = (u32::MAX, usize::MAX);
        for (x, y, bi) in pts {
            if y < best1.0 {
                if best1.1 != bi {
                    best2 = best1;
                }
                best1 = (y, bi);
            } else if bi != best1.1 && y < best2.0 {
                best2 = (y, bi);
            }
            xs.push(x);
            pref1.push(best1);
            pref2.push(best2);
        }
        Self { xs, pref1, pref2 }
    }

    fn may_reach_any(&self, dag: &SccDag, start: usize, exclude: Option<usize>) -> bool {
        let sc = dag.scc_id[start];
        let ux = dag.post1[sc];
        let uy = dag.post2[sc];
        let idx = self.xs.partition_point(|&x| x <= ux);
        if idx == 0 || self.xs[idx - 1] < dag.min1[sc] {
            return false;
        }
        let (y1, b1) = self.pref1[idx - 1];
        if Some(b1) != exclude {
            return y1 <= uy;
        }
        let (y2, b2) = self.pref2[idx - 1];
        b2 != usize::MAX && y2 <= uy
    }
}

impl ReducibleDag {
    #[inline]
    fn maybe_reaches(&self, u: usize, v: usize) -> bool {
        if u == v {
            return true;
        }
        self.post1[v] < self.post1[u]
            && self.min1[u] <= self.post1[v]
            && self.post2[v] < self.post2[u]
            && self.min2[u] <= self.post2[v]
            && self.rpost1[u] < self.rpost1[v]
            && self.rmin1[v] <= self.rpost1[u]
            && self.rpost2[u] < self.rpost2[v]
            && self.rmin2[v] <= self.rpost2[u]
    }

    /// Map a start block `s in D(d) \ {d}` to the shallowest natural-loop
    /// header `h` containing `s` that is still strictly dominated by `d`, or
    /// `s` itself when no such loop exists.
    #[inline]
    fn effective_start(&self, s: usize, d: usize, dom_span: &[(u32, u32)]) -> usize {
        let sdom =
            |a: usize, b: usize| dom_span[a].0 < dom_span[b].0 && dom_span[b].1 < dom_span[a].1;
        let mut h = if self.is_loop_hdr[s] {
            s
        } else {
            self.loop_parent[s]
        };
        if h == usize::MAX || !sdom(d, h) {
            return s;
        }
        if self.loop_up.is_empty() {
            loop {
                let p = self.loop_parent[h];
                if p == usize::MAX || !sdom(d, p) {
                    return h;
                }
                h = p;
            }
        }
        for row in self.loop_up.iter().rev() {
            let p = row[h];
            if p != usize::MAX && sdom(d, p) {
                h = p;
            }
        }
        h
    }

    #[allow(clippy::too_many_arguments)]
    fn pruned_fwd_bfs(
        &self,
        start: usize,
        min_p1: u32,
        min_p2: u32,
        max_rp1: u32,
        max_rp2: u32,
        stamp: &mut [u32],
        epoch: u32,
        q: &mut Vec<usize>,
        reach_steps: &Cell<usize>,
    ) {
        q.clear();
        stamp[start] = epoch;
        q.push(start);
        let mut head = 0usize;
        while head < q.len() {
            let v = q[head];
            head += 1;
            reach_steps.set(reach_steps.get() + 1);
            let (succs, len) = self.fwd_succs[v];
            for &s in &succs[..len as usize] {
                if stamp[s] == epoch {
                    continue;
                }
                if self.post1[s] < min_p1
                    || self.post2[s] < min_p2
                    || self.rpost1[s] > max_rp1
                    || self.rpost2[s] > max_rp2
                {
                    continue;
                }
                stamp[s] = epoch;
                q.push(s);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pruned_bwd_bfs(
        &self,
        target: usize,
        max_p1: u32,
        max_p2: u32,
        min_rp1: u32,
        min_rp2: u32,
        stamp: &mut [u32],
        epoch: u32,
        q: &mut Vec<usize>,
        reach_steps: &Cell<usize>,
    ) {
        q.clear();
        stamp[target] = epoch;
        q.push(target);
        let mut head = 0usize;
        while head < q.len() {
            let v = q[head];
            head += 1;
            reach_steps.set(reach_steps.get() + 1);
            for &p in &self.fwd_preds[v] {
                if stamp[p] == epoch {
                    continue;
                }
                if self.post1[p] > max_p1
                    || self.post2[p] > max_p2
                    || self.rpost1[p] < min_rp1
                    || self.rpost2[p] < min_rp2
                {
                    continue;
                }
                stamp[p] = epoch;
                q.push(p);
            }
        }
    }
}

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    let mut root = x;
    while parent[root] != root {
        root = parent[root];
    }
    while parent[x] != root {
        let next = parent[x];
        parent[x] = root;
        x = next;
    }
    root
}

impl TokenReachOracle {
    fn build(
        f: &Function,
        rpo: &[Block],
        dom_span: &[(u32, u32)],
        preds: &[Vec<Block>],
        has_back_edge: bool,
        reach_steps: &Cell<usize>,
    ) -> Self {
        let nb = f.blocks.len();
        let dominates = |a: usize, b: usize| -> bool {
            a == b || (dom_span[a].0 < dom_span[b].0 && dom_span[b].1 < dom_span[a].1)
        };
        let mut fwd_succs: Vec<([usize; 2], u8)> = vec![([0, 0], 0); nb];
        let mut fwd_preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        let mut back_latches: Vec<Vec<usize>> = if has_back_edge {
            vec![Vec::new(); nb]
        } else {
            Vec::new()
        };
        let mut any_dom_back = false;

        for &b in rpo {
            let bi = b.index();
            let (ns, succs) = block_succs(f, b);
            for &s in &succs[..ns] {
                let si = s.index();
                if has_back_edge && dominates(si, bi) {
                    any_dom_back = true;
                    back_latches[si].push(bi);
                } else {
                    let (arr, len) = &mut fwd_succs[bi];
                    if (*len == 0) || (*len == 1 && arr[0] != si) {
                        arr[*len as usize] = si;
                        *len += 1;
                        fwd_preds[si].push(bi);
                    }
                }
            }
        }

        // DFS #1 (left-to-right on G_fwd): also certifies G_fwd is acyclic (reducible).
        let mut state = vec![0u8; nb];
        let mut post1 = vec![0u32; nb];
        let mut min1 = vec![u32::MAX; nb];
        let mut clock = 0u32;
        let mut stack: Vec<(usize, u8)> = Vec::new();
        let mut reducible = true;

        'check_red: for &start_blk in rpo {
            let start = start_blk.index();
            if state[start] != 0 {
                continue;
            }
            state[start] = 1;
            stack.push((start, 0));
            while let Some((u, next)) = stack.last_mut() {
                let u = *u;
                let (succs, len) = fwd_succs[u];
                if *next < len {
                    let w = succs[*next as usize];
                    *next += 1;
                    match state[w] {
                        0 => {
                            state[w] = 1;
                            stack.push((w, 0));
                        }
                        1 => {
                            reducible = false;
                            break 'check_red;
                        }
                        _ => {}
                    }
                } else {
                    state[u] = 2;
                    reach_steps.set(reach_steps.get() + 1);
                    let mut m = clock;
                    for &w in &succs[..len as usize] {
                        m = m.min(min1[w]);
                    }
                    post1[u] = clock;
                    min1[u] = m;
                    clock += 1;
                    stack.pop();
                }
            }
        }

        if !reducible {
            return Self {
                kind: OracleKind::Irreducible(SccDag::build(f, rpo, preds, reach_steps)),
            };
        }

        // DFS #2 (right-to-left on G_fwd).
        state.fill(0);
        let mut post2 = vec![0u32; nb];
        let mut min2 = vec![u32::MAX; nb];
        clock = 0;
        stack.clear();
        for &start_blk in rpo {
            let start = start_blk.index();
            if state[start] != 0 {
                continue;
            }
            state[start] = 1;
            stack.push((start, 0));
            while let Some((u, next)) = stack.last_mut() {
                let u = *u;
                let (succs, len) = fwd_succs[u];
                if *next < len {
                    let w = succs[(len - 1 - *next) as usize];
                    *next += 1;
                    if state[w] == 0 {
                        state[w] = 1;
                        stack.push((w, 0));
                    }
                } else {
                    state[u] = 2;
                    reach_steps.set(reach_steps.get() + 1);
                    let mut m = clock;
                    for &w in &succs[..len as usize] {
                        m = m.min(min2[w]);
                    }
                    post2[u] = clock;
                    min2[u] = m;
                    clock += 1;
                    stack.pop();
                }
            }
        }

        // DFS #3 & #4 on transpose DAG G_fwd^T (`fwd_preds`).
        let mut rpost1 = vec![0u32; nb];
        let mut rmin1 = vec![u32::MAX; nb];
        let mut rpost2 = vec![0u32; nb];
        let mut rmin2 = vec![u32::MAX; nb];
        let mut rstack: Vec<(usize, usize)> = Vec::new();
        for (rev, (rpost, rmin)) in [
            (false, (&mut rpost1, &mut rmin1)),
            (true, (&mut rpost2, &mut rmin2)),
        ] {
            state.fill(0);
            clock = 0;
            rstack.clear();
            for &start_blk in rpo.iter().rev() {
                let start = start_blk.index();
                if state[start] != 0 {
                    continue;
                }
                state[start] = 1;
                rstack.push((start, 0));
                while let Some((u, next)) = rstack.last_mut() {
                    let u = *u;
                    let ps = &fwd_preds[u];
                    if *next < ps.len() {
                        let w = if rev {
                            ps[ps.len() - 1 - *next]
                        } else {
                            ps[*next]
                        };
                        *next += 1;
                        if state[w] == 0 {
                            state[w] = 1;
                            rstack.push((w, 0));
                        }
                    } else {
                        state[u] = 2;
                        reach_steps.set(reach_steps.get() + 1);
                        let mut m = clock;
                        for &w in ps {
                            m = m.min(rmin[w]);
                        }
                        rpost[u] = clock;
                        rmin[u] = m;
                        clock += 1;
                        rstack.pop();
                    }
                }
            }
        }

        // Tarjan's almost-linear loop-nesting forest (O((V + E) * alpha(V))) when loops exist.
        let mut is_loop_hdr = vec![false; nb];
        let mut loop_parent = vec![usize::MAX; nb];
        let mut loop_up: Vec<Vec<usize>> = Vec::new();

        if any_dom_back {
            let mut headers: Vec<usize> = Vec::new();
            for (h, latches) in back_latches.iter().enumerate() {
                if !latches.is_empty() {
                    is_loop_hdr[h] = true;
                    headers.push(h);
                }
            }
            // Process inner headers first (descending dominator-tree preorder).
            headers.sort_unstable_by(|&a, &b| dom_span[b].0.cmp(&dom_span[a].0));

            let mut uf_parent: Vec<usize> = (0..nb).collect();
            let mut uf_rank: Vec<u8> = vec![0; nb];
            let mut uf_rep: Vec<usize> = (0..nb).collect();
            let mut seen_stamp = vec![0u32; nb];
            let mut stamp = 0u32;
            let mut work: Vec<usize> = Vec::new();
            let mut body: Vec<usize> = Vec::new();

            for &h in &headers {
                stamp += 1;
                seen_stamp[h] = stamp;
                work.clear();
                body.clear();
                for &x in &back_latches[h] {
                    if x == h {
                        continue;
                    }
                    let r = uf_rep[uf_find(&mut uf_parent, x)];
                    if r != h && seen_stamp[r] != stamp && dominates(h, r) {
                        seen_stamp[r] = stamp;
                        work.push(r);
                    }
                }
                while let Some(w) = work.pop() {
                    reach_steps.set(reach_steps.get() + 1);
                    body.push(w);
                    for &p in &fwd_preds[w] {
                        let r = uf_rep[uf_find(&mut uf_parent, p)];
                        if r != h && seen_stamp[r] != stamp && dominates(h, r) {
                            seen_stamp[r] = stamp;
                            work.push(r);
                        }
                    }
                }
                for &w in &body {
                    loop_parent[w] = h;
                    let rw = uf_find(&mut uf_parent, w);
                    let rh = uf_find(&mut uf_parent, h);
                    if rw != rh {
                        if uf_rank[rw] < uf_rank[rh] {
                            uf_parent[rw] = rh;
                            uf_rep[rh] = h;
                        } else {
                            uf_parent[rh] = rw;
                            if uf_rank[rw] == uf_rank[rh] {
                                uf_rank[rw] += 1;
                            }
                            uf_rep[rw] = h;
                        }
                    }
                }
            }

            // Compute max nesting depth among loop headers; build binary lifting if > 8.
            let mut hdr_depth = vec![0usize; nb];
            let mut max_depth = 0usize;
            for &h in headers.iter().rev() {
                let p = loop_parent[h];
                let d = if p == usize::MAX { 1 } else { hdr_depth[p] + 1 };
                hdr_depth[h] = d;
                max_depth = max_depth.max(d);
            }
            if max_depth > 8 {
                let levels = (usize::BITS - max_depth.leading_zeros()) as usize;
                loop_up.reserve(levels);
                loop_up.push(loop_parent.clone());
                for k in 1..levels {
                    let prev = &loop_up[k - 1];
                    let mut cur = vec![usize::MAX; nb];
                    for &h in &headers {
                        let mid = prev[h];
                        if mid != usize::MAX {
                            cur[h] = prev[mid];
                        }
                    }
                    loop_up.push(cur);
                }
            }
        }

        Self {
            kind: OracleKind::Reducible(Box::new(ReducibleDag {
                fwd_succs,
                fwd_preds,
                post1,
                min1,
                post2,
                min2,
                rpost1,
                rmin1,
                rpost2,
                rmin2,
                is_loop_hdr,
                loop_parent,
                loop_up,
            })),
        }
    }
}

impl SccDag {
    fn build(
        f: &Function,
        rpo: &[Block],
        _preds: &[Vec<Block>],
        reach_steps: &Cell<usize>,
    ) -> Self {
        let nb = f.blocks.len();
        let mut index = vec![u32::MAX; nb];
        let mut low = vec![0u32; nb];
        let mut on_stack = vec![false; nb];
        let mut tarjan_stack: Vec<usize> = Vec::new();
        let mut call_stack: Vec<(usize, usize)> = Vec::new();
        let mut scc_id = vec![0usize; nb];
        let mut num_sccs = 0usize;
        let mut next_idx = 0u32;

        for &start_blk in rpo {
            let start = start_blk.index();
            if index[start] != u32::MAX {
                continue;
            }
            index[start] = next_idx;
            low[start] = next_idx;
            next_idx += 1;
            on_stack[start] = true;
            tarjan_stack.push(start);
            call_stack.push((start, 0));

            while let Some((v, si)) = call_stack.last_mut() {
                let v = *v;
                let (ns, succs) = block_succs(f, Block::new(v as u32));
                if *si < ns {
                    let w = succs[*si].index();
                    *si += 1;
                    if index[w] == u32::MAX {
                        index[w] = next_idx;
                        low[w] = next_idx;
                        next_idx += 1;
                        on_stack[w] = true;
                        tarjan_stack.push(w);
                        call_stack.push((w, 0));
                    } else if on_stack[w] {
                        low[v] = low[v].min(index[w]);
                    }
                } else {
                    reach_steps.set(reach_steps.get() + 1);
                    if low[v] == index[v] {
                        let cid = num_sccs;
                        num_sccs += 1;
                        while let Some(w) = tarjan_stack.pop() {
                            on_stack[w] = false;
                            scc_id[w] = cid;
                            if w == v {
                                break;
                            }
                        }
                    }
                    call_stack.pop();
                    if let Some(&(parent, _)) = call_stack.last() {
                        low[parent] = low[parent].min(low[v]);
                    }
                }
            }
        }

        let mut scc_succs: Vec<Vec<usize>> = vec![Vec::new(); num_sccs];
        for &b in rpo {
            let su = scc_id[b.index()];
            let (ns, succs) = block_succs(f, b);
            for &s in &succs[..ns] {
                let sv = scc_id[s.index()];
                if su != sv {
                    scc_succs[su].push(sv);
                }
            }
        }
        for adj in &mut scc_succs {
            adj.sort_unstable();
            adj.dedup();
        }

        let mut post1 = vec![0u32; num_sccs];
        let mut min1 = vec![u32::MAX; num_sccs];
        let mut post2 = vec![0u32; num_sccs];
        let mut min2 = vec![u32::MAX; num_sccs];
        let mut state = vec![0u8; num_sccs];
        let mut dfs_stack: Vec<(usize, usize)> = Vec::new();

        for (rev, (post, min_p)) in [
            (false, (&mut post1, &mut min1)),
            (true, (&mut post2, &mut min2)),
        ] {
            state.fill(0);
            let mut clock = 0u32;
            dfs_stack.clear();
            for start in (0..num_sccs).rev() {
                if state[start] != 0 {
                    continue;
                }
                state[start] = 1;
                dfs_stack.push((start, 0));
                while let Some((u, next)) = dfs_stack.last_mut() {
                    let u = *u;
                    let adj = &scc_succs[u];
                    if *next < adj.len() {
                        let w = if rev {
                            adj[adj.len() - 1 - *next]
                        } else {
                            adj[*next]
                        };
                        *next += 1;
                        if state[w] == 0 {
                            state[w] = 1;
                            dfs_stack.push((w, 0));
                        }
                    } else {
                        state[u] = 2;
                        let mut m = clock;
                        for &w in adj {
                            m = m.min(min_p[w]);
                        }
                        post[u] = clock;
                        min_p[u] = m;
                        clock += 1;
                        dfs_stack.pop();
                    }
                }
            }
        }

        Self {
            scc_id,
            post1,
            min1,
            post2,
        }
    }
}

/// Verify one function against its module's types and signatures.
pub fn verify_function(m: &Module, f: &Function) -> VResult {
    verify_function_work(m, f).map(|_| ())
}

#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(not(test), allow(dead_code))]
struct VerifyWork {
    dom_steps: usize,
    reach_steps: usize,
    token_checks: usize,
    reach_cache_words: usize,
    guard_scans: usize,
}

fn verify_function_work(m: &Module, f: &Function) -> Result<VerifyWork, VerifyError> {
    let rpo = reachable_rpo(f);
    let mut place = vec![(u32::MAX, 0u32); f.insts.len()];
    for b in f.blocks.keys() {
        let bid = b.as_u32();
        for (k, &inst) in f.blocks[b].insts.iter().enumerate() {
            if let Some(slot) = place.get_mut(inst.index()) {
                *slot = (bid, k as u32);
            }
        }
    }
    let v = Verifier {
        m,
        f,
        rpo,
        place,
        dom_span: RefCell::new(Vec::new()),
        preds: RefCell::new(Vec::new()),
        has_back_edge: Cell::new(false),
        dom_steps: Cell::new(0),
        reach_steps: Cell::new(0),
        token_checks: Cell::new(0),
        guard_scans: Cell::new(0),
    };
    v.check_layout()?;
    v.check_entry_sig()?;
    v.check_terminators()?;
    v.check_reserved()?;
    v.check_reachability()?;
    for &b in &f.layout {
        for &inst in &f.blocks[b].insts {
            v.check_inst_types(inst)?;
        }
    }
    v.check_dominance()?;
    v.check_tokens()?;
    v.check_region_roots()?;
    v.check_facts()?;
    Ok(VerifyWork {
        dom_steps: v.dom_steps.get(),
        reach_steps: v.reach_steps.get(),
        token_checks: v.token_checks.get(),
        reach_cache_words: 0,
        guard_scans: v.guard_scans.get(),
    })
}

fn check_module_sig<'a>(
    m: &'a Module,
    seen: &mut HashMap<&'a str, &'a crate::ir::SigData>,
    checked_variadic: &mut [bool],
    name: &'a str,
    sig_id: crate::ir::SigId,
) -> VResult {
    let sig = &m.sigs[sig_id];
    if !checked_variadic[sig_id.index()] {
        checked_variadic[sig_id.index()] = true;
        if let Some(fixed) = sig.variadic {
            let mut non_token = 0usize;
            for p in &sig.params {
                if m.types.is_token(p.ty) {
                    continue;
                }
                if !matches!(
                    p.mode,
                    crate::ir::Mode::Val | crate::ir::Mode::Sext | crate::ir::Mode::Zext
                ) {
                    return Err(VerifyError {
                        class: ErrClass::CallSig,
                        func: name.to_string(),
                        msg: "invalid fixed prefix or unpromoted C variadic tail".into(),
                        dump: String::new(),
                    });
                }
                if non_token >= fixed as usize
                    && matches!(
                        m.types.get(p.ty),
                        TypeData::I8 | TypeData::I16 | TypeData::F32 | TypeData::Bool
                    )
                {
                    return Err(VerifyError {
                        class: ErrClass::CallSig,
                        func: name.to_string(),
                        msg: "invalid fixed prefix or unpromoted C variadic tail".into(),
                        dump: String::new(),
                    });
                }
                non_token += 1;
            }
            if fixed as usize > non_token {
                return Err(VerifyError {
                    class: ErrClass::CallSig,
                    func: name.to_string(),
                    msg: "invalid fixed prefix or unpromoted C variadic tail".into(),
                    dump: String::new(),
                });
            }
        }
    }
    match seen.get(name) {
        None => {
            seen.insert(name, sig);
        }
        Some(prev) if prev.same_callee_contract(sig, &m.types) => {}
        Some(_) => {
            return Err(VerifyError {
                class: ErrClass::CallSig,
                func: name.to_string(),
                msg: format!("`@{name}` is used with two different signatures"),
                dump: String::new(),
            });
        }
    }
    Ok(())
}

/// Verify a whole module: every function, plus cross-function callee
/// signature consistency.
pub fn verify_module(m: &Module) -> VResult {
    // A callee name must mean one signature everywhere.
    let mut seen: HashMap<&str, &crate::ir::SigData> =
        HashMap::with_capacity(m.funcs.len() + m.decls.len());
    let mut checked_variadic = vec![false; m.sigs.len()];
    for (name, sig) in &m.decls {
        check_module_sig(m, &mut seen, &mut checked_variadic, name.as_str(), *sig)?;
    }
    // Imports and definitions may agree on a signature. The optimizer's
    // per-name indexes must still have exactly one body to choose from.
    let mut defined = HashSet::with_capacity(m.funcs.len());
    for f in m.funcs.values() {
        if !defined.insert(f.name.as_str()) {
            return Err(VerifyError {
                class: ErrClass::CallSig,
                func: f.name.clone(),
                msg: format!("duplicate definition of `@{}`", f.name),
                dump: String::new(),
            });
        }
        check_module_sig(m, &mut seen, &mut checked_variadic, f.name.as_str(), f.sig)?;
        for ef in f.ext_funcs.values() {
            check_module_sig(
                m,
                &mut seen,
                &mut checked_variadic,
                ef.name.as_str(),
                ef.sig,
            )?;
        }
    }
    for f in m.funcs.values() {
        verify_function(m, f)?;
    }
    Ok(())
}

// ------------------------------------------------ pass-manager stub -----

/// Why a pass may legitimately lose a fact. Anything else is a D2
/// violation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Invalidation {
    /// The fact's subject value no longer exists.
    ValueDeleted,
    /// The region the fact talked about has been freed.
    RegionFreed,
}

/// The context a pass runs in. Losing a fact requires an explicit,
/// justified invalidation recorded here.
#[derive(Default)]
pub struct PassCtx {
    invalidated: Vec<(crate::facts::FactId, Invalidation)>,
}

impl PassCtx {
    pub fn invalidate(&mut self, fact: crate::facts::FactId, why: Invalidation) {
        self.invalidated.push((fact, why));
    }

    /// The invalidations a pass recorded (`c055bf8`: the real pass manager
    /// audits these against the compacted function).
    pub fn invalidations(&self) -> &[(crate::facts::FactId, Invalidation)] {
        &self.invalidated
    }
}

/// The first pass-manager contract stub (real manager in `c055bf8`): snapshot
/// the fact table, run the pass, and REJECT if any pre-existing fact
/// was lost or changed on a still-live value without a justified
/// invalidation — then re-verify the whole function. This is the
/// mechanized "passes may rely on facts and may not drop them", and
/// `--verify-each-pass` keeps it on in debug compilers and all CI runs.
pub fn run_pass(
    m: &mut Module,
    func: FuncId,
    pass_name: &str,
    pass: impl FnOnce(&mut Function, &mut PassCtx),
) -> VResult {
    let before: Vec<(crate::facts::FactId, crate::facts::FactData)> = m.funcs[func]
        .facts
        .iter()
        .map(|(id, fd)| (id, *fd))
        .collect();
    let mut ctx = PassCtx::default();
    pass(&mut m.funcs[func], &mut ctx);
    let f = &m.funcs[func];
    for (id, old) in before {
        let still_there = f.facts.get(id).is_some_and(|now| *now == old);
        if still_there {
            continue;
        }
        let justified = ctx.invalidated.iter().find(|(fid, _)| *fid == id);
        let Some(&(_, why)) = justified else {
            return Err(VerifyError {
                class: ErrClass::DroppedFact,
                func: f.name.clone(),
                msg: format!(
                    "pass `{pass_name}` dropped fact {id} ({}) without a justified invalidation — facts are semantics, not metadata (D2)",
                    old.kind.keyword()
                ),
                dump: print_function(m, f),
            });
        };
        if why == Invalidation::ValueDeleted && f.values.contains(old.kind.subject()) {
            return Err(VerifyError {
                class: ErrClass::DroppedFact,
                func: f.name.clone(),
                msg: format!(
                    "pass `{pass_name}` invalidated fact {id} as value-deleted, but its subject value still exists"
                ),
                dump: print_function(m, f),
            });
        }
    }
    verify_function(m, &m.funcs[func])
}

#[cfg(test)]
mod work_tests {
    use super::*;

    /// A chain of `n` blocks where every block uses `%x` defined in `b0`.
    fn dom_chain(n: usize) -> String {
        let mut s = "fn @chain(i64) -> i64 {\nb0(%x: i64):\n  jmp b1\n".to_string();
        for k in 1..n {
            let next = k + 1;
            s += &format!("b{k}:\n  %v{k} = iadd.wrap %x, %x\n  jmp b{next}\n");
        }
        s + &format!("b{n}:\n  %v{n} = iadd.wrap %x, %x\n  ret %v{n}\n}}\n")
    }

    /// Entry branches to a left arm of `n` load blocks reading `%m0` and a
    /// right arm that consumes `%m0` via a store and then runs `n` blocks to
    /// `ret`. Each left-arm load must verify the right-arm consumer cannot
    /// reach it.
    fn split_token_chains(n: usize) -> String {
        let mut s = "fn @split(bool, i64) -> i64 {\n\
                     b0(%c: bool, %v: i64):\n  \
                     %sz = iconst.i64 8\n  \
                     %p: ptr, %m0: mem.r0 = stack.alloc %sz\n  \
                     br %c, b1, b2\n"
            .to_string();
        // Left arm: b1 -> b3 -> b5 -> ... (n blocks, each loads %m0)
        // Right arm: b2 (stores %m0) -> b4 -> b6 -> ... (n blocks)
        s += "b1:\n  %l0 = load.i64 %p, %m0\n  jmp b3\n";
        s += "b2:\n  %m1: mem.r0 = store.i64 %v, %p, %m0\n  jmp b4\n";
        for k in 1..n {
            let lb = 2 * k + 1;
            let rb = 2 * k + 2;
            let lnext = 2 * (k + 1) + 1;
            let rnext = 2 * (k + 1) + 2;
            if k + 1 < n {
                s += &format!("b{lb}:\n  %l{k} = load.i64 %p, %m0\n  jmp b{lnext}\n");
                s += &format!("b{rb}:\n  %r{k} = iadd.wrap %v, %v\n  jmp b{rnext}\n");
            } else {
                s += &format!("b{lb}:\n  %l{k} = load.i64 %p, %m0\n  ret %l{k}\n");
                s += &format!("b{rb}:\n  %r{k} = iadd.wrap %v, %v\n  ret %r{k}\n");
            }
        }
        s + "}\n"
    }

    #[test]
    fn dominance_verification_grows_linearly_not_quadratically() {
        let run = |n: usize| {
            let m = crate::parse_module(&dom_chain(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies").dom_steps
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large * 4 <= small.max(1) * 9,
            "doubling chain depth must not quadruple dominance checks (64: {small}, 128: {large})"
        );
    }

    #[test]
    fn token_order_reachability_grows_linearly_not_quadratically() {
        let run = |n: usize| {
            let m = crate::parse_module(&split_token_chains(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies").reach_steps
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large * 4 <= small.max(1) * 9,
            "doubling blocks/loads must not quadruple token reachability walks (64: {small}, 128: {large})"
        );
    }

    /// One token consumed in `n` mutually exclusive dispatch arms that merge
    /// into an `n`-block tail. Checking linearity must neither compare every
    /// pair of arms (`n*(n-1)/2`) nor allocate/walk a bitset per arm through
    /// the tail.
    fn exclusive_arms_with_tail(n: usize) -> String {
        let mut s = "fn @dispatch(i64, i64) -> i64 {\n\
                     b0(%tag: i64, %v: i64):\n  \
                     %sz = iconst.i64 8\n  \
                     %p: ptr, %m0: mem.r0 = stack.alloc %sz\n  \
                     jmp b1\n"
            .to_string();
        let join = 2 * n + 1;
        for k in 0..n {
            let disp = 2 * k + 1;
            let arm = 2 * k + 2;
            let next = if k + 1 < n { 2 * (k + 1) + 1 } else { join };
            s += &format!(
                "b{disp}:\n  \
                 %k{k} = iconst.i64 {k}\n  \
                 %eq{k} = icmp.eq %tag, %k{k}\n  \
                 br %eq{k}, b{arm}, b{next}\n\
                 b{arm}:\n  \
                 %c{k}: mem.r0 = store.i64 %v, %p, %m0\n  \
                 jmp b{join}\n"
            );
        }
        for t in 0..n {
            let cur = join + t;
            let nxt = cur + 1;
            if t + 1 < n {
                s += &format!("b{cur}:\n  %t{t} = iadd.wrap %v, %v\n  jmp b{nxt}\n");
            } else {
                s += &format!("b{cur}:\n  ret %v\n");
            }
        }
        s + "}\n"
    }

    /// A cyclic chain of `n` sequential tokens where each token `%m{k}` is
    /// defined in one block, loaded in the next block, and consumed in the
    /// following block. Checking token order must not walk the whole cycle
    /// or cache a full bitset per `(consumer, def)` pair.
    fn cyclic_sequential_tokens(n: usize) -> String {
        let mut s = "fn @seqtok(bool, i64) -> i64 {\n\
                     b0(%c: bool, %v: i64):\n  \
                     jmp b1\n\
                     b1:\n  \
                     %sz = iconst.i64 8\n  \
                     %p: ptr, %m0: mem.r0 = stack.alloc %sz\n  \
                     jmp b2\n"
            .to_string();
        let exit = 2 * n + 2;
        for k in 0..n {
            let load_b = 2 * k + 2;
            let store_b = 2 * k + 3;
            let next_m = k + 1;
            s += &format!(
                "b{load_b}:\n  \
                 %l{k} = load.i64 %p, %m{k}\n  \
                 jmp b{store_b}\n\
                 b{store_b}:\n  \
                 %m{next_m}: mem.r0 = store.i64 %l{k}, %p, %m{k}\n  "
            );
            if k + 1 < n {
                s += &format!("jmp b{}\n", store_b + 1);
            } else {
                s += &format!("br %c, b1, b{exit}\n");
            }
        }
        s += &format!("b{exit}:\n  ret %l{}\n}}\n", n - 1);
        s
    }

    #[test]
    fn mutually_exclusive_token_consumers_grow_linearly() {
        let run = |n: usize| {
            let m = crate::parse_module(&exclusive_arms_with_tail(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies")
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large.token_checks * 4 <= small.token_checks.max(1) * 9,
            "doubling mutually exclusive consumers must not quadruple token checks (64: {}, 128: {})",
            small.token_checks,
            large.token_checks
        );
        assert!(
            large.reach_steps * 4 <= small.reach_steps.max(1) * 9,
            "doubling mutually exclusive consumers must not quadruple reachability steps (64: {}, 128: {})",
            small.reach_steps,
            large.reach_steps
        );
        assert!(
            large.reach_cache_words <= small.reach_cache_words.max(1) * 2,
            "doubling mutually exclusive consumers must not grow reachability cache superlinearly (64: {}, 128: {})",
            small.reach_cache_words,
            large.reach_cache_words
        );
    }

    #[test]
    fn sequential_token_chain_reachability_grows_linearly() {
        let run = |n: usize| {
            let m = crate::parse_module(&cyclic_sequential_tokens(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies")
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large.reach_steps * 4 <= small.reach_steps.max(1) * 9,
            "doubling sequential tokens must not quadruple reachability steps (64: {}, 128: {})",
            small.reach_steps,
            large.reach_steps
        );
        assert!(
            large.reach_cache_words <= small.reach_cache_words.max(1) * 2,
            "doubling sequential tokens must not grow reachability cache superlinearly (64: {}, 128: {})",
            small.reach_cache_words,
            large.reach_cache_words
        );
    }

    /// `n` independently defined tokens crossing an early self-loop and a
    /// shared `n`-block spine, with all loads before the stores and all
    /// consumers in the terminal block (or followed by a shared post-store
    /// tail when `post_tail` is true).
    fn shared_live_ranges(n: usize, post_tail: bool) -> String {
        use std::fmt::Write;
        let mut text = String::from(
            "fn @shared(bool, i64) -> i64 {\nb0(%c: bool, %x: i64):\n  %sz = iconst.i64 8\n",
        );
        for k in 0..n {
            writeln!(text, "  %p{k}: ptr, %m{k}: mem.r{k} = stack.alloc %sz").unwrap();
        }
        text.push_str("  jmp b1\nb1:\n  br %c, b1, b2\n");
        for k in 2..=n {
            writeln!(text, "b{k}:\n  jmp b{}", k + 1).unwrap();
        }
        writeln!(text, "b{}:", n + 1).unwrap();
        for k in 0..n {
            writeln!(text, "  %l{k} = load.i64 %p{k}, %m{k}").unwrap();
        }
        writeln!(text, "  jmp b{}\nb{}:", n + 2, n + 2).unwrap();
        for k in 0..n {
            writeln!(text, "  %after{k}: mem.r{k} = store.i64 %x, %p{k}, %m{k}").unwrap();
        }
        if post_tail {
            writeln!(text, "  jmp b{}", n + 3).unwrap();
            for t in 0..n {
                let cur = n + 3 + t;
                if t + 1 < n {
                    writeln!(text, "b{cur}:\n  jmp b{}", cur + 1).unwrap();
                } else {
                    writeln!(text, "b{cur}:\n  ret %x").unwrap();
                }
            }
        } else {
            text.push_str("  ret %x\n");
        }
        text.push_str("}\n");
        text
    }

    /// `n` independently defined tokens crossing a shared `n`-block spine
    /// before branching into two mutually exclusive consumer arms.
    fn shared_live_ranges_exclusive_consumers(n: usize) -> String {
        use std::fmt::Write;
        let mut text = String::from(
            "fn @shared_excl(bool, i64) -> i64 {\nb0(%c: bool, %x: i64):\n  %sz = iconst.i64 8\n",
        );
        for k in 0..n {
            writeln!(text, "  %p{k}: ptr, %m{k}: mem.r{k} = stack.alloc %sz").unwrap();
        }
        text.push_str("  jmp b1\nb1:\n  br %c, b1, b2\n");
        for k in 2..=n {
            writeln!(text, "b{k}:\n  jmp b{}", k + 1).unwrap();
        }
        let left = n + 2;
        let right = n + 3;
        let join = n + 4;
        writeln!(text, "b{}:\n  br %c, b{left}, b{right}", n + 1).unwrap();
        writeln!(text, "b{left}:").unwrap();
        for k in 0..n {
            writeln!(text, "  %a{k}: mem.r{k} = store.i64 %x, %p{k}, %m{k}").unwrap();
        }
        writeln!(text, "  jmp b{join}").unwrap();
        writeln!(text, "b{right}:").unwrap();
        for k in 0..n {
            writeln!(text, "  %b{k}: mem.r{k} = store.i64 %x, %p{k}, %m{k}").unwrap();
        }
        writeln!(text, "  jmp b{join}").unwrap();
        for t in 0..n {
            let cur = join + t;
            if t + 1 < n {
                writeln!(text, "b{cur}:\n  jmp b{}", cur + 1).unwrap();
            } else {
                writeln!(text, "b{cur}:\n  ret %x").unwrap();
            }
        }
        text.push_str("}\n");
        text
    }

    #[test]
    fn shared_live_ranges_token_order_grows_linearly() {
        for post_tail in [false, true] {
            let run = |n: usize| {
                let m = crate::parse_module(&shared_live_ranges(n, post_tail)).expect("parses");
                let f = m.funcs.values().next().expect("one func");
                verify_function_work(&m, f).expect("verifies")
            };
            let small = run(64);
            let large = run(128);
            assert!(
                large.reach_steps * 4 <= small.reach_steps.max(1) * 9,
                "shared live ranges (post_tail={post_tail}) must not quadruple token reachability steps (64: {}, 128: {})",
                small.reach_steps,
                large.reach_steps
            );
            assert!(
                large.token_checks * 4 <= small.token_checks.max(1) * 9,
                "shared live ranges (post_tail={post_tail}) must not quadruple token checks (64: {}, 128: {})",
                small.token_checks,
                large.token_checks
            );
        }
    }

    #[test]
    fn shared_live_ranges_token_linearity_grows_linearly() {
        let run = |n: usize| {
            let m =
                crate::parse_module(&shared_live_ranges_exclusive_consumers(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies")
        };
        let small = run(64);
        let large = run(128);
        assert!(
            large.reach_steps * 4 <= small.reach_steps.max(1) * 9,
            "shared live ranges with mutually exclusive consumers must not quadruple reachability steps (64: {}, 128: {})",
            small.reach_steps,
            large.reach_steps
        );
        assert!(
            large.token_checks * 4 <= small.token_checks.max(1) * 9,
            "shared live ranges with mutually exclusive consumers must not quadruple token checks (64: {}, 128: {})",
            small.token_checks,
            large.token_checks
        );
    }

    /// `n` loop-carried tokens defined at loop header `b1`, sharing a pre-load
    /// spine, a mid-spine between loads and stores, and a post-store latch
    /// spine returning to `b1`.
    fn loop_carried_shared_live_ranges(n: usize) -> String {
        use std::fmt::Write;
        let mut s = String::from(
            "fn @loop_shared(bool, i64) -> i64 {\nb0(%c: bool, %x: i64):\n  %sz = iconst.i64 8\n",
        );
        for k in 0..n {
            writeln!(s, "  %p{k}: ptr, %m0_{k}: mem.r{k} = stack.alloc %sz").unwrap();
        }
        s.push_str("  jmp b1(");
        for k in 0..n {
            if k > 0 {
                s.push_str(", ");
            }
            write!(s, "%m0_{k}").unwrap();
        }
        s.push_str(")\nb1(");
        for k in 0..n {
            if k > 0 {
                s.push_str(", ");
            }
            write!(s, "%mh_{k}: mem.r{k}").unwrap();
        }
        s.push_str("):\n  jmp b2\n");
        let load_b = n + 2;
        for b in 2..load_b {
            writeln!(s, "b{b}:\n  jmp b{}", b + 1).unwrap();
        }
        writeln!(s, "b{load_b}:").unwrap();
        for k in 0..n {
            writeln!(s, "  %l{k} = load.i64 %p{k}, %mh_{k}").unwrap();
        }
        writeln!(s, "  jmp b{}", load_b + 1).unwrap();
        let store_b = 2 * n + 2;
        for b in (load_b + 1)..store_b {
            writeln!(s, "b{b}:\n  jmp b{}", b + 1).unwrap();
        }
        writeln!(s, "b{store_b}:").unwrap();
        for k in 0..n {
            writeln!(s, "  %mn_{k}: mem.r{k} = store.i64 %x, %p{k}, %mh_{k}").unwrap();
        }
        writeln!(s, "  jmp b{}", store_b + 1).unwrap();
        let latch_b = 3 * n + 2;
        for b in (store_b + 1)..latch_b {
            writeln!(s, "b{b}:\n  jmp b{}", b + 1).unwrap();
        }
        let exit_b = latch_b + 1;
        write!(s, "b{latch_b}:\n  br %c, b1(").unwrap();
        for k in 0..n {
            if k > 0 {
                s.push_str(", ");
            }
            write!(s, "%mn_{k}").unwrap();
        }
        writeln!(s, "), b{exit_b}").unwrap();
        writeln!(s, "b{exit_b}:\n  ret %x\n}}").unwrap();
        s
    }

    #[test]
    fn loop_carried_shared_live_ranges_grow_linearly() {
        let run = |n: usize| {
            let m = crate::parse_module(&loop_carried_shared_live_ranges(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies")
        };
        let small = run(32);
        let large = run(64);
        assert!(
            large.reach_steps * 4 <= small.reach_steps.max(1) * 9,
            "loop-carried shared live ranges must not quadruple reach steps (32: {}, 64: {})",
            small.reach_steps,
            large.reach_steps
        );
    }

    #[test]
    fn rejects_outer_token_load_before_store_across_loop_backedge() {
        let text = "\
fn @bad_loop_order(bool, i64) -> i64 {
b0(%c: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  jmp b1
b1:
  %l = load.i64 %p, %m0
  jmp b2
b2:
  %m1: mem.r0 = store.i64 %x, %p, %m0
  br %c, b1, b3
b3:
  ret %l
}
";
        let m = crate::parse_module(text).expect("parses");
        let err = verify_module(&m).expect_err("must reject load reachable via loop back-edge");
        assert_eq!(err.class, ErrClass::TokenOrder);
    }

    #[test]
    fn rejects_outer_token_double_consume_across_loop_backedge() {
        let text = "\
fn @bad_loop_lin(bool, i64) -> i64 {
b0(%c: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  jmp b1
b1:
  %m1: mem.r0 = store.i64 %x, %p, %m0
  br %c, b2, b3
b2:
  %m2: mem.r0 = store.i64 %x, %p, %m0
  jmp b1
b3:
  ret %x
}
";
        let m = crate::parse_module(text).expect("parses");
        let err = verify_module(&m).expect_err("must reject double consume across loop");
        assert_eq!(err.class, ErrClass::TokenLinearity);
    }

    #[test]
    fn rejects_edge_consumer_looping_back_to_branch_block_load() {
        let text = "\
fn @bad_edge_loop(bool, i64) -> i64 {
b0(%c: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  jmp b1
b1:
  %l = load.i64 %p, %m0
  br %c, b2(%m0), b3
b2(%m_in: mem.r0):
  jmp b1
b3:
  ret %l
}
";
        let m = crate::parse_module(text).expect("parses");
        let err = verify_module(&m)
            .expect_err("must reject edge consumer whose target loops back to load");
        assert_eq!(err.class, ErrClass::TokenOrder);
    }

    #[test]
    fn loop_carried_token_accepts_redef_and_rejects_post_store_load() {
        let valid = "\
fn @ok_loop_redef(bool, i64) -> i64 {
b0(%c: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  jmp b1(%m0)
b1(%mc: mem.r0):
  %l = load.i64 %p, %mc
  jmp b2
b2:
  %mn: mem.r0 = store.i64 %x, %p, %mc
  br %c, b1(%mn), b3
b3:
  ret %l
}
";
        let m = crate::parse_module(valid).expect("parses");
        verify_module(&m).expect("loop-carried redefinition at header is valid");

        let invalid = "\
fn @bad_loop_post_load(bool, i64) -> i64 {
b0(%c: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  jmp b1(%m0)
b1(%mc: mem.r0):
  jmp b2
b2:
  %mn: mem.r0 = store.i64 %x, %p, %mc
  jmp b3
b3:
  %l = load.i64 %p, %mc
  br %c, b1(%mn), b4
b4:
  ret %l
}
";
        let m = crate::parse_module(invalid).expect("parses");
        let err = verify_module(&m).expect_err("load after store before header redef is invalid");
        assert_eq!(err.class, ErrClass::TokenOrder);
    }

    #[test]
    fn irreducible_cfg_token_order_accepts_valid_and_rejects_invalid() {
        // Two-entry irreducible cycle b1 <-> b2 dominated by b0.
        let valid = "\
fn @irred_ok(bool, bool, i64) -> i64 {
b0(%c1: bool, %c2: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  br %c1, b1, b2
b1:
  %l1 = load.i64 %p, %m0
  br %c2, b2, b3
b2:
  %l2 = load.i64 %p, %m0
  br %c2, b1, b3
b3:
  %m1: mem.r0 = store.i64 %x, %p, %m0
  ret %x
}
";
        let m = crate::parse_module(valid).expect("parses");
        verify_module(&m).expect("valid irreducible CFG with terminal store must verify");

        let invalid = "\
fn @irred_bad(bool, bool, i64) -> i64 {
b0(%c1: bool, %c2: bool, %x: i64):
  %sz = iconst.i64 8
  %p: ptr, %m0: mem.r0 = stack.alloc %sz
  br %c1, b1, b2
b1:
  %m1: mem.r0 = store.i64 %x, %p, %m0
  br %c2, b2, b3
b2:
  %l2 = load.i64 %p, %m0
  br %c2, b1, b3
b3:
  ret %x
}
";
        let m = crate::parse_module(invalid).expect("parses");
        let err =
            verify_module(&m).expect_err("store in b1 reaches load in b2 across irreducible cycle");
        assert_eq!(err.class, ErrClass::TokenOrder);
    }

    #[test]
    fn guarded_noalias_facts_grow_linearly() {
        let make = |n: usize| -> String {
            let mut s = "fn @guarded_chain(mut ptr, ptr, i64) -> i64 {\n".to_string();
            for k in 0..n {
                s += &format!("  fact noalias %fa{k} %fb{k} : guard %g{k}\n");
            }
            s += "b0(%a: ptr, %b: ptr, %len: i64):\n  %z = iconst.i64 0\n  jmp b1\n";
            let exit = 2 * n + 1;
            for k in 0..n {
                let guard_blk = 2 * k + 1;
                let taken_blk = 2 * k + 2;
                let next_blk = if k + 1 == n { exit } else { 2 * (k + 1) + 1 };
                s += &format!(
                    "b{guard_blk}:\n  \
                     %ea{k} = ptr.off %a, %len, 8\n  \
                     %eb{k} = ptr.off %b, %len, 8\n  \
                     %c1_{k} = icmp.ule %ea{k}, %b\n  \
                     %c2_{k} = icmp.ule %eb{k}, %a\n  \
                     %g{k} = bor %c1_{k}, %c2_{k}\n  \
                     br %g{k}, b{taken_blk}, b{exit}\n\
                     b{taken_blk}:\n  \
                     %fa{k} = ptr.off %a, %z, 1\n  \
                     %fb{k} = ptr.off %b, %z, 1\n  \
                     jmp b{next_blk}\n"
                );
            }
            s += &format!("b{exit}:\n  ret %z\n}}\n");
            s
        };
        let measure = |n: usize| -> usize {
            let m = crate::parse_module(&make(n)).expect("parses");
            let f = m.funcs.values().next().expect("one func");
            verify_function_work(&m, f).expect("verifies").guard_scans
        };
        let small = measure(32);
        let large = measure(64);
        assert!(
            large * 4 <= small.max(1) * 9,
            "doubling guarded noalias facts must not quadruple guard scans (32: {small}, 64: {large})"
        );
    }
}
