//! The WIR data model: a [`Module`] of [`Function`]s, each a flat set
//! of arenas plus a block layout order. Blocks carry typed BLOCK
//! PARAMETERS and branches pass argument lists — no φ instruction
//! exists anywhere in this IR (D1). Function parameters are the entry
//! block's parameters.
//!
//! All per-entity data lives in side tables reached by u32 indices;
//! a value knows its def (instruction result or block param) via its
//! [`ValueData`]. The mutation surface here is deliberately RAW —
//! append-only plus LIFO rollback ([`Function::mark`] /
//! [`Function::truncate_to_mark`]); the builder (Braun on-the-fly
//! SSA, peephole-at-construction) wraps it.

use std::collections::HashMap;

use crate::entity::{EntityList, EntityRef, ListPool, Mark, PrimaryMap, entity_id};
use crate::facts::{FactData, FactId};
use crate::ops::{FloatCc, IntCc, Opcode, TrapKind};
use crate::types::{TypeId, TypeInterner};

entity_id!(
    /// A function in a module.
    pub struct FuncId, "fn"
);
entity_id!(
    /// A basic block within a function.
    pub struct Block, "b"
);
entity_id!(
    /// An instruction within a function.
    pub struct Inst, "inst"
);
entity_id!(
    /// An SSA value: a block parameter or an instruction result.
    pub struct Value, "%"
);
entity_id!(
    /// A signature (interned per module).
    pub struct SigId, "sig"
);
entity_id!(
    /// A callee referenced by this function (name + signature).
    pub struct ExtFunc, "f"
);

/// Parameter passing mode — the language's call-site modes, carried by
/// every WIR signature so backends and the verifier see them (c04's
/// theorems about `mut`/`read`/`take` params attach here).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Plain by-value parameter (no keyword in text).
    Val,
    /// `mut` — exclusive for the call: noalias + dereferenceable.
    Mut,
    /// `read` — immutable for the call: Frozen.
    Read,
    /// `take` — ownership transfers to the callee.
    Take,
    /// wolf-lang#549 (`[abi.c.import]`): a plain value the C membrane widens
    /// to 32 bits SIGNED before the call — C's rule for a narrow
    /// argument (`i8`/`i16`), which clang's callees rely on and the
    /// Apple arm64 ABI requires. Only a `c.*` import carries it.
    Sext,
    /// wolf-lang#549: the unsigned twin of [`Mode::Sext`] (`u8`, `u16`, `bool`,
    /// `byte`): zero-extended to 32 bits before the call.
    Zext,
}

impl Mode {
    pub fn keyword(self) -> Option<&'static str> {
        match self {
            Mode::Val => None,
            Mode::Mut => Some("mut"),
            Mode::Read => Some("read"),
            Mode::Take => Some("take"),
            Mode::Sext => Some("sext"),
            Mode::Zext => Some("zext"),
        }
    }
}

/// One signature parameter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Param {
    pub ty: TypeId,
    pub mode: Mode,
}

impl Param {
    pub fn val(ty: TypeId) -> Param {
        Param {
            ty,
            mode: Mode::Val,
        }
    }
}

/// A function signature: mode-carrying params (token params are
/// ordinary params of `mem.rN`/`io` type) and result types. Calls
/// consume their token args and mint one successor token per token
/// param, appended after the declared results in param order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SigData {
    pub params: Vec<Param>,
    pub results: Vec<TypeId>,
    /// C variadic fixed prefix, counted before token erasure. The count
    /// includes NON-TOKEN parameters only. A definition holds its fixed
    /// params; each call site holds its complete promoted argument list.
    pub variadic: Option<u32>,
}

impl SigData {
    /// One C symbol has one fixed prototype, but each variadic call has
    /// its own promoted tail and caller-local effect-token signature.
    pub fn same_callee_contract(&self, other: &Self, types: &TypeInterner) -> bool {
        if self == other {
            return true;
        }
        let (Some(a), Some(b)) = (self.variadic, other.variadic) else {
            return false;
        };
        if a != b || self.results != other.results {
            return false;
        }
        let left: Vec<_> = self
            .params
            .iter()
            .filter(|p| !types.is_token(p.ty))
            .collect();
        let right: Vec<_> = other
            .params
            .iter()
            .filter(|p| !types.is_token(p.ty))
            .collect();
        let n = a as usize;
        left.len() >= n
            && right.len() >= n
            && left[..n].iter().zip(&right[..n]).all(|(x, y)| x.ty == y.ty)
    }
}

/// A callee: resolved by name at link/lower time; the signature is the
/// contract the verifier checks call sites against.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ExtFuncData {
    pub name: String,
    pub sig: SigId,
}

/// Non-operand instruction payload. Small and closed: everything else
/// about an instruction is its opcode, operands, and result values.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Aux {
    None,
    /// `iconst` payload (sign-extended to i64) / `agg.get` field index.
    Int(i64),
    /// `fconst` payload as raw IEEE-754 bits (byte-stable dumps).
    FloatBits(u64),
    /// `bconst` payload.
    Bool(bool),
    /// `icmp` condition.
    IntCc(IntCc),
    /// `fcmp` condition.
    FloatCc(FloatCc),
    /// `ptr.off` element size in bytes.
    Scale(u64),
    /// `call` callee.
    Callee(ExtFunc),
    /// `jmp` target.
    Jump(BlockCall),
    /// `br` targets (then, else).
    Br(BlockCall, BlockCall),
    /// `trap` kind — which check this trap reports (`Assert`
    /// prints as bare `trap`, the original form).
    Trap(TrapKind),
    /// `data.addr` payload: index into [`Module::data`] (`0a68e8c` — the
    /// str/data story; string literals live in module data).
    Data(u32),
    /// `call.ind` payload (`18931bc`): the callee's signature. In text the
    /// sig renders INLINE through `render_sig` — full content, modes
    /// and types, never the raw id — because the D8 hash input is the
    /// printed form and a `sig3` spelling would be its first
    /// non-content byte.
    Sig(SigId),
}

/// A branch edge: target block plus the arguments passed to its params.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BlockCall {
    pub block: Block,
    pub args: EntityList<Value>,
}

/// An instruction: opcode + operand list + results + auxiliary payload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InstData {
    pub op: Opcode,
    /// Value operands (branch-edge arguments live in `aux`, not here).
    pub args: EntityList<Value>,
    /// Result values, in order. Terminators have none; most ops one;
    /// `call` may have several (declared results + successor tokens).
    pub results: EntityList<Value>,
    pub aux: Aux,
}

/// A source span attached to an instruction (`8a5747d`): byte offsets into
/// the function's source file ([`Function::src_file`]). Debug aux, NOT
/// part of the canonical textual format — like fact spans and tag
/// names, spans do not survive print → parse (the D8 hash input is the
/// printed form). Dropping them is always sound; line tables (`8a5747d`
/// DWARF) consume them through the backend's `DebugSink`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SrcSpan {
    pub lo: u32,
    pub hi: u32,
}

/// The constant-time contract carried on a WIR function (c28, spec/09
/// `[ct.attr.carry]`): which signature parameters are SECRET — the
/// taint sources of `[ct.taint.source]`. Everything not listed
/// (public exemptions, effect tokens) is public. Indices are into the
/// function's `SigData::params`, sorted ascending; the set is part of
/// the canonical text, so the contract rides the D8 body hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtContract {
    pub secret_params: Vec<u16>,
}

/// One named source binding's SSA definition (`8a5747d` debug aux): `name`
/// currently holds `val`. A name may appear many times — once per
/// (re)binding or assignment — and one value may carry several names
/// (GVN dedup). Like [`SrcSpan`]s, these are non-canonical: the
/// printer ignores them, backends read them to emit variable DIEs.
#[derive(Clone, Debug)]
pub struct DebugVarData {
    /// Source type and storage view, independent of canonical SSA shape.
    pub ty: Option<crate::debug::DebugType>,
    pub name: String,
    pub val: Value,
    /// Additional SSA pieces and their byte offsets in a debug-only spill.
    /// A specialized borrowed byte view is (val at 0, length at 8); no
    /// synthetic aggregate instruction enters canonical WIR just for debug.
    pub pieces: Vec<(Value, u32)>,
    /// True for function parameters (DW_TAG_formal_parameter).
    pub param: bool,
}

/// Where a value comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValueDef {
    /// Result `index` of an instruction.
    Result(Inst, u16),
    /// Parameter `index` of a block.
    Param(Block, u16),
}

/// A value: its type and its def site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ValueData {
    pub ty: TypeId,
    pub def: ValueDef,
}

/// A basic block: typed parameters plus its instructions in order.
#[derive(Clone, Debug, Default)]
pub struct BlockData {
    pub params: EntityList<Value>,
    pub insts: Vec<Inst>,
}

/// A rollback point across all of a function's arenas (LIFO delete;
/// speculative construction).
#[derive(Clone, Copy, Debug)]
pub struct FuncMark {
    blocks: Mark,
    insts: Mark,
    values: Mark,
    facts: Mark,
    ext_funcs: Mark,
    vpool: Mark,
    layout_len: u32,
}

/// A function: arenas + side tables + block layout order. `layout[0]`
/// is the entry block; its parameters are the function's parameters
/// and must match the signature.
#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub sig: SigId,
    /// C membrane export (`6bfff9a`): the function is defined under the
    /// C convention with an UNMANGLED linker symbol (its WIR name) and
    /// external linkage. Textually `export fn @name…`. Everything else
    /// stays `wolf-abi-3` internal.
    pub export: bool,
    /// wolf-lang#549 (`[abi.c.export]`): how an EXPORT widens a narrow integer
    /// or `bool` result to 32 bits before it returns — [`Mode::Sext`],
    /// [`Mode::Zext`], or [`Mode::Val`] for none. C's callers on the
    /// Apple arm64 target rely on the callee's extension (clang marks
    /// the result `signext`/`zeroext` there); WIR's `i8` is both `i8`
    /// and `u8`, so lowering records the signedness here. Canonical:
    /// textually `export sext fn @name…`.
    pub ret_ext: Mode,
    /// c28 — the constant-time contract ([ct.attr.carry]): `Some` iff
    /// the source function carried `#[consttime]`. Canonical and
    /// hash-bearing: textually `consttime(i, j) fn @name…` where the
    /// indices are the SECRET signature parameters (the taint
    /// sources). The verifier (`crate::ct`) enforces `[ct.taint]`
    /// over marked functions; the mid-end treats them as inlining
    /// boundaries ([ct.attr.barrier]).
    pub consttime: Option<CtContract>,
    /// wolf-lang#576 (`[abi.link.section]`): the object section the function's
    /// code is placed in, from `#[section(".name")]`; `None` is the
    /// target's text section. Canonical and hash-bearing: textually
    /// `section ".name" fn @name…`.
    pub section: Option<String>,
    /// Build-only placement policy, not source syntax or canonical WIR. The
    /// driver keys these inputs separately from body hashes. `cold` is set
    /// before optimization; source ownership is filled after optimization.
    pub cold: bool,
    pub code_home: Option<String>,
    pub blocks: PrimaryMap<Block, BlockData>,
    pub insts: PrimaryMap<Inst, InstData>,
    pub values: PrimaryMap<Value, ValueData>,
    pub facts: PrimaryMap<FactId, FactData>,
    pub ext_funcs: PrimaryMap<ExtFunc, ExtFuncData>,
    /// Block order for printing/canonical numbering. Entry first.
    pub layout: Vec<Block>,
    /// The one packed pool for every value list in this function
    /// (operands, results, block params, branch args).
    pub vpool: ListPool<Value>,
    /// `8a5747d` debug aux: the source file (a `wolf_span::FileId` index)
    /// this function's spans point into. `None` for synthetic
    /// functions (entry shims, hand-built fixtures) — no line table.
    pub src_file: Option<u32>,
    /// `8a5747d` debug aux: the span every subsequently appended instruction
    /// records ([`Function::append_inst`] reads it). Lowering sets it
    /// per statement; synthesized code (defer chains, trap checks)
    /// inherits the enclosing statement's span.
    pub span_cursor: Option<SrcSpan>,
    /// Per-instruction source spans, parallel to `insts` (same length
    /// always; rolled back together). Non-canonical (see [`SrcSpan`]).
    srcspans: Vec<Option<SrcSpan>>,
    /// Named-binding definitions for variable DIEs (`8a5747d`). Rolled back
    /// with the value arena; rewritten by the builder's value
    /// replacement. Non-canonical.
    pub debug_vars: Vec<DebugVarData>,
}

impl Function {
    pub fn new(name: impl Into<String>, sig: SigId) -> Function {
        Function {
            name: name.into(),
            sig,
            export: false,
            ret_ext: Mode::Val,
            consttime: None,
            section: None,
            cold: false,
            code_home: None,
            blocks: PrimaryMap::new(),
            insts: PrimaryMap::new(),
            values: PrimaryMap::new(),
            facts: PrimaryMap::new(),
            ext_funcs: PrimaryMap::new(),
            layout: Vec::new(),
            vpool: ListPool::new(),
            src_file: None,
            span_cursor: None,
            srcspans: Vec::new(),
            debug_vars: Vec::new(),
        }
    }

    /// The source span recorded for `inst`, if any (`8a5747d` debug aux).
    pub fn srcspan(&self, inst: Inst) -> Option<SrcSpan> {
        self.srcspans.get(inst.index()).copied().flatten()
    }

    /// Record a named binding's current SSA definition (`8a5747d` debug
    /// aux; see [`DebugVarData`]).
    pub fn add_debug_var(&mut self, name: impl Into<String>, val: Value, param: bool) {
        let name = name.into();
        let ty = self
            .debug_vars
            .iter()
            .rev()
            .find(|dv| dv.name == name && self.value_ty(dv.val) == self.value_ty(val))
            .and_then(|dv| dv.ty.clone());
        self.debug_vars.push(DebugVarData {
            ty,
            name,
            val,
            pieces: Vec::new(),
            param,
        });
    }

    pub fn entry(&self) -> Option<Block> {
        self.layout.first().copied()
    }

    /// Create a block with the given parameter types, append it to the
    /// layout, and mint its parameter values.
    pub fn make_block(&mut self, param_tys: &[TypeId]) -> Block {
        let block = self.blocks.next_key();
        let params = if param_tys.len() <= 4 {
            let mut buf = [Value::new(0); 4];
            for (i, &ty) in param_tys.iter().enumerate() {
                buf[i] = self.values.push(ValueData {
                    ty,
                    def: ValueDef::Param(block, i as u16),
                });
            }
            self.vpool.intern(&buf[..param_tys.len()])
        } else {
            let mut params = Vec::with_capacity(param_tys.len());
            for (i, &ty) in param_tys.iter().enumerate() {
                params.push(self.values.push(ValueData {
                    ty,
                    def: ValueDef::Param(block, i as u16),
                }));
            }
            self.vpool.intern(&params)
        };
        let b = self.blocks.push(BlockData {
            params,
            insts: Vec::new(),
        });
        debug_assert_eq!(b, block);
        self.layout.push(block);
        block
    }

    pub fn block_params(&self, block: Block) -> Vec<Value> {
        self.vpool.get(self.blocks[block].params)
    }

    /// Append an instruction to a block, minting one result value per
    /// entry in `result_tys`. Returns the instruction and its results.
    pub fn append_inst(
        &mut self,
        block: Block,
        op: Opcode,
        args: &[Value],
        result_tys: &[TypeId],
        aux: Aux,
    ) -> (Inst, Vec<Value>) {
        let (inst, first_val) = self.append_inst_noalloc(block, op, args, result_tys, aux);
        let mut results = Vec::with_capacity(result_tys.len());
        for i in 0..result_tys.len() {
            results.push(Value::new(first_val + i as u32));
        }
        (inst, results)
    }

    /// Append an instruction to `block` without heap-allocating a result
    /// `Vec`. Returns `(inst, first_result_u32)`; the `result_tys.len()`
    /// minted results are `Value::new(first_result_u32 + k)`.
    pub(crate) fn append_inst_noalloc(
        &mut self,
        block: Block,
        op: Opcode,
        args: &[Value],
        result_tys: &[TypeId],
        aux: Aux,
    ) -> (Inst, u32) {
        let inst = self.insts.next_key();
        let first_val = self.values.next_key().as_u32();
        let rlist = if result_tys.len() <= 4 {
            let mut buf = [Value::new(0); 4];
            for (i, &ty) in result_tys.iter().enumerate() {
                buf[i] = self.values.push(ValueData {
                    ty,
                    def: ValueDef::Result(inst, i as u16),
                });
            }
            self.vpool.intern(&buf[..result_tys.len()])
        } else {
            let mut results = Vec::with_capacity(result_tys.len());
            for (i, &ty) in result_tys.iter().enumerate() {
                results.push(self.values.push(ValueData {
                    ty,
                    def: ValueDef::Result(inst, i as u16),
                }));
            }
            self.vpool.intern(&results)
        };
        let args = self.vpool.intern(args);
        let i = self.insts.push(InstData {
            op,
            args,
            results: rlist,
            aux,
        });
        debug_assert_eq!(i, inst);
        self.srcspans.push(self.span_cursor);
        self.blocks[block].insts.push(inst);
        (inst, first_val)
    }

    /// Declare a callee for use by `call` instructions in this function.
    pub fn import_func(&mut self, name: impl Into<String>, sig: SigId) -> ExtFunc {
        self.ext_funcs.push(ExtFuncData {
            name: name.into(),
            sig,
        })
    }

    /// Attach a fact. Facts are entities: printed, hashed, verified —
    /// never droppable metadata (D2).
    pub fn add_fact(&mut self, fact: FactData) -> FactId {
        self.facts.push(fact)
    }

    /// Intern a branch edge for `Aux::Jump`/`Aux::Br`.
    pub fn block_call(&mut self, block: Block, args: &[Value]) -> BlockCall {
        BlockCall {
            block,
            args: self.vpool.intern(args),
        }
    }

    /// The type of a value.
    pub fn value_ty(&self, v: Value) -> TypeId {
        self.values[v].ty
    }

    // ---- LIFO delete (truncate-to-mark; Click §5, for the builder) -------------

    /// Snapshot every arena length.
    pub fn mark(&self) -> FuncMark {
        FuncMark {
            blocks: self.blocks.mark(),
            insts: self.insts.mark(),
            values: self.values.mark(),
            facts: self.facts.mark(),
            ext_funcs: self.ext_funcs.mark(),
            vpool: self.vpool.mark(),
            layout_len: self.layout.len() as u32,
        }
    }

    /// O(1) rollback of a single instruction just appended to `block` at
    /// `mark` (no blocks, facts, ext_funcs, debug_vars, or layout entries
    /// minted since `mark`).
    pub(crate) fn pop_last_inst(&mut self, block: Block, mark: FuncMark) {
        debug_assert_eq!(self.blocks.mark(), mark.blocks);
        debug_assert_eq!(self.facts.mark(), mark.facts);
        debug_assert_eq!(self.ext_funcs.mark(), mark.ext_funcs);
        debug_assert_eq!(self.layout.len(), mark.layout_len as usize);
        let popped = self.blocks[block].insts.pop();
        debug_assert_eq!(popped, Some(Inst::new(mark.insts.0)));
        self.insts.truncate_to(mark.insts);
        self.srcspans.truncate(mark.insts.0 as usize);
        self.values.truncate_to(mark.values);
        self.vpool.truncate_to(mark.vpool);
    }

    /// Roll every arena back to `mark`, restoring table state exactly:
    /// entities minted since the mark vanish, including instructions
    /// appended to blocks that predate it.
    pub fn truncate_to_mark(&mut self, mark: FuncMark) {
        let first_dead_inst = Inst::new(mark.insts.0);
        self.blocks.truncate_to(mark.blocks);
        for block in self.blocks.keys().collect::<Vec<_>>() {
            let insts = &mut self.blocks[block].insts;
            insts.retain(|&i| i < first_dead_inst);
        }
        self.insts.truncate_to(mark.insts);
        self.srcspans.truncate(mark.insts.0 as usize);
        let first_dead_value = Value::new(mark.values.0);
        self.debug_vars.retain(|dv| {
            dv.val < first_dead_value
                && dv.pieces.iter().all(|(value, _)| *value < first_dead_value)
        });
        self.values.truncate_to(mark.values);
        self.facts.truncate_to(mark.facts);
        self.ext_funcs.truncate_to(mark.ext_funcs);
        self.vpool.truncate_to(mark.vpool);
        self.layout.truncate(mark.layout_len as usize);
    }
}

/// One module data declaration (`0a68e8c`): named read-only bytes — string
/// literals and, later, other constant pools. `data.addr` takes the
/// address; the backend emits the bytes as a local rodata symbol.
/// Content-interned by [`Module::intern_data`] (names are `str.N` in
/// interning order), printed/parsed canonically, so the bytes are part
/// of the D8 hash input like everything else.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DataDecl {
    pub name: String,
    pub bytes: Vec<u8>,
    /// `de9b737`: when non-empty this decl is a VTABLE — pointer-sized slots
    /// each naming a module function, emitted as relocated fn-pointer
    /// data by both backends (`bytes` is empty for these). Printed as
    /// `data @name = fns (@a, @b)`, so the slots ride the D8 hash by
    /// content like everything else.
    pub funcs: Vec<String>,
    /// wolf-lang#576 (`[mem.static]`, `[abi.link.extern]`): `Some` when this
    /// declaration is MODULE STATE or a link-time symbol rather than a
    /// literal pool. Its `name` is then the linker symbol itself (no
    /// `_W.` prefix): a module item's mangled name, defined in exactly
    /// one object of a build and imported by the rest, or an `extern
    /// "c" let`'s plain name, always imported. Printed as `data @name =
    /// let|var "…" align N [section ".x"]` or `data @name = extern`.
    pub stat: Option<StaticData>,
}

/// Which module-state form a [`DataDecl`] is (wolf-lang#576).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StaticKind {
    /// A module `let`: read-only data (`.rodata`).
    Let,
    /// A module `var`: writable data (`.data`, `.bss` when all zero).
    Var,
    /// `extern "c" let`: a symbol the link defines; no bytes here.
    Extern,
}

impl StaticKind {
    pub fn keyword(self) -> &'static str {
        match self {
            StaticKind::Let => "let",
            StaticKind::Var => "var",
            StaticKind::Extern => "extern",
        }
    }
}

/// Module state's link facts (wolf-lang#576, see [`DataDecl::stat`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StaticData {
    pub kind: StaticKind,
    /// The bytes' alignment (the scalar's size).
    pub align: u32,
    /// `#[section(".name")]`, when written (`[abi.link.section]`).
    pub section: Option<String>,
}

impl DataDecl {
    /// Module state with a definition (a `let` or a `var`): exactly
    /// one object of a build defines it (wolf-lang#576).
    pub fn is_defined_static(&self) -> bool {
        self.stat
            .as_ref()
            .is_some_and(|s| s.kind != StaticKind::Extern)
    }
}

/// A module: the type interner, interned signatures, external decls,
/// and functions in definition order.
#[derive(Clone, Debug)]
pub struct Module {
    pub types: TypeInterner,
    pub sigs: PrimaryMap<SigId, SigData>,
    /// External declarations (`decl @name(...)`), in declaration order.
    /// The canonical printer emits the sorted union of these and every
    /// callee any function imports.
    pub decls: Vec<(String, SigId)>,
    pub funcs: PrimaryMap<FuncId, Function>,
    /// Module-interned error-tag names: tag id = index + 1
    /// (id 0 is the ok discriminant, never a tag). GLOBAL interning is
    /// what makes row widening the identity on tag values — the error model's
    /// "injection re-tagging" costs nothing. Interned in lowering
    /// visit order (deterministic); compiler-internal, so the textual
    /// format carries only the `i64` ids and round-trip does not
    /// preserve the names (like fact spans).
    pub tags: Vec<String>,
    /// Module data declarations (`0a68e8c`): read-only byte blobs referenced
    /// by `data.addr`. Content-interned; printed as `data @name = "…"`
    /// lines and round-tripped, so data participates in the D8 hash.
    pub data: Vec<DataDecl>,
    data_index: HashMap<Vec<u8>, u32>,
    static_index: HashMap<String, u32>,
    fn_table_index: HashMap<Vec<String>, u32>,
    data_indexed_len: usize,
    tag_index: HashMap<String, i64>,
    tags_indexed_len: usize,
    intern_scans: u64,
}

impl Default for Module {
    fn default() -> Self {
        Self::new()
    }
}

impl Module {
    pub fn new() -> Module {
        Module {
            types: TypeInterner::new(),
            sigs: PrimaryMap::new(),
            decls: Vec::new(),
            funcs: PrimaryMap::new(),
            tags: Vec::new(),
            data: Vec::new(),
            data_index: HashMap::new(),
            static_index: HashMap::new(),
            fn_table_index: HashMap::new(),
            data_indexed_len: 0,
            tag_index: HashMap::new(),
            tags_indexed_len: 0,
            intern_scans: 0,
        }
    }

    /// Lookups performed by `intern_data` / `intern_static` / `intern_fn_table` / `tag_id`.
    pub fn intern_scans(&self) -> u64 {
        self.intern_scans
    }

    /// Sync the hash indices with any entries pushed directly to `self.data`.
    fn sync_data_index(&mut self) {
        if self.data.len() < self.data_indexed_len {
            self.data_index.clear();
            self.static_index.clear();
            self.fn_table_index.clear();
            self.data_indexed_len = 0;
        }
        for i in self.data_indexed_len..self.data.len() {
            let d = &self.data[i];
            if d.stat.is_some() {
                self.static_index.entry(d.name.clone()).or_insert(i as u32);
            } else if !d.funcs.is_empty() {
                self.fn_table_index
                    .entry(d.funcs.clone())
                    .or_insert(i as u32);
            } else {
                self.data_index.entry(d.bytes.clone()).or_insert(i as u32);
            }
        }
        self.data_indexed_len = self.data.len();
    }

    /// Sync the hash index with any entries pushed directly to `self.tags`.
    fn sync_tag_index(&mut self) {
        if self.tags.len() < self.tags_indexed_len {
            self.tag_index.clear();
            self.tags_indexed_len = 0;
        }
        for i in self.tags_indexed_len..self.tags.len() {
            self.tag_index
                .entry(self.tags[i].clone())
                .or_insert((i + 1) as i64);
        }
        self.tags_indexed_len = self.tags.len();
    }

    /// Content-intern a data blob; returns its index (the `Aux::Data`
    /// payload). Identical byte strings share one declaration.
    pub fn intern_data(&mut self, bytes: &[u8]) -> u32 {
        self.sync_data_index();
        self.intern_scans += 1;
        if let Some(&idx) = self.data_index.get(bytes) {
            return idx;
        }
        let idx = self.data.len() as u32;
        let name = format!("str.{idx}");
        let owned = bytes.to_vec();
        self.data.push(DataDecl {
            name,
            bytes: owned.clone(),
            funcs: Vec::new(),
            stat: None,
        });
        self.data_index.insert(owned, idx);
        self.data_indexed_len = self.data.len();
        idx
    }

    /// wolf-lang#576: declare module state or a link-time symbol under its
    /// linker `symbol`; one declaration per symbol (two `extern "c"
    /// let` of one name share it). Returns its `Aux::Data` index.
    pub fn intern_static(&mut self, symbol: &str, bytes: Vec<u8>, stat: StaticData) -> u32 {
        self.sync_data_index();
        self.intern_scans += 1;
        if let Some(&idx) = self.static_index.get(symbol) {
            return idx;
        }
        let idx = self.data.len() as u32;
        let sym = symbol.to_string();
        self.data.push(DataDecl {
            name: sym.clone(),
            bytes,
            funcs: Vec::new(),
            stat: Some(stat),
        });
        self.static_index.insert(sym, idx);
        self.data_indexed_len = self.data.len();
        idx
    }

    /// `de9b737`: content-intern a vtable — a named table of fn-pointer
    /// slots. Two demands with the same slot list share ONE table
    /// (D8's discipline applied to data); the name is the FIRST
    /// demand's, so the dump reads `vt.Type.Trait`.
    pub fn intern_fn_table(&mut self, name_hint: &str, funcs: &[String]) -> (u32, bool) {
        self.sync_data_index();
        self.intern_scans += 1;
        if funcs.is_empty() {
            if let Some(i) = self.data.iter().position(|d| d.funcs.is_empty()) {
                return (i as u32, false);
            }
        } else if let Some(&idx) = self.fn_table_index.get(funcs) {
            return (idx, false);
        }
        let idx = self.data.len() as u32;
        let owned = funcs.to_vec();
        self.data.push(DataDecl {
            name: name_hint.to_string(),
            bytes: Vec::new(),
            funcs: owned.clone(),
            stat: None,
        });
        if !owned.is_empty() {
            self.fn_table_index.insert(owned, idx);
        }
        self.data_indexed_len = self.data.len();
        (idx, true)
    }

    /// Intern an error-tag name; ids start at 1 (0 = ok).
    pub fn tag_id(&mut self, name: &str) -> i64 {
        self.sync_tag_index();
        self.intern_scans += 1;
        if let Some(&id) = self.tag_index.get(name) {
            return id;
        }
        let id = (self.tags.len() + 1) as i64;
        let owned = name.to_string();
        self.tags.push(owned.clone());
        self.tag_index.insert(owned, id);
        self.tags_indexed_len = self.tags.len();
        id
    }

    /// Record an external declaration.
    pub fn add_decl(&mut self, name: impl Into<String>, sig: SigId) {
        self.decls.push((name.into(), sig));
    }

    pub fn make_sig(&mut self, params: Vec<Param>, results: Vec<TypeId>) -> SigId {
        self.sigs.push(SigData {
            params,
            results,
            variadic: None,
        })
    }

    pub fn make_variadic_sig(
        &mut self,
        params: Vec<Param>,
        results: Vec<TypeId>,
        fixed: u32,
    ) -> SigId {
        self.sigs.push(SigData {
            params,
            results,
            variadic: Some(fixed),
        })
    }

    pub fn add_func(&mut self, func: Function) -> FuncId {
        self.funcs.push(func)
    }
}
