//! Source-backed checked observation windows, without language counter APIs.
#![cfg(feature = "payload-observe")]

use wolf_mem::payload_observer::{Counts, Measurement, observe_span};
use wolf_mem::ubcheck::{self, Budget, Verdict};
use wolf_sema::{AliasTable, MemoryLoader, resolve_package_with, typecheck_package_with};
use wolf_span::Span;

#[global_allocator]
static PAYLOAD_TEST_ALLOCATOR: wolf_mem::payload_observer::PayloadAllocator =
    wolf_mem::payload_observer::PayloadAllocator;

fn run(source: &str, stdout: &str) -> Measurement {
    let mut loader = MemoryLoader::new("payload-observation");
    loader.add_file(&[], "main.lu", source);
    let resolved = resolve_package_with(&mut loader, &AliasTable::default(), true).unwrap();
    assert!(
        resolved
            .diagnostics
            .iter()
            .all(|d| d.severity != wolf_diag::Severity::Error),
        "input resolves cleanly: {:?}",
        resolved.diagnostics
    );
    let tc = typecheck_package_with(&resolved.package, true);
    assert!(!tc.has_errors(), "{:?}", tc.diagnostics);
    assert!(tc.not_yet.is_empty(), "{:?}", tc.not_yet);
    let memory = wolf_mem::check_package(&resolved.package, &tc);
    assert!(memory.not_yet.is_empty(), "{:?}", memory.not_yet);
    assert!(
        memory
            .diagnostics
            .iter()
            .all(|d| d.severity != wolf_diag::Severity::Error),
        "input passes memory checking: {:?}",
        memory.diagnostics
    );
    let marker = "let result = ";
    assert_eq!(source.matches(marker).count(), 1);
    let lo = source.find(marker).unwrap() + marker.len();
    let rhs = source[lo..].lines().next().unwrap().trim_end();
    let hi = lo + rhs.len();
    assert!(lo < hi, "a nonempty selected expression");
    let span = Span::new(resolved.package.files[0].raw.file, lo as u32, hi as u32);
    let (result, measurement) = observe_span(span, || {
        ubcheck::run_checked(&resolved.package, &tc, Budget::default()).unwrap()
    });
    assert!(
        matches!(result.verdict, Verdict::Exit(0)),
        "{:?}",
        result.verdict
    );
    assert_eq!(result.stdout, stdout);
    assert_eq!(
        measurement.windows, 1,
        "the selected expression must execute exactly once"
    );
    measurement
}

fn source(n: i64, repeats: i64, copying: bool) -> String {
    let body = if copying {
        format!(
            "var ys = copy xs\nys[0] = 7\nvar total = 0\nfor repeat in 0..{repeats} {{ for i in 0..{n} {{ total += ys[i] }} }}\ntotal"
        )
    } else {
        format!(
            "var total = 0\nfor repeat in 0..{repeats} {{ for i in 0..{n} {{ total += xs[i] }} }}\ntotal"
        )
    };
    format!(
        "fn measured(xs: List[int]) -> int {{\n{body}\n}}\nfn main() {{\nvar xs = List[int]()\nfor i in 0..{n} {{ (mut xs).push(i) }}\nlet result = measured(xs)\nprint(\"{{result}} {{xs[0]}} {{xs.len}}\")\n}}\n"
    )
}

#[test]
fn checked_observed_read_baseline() {
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            let expected = repeats * n * (n - 1) / 2;
            let measured = run(&source(n, repeats, false), &format!("{expected} 0 {n}\n"));
            eprintln!(
                "PAYLOAD checked copy=false n={n} repeats={repeats} observation={measured:?}"
            );
            assert_eq!(
                measured.counts,
                Counts::default(),
                "n={n}, repeats={repeats}"
            );
        }
    }
}

#[test]
fn checked_observed_copy_control() {
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            let expected = repeats * (n * (n - 1) / 2 + 7);
            let measured = run(&source(n, repeats, true), &format!("{expected} 0 {n}\n"));
            eprintln!("PAYLOAD checked copy=true n={n} repeats={repeats} observation={measured:?}");
            assert!(measured.counts.allocations > 0, "{measured:?}");
            assert!(measured.counts.copy_calls > 0, "{measured:?}");
            assert!(measured.counts.copied_elements >= n as u64, "{measured:?}");
        }
    }
}

#[test]
fn checked_window_excludes_setup_and_report() {
    let source = r#"fn quiet() -> int { 7 }
    fn main() {
        let x = "outside"
        let y = copy x
        let result = quiet()
        print("{x} {y} {result}")
    }"#;
    let measured = run(source, "outside outside 7\n");
    assert_eq!(measured.counts, Counts::default());
}

#[test]
fn checked_window_covers_nested_calls() {
    let source = r#"fn copied_len(xs: List[int]) -> int {
        let ys = copy xs
        ys.len
    }
    fn outer(xs: List[int]) -> int { copied_len(xs) }
    fn main() {
        let xs = [1, 2, 3, 4]
        let result = outer(xs)
        print("{result} {xs.len}")
    }"#;
    let measured = run(source, "4 4\n");
    assert!(measured.counts.allocations > 0, "{measured:?}");
    assert!(measured.counts.copy_calls > 0, "{measured:?}");
    assert!(measured.counts.copied_elements >= 4, "{measured:?}");
}

#[test]
fn checked_list_literal_allocation() {
    let measured = run(
        "fn main() {\nlet result = [1, 2, 3, 4]\nprint(\"{result[0]} {result[3]}\")\n}\n",
        "1 4\n",
    );
    assert!(measured.counts.allocations > 0, "{measured:?}");
}

#[test]
fn checked_list_push_allocation() {
    let source = "fn build() -> int {\nvar xs = List[int]()\nfor i in 0..64 { (mut xs).push(i) }\nxs.len + xs[63]\n}\nfn main() {\nlet result = build()\nprint(\"{result}\")\n}\n";
    let measured = run(source, "127\n");
    assert!(measured.counts.allocations > 0, "{measured:?}");
}

#[test]
fn checked_list_reserve_allocation() {
    let source = "fn build() -> int {\nvar xs = List[int]()\n(mut xs).reserve(64)\n(mut xs).push(7)\nxs[0]\n}\nfn main() {\nlet result = build()\nprint(\"{result}\")\n}\n";
    let measured = run(source, "7\n");
    assert_eq!(
        measured.counts.allocations, 1,
        "one reserved backing buffer: {measured:?}"
    );
}

#[test]
fn checked_tuple_literal_allocation() {
    let measured = run(
        "fn main() {\nlet result = (1, 2, 3, 4)\nprint(\"{result.0} {result.3}\")\n}\n",
        "1 4\n",
    );
    assert!(measured.counts.allocations > 0, "{measured:?}");
}

#[test]
fn checked_struct_literal_allocation() {
    let measured = run(
        "struct Row { n: int }\nfn main() {\nlet result = Row { n: 7 }\nprint(\"{result.n}\")\n}\n",
        "7\n",
    );
    assert!(measured.counts.allocations > 0, "{measured:?}");
}

#[test]
fn checked_string_literal_allocation() {
    let measured = run(
        "fn main() {\nlet result = \"data\"\nprint(\"{result}\")\n}\n",
        "data\n",
    );
    assert!(
        measured.counts.allocations > 0,
        "the uncharged String still owns bytes: {measured:?}"
    );
}

#[test]
fn checked_pool_reserve_allocation() {
    let source = "fn main() -> !int {\nregion r: pool(int) {\nvar pool = Pool[int]()\nlet result = (mut pool).reserve()\n(mut pool).init(result, 7)\nprint(\"{pool[result]}\")\n0\n}\n}\n";
    let measured = run(source, "7\n");
    assert!(measured.counts.allocations > 0, "{measured:?}");
}
