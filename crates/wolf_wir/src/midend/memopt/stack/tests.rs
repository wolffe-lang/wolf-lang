//! Check individual refusal decisions, even where a second proof (for
//! example, the call kill in the availability table) would also veto.
use super::*;
use crate::{parse_module, verify_module};

fn decision(src: &str) -> Result<(), Stop> {
    let m = parse_module(src).expect("parse");
    verify_module(&m).expect("verified input");
    let f = m.funcs.values().next().expect("fixture");
    let view = ModView {
        types: &m.types,
        sigs: &m.sigs,
    };
    let exhaustive = super::super::exhaustive_regions(f, &view);
    let load = f
        .layout
        .iter()
        .flat_map(|&b| &f.blocks[b].insts)
        .copied()
        .find(|&i| f.insts[i].op == Opcode::Load)
        .expect("load");
    source_token(f, &view, &exhaustive, load).map(|_| ())
}

fn probe(body: &str) -> Result<(), Stop> {
    decision(&format!(
        "decl @opaque(ptr)
decl @consume(mem.r0)
fn @probe(i64) -> i64 {{
b0(%index: i64):
  %size = iconst.i64 16
  %one = iconst.i64 1
  %eight = iconst.i64 8
  %p: ptr, %m: mem.r0 = stack.alloc %size
  %q = ptr.off %p, %one, 8
  %a = store.i64 %one, %p, %m
  {body}
  %v = load.i64 %p, %b
  ret %v
}}\n"
    ))
}

#[test]
fn overlap() {
    assert_eq!(
        probe("%r = ptr.off %p, %one, 4\n  %b = store.i64 %one, %r, %a, 4"),
        Err(Stop::Overlap)
    );
}

#[test]
fn dynamic_offset() {
    assert_eq!(
        probe("%r = ptr.off %p, %index, 8\n  %b = store.i64 %one, %r, %a"),
        Err(Stop::Offset)
    );
}

#[test]
fn unsupported_store_type() {
    assert_eq!(
        probe("%x = iconst.i8 1\n  %b = store.i8 %x, %p, %a"),
        Err(Stop::Type)
    );
    assert_eq!(
        probe("%x = fconst.f64 0x3ff0000000000000\n  %b = store.f64 %x, %p, %a"),
        Err(Stop::Type)
    );
}

#[test]
fn token_call_even_without_escape() {
    assert_eq!(probe("%b = call @consume(%a)"), Err(Stop::Producer));
}

#[test]
fn escape_even_without_consuming_token() {
    assert_eq!(
        probe("call @opaque(%p)\n  %b = store.i64 %one, %q, %a"),
        Err(Stop::Escape)
    );
}

#[test]
fn unproved_root() {
    let src = "fn @f(ptr, ptr, mem.r0) -> i64 {
b0(%p: ptr, %q: ptr, %m: mem.r0):
  %x = iconst.i64 1
  %a = store.i64 %x, %p, %m
  %b = store.i64 %x, %q, %a
  %v = load.i64 %p, %b
  ret %v
}\n";
    assert_eq!(decision(src), Err(Stop::Root));
}

#[test]
fn token_join() {
    assert_eq!(
        probe(
            "%cond = bconst true
  br %cond, b1, b2
b1:
  %left = store.i64 %eight, %p, %a
  jmp b3(%left)
b2:
  jmp b3(%a)
b3(%b: mem.r0):"
        ),
        Err(Stop::Join)
    );
}

#[test]
fn sibling_store_must_dominate_the_read() {
    let m = parse_module(
        "fn @f(bool) -> i64 {
b0(%cond: bool):
  %zero = iconst.i64 0
  br %cond, b1, b2
b1:
  jmp b2
b2:
  ret %zero
}\n",
    )
    .unwrap();
    verify_module(&m).unwrap();
    let f = m.funcs.values().next().unwrap();
    let d = analysis::dominators(&analysis::cfg(f));
    let [entry, side, join] = f.layout[..] else {
        unreachable!()
    };
    let v = f.block_params(entry)[0];
    assert!(reaching(Some(&(v, entry, Src::Store)), &d, join).is_some());
    assert!(reaching(Some(&(v, side, Src::Store)), &d, join).is_none());
}

#[test]
fn offset_and_size_must_be_proved_without_wrap() {
    for offset in ["-1", "9", "16"] {
        assert_eq!(
            probe(&format!(
                "%n = iconst.i64 {offset}\n  %r = ptr.off %p, %n, 1\n  %b = store.i64 %one, %r, %a"
            )),
            Err(Stop::Bounds)
        );
    }
    assert_eq!(
        probe(
            "%n = iconst.i64 9223372036854775807\n  %r = ptr.off %p, %n, 8\n  %b = store.i64 %one, %r, %a"
        ),
        Err(Stop::Offset)
    );
}

#[test]
fn bounded_store_walk() {
    for n in [8, 9] {
        let mut body = String::new();
        let mut input = String::from("%a");
        for i in 1..=n {
            let out = if i == n {
                String::from("%b")
            } else {
                format!("%s{i}")
            };
            body.push_str(&format!("  {out} = store.i64 %eight, %q, {input}\n"));
            input = out;
        }
        assert_eq!(
            probe(&body),
            if n == 8 { Ok(()) } else { Err(Stop::Budget) }
        );
    }
}

#[test]
fn bounded_address_walk() {
    for n in [8, 9] {
        let mut body = String::from("%zero = iconst.i64 0\n");
        let mut input = String::from("%q");
        for i in 1..n {
            body.push_str(&format!("  %p{i} = ptr.off {input}, %zero, 1\n"));
            input = format!("%p{i}");
        }
        body.push_str(&format!("  %b = store.i64 %one, {input}, %a"));
        assert_eq!(
            probe(&body),
            if n == 8 { Ok(()) } else { Err(Stop::Budget) }
        );
    }
}

#[test]
fn local_arena_is_not_a_stack_slot() {
    let src = "fn @f() -> i64 {
b0:
  %h: ptr, %m: mem.r0 = region.new
  %n = iconst.i64 16
  %p: ptr, %t: mem.r0 = region.alloc %h, %n, %m
  %eight = iconst.i64 8
  %q = ptr.off %p, %eight, 1
  %a = store.i64 %eight, %p, %t
  %b = store.i64 %n, %q, %a
  %v = load.i64 %p, %b
  region.free %h, %b
  ret %v
}\n";
    assert_eq!(decision(src), Err(Stop::Root));
}

#[test]
fn loop_carried_token_is_not_a_direct_store() {
    let src = "fn @f(bool) -> i64 {
b0(%again: bool):
  %size = iconst.i64 16
  %one = iconst.i64 1
  %p: ptr, %m: mem.r0 = stack.alloc %size
  %a = store.i64 %one, %p, %m
  jmp b1(%a)
b1(%b: mem.r0):
  %v = load.i64 %p, %b
  br %again, b2, b3
b2:
  %c = store.i64 %size, %p, %b
  jmp b1(%c)
b3:
  ret %v
}\n";
    assert_eq!(decision(src), Err(Stop::Join));
}
