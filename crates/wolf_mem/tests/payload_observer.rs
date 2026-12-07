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

#[test]
fn checked_slice_materialization() {
    let source = "fn main() {\nvar xs = [1, 2, 3, 4]\nlet result = xs[1..3]\nxs[1] = 9\nprint(\"{result[0]} {result.len} {xs[1]}\")\n}\n";
    let measured = run(source, "2 2 9\n");
    assert_eq!(measured.counts.allocations, 2, "{measured:?}");
    assert_eq!(measured.counts.copy_calls, 2, "{measured:?}");
    assert_eq!(measured.counts.copied_elements, 4, "{measured:?}");
}

#[test]
fn checked_pairs_materialization() {
    let source = "fn main() {\nvar m = Map[int, int]()\nm[0] = 1\nm[1] = 2\nm[2] = 3\nm[3] = 4\nlet result = m.pairs()\nm[0] = 7\nprint(\"{result[0].1} {result.len}\")\n}\n";
    let measured = run(source, "1 4\n");
    assert_eq!(
        measured.counts.allocations, 5,
        "list backing plus four tuple buffers: {measured:?}"
    );
    assert_eq!(measured.counts.copy_calls, 1, "{measured:?}");
    assert_eq!(measured.counts.copied_elements, 4, "{measured:?}");
}

#[test]
fn checked_dyn_materialization() {
    let source = "trait Read { fn get(self) -> int }\nstruct Dot { x: int }\nimpl Read for Dot { fn get(self) -> int { self.x } }\nfn main() {\nlet dot = Dot { x: 7 }\nlet result = dot as dyn Read\nprint(\"{result.get()}\")\n}\n";
    let measured = run(source, "7\n");
    assert_eq!(
        measured.counts.allocations, 2,
        "referent fields and boxed value: {measured:?}"
    );
}

fn row_source(n: i64, repeats: i64, copying: bool) -> String {
    let receiver = if copying { "owned" } else { "row" };
    let copy = if copying {
        "var owned = copy row\nowned.data[0] = 7\n"
    } else {
        ""
    };
    format!(
        "struct Row {{ data: List[int] }}\nfn measured(row: Row) -> int {{\n{copy}var total = 0\nfor repeat in 0..{repeats} {{ for i in 0..{n} {{ total += {receiver}.data[i] }} }}\ntotal\n}}\nfn main() {{\nvar values = List[int]()\nfor i in 0..{n} {{ (mut values).push(i) }}\nlet rows = [Row {{ data: values }}]\nlet result = measured(rows[0])\nprint(\"{{result}} {{rows[0].data[0]}} {{rows.len}}\")\n}}\n"
    )
}

#[test]
fn checked_row_read_baseline() {
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            let expected = repeats * n * (n - 1) / 2;
            let measured = run(&row_source(n, repeats, false), &format!("{expected} 0 1\n"));
            // This is the existing ordinary-read baseline, not an implemented
            // explicit borrow. Report its real representation costs unchanged.
            eprintln!(
                "PAYLOAD checked-row copy=false n={n} repeats={repeats} observation={measured:?}"
            );
        }
    }
}

#[test]
fn checked_row_copy_control() {
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            let expected = repeats * (n * (n - 1) / 2 + 7);
            let measured = run(&row_source(n, repeats, true), &format!("{expected} 0 1\n"));
            assert!(measured.counts.allocations >= 2, "{measured:?}");
            assert!(measured.counts.copy_calls > 0, "{measured:?}");
            assert!(measured.counts.copied_elements >= n as u64, "{measured:?}");
            eprintln!(
                "PAYLOAD checked-row copy=true n={n} repeats={repeats} observation={measured:?}"
            );
        }
    }
}

fn excluded(source: &str, stdout: &str, surface: &str) {
    // Exclusion is a measurement boundary, not a language refusal. First prove
    // the same accepted program still runs normally and produces its result.
    let mut loader = MemoryLoader::new("payload-coverage");
    loader.add_file(&[], "main.lu", source);
    let resolved = resolve_package_with(&mut loader, &AliasTable::default(), true).unwrap();
    assert!(
        resolved
            .diagnostics
            .iter()
            .all(|d| d.severity != wolf_diag::Severity::Error)
    );
    let tc = typecheck_package_with(&resolved.package, true);
    assert!(!tc.has_errors(), "{:?}", tc.diagnostics);
    assert!(tc.not_yet.is_empty(), "{:?}", tc.not_yet);
    let plain = ubcheck::run_checked(&resolved.package, &tc, Budget::default()).unwrap();
    assert!(
        matches!(plain.verdict, Verdict::Exit(0)),
        "{:?}",
        plain.verdict
    );
    assert_eq!(plain.stdout, stdout);
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(source, stdout)))
        .expect_err("an excluded surface must not return a usable observation");
    let message = failed
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failed.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        message.contains("unobserved payload surface") && message.contains(surface),
        "wrong refusal for {surface}: {message}"
    );
}

#[test]
fn checked_excluded_string_materializer_is_not_zero() {
    excluded(
        "fn main() {\nlet text = \"data\"\nlet result = text.upper()\nprint(\"{result}\")\n}\n",
        "DATA\n",
        "upper",
    );
}

#[test]
fn checked_excluded_io_materializer_is_not_zero() {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("payload-coverage-io-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("input.txt");
    std::fs::write(&path, "data").unwrap();
    let source = format!(
        "fn main() {{\nlet result = fs_read_text({path:?}) else \"missing\"\nprint(\"{{result}}\")\n}}\n"
    );
    excluded(&source, "data\n", "fs_read_text");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn checked_task_stack_is_not_zero() {
    excluded(
        "fn work() -> int { let xs = [1, 2, 3, 4]; xs.len }\nfn measured() -> int {\nlet w = spawn proc work()\nw.join() else 0\n}\nfn main() {\nlet result = measured()\nprint(\"{result}\")\n}\n",
        "4\n",
        "spawn-proc",
    );
}
