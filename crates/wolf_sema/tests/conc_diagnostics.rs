//! Rendered snapshots for the E11xx concurrency family (spec 03):
//! the capture law (E1101, [conc.task.spawn]), channel sendability
//! (E1102, [conc.chan.type]), and the `when` nesting ban (E1103,
//! [conc.when.nonest]) — plus the clean twins that pin what the conc
//! surface typing accepts. Reviewed artifacts, one per shape.

use wolf_diag::{RenderOptions, Sources};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

fn render_types(files: &[(&[&str], &str, &str)]) -> String {
    let mut ml = MemoryLoader::new("snap");
    for (m, n, s) in files {
        ml.add_file(m, n, s);
    }
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics
            .iter()
            .all(|d| d.severity != wolf_diag::Severity::Error),
        "snapshot inputs resolve without errors: {:?}",
        res.diagnostics
    );
    let tc = typecheck_package_with(&res.package, true);
    assert!(
        tc.not_yet.is_empty(),
        "fixtures check fully: {:?}",
        tc.not_yet
    );
    let mut sources = Sources::new();
    for u in &res.package.files {
        sources.add(u.raw.file, u.raw.display.clone(), &u.raw.src);
    }
    // Resolve-rung warnings (the W11xx advisory tier) render alongside
    // the typecheck rung's errors — the coexistence is the artifact.
    let mut all: Vec<wolf_diag::Diagnostic> = res
        .diagnostics
        .iter()
        .chain(tc.diagnostics.iter())
        .cloned()
        .collect();
    wolf_diag::sort_diagnostics(&mut all);
    // Through the reporter, not diagnostic-by-diagnostic: what the
    // reader gets is a *report*, and note-grouping only exists at that
    // scale (rendering each one alone reprints every teach note and
    // hides the ergonomics these snapshots are here to review).
    let mut reporter = wolf_diag::HumanReporter::new(&sources, RenderOptions::default());
    for d in &all {
        wolf_diag::Reporter::report(&mut reporter, d);
    }
    let mut out = wolf_diag::Reporter::take_output(&mut reporter);
    if out.is_empty() {
        out.push_str("(clean)");
    }
    out
}

fn snap_one(name: &str, src: &str) {
    insta::assert_snapshot!(name, render_types(&[(&[], "main.lu", src)]));
}

// ---------------------------------------------------------- E1101 -----

/// The book's ex13-3 shape: one task, one captured `var`, one lost
/// increment. E1101 with the three-fixes teach; W1101 (the advisory
/// tier, the shape short of the error) rides along by design — the
/// corpus witness `conc/store_buffer.lu` declares both.
#[test]
fn e1101_task_capture_write() {
    snap_one(
        "e1101_task_capture_write",
        "fn main() -> !int {\n    var hits = 0\n    scope s {\n        \
         s.spawn(fn() { hits += 1 })\n    }\n    hits\n}\n",
    );
}

/// A write through a projection of a captured binding — the coverage
/// W1101 explicitly cedes to E1101 (`wave.rs`: "writes through a
/// projection: E1101's turf").
#[test]
fn e1101_projection_write() {
    snap_one(
        "e1101_projection_write",
        "struct Tally {\n    count: int,\n}\n\n\
         fn main() -> !int {\n    var t = Tally { count: 0 }\n    scope s {\n        \
         s.spawn(fn() { t.count = 1 })\n    }\n    t.count\n}\n",
    );
}

/// Two spawns, two E1101s, ONE teach note (`3d5cee6`, #59): the second
/// diagnostic keeps its message and labels but the channels lesson
/// renders once per group — 57 lines were measured for two tasks.
#[test]
fn e1101_two_spawns_note_once() {
    snap_one(
        "e1101_two_spawns_note_once",
        "fn main() -> !int {\n    var hits = 0\n    var says = 0\n    scope s {\n        \
         s.spawn(fn() { hits += 1 })\n        s.spawn(fn() { says += 1 })\n    }\n    \
         hits + says\n}\n",
    );
}

/// The sync-type carve-out and the `when`-payload rebind: writes to
/// Mutex payloads inside a `when` body are synchronized, not capture
/// writes — the clean twin ([conc.when.body], `conc/when_multi.lu`).
#[test]
fn e1101_clean_when_guarded() {
    snap_one(
        "e1101_clean_when_guarded",
        "fn main() -> !int {\n    let a = Mutex(1)\n    let b = Mutex(2)\n    scope s {\n        \
         s.spawn(fn() {\n            when (a, b) { a += 10; b += 10 }\n        })\n    }\n    \
         when (a, b) { a + b }\n}\n",
    );
}

/// The lend spelling, receiver position (`810973c`, #71): `(mut xs).push(1)`
/// is a write to captured state. It compiled and raced before this
/// landed — a `List` is handle-backed, so the task's "copy" shares the
/// parent's allocation. Corpus witness: `conc/capture_mut_lend.lu`.
#[test]
fn e1101_mut_lend_receiver() {
    snap_one(
        "e1101_mut_lend_receiver",
        "fn main() -> !int {\n    var xs = List[int]()\n    scope s {\n        \
         s.spawn(fn() { (mut xs).push(1) })\n        \
         s.spawn(fn() { (mut xs).push(2) })\n    }\n    xs.len\n}\n",
    );
}

/// The lend spelling, argument position (`810973c`, #71): the X1 call-site
/// mode `f(mut n)` is the same write, so the law is uniform across the
/// two places a `mut` window opens. Witness:
/// `conc/capture_mut_arg.lu`.
#[test]
fn e1101_mut_lend_argument() {
    snap_one(
        "e1101_mut_lend_argument",
        "fn bump(mut k: int) {\n    k = k + 1\n}\n\n\
         fn main() -> !int {\n    var n = 0\n    scope s {\n        \
         s.spawn(fn() { bump(mut n) })\n    }\n    n\n}\n",
    );
}

/// The clean twin the lend rule must not swallow: a `mut` lend of a
/// binding the task declares itself is task-local, whatever its depth,
/// and a `read`-mode call on a captured binding is not a write.
#[test]
fn e1101_clean_task_local_lend() {
    snap_one(
        "e1101_clean_task_local_lend",
        "fn bump(mut k: int) {\n    k = k + 1\n}\n\n\
         fn main() -> !int {\n    var outer = List[int]()\n    scope s {\n        \
         s.spawn(fn() {\n            var own = List[int]()\n            \
         var k = 0\n            (mut own).push(outer.len)\n            \
         bump(mut k)\n        })\n    }\n    outer.len\n}\n",
    );
}

// ---------------------------------------------------------- E1102 -----

/// A bare `List` cannot cross a channel: none of `Copy`, `imm`,
/// region, `sync` — the verbs teach ([conc.chan.type]).
#[test]
fn e1102_unsendable_payload() {
    snap_one(
        "e1102_unsendable_payload",
        "fn main() -> !int {\n    let ch = channel[List[int]](1)\n    0\n}\n",
    );
}

/// The constructor checks the payload type, before either form of send.
/// Neither taking the binding nor freezing the backing storage changes it.
#[test]
fn e1102_byte_buffer() {
    let taken = r#"fn main() -> !int {
    let ch = channel[List[byte]](1)
    let data = "sample".bytes()
    ch.send(take data)?
    0
}
"#;
    let frozen = r#"fn main() -> !int {
    let ch = channel[List[byte]](1)
    let data = freeze region { "sample".bytes() }
    ch.send(data)?
    0
}
"#;
    for src in [taken, frozen] {
        let report = render_types(&[(&[], "main.lu", src)]);
        assert_eq!(report.matches("error[E1102]").count(), 1, "{report}");
        assert!(report.contains("`channel[byte]`"), "{report}");
        assert!(report.contains("chan_bytes_after_join.lu"), "{report}");
    }
    snap_one("e1102_byte_buffer", taken);
}

/// The sendable shapes type clean: `Copy` scalars, `str`, region
/// values, sync types — and `channel[int]()` with no capacity is the
/// rendezvous default ([conc.chan.default]).
#[test]
fn e1102_clean_sendable_payloads() {
    snap_one(
        "e1102_clean_sendable_payloads",
        "fn main() -> !int {\n    let a = channel[int](1)\n    let b = channel[str](2)\n    \
         let c = channel[region](1)\n    let d = channel[int]()\n    a.send(1)?\n    \
         let v = a.recv() else |_| { return 1 }\n    v\n}\n",
    );
}

/// wolf-lang#272 (wolf-lang#268): `channel[T]` in a SIGNATURE position — a
/// parameter, a field — is the same `Chan` the expression mints, so a
/// worker taking its inbox as a parameter drives `for v in ch` and
/// calls `send`/`recv` on it. Opaque until wolf-lang#272: seven of the book's
/// proc programs refused at the `for` with "the iteration protocol"
/// as the reason, every one a worker with a channel parameter.
#[test]
fn channel_in_signature_position_is_chan() {
    snap_one(
        "channel_in_signature_position_is_chan",
        "struct Desk { inbox: channel[int] }\n\n         fn total(queue: channel[int]) -> int {\n    var words = 0\n             for w in queue { words += w }\n    words\n}\n\n         fn drain(desk: Desk) -> int {\n    var n = 0\n             for _ in desk.inbox { n += 1 }\n    n\n}\n\n         fn main() -> !int {\n    let q = channel[int](2)\n    q.send(1)?\n    q.close()\n             let d = Desk { inbox: channel[int](1) }\n    d.inbox.close()\n             total(q) + drain(d)\n}\n",
    );
}

// ---------------------------------------------------------- E1103 -----

/// A `when` lexically inside a `when` body: incremental acquisition
/// by another spelling ([conc.when.nonest]) — the merge-the-sets fix.
#[test]
fn e1103_nested_when() {
    snap_one(
        "e1103_nested_when",
        "fn main() -> !int {\n    let a = Mutex(1)\n    let b = Mutex(2)\n    \
         let c = Mutex(3)\n    let d = Mutex(4)\n    var total = 0\n    \
         when (a, b) {\n        when (c, d) {\n            total = a + b + c + d\n        }\n    }\n    \
         total\n}\n",
    );
}

/// The nesting ban is *lexical* ([conc.when.nonest]'s word): a `when`
/// inside a closure written inside a `when` body is still the
/// rejection — the closure does not launder the nesting.
#[test]
fn e1103_nested_through_closure() {
    snap_one(
        "e1103_nested_through_closure",
        "fn main() -> !int {\n    let a = Mutex(1)\n    let b = Mutex(2)\n    \
         let c = Mutex(3)\n    let d = Mutex(4)\n    \
         when (a, b) {\n        scope s {\n            s.spawn(fn() {\n                \
         when (c, d) { c + d }\n            })\n        }\n    }\n    0\n}\n",
    );
}

/// Sibling `when` blocks do not nest — sequential whole-set
/// acquisitions are the sanctioned shape (the clean twin).
#[test]
fn e1103_clean_sequential_whens() {
    snap_one(
        "e1103_clean_sequential_whens",
        "fn main() -> !int {\n    let a = Mutex(1)\n    let b = Mutex(2)\n    var total = 0\n    \
         when (a, b) { total = a + b }\n    when (b, a) { total = total + a + b }\n    total\n}\n",
    );
}

// --------------------------------- the handle types (wolf-lang#430) -----------

/// wolf-lang#316, ruled by B21: `Scope` and `Proc[T]` are prelude type
/// names with a signature elaboration, so `[conc.task.scope]`'s
/// handle-as-parameter is writable at last. The clean twin — both
/// spellings in a parameter list, the proc handle joined for its
/// typed value ([conc.proc.join], wolf-lang#110).
#[test]
fn conc_handles_clean_in_signature() {
    snap_one(
        "conc_handles_clean_in_signature",
        "fn fan_out(s: Scope, ch: channel[int]) {\n    s.spawn(fn() { ch.send(1) })\n}\n\n\
         fn collect(p: Proc[int]) -> !int {\n    p.join()\n}\n\n\
         fn square(n: int) -> int {\n    n * n\n}\n\n\
         fn main() -> !int {\n    let ch = channel[int](2)\n    scope work {\n        \
         fan_out(work, ch)\n    }\n    let p = spawn proc square(3)\n    collect(p)\n}\n",
    );
}

/// A bare `Proc` is an INCOMPLETE type, not a second one: the handle
/// carries the value its join collects, so the argument is the
/// difference between a handle you can join and a word you cannot.
#[test]
fn conc_handle_bare_proc_arity() {
    snap_one(
        "conc_handle_bare_proc_arity",
        "fn watch(p: Proc) -> int {\n    0\n}\n\n\
         fn main() -> !int {\n    0\n}\n",
    );
}

/// The other direction: `Scope` names one thing and takes no argument.
#[test]
fn conc_handle_applied_scope_arity() {
    snap_one(
        "conc_handle_applied_scope_arity",
        "fn fan_out(s: Scope[int]) -> int {\n    0\n}\n\n\
         fn main() -> !int {\n    0\n}\n",
    );
}

/// The completion type is load-bearing: a `Proc[int]` does not unify
/// with a `Proc[str]`, which is the whole point of B21's ruling.
#[test]
fn conc_handle_completion_type_mismatch() {
    snap_one(
        "conc_handle_completion_type_mismatch",
        "fn square(n: int) -> int {\n    n * n\n}\n\n\
         fn take_str(p: Proc[str]) -> int {\n    0\n}\n\n\
         fn main() -> !int {\n    let p = spawn proc square(3)\n    take_str(p)\n}\n",
    );
}
