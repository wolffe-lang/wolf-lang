//! `simplify` and the facts whose operands it retires (wolf-lang#1188,
//! wolf-lang#1455).
//!
//! A `value-deleted` claim says the fact's SUBJECT is gone. Simplify made
//! it for every fact that mentioned a retired value in any role, so
//! retiring the second pointer of a `noalias` was a false claim about a
//! live subject, and the pass manager stopped the build. One row for each
//! place simplify retires a value.
//!
//! The merged-guard rows hold the next fault behind it: two overlap guards
//! that become equal must not be merged into one value feeding two
//! branches, which the verifier refuses for the fact that survives.
//!
//! Every row runs with `verify_each`, so the verifier reads each result.

use wolf_wir::midend::{OptStats, Options, run_named_pass};
use wolf_wir::{Module, parse_module, print_module, verify_module};

fn simplify(m: &mut Module) {
    let opts = Options {
        verify_each: true,
        ..Options::default()
    };
    let mut stats = OptStats::default();
    for fid in m.funcs.keys().collect::<Vec<_>>() {
        if let Err(e) = run_named_pass(m, fid, "simplify", &opts, &mut stats) {
            panic!("simplify refused: {e}");
        }
    }
    verify_module(m).expect("verifies after simplify");
}

fn parsed(src: &str) -> Module {
    let m = parse_module(src).expect("fixture parses");
    verify_module(&m).expect("fixture verifies before");
    m
}

fn simplified(src: &str) -> String {
    let mut m = parsed(src);
    simplify(&mut m);
    print_module(&m)
}

fn count(module: &str, start: &str) -> usize {
    module
        .lines()
        .filter(|l| l.trim_start().starts_with(start))
        .count()
}

/// Value numbering replaces `%y` by `%x`. The fact's subject `%a` lives,
/// and its other pointer is gone, so the fact goes with it.
#[test]
fn numbered_pointer() {
    let out = simplified(
        "fn @f(mut ptr, ptr, i64) -> bool {\n  \
  fact noalias %a %y : excl.mut\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %x = ptr.off %b, %n, 8\n  \
  %y = ptr.off %b, %n, 8\n  \
  %c = icmp.ule %x, %a\n  \
  %d = icmp.ule %a, %y\n  \
  %r = bor %c, %d\n  \
  ret %r\n\
}\n",
    );
    assert_eq!(count(&out, "fact noalias"), 0, "{out}");
    assert_eq!(out.matches("ptr.off").count(), 1, "the pair merged:\n{out}");
}

/// Dead-code elimination removes the unused `%y`; the subject `%a` lives.
#[test]
fn unused_pointer() {
    let out = simplified(
        "fn @f(mut ptr, ptr, i64) -> i64 {\n  \
  fact noalias %a %y : excl.mut\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %y = ptr.off %b, %n, 8\n  \
  ret %n\n\
}\n",
    );
    assert_eq!(count(&out, "fact noalias"), 0, "{out}");
    assert_eq!(out.matches("ptr.off").count(), 0, "{out}");
}

/// The block parameter `%p` has one incoming value and is removed; the
/// subject `%a` lives.
#[test]
fn trivial_parameter() {
    let out = simplified(
        "fn @f(mut ptr, ptr, i64) -> bool {\n  \
  fact noalias %a %p : excl.mut\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %x = ptr.off %b, %n, 8\n  \
  jmp b1(%x)\n\
b1(%p: ptr):\n  \
  %c = icmp.ule %p, %a\n  \
  ret %c\n\
}\n",
    );
    assert_eq!(count(&out, "fact noalias"), 0, "{out}");
}

/// The control: here the retired value IS the subject, and the claim is
/// true.
#[test]
fn subject_retired() {
    let out = simplified(
        "fn @f(mut ptr, ptr, i64) -> bool {\n  \
  fact noalias %y %a : excl.mut\n\
b0(%a: ptr, %b: ptr, %n: i64):\n  \
  %x = ptr.off %b, %n, 8\n  \
  %y = ptr.off %b, %n, 8\n  \
  %c = icmp.ule %x, %a\n  \
  %d = icmp.ule %a, %y\n  \
  %r = bor %c, %d\n  \
  ret %r\n\
}\n",
    );
    assert_eq!(count(&out, "fact noalias"), 0, "{out}");
}

/// What the versioner leaves once the two buffer pointers it guarded have
/// become one: a chain of two equal guards, and two facts that differ only
/// in which copy of `%r` they name.
const TWO_GUARDS: &str = "fn @f(mut ptr, ptr, i64) -> bool {\n  \
  fact noalias %wa %ra : guard %g1\n  \
  fact noalias %wa %rb : guard %g2\n\
b0(%w: ptr, %r: ptr, %n: i64):\n  \
  %ew = ptr.off %w, %n, 8\n  \
  %er = ptr.off %r, %n, 8\n  \
  %c1 = icmp.ule %ew, %r\n  \
  %c2 = icmp.ule %er, %w\n  \
  %g1 = bor %c1, %c2\n  \
  br %g1, b1, b3\n\
b1:\n  \
  %c3 = icmp.ule %ew, %r\n  \
  %c4 = icmp.ule %er, %w\n  \
  %g2 = bor %c3, %c4\n  \
  br %g2, b2, b3\n\
b2:\n  \
  %z = iconst.i64 0\n  \
  %wa = ptr.off %w, %z, 1\n  \
  %ra = ptr.off %r, %z, 1\n  \
  %rb = ptr.off %r, %z, 1\n  \
  %u = icmp.ule %wa, %ra\n  \
  %v = icmp.ule %rb, %wa\n  \
  %o = bor %u, %v\n  \
  ret %o\n\
b3:\n  \
  %no = bconst false\n  \
  ret %no\n\
}\n";

/// One fact survives, and its guard still feeds exactly one branch.
#[test]
fn merged_guards() {
    let out = simplified(TWO_GUARDS);
    assert_eq!(count(&out, "fact noalias"), 1, "{out}");
    assert_eq!(count(&out, "br "), 2, "both branches stand:\n{out}");
}

/// The next run sees the second guard with no fact left to cite it. It
/// still may not be merged into the guard the surviving fact cites.
#[test]
fn merged_guards_second_run() {
    let mut m = parsed(TWO_GUARDS);
    simplify(&mut m);
    let first = print_module(&m);
    simplify(&mut m);
    assert_eq!(print_module(&m), first, "a second run changes nothing");
    assert_eq!(count(&first, "fact noalias"), 1, "{first}");
}
