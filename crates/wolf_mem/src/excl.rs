//! Call-surface exclusivity (`[mem.tier0.excl]`, E1002): within one
//! call, a `mut` place must have no other live access path — and a
//! `take`d place may not be lent at all.
//!
//! Call-extent loans begin and end inside a single call statement, so
//! this check is pairwise over the [`crate::cfg::CallSurface`] — no
//! dataflow. Two-phase leniency is structural: `Copy` values passed
//! `read` were copied during argument evaluation and never appear in
//! the surface (the `xs.push(xs.len)` shape), so what remains here
//! really is live for the whole call. A `Copy` read in a later
//! argument (`f(mut a, a.x)`) is legal: the claim takes effect at call
//! entry (`[mem.tier0.excl.4]`, wolf-lang#485, ruled 2026-09-30; the earlier refusal
//! of it is retired). A write or move of the claimed place inside a
//! later argument is order-sensitive and lives in the lowerer
//! (`check_nested_claims_after_mut`), where evaluation order exists;
//! a `mut` receiver's claim is the first argument's there (wolf-lang#495,
//! wolf-lang#487).
//!
//! EG3 (wolf-lang#491, `[mem.model.place.elem]` item 4): the pairs here are
//! decided by [`crate::place::PlaceTable::overlap_call`], which may
//! prove two run-time index steps distinct — R1 (`xs[i]` and
//! `xs[i + 1]`) and R2 (a literal-range loop index against a literal
//! outside the range) — for an index local that keeps its value through
//! this call's evaluation: nothing the callee, receiver or arguments
//! lower writes it (`CallSurface::unstable`), no loan is ever taken on
//! it, and the body has no raw-tier statement (the moves pass's R3
//! exclusions).

use wolf_diag::{Diagnostic, codes};

use crate::cfg::{Cfg, Stmt};
use crate::place::{PlaceId, Proof};

pub fn check(cfg: &Cfg, diags: &mut Vec<Diagnostic>) {
    let rule = crate::moves::SymRule::new(cfg);
    for block in &cfg.blocks {
        for stmt in &block.stmts {
            let Stmt::Call(c) = stmt else { continue };
            let stable = |l: u32| rule.now(l) && !c.unstable.contains(&l);
            let range = |l: u32| cfg.induction.get(&l).copied();
            let proof = Proof {
                stable: &stable,
                range: &range,
            };
            let overlap = |a: PlaceId, b: PlaceId| cfg.places.overlap_call(a, b, &proof);
            // mut vs mut / read / take.
            for (i, &(m, mspan)) in c.mut_args.iter().enumerate() {
                for &(m2, m2span) in c.mut_args.iter().skip(i + 1) {
                    if overlap(m, m2) {
                        let (a, b) = (cfg.show_place(m), cfg.show_place(m2));
                        diags.push(
                            Diagnostic::error(
                                codes::E1002,
                                m2span,
                                format!("`{b}` cannot go `mut` here: it overlaps `{a}`, already passed `mut` in this call"),
                            )
                            .with_label("second exclusive claim on the same place")
                            .with_secondary(mspan, format!("`{a}` is passed `mut` here"))
                            .with_note(overlap_note(cfg, m, m2)),
                        );
                    }
                }
                for &(r, rspan) in &c.read_args {
                    if overlap(m, r) {
                        let (a, b) = (cfg.show_place(m), cfg.show_place(r));
                        diags.push(
                            Diagnostic::error(
                                codes::E1002,
                                rspan,
                                format!("`{b}` is lent for this call while `{a}` goes `mut` in it"),
                            )
                            .with_label("read of a place being mutated")
                            .with_secondary(mspan, format!("`{a}` is passed `mut` here"))
                            .with_note(overlap_note(cfg, m, r)),
                        );
                    }
                }
                for &(t, tspan) in &c.take_args {
                    if overlap(m, t) {
                        let (a, b) = (cfg.show_place(m), cfg.show_place(t));
                        diags.push(
                            Diagnostic::error(
                                codes::E1002,
                                tspan,
                                format!(
                                    "`{b}` moves away in this call while `{a}` goes `mut` in it"
                                ),
                            )
                            .with_label("moved while being mutated")
                            .with_secondary(mspan, format!("`{a}` is passed `mut` here")),
                        );
                    }
                }
            }
            // read vs take: the lent place may not move away.
            for &(r, rspan) in &c.read_args {
                for &(t, tspan) in &c.take_args {
                    if overlap(r, t) {
                        let (a, b) = (cfg.show_place(r), cfg.show_place(t));
                        diags.push(
                            Diagnostic::error(
                                codes::E1002,
                                tspan,
                                format!("`{b}` moves away in this call while `{a}` is lent to it"),
                            )
                            .with_label("moved while lent")
                            .with_secondary(rspan, format!("`{a}` is read by this call")),
                        );
                    }
                }
            }
        }
    }
}

fn overlap_note(cfg: &Cfg, a: crate::place::PlaceId, b: crate::place::PlaceId) -> String {
    let (sa, sb) = (cfg.show_place(a), cfg.show_place(b));
    if a == b {
        "the same place twice is never disjoint.".to_string()
    } else if !cfg.places.spelled_prefix(a, b)
        && (cfg.places.covers(a, b) || cfg.places.covers(b, a))
    {
        crate::lower::elements_one_place(&sa, &sb)
    } else if cfg.places.covers(a, b) {
        format!(
            "`{sb}` is inside `{sa}` — a path and its prefix conflict [mem.model.path.disjoint]. Disjoint fields (`x.a` with `x.b`) are fine together."
        )
    } else if cfg.places.covers(b, a) {
        format!(
            "`{sa}` is inside `{sb}` — a path and its prefix conflict [mem.model.path.disjoint]. Disjoint fields (`x.a` with `x.b`) are fine together."
        )
    } else {
        "the two paths can reach the same memory.".to_string()
    }
}
