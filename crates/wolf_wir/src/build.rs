//! `FuncBuilder` — Braun on-the-fly SSA construction with
//! peephole-at-construction (D1).
//!
//! One forward walk builds verified WIR directly: no CFG-then-SSA
//! staging, no phase that materializes non-SSA IR, no post-construction
//! cleanup pass — if output looks dirty, the peephole rule set is
//! incomplete, not the pipeline (a stated non-target).
//!
//! - **Braun SSA** (ssa-book; Braun et al.): `def_var`/`use_var` over
//!   numbered variables; a use with no local def recurses into
//!   predecessors; an **unsealed** block (loop header mid-construction)
//!   gets a placeholder block parameter resolved at
//!   [`FuncBuilder::seal_block`]. The trivial-φ test runs verbatim on
//!   block-parameter argument lists, and removal cascades to dependent
//!   Braun-created parameters.
//! - **Semi-pruned filtering**: variables the caller marks single-block
//!   ([`FuncBuilder::mark_single_block`], from a cheap AST pre-scan)
//!   live in a per-block slot and bypass the global Braun maps.
//! - **The peephole gauntlet** (Click §5): every [`FuncBuilder::ins`]
//!   speculatively appends at an arena mark, then folds constants
//!   (checked ops fold only in range; a provable overflow folds to
//!   `trap` — X3 runtime semantics exactly, the interpreter oracle's
//!   contract), applies the data-driven identity table
//!   ([`crate::peephole_rules`]), and hash-conses pure ops through a
//!   scope-stacked GVN table. Any hit rolls the arena back to the mark
//!   (LIFO delete): speculation is free — no tombstones, no id
//!   leaks.
//! - **Effect tokens as Braun variables**: the builder tracks one
//!   current `mem` token per region and one `io` token as ordinary
//!   variables, so token merges at joins become block parameters and
//!   loop-carried tokens need zero extra machinery. Store→load
//!   forwarding and redundant-load GVN work through the token chain,
//!   never an alias pass.
//!
//! Construction is deterministic: hash maps are lookup-only, every
//! iterated structure is a `Vec`, and two identical builder runs print
//! byte-identically (tested; the D8 hashing input).

use crate::entity::{EntityRef, SmallList};
use crate::ir::{Aux, Block, BlockCall, ExtFunc, Function, Inst, Value, ValueDef};
use crate::ops::{ForeignRole, IntCc, Opcode, TrapKind};
use crate::peephole_rules::{self, Rewrite};
use crate::types::{RegionId, TypeData, TypeId, TypeInterner};
use std::collections::{HashMap, HashSet};

/// A Braun variable: the builder-side identity of one source-level
/// binding (or one effect-token chain). Minted by
/// [`FuncBuilder::declare_var`]; carries no name — callers keep the
/// mapping.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Var(u32);

/// Peephole hit counters (the Click claim, measured not assumed —
/// dumped under `--zstats` and the `wir-build` bench metric).
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    /// Instructions that survived the gauntlet (terminators included).
    pub insts: u64,
    /// All-constant folds (including checked-op folds to `trap`).
    pub fold: u64,
    /// Identity-table rewrites plus `br const → jmp` folds.
    pub identity: u64,
    /// GVN hash-consing hits.
    pub gvn: u64,
    /// Store→load forwards through the token chain.
    pub forward: u64,
    /// `525c250` (the code-volume health metric): monomorphic instantiation
    /// requests a call site pushed — every `(callee, substitution)`
    /// demand, before the worklist deduplicates them.
    pub instantiations_seen: u64,
    /// `525c250`: distinct instantiations the worklist actually lowered. Until
    /// `2c6980a`'s WIR-level dedup lands, `seen / lowered` measures worklist
    /// idempotence only (N sites, one body); it is NOT yet a D8 dedup
    /// ratio, and `bench/gates.json` says so in its own text.
    pub instantiations_lowered: u64,
    /// `de9b737`: vtable demands — every `as dyn` cast site, before
    /// content-interning collapses same-(trait, impl) demands.
    pub vtables_demanded: u64,
    /// `de9b737`: distinct vtables actually emitted into module data. Two
    /// casts of one (trait, impl) pair emit ONE table (D8's discipline
    /// applied to the table the way `unique` applies it to bodies).
    pub vtables_unique: u64,
    /// Instruction/debug-var entries scanned while rolling back speculative
    /// instructions on peephole/GVN hits.
    pub rollback_scans: u64,
    /// Instruction/block entries scanned during trivial-phi value replacement
    /// and cascades.
    pub replace_scans: u64,
}

impl Stats {
    pub fn add(&mut self, other: Stats) {
        self.insts += other.insts;
        self.fold += other.fold;
        self.identity += other.identity;
        self.gvn += other.gvn;
        self.forward += other.forward;
        self.instantiations_seen += other.instantiations_seen;
        self.instantiations_lowered += other.instantiations_lowered;
        self.vtables_demanded += other.vtables_demanded;
        self.vtables_unique += other.vtables_unique;
        self.rollback_scans += other.rollback_scans;
        self.replace_scans += other.replace_scans;
    }
}

/// What one [`FuncBuilder::ins`] produced.
#[derive(Clone, Debug)]
pub enum InsOut {
    /// The instruction's result values (possibly rewritten to existing
    /// values by the peephole; empty for result-less ops).
    Vals(Vec<Value>),
    /// The instruction provably traps (checked-arith overflow, divide
    /// by a constant zero): the builder emitted `trap` and the block
    /// is filled — the caller's control flow diverged.
    Trapped,
}

impl InsOut {
    /// The single result of a one-result op. Panics on `Trapped` or
    /// arity mismatch — use only where the op cannot fold to a trap.
    pub fn one(self) -> Value {
        match self {
            InsOut::Vals(v) if v.len() == 1 => v[0],
            other => panic!("expected exactly one result, got {other:?}"),
        }
    }

    /// The single result, or `None` when the op folded to a trap.
    pub fn value(self) -> Option<Value> {
        match self {
            InsOut::Vals(v) if v.len() == 1 => Some(v[0]),
            InsOut::Trapped => None,
            other => panic!("expected one result, got {other:?}"),
        }
    }
}

/// What a numbered instruction answered. Two values is the most any pure op
/// has (`umul.wide`); one, the common case, takes no allocation.
#[derive(Clone, Debug)]
enum Answer {
    One(Value),
    Many(Vec<Value>),
}

impl Answer {
    fn of(results: &[Value]) -> Answer {
        match results {
            &[one] => Answer::One(one),
            many => Answer::Many(many.to_vec()),
        }
    }

    fn as_slice(&self) -> &[Value] {
        match self {
            Answer::One(one) => std::slice::from_ref(one),
            Answer::Many(many) => many,
        }
    }
}

/// GVN key: opcode + result type + canonicalized operands + the
/// non-edge aux payload. Only pure ops are ever keyed; a load's token
/// rides as an ordinary operand, which makes redundant loads hash-equal
/// exactly when address AND token agree (Click's insight: effects in
/// use-def means GVN needs no side-table of "may touch memory").
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct GvnKey {
    op: u16,
    ty: u32,
    args: SmallList<u32>,
    aux: (u8, u64),
    /// The call epoch a load through a FOREIGN token was built in (wolf-lang#607,
    /// wolf-lang#598); 0 for every other op. See [`FuncBuilder::call_epoch`].
    epoch: u32,
}

/// Per-block Braun bookkeeping.
#[derive(Clone, Default)]
struct BlockInfo {
    sealed: bool,
    filled: bool,
    /// Placeholder params awaiting `seal_block`: (variable, param value).
    incomplete: Vec<(Var, Value)>,
    /// Predecessor `(block, terminator)` pairs branching here, one entry per
    /// predecessor terminator (a two-armed `br` into the same block
    /// still appears once — its edges are rewritten together).
    preds: Vec<(Block, Inst)>,
}

/// The builder. Owns the function under construction and a cursor;
/// the module (type interner + signatures) is borrowed for the whole
/// build.
pub struct FuncBuilder<'m> {
    pub module: &'m mut crate::ir::Module,
    pub func: Function,
    cur: Block,
    blocks: Vec<BlockInfo>,
    /// Global Braun map: (var, block) → definition.
    defs: HashMap<(u32, u32), Value>,
    var_ty: Vec<TypeId>,
    /// Semi-pruned: vars proven single-block by the caller's pre-scan.
    single_block: Vec<bool>,
    /// The per-block fast slot for single-block vars (cleared on every
    /// cursor move).
    local_slot: HashMap<u32, Value>,
    /// Params minted by Braun resolution — the only ones the trivial-φ
    /// cascade may remove (caller-created merge params keep their
    /// handles valid).
    braun_params: HashSet<Value>,
    /// Instructions/terminators that reference each active Braun param
    /// (in args or branch-edge args), enabling O(uses) value replacement.
    braun_uses: HashMap<Value, Vec<Inst>>,
    /// `(var, block)` entries in `self.defs` currently holding each Braun param.
    braun_defs: HashMap<Value, Vec<(u32, u32)>>,
    /// Unsealed blocks with non-empty `incomplete` placeholder lists.
    unsealed_incomplete: Vec<Block>,
    /// Indices into `self.func.debug_vars` holding each Braun param, synced
    /// lazily up to `debug_vars_indexed`.
    braun_debug_vars: HashMap<Value, Vec<usize>>,
    debug_vars_indexed: usize,
    /// Whether any `Opcode::AggMake` survived into `self.func`.
    has_agg_make: bool,
    /// Every value the trivial-φ test has replaced, old → new (`810973c`,
    /// #66). `replace_value` rewrites the *stored* uses, but a removal's
    /// cascade can remove the very value an outer removal just chose as
    /// its replacement, leaving that outer frame holding a handle to a
    /// parameter that no longer exists. This is the forwarding chain
    /// that turns such a handle back into a live value.
    replaced: HashMap<Value, Value>,
    /// Scoped GVN: value table + the key list per scope.
    gvn: HashMap<GvnKey, Answer>,
    gvn_scopes: Vec<Vec<GvnKey>>,
    /// Effect-token variables, minted on demand.
    mem_tokens: HashMap<u32, Var>,
    io_token: Option<Var>,
    /// The next fresh function-scoped region id (entry-token regions
    /// from the signature are pre-claimed; `region.new`/`stack.alloc`
    /// mint from here — one token root per region, verified).
    next_region: u32,
    /// wolf-lang#607 (wolf-lang#598): the regions this function roots with
    /// `region.foreign` — module state, `extern "c" let` storage, raw
    /// pointers and container storage. Their tokens are NOT exhaustive
    /// (memopt's `430f5a4` rule): a callee writes the same bytes under a root
    /// of its own while consuming none of this function's tokens, so a
    /// call leaves the token current although the memory changed.
    foreign: HashSet<u32>,
    /// wolf-lang#607 (wolf-lang#598): how many calls have been appended so far.
    /// Construction is a forward walk, so a call between two accesses
    /// on any path from one to the other was appended between them
    /// (a loop's back edge reaches a body only through its header,
    /// whose tokens are placeholder params until the body is built and
    /// the header sealed). A foreign-token store or load is reused —
    /// store→load forwarding or load GVN — only within the epoch it
    /// was built in: no call in between, so nothing wrote the bytes.
    call_epoch: u32,
    /// wolf-lang#607: the next call is INERT — it writes no program-visible
    /// memory, so it does not start a new epoch ([`Self::ins_call_inert`]).
    inert_call: bool,
    /// The epoch each foreign-token STORE was built in (the forwarding
    /// half of the rule above; loads carry theirs in their GVN key).
    store_epoch: HashMap<Inst, u32>,
    /// The role of each region in [`Self::foreign`].
    foreign_role: HashMap<u32, ForeignRole>,
    /// wolf-lang#607: entry parameters whose container is FROZEN for the call —
    /// a `List` lent to this function (`[mem.tier0.mode.read]`). No
    /// call can write its header or elements while the loan lasts (the
    /// SB "holy grail", §7/O2: a write through any other alias is UB),
    /// so a load whose address chain roots at one keeps its reuse across
    /// calls. Set by lowering ([`Self::freeze_root`]).
    frozen: HashSet<Value>,
    pub stats: Stats,
}

impl<'m> FuncBuilder<'m> {
    /// Start building `name` with signature `sig`. The entry block is
    /// created from the signature, sealed, and made current; its
    /// parameter values are available via [`FuncBuilder::block_params`]
    /// for the caller to `def_var`.
    pub fn new(
        module: &'m mut crate::ir::Module,
        name: impl Into<String>,
        sig: crate::ir::SigId,
    ) -> FuncBuilder<'m> {
        let mut func = Function::new(name, sig);
        let param_tys: Vec<TypeId> = module.sigs[sig].params.iter().map(|p| p.ty).collect();
        let entry = func.make_block(&param_tys);
        let entry_params = func.block_params(entry);
        let mut b = FuncBuilder {
            module,
            func,
            cur: entry,
            blocks: vec![BlockInfo {
                sealed: true,
                ..BlockInfo::default()
            }],
            defs: HashMap::new(),
            var_ty: Vec::new(),
            single_block: Vec::new(),
            local_slot: HashMap::new(),
            braun_params: HashSet::new(),
            braun_uses: HashMap::new(),
            braun_defs: HashMap::new(),
            unsealed_incomplete: Vec::new(),
            braun_debug_vars: HashMap::new(),
            debug_vars_indexed: 0,
            has_agg_make: false,
            replaced: HashMap::new(),
            gvn: HashMap::new(),
            gvn_scopes: vec![Vec::new()],
            mem_tokens: HashMap::new(),
            io_token: None,
            next_region: 0,
            foreign: HashSet::new(),
            call_epoch: 0,
            inert_call: false,
            store_epoch: HashMap::new(),
            foreign_role: HashMap::new(),
            frozen: HashSet::new(),
            stats: Stats::default(),
        };
        // Signature token params seed their chains; their regions are
        // pre-claimed so minted regions never collide.
        for (i, &ty) in param_tys.iter().enumerate() {
            match b.module.types.get(ty) {
                TypeData::Mem(r) => {
                    let r = *r;
                    b.next_region = b.next_region.max(r.as_u32() + 1);
                    b.def_mem(r, entry_params[i]);
                }
                TypeData::Io => b.def_io(entry_params[i]),
                _ => {}
            }
        }
        b
    }

    /// Finish: every block must be sealed and filled. Returns the
    /// function (the caller verifies it — the round-trip gate).
    ///
    /// The layout leaves in CANONICAL order — the printer's reachable
    /// RPO, unreachable blocks appended in creation order (the layout
    /// bijection holds either way). Creation order was never a
    /// contract: a `region` block pre-creates its exit block on the
    /// X4 cleanup chain, so code lowered AFTER the body (the exit's
    /// `ambient_leave`, the frees) lives in a block created BEFORE
    /// the body's own branches, and any consumer walking layout as
    /// execution order read the exit ahead of the body. The printer
    /// always re-sorted, which hid it; #113's conditional push put a
    /// runtime seam inside a body diamond for the first time and the
    /// mid-end seam litmus caught the raw layout disagreeing with the
    /// canonical one. One order everywhere ends the class.
    pub fn finish(self) -> Function {
        for (i, info) in self.blocks.iter().enumerate() {
            debug_assert!(info.sealed, "block b{i} left unsealed at finish");
            debug_assert!(info.filled, "block b{i} left unfilled at finish");
            debug_assert!(
                info.incomplete.is_empty(),
                "block b{i} has unresolved placeholder params"
            );
        }
        let mut f = self.func;
        // `51f50b5`: drop the pair constructions nothing reads. The d2
        // projection identity (`agg.get(agg.make(v…),k)` → `vk`)
        // leaves the make DEAD whenever every projection folded —
        // which is every store of a fresh struct literal, since
        // `store_flat` decomposes fieldwise. The mid-end's DCE cleans
        // the shape in release; the debug tier runs lowering's output
        // as built, so the sweep lives here, scoped to the ONE opcode
        // the identity orphans: `agg.make` is pure, single-result,
        // and has no trap to lose. Fact subjects count as uses.
        // Iterated: a dropped make can orphan the make that fed it.
        if self.has_agg_make {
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
            for (_, fd) in f.facts.iter() {
                use crate::facts::FactKind as FK;
                match fd.kind {
                    FK::Noalias(a, b) => {
                        uses[a.index()] += 1;
                        uses[b.index()] += 1;
                    }
                    FK::Deref(v, _) | FK::Range(v, _, _) | FK::Region(v, _) | FK::Frozen(v) => {
                        uses[v.index()] += 1;
                    }
                }
            }
            let can_drop = |f: &Function, inst: Inst, uses: &[u32]| -> bool {
                f.insts[inst].op == Opcode::AggMake
                    && f.vpool
                        .iter(f.insts[inst].results)
                        .all(|v| uses[v.index()] == 0)
            };
            let mut dead = vec![false; f.insts.len()];
            let mut work: Vec<Inst> = Vec::new();
            for &b in &f.layout {
                for &inst in &f.blocks[b].insts {
                    if can_drop(&f, inst, &uses) {
                        dead[inst.index()] = true;
                        work.push(inst);
                    }
                }
            }
            if !work.is_empty() {
                while let Some(inst) = work.pop() {
                    for a in f.vpool.iter(f.insts[inst].args) {
                        let c = &mut uses[a.index()];
                        *c = c.saturating_sub(1);
                        if *c == 0
                            && let ValueDef::Result(def_i, _) = f.values[a].def
                            && in_layout[def_i.index()]
                            && !dead[def_i.index()]
                            && can_drop(&f, def_i, &uses)
                        {
                            dead[def_i.index()] = true;
                            work.push(def_i);
                        }
                    }
                }
                for bi in 0..f.layout.len() {
                    let b = f.layout[bi];
                    f.blocks[b].insts.retain(|i| !dead[i.index()]);
                }
            }
        }
        let rpo = crate::print::reachable_rpo(&f);
        let mut in_rpo: std::collections::HashSet<_> = rpo.iter().copied().collect();
        let mut layout = rpo;
        for &b in &f.layout {
            if in_rpo.insert(b) {
                layout.push(b);
            }
        }
        f.layout = layout;
        f
    }

    pub fn types(&mut self) -> &mut TypeInterner {
        &mut self.module.types
    }

    /// Set the source span every subsequently appended instruction
    /// records (`8a5747d` debug aux). Lowering calls this once per source
    /// statement; everything a statement expands into — checks, defer
    /// re-lowers, `?` branches — inherits its span, so stepping never
    /// lands on a line the user didn't write.
    pub fn set_span(&mut self, lo: u32, hi: u32) {
        self.func.span_cursor = Some(crate::ir::SrcSpan { lo, hi });
    }

    // ------------------------------------------------------ blocks ----

    /// Create an empty, unsealed block (parameters appear on demand
    /// through Braun resolution, or explicitly via
    /// [`FuncBuilder::add_block_param`]).
    pub fn create_block(&mut self) -> Block {
        let b = self.func.make_block(&[]);
        debug_assert_eq!(b.index(), self.blocks.len());
        self.blocks.push(BlockInfo::default());
        b
    }

    /// Explicitly add a typed parameter to a not-yet-sealed block (a
    /// merge value the caller owns — never removed by the cascade).
    pub fn add_block_param(&mut self, block: Block, ty: TypeId) -> Value {
        debug_assert!(
            !self.blocks[block.index()].sealed || self.blocks[block.index()].preds.is_empty(),
            "params added after sealing would desync existing edges"
        );
        self.append_param(block, ty)
    }

    /// Move the cursor. The target must not be filled.
    pub fn switch_to_block(&mut self, block: Block) {
        debug_assert!(
            !self.blocks[block.index()].filled,
            "switch to a filled block"
        );
        self.cur = block;
        self.local_slot.clear();
    }

    pub fn current_block(&self) -> Block {
        self.cur
    }

    /// Is the block already terminated? (A fold-to-trap fills a block
    /// mid-walk; callers consult this before emitting more.)
    pub fn is_filled(&self, block: Block) -> bool {
        self.blocks[block.index()].filled
    }

    /// Declare that every predecessor of `block` is now known. Resolves
    /// placeholder parameters. Sealing twice is an ICE.
    pub fn seal_block(&mut self, block: Block) {
        assert!(
            !self.blocks[block.index()].sealed,
            "seal_block called twice"
        );
        self.blocks[block.index()].sealed = true;
        let pending = std::mem::take(&mut self.blocks[block.index()].incomplete);
        if !pending.is_empty() {
            self.unsealed_incomplete.retain(|&b| b != block);
        }
        for (var, param) in pending {
            self.resolve_param(block, var, param);
        }
    }

    pub fn block_params(&self, block: Block) -> Vec<Value> {
        self.func.block_params(block)
    }

    // ---------------------------------------------------- variables ----

    /// Mint a variable of type `ty`.
    pub fn declare_var(&mut self, ty: TypeId) -> Var {
        let v = Var(self.var_ty.len() as u32);
        self.var_ty.push(ty);
        self.single_block.push(false);
        v
    }

    /// Semi-pruned marking: the caller's pre-scan proved every def and
    /// use of `var` lands in one block, so it bypasses the global maps.
    pub fn mark_single_block(&mut self, var: Var) {
        self.single_block[var.0 as usize] = true;
    }

    #[inline]
    fn set_def(&mut self, var: u32, block: u32, val: Value) {
        self.defs.insert((var, block), val);
        if !self.braun_params.is_empty() && self.braun_params.contains(&val) {
            self.braun_defs.entry(val).or_default().push((var, block));
        }
    }

    #[inline]
    fn note_braun_use(&mut self, v: Value, inst: Inst) {
        if !self.braun_params.is_empty() && self.braun_params.contains(&v) {
            let list = self.braun_uses.entry(v).or_default();
            if list.last() != Some(&inst) {
                list.push(inst);
            }
        }
    }

    #[inline]
    fn note_braun_uses_slice(&mut self, vals: &[Value], inst: Inst) {
        if self.braun_params.is_empty() {
            return;
        }
        for &v in vals {
            if self.braun_params.contains(&v) {
                let list = self.braun_uses.entry(v).or_default();
                if list.last() != Some(&inst) {
                    list.push(inst);
                }
            }
        }
    }

    /// Set `var`'s current definition in the current block.
    pub fn def_var(&mut self, var: Var, val: Value) {
        if self.single_block[var.0 as usize] {
            self.local_slot.insert(var.0, val);
            return;
        }
        self.set_def(var.0, self.cur.as_u32(), val);
    }

    /// Read `var`'s current definition (Braun: local hit, else recurse
    /// through predecessors, else placeholder param on the unsealed
    /// frontier).
    pub fn use_var(&mut self, var: Var) -> Value {
        if self.single_block[var.0 as usize] {
            // A miss means the block was split under the variable (see
            // `fill`): its definition is in the global map.
            if let Some(&v) = self.local_slot.get(&var.0) {
                return v;
            }
        }
        self.use_var_in(var, self.cur)
    }

    fn use_var_in(&mut self, var: Var, block: Block) -> Value {
        if let Some(&v) = self.defs.get(&(var.0, block.as_u32())) {
            return v;
        }
        let val = if !self.blocks[block.index()].sealed {
            // Incomplete CFG: install a placeholder parameter; resolve
            // at seal time.
            let param = self.append_param(block, self.var_ty[var.0 as usize]);
            self.braun_params.insert(param);
            if self.blocks[block.index()].incomplete.is_empty() {
                self.unsealed_incomplete.push(block);
            }
            self.blocks[block.index()].incomplete.push((var, param));
            param
        } else {
            let preds: Vec<Block> = self.pred_blocks(block);
            match preds.len() {
                0 => panic!(
                    "use of a variable with no definition on some path \
                     (mem-checked input cannot reach this)"
                ),
                1 => self.use_var_in(var, preds[0]),
                _ => {
                    // Break cycles: define the parameter first, then
                    // resolve it against all predecessors.
                    let param = self.append_param(block, self.var_ty[var.0 as usize]);
                    self.braun_params.insert(param);
                    self.set_def(var.0, block.as_u32(), param);
                    self.resolve_param(block, var, param)
                }
            }
        };
        self.set_def(var.0, block.as_u32(), val);
        val
    }

    /// Complete a (placeholder) parameter: compute the incoming value
    /// in every predecessor, append it to each incoming edge, then run
    /// the trivial-φ test.
    fn resolve_param(&mut self, block: Block, var: Var, param: Value) -> Value {
        let preds = self.blocks[block.index()].preds.clone();
        for (pb, inst) in preds {
            let arg = self.use_var_in(var, pb);
            self.append_edge_arg(inst, block, arg);
        }
        self.try_remove_trivial(block, param)
    }

    /// The trivial-φ test, verbatim on block-parameter args: a param
    /// whose incoming args are all itself or one same value is replaced
    /// by that value; removal cascades to dependent Braun params.
    fn try_remove_trivial(&mut self, block: Block, param: Value) -> Value {
        let Some(index) = self.param_index(block, param) else {
            // Already removed by a cascade: hand back what it became,
            // never the dead handle (`810973c`, #66).
            return self.forwarded(param);
        };
        let mut same: Option<Value> = None;
        for &(_, inst) in &self.blocks[block.index()].preds {
            for &edge in &self.edges_to(inst, block) {
                if index >= edge.args.len() {
                    // A sibling placeholder of the block being sealed:
                    // its edge args are not appended yet. Skip — the
                    // seal loop tests it when its own resolution runs.
                    return param;
                }
                let arg = self.func.vpool.at(edge.args, index);
                if arg == param || Some(arg) == same {
                    continue;
                }
                if same.is_some() {
                    return param; // two distinct incoming values: real merge
                }
                same = Some(arg);
            }
        }
        let Some(rep) = same else {
            // Only self-references: keep the param (unreachable-cycle
            // shapes; mem-checked inputs never build them).
            return param;
        };
        // Remove the param (and its arg slot on every incoming edge),
        // rewrite every use, then re-test ONLY sealed blocks whose incoming
        // edges actually carried `param` (the cascade).
        self.remove_param(block, index);
        let mut affected_blocks = self.replace_value(param, rep);
        self.braun_params.remove(&param);
        affected_blocks.sort_unstable();
        affected_blocks.dedup();
        for b in affected_blocks {
            self.stats.replace_scans += 1;
            if !self.blocks[b.index()].sealed {
                continue;
            }
            let params = self.func.block_params(b);
            for p in params {
                if self.braun_params.contains(&p) {
                    self.try_remove_trivial(b, p);
                }
            }
        }
        // The cascade above can remove `rep` itself — a sibling
        // parameter that only became trivial because THIS one went away
        // (`810973c`, #66). Returning the pre-cascade handle hands the caller
        // a parameter that no longer exists, and `use_var_in` caches it,
        // so the next instruction built takes a phantom operand: the
        // shape that reached the printer as a value it could name and
        // not define. Follow the chain instead.
        self.forwarded(rep)
    }

    /// Chase a value through the trivial-φ replacements applied since it
    /// was chosen. Terminates: each link maps a removed parameter to a
    /// value chosen strictly earlier in the removal order.
    fn forwarded(&self, v: Value) -> Value {
        let mut cur = v;
        let mut guard = 0usize;
        while let Some(&next) = self.replaced.get(&cur) {
            if next == cur {
                break;
            }
            cur = next;
            guard += 1;
            debug_assert!(
                guard <= self.func.values.len(),
                "trivial-phi forwarding chain does not terminate"
            );
            if guard > self.func.values.len() {
                break;
            }
        }
        cur
    }

    /// Append a fresh parameter value to a block.
    fn append_param(&mut self, block: Block, ty: TypeId) -> Value {
        let mut params = self.func.vpool.get(self.func.blocks[block].params);
        let idx = params.len() as u16;
        let v = self.func.values.push(crate::ir::ValueData {
            ty,
            def: ValueDef::Param(block, idx),
        });
        params.push(v);
        self.func.blocks[block].params = self.func.vpool.intern(&params);
        v
    }

    fn param_index(&self, block: Block, param: Value) -> Option<usize> {
        self.func
            .vpool
            .iter(self.func.blocks[block].params)
            .position(|p| p == param)
    }

    /// Drop parameter `index` from `block` and the matching argument
    /// from every incoming edge; later params' def indices shift down.
    fn remove_param(&mut self, block: Block, index: usize) {
        let mut params = self.func.block_params(block);
        params.remove(index);
        for (i, &p) in params.iter().enumerate() {
            let ty = self.func.values[p].ty;
            self.func.values[p] = crate::ir::ValueData {
                ty,
                def: ValueDef::Param(block, i as u16),
            };
        }
        self.func.blocks[block].params = self.func.vpool.intern(&params);
        let preds = self.blocks[block.index()].preds.clone();
        for (_, inst) in preds {
            self.rewrite_edges(inst, |bc, args| {
                if bc.block == block {
                    let mut args = args;
                    args.remove(index);
                    Some(args)
                } else {
                    None
                }
            });
        }
    }

    /// Rewrite every use of `old` to `new` using tracked use-lists:
    /// instruction operands, branch-edge args, Braun maps, token slots,
    /// and debug vars. Returns the target blocks of branch edges whose
    /// argument lists contained `old` (for the trivial-φ cascade).
    fn replace_value(&mut self, old: Value, new: Value) -> Vec<Block> {
        // The forwarding chain (`810973c`, #66): rewriting stored uses is not
        // enough, because a handle can be live on the Rust call stack of
        // a nested removal. Record the edge so [`Self::forwarded`] can
        // repair such a handle.
        self.replaced.insert(old, new);
        let new_is_braun = self.braun_params.contains(&new);
        let mut affected_blocks: Vec<Block> = Vec::new();
        if let Some(insts) = self.braun_uses.remove(&old) {
            self.stats.replace_scans += insts.len() as u64;
            for inst in insts {
                if inst.index() >= self.func.insts.len() {
                    continue;
                }
                let mut touched = false;
                let args = self.func.insts[inst].args;
                for i in 0..args.len() {
                    if self.func.vpool.at(args, i) == old {
                        self.func.vpool.set(args, i, new);
                        touched = true;
                    }
                }
                match self.func.insts[inst].aux {
                    Aux::Jump(bc) => {
                        let mut edge_hit = false;
                        for i in 0..bc.args.len() {
                            if self.func.vpool.at(bc.args, i) == old {
                                self.func.vpool.set(bc.args, i, new);
                                edge_hit = true;
                            }
                        }
                        if edge_hit {
                            affected_blocks.push(bc.block);
                            touched = true;
                        }
                    }
                    Aux::Br(t, e) => {
                        for bc in [t, e] {
                            let mut edge_hit = false;
                            for i in 0..bc.args.len() {
                                if self.func.vpool.at(bc.args, i) == old {
                                    self.func.vpool.set(bc.args, i, new);
                                    edge_hit = true;
                                }
                            }
                            if edge_hit {
                                affected_blocks.push(bc.block);
                                touched = true;
                            }
                        }
                    }
                    _ => {}
                }
                if touched && new_is_braun {
                    let list = self.braun_uses.entry(new).or_default();
                    if list.last() != Some(&inst) {
                        list.push(inst);
                    }
                }
            }
        }
        if let Some(keys) = self.braun_defs.remove(&old) {
            for key in keys {
                if let Some(v) = self.defs.get_mut(&key)
                    && *v == old
                {
                    *v = new;
                    if new_is_braun {
                        self.braun_defs.entry(new).or_default().push(key);
                    }
                }
            }
        }
        for v in self.local_slot.values_mut() {
            if *v == old {
                *v = new;
            }
        }
        for &b in &self.unsealed_incomplete {
            for (_, p) in &mut self.blocks[b.index()].incomplete {
                if *p == old {
                    *p = new;
                }
            }
        }
        debug_assert!(
            !self.gvn.values().any(|v| v.as_slice().contains(&old)),
            "a Braun block param should never be a GVN value"
        );
        while self.debug_vars_indexed < self.func.debug_vars.len() {
            let idx = self.debug_vars_indexed;
            let v = self.func.debug_vars[idx].val;
            if self.braun_params.contains(&v) {
                self.braun_debug_vars.entry(v).or_default().push(idx);
            }
            self.debug_vars_indexed += 1;
        }
        if let Some(idxs) = self.braun_debug_vars.remove(&old) {
            for idx in idxs {
                if let Some(dv) = self.func.debug_vars.get_mut(idx)
                    && dv.val == old
                {
                    dv.val = new;
                    if new_is_braun {
                        self.braun_debug_vars.entry(new).or_default().push(idx);
                    }
                }
            }
        }
        affected_blocks
    }

    /// Apply `f` to each branch edge of `inst`, replacing arg lists
    /// where it returns `Some`.
    fn rewrite_edges(
        &mut self,
        inst: Inst,
        mut f: impl FnMut(BlockCall, Vec<Value>) -> Option<Vec<Value>>,
    ) {
        let aux = self.func.insts[inst].aux;
        let new_aux = match aux {
            Aux::Jump(bc) => {
                let args = self.func.vpool.get(bc.args);
                match f(bc, args) {
                    Some(args) => Aux::Jump(BlockCall {
                        block: bc.block,
                        args: self.func.vpool.intern(&args),
                    }),
                    None => return,
                }
            }
            Aux::Br(t, e) => {
                let targs = self.func.vpool.get(t.args);
                let eargs = self.func.vpool.get(e.args);
                let nt = f(t, targs).map(|args| BlockCall {
                    block: t.block,
                    args: self.func.vpool.intern(&args),
                });
                let ne = f(e, eargs).map(|args| BlockCall {
                    block: e.block,
                    args: self.func.vpool.intern(&args),
                });
                if nt.is_none() && ne.is_none() {
                    return;
                }
                Aux::Br(nt.unwrap_or(t), ne.unwrap_or(e))
            }
            _ => return,
        };
        self.func.insts[inst].aux = new_aux;
    }

    fn append_edge_arg(&mut self, inst: Inst, target: Block, arg: Value) {
        self.rewrite_edges(inst, |bc, args| {
            if bc.block == target {
                let mut args = args;
                args.push(arg);
                Some(args)
            } else {
                None
            }
        });
        self.note_braun_use(arg, inst);
    }

    fn edges_to(&self, inst: Inst, target: Block) -> SmallList<BlockCall> {
        let dummy = BlockCall {
            block: Block::new(0),
            args: crate::entity::EntityList::default(),
        };
        match self.func.insts[inst].aux {
            Aux::Jump(bc) if bc.block == target => SmallList::Inline([bc, dummy, dummy, dummy], 1),
            Aux::Jump(_) => SmallList::Inline([dummy; 4], 0),
            Aux::Br(t, e) => {
                let mut buf = [dummy; 4];
                let mut n = 0usize;
                if t.block == target {
                    buf[n] = t;
                    n += 1;
                }
                if e.block == target {
                    buf[n] = e;
                    n += 1;
                }
                SmallList::Inline(buf, n)
            }
            _ => SmallList::Inline([dummy; 4], 0),
        }
    }

    fn pred_blocks(&self, block: Block) -> Vec<Block> {
        self.blocks[block.index()]
            .preds
            .iter()
            .map(|&(b, _)| b)
            .collect()
    }

    // ------------------------------------------------- effect tokens ----

    fn token_var(&mut self, ty: TypeId) -> Var {
        let v = Var(self.var_ty.len() as u32);
        self.var_ty.push(ty);
        self.single_block.push(false);
        v
    }

    /// Seed / redefine region `r`'s current `mem` token.
    pub fn def_mem(&mut self, region: RegionId, tok: Value) {
        let v = self.mem_var(region);
        self.def_var(v, tok);
    }

    /// Region `r`'s current token (Braun-resolved: merges become block
    /// params, loop-carried tokens work like any variable).
    pub fn use_mem(&mut self, region: RegionId) -> Value {
        let v = self.mem_var(region);
        self.use_var(v)
    }

    fn mem_var(&mut self, region: RegionId) -> Var {
        if let Some(&v) = self.mem_tokens.get(&region.as_u32()) {
            return v;
        }
        let ty = self.module.types.mem(region);
        let v = self.token_var(ty);
        self.mem_tokens.insert(region.as_u32(), v);
        v
    }

    pub fn def_io(&mut self, tok: Value) {
        let v = self.io_var();
        self.def_var(v, tok);
    }

    pub fn use_io(&mut self) -> Value {
        let v = self.io_var();
        self.use_var(v)
    }

    fn io_var(&mut self) -> Var {
        if let Some(v) = self.io_token {
            return v;
        }
        let v = self.token_var(crate::types::IO);
        self.io_token = Some(v);
        v
    }

    // ------------------------------------------------- the gauntlet ----

    /// Append one instruction through the peephole gauntlet:
    /// speculative build at a mark → constant fold → identity table →
    /// GVN → LIFO delete on any hit.
    pub fn ins(&mut self, op: Opcode, args: &[Value], result_tys: &[TypeId], aux: Aux) -> InsOut {
        debug_assert!(
            !self.blocks[self.cur.index()].filled,
            "ins into a filled block"
        );
        debug_assert!(
            !op.is_terminator(),
            "terminators go through ins_jmp/ins_br/ins_ret/ins_trap"
        );
        // Operands must be LIVE definitions: a parameter handle that a
        // trivial-φ cascade retired is a phantom, and building with it
        // produces WIR that names a value nothing defines (`810973c`, #66).
        // The forwarding chain makes that unreachable; this is the
        // assertion that keeps it so.
        debug_assert!(
            args.iter().all(|&a| match self.func.values[a].def {
                ValueDef::Param(db, di) => self.func.block_params(db).get(di as usize) == Some(&a),
                ValueDef::Result(..) => true,
            }),
            "an operand names a block parameter that was removed"
        );
        // 1. Speculative build at the mark (operands already exist —
        //    Braun guarantees inputs).
        let mark = self.func.mark();
        let (inst, results) = self.func.append_inst(self.cur, op, args, result_tys, aux);
        // 2. Fold.
        match self.try_fold(inst) {
            Fold::None => {}
            Fold::Const(c) => {
                self.func.pop_last_inst(self.cur, mark);
                self.stats.rollback_scans += 1;
                self.stats.fold += 1;
                return InsOut::Vals(vec![self.emit_const(result_tys[0], c)]);
            }
            Fold::Pair(first, second) => {
                self.func.pop_last_inst(self.cur, mark);
                self.stats.rollback_scans += 1;
                self.stats.fold += 1;
                let first = self.iconst(result_tys[0], first);
                let second = self.iconst(result_tys[1], second);
                return InsOut::Vals(vec![first, second]);
            }
            Fold::Trap(kind) => {
                self.func.pop_last_inst(self.cur, mark);
                self.stats.rollback_scans += 1;
                self.stats.fold += 1;
                self.ins_trap(kind);
                return InsOut::Trapped;
            }
        }
        // 3. Identity rewrites (the data-driven table).
        if let Some(rw) = self.try_identity(inst) {
            self.func.pop_last_inst(self.cur, mark);
            self.stats.rollback_scans += 1;
            self.stats.identity += 1;
            let out = match rw {
                Rewritten::Value(v) => v,
                Rewritten::ConstInt(n) => self.emit_const(result_tys[0], Const::Int(n)),
                Rewritten::ConstBool(b) => self.emit_const(result_tys[0], Const::Bool(b)),
            };
            return InsOut::Vals(vec![out]);
        }
        // A call may write any foreign storage (wolf-lang#607): what was built
        // before it is no longer reusable after it.
        if op.is_call() && !std::mem::take(&mut self.inert_call) {
            self.call_epoch += 1;
        }
        // 4. GVN via hash-consing at insert.
        if let Some(key) = self.gvn_key(inst) {
            if let Some(hit) = self.gvn.get(&key) {
                let hit = hit.as_slice().to_vec();
                self.func.pop_last_inst(self.cur, mark);
                self.stats.rollback_scans += 1;
                self.stats.gvn += 1;
                return InsOut::Vals(hit);
            }
            self.gvn.insert(key.clone(), Answer::of(&results));
            self.gvn_scopes.last_mut().expect("scope stack").push(key);
        }
        if op == Opcode::AggMake {
            self.has_agg_make = true;
        }
        self.note_braun_uses_slice(args, inst);
        self.stats.insts += 1;
        InsOut::Vals(results)
    }

    /// Push a GVN visibility scope. Callers bracket structured regions
    /// (branch arms, loop bodies): construction order follows the
    /// structured AST, so a scope stack aligned with block sealing
    /// gives dominance-safe visibility without a dominator tree.
    pub fn gvn_push_scope(&mut self) {
        self.gvn_scopes.push(Vec::new());
    }

    /// Pop a GVN scope, dropping every entry it added.
    pub fn gvn_pop_scope(&mut self) {
        let keys = self.gvn_scopes.pop().expect("gvn scope underflow");
        for key in keys {
            self.gvn.remove(&key);
        }
    }

    // -------------------------------------------------- constants ----

    pub fn iconst(&mut self, ty: TypeId, n: i64) -> Value {
        self.ins(Opcode::Iconst, &[], &[ty], Aux::Int(n)).one()
    }

    pub fn fconst(&mut self, ty: TypeId, bits: u64) -> Value {
        self.ins(Opcode::Fconst, &[], &[ty], Aux::FloatBits(bits))
            .one()
    }

    pub fn bconst(&mut self, b: bool) -> Value {
        self.ins(Opcode::Bconst, &[], &[crate::types::BOOL], Aux::Bool(b))
            .one()
    }

    fn emit_const(&mut self, ty: TypeId, c: Const) -> Value {
        match c {
            Const::Int(n) => self.iconst(ty, n),
            Const::Bool(b) => self.bconst(b),
        }
    }

    /// The constant behind a value, when its def is a const op.
    pub fn as_const(&self, v: Value) -> Option<Const> {
        let ValueDef::Result(inst, 0) = self.func.values[v].def else {
            return None;
        };
        match (self.func.insts[inst].op, self.func.insts[inst].aux) {
            (Opcode::Iconst, Aux::Int(n)) => Some(Const::Int(n)),
            (Opcode::Bconst, Aux::Bool(b)) => Some(Const::Bool(b)),
            _ => None,
        }
    }

    pub fn as_bool_const(&self, v: Value) -> Option<bool> {
        match self.as_const(v) {
            Some(Const::Bool(b)) => Some(b),
            _ => None,
        }
    }

    pub fn as_int_const(&self, v: Value) -> Option<i64> {
        match self.as_const(v) {
            Some(Const::Int(n)) => Some(n),
            _ => None,
        }
    }

    // ------------------------------------------------- memory ops ----

    /// `load.T addr` through region `r`'s current token, with
    /// store→load forwarding: a load whose token was defined by a store
    /// to the same address value forwards the stored value (through the
    /// token chain, never an alias pass).
    ///
    /// A store through a FOREIGN token forwards only if no call was
    /// built since it (wolf-lang#607, wolf-lang#598): the callee may have
    /// written the bytes without consuming the token.
    pub fn ins_load(&mut self, ty: TypeId, addr: Value, region: RegionId) -> Value {
        let tok = self.use_mem(region);
        if let ValueDef::Result(inst, 0) = self.func.values[tok].def
            && self.func.insts[inst].op == Opcode::Store
            && (!self.foreign.contains(&region.as_u32())
                || self.store_epoch.get(&inst) == Some(&self.call_epoch))
        {
            let sargs = self.func.insts[inst].args;
            let sval = self.func.vpool.at(sargs, 0);
            if self.func.vpool.at(sargs, 1) == addr && self.func.values[sval].ty == ty {
                self.stats.forward += 1;
                return sval;
            }
        }
        self.ins(Opcode::Load, &[addr, tok], &[ty], Aux::None).one()
    }

    /// [`Builder::ins_load`] for an address whose guaranteed alignment
    /// is `align`, below the scalar's natural one (wolf-lang#573: a field of a
    /// `#[repr(c, packed)]` raw pointee, `[abi.layout.packed]`). The
    /// alignment rides the load as its immediate (`load.T %p, %m, 1`),
    /// and the backends emit an access that does not assume more. No
    /// forwarding: such loads are rare and stay literal.
    pub fn ins_load_under(
        &mut self,
        ty: TypeId,
        addr: Value,
        region: RegionId,
        align: u64,
    ) -> Value {
        let tok = self.use_mem(region);
        self.ins(Opcode::Load, &[addr, tok], &[ty], Aux::Int(align as i64))
            .one()
    }

    /// [`Builder::ins_store`]'s twin of [`Builder::ins_load_under`].
    pub fn ins_store_under(&mut self, val: Value, addr: Value, region: RegionId, align: u64) {
        let tok = self.use_mem(region);
        let tok_ty = self.func.values[tok].ty;
        let out = self
            .ins(
                Opcode::Store,
                &[val, addr, tok],
                &[tok_ty],
                Aux::Int(align as i64),
            )
            .one();
        self.note_store_epoch(region, out);
        self.def_mem(region, out);
    }

    /// `store.T val, addr` through region `r`'s token chain (consumes
    /// the current token, defines the successor).
    pub fn ins_store(&mut self, val: Value, addr: Value, region: RegionId) {
        let tok = self.use_mem(region);
        let tok_ty = self.func.values[tok].ty;
        let out = self
            .ins(Opcode::Store, &[val, addr, tok], &[tok_ty], Aux::None)
            .one();
        self.note_store_epoch(region, out);
        self.def_mem(region, out);
    }

    /// wolf-lang#607: remember the call epoch a foreign-token store was built in
    /// (`out` is its successor token).
    fn note_store_epoch(&mut self, region: RegionId, out: Value) {
        if self.foreign.contains(&region.as_u32())
            && let ValueDef::Result(inst, 0) = self.func.values[out].def
        {
            self.store_epoch.insert(inst, self.call_epoch);
        }
    }

    /// `ptr.off base, index, scale`.
    /// `data.addr @sym` (`0a68e8c`): the address of module data entry `idx`
    /// (from [`crate::ir::Module::intern_data`]). Pure; GVN dedups it.
    pub fn ins_data_addr(&mut self, idx: u32) -> Value {
        self.ins(Opcode::DataAddr, &[], &[crate::types::PTR], Aux::Data(idx))
            .one()
    }

    /// `func.addr @f()` (`8f49989`): the address of a module function or
    /// known symbol as an opaque `ptr` — the compiled task-entry
    /// pointer. Pure; GVN dedups it.
    pub fn ins_func_addr(&mut self, callee: crate::ir::ExtFunc) -> Value {
        self.ins(
            Opcode::FuncAddr,
            &[],
            &[crate::types::PTR],
            Aux::Callee(callee),
        )
        .one()
    }

    pub fn ins_ptr_off(&mut self, base: Value, index: Value, scale: u64) -> Value {
        self.ins(
            Opcode::PtrOff,
            &[base, index],
            &[crate::types::PTR],
            Aux::Scale(scale),
        )
        .one()
    }

    // ------------------------------------------- the memory family ----

    /// Mint a fresh function-scoped region id.
    pub fn fresh_region(&mut self) -> RegionId {
        let r = RegionId::new(self.next_region);
        self.next_region += 1;
        r
    }

    /// `%h, %m = region.new` — create a fresh region; its token chain
    /// is seeded, its handle returned.
    pub fn ins_region_new(&mut self) -> (RegionId, Value) {
        let r = self.fresh_region();
        let tok_ty = self.module.types.mem(r);
        let out = self.ins(
            Opcode::RegionNew,
            &[],
            &[crate::types::PTR, tok_ty],
            Aux::None,
        );
        let InsOut::Vals(vals) = out else {
            unreachable!("region.new never folds");
        };
        self.def_mem(r, vals[1]);
        (r, vals[0])
    }

    /// `%p, %m2 = region.alloc h, size, m` — allocate `size` bytes in
    /// `region`; threads the region's token chain; returns the pointer.
    pub fn ins_region_alloc(&mut self, region: RegionId, handle: Value, size: Value) -> Value {
        let tok = self.use_mem(region);
        let tok_ty = self.func.values[tok].ty;
        let out = self.ins(
            Opcode::RegionAlloc,
            &[handle, size, tok],
            &[crate::types::PTR, tok_ty],
            Aux::None,
        );
        let InsOut::Vals(vals) = out else {
            unreachable!("region.alloc never folds");
        };
        self.def_mem(region, vals[1]);
        vals[0]
    }

    /// `region.free h, m` — wholesale free: consumes the region's
    /// current token and produces NO successor (no live token, no
    /// loads — the verifier's structural use-after-free rejection).
    pub fn ins_region_free(&mut self, region: RegionId, handle: Value) {
        let tok = self.use_mem(region);
        let out = self.ins(Opcode::RegionFree, &[handle, tok], &[], Aux::None);
        let InsOut::Vals(_) = out else {
            unreachable!("region.free never folds");
        };
    }

    /// `%m2 = rc.dup p, m` / `%m2 = rc.drop p, m` — token-threaded RC
    /// traffic (drops order against loads/stores).
    pub fn ins_rc(&mut self, dup: bool, ptr: Value, region: RegionId) {
        let tok = self.use_mem(region);
        let tok_ty = self.func.values[tok].ty;
        let op = if dup { Opcode::RcDup } else { Opcode::RcDrop };
        let out = self.ins(op, &[ptr, tok], &[tok_ty], Aux::None);
        let InsOut::Vals(vals) = out else {
            unreachable!("rc ops never fold");
        };
        self.def_mem(region, vals[0]);
    }

    /// `%f = sync.freeze h, m` — consume the region's mutable token and
    /// install the frozen (never-invalidated, never-consumable) token
    /// as its current one: subsequent loads read frozen data forever.
    pub fn ins_sync_freeze(&mut self, region: RegionId, handle: Value) -> Value {
        let tok = self.use_mem(region);
        let tok_ty = self.func.values[tok].ty;
        let out = self.ins(Opcode::SyncFreeze, &[handle, tok], &[tok_ty], Aux::None);
        let InsOut::Vals(vals) = out else {
            unreachable!("sync.freeze never folds");
        };
        self.def_mem(region, vals[0]);
        vals[0]
    }

    /// `%p, %m = stack.alloc size` — one frame slot with its own
    /// one-slot region (stack provenance; the promotion landing
    /// pad). Returns the slot's region and pointer.
    pub fn ins_stack_alloc(&mut self, size_bytes: u64) -> (RegionId, Value) {
        let size = self.iconst(crate::types::I64, size_bytes as i64);
        let r = self.fresh_region();
        let tok_ty = self.module.types.mem(r);
        let out = self.ins(
            Opcode::StackAlloc,
            &[size],
            &[crate::types::PTR, tok_ty],
            Aux::None,
        );
        let InsOut::Vals(vals) = out else {
            unreachable!("stack.alloc never folds");
        };
        self.def_mem(r, vals[1]);
        (r, vals[0])
    }

    /// `%m: mem.rN = region.foreign ROLE` (`c7b7f02`) — root a region over
    /// runtime-owned storage of the given [`ForeignRole`]. The root is
    /// PREPENDED to the entry block, so it dominates every access
    /// wherever the first container touch happens to sit, and the
    /// token is seeded there for Braun to merge like any other.
    ///
    /// Callers hold one per role per function ([`crate::lower`]'s
    /// `foreign_regions`): the op emits nothing at either backend, and
    /// the role — not the region id — is what any downstream
    /// disjointness claim may key on (`430f5a4`).
    pub fn ins_region_foreign(&mut self, role: ForeignRole) -> RegionId {
        let r = self.fresh_region();
        let tok_ty = self.module.types.mem(r);
        let entry = self.func.entry().expect("a builder always has an entry");
        let (_, vals) = self.func.append_inst(
            entry,
            Opcode::RegionForeign,
            &[],
            &[tok_ty],
            Aux::Int(role.code()),
        );
        // `append_inst` pushed at the end — a filled entry block ends
        // in its terminator, so move the root to the front.
        let insts = &mut self.func.blocks[entry].insts;
        let placed = insts.pop().expect("just appended");
        insts.insert(0, placed);
        let var = self.mem_var(r);
        self.set_def(var.0, entry.as_u32(), vals[0]);
        self.foreign.insert(r.as_u32());
        self.foreign_role.insert(r.as_u32(), role);
        r
    }

    /// wolf-lang#607: `param` (an entry-block parameter) holds a container that
    /// is frozen for the whole call — see [`Self::frozen`].
    pub fn freeze_root(&mut self, param: Value) {
        self.frozen.insert(param);
    }

    /// wolf-lang#607: does `addr` lie inside a frozen container? Its chain is
    /// memopt's `a3f537f` discipline (`chain_root`): `ptr.off` hops and the
    /// header→data load (a load through a foreign HEADER token), ending
    /// at a frozen entry parameter. An element load is never a hop — a
    /// container of views could launder a pointer to storage outside
    /// the frozen graph.
    fn frozen_addr(&self, mut addr: Value) -> bool {
        if self.frozen.is_empty() {
            return false;
        }
        for _ in 0..64 {
            if self.frozen.contains(&addr) {
                return true;
            }
            let ValueDef::Result(inst, 0) = self.func.values[addr].def else {
                return false;
            };
            let args = self.func.insts[inst].args;
            match self.func.insts[inst].op {
                Opcode::PtrOff => addr = self.func.vpool.at(args, 0),
                Opcode::Load => {
                    let tok = self.func.vpool.at(args, 1);
                    let TypeData::Mem(r) = self.module.types.get(self.func.values[tok].ty) else {
                        return false;
                    };
                    if self.foreign_role.get(&r.as_u32()) != Some(&ForeignRole::Header) {
                        return false;
                    }
                    addr = self.func.vpool.at(args, 0);
                }
                _ => return false,
            }
        }
        false
    }

    // ------------------------------------------- error unions ----

    /// `%e = eu.make.ok %v?` — wrap the ok payload (or nothing, for a
    /// unit ok half) into `eu_ty`.
    pub fn ins_eu_make_ok(&mut self, eu_ty: TypeId, v: Option<Value>) -> Value {
        let args: Vec<Value> = v.into_iter().collect();
        self.ins(Opcode::EuMakeOk, &args, &[eu_ty], Aux::None).one()
    }

    /// `%e = eu.make.err %tag, %payloads…` — wrap an error tag (and a
    /// prefix of the union's payload slots) into `eu_ty`.
    pub fn ins_eu_make_err(&mut self, eu_ty: TypeId, tag: Value, payloads: &[Value]) -> Value {
        let mut args = vec![tag];
        args.extend_from_slice(payloads);
        self.ins(Opcode::EuMakeErr, &args, &[eu_ty], Aux::None)
            .one()
    }

    /// `%b = eu.is_err %e`.
    pub fn ins_eu_is_err(&mut self, e: Value) -> Value {
        self.ins(Opcode::EuIsErr, &[e], &[crate::types::BOOL], Aux::None)
            .one()
    }

    /// `%v = eu.ok %e` — the union's ok payload (the union must have a
    /// non-unit ok half).
    pub fn ins_eu_ok(&mut self, e: Value) -> Value {
        let TypeData::Eu { ok: Some(t), .. } = *self.module.types.get(self.func.value_ty(e)) else {
            panic!("eu.ok on a non-eu or unit-ok value");
        };
        self.ins(Opcode::EuOk, &[e], &[t], Aux::None).one()
    }

    /// `%t = eu.err %e` — the union's error tag.
    pub fn ins_eu_err_tag(&mut self, e: Value) -> Value {
        self.ins(Opcode::EuErr, &[e], &[crate::types::I64], Aux::None)
            .one()
    }

    /// `%p = eu.err %e, K` — error-payload slot K.
    pub fn ins_eu_err_slot(&mut self, e: Value, k: usize) -> Value {
        let TypeData::Eu { ref slots, .. } = *self.module.types.get(self.func.value_ty(e)) else {
            panic!("eu.err on a non-eu value");
        };
        let slot = slots[k];
        self.ins(Opcode::EuErr, &[e], &[slot], Aux::Int(k as i64))
            .one()
    }

    // ------------------------------------------------------- calls ----

    /// `call @callee(args…)` with the mode-carrying signature: token
    /// parameters are filled from the current token chains (consumed),
    /// and each minted successor token re-defines its chain. `args`
    /// supplies the non-token arguments in order. Returns the declared
    /// results.
    pub fn ins_call(&mut self, callee: ExtFunc, args: &[Value]) -> Vec<Value> {
        self.ins_call_regions(callee, args, &HashMap::new())
    }

    /// wolf-lang#607: [`Self::ins_call`] for a callee that writes NO memory a
    /// program can name — it reads only its arguments (and the bytes an
    /// argument pointer addresses), writes only state private to the
    /// runtime, and calls no program code. Such a call does not clobber
    /// foreign storage, so forwarding and load reuse ride across it.
    /// Lowering vouches for the callee; the print shims are the set.
    pub fn ins_call_inert(&mut self, callee: ExtFunc, args: &[Value]) -> Vec<Value> {
        self.inert_call = true;
        let out = self.ins_call(callee, args);
        self.inert_call = false;
        out
    }

    /// `ins_call` with region-polymorphic binding: a callee sig's
    /// `mem.rF` token params name FORMAL regions; `formal_regions` maps
    /// each formal (by index) to the caller's ACTUAL region — the
    /// spill-slot or arena the argument pointer lives in. Unbound
    /// formals fall back to the identity (same-numbered caller region:
    /// the original fixture behavior).
    pub fn ins_call_regions(
        &mut self,
        callee: ExtFunc,
        args: &[Value],
        formal_regions: &HashMap<u32, RegionId>,
    ) -> Vec<Value> {
        let sig = self.func.ext_funcs[callee].sig;
        let params = self.module.sigs[sig].params.clone();
        let declared: Vec<TypeId> = self.module.sigs[sig].results.clone();
        let mut full_args = Vec::with_capacity(params.len());
        // Token params in order: Some(actual region) for mem, None for io.
        let mut tokens: Vec<Option<RegionId>> = Vec::new();
        let mut next = 0usize;
        for p in &params {
            match self.module.types.get(p.ty).clone() {
                TypeData::Mem(f) => {
                    let actual = formal_regions.get(&f.as_u32()).copied().unwrap_or(f);
                    let tok = self.use_mem(actual);
                    full_args.push(tok);
                    tokens.push(Some(actual));
                }
                TypeData::Io => {
                    let tok = self.use_io();
                    full_args.push(tok);
                    tokens.push(None);
                }
                _ => {
                    full_args.push(args[next]);
                    next += 1;
                }
            }
        }
        debug_assert_eq!(next, args.len(), "call argument count mismatch");
        let n_declared = declared.len();
        let mut rtys = declared;
        for &region in &tokens {
            match region {
                Some(r) => {
                    let t = self.module.types.mem(r);
                    rtys.push(t);
                }
                None => rtys.push(crate::types::IO),
            }
        }
        let out = self.ins(Opcode::Call, &full_args, &rtys, Aux::Callee(callee));
        let InsOut::Vals(vals) = out else {
            unreachable!("calls never fold");
        };
        for (i, region) in tokens.iter().enumerate() {
            let succ = vals[n_declared + i];
            match region {
                Some(r) => self.def_mem(*r, succ),
                None => self.def_io(succ),
            }
        }
        vals[..n_declared].to_vec()
    }

    /// `call.ind %callee(%args…) : sig` (`18931bc`, #112): a call through a
    /// fn VALUE. The sig is by-value and token-free (the verifier
    /// enforces it — fn types carry no modes and no region tokens), so
    /// unlike [`Self::ins_call_regions`] there is no token threading:
    /// no token args consumed, no successors minted. Returns the
    /// declared result, if the sig declares one.
    pub fn ins_call_ind(
        &mut self,
        callee: Value,
        sig: crate::ir::SigId,
        args: &[Value],
    ) -> Option<Value> {
        let rtys = self.module.sigs[sig].results.clone();
        debug_assert!(rtys.len() <= 1, "call.ind sigs carry at most one result");
        let mut full_args = Vec::with_capacity(1 + args.len());
        full_args.push(callee);
        full_args.extend_from_slice(args);
        let out = self.ins(Opcode::CallInd, &full_args, &rtys, Aux::Sig(sig));
        let InsOut::Vals(vals) = out else {
            unreachable!("calls never fold");
        };
        vals.first().copied()
    }

    // ------------------------------------------------- terminators ----

    /// `jmp target(args…)`. Fills the current block.
    pub fn ins_jmp(&mut self, target: Block, args: &[Value]) {
        let edge = self.func.block_call(target, args);
        let (inst, _) = self
            .func
            .append_inst(self.cur, Opcode::Jmp, &[], &[], Aux::Jump(edge));
        self.note_braun_uses_slice(args, inst);
        self.stats.insts += 1;
        self.fill(inst, &[target]);
    }

    /// `br cond, then(args), else(args)` — with the `br const → jmp`
    /// peephole: a constant condition emits the taken edge only. (The
    /// not-taken block then has no predecessor; callers that pre-check
    /// [`FuncBuilder::as_bool_const`] avoid creating it at all.)
    pub fn ins_br(
        &mut self,
        cond: Value,
        then_block: Block,
        then_args: &[Value],
        else_block: Block,
        else_args: &[Value],
    ) {
        if let Some(b) = self.as_bool_const(cond) {
            self.stats.identity += 1;
            if b {
                self.ins_jmp(then_block, then_args);
            } else {
                self.ins_jmp(else_block, else_args);
            }
            return;
        }
        let t = self.func.block_call(then_block, then_args);
        let e = self.func.block_call(else_block, else_args);
        let (inst, _) = self
            .func
            .append_inst(self.cur, Opcode::Br, &[cond], &[], Aux::Br(t, e));
        self.note_braun_use(cond, inst);
        self.note_braun_uses_slice(then_args, inst);
        self.note_braun_uses_slice(else_args, inst);
        self.stats.insts += 1;
        if then_block == else_block {
            self.fill(inst, &[then_block]);
        } else {
            self.fill(inst, &[then_block, else_block]);
        }
    }

    /// `ret vals…`. Fills the current block.
    pub fn ins_ret(&mut self, vals: &[Value]) {
        let (inst, _) = self
            .func
            .append_inst(self.cur, Opcode::Ret, vals, &[], Aux::None);
        self.note_braun_uses_slice(vals, inst);
        self.stats.insts += 1;
        self.fill(inst, &[]);
    }

    /// `trap` with its kind (which check fired — the identity
    /// conformance verdicts report). Fills the current block.
    pub fn ins_trap(&mut self, kind: TrapKind) {
        let (inst, _) = self
            .func
            .append_inst(self.cur, Opcode::Trap, &[], &[], Aux::Trap(kind));
        self.stats.insts += 1;
        self.fill(inst, &[]);
    }

    fn fill(&mut self, terminator: Inst, succs: &[Block]) {
        self.blocks[self.cur.index()].filled = true;
        let cur_block = self.cur;
        let cur = cur_block.as_u32();
        let drained: Vec<(u32, Value)> = self.local_slot.drain().collect();
        for (var, val) in drained {
            self.set_def(var, cur, val);
        }
        for &s in succs {
            debug_assert!(
                !self.blocks[s.index()].sealed,
                "new predecessor for an already-sealed block"
            );
            self.blocks[s.index()].preds.push((cur_block, terminator));
        }
    }

    // ----------------------------------------------------- folding ----

    fn try_fold(&self, inst: Inst) -> Fold {
        let data = &self.func.insts[inst];
        let args = data.args;
        let results = data.results;
        let arg = |i: usize| self.func.vpool.at(args, i);
        let res0 = || self.func.vpool.at(results, 0);
        let cst = |v: Value| self.as_const(v);
        let ints = || -> Option<(i64, i64)> {
            match (cst(arg(0))?, cst(arg(1))?) {
                (Const::Int(a), Const::Int(b)) => Some((a, b)),
                _ => None,
            }
        };
        let bits_of = |v: Value| self.module.types.int_bits(self.func.values[v].ty);
        let bounds_of = |v: Value| self.module.types.int_bounds(self.func.values[v].ty);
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
                    Fold::Const(Const::Int(r as i64))
                }
            }
            Opcode::IdivChk | Opcode::IremChk => {
                if let Some(Const::Int(0)) = cst(arg(1)) {
                    return Fold::Trap(TrapKind::DivZero);
                }
                let Some((a, b)) = ints() else {
                    return Fold::None;
                };
                let (lo, _) = bounds_of(res0()).expect("int op");
                if (a as i128) == lo && b == -1 {
                    return Fold::Trap(TrapKind::Overflow);
                }
                let r = if data.op == Opcode::IdivChk {
                    a / b
                } else {
                    a % b
                };
                Fold::Const(Const::Int(r))
            }
            Opcode::UaddChk
            | Opcode::UsubChk
            | Opcode::UmulChk
            | Opcode::UdivChk
            | Opcode::UremChk => {
                if matches!(data.op, Opcode::UdivChk | Opcode::UremChk)
                    && matches!(cst(arg(1)), Some(Const::Int(0)))
                {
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
                    Fold::Const(Const::Int(wrap_to(r as i128, bits)))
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
                Fold::Const(Const::Int(wrap_to(r, bits)))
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
                Fold::Const(Const::Int(r.clamp(lo, hi) as i64))
            }
            Opcode::Band | Opcode::Bor | Opcode::Bxor => {
                let Some((a, b)) = ints() else {
                    return Fold::None;
                };
                let r = match data.op {
                    Opcode::Band => a & b,
                    Opcode::Bor => a | b,
                    _ => a ^ b,
                };
                Fold::Const(Const::Int(r))
            }
            Opcode::Shl | Opcode::Lshr | Opcode::Ashr => {
                let Some((a, b)) = ints() else {
                    return Fold::None;
                };
                let bits = bits_of(res0()).expect("int op");
                let sh = (b as u32) & (bits - 1);
                let r = match data.op {
                    Opcode::Shl => wrap_to((a as i128) << sh, bits),
                    Opcode::Ashr => a >> sh,
                    _ => {
                        let mask = if bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        // The payload is stored sign-extended at
                        // the width (a shift by 0 of a value with
                        // its top bit set leaves it set).
                        wrap_to(i128::from(((a as u64) & mask) >> sh), bits)
                    }
                };
                Fold::Const(Const::Int(r))
            }
            Opcode::Icmp => {
                let Some((a, b)) = ints() else {
                    return Fold::None;
                };
                let Aux::IntCc(cc) = data.aux else {
                    return Fold::None;
                };
                let (ua, ub) = (a as u64, b as u64);
                let r = match cc {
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
                };
                Fold::Const(Const::Bool(r))
            }
            Opcode::Sext | Opcode::Zext | Opcode::Itrunc => {
                let a0 = arg(0);
                let Some(Const::Int(a)) = cst(a0) else {
                    return Fold::None;
                };
                let from_bits = bits_of(a0).expect("int conv");
                let to_bits = bits_of(res0()).expect("int conv");
                let r = match data.op {
                    Opcode::Sext => a,
                    Opcode::Zext => {
                        let mask = if from_bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << from_bits) - 1
                        };
                        ((a as u64) & mask) as i64
                    }
                    _ => wrap_to(a as i128, to_bits),
                };
                Fold::Const(Const::Int(r))
            }
            _ => Fold::None,
        }
    }

    // ---------------------------------------------- identity table ----

    fn try_identity(&self, inst: Inst) -> Option<Rewritten> {
        let data = &self.func.insts[inst];
        let args = data.args;
        if matches!(data.op, Opcode::EuIsErr | Opcode::EuOk | Opcode::EuErr) {
            if let ValueDef::Result(mi, 0) = self.func.values[self.func.vpool.at(args, 0)].def {
                let mop = self.func.insts[mi].op;
                let margs = self.func.insts[mi].args;
                match (data.op, mop) {
                    (Opcode::EuIsErr, Opcode::EuMakeOk) => {
                        return Some(Rewritten::ConstBool(false));
                    }
                    (Opcode::EuIsErr, Opcode::EuMakeErr) => {
                        return Some(Rewritten::ConstBool(true));
                    }
                    (Opcode::EuOk, Opcode::EuMakeOk) if !margs.is_empty() => {
                        return Some(Rewritten::Value(self.func.vpool.at(margs, 0)));
                    }
                    (Opcode::EuErr, Opcode::EuMakeErr) => {
                        let idx = match data.aux {
                            Aux::None => 0,
                            Aux::Int(k) => k as usize + 1,
                            _ => return None,
                        };
                        if let Some(v) = self.func.vpool.get_at(margs, idx) {
                            return Some(Rewritten::Value(v));
                        }
                    }
                    _ => {}
                }
            }
            return None;
        }
        // `agg.get(agg.make(v0, v1, …), k)` IS `vk` — a pure pair
        // built and immediately projected carries no information the
        // ingredient did not. The mid-end cleans this shape too, but
        // the LOWERING needs it: `str_eq_inline` asks `as_int_const`
        // of a slice's length at build time, and without this arm the
        // constant hides one projection deep (`agg.make ptr, 5` →
        // `agg.get _, 1`).
        if data.op == Opcode::AggGet
            && let ValueDef::Result(mi, 0) = self.func.values[self.func.vpool.at(args, 0)].def
            && self.func.insts[mi].op == Opcode::AggMake
            && let Aux::Int(k) = data.aux
        {
            let margs = self.func.insts[mi].args;
            let out_ty = self.func.values[self.func.vpool.at(data.results, 0)].ty;
            if let Some(v) = self.func.vpool.get_at(margs, k as usize)
                && self.func.values[v].ty == out_ty
            {
                return Some(Rewritten::Value(v));
            }
        }
        if args.len() != 2 {
            return None;
        }
        let a0 = self.func.vpool.at(args, 0);
        let a1 = self.func.vpool.at(args, 1);
        // `isub.wrap(iadd.{chk,wrap}(x, y), x)` IS `y` (and with the
        // operands the other way round, `x`). Exact for `.chk` — the
        // add's result being live means it did not trap, so it holds
        // the mathematical sum — and exact mod 2^bits for `.wrap`,
        // which is all `.wrap` promises. The shape is a slice length:
        // `s[i..i + K]` lowers `iadd.chk(i, K)` for the end and
        // `isub.wrap(end, i)` for the width, and folding the width to
        // `K` is what lets a downstream `==` see a CONSTANT operand
        // length (d2_substr_search's hot loop, #98's sibling).
        if data.op == Opcode::IsubWrap
            && let ValueDef::Result(ai, 0) = self.func.values[a0].def
            && matches!(self.func.insts[ai].op, Opcode::IaddWrap | Opcode::IaddChk)
        {
            let aargs = self.func.insts[ai].args;
            if aargs.len() == 2 && self.func.values[a0].ty == self.func.values[a1].ty {
                let aa0 = self.func.vpool.at(aargs, 0);
                let aa1 = self.func.vpool.at(aargs, 1);
                if aa0 == a1 {
                    return Some(Rewritten::Value(aa1));
                }
                if aa1 == a1 {
                    return Some(Rewritten::Value(aa0));
                }
            }
        }
        if data.op == Opcode::Icmp && a0 == a1 {
            let Aux::IntCc(cc) = data.aux else {
                return None;
            };
            return Some(Rewritten::ConstBool(peephole_rules::icmp_same(cc)));
        }
        let lhs_c = self.as_int_const(a0);
        let rhs_c = self.as_int_const(a1);
        let rw = peephole_rules::match_rules(data.op, a0 == a1, lhs_c, rhs_c)?;
        Some(match rw {
            Rewrite::Lhs => Rewritten::Value(a0),
            Rewrite::Rhs => Rewritten::Value(a1),
            Rewrite::ConstInt(n) => Rewritten::ConstInt(n),
            Rewrite::ConstBool(b) => Rewritten::ConstBool(b),
        })
    }

    // -------------------------------------------------------- GVN ----

    fn gvn_key(&self, inst: Inst) -> Option<GvnKey> {
        let data = &self.func.insts[inst];
        // One result each, but for the product with two halves.
        if data.results.len() != 1 && data.op != Opcode::UmulWide {
            return None;
        }
        // Pure ops only. Loads join: their token operand is in the key,
        // which is exactly redundant-load elimination (same address,
        // same token). Stores, calls, and terminators never enter.
        let pure = matches!(
            data.op,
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
                | Opcode::UmulWide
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
                | Opcode::Sitofp
                | Opcode::Uitofp
                | Opcode::FtosiChk
                | Opcode::FtouiChk
                | Opcode::F64Bits
                | Opcode::F64FromBits
                | Opcode::PtrOff
                | Opcode::PtrToInt
                | Opcode::PtrFromInt
                | Opcode::Load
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
        );
        if !pure {
            return None;
        }
        let aux = match data.aux {
            Aux::None => (0u8, 0u64),
            Aux::Int(n) => (1, n as u64),
            Aux::FloatBits(b) => (2, b),
            Aux::Bool(b) => (3, b as u64),
            Aux::IntCc(cc) => (4, cc as u64),
            Aux::FloatCc(cc) => (5, cc as u64),
            Aux::Scale(s) => (6, s),
            Aux::Data(idx) => (7, idx as u64),
            Aux::Callee(_) | Aux::Sig(_) | Aux::Jump(_) | Aux::Br(..) | Aux::Trap(_) => {
                return None;
            }
        };
        let commutative = matches!(
            data.op,
            Opcode::IaddChk
                | Opcode::ImulChk
                | Opcode::IaddWrap
                | Opcode::ImulWrap
                | Opcode::UmulWide
                | Opcode::IaddSat
                | Opcode::ImulSat
                | Opcode::UaddChk
                | Opcode::UmulChk
                | Opcode::Band
                | Opcode::Bor
                | Opcode::Bxor
                | Opcode::Fadd
                | Opcode::Fmul
        ) || matches!(
            (data.op, data.aux),
            (Opcode::Icmp, Aux::IntCc(IntCc::Eq)) | (Opcode::Icmp, Aux::IntCc(IntCc::Ne))
        );
        let n_args = data.args.len();
        let args = if n_args <= 4 {
            let mut buf = [0u32; 4];
            for (slot, v) in buf.iter_mut().zip(self.func.vpool.iter(data.args)) {
                *slot = v.as_u32();
            }
            if commutative {
                buf[..n_args].sort_unstable();
            }
            SmallList::Inline(buf, n_args)
        } else {
            let mut v: Vec<u32> = self
                .func
                .vpool
                .iter(data.args)
                .map(|x| x.as_u32())
                .collect();
            if commutative {
                v.sort_unstable();
            }
            SmallList::Heap(v)
        };
        // wolf-lang#607 (wolf-lang#598): a load through a foreign token is the
        // same load only within one call epoch — see `call_epoch`.
        let epoch = match data.op {
            Opcode::Load => {
                let addr = self.func.vpool.at(data.args, 0);
                let tok = self.func.vpool.at(data.args, 1);
                match self.module.types.get(self.func.values[tok].ty) {
                    TypeData::Mem(r)
                        if self.foreign.contains(&r.as_u32()) && !self.frozen_addr(addr) =>
                    {
                        self.call_epoch
                    }
                    _ => 0,
                }
            }
            _ => 0,
        };
        let res0 = self.func.vpool.at(data.results, 0);
        Some(GvnKey {
            op: data.op as u16,
            ty: self.func.values[res0].ty.as_u32(),
            args,
            aux,
            epoch,
        })
    }
}

/// A folded constant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Const {
    Int(i64),
    Bool(bool),
}

enum Fold {
    None,
    Const(Const),
    /// The two results of a two-result op.
    Pair(i64, i64),
    Trap(TrapKind),
}

enum Rewritten {
    Value(Value),
    ConstInt(i64),
    ConstBool(bool),
}

/// Two's-complement wrap of `v` into a `bits`-wide signed integer.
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
