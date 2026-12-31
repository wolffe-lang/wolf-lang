//! The WIR instruction set v0 — enumerated, closed, one line of
//! semantics per op. This file is the op-semantics reference until the
//! spec absorbs it.
//!
//! Design posture:
//! - X3: checked arithmetic (`*.chk`) traps on overflow in BOTH tiers;
//!   wrapping/saturating behavior is only ever spelled explicitly.
//! - Effect tokens are OPERANDS, not annotations: loads read a `mem`
//!   token, stores/calls consume tokens and produce successors.
//! - There is deliberately NO unwind/invoke-shaped terminator:
//!   unwinding is unrepresentable, not just unused. Error unions lower
//!   through the `eu.*` value ops plus ordinary `br`.
//! - The `sync.transfer` mnemonic is RESERVED: it parses and prints
//!   (so the text format doesn't churn) but the verifier rejects it
//!   until its semantics land (c05 concurrency). The `region.*`,
//!   `rc.*`, `sync.freeze`, and `stack.alloc` families are LIVE with
//!   the memory lowering; the `eu.*` error-union family with the control lowering.
//!
//! # The error-union representation (recorded here, the reference)
//!
//! `!T` is a value-pair type (`eu{OK, SLOTS…}`, [`crate::types::
//! TypeData::Eu`]): an `i64` TAG — `0` is ok, any other value is a
//! module-interned error-tag id ([`crate::ir::Module::tag_id`];
//! interning is GLOBAL per module, so row widening at `?` boundaries
//! is the identity on tag values and the error model's "injection re-tagging" is a
//! no-op value operation) — plus the ok payload and position-unified
//! error-payload slots. The pair is built and split ONLY by `eu.*`
//! value ops; branching on it is an ordinary `br` over `eu.is_err`.
//! There is no unwind edge to pair it with — error propagation IS
//! ordinary control flow, and c06 expands the pair to the two-value
//! register contract of `[abi.err.repr]`.
//!
//! # The unsigned decision (recorded here, the op-set reference)
//!
//! WIR keeps ONE integer type per width (`i8..i64`, bit-typed two's
//! complement) and grows the checked family with unsigned variants —
//! `uadd.chk`/`usub.chk`/`umul.chk`/`udiv.chk`/`urem.chk` — mirroring
//! the signed family exactly, the way `icmp` already carries both
//! signed and unsigned conditions. Signedness is an OP property, not a
//! type property (the LLVM/Cranelift posture): `u8..u64`/`uint` lower
//! onto the same-width scalar with the `u*` ops selected, unsigned
//! compares pick `icmp.u*`, and unsigned widening picks `zext`. The
//! closed op set grows once, deliberately, by exactly these five
//! mnemonics; wrap/sat forms need no unsigned twins (two's-complement
//! wrapping and bitwise ops are sign-agnostic; unsigned saturation is
//! deferred until a source construct demands it).

/// Comparison condition for `icmp.*` (s = signed, u = unsigned order).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum IntCc {
    Eq,
    Ne,
    Slt,
    Sle,
    Sgt,
    Sge,
    Ult,
    Ule,
    Ugt,
    Uge,
}

impl IntCc {
    pub const ALL: [IntCc; 10] = [
        IntCc::Eq,
        IntCc::Ne,
        IntCc::Slt,
        IntCc::Sle,
        IntCc::Sgt,
        IntCc::Sge,
        IntCc::Ult,
        IntCc::Ule,
        IntCc::Ugt,
        IntCc::Uge,
    ];

    pub fn mnemonic(self) -> &'static str {
        match self {
            IntCc::Eq => "eq",
            IntCc::Ne => "ne",
            IntCc::Slt => "slt",
            IntCc::Sle => "sle",
            IntCc::Sgt => "sgt",
            IntCc::Sge => "sge",
            IntCc::Ult => "ult",
            IntCc::Ule => "ule",
            IntCc::Ugt => "ugt",
            IntCc::Uge => "uge",
        }
    }
}

/// Comparison condition for `fcmp.*`. IEEE-754 semantics: `eq`, `lt`,
/// `le`, `gt`, `ge` are ORDERED (NaN compares false); `ne` is the
/// negation of `eq`, so it is UNORDERED (true when either operand is
/// NaN) — `x != x` is the portable NaN test and must hold on every
/// rung (issue #22).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FloatCc {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl FloatCc {
    pub const ALL: [FloatCc; 6] = [
        FloatCc::Eq,
        FloatCc::Ne,
        FloatCc::Lt,
        FloatCc::Le,
        FloatCc::Gt,
        FloatCc::Ge,
    ];

    pub fn mnemonic(self) -> &'static str {
        match self {
            FloatCc::Eq => "eq",
            FloatCc::Ne => "ne",
            FloatCc::Lt => "lt",
            FloatCc::Le => "le",
            FloatCc::Gt => "gt",
            FloatCc::Ge => "ge",
        }
    }
}

/// The identity a `trap` terminator carries: WHICH check fired.
///
/// X3 makes traps deterministic OUTCOMES, so the kind is part of the
/// program's observable behavior — it must survive constant folding
/// (a provably-overflowing `iadd.chk` folds to `trap.overflow`, not an
/// anonymous trap) and lowering (codegen reports the kind at runtime so
/// conformance verdicts `trap(overflow)`/`trap(div-zero)` match the
/// reference interpreter's). The checked-arith ops carry their kinds
/// implicitly (overflow / div-zero per op class); this enum is only for
/// the explicit `trap` terminator. `Assert` is the default and prints
/// as bare `trap` (the pre-s28 textual form); other kinds print as a
/// dotted suffix (`trap.overflow`). `Bounds` is reserved vocabulary for
/// `bounds.br` (c06 containers).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TrapKind {
    /// A user assertion failed (`[conf.trap.assert]`) — also the kind
    /// of sema-licensed unreachable residual edges (never executable).
    Assert,
    /// Checked integer arithmetic overflowed (X3).
    Overflow,
    /// Integer division/remainder by zero.
    DivZero,
    /// A bounds check failed (reserved: `bounds.br`, c06).
    Bounds,
    /// A `handle T` named a pool slot that is no longer the slot it
    /// named — removed, or reused at a later generation
    /// (`[mem.shared.handle.2]`, X5). A DEFINED outcome in every
    /// profile, which is why it is a WIR trap kind and not a checked-
    /// build artifact: the release tier faults here too.
    StaleHandle,
}

impl TrapKind {
    pub const ALL: [TrapKind; 5] = [
        TrapKind::Assert,
        TrapKind::Overflow,
        TrapKind::DivZero,
        TrapKind::Bounds,
        TrapKind::StaleHandle,
    ];

    /// Textual-format suffix (`trap.overflow`); `Assert` prints bare.
    pub fn mnemonic(self) -> &'static str {
        match self {
            TrapKind::Assert => "assert",
            TrapKind::Overflow => "overflow",
            TrapKind::DivZero => "div_zero",
            TrapKind::Bounds => "bounds",
            TrapKind::StaleHandle => "stale_handle",
        }
    }

    /// The conformance vocabulary name (the closed trap kinds) — what
    /// verdicts spell: `trap(div-zero)`.
    pub fn verdict_name(self) -> &'static str {
        match self {
            TrapKind::Assert => "assert",
            TrapKind::Overflow => "overflow",
            TrapKind::DivZero => "div-zero",
            TrapKind::Bounds => "bounds",
            TrapKind::StaleHandle => "stale-handle",
        }
    }
}

/// Which class of runtime-owned storage a `region.foreign` root names
/// (`430f5a4`, wolf-lang#83). The set is CLOSED: a role is a disjointness
/// claim, so adding one asserts a new separation the runtime has to
/// guarantee. Both current members are backed by a guarantee — `wolf_rt` always
/// allocates a container's header and its element buffer as separate
/// objects.
///
/// Two roots with the same role are never disjoint, wherever they came
/// from; two roots with different roles always are. See
/// [`Opcode::RegionForeign`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ForeignRole {
    /// Container headers (`{data, len, cap}` records).
    Header,
    /// Container element buffers.
    Buffer,
}

impl ForeignRole {
    pub const ALL: [ForeignRole; 2] = [ForeignRole::Header, ForeignRole::Buffer];

    /// The textual/immediate encoding (`region.foreign 0`).
    pub fn code(self) -> i64 {
        match self {
            ForeignRole::Header => 0,
            ForeignRole::Buffer => 1,
        }
    }

    /// Decode an immediate; `None` for anything outside the closed set.
    pub fn from_code(n: i64) -> Option<ForeignRole> {
        match n {
            0 => Some(ForeignRole::Header),
            1 => Some(ForeignRole::Buffer),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ForeignRole::Header => "header",
            ForeignRole::Buffer => "buffer",
        }
    }
}

/// Every WIR opcode. One doc line of semantics each — this is the
/// reference.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Opcode {
    // ---- constants -----------------------------------------------------
    /// `%r = iconst.T N` — integer constant of type T; N must fit T.
    Iconst,
    /// `%r = fconst.T 0xBITS` — float constant, canonical form is raw
    /// IEEE-754 bits so dumps are byte-stable.
    Fconst,
    /// `%r = bconst true|false` — boolean constant.
    Bconst,

    // ---- integer arithmetic (X3: checked is the default the language
    // lowers to; wrap/sat are explicit source-level requests) ------------
    /// `%r = iadd.chk %a, %b` — signed add; TRAPS on overflow (both tiers).
    IaddChk,
    /// `%r = isub.chk %a, %b` — signed subtract; traps on overflow.
    IsubChk,
    /// `%r = imul.chk %a, %b` — signed multiply; traps on overflow.
    ImulChk,
    /// `%r = idiv.chk %a, %b` — signed divide; traps on zero and MIN/-1.
    IdivChk,
    /// `%r = irem.chk %a, %b` — signed remainder; traps on zero and MIN/-1.
    IremChk,
    /// `%r = iadd.wrap %a, %b` — two's-complement wrapping add.
    IaddWrap,
    /// `%r = isub.wrap %a, %b` — wrapping subtract.
    IsubWrap,
    /// `%r = imul.wrap %a, %b` — wrapping multiply.
    ImulWrap,
    /// `%lo, %hi = umul.wide %a, %b` — both halves of the exact unsigned
    /// 64 by 64 bit product, i64 each, the low one first; total
    /// (`[type.wrap.wide]`).
    UmulWide,
    /// `%r = iadd.sat %a, %b` — saturating add (clamps to type bounds).
    IaddSat,
    /// `%r = isub.sat %a, %b` — saturating subtract.
    IsubSat,
    /// `%r = imul.sat %a, %b` — saturating multiply.
    ImulSat,
    /// `%r = uadd.chk %a, %b` — unsigned add; TRAPS on carry-out.
    UaddChk,
    /// `%r = usub.chk %a, %b` — unsigned subtract; traps on borrow.
    UsubChk,
    /// `%r = umul.chk %a, %b` — unsigned multiply; traps on overflow.
    UmulChk,
    /// `%r = udiv.chk %a, %b` — unsigned divide; traps on zero only.
    UdivChk,
    /// `%r = urem.chk %a, %b` — unsigned remainder; traps on zero only.
    UremChk,

    // ---- bit operations (total, no variants needed) --------------------
    /// `%r = band %a, %b` — bitwise and.
    Band,
    /// `%r = bor %a, %b` — bitwise or.
    Bor,
    /// `%r = bxor %a, %b` — bitwise xor.
    Bxor,
    /// `%r = shl %a, %b` — shift left; shift amount masked to bit width.
    Shl,
    /// `%r = lshr %a, %b` — logical (zero-fill) shift right; amount masked.
    Lshr,
    /// `%r = ashr %a, %b` — arithmetic (sign-fill) shift right; amount masked.
    Ashr,

    // ---- float arithmetic (IEEE-754, no traps) -------------------------
    /// `%r = fadd %a, %b` — float add.
    Fadd,
    /// `%r = fsub %a, %b` — float subtract.
    Fsub,
    /// `%r = fmul %a, %b` — float multiply.
    Fmul,
    /// `%r = fdiv %a, %b` — float divide (IEEE: /0 is ±inf/NaN, no trap).
    Fdiv,
    /// `%r = frem %a, %b` — float remainder, C `fmod`: truncated
    /// toward zero, the sign of the dividend, `x % 0.0` is NaN, never
    /// a trap (`[type.float.rem]`, wolf-lang#350).
    Frem,
    /// `%r = fneg %a` — float negate.
    Fneg,
    /// `%r = fma %a, %b, %c` — fused multiply-add, a*b+c with one rounding.
    Fma,
    /// Exact widening of one f32 value to f64 (C default promotion).
    Fpromote,

    // ---- compares ------------------------------------------------------
    /// `%r = icmp.CC %a, %b` — integer compare, result `bool`.
    Icmp,
    /// `%r = fcmp.CC %a, %b` — ordered float compare (NaN ⇒ false), `bool`.
    Fcmp,

    // ---- conversions ---------------------------------------------------
    /// `%r = sext.T %a` — sign-extend integer to the wider type T.
    Sext,
    /// `%r = zext.T %a` — zero-extend integer to the wider type T.
    /// Also the bool -> int bridge: a `bool` source widens to any
    /// integer T as 0 or 1 (the only conversion whose source is not an
    /// integer type). Coming BACK is a compare, not a conversion:
    /// `icmp.ne %w, 0`.
    Zext,
    /// `%r = itrunc.T %a` — truncate integer to the narrower type T.
    Itrunc,
    /// `%r = sitofp.T %a` — signed integer to float T (the free
    /// widening direction: `n as f64`; round-to-nearest, no trap).
    Sitofp,
    /// `%r = uitofp.T %a` — unsigned integer to float T (no trap).
    Uitofp,
    /// `%r = ftosi.chk.T %a` — float to signed integer T, truncating
    /// toward zero. TRAPS (`overflow`) if the truncated value
    /// does not fit T, or if the input is NaN — the `255+1`-on-a-`u8`
    /// event, joining the checked-arith trap family, never C's UB nor a
    /// silent saturating clamp.
    FtosiChk,
    /// `%r = ftoui.chk.T %a` — float to UNSIGNED integer T, truncating
    /// toward zero; TRAPS (`overflow`) on out-of-range or NaN, as
    /// `ftosi.chk`.
    FtouiChk,
    /// `%r = f64.bits %a` — the f64's IEEE 754 encoding as an i64, every
    /// bit kept (`[type.float.bits]`). Not a conversion of the value.
    F64Bits,
    /// `%r = f64.from_bits %a` — the f64 whose encoding is the i64, every
    /// bit kept (`[type.float.bits]`).
    F64FromBits,

    // ---- memory --------------------------------------------------------
    /// `%r = ptr.off %p, %i, S` — pointer p + i*S bytes (S a positive imm).
    PtrOff,
    /// `%r = ptr.to_int %p` — the pointer's address as an `i64` (wolf-lang#565,
    /// `[mem.prov.expose]`'s lowering sentence): `*T as int`, `p.addr()`
    /// and `p.expose()`. Pure. A pointer read here has escaped as far as
    /// the mid-end's region analysis is concerned — its address is data.
    PtrToInt,
    /// `%r = ptr.from_int %a` — the pointer at the `i64` address `a`, with
    /// exposed (wildcard) provenance (wolf-lang#565): `int as *T` and
    /// `p.with_exposed(a)`. Pure. On the freestanding target this is how
    /// a kernel names a device register (`[mem.prov.device]`).
    PtrFromInt,
    /// `%r = load.T %p, %m` — load T from p; READS mem token m (not consumed).
    Load,
    /// `%m2 = store.T %v, %p, %m` — store v to p; CONSUMES m, produces m2.
    Store,

    // ---- aggregates (small, by value list) -----------------------------
    /// `%r = agg.make.T %f0, %f1, …` — build an aggregate from its fields.
    AggMake,
    /// `%r = agg.get.K %a` — extract field K (imm) from an aggregate.
    AggGet,

    // ---- module data (`0a68e8c`: the str/data story) -------------------------
    /// `%p = data.addr @sym` — address of a module data declaration
    /// (read-only bytes; string literals live here). Pure: the address
    /// is a link-time constant, so GVN may dedup it freely.
    DataAddr,
    /// `%p = func.addr @f()` — address of a module function or known
    /// symbol as an opaque `ptr` (`8f49989`: the compiled task-entry pointer
    /// `__wolf_rt_scope_spawn`/`__wolf_rt_proc_spawn_outcome` consume).
    /// Pure: a link-time constant, GVN-dedupable like `data.addr`.
    FuncAddr,

    // ---- calls ---------------------------------------------------------
    /// `%res…, %tok… = call @f(%args…)` — call with the mode-carrying sig;
    /// token args are consumed, and a fresh successor token is produced
    /// for each (after the declared results, in param order).
    Call,
    /// `%res = call.ind %f(%args…) : (…) -> …` — call through a fn
    /// VALUE (`18931bc`, #112): operand 0 is the callee `ptr` (what
    /// `func.addr` produced), the rest are the arguments, and the
    /// signature rides in `Aux::Sig`, rendered inline in text. The
    /// sig is by-value and token-free — fn TYPES carry no modes and
    /// no region tokens, so an indirect call neither consumes nor
    /// mints tokens (the verifier enforces it).
    CallInd,
    /// `%p: ptr = va.start`: initialized 24-byte cursor in the current
    /// variadic invocation. The pointer never outlives its frame.
    VaStart,
    /// `%v: T, %m2: mem.rN = va.arg %p, %m`: fetch the next promoted
    /// C value and advance the cursor at %p; consume/mint its token.
    VaArg,
    /// `%m2: mem.rN = va.end %p, %m`: end the cursor lifetime. Native
    /// SysV needs no instruction; LLVM retains the intrinsic pairing.
    VaEnd,

    // ---- terminators (exactly one per block; NO unwind form) ------
    /// `jmp bN(%args…)` — unconditional branch, passing block arguments.
    Jmp,
    /// `br %c, bT(%args…), bF(%args…)` — branch on bool c.
    Br,
    /// `ret %vals…` — return the signature's results.
    Ret,
    /// `trap` — abort the program (checked-arith overflow lowers here).
    Trap,

    // ---- the memory story (explicit result types in text) ---------
    /// `%h: ptr, %m: mem.rN = region.new` — create region rN: the arena
    /// handle and rN's FIRST token. rN is fresh within the function
    /// (one root per region; the verifier holds it).
    RegionNew,
    /// `%p: ptr, %m2: mem.rN = region.alloc %h, %size, %m` — allocate
    /// `%size` bytes (i64) in the region whose token is %m; %p's
    /// provenance is that region; consumes %m, produces the successor.
    RegionAlloc,
    /// `region.free %h, %m` — free the whole region wholesale. CONSUMES
    /// the token and produces NO successor: no live token, no loads —
    /// use-after-free is a verifier structural error (temporal safety
    /// by linearity).
    RegionFree,
    /// `%m2: mem.rN = rc.dup %p, %m` — shared-tier refcount increment,
    /// token-threaded so RC traffic orders against loads/stores.
    RcDup,
    /// `%m2: mem.rN = rc.drop %p, %m` — refcount decrement; may free.
    /// Token-threaded: drops order against loads/stores (Perceus
    /// placement stays in c04/`c055bf8`; this is the faithful op).
    RcDrop,
    /// `%f: mem.rN = sync.freeze %h, %m` — freeze region rN to deeply
    /// immutable. Consumes the mutable token; the FROZEN token it
    /// returns is read-only and never invalidated (loads may use it
    /// forever — what licenses rematerialization in `c055bf8`), and no
    /// consuming op may take it (stores/free through frozen are
    /// unrepresentable).
    SyncFreeze,
    /// `%p: ptr, %m: mem.rN = stack.alloc %size` — one frame slot of
    /// `%size` bytes (an iconst), its own one-slot region rN: stack
    /// provenance, escape-to-stack promotion's landing pad.
    StackAlloc,
    /// `%m: mem.rN = region.foreign ROLE` (`c7b7f02`) — root rN over storage
    /// the RUNTIME allocates and this frame does not own: the `List`
    /// element buffers and their headers, placed by `wolf_rt` in the
    /// ambient region. A token root like `region.new`, but with no
    /// handle and no `region.free` — the frame never owns this memory,
    /// so it can never free it, and the verifier's linearity story is
    /// unchanged.
    ///
    /// # The ROLE immediate (`430f5a4`, wolf-lang#83)
    ///
    /// The immediate is a [`ForeignRole`]: which CLASS of runtime
    /// storage this root names. It exists because a foreign root is
    /// per-FUNCTION while the storage is not, so region identity alone
    /// cannot answer "may these two accesses alias?" — and `430f5a4` produced
    /// a live miscompile out of exactly that gap. Inlining a
    /// container-touching callee gives the caller a SECOND foreign root
    /// over the SAME buffers (the inliner freshens callee-internal
    /// region ids, correctly for `region.new`, wrongly here), and the
    /// LLVM tier's one-scope-per-region rule then told the optimizer
    /// the two could not alias. They always can.
    ///
    /// The rule the role encodes, and the ONLY disjointness a foreign
    /// root licenses:
    ///
    /// - two foreign roots with the SAME role, wherever they came from,
    ///   name the same class of storage and are NEVER disjoint;
    /// - two foreign roots with DIFFERENT roles are disjoint, because
    ///   the runtime always allocates a container's header and its
    ///   element buffer as separate objects (a theorem, not a
    ///   convenience).
    ///
    /// Consumers that claim disjointness from region identity must
    /// therefore key on the role, not the region: the LLVM emitter
    /// gives all same-role foreign regions ONE `!alias.scope`.
    ///
    /// `fa1ede7` correction: this storage does NOT necessarily outlive the
    /// frame. Since containers allocate in the ambient region at their
    /// site, a `List` built inside `region scratch { }` dies at that
    /// block's `region.free`. Nothing here changes — a foreign root has
    /// no lifetime claim to make, only an aliasing one — but the old
    /// "outlives this frame" wording was a claim the code no longer
    /// makes. What keeps a container from being READ past its region is
    /// `wolf_mem`'s escape analysis (E1010), not this token.
    /// Emits NOTHING at either backend: it exists so container element
    /// traffic is ordinary `load`/`store` under the ordinary token
    /// discipline instead of an opaque runtime call.
    ///
    /// Lowering roots exactly TWO per function — one per role — and
    /// puts every container in the same pair. It does NOT root one per
    /// container: two containers may share a buffer (`let b = a` copies
    /// a header pointer), so splitting them would hand the backend a
    /// `!noalias` pair nothing proved. Per-container disjointness is a
    /// checker theorem, not a lowering convenience.
    ///
    /// A foreign token is also NOT EXHAUSTIVE across a call boundary:
    /// a callee can write a caller's foreign storage without receiving
    /// the caller's token, because it mints its own root over the same
    /// runtime storage (`@stencil` does). The mid-end's "a call that
    /// does not consume a region's token cannot touch that region" is a
    /// theorem for `region.new`/`stack.alloc`/token-parameter regions
    /// and a FALSEHOOD for this one, so `memopt` and `licm` special-case
    /// it (`430f5a4`).
    RegionForeign,

    // ---- RESERVED mnemonics (parse/print now; semantics c05) -----------
    /// RESERVED (c05): `%q = sync.transfer %p` — region transfer to a task.
    SyncTransfer,

    // ---- error unions (value ops; branching is plain `br`) --------
    /// `%e: eu{T, …} = eu.make.ok %v?` — wrap a success value (tag 0);
    /// no operand when the ok half is unit.
    EuMakeOk,
    /// `%e: eu{…} = eu.make.err %t, %p…` — wrap a module-interned
    /// error tag (`i64`, nonzero) plus its payload slot values (a
    /// prefix of the type's slots; missing slots are unspecified).
    EuMakeErr,
    /// `%b: bool = eu.is_err %e` — test the error bit (br on it).
    EuIsErr,
    /// `%v: T = eu.ok %e` — extract the success payload (tag 0 side).
    EuOk,
    /// `%t: i64 = eu.err %e` — extract the error tag; with a slot
    /// index (`eu.err %e, K`) extract error-payload slot K instead.
    EuErr,

    // ---- union slots (wolf-lang#870, `[abi.native.enum]`) ------------------------
    /// `%u: union{…} = union.make %v` — the slot holding member `%v`
    /// (its type one of the union's members) at offset 0; the bytes
    /// the member does not cover are unspecified. Pure.
    UnionMake,
    /// `%v: T = union.view %u` — the member `T` read at the slot's
    /// offset 0. The active member is the lowering's responsibility
    /// (the variant tag it tested); viewing another member reads that
    /// member's bytes as written, never a trap. Pure.
    UnionView,
}

impl Opcode {
    /// True for block terminators. Every block ends with exactly one.
    pub fn is_terminator(self) -> bool {
        matches!(self, Opcode::Jmp | Opcode::Br | Opcode::Ret | Opcode::Trap)
    }

    /// True for direct/indirect calls and opaque cursor effects
    /// (`va.arg`, `va.end`). The mid-end's schedule-point/barrier tests key
    /// on "is this a call", not "is this a NAMED call": an indirect
    /// callee is at least as opaque as a named one, so every pass
    /// that treats `call` as a barrier must treat `call.ind` the
    /// same or it will hoist/sink/coalesce across it unsoundly.
    pub fn is_call(self) -> bool {
        matches!(
            self,
            Opcode::Call | Opcode::CallInd | Opcode::VaArg | Opcode::VaEnd
        )
    }

    /// True for mnemonics still reserved (c05): representable in
    /// text, rejected by the verifier until their semantics land.
    pub fn is_reserved(self) -> bool {
        matches!(self, Opcode::SyncTransfer)
    }

    /// Ops whose textual form carries EXPLICIT result types (`%r: ptr =
    /// …`): the memory family mints region tokens, the `eu.*` family
    /// mints/splits pair types (result types are not derivable from
    /// operands alone), and reserved ops have no typing rules yet.
    pub fn explicit_results(self) -> bool {
        self.is_reserved()
            || matches!(
                self,
                Opcode::RegionNew
                    | Opcode::RegionAlloc
                    | Opcode::RegionFree
                    | Opcode::RcDup
                    | Opcode::RcDrop
                    | Opcode::SyncFreeze
                    | Opcode::StackAlloc
                    | Opcode::RegionForeign
                    | Opcode::EuMakeOk
                    | Opcode::EuMakeErr
                    | Opcode::EuIsErr
                    | Opcode::EuOk
                    | Opcode::EuErr
                    | Opcode::UnionMake
                    | Opcode::UnionView
                    | Opcode::VaStart
                    | Opcode::VaArg
                    | Opcode::VaEnd
            )
    }

    /// The fixed part of the mnemonic (type/cc suffixes are printed by
    /// the printer from instruction data).
    pub fn base_mnemonic(self) -> &'static str {
        match self {
            Opcode::Iconst => "iconst",
            Opcode::Fconst => "fconst",
            Opcode::Bconst => "bconst",
            Opcode::IaddChk => "iadd.chk",
            Opcode::IsubChk => "isub.chk",
            Opcode::ImulChk => "imul.chk",
            Opcode::IdivChk => "idiv.chk",
            Opcode::IremChk => "irem.chk",
            Opcode::IaddWrap => "iadd.wrap",
            Opcode::IsubWrap => "isub.wrap",
            Opcode::ImulWrap => "imul.wrap",
            Opcode::UmulWide => "umul.wide",
            Opcode::IaddSat => "iadd.sat",
            Opcode::IsubSat => "isub.sat",
            Opcode::ImulSat => "imul.sat",
            Opcode::UaddChk => "uadd.chk",
            Opcode::UsubChk => "usub.chk",
            Opcode::UmulChk => "umul.chk",
            Opcode::UdivChk => "udiv.chk",
            Opcode::UremChk => "urem.chk",
            Opcode::Band => "band",
            Opcode::Bor => "bor",
            Opcode::Bxor => "bxor",
            Opcode::Shl => "shl",
            Opcode::Lshr => "lshr",
            Opcode::Ashr => "ashr",
            Opcode::Fadd => "fadd",
            Opcode::Fsub => "fsub",
            Opcode::Fmul => "fmul",
            Opcode::Fdiv => "fdiv",
            Opcode::Frem => "frem",
            Opcode::Fneg => "fneg",
            Opcode::Fma => "fma",
            Opcode::Fpromote => "fpromote",
            Opcode::Icmp => "icmp",
            Opcode::Fcmp => "fcmp",
            Opcode::Sext => "sext",
            Opcode::Zext => "zext",
            Opcode::Itrunc => "itrunc",
            Opcode::Sitofp => "sitofp",
            Opcode::Uitofp => "uitofp",
            Opcode::FtosiChk => "ftosi.chk",
            Opcode::FtouiChk => "ftoui.chk",
            Opcode::F64Bits => "f64.bits",
            Opcode::F64FromBits => "f64.from_bits",
            Opcode::PtrOff => "ptr.off",
            Opcode::PtrToInt => "ptr.to_int",
            Opcode::PtrFromInt => "ptr.from_int",
            Opcode::Load => "load",
            Opcode::Store => "store",
            Opcode::AggMake => "agg.make",
            Opcode::AggGet => "agg.get",
            Opcode::DataAddr => "data.addr",
            Opcode::FuncAddr => "func.addr",
            Opcode::Call => "call",
            Opcode::CallInd => "call.ind",
            Opcode::VaStart => "va.start",
            Opcode::VaArg => "va.arg",
            Opcode::VaEnd => "va.end",
            Opcode::Jmp => "jmp",
            Opcode::Br => "br",
            Opcode::Ret => "ret",
            Opcode::Trap => "trap",
            Opcode::RegionNew => "region.new",
            Opcode::RegionAlloc => "region.alloc",
            Opcode::RegionFree => "region.free",
            Opcode::RcDup => "rc.dup",
            Opcode::RcDrop => "rc.drop",
            Opcode::SyncFreeze => "sync.freeze",
            Opcode::StackAlloc => "stack.alloc",
            Opcode::RegionForeign => "region.foreign",
            Opcode::SyncTransfer => "sync.transfer",
            Opcode::EuMakeOk => "eu.make.ok",
            Opcode::EuMakeErr => "eu.make.err",
            Opcode::EuIsErr => "eu.is_err",
            Opcode::EuOk => "eu.ok",
            Opcode::EuErr => "eu.err",
            Opcode::UnionMake => "union.make",
            Opcode::UnionView => "union.view",
        }
    }
}
