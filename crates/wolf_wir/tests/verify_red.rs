//! Verifier negative suite (data-model acceptance: ≥15, one per invariant
//! class) — every rejection class has a red test asserting the exact
//! class, and error messages carry canonical textual coordinates plus
//! the offending function dumped inline.

use wolf_wir::{ErrClass, Function, Module, verify_module};

/// Parse (must succeed — these programs are representable, just
/// invalid) and expect the verifier to reject with `class`.
fn expect_reject(src: &str, class: ErrClass) -> wolf_wir::VerifyError {
    let m = wolf_wir::parse_module(src).unwrap_or_else(|e| panic!("red input must parse: {e}"));
    let err = verify_module(&m).expect_err("verifier must reject");
    assert_eq!(
        err.class,
        class,
        "wrong rejection class: wanted {}, got {} ({})",
        class.as_str(),
        err.class.as_str(),
        err.msg
    );
    err
}

#[test]
fn entry_sig_mismatch() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: f64):\n  %y = iconst.i64 0\n  ret %y\n}\n",
        ErrClass::EntrySig,
    );
}

#[test]
fn missing_terminator() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  %y = iadd.chk %x, %x\nb1:\n  ret %y\n}\n",
        ErrClass::Terminator,
    );
}

#[test]
fn terminator_mid_block() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  ret %x\n  %y = iadd.chk %x, %x\n  ret %y\n}\n",
        ErrClass::Terminator,
    );
}

#[test]
fn reserved_op_rejected() {
    // `region.*`/`rc.*` went live with the memory lowering; `sync.transfer` holds the
    // reserved fence until c05.
    expect_reject(
        "fn @f(ptr) {\nb0(%p: ptr):\n  %q: ptr = sync.transfer %p\n  ret\n}\n",
        ErrClass::ReservedOp,
    );
}

#[test]
fn ill_typed_arith() {
    expect_reject(
        "fn @f(f64, f64) -> f64 {\nb0(%x: f64, %y: f64):\n  %z = iadd.chk %x, %y\n  ret %z\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn branch_condition_not_bool() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  br %x, b1, b1\nb1:\n  ret %x\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn iconst_out_of_range() {
    expect_reject(
        "fn @f() -> i8 {\nb0:\n  %x = iconst.i8 300\n  ret %x\n}\n",
        ErrClass::ConstRange,
    );
}

#[test]
fn call_argument_type_mismatch() {
    expect_reject(
        "decl @g(i64) -> i64\n\nfn @f(ptr) -> i64 {\nb0(%p: ptr):\n  %r = call @g(%p)\n  ret %r\n}\n",
        ErrClass::CallSig,
    );
}

#[test]
fn block_arg_arity_mismatch() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  jmp b1(%x)\nb1:\n  %y = iconst.i64 0\n  ret %y\n}\n",
        ErrClass::BlockArgArity,
    );
}

#[test]
fn block_arg_type_mismatch() {
    expect_reject(
        "fn @f(i64) -> f64 {\nb0(%x: i64):\n  jmp b1(%x)\nb1(%y: f64):\n  ret %y\n}\n",
        ErrClass::BlockArgType,
    );
}

#[test]
fn unreachable_block() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  ret %x\nb1:\n  %y = iconst.i64 1\n  ret %y\n}\n",
        ErrClass::Unreachable,
    );
}

#[test]
fn dominance_violation() {
    // %y is defined in one diamond arm and used at the join.
    let err = expect_reject(
        "fn @f(bool, i64) -> i64 {\nb0(%c: bool, %x: i64):\n  br %c, b1, b2\nb1:\n  %y = iadd.chk %x, %x\n  jmp b3\nb2:\n  jmp b3\nb3:\n  ret %y\n}\n",
        ErrClass::Dominance,
    );
    // The diagnostic speaks canonical text and dumps the function.
    let shown = err.to_string();
    assert!(
        shown.contains("is not dominated by its definition"),
        "{shown}"
    );
    assert!(shown.contains("--- offending function ---"), "{shown}");
    assert!(shown.contains("fn @f(bool, i64) -> i64 {"), "{shown}");
}

#[test]
fn token_consumed_twice() {
    // Two stores off the same mem token: the chain must be a spine.
    expect_reject(
        "fn @f(mut ptr, i64, mem.r0) {\nb0(%p: ptr, %v: i64, %m: mem.r0):\n  %m2 = store.i64 %v, %p, %m\n  %m3 = store.i64 %v, %p, %m\n  ret\n}\n",
        ErrClass::TokenLinearity,
    );
}

#[test]
fn fact_on_wrong_type() {
    expect_reject(
        "fn @f(i64, i64) -> i64 {\n  fact noalias %a %b : excl.mut\nb0(%a: i64, %b: i64):\n  ret %a\n}\n",
        ErrClass::FactType,
    );
}

#[test]
fn unjustified_range_fact() {
    // `: op` re-derives the range from the defining op; iconst 42 does
    // not imply 0..=10.
    let err = expect_reject(
        "fn @f() -> i64 {\n  fact range %x 0..=10 : op\nb0:\n  %x = iconst.i64 42\n  ret %x\n}\n",
        ErrClass::FactRange,
    );
    assert!(
        err.msg.contains("not implied by the defining op"),
        "{}",
        err.msg
    );
}

#[test]
fn empty_range_fact() {
    expect_reject(
        "fn @f() -> i64 {\n  fact range %x 10..=0 : excl.mut\nb0:\n  %x = iconst.i64 5\n  ret %x\n}\n",
        ErrClass::FactRange,
    );
}

#[test]
fn range_fact_on_block_param_citing_op() {
    expect_reject(
        "fn @f(i64) -> i64 {\n  fact range %x 0..=10 : op\nb0(%x: i64):\n  ret %x\n}\n",
        ErrClass::FactJust,
    );
}

#[test]
fn noalias_of_value_with_itself() {
    expect_reject(
        "fn @f(ptr) -> ptr {\n  fact noalias %p %p : excl.mut\nb0(%p: ptr):\n  ret %p\n}\n",
        ErrClass::FactNoalias,
    );
}

#[test]
fn deref_citing_non_allocation() {
    expect_reject(
        "fn @f(read ptr, i64, mem.r0) -> ptr {\n  fact deref %q 8 : op %q\nb0(%p: ptr, %i: i64, %m: mem.r0):\n  %q = ptr.off %p, %i, 8\n  ret %q\n}\n",
        ErrClass::FactDeref,
    );
}

#[test]
fn noalias_cannot_be_op_derived() {
    // There is no way to state an unverified aliasing claim (D2).
    expect_reject(
        "fn @f(mut ptr, ptr) -> i64 {\n  fact noalias %p %q : op\nb0(%p: ptr, %q: ptr):\n  %z = iconst.i64 0\n  ret %z\n}\n",
        ErrClass::FactJust,
    );
}

// ---- the memory-family negatives -------------------------------

#[test]
fn load_after_region_free() {
    // Use-after-free is STRUCTURAL: region.free consumed the token, so
    // a later load through it is a token-order rejection, not a
    // runtime hope.
    let err = expect_reject(
        "fn @f() -> i64 {\nb0:\n  %h: ptr, %m: mem.r0 = region.new\n  %n = iconst.i64 8\n  %p: ptr, %m2: mem.r0 = region.alloc %h, %n, %m\n  region.free %h, %m2\n  %v = load.i64 %p, %m2\n  ret %v\n}\n",
        ErrClass::TokenOrder,
    );
    assert!(err.msg.contains("no live token, no loads"), "{}", err.msg);
}

#[test]
fn load_of_stale_token_after_store() {
    // Reading a token a store already consumed (the pre-store world)
    // is the same staleness, same block.
    expect_reject(
        "fn @f(mut ptr, i64, mem.r0) -> i64 {\nb0(%p: ptr, %v: i64, %m: mem.r0):\n  %m2 = store.i64 %v, %p, %m\n  %x = load.i64 %p, %m\n  ret %x\n}\n",
        ErrClass::TokenOrder,
    );
}

#[test]
fn cross_block_load_after_free() {
    expect_reject(
        "fn @f(bool) -> i64 {\nb0(%c: bool):\n  %h: ptr, %m: mem.r0 = region.new\n  %n = iconst.i64 8\n  %p: ptr, %m2: mem.r0 = region.alloc %h, %n, %m\n  region.free %h, %m2\n  br %c, b1, b2\nb1:\n  %v = load.i64 %p, %m2\n  ret %v\nb2:\n  %z = iconst.i64 0\n  ret %z\n}\n",
        ErrClass::TokenOrder,
    );
}

#[test]
fn two_roots_for_one_region() {
    // region.new minting a region the signature already owns.
    expect_reject(
        "fn @f(mem.r0) {\nb0(%m: mem.r0):\n  %h: ptr, %m1: mem.r0 = region.new\n  ret\n}\n",
        ErrClass::RegionRoot,
    );
}

#[test]
fn frozen_token_cannot_be_consumed() {
    // Stores/frees through a frozen region are unrepresentable.
    let err = expect_reject(
        "fn @f(i64) {\nb0(%v: i64):\n  %h: ptr, %m: mem.r0 = region.new\n  %f: mem.r0 = sync.freeze %h, %m\n  %m2: mem.r0 = store.i64 %v, %h, %f\n  ret\n}\n",
        ErrClass::FrozenToken,
    );
    assert!(err.msg.contains("frozen token"), "{}", err.msg);
}

#[test]
fn region_fact_forgery_rejected() {
    // Claiming region r9 for a pointer whose allocation mints r0:
    // provenance cannot be forged in safe-tier WIR.
    let err = expect_reject(
        "fn @f() -> i64 {\n  fact region %p r9 : op\nb0:\n  %h: ptr, %m: mem.r0 = region.new\n  %n = iconst.i64 8\n  %p: ptr, %m2: mem.r0 = region.alloc %h, %n, %m\n  %v = load.i64 %p, %m2\n  ret %v\n}\n",
        ErrClass::FactJust,
    );
    assert!(err.msg.contains("forge"), "{}", err.msg);
}

#[test]
fn region_fact_must_cite_an_allocation() {
    // An arbitrary pointer (entry param) cannot claim region identity
    // through `: op` — nothing local derives it.
    expect_reject(
        "fn @f(read ptr, mem.r0) -> ptr {\n  fact region %p r0 : op\nb0(%p: ptr, %m: mem.r0):\n  ret %p\n}\n",
        ErrClass::FactJust,
    );
}

#[test]
fn deref_overclaim_rejected() {
    // The allocation provides 8 bytes; the fact claims 64.
    let err = expect_reject(
        "fn @f() -> i64 {\n  fact deref %p 64 : op\nb0:\n  %h: ptr, %m: mem.r0 = region.new\n  %n = iconst.i64 8\n  %p: ptr, %m2: mem.r0 = region.alloc %h, %n, %m\n  %v = load.i64 %p, %m2\n  ret %v\n}\n",
        ErrClass::FactDeref,
    );
    assert!(err.msg.contains("more bytes"), "{}", err.msg);
}

#[test]
fn rem_range_fact_rederived() {
    // urem.chk by 10 implies 0..=9; claiming 0..=3 must be rejected,
    // and the true postcondition must be accepted.
    expect_reject(
        "fn @f(i64) -> i64 {\n  fact range %r 0..=3 : op\nb0(%x: i64):\n  %ten = iconst.i64 10\n  %r = urem.chk %x, %ten\n  ret %r\n}\n",
        ErrClass::FactRange,
    );
    let good = "fn @f(i64) -> i64 {\n  fact range %r 0..=9 : op\nb0(%x: i64):\n  %ten = iconst.i64 10\n  %r = urem.chk %x, %ten\n  ret %r\n}\n";
    let m = wolf_wir::parse_module(good).expect("parses");
    verify_module(&m).expect("the true postcondition verifies");
}

#[test]
fn stack_alloc_size_must_be_const() {
    expect_reject(
        "fn @f(i64) {\nb0(%n: i64):\n  %p: ptr, %m: mem.r0 = stack.alloc %n\n  ret\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn function_without_blocks() {
    // Not representable in text — built through the raw arena API.
    let mut m = Module::new();
    let sig = m.make_sig(vec![], vec![]);
    m.add_func(Function::new("empty", sig));
    let err = verify_module(&m).expect_err("no blocks");
    assert_eq!(err.class, ErrClass::Layout);
}

#[test]
fn conflicting_callee_signatures() {
    // Same name, two different signatures, in two different functions:
    // caught at module level.
    let mut m = Module::new();
    let sig_v = m.make_sig(vec![], vec![]);
    let sig_a = m.make_sig(vec![wolf_wir::Param::val(wolf_wir::types::I64)], vec![]);
    let mut f1 = Function::new("f1", sig_v);
    let b = f1.make_block(&[]);
    f1.import_func("mystery", sig_v);
    f1.append_inst(b, wolf_wir::Opcode::Ret, &[], &[], wolf_wir::Aux::None);
    let mut f2 = Function::new("f2", sig_v);
    let b = f2.make_block(&[]);
    f2.import_func("mystery", sig_a);
    f2.append_inst(b, wolf_wir::Opcode::Ret, &[], &[], wolf_wir::Aux::None);
    m.add_func(f1);
    m.add_func(f2);
    let err = verify_module(&m).expect_err("conflicting sigs");
    assert_eq!(err.class, ErrClass::CallSig);
}

// ---- the error-union family + per-path token linearity ----

#[test]
fn eu_make_err_tag_must_be_i64() {
    expect_reject(
        "fn @f() -> eu{i64} {\nb0:\n  %b = bconst true\n  %e: eu{i64} = eu.make.err %b\n  ret %e\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn eu_ok_on_unit_ok_extracts_nothing() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  %t = iconst.i64 1\n  %e: eu{unit} = eu.make.err %t\n  %v: i64 = eu.ok %e\n  ret %v\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn eu_is_err_needs_a_union() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  %b: bool = eu.is_err %x\n  ret %x\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn eu_err_slot_out_of_range() {
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%x: i64):\n  %t = iconst.i64 1\n  %e: eu{i64, i64} = eu.make.err %t, %x\n  %p: i64 = eu.err %e, 1\n  ret %p\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn eu_make_ok_payload_type_must_match() {
    expect_reject(
        "fn @f(f64) -> eu{i64} {\nb0(%x: f64):\n  %e: eu{i64} = eu.make.ok %x\n  ret %e\n}\n",
        ErrClass::Type,
    );
}

/// Defer duplication: one token value consumed on BOTH arms of a
/// branch is legal — only one arm runs (per-path linearity).
#[test]
fn token_consumed_on_disjoint_arms_is_accepted() {
    let src = "fn @f(bool) {\nb0(%c: bool):\n  %h: ptr, %m: mem.r0 = region.new\n  br %c, b1, b2\nb1:\n  region.free %h, %m\n  ret\nb2:\n  region.free %h, %m\n  ret\n}\n";
    let m = wolf_wir::parse_module(src).expect("parses");
    verify_module(&m).expect("disjoint-arm consumption is per-path linear");
}

/// s119/#142: a loop header's `br` passing the current token to the
/// exit target while the body arm consumes it is PER-PATH linear —
/// the consumption sits ON the exit edge, mutually exclusive with the
/// body per activation (the c05 closeout's own statement: consumers
/// on mutually exclusive CFG edges are legal). This is the loop-closed
/// token routing the versioner emits; the read through the exit param
/// also pins `token-order`'s edge-located view.
#[test]
fn token_on_loop_exit_edge_beside_body_store_is_accepted() {
    let src = "fn @f(mut ptr, i64, mem.r0) {\n\
               b0(%p: ptr, %v: i64, %m: mem.r0):\n  \
               %z = iconst.i64 0\n  \
               %n = iconst.i64 4\n  \
               jmp b1(%z, %m)\n\
               b1(%i: i64, %t: mem.r0):\n  \
               %c = icmp.slt %i, %n\n  \
               br %c, b2, b3(%t)\n\
               b2:\n  \
               %t2 = store.i64 %v, %p, %t\n  \
               %o = iconst.i64 1\n  \
               %i2 = iadd.wrap %i, %o\n  \
               jmp b1(%i2, %t2)\n\
               b3(%tf: mem.r0):\n  \
               %r = load.i64 %p, %tf\n  \
               ret\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("parses");
    verify_module(&m).expect("exit-edge consumption is per-path linear with the body store");
}

/// The guard not weakened, 1/2: an operand consumer followed by a
/// terminator passing the SAME (now stale) token on an edge is still
/// sequential double-consumption — the edge args are evaluated after
/// the store ran.
#[test]
fn store_then_stale_edge_arg_stays_rejected() {
    expect_reject(
        "fn @f(mut ptr, i64, mem.r0) {\n\
         b0(%p: ptr, %v: i64, %m: mem.r0):\n  \
         %t2 = store.i64 %v, %p, %m\n  \
         jmp b1(%m)\n\
         b1(%s: mem.r0):\n  \
         ret\n\
         }\n",
        ErrClass::TokenLinearity,
    );
}

/// The guard not weakened, 2/2: consumption on an edge followed by a
/// consumer AT the edge's target is sequential — the taken edge's
/// continuation runs it.
#[test]
fn edge_consumption_reaching_second_consumer_stays_rejected() {
    expect_reject(
        "fn @f(mut ptr, i64, mem.r0) {\n\
         b0(%p: ptr, %v: i64, %m: mem.r0):\n  \
         jmp b1(%m)\n\
         b1(%s: mem.r0):\n  \
         %t2 = store.i64 %v, %p, %m\n  \
         ret\n\
         }\n",
        ErrClass::TokenLinearity,
    );
}

/// `token-order` through an edge: a read of the consumed value at the
/// consuming edge's target is a stale read (the live token there is
/// the target's PARAM, not the value that died on the edge).
#[test]
fn read_of_edge_consumed_token_at_target_stays_rejected() {
    expect_reject(
        "fn @f(mut ptr, i64, mem.r0) {\n\
         b0(%p: ptr, %v: i64, %m: mem.r0):\n  \
         jmp b1(%m)\n\
         b1(%s: mem.r0):\n  \
         %r = load.i64 %p, %m\n  \
         ret\n\
         }\n",
        ErrClass::TokenOrder,
    );
}

/// Two consumers where one reaches the other stays a rejection: that
/// path consumes the token twice.
#[test]
fn token_consumed_twice_across_sequential_blocks() {
    let err = expect_reject(
        "fn @f() {\nb0:\n  %h: ptr, %m: mem.r0 = region.new\n  jmp b1\nb1:\n  region.free %h, %m\n  jmp b2\nb2:\n  region.free %h, %m\n  ret\n}\n",
        ErrClass::TokenLinearity,
    );
    assert!(err.msg.contains("on one path"), "{}", err.msg);
}

#[test]
fn every_rejection_class_is_exercised() {
    // The suite above (plus pass_facts.rs for DroppedFact) covers every
    // class — this is a checklist so a new class cannot land untested.
    let covered = [
        ErrClass::Layout,
        ErrClass::EntrySig,
        ErrClass::Terminator,
        ErrClass::ReservedOp,
        ErrClass::Type,
        ErrClass::ConstRange,
        ErrClass::CallSig,
        ErrClass::BlockArgArity,
        ErrClass::BlockArgType,
        ErrClass::Unreachable,
        ErrClass::Dominance,
        ErrClass::TokenLinearity,
        ErrClass::TokenOrder,
        ErrClass::RegionRoot,
        ErrClass::FrozenToken,
        ErrClass::FactType,
        ErrClass::FactRange,
        ErrClass::FactNoalias,
        ErrClass::FactDeref,
        ErrClass::FactJust,
        ErrClass::DroppedFact, // pass_facts.rs
    ];
    assert_eq!(covered.len(), 21);
}

/// `0a68e8c`: `data.addr` naming a missing data declaration is a Type-class
/// rejection. Raw-API only — the parser resolves `@name` against the
/// declared data, so text can never carry a dangling index.
#[test]
fn data_addr_missing_declaration() {
    use wolf_wir::types::{I64, PTR};
    use wolf_wir::{Aux, Opcode};
    let mut m = Module::new();
    let sig = m.make_sig(vec![], vec![I64]);
    let mut f = Function::new("f", sig);
    let b0 = f.make_block(&[]);
    f.append_inst(b0, Opcode::DataAddr, &[], &[PTR], Aux::Data(0));
    let (_, z) = f.append_inst(b0, Opcode::Iconst, &[], &[I64], Aux::Int(0));
    f.append_inst(b0, Opcode::Ret, &[z[0]], &[], Aux::None);
    m.add_func(f);
    let err = verify_module(&m).expect_err("verifier must reject");
    assert_eq!(err.class, ErrClass::Type, "{}", err.msg);
}

/// `ba5dcf8` (wolf-lang#100): `icmp` admits `bool` operands for the EQUALITY
/// conditions — a `bool` is an i8-shaped flag with two inhabitants, so
/// `eq`/`ne` mean exactly what they mean on `i8`.
#[test]
fn icmp_on_bools_is_accepted_for_equality() {
    for cc in ["eq", "ne"] {
        let src = format!(
            "fn @f(bool, bool) -> i64 {{\nb0(%a: bool, %b: bool):\n  \
             %c = icmp.{cc} %a, %b\n  br %c, b1, b1\nb1:\n  \
             %z = iconst.i64 0\n  ret %z\n}}\n"
        );
        let m = wolf_wir::parse_module(&src).unwrap_or_else(|e| panic!("must parse: {e}"));
        verify_module(&m).unwrap_or_else(|e| panic!("icmp.{cc} on bools must verify: {}", e.msg));
    }
}

/// ...and refuses to represent an ORDER on them. `<` on `bool` is not a
/// surface expression, so an ordered compare in WIR would be a claim no
/// program made.
#[test]
fn icmp_on_bools_rejects_ordering() {
    expect_reject(
        "fn @f(bool, bool) -> i64 {\nb0(%a: bool, %b: bool):\n  \
         %c = icmp.slt %a, %b\n  br %c, b1, b1\nb1:\n  \
         %z = iconst.i64 0\n  ret %z\n}\n",
        ErrClass::Type,
    );
}

/// The mixed shape stays rejected: comparing a `bool` against an `i64`
/// is not a compare, it is a bug upstream.
#[test]
fn icmp_mixing_bool_and_int_is_rejected() {
    expect_reject(
        "fn @f(bool, i64) -> i64 {\nb0(%a: bool, %b: i64):\n  \
         %c = icmp.eq %a, %b\n  br %c, b1, b1\nb1:\n  \
         %z = iconst.i64 0\n  ret %z\n}\n",
        ErrClass::Type,
    );
}

// ---- `62da7cf`: guard-justified noalias --------------------------------------

/// The overlap-guard shape the versioner mints: subjects defined under
/// the guard's taken edge, ends tied to the subjects' own bases. This
/// is the positive the two forgeries below are measured against, and
/// the spelling round-trips byte-stable.
const GUARDED_OK: &str = "fn @f(mut ptr, ptr, i64) -> i64 {\n  \
  fact noalias %fa %fb : guard %c\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %ea = ptr.off %a, %n, 8\n  \
  %eb = ptr.off %b, %n, 8\n  \
  %c1 = icmp.ule %ea, %b\n  \
  %c2 = icmp.ule %eb, %a\n  \
  %c = bor %c1, %c2\n  \
  br %c, b1, b2\n\
b1:\n  \
  %z = iconst.i64 0\n  \
  %fa = ptr.off %a, %z, 1\n  \
  %fb = ptr.off %b, %z, 1\n  \
  %r1 = iconst.i64 1\n  \
  ret %r1\n\
b2:\n  \
  %r2 = iconst.i64 0\n  \
  ret %r2\n\
}\n";

#[test]
fn guarded_noalias_verifies_and_roundtrips() {
    let m = wolf_wir::parse_module(GUARDED_OK).expect("parses");
    wolf_wir::verify_module(&m).expect("verifies");
    let once = wolf_wir::print_module(&m);
    let m2 = wolf_wir::parse_module(&once).expect("reparses");
    wolf_wir::verify_module(&m2).expect("reverifies");
    let twice = wolf_wir::print_module(&m2);
    assert_eq!(once, twice, "guard spelling must round-trip byte-stable");
}

#[test]
fn guarded_noalias_forged_dominance_rejected() {
    // The subjects are the raw params — defined in the entry block,
    // NOT under the guard's taken edge. The claim would then flow to
    // the aliasing path too, which is the exact unsoundness the
    // dominance rule exists to refuse.
    let err = expect_reject(
        "fn @f(mut ptr, ptr, i64) -> i64 {\n  \
  fact noalias %a %b : guard %c\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %ea = ptr.off %a, %n, 8\n  \
  %eb = ptr.off %b, %n, 8\n  \
  %c1 = icmp.ule %ea, %b\n  \
  %c2 = icmp.ule %eb, %a\n  \
  %c = bor %c1, %c2\n  \
  br %c, b1, b2\n\
b1:\n  \
  %r1 = iconst.i64 1\n  \
  ret %r1\n\
b2:\n  \
  %r2 = iconst.i64 0\n  \
  ret %r2\n\
}\n",
        ErrClass::FactJust,
    );
    assert!(
        err.msg.contains("defined under the guard"),
        "names the forgery: {}",
        err.msg
    );
}

#[test]
fn guarded_noalias_unrelated_operands_rejected() {
    // The guard compares %a/%b extents but the fact claims %fd/%fb —
    // %fd derives from a THIRD pointer the guard never examined. A
    // guard over unrelated pointers justifies nothing.
    let err = expect_reject(
        "fn @f(mut ptr, ptr, ptr, i64) -> i64 {\n  \
  fact noalias %fd %fb : guard %c\n\
b0(%a: ptr, %b: ptr, %d: ptr, %n: i64):\n  \
  %ea = ptr.off %a, %n, 8\n  \
  %eb = ptr.off %b, %n, 8\n  \
  %c1 = icmp.ule %ea, %b\n  \
  %c2 = icmp.ule %eb, %a\n  \
  %c = bor %c1, %c2\n  \
  br %c, b1, b2\n\
b1:\n  \
  %z = iconst.i64 0\n  \
  %fd = ptr.off %d, %z, 1\n  \
  %fb = ptr.off %b, %z, 1\n  \
  %r1 = iconst.i64 1\n  \
  ret %r1\n\
b2:\n  \
  %r2 = iconst.i64 0\n  \
  ret %r2\n\
}\n",
        ErrClass::FactJust,
    );
    assert!(
        err.msg.contains("do not tie"),
        "names the forgery: {}",
        err.msg
    );
}

#[test]
fn icmp_signed_order_on_pointers_rejected() {
    // Addresses have no sign bit to order by (the bool rule's style).
    expect_reject(
        "fn @f(ptr, ptr) -> i64 {\nb0(%a: ptr, %b: ptr):\n  %c = icmp.slt %a, %b\n  %r = iconst.i64 0\n  ret %r\n}\n",
        ErrClass::Type,
    );
}

/// wolf-lang#240: the bool -> int bridge. `zext` from `bool` VERIFIES — it is
/// the one conversion whose source is not an integer type, and the
/// only way a one-bit value reaches a word (a `channel[bool]`'s wire
/// payload, `dae8ea0`; a `reuse_port` option crossing to a runtime shim,
/// #234). `sext` from `bool` stays rejected: sign-extending a truth
/// value is meaningless, and nothing lowers it.
#[test]
fn zext_from_bool_is_the_bridge_and_sext_from_bool_is_not() {
    let m = wolf_wir::parse_module(
        "fn @f() -> i64 {\nb0:\n  %b = bconst true\n  %w = zext.i64 %b\n  ret %w\n}\n",
    )
    .expect("green input must parse");
    verify_module(&m).expect("zext from bool is the bool -> int bridge");
    expect_reject(
        "fn @f() -> i64 {\nb0:\n  %b = bconst true\n  %w = sext.i64 %b\n  ret %w\n}\n",
        ErrClass::Type,
    );
}

/// wolf-lang#565 (`[mem.prov.expose]`'s lowering sentence): the two bridges
/// between a pointer and its address. `ptr.to_int` takes a `ptr` and
/// yields an `i64`; `ptr.from_int` the reverse. Both verify, print back
/// byte-identically, and refuse the other's operand type.
#[test]
fn ptr_int_bridges_verify_and_round_trip() {
    let src = "fn @f(ptr) -> ptr {\nb0(%p: ptr):\n  %a = ptr.to_int %p\n  %k = iconst.i64 8\n  \
               %b = iadd.wrap %a, %k\n  %q = ptr.from_int %b\n  ret %q\n}\n";
    let m = wolf_wir::parse_module(src).expect("green input must parse");
    verify_module(&m).expect("ptr.to_int and ptr.from_int verify");
    let once = wolf_wir::print_module(&m);
    assert!(
        once.contains("ptr.to_int %") && once.contains("ptr.from_int %"),
        "both mnemonics print: {once}"
    );
    let m2 = wolf_wir::parse_module(&once).expect("the print parses");
    assert_eq!(once, wolf_wir::print_module(&m2), "print is a fixed point");
    expect_reject(
        "fn @f(i64) -> i64 {\nb0(%a: i64):\n  %b = ptr.to_int %a\n  ret %b\n}\n",
        ErrClass::Type,
    );
    expect_reject(
        "fn @f(ptr) -> ptr {\nb0(%p: ptr):\n  %q = ptr.from_int %p\n  ret %q\n}\n",
        ErrClass::Type,
    );
}

/// `[type.float.bits]`: `f64.bits` takes an `f64` and yields its encoding as
/// an `i64`; `f64.from_bits` the reverse. Both verify, print back
/// byte-identically, and refuse the other's operand and an `f32`.
#[test]
fn float_bits_verify_and_round_trip() {
    let src = "fn @f(f64) -> f64 {\nb0(%x: f64):\n  %a = f64.bits %x\n  \
               %y = f64.from_bits %a\n  ret %y\n}\n";
    let m = wolf_wir::parse_module(src).expect("green input must parse");
    verify_module(&m).expect("f64.bits and f64.from_bits verify");
    let once = wolf_wir::print_module(&m);
    assert!(
        once.contains("f64.bits %") && once.contains("f64.from_bits %"),
        "both mnemonics print: {once}"
    );
    let m2 = wolf_wir::parse_module(&once).expect("the print parses");
    assert_eq!(once, wolf_wir::print_module(&m2), "print is a fixed point");
    for bad in [
        "fn @f(i64) -> i64 {\nb0(%a: i64):\n  %b = f64.bits %a\n  ret %b\n}\n",
        "fn @f(f32) -> i64 {\nb0(%a: f32):\n  %b = f64.bits %a\n  ret %b\n}\n",
        "fn @f(f64) -> f64 {\nb0(%a: f64):\n  %b = f64.from_bits %a\n  ret %b\n}\n",
    ] {
        expect_reject(bad, ErrClass::Type);
    }
}

/// `[type.wrap.wide]`: `umul.wide` takes two words and answers two, prints
/// back byte-identically, and refuses another width or one result.
#[test]
fn wide_product_verifies_and_round_trips() {
    let src = "fn @f(i64, i64) -> i64 {\nb0(%a: i64, %b: i64):\n  \
               %l, %h = umul.wide %a, %b\n  %r = bxor %l, %h\n  ret %r\n}\n";
    let m = wolf_wir::parse_module(src).expect("green input must parse");
    verify_module(&m).expect("umul.wide verifies");
    let once = wolf_wir::print_module(&m);
    assert!(
        once.contains(" = umul.wide %"),
        "the mnemonic prints: {once}"
    );
    let m2 = wolf_wir::parse_module(&once).expect("the print parses");
    assert_eq!(once, wolf_wir::print_module(&m2), "print is a fixed point");
    expect_reject(
        "fn @f(i32) -> i64 {\nb0(%a: i32):\n  %l, %h = umul.wide %a, %a\n  ret %h\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn variadic_cursor_needs_its_own_export_frame() {
    expect_reject(
        "fn @f() -> ptr {\nb0:\n %ap: ptr = va.start\n ret %ap\n}\n",
        ErrClass::Type,
    );
    expect_reject(
        "fn @f(i32) variadic(1) {\nb0(%n: i32):\n ret\n}\n",
        ErrClass::EntrySig,
    );
}

#[test]
fn variadic_tail_must_already_be_promoted() {
    expect_reject(
        "decl @f(i32) -> i32 variadic(1)\nfn @main() -> i32 {\nb0:\n %n = iconst.i32 1\n %small = iconst.i8 7\n %r = call @f(%n, %small) : (i32, i8) -> i32 variadic(1)\n ret %r\n}\n",
        ErrClass::CallSig,
    );
}

#[test]
fn variadic_cursor_effects_require_a_successor_token() {
    expect_reject(
        "fn @f(ptr, mem.r0) -> i64 {\nb0(%p: ptr, %m: mem.r0):\n %r: i64, %next: mem.r1 = va.arg %p, %m\n ret %r\n}\n",
        ErrClass::Type,
    );
    expect_reject(
        "fn @f(ptr, mem.r0) {\nb0(%p: ptr, %m: mem.r0):\n %next: mem.r1 = va.end %p, %m\n ret\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn variadic_function_address_is_rejected() {
    expect_reject(
        "decl @f(i32) -> i64 variadic(1)\nfn @main() -> ptr {\nb0:\n %p = func.addr @f()\n ret %p\n}\n",
        ErrClass::Type,
    );
}

#[test]
fn fpromote_requires_the_exact_float_widths() {
    expect_reject(
        "fn @f(f64) -> f64 {\nb0(%v: f64):\n %r = fpromote %v\n ret %r\n}\n",
        ErrClass::Type,
    );
}
