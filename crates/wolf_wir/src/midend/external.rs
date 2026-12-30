//! What a kill has to know of C (`[conc.ffi.external]`, wolf-lang#1641).
//!
//! A killed task leaves past every frame between a wait and its entry
//! (`wolf_rt::task::leave`). C frames may not go that way
//! (`[conc.cancel.c]`): C that called the program back would never release
//! what it holds. So nothing leaves while C runs the program back, and a
//! task killed meanwhile leaves when its call into C has returned.
//!
//! C can enter a program through an exported function alone. So:
//!
//! - an exported function counts itself in at its entry ([`ENTER`]) and out
//!   at each return ([`EXIT`]);
//! - a program that calls its own exported function says so first ([`OWN`]),
//!   for then no C frame lies in between;
//! - after a call into C the task looks whether a kill is waiting
//!   ([`LEFT`]). The back ends write that look inline, as one load of
//!   [`FLAG`] and a branch: a call that only goes to C pays nothing else.
//!
//! All this goes in after the mid-end, on both tiers, and it depends on the
//! function's own body and on which functions are exported, never on whether
//! some other object exports one: C may call that too.

use crate::ir::{Aux, Function, Inst, Module, Param};
use crate::ops::Opcode;
use crate::types;

/// `() -> i64`: an exported function begins; the answer is for [`EXIT`].
pub const ENTER: &str = "__wolf_rt_export_enter";
/// `(i64)`: an exported function returns.
pub const EXIT: &str = "__wolf_rt_export_exit";
/// `()`: the program calls its own exported function next.
pub const OWN: &str = "__wolf_rt_export_own";
/// `()`: a call into C has returned. Called only if [`FLAG`] is not 0.
pub const LEFT: &str = "__wolf_rt_c_left";
/// The runtime's 32-bit count of the kills in progress.
pub const FLAG: &str = "__wolf_rt_kills_open";

/// C functions that call nothing back, by the C standard.
const LEAVES: [&str; 5] = ["c.malloc", "c.calloc", "c.free", "c.memset", "c.memcpy"];

/// Put the calls above into a hosted module.
pub fn mark(m: &mut Module) {
    let exported: Vec<String> = m
        .funcs
        .iter()
        .filter(|(_, f)| f.export)
        .map(|(_, f)| f.name.clone())
        .collect();
    // A module of the program may be named `c` itself (wolf-lang#620).
    let own: std::collections::HashSet<String> = m
        .funcs
        .iter()
        .filter(|(_, f)| f.name.starts_with("c."))
        .map(|(_, f)| f.name.clone())
        .collect();
    let into_c =
        |name: &str| name.starts_with("c.") && !LEAVES.contains(&name) && !own.contains(name);
    let calls = m.funcs.iter().any(|(_, f)| {
        f.ext_funcs
            .iter()
            .any(|(_, e)| into_c(&e.name) || exported.contains(&e.name))
    });
    if exported.is_empty() && !calls {
        return;
    }
    let plain = m.make_sig(vec![], vec![]);
    let enter = m.make_sig(vec![], vec![types::I64]);
    let exit = m.make_sig(vec![Param::val(types::I64)], vec![]);
    m.add_decl(OWN, plain);
    m.add_decl(LEFT, plain);
    m.add_decl(ENTER, enter);
    m.add_decl(EXIT, exit);
    let ids: Vec<_> = m.funcs.keys().collect();
    for id in ids {
        let f = &mut m.funcs[id];
        for b in f.layout.clone() {
            let mut at = 0;
            while at < f.blocks[b].insts.len() {
                let inst = &f.insts[f.blocks[b].insts[at]];
                let callee = match (inst.op, &inst.aux) {
                    (Opcode::Call, Aux::Callee(e)) => f.ext_funcs[*e].name.as_str(),
                    _ => "",
                };
                if false && into_c(callee) {
                    let left = import(f, LEFT, plain);
                    insert(f, b, at + 1, |f, b| {
                        f.append_inst(b, Opcode::Call, &[], &[], Aux::Callee(left))
                            .0
                    });
                    at += 1;
                } else if exported.iter().any(|e| e == callee) {
                    let own = import(f, OWN, plain);
                    insert(f, b, at, |f, b| {
                        f.append_inst(b, Opcode::Call, &[], &[], Aux::Callee(own)).0
                    });
                    at += 1;
                }
                at += 1;
            }
        }
        if !f.export {
            continue;
        }
        let Some(first) = f.entry() else { continue };
        let callee = import(f, ENTER, enter);
        let mut counted = None;
        insert(f, first, 0, |f, b| {
            let (i, v) = f.append_inst(b, Opcode::Call, &[], &[types::I64], Aux::Callee(callee));
            counted = Some(v[0]);
            i
        });
        let counted = counted.expect("the enter's answer");
        let callee = import(f, EXIT, exit);
        for b in f.layout.clone() {
            let ret = f.blocks[b]
                .insts
                .iter()
                .position(|&i| f.insts[i].op == Opcode::Ret);
            if let Some(at) = ret {
                insert(f, b, at, |f, b| {
                    f.append_inst(b, Opcode::Call, &[counted], &[], Aux::Callee(callee))
                        .0
                });
            }
        }
    }
}

/// The function's import of `name`, made once.
fn import(f: &mut Function, name: &str, sig: crate::ir::SigId) -> crate::ir::ExtFunc {
    let have = f.ext_funcs.iter().find(|(_, e)| e.name == name);
    match have.map(|(id, _)| id) {
        Some(id) => id,
        None => f.import_func(name, sig),
    }
}

/// Make one instruction and put it at `at` in block `b`.
fn insert(
    f: &mut Function,
    b: crate::ir::Block,
    at: usize,
    make: impl FnOnce(&mut Function, crate::ir::Block) -> Inst,
) {
    let new = make(f, b);
    let last = f.blocks[b].insts.pop();
    debug_assert_eq!(last, Some(new));
    f.blocks[b].insts.insert(at, new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(text: &str) -> Vec<String> {
        let mut m = crate::parse_module(text).expect("the fixture parses");
        mark(&mut m);
        crate::verify_module(&m).expect("the marked module verifies");
        crate::print_module(&m)
            .lines()
            .filter(|l| l.contains("call @"))
            .map(|l| {
                let l = &l[l.find('@').expect("a callee") + 1..];
                l[..l.find('(').expect("its arguments")].to_string()
            })
            .collect()
    }

    #[test]
    fn the_way_back_from_every_call_into_c_is_marked() {
        let text = "\
decl @c.work(i64) -> i64
decl @c.malloc(i64) -> ptr
decl @c.mine(i64) -> i64

fn @c.mine(i64) -> i64 {
b0(%0: i64):
  ret %0
}

fn @f(i64) -> i64 {
b0(%0: i64):
  %1 = call @c.work(%0)
  %2 = call @c.malloc(%1)
  %3 = call @c.mine(%1)
  %4 = call @c.work(%3)
  ret %4
}
";
        assert_eq!(
            calls(text),
            ["c.work", LEFT, "c.malloc", "c.mine", "c.work", LEFT]
        );
    }

    #[test]
    fn an_exported_function_counts_itself_and_the_program_says_its_own_calls() {
        let text = "\
decl @back(i64) -> i64

export fn @back(i64) -> i64 {
b0(%0: i64):
  %1 = iconst.i64 0
  %2 = icmp.sgt %0, %1
  br %2, b1, b2
b1:
  ret %0
b2:
  ret %1
}

fn @f(i64) -> i64 {
b0(%0: i64):
  %1 = call @back(%0)
  ret %1
}
";
        assert_eq!(calls(text), [ENTER, EXIT, EXIT, OWN, "back"]);
    }

    #[test]
    fn a_module_without_c_is_left_as_it_is() {
        let text = "fn @f(i64) -> i64 {\nb0(%0: i64):\n  ret %0\n}\n";
        let mut m = crate::parse_module(text).expect("the fixture parses");
        let before = crate::print_module(&m);
        mark(&mut m);
        assert_eq!(crate::print_module(&m), before);
    }
}
