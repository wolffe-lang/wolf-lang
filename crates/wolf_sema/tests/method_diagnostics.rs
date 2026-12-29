//! Rendered snapshots for the method-resolution and cast family:
//! ambiguity (E0803), the X1 receiver-mode law (E0804), the closed
//! cast set (E0805), out-of-scope traits (E0807), unknown methods
//! (E0403), and the `1.e5` float-exponent classic (E0004). Reviewed
//! artifacts, one per shape.

use wolf_diag::{RenderOptions, Sources, render_human};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};

fn render_types(files: &[(&[&str], &str, &str)]) -> String {
    let mut ml = MemoryLoader::new("snap");
    for (m, n, s) in files {
        ml.add_file(m, n, s);
    }
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    assert!(
        res.diagnostics.is_empty(),
        "snapshot inputs resolve clean: {:?}",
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
    let mut out = String::new();
    for d in &tc.diagnostics {
        out.push_str(&render_human(d, &sources, &RenderOptions::default()));
        out.push('\n');
    }
    out
}

fn snap_one(name: &str, src: &str) {
    insta::assert_snapshot!(name, render_types(&[(&[], "main.lu", src)]));
}

// ---------------------------------------------------------- E0803 -----

/// Two in-scope traits provide the method: qualify.
#[test]
fn e0803_two_trait_ambiguity() {
    snap_one(
        "e0803_two_traits",
        "trait Loud {\n    fn speak(self) -> str\n}\n\n\
         trait Quiet {\n    fn speak(self) -> str\n}\n\n\
         struct Dog {\n    id: int,\n}\n\n\
         impl Loud for Dog {\n    fn speak(self) -> str {\n        \"WOOF\"\n    }\n}\n\n\
         impl Quiet for Dog {\n    fn speak(self) -> str {\n        \"woof\"\n    }\n}\n\n\
         fn main() -> !int {\n    let d = Dog { id: 1 }\n    print(d.speak())\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0804 -----

/// A `mut self` method on a bare receiver — the machine-applicable
/// insert-`(mut …)` fix-it.
#[test]
fn e0804_bare_mut_receiver() {
    snap_one(
        "e0804_bare_mut_receiver",
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn bump(mut self) -> int {\n        self.x += 1\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    var p = P { x: 1 }\n    p.bump()\n}\n",
    );
}

/// A mode on a `read self` method — drop it.
#[test]
fn e0804_superfluous_mode() {
    snap_one(
        "e0804_superfluous_mode",
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn dist(self) -> int {\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    var p = P { x: 1 }\n    (mut p).dist()\n}\n",
    );
}

/// The wrong keyword: declared `take`, called with `mut`.
#[test]
fn e0804_wrong_mode() {
    snap_one(
        "e0804_wrong_mode",
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn done(take self) -> int {\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    var p = P { x: 1 }\n    (mut p).done()\n}\n",
    );
}

/// The Tier-2 builtin mutators declare `mut self` (#6): a bare
/// `xs.push(v)` gets the machine-applicable `(mut …)` fix-it.
#[test]
fn e0804_builtin_list_push_bare_receiver() {
    snap_one(
        "e0804_list_push_bare",
        "fn main() -> !int {\n    var xs = List[int]()\n    xs.push(1)\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0805 -----

/// `bool as int` — no truthiness bridge.
#[test]
fn e0805_bool_to_int() {
    snap_one(
        "e0805_bool_to_int",
        "fn main() -> !int {\n    let b = true\n    let n = b as int\n    n\n}\n",
    );
}

/// `str as int` — parsing is a function, not a cast.
#[test]
fn e0805_str_to_int() {
    snap_one(
        "e0805_str_to_int",
        "fn main() -> !int {\n    let s = \"5\"\n    let n = s as int\n    n\n}\n",
    );
}

/// wolf-lang#269 (#263): `to_int`'s signature, in the mismatch that shows it —
/// `int ! {parse}` is what a `str` binding is offered.
#[test]
fn e0401_to_int_row_in_the_mismatch() {
    snap_one(
        "e0401_to_int_row",
        "fn main() -> !int {\n    let n: str = \"5\".to_int()\n    0\n}\n",
    );
}

// ---------------------------------------------------------- E0807 -----

/// The method exists, but its trait was never imported in this file.
#[test]
fn e0807_out_of_scope_trait() {
    insta::assert_snapshot!(
        "e0807_out_of_scope",
        render_types(&[
            (
                &["fmt"],
                "f.lu",
                "/// Rendering.\npub trait Show {\n    fn show(self) -> str\n}\n\
                 /// A width hint.\npub fn width() -> int {\n    4\n}\n",
            ),
            (
                &[],
                "p.lu",
                "use fmt.Show\n\n/// A point.\npub struct P {\n    pub x: int,\n}\n\n\
                 impl Show for P {\n    fn show(self) -> str {\n        \"p\"\n    }\n}\n",
            ),
            (
                &[],
                "main.lu",
                "fn main() -> !int {\n    let p = P { x: 1 }\n    print(p.show())\n    0\n}\n",
            ),
        ])
    );
}

// ---------------------------------------------------------- E0403 -----

/// No method anywhere — with the receiver's own offerings suggested.
#[test]
fn e0403_unknown_method_typo() {
    snap_one(
        "e0403_unknown_method",
        "struct P {\n    x: int,\n}\n\n\
         impl P {\n    fn dist(self) -> int {\n        self.x\n    }\n}\n\n\
         fn main() -> !int {\n    let p = P { x: 1 }\n    p.dost()\n}\n",
    );
}

// ---------------------------------------------------------- E0004 -----

/// `1.e5` parses as member access; the fix writes the fraction out.
#[test]
fn e0004_float_exponent_member() {
    snap_one(
        "e0004_float_exponent",
        "fn main() -> !int {\n    let x = 1.e5\n    let _ = x\n    0\n}\n",
    );
}

#[test]
fn e0810_dyn_cast_of_a_temporary() {
    // `de9b737` (the storage rule): the pair's data half points AT the
    // operand, so a temporary — here a struct literal — has no home
    // and the cast refuses, naming the fix (bind it first).
    snap_one(
        "e0810_dyn_cast_of_a_temporary",
        "trait Draw {\n    fn draw(self) -> str\n}\n\
         struct Dot { x: int }\n\
         impl Draw for Dot { fn draw(self) -> str { \"dot\" } }\n\
         fn render(d: dyn Draw) -> str { d.draw() }\n\
         fn main() -> !int {\n    \
             let s = render(Dot { x: 7 } as dyn Draw)\n    \
             print(\"{s}\")\n    \
             0\n\
         }\n",
    );
}

#[test]
fn e0811_dyn_cast_without_an_impl() {
    // `de9b737`: the vtable is built FROM the coherence-unique impl; a type
    // with no impl of the trait has nothing to erase behind.
    snap_one(
        "e0811_dyn_cast_without_an_impl",
        "trait Draw {\n    fn draw(self) -> str\n}\n\
         struct Dot { x: int }\n\
         fn main() -> !int {\n    \
             let d = Dot { x: 7 }\n    \
             let o = d as dyn Draw\n    \
             print(\"{o.draw()}\")\n    \
             0\n\
         }\n",
    );
}

// ---------------------------------------------------------- E1307 -----

#[test]
fn e1307_volatile_pointee_not_one_access() {
    // wolf-lang#564 (`[mem.unsafe.volatile.1]`): a volatile access names exactly
    // one machine access, so the pointee is one of the eight fixed-width
    // integers or `byte`. `*bool` (a restricted value set) and `*int`
    // (the platform integer, not a width) are each E1307 on the method.
    snap_one(
        "e1307_volatile_pointee",
        "fn flag(p: *bool) -> bool {\n    \
             // # Safety: the caller passes a live `*bool`.\n    \
             unsafe { p.read_volatile() }\n\
         }\n\
         fn poke(p: *int) {\n    \
             // # Safety: the caller passes a live `*int`.\n    \
             unsafe { p.write_volatile(7) }\n\
         }\n\
         fn main() -> !int { 0 }\n",
    );
}

// ---------------------------------------------------------- E1308 -----

#[test]
fn e1308_atomic_pointee_not_a_fixed_width_integer() {
    // wolf-lang#593 (`[conc.mm.atomic.raw.1]`): an atomic operation is one
    // indivisible operation with integer arithmetic, so the pointee is
    // one of the eight fixed-width integers. `*int` (the platform
    // integer) and `*byte` (no arithmetic) are each E1308 on the method.
    snap_one(
        "e1308_atomic_pointee",
        "fn count(p: *int) -> int {\n    \
             // # Safety: the caller passes a live `*int`.\n    \
             unsafe { p.atomic_add(1, Order.seq_cst) }\n\
         }\n\
         fn flag(p: *byte) -> byte {\n    \
             // # Safety: the caller passes a live `*byte`.\n    \
             unsafe { p.atomic_load(Order.acquire) }\n\
         }\n\
         fn main() -> !int { 0 }\n",
    );
}

// ---------------------------------------------------------- E1309 -----

#[test]
fn e1309_order_not_admitted() {
    // wolf-lang#593 (`[conc.mm.atomic.raw.2]`, `[conc.mm.fence]`): a load with a
    // release order, a CAS whose failure order is stronger than its
    // success order, a relaxed fence, and an order that is not a mark.
    snap_one(
        "e1309_order_not_admitted",
        "fn f(p: *u64) -> u64 {\n    \
             // # Safety: the caller passes a live, aligned `*u64`.\n    \
             unsafe {\n        \
                 let a = p.atomic_load(Order.release)\n        \
                 let b = p.atomic_cas(0, 1, Order.release, Order.acquire)\n        \
                 fence(Order.relaxed)\n        \
                 p.atomic_swap(a, Order.sequential)\n    \
             }\n\
         }\n\
         fn main() -> !int { 0 }\n",
    );
}

#[test]
fn e0403_selected_function_points_to_the_declaration() {
    let diagnostic = render_types(&[
        (
            &["clock"],
            "local.lu",
            "/// Return the local reading.\npub fn local(n: int) -> int { adjust(n) }\nfn adjust(n: int) -> int { n + 1 }\n",
        ),
        (
            &[],
            "main.lu",
            "use clock.local as civil\nfn main() { civil.read(7) }\n",
        ),
    ]);
    insta::assert_snapshot!("e0403_selected_function", diagnostic);
}
