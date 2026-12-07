//! Instantiating a generic wrapper does not widen Map's closed key set.
use std::process::Command;

fn reject(source: &str) {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("main.lu");
    std::fs::write(&entry, source).unwrap();
    for machine in ["--checked", "--native", "--release"] {
        let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
            .args(["conform-run", "--json", machine])
            .arg(&entry)
            .output()
            .unwrap();
        assert!(out.status.success(), "{machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rec["phase_reached"], "typecheck", "{machine}: {rec}");
        assert_eq!(rec["verdict"], "fail(E0418)", "{machine}: {rec}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
        .args(["build", "--release", "--one-unit", "--deny-warnings"])
        .arg(&entry)
        .arg("-o")
        .arg(dir.path().join("program"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("error[E0418]"), "{out:?}");
    assert!(!dir.path().join("program").exists());
}

#[test]
fn direct_float_key_is_rejected() {
    reject("fn main() { var m = Map[f64, bool]() }");
}

#[test]
fn wrapped_float_key_is_rejected() {
    reject(concat!(
        "struct Wrapped[K] { entries: Map[K, bool] }\n",
        "fn fresh[K]() -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
        "fn insert[K](mut s: Wrapped[K], k: K) { s.entries[k] = true }\n",
        "fn main() { var s: Wrapped[f64] = fresh(); insert(mut s, 1.5); print(\"{s.entries.len}\") }\n",
    ));
}

#[test]
fn wrapped_eq_only_key_is_rejected() {
    reject(concat!(
        "trait Eq { fn eq(self, other: Self) -> bool }\n",
        "struct Key { id: int }\n",
        "impl Eq for Key { fn eq(self, other: Self) -> bool { self.id == other.id } }\n",
        "struct Wrapped[K] { entries: Map[K, bool] }\n",
        "fn fresh[K]() -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
        "fn main() { var s: Wrapped[Key] = fresh(); print(\"{s.entries.len}\") }\n",
    ));
}

#[test]
fn nested_wrapped_key_signature_is_rejected() {
    reject(concat!(
        "struct Wrapped[K] { entries: Map[K, bool] }\n",
        "struct Outer[T] { inner: List[Wrapped[T]] }\n",
        "fn unused(s: Outer[f64]) {}\n",
        "fn main() {}\n",
    ));
}

#[test]
fn inferred_wrapped_key_is_rejected() {
    reject(concat!(
        "struct Wrapped[K] { entries: Map[K, bool] }\n",
        "fn fresh[K](k: K) -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
        "fn main() { let s = fresh(1.5); print(\"{s.entries.len}\") }\n",
    ));
}

#[test]
fn erased_map_constructor_key_is_rejected() {
    reject(concat!(
        "fn size[K](k: K) -> int { let m = Map[K, bool](); m.len }\n",
        "fn main() { print(\"{size(1.5)}\") }\n",
    ));
}
