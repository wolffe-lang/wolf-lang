//! Execute scoped headers on the checked and native machines.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn source(name: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let promoted = root.join("corpus/grammar").join(format!("{name}.lu"));
    std::fs::read_to_string(if promoted.exists() {
        promoted
    } else {
        root.join("spec/pending/binding-headers")
            .join(format!("{name}.lu"))
    })
    .unwrap()
}

fn fixture(name: &str, source: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("binding_headers")
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.lu");
    std::fs::write(&path, source).unwrap();
    path
}

fn observe(path: &Path, flags: &[&str]) -> serde_json::Value {
    let out = Command::new(lane_exit::wolf())
        .args(["conform-run", "--json"])
        .args(flags)
        .arg(path)
        .env("SHELL", "/bin/sh")
        .output()
        .expect("run compiler");
    assert!(
        out.status.success(),
        "{}: {}\n{}",
        path.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("observation JSON")
}

fn runs(name: &str, source: &str, stdout: &str) {
    let path = fixture(name, source);
    let mut machines = vec!["--checked", "--native"];
    if std::env::var_os("WOLF_HEADER_RELEASE").is_some() {
        machines.push("--release");
    } else {
        lane_exit::absent(
            lane_exit::Scope::Part,
            "release-headers",
            &format!("{name} release backend not selected; set WOLF_HEADER_RELEASE to measure it"),
        );
    }
    for machine in machines {
        let rec = observe(&path, &[machine]);
        assert_eq!(rec["verdict"], "exit(0)", "{name} {machine}: {rec}");
        assert_eq!(rec["stdout_inline"], stdout, "{name} {machine}: {rec}");
    }
}

macro_rules! pending {
    ($($name:ident => $stdout:literal),* $(,)?) => {$(
        #[test]
        fn $name() { runs(stringify!($name), &source(stringify!($name)), $stdout); }
    )*};
}

pending!(
    if_let_chain => "3\n10\n22\n",
    if_var => "8\n3\n",
    if_shadow_destructure => "10:7\n7\n",
    if_errors => "6\n90\n6\n70\n",
    while_rebind => "4:4\n3:3\n",
    while_header_jumps => "3:2\n77\n",
);

#[test]
fn header_cleanup_paths() {
    // Shared cells have no native lowering yet. Their drop witness belongs
    // to the checked machine; ordinary defers below run on both machines.
    let shared = fixture(
        "header_shared_cleanup",
        r#"
struct Cfg { n: int }
fn probe(flag: bool) {
    let w = if let held = shared (Cfg { n: 7 }); flag {
        defer print("then")
        held.downgrade()
    } else {
        defer print("else")
        held.downgrade()
    }
    let _ = w.upgrade() else { print("gone"); return }
    print("live")
}
fn alive(w: weak Cfg) -> bool {
    let _ = w.upgrade() else return false
    true
}
fn loop_probe(stop: bool) {
    var w = { let held = shared (Cfg { n: 0 }); held.downgrade() }
    var calls = 0
    while let held = {
        if calls > 0 { print("prior {alive(w)}") }
        shared (Cfg { n: calls })
    }; ({ w = held.downgrade(); calls += 1; calls < 3 }) {
        if calls == 1 { continue }
        if stop { break }
    }
    let _ = w.upgrade() else { print("loop gone {calls}"); return }
    print("loop live")
}
fn main() -> !int {
    probe(true)
    probe(false)
    loop_probe(true)
    loop_probe(false)
    0
}
"#,
    );
    let rec = observe(&shared, &["--checked"]);
    assert_eq!(rec["verdict"], "exit(0)", "{rec}");
    assert_eq!(
        rec["stdout_inline"],
        "then\ngone\nelse\ngone\nprior false\nloop gone 2\nprior false\nprior false\nloop gone 3\n",
        "{rec}"
    );
    runs(
        "header_cleanup_paths",
        r#"
fn next() -> int ! {missing} { missing }
fn leave(error: bool) -> int ! {missing} {
    defer print("function")
    if let n = { defer print("init"); if error { next()? } else { 7 } }; n > 0 {
        defer print("body")
        return n
    }
    0
}
fn main() -> !int {
    var calls = 0
    while let n = { calls += 1; defer print("init {calls}"); calls }; n < 4 {
        defer print("body {n}")
        if n == 1 { continue }
        if n == 2 { break }
    }
    print("done {calls}")
    calls = 0
    while let n = { calls += 1; defer print("test {calls}"); calls }; n < 3 {
        defer print("turn {n}")
        if n == 1 { continue }
    }
    print("done {calls}")
    print("{leave(false) else 90}")
    print("{leave(true) else 90}")
    0
}
"#,
        "init 1\nbody 1\ninit 2\nbody 2\ndone 2\ntest 1\nturn 1\ntest 2\nturn 2\ntest 3\ndone 3\ninit\nbody\nfunction\n7\ninit\nfunction\n90\n",
    );
}

#[test]
fn header_struct_and_handler_init() {
    runs(
        "header_struct_and_handler_init",
        r#"
struct P { x: int }
fn next() -> int ! {missing} { missing }
fn main() -> !int {
    if var p = P { x: next() else 7 }; p.x > 0 {
        p.x += 1
        print("{p.x}")
    }
    0
}
"#,
        "8\n",
    );
}

#[test]
fn header_nested_shadow() {
    runs(
        "header_nested_shadow",
        r#"
fn main() -> !int {
    let n = 7
    if let n = n + 1; n < 0 { print("unexpected") }
    else if let n = n + 2; n == 10 { print("{n}") }
    else { print("unexpected") }
    print("{n}")
    0
}
"#,
        "10\n7\n",
    );
}

#[test]
fn header_no_extra_work() {
    runs(
        "header_no_extra_work",
        r#"
fn next(mut calls: int) -> int { calls += 1; calls }
fn main() -> !int {
    var calls = 0
    var sum = 0
    while let n = next(mut calls); n < 4 {
        if n == 2 { continue }
        sum += n
    }
    print("{calls}:{sum}")
    calls = 0
    sum = 0
    loop {
        let n = next(mut calls)
        if !(n < 4) { break }
        {
            if n == 2 { continue }
            sum += n
        }
    }
    print("{calls}:{sum}")
    0
}
"#,
        "4:4\n4:4\n",
    );
    let prefix = "fn next(n: int) -> List[int] { [n] }\nfn main() -> !int { var n = 0; ";
    let header = format!(
        "{prefix}while let xs = next({{ n += 1; n }}); xs[0] < 3 {{ print(\"{{xs[0]}}\") }}; 0 }}\n"
    );
    let desugared = format!(
        "{prefix}loop {{ let xs = next({{ n += 1; n }}); if !(xs[0] < 3) {{ break }}; {{ print(\"{{xs[0]}}\") }} }}; 0 }}\n"
    );
    let effects = |name: &str, source: &str| {
        let path = fixture(name, source);
        let output = path.with_extension("wir");
        let result = Command::new(lane_exit::wolf())
            .arg("build")
            .arg(&path)
            .args(["--emit=wir", "--no-cache", "-o"])
            .arg(&output)
            .env("SHELL", "/bin/sh")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = std::fs::read_to_string(output).unwrap();
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for line in text.lines() {
            let event = if let Some((_, call)) = line.split_once("call @") {
                Some(format!("call {}", call.split('(').next().unwrap()))
            } else if line.contains("stack.alloc") {
                Some("stack.alloc".to_string())
            } else if line.contains("region.alloc") {
                Some("region.alloc".to_string())
            } else if line.starts_with("fn @") {
                Some("function".to_string())
            } else {
                None
            };
            if let Some(event) = event {
                *counts.entry(event).or_default() += 1;
            }
        }
        assert!(!counts.is_empty(), "missing WIR effect census");
        counts
    };
    assert_eq!(
        effects("header_effects", &header),
        effects("desugared_effects", &desugared)
    );
}

#[test]
fn header_move_and_lend() {
    let source = "struct Big { data: int }\nfn main() -> !int { let b = Big { data: 2 }; if let owned = move b; owned.data > 0 { print(\"{owned.data}\") }; b.data }\n";
    let path = fixture("header_move_and_lend", source);
    let rec = observe(&path, &["--phase=mem"]);
    assert_eq!(rec["verdict"], "fail(E1001)", "{rec}");
    let source = "struct Big { data: int }\nfn both(v: Big, mut w: Big) -> int { w.data += 1; v.data }\nfn main() -> !int { if var b = Big { data: 2 }; true { both(b, mut b) } else { 0 } }\n";
    let path = fixture("header_exclusive_lend", source);
    let rec = observe(&path, &["--phase=mem"]);
    assert_eq!(rec["verdict"], "fail(E1002)", "{rec}");
    let source = "struct Node { kids: List[int] }\nfn main() -> !int { var keep = Node { kids: List[int]() }; region scratch { if let node = Node { kids: List[int]() }; true { keep = move node } }; keep.kids.len }\n";
    let path = fixture("header_region_escape", source);
    let rec = observe(&path, &["--phase=mem"]);
    assert_eq!(rec["verdict"], "fail(E1010)", "{rec}");
    runs(
        "header_copy_near_miss",
        "struct Big { data: int }\nfn main() -> !int { let b = Big { data: 2 }; if let owned = copy b; owned.data > 0 { print(\"{owned.data}\") }; print(\"{b.data}\"); 0 }\n",
        "2\n2\n",
    );
}

#[test]
fn logic_short_circuit_order() {
    runs(
        "logic_short_circuit_order",
        r#"
fn mark(s: str, b: bool) -> bool { print(s); b }
fn main() -> !int {
    let _ = mark("A", false) && mark("skipped", true)
    let _ = mark("B", true) && mark("C", false)
    let _ = mark("D", true) || mark("skipped", false)
    let _ = mark("E", false) || mark("F", true)
    let _ = mark("G", false) && mark("skipped", true) || mark("H", true)
    0
}
"#,
        "A\nB\nC\nD\nE\nF\nG\nH\n",
    );
}

#[test]
fn header_comptime() {
    runs(
        "header_comptime",
        include_str!("fixtures/binding_headers/comptime/main.lu"),
        "10:7:10\n",
    );
}

#[test]
fn guard_then_effects() {
    runs(
        "guard_then_effects",
        r#"
fn emit() { print("emit") }
fn stop() -> int { if true then return 7; 0 }
fn main() -> !int {
    if true then emit()
    if false then emit()
    if !false then emit()
    var n = 0
    loop {
        n += 1
        if n == 1 then continue
        if n == 2 then break
        print("unexpected")
    }
    print("{stop()}:{n}")
    0
}
"#,
        "emit\nemit\n7:2\n",
    );
}
