//! wolf-lang#535: compare byte-for-byte with a controlled environment,
//! not with the sorted text listing or a launcher that sorts by key.
mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(case: &str, fixture: &str, vector: &str, verdict: &str, text: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixtures = root.join("tests/fixtures/env_bytes");
    let file = fixtures.join(fixture).join("main.lu");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("env-bytes-{case}"));
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    let launcher = {
        let exe = dir.join("vector");
        let out = Command::new("cc")
            .arg(fixtures.join("vector.c"))
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        exe
    };
    let lupin = std::env::var_os("LUPIN").map(PathBuf::from).or_else(|| {
        root.ancestors()
            .map(|p| p.join("../wolf-interp/target/release/lupin"))
            .find(|p| p.is_file())
    });
    for machine in ["--checked", "--native", "--release", "lupin"] {
        let interpreter = machine == "lupin";
        let record = interpreter || machine == "--checked" || fixture == "escape";
        let exe = if interpreter {
            let Some(path) = &lupin else {
                assert!(std::env::var_os("WOLF_PAIRING_REQUIRE_SIBLING").is_none());
                eprintln!("SKIP: no sibling lupin for {case} (set LUPIN)");
                continue;
            };
            path.canonicalize().unwrap()
        } else if record {
            PathBuf::from(lane_exit::wolf())
        } else {
            let exe = dir.join(format!("prog{machine}{}", std::env::consts::EXE_SUFFIX));
            let mut build = Command::new(lane_exit::wolf());
            build
                .arg("build")
                .arg(&file)
                .args(["--no-cache", "-o"])
                .arg(&exe);
            if machine == "--release" {
                build.arg(machine);
            }
            let out = build.output().unwrap();
            if lane_exit::skipped(&out, machine, case) {
                continue;
            }
            assert!(out.status.success(), "{out:?}");
            exe
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new(&launcher);
            cmd.arg(vector).arg(&exe);
            cmd
        };
        #[cfg(not(unix))]
        let mut cmd = {
            let mut cmd = Command::new(&exe);
            cmd.env_clear()
                .env("HOME", &dir)
                .env("SHELL", "/bin/sh")
                .env("WOLF_TEST_VECTOR", vector);
            cmd
        };
        #[cfg(windows)]
        if vector == "wtf8" {
            use std::os::windows::ffi::OsStringExt;
            cmd.env("WOLF_BAD", std::ffi::OsString::from_wide(&[0xd800]));
        }
        cmd.current_dir(&dir);
        if record {
            cmd.args(["conform-run", "--json"]).arg(&file);
            if !interpreter {
                cmd.arg(machine);
            }
        }
        let out = cmd.output().unwrap();
        if record && !interpreter && lane_exit::skipped(&out, machine, case) {
            continue;
        }
        eprintln!("READING {case} {machine} {out:?}");
        #[cfg(windows)]
        if vector == "wtf8" && !interpreter {
            assert!(out.status.success(), "{out:?}");
            let stdout = if record {
                let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(rec["verdict"], "exit(0)", "{rec}");
                rec["stdout_inline"].as_str().unwrap().to_owned()
            } else {
                String::from_utf8(out.stdout).unwrap()
            };
            assert!(stdout.lines().any(|line| line == text), "{stdout}");
            continue;
        }
        if record {
            assert!(out.status.success(), "{out:?}");
            let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            if interpreter && rec["impl_version"] == "0.1.64" {
                assert_eq!(rec["verdict"], "unsupported", "{rec}");
                let name = if fixture == "legacy" {
                    "env_vars"
                } else {
                    "env_vars_bytes"
                };
                assert!(
                    rec["x-unsupported"]
                        .as_str()
                        .is_some_and(|s| s.contains(name) && s.contains("does not resolve")),
                    "{rec}"
                );
            } else {
                assert_eq!(rec["verdict"], verdict, "{rec}");
                assert_eq!(
                    rec["stdout_inline"].as_str().unwrap_or_default(),
                    text,
                    "{rec}"
                );
            }
        } else if fixture == "cap" {
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("wolf-trap: alloc-contract"),
                "{out:?}"
            );
        } else {
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, text.as_bytes(), "{case} {machine}");
        }
    }
}

#[cfg(unix)]
fn listing(case: &str, vector: &str, entries: &[&[u8]]) {
    let mut text = String::new();
    for entry in entries
        .iter()
        .copied()
        .chain([b"HOME=.".as_slice(), b"SHELL=/bin/sh"])
    {
        text.push_str(&format!("{entry:?}\n"));
    }
    run(case, "listing", vector, "exit(0)", &text);
}

#[cfg(unix)]
#[test]
fn order() {
    listing("order", "plain", &[b"B=1", b"A=2"]);
    listing("order", "reverse", &[b"A=2", b"B=1"]);
}

#[cfg(unix)]
#[test]
fn bytes() {
    listing(
        "bytes",
        "bytes",
        &[
            b"B=1",
            b"A=2",
            b"ODD=\xff\xfe",
            b"\xf0=bad",
            b"EMPTY=",
            b"MORE=a=b",
        ],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn raw() {
    listing(
        "raw",
        "raw",
        &[b"B=1", b"B=2", b"no_separator", b"=special", b""],
    );
}

#[cfg(unix)]
#[test]
fn live() {
    let before: &[&[u8]] = &[b"B=1", b"A=2", b"HOME=.", b"SHELL=/bin/sh"];
    let during: &[&[u8]] = &[
        b"B=three",
        b"A=2",
        b"HOME=.",
        b"SHELL=/bin/sh",
        b"Z=0",
        b"D=4",
    ];
    let after: &[&[u8]] = &[
        b"A=2",
        b"HOME=.",
        b"SHELL=/bin/sh",
        b"D=4",
        b"B=again",
        b"Z=new",
    ];
    run(
        "live",
        "live",
        "plain",
        "exit(0)",
        &format!("{before:?}\n{during:?}\n{after:?}\n"),
    );
}

#[cfg(unix)]
#[test]
fn legacy() {
    let mut text = "A=2\nB=1\nEMPTY=\nHOME=.\nMORE=a=b\nSHELL=/bin/sh\n".to_string();
    let entries: &[&[u8]] = &[
        b"B=1",
        b"A=2",
        b"ODD=\xff\xfe",
        b"\xf0=bad",
        b"EMPTY=",
        b"MORE=a=b",
        b"HOME=.",
        b"SHELL=/bin/sh",
    ];
    for entry in entries {
        text.push_str(&format!("{entry:?}\n"));
    }
    run("legacy", "legacy", "bytes", "exit(0)", &text);
}

#[test]
fn cap() {
    run("cap", "cap", "plain", "trap(alloc-contract)", "");
}

#[test]
fn ledger() {
    run("ledger", "ledger", "plain", "exit(0)", "true\n");
    assert_eq!(
        wolf_sema::ctfe::intrinsics::host_stub("env_vars_bytes"),
        Some(wolf_sema::ctfe::SandboxCategory::Env)
    );
}

#[test]
fn escape() {
    run("escape", "escape", "plain", "fail(E1010)", "");
}

#[cfg(windows)]
#[test]
fn wide() {
    let row = format!("{:?}", b"WOLF_BAD=\xed\xa0\x80");
    run("wide", "listing", "wtf8", "exit(0)", &row);
}

#[cfg(target_os = "linux")]
#[test]
fn duplicate_edits() {
    let before: &[&[u8]] = &[
        b"B=1",
        b"B=2",
        b"no_separator",
        b"=special",
        b"",
        b"HOME=.",
        b"SHELL=/bin/sh",
    ];
    let during: &[&[u8]] = &[
        b"B=three",
        b"B=2",
        b"no_separator",
        b"=special",
        b"",
        b"HOME=.",
        b"SHELL=/bin/sh",
        b"Z=0",
        b"D=4",
    ];
    let after: &[&[u8]] = &[
        b"no_separator",
        b"=special",
        b"",
        b"HOME=.",
        b"SHELL=/bin/sh",
        b"D=4",
        b"B=again",
        b"Z=new",
    ];
    run(
        "duplicate_edits",
        "live",
        "raw",
        "exit(0)",
        &format!("{before:?}\n{during:?}\n{after:?}\n"),
    );
}
