//! Instantiating a generic wrapper does not widen Map's closed key set.
use std::path::PathBuf;
use std::process::Command;

fn fixture(case: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("generic_map_keys")
        .join(case);
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("main.lu");
    std::fs::write(&entry, source).unwrap();
    entry
}

fn reject(case: &str, source: &str) {
    let entry = fixture(case, source);
    // Run every machine before asserting, so a red records all three answers.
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
    let program = entry.with_file_name("program");
    let _ = std::fs::remove_file(&program);
    let build = Command::new(env!("CARGO_BIN_EXE_wolf"))
        .args(["build", "--release", "--one-unit", "--deny-warnings"])
        .arg(&entry)
        .arg("-o")
        .arg(&program)
        .output()
        .unwrap();
    eprintln!("{case} release build: {build:?}");
    for (machine, out) in runs {
        assert!(out.status.success(), "{machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rec["phase_reached"], "typecheck", "{machine}: {rec}");
        assert_eq!(rec["verdict"], "fail(E0418)", "{machine}: {rec}");
    }
    assert_eq!(build.status.code(), Some(2), "{build:?}");
    assert!(
        String::from_utf8_lossy(&build.stderr).contains("error[E0418]"),
        "{build:?}"
    );
    assert!(!program.exists());
}

#[test]
fn direct_float_key_is_rejected() {
    reject("direct_float", "fn main() { var m = Map[f64, bool]() }");
}

#[test]
fn wrapped_float_key_is_rejected() {
    reject(
        "wrapped_float",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "fn fresh[K]() -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
            "fn insert[K](mut s: Wrapped[K], k: K) { s.entries[k] = true }\n",
            "fn main() { var s: Wrapped[f64] = fresh(); insert(mut s, 1.5); print(\"{s.entries.len}\") }\n",
        ),
    );
}

#[test]
fn wrapped_eq_only_key_is_rejected() {
    reject(
        "wrapped_eq_only",
        concat!(
            "trait Eq { fn eq(self, other: Self) -> bool }\n",
            "struct Key { id: int }\n",
            "impl Eq for Key { fn eq(self, other: Self) -> bool { self.id == other.id } }\n",
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "fn fresh[K]() -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
            "fn main() { var s: Wrapped[Key] = fresh(); print(\"{s.entries.len}\") }\n",
        ),
    );
}

#[test]
fn nested_wrapped_key_signature_is_rejected() {
    reject(
        "nested_signature",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "struct Outer[T] { inner: List[Wrapped[T]] }\n",
            "fn unused(s: Outer[f64]) {}\n",
            "fn main() {}\n",
        ),
    );
}

#[test]
fn inferred_wrapped_key_is_rejected() {
    reject(
        "inferred_wrapper",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "fn fresh[K](k: K) -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
            "fn main() { let s = fresh(1.5); print(\"{s.entries.len}\") }\n",
        ),
    );
}

#[test]
fn erased_map_constructor_key_is_rejected() {
    reject(
        "erased_constructor",
        concat!(
            "fn size[K](k: K) -> int { let m = Map[K, bool](); m.len }\n",
            "fn main() { print(\"{size(1.5)}\") }\n",
        ),
    );
}

#[test]
fn transitive_erased_map_key_is_rejected() {
    reject(
        "transitive_constructor",
        concat!(
            "fn size[K](k: K) -> int { let m = Map[K, bool](); m.len }\n",
            "fn outer[T](t: T) -> int { size(t) }\n",
            "fn main() { print(\"{outer(1.5)}\") }\n",
        ),
    );
}

#[test]
fn all_four_wrapped_keys_and_unconstrained_payloads_stay_valid() {
    assert!(
        Command::new(env!("CARGO"))
            .args(["build", "--locked", "-p", "wolf_rt"])
            .status()
            .unwrap()
            .success()
    );
    let entry = fixture(
        "admitted_keys",
        concat!(
            "struct Wrapped[K] { entries: Map[K, bool] }\n",
            "struct Data[T] { value: T }\n",
            "fn fresh[K]() -> Wrapped[K] { Wrapped { entries: Map[K, bool]() } }\n",
            "fn size[K](k: K) -> int { let m = Map[K, bool](); m.len }\n",
            "fn outer[T](t: T) -> int { size(t) }\n",
            "fn main() {\n",
            "let a: Wrapped[str] = fresh()\n",
            "let b: Wrapped[int] = fresh()\n",
            "let c: Wrapped[char] = fresh()\n",
            "let d: Wrapped[bool] = fresh()\n",
            "let payload = Data { value: 1.5 }\n",
            "print(\"{a.entries.len + b.entries.len + c.entries.len + d.entries.len}\")\n",
            "print(\"{outer(\"a\") + outer(1 as int) + outer('x') + outer(true)}\")\n",
            "print(\"{payload.value}\")\n",
            "}\n",
        ),
    );
    for machine in ["--checked", "--native", "--release"] {
        let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
            .args(["conform-run", "--json", machine])
            .arg(&entry)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if machine == "--release" && stderr.contains("this host cannot run the release tier") {
            assert!(!stderr.contains(": ICE:"), "{stderr}");
            eprintln!("SKIP: release backend is not implemented for this host: {stderr}");
            continue;
        }
        assert!(out.status.success(), "{machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rec["verdict"], "exit(0)", "{machine}: {rec}");
        assert_eq!(rec["stdout_inline"], "0\n0\n1.5\n", "{machine}: {rec}");
    }
}

fn accepts(case: &str, source: &str) {
    assert!(
        Command::new(env!("CARGO"))
            .args(["build", "--locked", "-p", "wolf_rt"])
            .status()
            .unwrap()
            .success()
    );
    let entry = fixture(case, source);
    for machine in ["--checked", "--native", "--release"] {
        let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
            .args(["conform-run", "--json", machine])
            .arg(&entry)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if machine == "--release" && stderr.contains("this host cannot run the release tier") {
            eprintln!("SKIP: release backend is not implemented for this host: {stderr}");
            continue;
        }
        assert!(out.status.success(), "{machine}: {out:?}");
        let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rec["verdict"], "exit(0)", "{machine}: {rec}");
        assert_eq!(rec["stdout_inline"], "true\n", "{machine}: {rec}");
    }
}

macro_rules! trait_key_row {
    ($name:ident, $check:ident, $directory:literal) => {
        #[test]
        fn $name() {
            $check(
                stringify!($name),
                include_str!(concat!(
                    "../../../corpus/",
                    $directory,
                    "/",
                    stringify!($name),
                    ".lu"
                )),
            );
        }
    };
}
trait_key_row!(map_trait_default_operator, reject, "typecheck");
trait_key_row!(map_trait_default_qualified, reject, "typecheck");
trait_key_row!(map_trait_override_operator, accepts, "memory");
trait_key_row!(map_trait_override_qualified, accepts, "memory");
trait_key_row!(map_trait_default_operator_deferred, reject, "typecheck");
trait_key_row!(map_trait_default_qualified_deferred, reject, "typecheck");
trait_key_row!(map_trait_override_operator_deferred, accepts, "memory");
trait_key_row!(map_trait_override_qualified_deferred, accepts, "memory");
trait_key_row!(map_trait_default_method, reject, "typecheck");
trait_key_row!(map_trait_override_method, accepts, "memory");
trait_key_row!(map_trait_default_method_deferred, reject, "typecheck");
trait_key_row!(map_trait_override_method_deferred, accepts, "memory");
trait_key_row!(map_trait_default_dyn, reject, "typecheck");
trait_key_row!(map_trait_override_dyn, accepts, "memory");
