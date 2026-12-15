//! wolf-lang#1416: resolving one large file costs work in proportion to the
//! file, in every part of the resolve rung.
//!
//! Counted work, not time: `ResolveWork`'s counters over generated one-file
//! programs at three doubling sizes. A part whose work is linear in the file
//! grows 2 times per doubling (the fixed share of `main` and the shared
//! callee only lowers the ratio); every counter may grow at most 2.25 times.
//! A part that costs functions × file fails its row by name.

use wolf_diag::Severity;
use wolf_sema::{AliasTable, MemoryLoader, ResolveWork, resolve_package_with};

/// Function counts of each row: s, 2s and 4s.
const SIZES: [usize; 3] = [100, 200, 400];

/// The mask every generated sum is reduced by.
const M: u32 = 1_048_575;

/// `mix`: the shared callee, called once in every loop.
const MIX: &str = "fn mix(mut dst: List[int], x: int) -> int {
    var h = x & 1023
    var r = 0
    while r < 3 {
        h = (h * 31 + dst[(h + 1) & 3] + r) & 1048575
        dst[(h + 2) & 3] = (dst[(h + 3) & 3] + h) & 1023
        r = r + 1
    }
    h
}

";

/// `main`'s opening: the two lists every call passes along.
const MAIN_HEAD: &str = "fn main() -> !int {
    var src = List[int]()
    var k = 0
    while k < 8 {
        (mut src).push(k * 3 + 1)
        k = k + 1
    }
    var scratch = List[int]()
    (mut scratch).push(1)
    (mut scratch).push(2)
    var sink = 0
";

const MAIN_TAIL: &str = "    print(\"sink {sink}\")
    0
}
";

/// Four statements over `acc`, `i` and `src`; `k` keeps bodies distinct.
fn lines(k: usize) -> String {
    let mut s = String::new();
    for j in 0..4 {
        s += &format!(
            "        acc = (acc * {} + src[(i + {}) & 7] + {}) & {M}\n",
            (k * 7 + j * 13) % 29 + 3,
            (k + j) % 8,
            (k * 31 + j * 17) % 1000 + 1
        );
    }
    s
}

/// Row S7, flat: `n` functions, each a loop around a call to `mix`, called
/// from groups of 50 so `main` stays small (the shape of the optimizer's
/// row S1, in one source file).
fn flat(n: usize) -> String {
    let mut s = String::from(MIX);
    for k in 0..n {
        s += &format!(
            "fn probe_{k:05}(src: List[int], mut scratch: List[int], n: int) -> int {{
    var acc = {}
    var i = 0
    while i < n {{
        let a = src[0]
        let side = mix(mut scratch, i + {})
        let b = src[1]
        acc = (acc + a * 3 + b + side) & {M}
{}        i = i + 1
    }}
    acc
}}

",
            k % 1000,
            k % 1000,
            lines(k)
        );
    }
    let groups = n.div_ceil(50);
    for g in 0..groups {
        s += &format!(
            "fn group_{g:04}(src: List[int], mut scratch: List[int]) -> int {{\n    var sink = {g}\n"
        );
        for k in g * 50..n.min(g * 50 + 50) {
            s += &format!("    sink = (sink + probe_{k:05}(src, mut scratch, 2)) & {M}\n");
        }
        s += "    sink\n}\n\n";
    }
    s += MAIN_HEAD;
    for g in 0..groups {
        s += &format!("    sink = (sink + group_{g:04}(src, mut scratch)) & {M}\n");
    }
    s + MAIN_TAIL
}

/// A chain of `n` functions, each a loop around a call to `mix` and then a
/// call to the next link, each defined before the one it calls.
fn chain(n: usize) -> String {
    let mut s = String::from(MIX);
    for k in 0..n {
        s += &format!(
            "fn c_{k:05}(src: List[int], mut scratch: List[int], n: int) -> int {{
    var acc = {}
    var i = 0
    while i < n {{
        let side = mix(mut scratch, i + {})
        acc = (acc + side) & {M}
{}        i = i + 1
    }}
",
            k % 1000,
            k % 1000,
            lines(k)
        );
        if k + 1 < n {
            s += &format!(
                "    acc = (acc + c_{:05}(src, mut scratch, n)) & {M}\n",
                k + 1
            );
        }
        s += "    acc\n}\n\n";
    }
    s += MAIN_HEAD;
    s += &format!("    sink = (sink + c_00000(src, mut scratch, 2)) & {M}\n");
    s + MAIN_TAIL
}

/// `n` enums interleaved with `n` functions that each bind four names and
/// call the one before: the shape whose binder names once walked the whole
/// module (wolf-lang#1255). No binder spells a variant.
fn enums(n: usize) -> String {
    let mut s = String::new();
    for k in 0..n {
        s += &format!("enum E{k} {{ A{k}, B{k}, C{k} }}\n\n");
        let first = if k == 0 {
            "x".to_string()
        } else {
            format!("step_{}(x)", k - 1)
        };
        s += &format!(
            "fn step_{k}(x: int) -> int {{
    let v0 = ({first} + {k}) & {M}
    let v1 = v0 + 1
    let v2 = v1 + 1
    let v3 = v2 + 1
    v3
}}

"
        );
    }
    s += &format!(
        "fn main() -> !int {{\n    let t = step_{}(0)\n    t - t\n}}\n",
        n - 1
    );
    s
}

/// Resolve `src` as the one file of a package: its counted work. The
/// program must resolve without a diagnostic, so every row measures the
/// path a clean file takes.
fn resolve(row: &str, n: usize, src: &str) -> ResolveWork {
    let mut ml = MemoryLoader::new("rows");
    ml.add_file(&[], "main.lu", src);
    let res = resolve_package_with(&mut ml, &AliasTable::default(), true).expect("root loads");
    let errors = res
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    assert!(
        res.diagnostics.is_empty(),
        "{row} at {n} functions resolves clean ({errors} errors): {:#?}",
        res.diagnostics
    );
    res.work
}

/// The row's work at each of [`SIZES`]; fails naming every counter that
/// grows more than 2.25 times from one size to the next.
fn linear_row(row: &str, program: fn(usize) -> String) -> [ResolveWork; 3] {
    let work = SIZES.map(|n| resolve(row, n, &program(n)));
    for (n, w) in SIZES.iter().zip(&work) {
        println!("{row} at {n} functions: {w}");
    }
    let mut over = Vec::new();
    for (sizes, pair) in SIZES.windows(2).zip(work.windows(2)) {
        let (small, large) = (pair[0].counters(), pair[1].counters());
        for ((name, a), (_, b)) in small.into_iter().zip(large) {
            if 4 * b > 9 * a {
                over.push(format!(
                    "{name}: {a} at {} functions, {b} at {} ({:.2}x)",
                    sizes[0],
                    sizes[1],
                    b as f64 / a as f64
                ));
            }
        }
    }
    assert!(
        over.is_empty(),
        "{row}: resolving one file grows faster than the file (at most 2.25x per doubling):\n  {}\n\
         at {} functions: {}",
        over.join("\n  "),
        SIZES[2],
        work[2]
    );
    work
}

#[test]
fn a_flat_file_resolves_in_work_linear_in_its_functions() {
    let work = linear_row("flat", flat);
    let w = work[0];
    assert!(
        w.resolver_nodes > 0 && w.item_steps > 0 && w.letcheck_nodes > 0 && w.wave_nodes > 0,
        "the row reaches every part it measures: {w}"
    );
}

#[test]
fn a_call_chain_resolves_in_work_linear_in_its_links() {
    let work = linear_row("chain", chain);
    let w = work[0];
    assert!(
        w.item_steps > 0,
        "every link's calls look their callee up: {w}"
    );
}

#[test]
fn enums_beside_functions_resolve_in_linear_work() {
    let work = linear_row("enums", enums);
    let w = work[0];
    assert!(
        w.variant_items > 0 && w.item_steps > 0,
        "the binder names ask the module's variant names, and each call looks its callee up: {w}"
    );
}
