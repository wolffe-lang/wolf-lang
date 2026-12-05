//! Canonical numbering (data-model acceptance): the printer numbers blocks in
//! RPO and values in definition order along it, so the SAME function
//! built in two different insertion orders dumps byte-identically —
//! dumps diff cleanly and D8 content-hashing has a stable input.

use wolf_wir::types::{BOOL, I64};
use wolf_wir::{Aux, Function, IntCc, Module, Opcode, Param, verify_module};

/// A diamond: entry branches, both arms jump to a join with an arg.
/// `order` flips the creation order of the non-entry blocks and the
/// order their bodies are filled in; the FUNCTION is the same.
fn build(order_flipped: bool) -> (Module, String) {
    let mut m = Module::new();
    let sig = m.make_sig(vec![Param::val(BOOL), Param::val(I64)], vec![I64]);
    let mut f = Function::new("diamond", sig);
    let entry = f.make_block(&[BOOL, I64]);
    let (bt, bf, bj);
    if order_flipped {
        bj = f.make_block(&[I64]);
        bf = f.make_block(&[]);
        bt = f.make_block(&[]);
    } else {
        bt = f.make_block(&[]);
        bf = f.make_block(&[]);
        bj = f.make_block(&[I64]);
    }
    let params = f.block_params(entry);
    let (c, x) = (params[0], params[1]);
    let jparam = f.block_params(bj)[0];

    let fill_bt = |f: &mut Function| {
        let (_, r) = f.append_inst(bt, Opcode::IaddChk, &[x, x], &[I64], Aux::None);
        let edge = f.block_call(bj, &[r[0]]);
        f.append_inst(bt, Opcode::Jmp, &[], &[], Aux::Jump(edge));
    };
    let fill_bf = |f: &mut Function| {
        let edge = f.block_call(bj, &[x]);
        f.append_inst(bf, Opcode::Jmp, &[], &[], Aux::Jump(edge));
    };
    let fill_entry = |f: &mut Function| {
        let t = f.block_call(bt, &[]);
        let e = f.block_call(bf, &[]);
        let (_, r) = f.append_inst(entry, Opcode::Icmp, &[x, x], &[BOOL], Aux::IntCc(IntCc::Eq));
        let (_, r2) = f.append_inst(entry, Opcode::Bconst, &[], &[BOOL], Aux::Bool(true));
        let _ = (r, r2, c);
        f.append_inst(entry, Opcode::Br, &[c], &[], Aux::Br(t, e));
    };
    let fill_bj = |f: &mut Function| {
        f.append_inst(bj, Opcode::Ret, &[jparam], &[], Aux::None);
    };
    if order_flipped {
        fill_bf(&mut f);
        fill_bj(&mut f);
        fill_bt(&mut f);
        fill_entry(&mut f);
    } else {
        fill_entry(&mut f);
        fill_bt(&mut f);
        fill_bf(&mut f);
        fill_bj(&mut f);
    }
    m.add_func(f);
    let text = wolf_wir::print_module(&m);
    (m, text)
}

/// `c7b7f02`: `region.foreign` is a token root like `region.new`, with no
/// handle and no free — the frame never owns runtime-owned container
/// storage, so it can never free it. It round-trips, it verifies, and
/// loads through its chain are ordinary loads. `430f5a4` gave it a ROLE
/// immediate, which round-trips with it.
#[test]
fn region_foreign_roots_a_chain_and_round_trips() {
    let src = "fn @read(ptr) -> i64 {\n\
               b0(%0: ptr):\n\
               \x20\x20%1: mem.r0 = region.foreign 1\n\
               \x20\x20%2 = iconst.i64 8\n\
               \x20\x20%3 = ptr.off %0, %2, 1\n\
               \x20\x20%4 = load.i64 %3, %1\n\
               \x20\x20ret %4\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("foreign-region module parses");
    verify_module(&m).expect("foreign-region module verifies");
    assert_eq!(wolf_wir::print_module(&m), src, "byte-identical round trip");
}

/// `430f5a4`: the role is a CLOSED set — it is the only thing that decides
/// whether two foreign roots may alias, so an unknown one has no answer
/// to give and the parser refuses it.
#[test]
fn region_foreign_rejects_a_role_outside_the_closed_set() {
    let src = "fn @bad() -> i64 {\n\
               b0:\n\
               \x20\x20%0: mem.r0 = region.foreign 7\n\
               \x20\x20%1 = iconst.i64 0\n\
               \x20\x20ret %1\n\
               }\n";
    let err = wolf_wir::parse_module(src).expect_err("role 7 is not a role");
    assert!(
        format!("{err}").contains("role must be 0 (header) or 1 (buffer)"),
        "unexpected error: {err}"
    );
}

/// `430f5a4`: two roots with the same role in one function are LEGAL — that
/// is exactly what inlining a container-touching callee produces, and
/// pretending otherwise is what the miscompile rested on. They must
/// verify; what they must not do is claim disjointness, which is the
/// emitter's and the mid-end's business (`ForeignRole`).
#[test]
fn two_foreign_roots_of_one_role_are_legal_in_one_function() {
    let src = "fn @inlined() -> i64 {\n\
               b0:\n\
               \x20\x20%0: mem.r0 = region.foreign 1\n\
               \x20\x20%1: mem.r1 = region.foreign 1\n\
               \x20\x20%2 = iconst.i64 0\n\
               \x20\x20ret %2\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("module parses");
    verify_module(&m).expect("same-role roots for DIFFERENT regions verify");
    assert_eq!(wolf_wir::print_module(&m), src, "byte-identical round trip");
}

/// Two roots for ONE region is still a rejection — `region.foreign`
/// joins the root set, it does not weaken it.
#[test]
fn region_foreign_cannot_double_root_a_region() {
    let src = "fn @twice() -> i64 {\n\
               b0:\n\
               \x20\x20%0: mem.r0 = region.foreign 0\n\
               \x20\x20%1: mem.r0 = region.foreign 0\n\
               \x20\x20%2 = iconst.i64 0\n\
               \x20\x20ret %2\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("module parses");
    let err = verify_module(&m).expect_err("two roots for one region is rejected");
    assert!(
        format!("{err}").contains("two token roots"),
        "unexpected error: {err}"
    );
}

/// Module data (`0a68e8c`): `data @name = "…"` declarations and `data.addr`
/// round-trip byte-identically, escapes included, and verify clean.
#[test]
fn data_declarations_round_trip() {
    let src = "decl @__wolf_rt_print_str(ptr, i64)\n\
               data @str.0 = \"hello, wolf\\n\"\n\
               data @str.1 = \"quote \\\" slash \\\\ tab \\t nul \\x00 hi \\xff\"\n\
               \n\
               fn @main() -> i64 {\n\
               b0:\n\
               \x20\x20%0 = data.addr @str.0\n\
               \x20\x20%1 = iconst.i64 12\n\
               \x20\x20call @__wolf_rt_print_str(%0, %1)\n\
               \x20\x20%2 = data.addr @str.1\n\
               \x20\x20ret %1\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("data module parses");
    assert_eq!(m.data.len(), 2);
    assert_eq!(m.data[0].bytes, b"hello, wolf\n");
    assert_eq!(
        m.data[1].bytes,
        b"quote \" slash \\ tab \t nul \x00 hi \xff"
    );
    verify_module(&m).expect("data module verifies");
    let d1 = wolf_wir::print_module(&m);
    let re = wolf_wir::parse_module(&d1).expect("canonical dump parses");
    assert_eq!(
        wolf_wir::print_module(&re),
        d1,
        "print→parse→print fixpoint"
    );
    // `print_selected` over all functions is the whole-module print.
    let all: Vec<_> = m.funcs.keys().collect();
    assert_eq!(wolf_wir::print_selected(&m, &all), d1);
}

/// Unreferenced data drops out of the canonical print (names, not
/// indices, are the canonical identity) and the reprint is stable.
#[test]
fn unreferenced_data_is_not_printed() {
    let mut m = wolf_wir::parse_module(
        "data @str.0 = \"dead\"\n\nfn @f() -> i64 {\nb0:\n  %0 = iconst.i64 0\n  ret %0\n}\n",
    )
    .expect("parses");
    assert_eq!(m.data.len(), 1);
    let d = wolf_wir::print_module(&m);
    assert!(!d.contains("data @"), "unreferenced data must not print");
    let re = wolf_wir::parse_module(&d).expect("reparses");
    assert_eq!(wolf_wir::print_module(&re), d);
    // Interning is content-addressed: same bytes, same entry.
    let a = m.intern_data(b"dead");
    let b = m.intern_data(b"dead");
    assert_eq!(a, b);
    assert_eq!(m.data.len(), 1);
}

#[test]
fn insertion_order_does_not_change_the_dump() {
    let (m1, d1) = build(false);
    let (m2, d2) = build(true);
    verify_module(&m1).expect("order A verifies");
    verify_module(&m2).expect("order B verifies");
    assert_eq!(d1, d2, "canonical numbering must erase insertion order");
    // And the canonical dump is itself a fixpoint.
    let re = wolf_wir::parse_module(&d1).expect("canonical dump parses");
    assert_eq!(wolf_wir::print_module(&re), d1);
}

/// `frem` (wolf-lang#350, `[type.float.rem]`) — the float opcode added for
/// wolf-lang#327. The textual IR is the one half of a new opcode that
/// fails SILENTLY: a mnemonic missing from the parser's table and an
/// arity arm that never names it break no build and no lowering, they
/// just make the printed module unreadable. `print → parse → print` is
/// the cheapest guard, and it catches both halves at once.
#[test]
fn frem_survives_the_textual_ir() {
    use wolf_wir::types::F64;

    let mut m = Module::new();
    let sig = m.make_sig(vec![Param::val(F64), Param::val(F64)], vec![F64]);
    let mut f = Function::new("rem", sig);
    let entry = f.make_block(&[F64, F64]);
    let p = f.block_params(entry);
    let (a, b) = (p[0], p[1]);
    let (_, r) = f.append_inst(entry, Opcode::Frem, &[a, b], &[F64], Aux::None);
    f.append_inst(entry, Opcode::Ret, &[r[0]], &[], Aux::None);
    m.add_func(f);
    verify_module(&m).expect("frem verifies: two float operands, one result, same type");

    let p1 = wolf_wir::print_module(&m);
    assert!(p1.contains("frem"), "the mnemonic reaches the page:\n{p1}");
    let m2 = wolf_wir::parse_module(&p1).expect("the printed frem parses back");
    assert_eq!(
        p1,
        wolf_wir::print_module(&m2),
        "print→parse→print fixpoint"
    );
}

/// wolf-lang#549 (`[abi.c.export]`, `[abi.c.import]`): an export's result
/// widening and a C import's argument widening are canonical text —
/// they change the code a C caller or callee sees, so print → parse →
/// print is a fixpoint and the content hash moves with them.
#[test]
fn c_membrane_widening_round_trips() {
    let src = "decl @c.kc_neg8(sext i8, zext i16, i64) -> i8\n\
               \n\
               export sext fn @kx_neg8(i8) -> i8 {\n\
               b0(%0: i8):\n  ret %0\n}\n\
               \n\
               export zext fn @kx_pos(i64) -> bool {\n\
               b0(%0: i64):\n  %1 = icmp.sgt %0, %0\n  ret %1\n}\n\
               \n\
               export fn @kx_wide(i64) -> i64 {\n\
               b0(%0: i64):\n  ret %0\n}\n";
    let m = wolf_wir::parse_module(src).expect("parses");
    let once = wolf_wir::print_module(&m);
    assert!(
        once.contains("export sext fn @kx_neg8(i8) -> i8 {"),
        "{once}"
    );
    assert!(
        once.contains("export zext fn @kx_pos(i64) -> bool {"),
        "{once}"
    );
    assert!(once.contains("export fn @kx_wide(i64) -> i64 {"), "{once}");
    let again = wolf_wir::print_module(&wolf_wir::parse_module(&once).expect("reparses"));
    assert_eq!(once, again, "print → parse → print is a fixpoint");
    let kx = |text: &str| {
        let m = wolf_wir::parse_module(text).expect("parses");
        let f = m
            .funcs
            .values()
            .find(|f| f.name == "kx_neg8")
            .expect("kx_neg8");
        (f.export, f.ret_ext)
    };
    assert_eq!(kx(&once), (true, wolf_wir::Mode::Sext));
    assert_eq!(
        kx(&once.replace("export sext fn @kx_neg8", "export fn @kx_neg8")),
        (true, wolf_wir::Mode::Val)
    );
}

/// wolf-lang#573 (`[abi.layout.packed]`): a load or store may state an
/// alignment below its type's natural one — a packed field through a
/// raw pointer. The immediate round-trips byte-identically and
/// verifies; a plain access prints no immediate.
#[test]
fn an_under_aligned_access_round_trips() {
    let src = "fn @packed(ptr) -> i64 {\n\
               b0(%0: ptr):\n\
               \x20\x20%1: mem.r0 = region.foreign 1\n\
               \x20\x20%2 = iconst.i64 2\n\
               \x20\x20%3 = ptr.off %0, %2, 1\n\
               \x20\x20%4 = load.i64 %3, %1, 1\n\
               \x20\x20%5 = load.i16 %0, %1\n\
               \x20\x20%6 = store.i64 %4, %3, %1, 2\n\
               \x20\x20ret %4\n\
               }\n";
    let m = wolf_wir::parse_module(src).expect("under-aligned accesses parse");
    verify_module(&m).expect("under-aligned accesses verify");
    assert_eq!(wolf_wir::print_module(&m), src, "byte-identical round trip");
}

/// wolf-lang#573: the stated alignment is 1, 2 or 4 — never 0, never a natural
/// alignment (that is the plain access), never a non-power.
#[test]
fn an_under_aligned_access_states_a_real_alignment() {
    for bad in ["0", "3", "8"] {
        let src = format!(
            "fn @packed(ptr) -> i64 {{\n\
             b0(%0: ptr):\n\
             \x20\x20%1: mem.r0 = region.foreign 1\n\
             \x20\x20%2 = load.i64 %0, %1, {bad}\n\
             \x20\x20ret %2\n\
             }}\n"
        );
        let m = wolf_wir::parse_module(&src).expect("parses");
        let err = verify_module(&m).expect_err("the verifier refuses the alignment");
        assert!(
            err.msg.contains("alignment of 1, 2 or 4"),
            "{bad}: {}",
            err.msg
        );
    }
}
