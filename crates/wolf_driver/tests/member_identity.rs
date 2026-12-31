//! Two declaration paths must select two bodies. Two names for one path must not.
//! Before the fix, checked and release selected a sibling's method, native could
//! not link, and both compiling tiers reused a default or refused a legal impl.
mod lane_exit;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, file: &str, text: &str) {
    let dest = path.join(file);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, text).unwrap();
}

fn fixture(case: &str, layout: &str, tier: &str) -> (PathBuf, String) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("member_{case}_{layout}_{tier}"));
    let _ = fs::remove_dir_all(&dir);
    let (first, second) = match layout {
        "distinct" => ("west", "east"),
        "leaf" => ("view", "lib.view"),
        "alias" => ("view", "view"),
        _ => unreachable!(),
    };
    let mut imports = format!("use {second} as right\nuse {first} as left\n");
    let mut expr = Vec::new();
    let mut answers = Vec::new();
    let trait_decl = "pub trait Score { fn score(self) -> int }\n";
    let shape = "pub struct Shape { pub n: int }\n";
    if matches!(case, "shared" | "dyn_shared" | "generic_impl") {
        write(&dir, "common/c.lu", trait_decl);
        if case != "dyn_shared" {
            imports.push_str("use common\n");
        }
    }
    if case == "nested" || case == "tuple" {
        imports.push_str("fn own[T](x: T) -> T { copy x }\n");
    }
    for (module, alias, is_second) in [(first, "left", false), (second, "right", true)] {
        let other = is_second && first != second;
        let value = if other { 7 } else { 3 };
        let mut answer = value;
        let (src, call) = match case {
            "inherent" => {
                let digit = if other { 2 } else { 1 };
                answer = 30 + digit;
                (
                    format!(
                        "{shape}impl Shape {{ pub fn sides(self) -> int {{ self.n * 10 + {digit} }} }}\n"
                    ),
                    format!("{alias}.Shape {{ n: 3 }}.sides()"),
                )
            }
            "enumeration" => (
                format!(
                    "pub enum Shape {{ Square }}\npub fn make() -> Shape {{ Shape.Square }}\nimpl Shape {{ pub fn sides(self) -> int {{ {value} }} }}\n"
                ),
                format!("{alias}.make().sides()"),
            ),
            "default_body" => (
                format!(
                    "pub trait Score {{ fn score(self) -> int {{ {value} }} }}\n{shape}impl Score for Shape {{}}\n"
                ),
                format!("{alias}.Score.score({alias}.Shape {{ n: 0 }})"),
            ),
            "implemented" | "shared" | "dyn_shared" => {
                let own = case == "implemented";
                let header = if own {
                    trait_decl
                } else {
                    "use common.Score\n"
                };
                let qualifier = if own { alias } else { "common" };
                let mut src = format!(
                    "{header}{shape}impl Score for Shape {{ fn score(self) -> int {{ {value} }} }}\n"
                );
                let call = if case == "dyn_shared" {
                    src.push_str("pub fn read() -> int {\n    let a = Shape { n: 0 }\n    let d = a as dyn Score\n    d.score()\n}\n");
                    format!("{alias}.read()")
                } else {
                    format!("{qualifier}.Score.score({alias}.Shape {{ n: 0 }})")
                };
                (src, call)
            }
            "generic_method" | "generic_impl" => {
                let (header, owner, vis, call) = if case == "generic_impl" {
                    (
                        "use common.Score\n",
                        "Score for ",
                        "",
                        format!("common.Score.score({alias}.make())"),
                    )
                } else {
                    ("", "", "pub ", format!("{alias}.make().score()"))
                };
                (
                    format!(
                        "{header}pub struct Box[T] {{ pub n: T }}\nimpl[T] {owner}Box[T] {{ {vis}fn score(self) -> int {{ {value} }} }}\npub fn make() -> Box[int] {{ Box {{ n: 0 }} }}\n"
                    ),
                    call,
                )
            }
            "fn_read" => (
                format!(
                    "pub fn score() -> int {{ {value} }}\npub fn read() -> int {{\n    let f = score\n    f()\n}}\n"
                ),
                format!("{alias}.read()"),
            ),
            "trait_owner" => {
                // Same primitive, same member name, only the trait owner varies.
                (
                    format!(
                        "{trait_decl}impl Score for int {{ fn score(self) -> int {{ {value} }} }}\n"
                    ),
                    format!("{alias}.Score.score(1 as int)"),
                )
            }
            "tuple" => (
                format!("{shape}pub fn make() -> Shape {{ Shape {{ n: {value} }} }}\n"),
                format!("own(({alias}.make(), 0)).0.n"),
            ),
            "nested" => {
                // Same wire layout, distinct owners. Test the instance count too:
                // an accidentally shared copy body could still give the right result.
                (
                    format!("{shape}pub fn make() -> Shape {{ Shape {{ n: {value} }} }}\n"),
                    format!("own({alias}.make()).n"),
                )
            }
            "plain" => (
                format!(
                    "pub const K: int = {value}\npub fn item() -> int {{ K }}\npub fn read[T](x: T) -> int {{\n    let n = item()\n    let f = fn(i: int) i + n\n    f(0)\n}}\n"
                ),
                format!("{alias}.read(1)"),
            ),
            _ => unreachable!(),
        };
        if !is_second || other {
            write(&dir, &format!("{}/item.lu", module.replace('.', "/")), &src);
        }
        expr.push(call);
        answers.push(answer);
    }
    write(
        &dir,
        "main.lu",
        &format!(
            "{imports}\nfn main() {{\n    let a = {}\n    let b = {}\n    print(\"{{a}} {{b}}\")\n}}\n",
            expr[0], expr[1]
        ),
    );
    (dir, format!("{} {}\n", answers[0], answers[1]))
}

fn run(case: &str, layout: &str, tier: &str) {
    let (dir, want) = fixture(case, layout, tier);
    let out = Command::new(lane_exit::wolf())
        .current_dir(&dir)
        .args(["conform-run", "main.lu", "--json", tier])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    if tier != "--checked" && lane_exit::skipped(&out, tier, case) {
        return;
    }
    assert!(out.status.success(), "{case}/{layout}/{tier}: {out:?}");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["verdict"], "exit(0)", "{r}");
    assert_eq!(r["stdout_inline"], want, "{r}");
}

macro_rules! layout {
    ($case:ident,$name:ident) => {
        mod $name {
            #[test]
            fn checked() {
                super::super::run(stringify!($case), stringify!($name), "--checked");
            }
            #[test]
            fn native() {
                super::super::run(stringify!($case), stringify!($name), "--native");
            }
            #[test]
            fn release() {
                super::super::run(stringify!($case), stringify!($name), "--release");
            }
        }
    };
}
macro_rules! matrix {
    ($($case:ident),+) => {$(mod $case { layout!($case,distinct); layout!($case,leaf); layout!($case,alias); })+};
}
matrix!(
    inherent,
    enumeration,
    default_body,
    implemented,
    shared,
    dyn_shared,
    generic_method,
    generic_impl,
    nested,
    tuple,
    trait_owner,
    fn_read,
    plain
);

#[test]
fn distinct_type_arguments_get_distinct_instances() {
    check_instances("nested");
}

#[test]
fn nested_arguments_keep_their_modules() {
    check_instances("tuple");
}

fn check_instances(case: &str) {
    for layout in ["distinct", "leaf", "alias"] {
        let (dir, _) = fixture(case, layout, "wir");
        let out = Command::new(lane_exit::wolf())
            .current_dir(&dir)
            .args([
                "build",
                "--emit=wir",
                "--no-cache",
                "-o",
                "out.wir",
                "main.lu",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let dump = fs::read_to_string(dir.join("out.wir")).unwrap();
        let module = wolf_wir::parse_module(&dump).unwrap();
        wolf_wir::verify_module(&module).unwrap();
        let names: std::collections::BTreeSet<_> = module
            .funcs
            .values()
            .filter(|f| f.name.starts_with("own.mono."))
            .map(|f| &f.name)
            .collect();
        assert_eq!(
            names.len(),
            if layout == "alias" { 1 } else { 2 },
            "{layout}: {dump}"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn cannot_erase_a_sibling_with_no_impl() {
    let (dir, _) = fixture("dyn_shared", "distinct", "bad");
    write(&dir, "east/item.lu", "pub struct Shape { pub n: int }\n");
    write(
        &dir,
        "main.lu",
        "use common.Score\nuse west\nuse east\nfn main() {\n    let x = east.Shape { n: 1 }\n    let y = x as dyn Score\n    print(\"{west.read()} {y.score()}\")\n}\n",
    );
    let out = Command::new(lane_exit::wolf())
        .current_dir(&dir)
        .args(["conform-run", "main.lu", "--json", "--phase=typecheck"])
        .output()
        .unwrap();
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["verdict"], "fail(E0811)", "{r}");
    fs::remove_dir_all(dir).unwrap();
}

/// Programs whose two bodies share a name without two modules holding it.
fn answers(case: &str, files: &[(&str, &str)], want: &str) {
    for tier in ["--checked", "--native", "--release"] {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("member_{case}{tier}"));
        let _ = fs::remove_dir_all(&dir);
        for (file, text) in files {
            write(&dir, file, text);
        }
        let out = Command::new(lane_exit::wolf())
            .current_dir(&dir)
            .args(["conform-run", "main.lu", "--json", tier])
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&dir);
        if tier != "--checked" && lane_exit::skipped(&out, tier, case) {
            continue;
        }
        assert!(out.status.success(), "{case}/{tier}: {out:?}");
        let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(r["verdict"], "exit(0)", "{case}/{tier}: {r}");
        assert_eq!(r["stdout_inline"], want, "{case}/{tier}: {r}");
    }
}

#[test]
fn impls_for_two_arguments_of_one_type_keep_their_bodies() {
    // One layout for both arguments: nothing but the name tells them apart.
    answers(
        "arguments",
        &[(
            "main.lu",
            "struct Meters { n: int }\nstruct Feet { n: int }\nstruct Box[T] { n: T }\nimpl Box[Meters] { fn score(self) -> int { 3 } }\nimpl Box[Feet] { fn score(self) -> int { 7 } }\nfn main() {\n    let a = Box { n: Meters { n: 1 } }\n    let b = Box { n: Feet { n: 1 } }\n    print(\"{a.score()} {b.score()}\")\n}\n",
        )],
        "3 7\n",
    );
}

#[test]
fn impls_for_one_fixed_argument_keep_their_bodies() {
    answers(
        "one_argument",
        &[(
            "main.lu",
            "struct Pair[A, B] { a: A, b: B }\nimpl[T] Pair[T, int] { fn score(self) -> int { 3 } }\nimpl[T] Pair[T, bool] { fn score(self) -> int { 7 } }\nfn main() {\n    let a = Pair { a: 1, b: 1 }\n    let b = Pair { a: 1, b: true }\n    print(\"{a.score()} {b.score()}\")\n}\n",
        )],
        "3 7\n",
    );
}

#[test]
fn a_directory_named_as_a_type_is_not_its_trait() {
    // `Shape/` holds no file of its own, so only the longer path exists.
    answers(
        "directory",
        &[
            ("Shape/x/item.lu", "pub fn f(n: int) -> int { n + 7 }\n"),
            (
                "main.lu",
                "use Shape.x as other\ntrait x { fn f(self) -> int }\nstruct Shape { n: int }\nimpl x for Shape { fn f(self) -> int { self.n } }\nfn main() {\n    let s = Shape { n: 3 }\n    print(\"{s.f()} {other.f(0)}\")\n}\n",
            ),
        ],
        "3 7\n",
    );
}
