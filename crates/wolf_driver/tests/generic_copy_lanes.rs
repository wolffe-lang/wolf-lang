//! Generic fields use their instantiated types when making an owned copy.
use std::path::PathBuf;
use std::process::Command;

fn check(case: &str, source: &str, expected: &str) {
    static RUNTIME: std::sync::Once = std::sync::Once::new();
    RUNTIME.call_once(|| {
        assert!(
            Command::new(env!("CARGO"))
                .args(["build", "--locked", "-p", "wolf_rt"])
                .status()
                .unwrap()
                .success()
        );
    });
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("generic_copy")
        .join(case);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("main.lu");
    std::fs::write(&entry, source).unwrap();
    let runs: Vec<_> = ["--checked", "--native", "--release"]
        .into_iter()
        .map(|machine| {
            let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
                .args(["conform-run", "--json", machine])
                .arg(&entry)
                .output()
                .unwrap();
            eprintln!("{case} {machine}: {out:?}");
            (machine, out)
        })
        .collect();
    let program = dir.join("program");
    let _ = std::fs::remove_file(&program);
    let build = Command::new(env!("CARGO_BIN_EXE_wolf"))
        .args(["build", "--release", "--one-unit", "--deny-warnings"])
        .arg(&entry)
        .arg("-o")
        .arg(&program)
        .output()
        .unwrap();
    eprintln!("{case} release build: {build:?}");
    let execution = build
        .status
        .success()
        .then(|| Command::new(&program).output().unwrap());
    for (machine, out) in runs {
        if machine == "--release" && release_unavailable(&out) {
            continue;
        }
        assert!(out.status.success(), "{machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rec["phase_reached"], "run", "{machine}: {rec}");
        assert_eq!(rec["verdict"], "exit(0)", "{machine}: {rec}");
        assert_eq!(rec["stdout_inline"], expected, "{machine}: {rec}");
    }
    if release_unavailable(&build) {
        return;
    }
    assert!(build.status.success(), "{build:?}");
    let execution = execution.unwrap();
    assert!(execution.status.success(), "{execution:?}");
    assert_eq!(String::from_utf8(execution.stdout).unwrap(), expected);
    assert!(execution.stderr.is_empty());
}

#[test]
fn generic_map_copy_runs() {
    check(
        "map",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "fn duplicate[K](s: Wrapped[K]) -> Wrapped[K] { copy s }\n",
            "fn main() {\n",
            "var s: Wrapped[str] = Wrapped { entries: Map[str, bool]() }\n",
            "s.entries[\"a\"] = true\n",
            "let copied = duplicate(s)\n",
            "print(\"{copied.entries.len}\")\n",
            "}\n",
        ),
        "1\n",
    );
}

#[test]
fn generic_map_copy_is_independent() {
    check(
        "map_independent",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "fn duplicate[K](s: Wrapped[K]) -> Wrapped[K] { copy s }\n",
            "fn main() {\n",
            "var s: Wrapped[str] = Wrapped { entries: Map[str, bool]() }\n",
            "s.entries[\"a\"] = true\n",
            "var copied = duplicate(s)\n",
            "copied.entries[\"b\"] = true\n",
            "copied.entries[\"a\"] = false\n",
            "let original = s.entries[\"a\"] else false\n",
            "let updated = copied.entries[\"a\"] else true\n",
            "print(\"{s.entries.len} {copied.entries.len} {original} {updated}\")\n",
            "}\n",
        ),
        "1 2 true false\n",
    );
}

#[test]
fn generic_nested_list_copy_is_independent() {
    check(
        "nested_list",
        concat!(
            "struct Wrapped[T] { values: List[T] }\n",
            "fn duplicate[T](s: Wrapped[T]) -> Wrapped[T] { copy s }\n",
            "fn main() {\n",
            "var s: Wrapped[List[int]] = Wrapped { values: [[1 as int]] }\n",
            "var copied = duplicate(s)\n",
            "copied.values[0][0] = 9\n",
            "print(\"{s.values[0][0]} {copied.values[0][0]}\")\n",
            "}\n",
        ),
        "1 9\n",
    );
}

#[test]
fn generic_map_value_copy_is_independent() {
    check(
        "map_value",
        concat!(
            "struct Wrapped[T] { entries: Map[str, T] }\n",
            "fn duplicate[T](s: Wrapped[T]) -> Wrapped[T] { copy s }\n",
            "fn main() {\n",
            "var s: Wrapped[List[int]] = Wrapped { entries: Map[str, List[int]]() }\n",
            "s.entries[\"a\"] = [1 as int]\n",
            "var copied = duplicate(s)\n",
            "var xs = copied.entries[\"a\"] else []\n",
            "xs[0] = 9\n",
            "let original = s.entries[\"a\"] else []\n",
            "print(\"{original[0]} {xs[0]}\")\n",
            "}\n",
        ),
        "1 9\n",
    );
}

#[test]
fn plain_map_copy_remains_independent() {
    check(
        "plain",
        concat!(
            "struct Plain { entries: Map[str, bool] }\n",
            "fn duplicate(s: Plain) -> Plain { copy s }\n",
            "fn main() {\n",
            "var s = Plain { entries: Map[str, bool]() }\n",
            "s.entries[\"a\"] = true\n",
            "var copied = duplicate(s)\n",
            "copied.entries[\"b\"] = true\n",
            "copied.entries[\"a\"] = false\n",
            "let original = s.entries[\"a\"] else false\n",
            "let updated = copied.entries[\"a\"] else true\n",
            "print(\"{s.entries.len} {copied.entries.len} {original} {updated}\")\n",
            "}\n",
        ),
        "1 2 true false\n",
    );
}

#[test]
fn generic_list_of_enum_copy_is_independent() {
    check(
        "enum_list",
        concat!(
            "enum Box { Full(List[int]), Empty }\n",
            "struct Wrapped[T] { values: List[T] }\n",
            "fn duplicate[T](s: Wrapped[T]) -> Wrapped[T] { copy s }\n",
            "fn main() {\n",
            "let b = Box.Full([1 as int])\n",
            "let s: Wrapped[Box] = Wrapped { values: [b] }\n",
            "let copied = duplicate(s)\n",
            "match copied.values[0] { Full(xs) => { xs[0] = 9 }, Empty => {} }\n",
            "match s.values[0] { Full(xs) => print(\"{xs[0]}\"), Empty => print(\"empty\") }\n",
            "}\n",
        ),
        "1\n",
    );
}

#[test]
fn nested_generic_struct_copy_is_independent() {
    check(
        "nested_struct",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "struct Outer[T] { inner: Wrapped[T] }\n",
            "fn duplicate[T](s: Outer[T]) -> Outer[T] { copy s }\n",
            "fn main() {\n",
            "var s: Outer[str] = Outer { inner: Wrapped { entries: Map[str, bool]() } }\n",
            "s.inner.entries[\"a\"] = true\n",
            "var copied = duplicate(s)\n",
            "copied.inner.entries[\"b\"] = true\n",
            "print(\"{s.inner.entries.len} {copied.inner.entries.len}\")\n",
            "}\n",
        ),
        "1 2\n",
    );
}

#[test]
fn generic_scalar_tuple_copy_runs() {
    check(
        "scalar_tuple",
        concat!(
            "struct Wrapped[T] { pair: (T, int) }\n",
            "fn duplicate[T](s: Wrapped[T]) -> Wrapped[T] { copy s }\n",
            "fn main() {\n",
            "let s: Wrapped[int] = Wrapped { pair: (7 as int, 1 as int) }\n",
            "let copied = duplicate(s)\n",
            "print(\"{s.pair.0} {copied.pair.0}\")\n",
            "}\n",
        ),
        "7 7\n",
    );
}

fn release_unavailable(out: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("this host cannot run the release tier") {
        assert!(!stderr.contains(": ICE:"), "{stderr}");
        eprintln!("SKIP: release backend is not implemented for this host: {stderr}");
        true
    } else {
        false
    }
}

#[test]
fn copied_generic_enums_do_not_share_rebuilds_by_layout() {
    check(
        "enum_layouts",
        concat!(
            "enum Box[T] { Full(T), Empty }\n",
            "struct Wrapped[T] { values: List[T] }\n",
            "fn duplicate[T](s: Wrapped[T]) -> Wrapped[T] { copy s }\n",
            "fn main() {\n",
            "let a: Wrapped[Box[List[int]]] = Wrapped { values: [Box.Full([1 as int])] }\n",
            "var m = Map[str, bool]()\n",
            "m[\"a\"] = true\n",
            "let b: Wrapped[Box[Map[str, bool]]] = Wrapped { values: [Box.Full(m)] }\n",
            "let ca = duplicate(a)\n",
            "let cb = duplicate(b)\n",
            "match ca.values[0] { Full(xs) => { xs[0] = 9 }, Empty => {} }\n",
            "match cb.values[0] { Full(mm) => { mm[\"b\"] = true }, Empty => {} }\n",
            "match a.values[0] { Full(xs) => print(\"{xs[0]}\"), Empty => {} }\n",
            "match b.values[0] { Full(mm) => print(\"{mm.len}\"), Empty => {} }\n",
            "}\n",
        ),
        "1\n1\n",
    );
}
