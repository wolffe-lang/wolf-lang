//! Site and storage witnesses for the environment and file text builtins.
//! An escape test only checks compilation: do not execute an escaped string.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// No corpus header can give a program an environment, so this row is here.
const INHERITED: &str = r#"fn main() -> !int {
    let before = live_region_bytes()
    var charged = false
    var got = false
    region scratch {
        let empty = region_bytes(scratch)
        let value = env_get("PROBE_INHERITED")?
        charged = region_bytes(scratch) > empty
        got = value == "region probe"
    }
    let reclaimed = live_region_bytes() == before
    print_raw("charged {charged} | reclaimed {reclaimed} | got {got}")
    0
}
"#;

fn stage(name: &str, lane: &str) -> (PathBuf, PathBuf) {
    let driver = Path::new(env!("CARGO_MANIFEST_DIR"));
    let corpus = driver.join("../../corpus/memory");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("host_string_region_lanes")
        .join(name)
        .join(lane);
    std::fs::create_dir_all(dir.join("home")).expect("scratch home");
    // The rows keep their scratch files under `target/`, as the corpus does.
    std::fs::create_dir_all(dir.join("target")).expect("scratch target");
    let entry = dir.join("main.lu");
    let text = if name == "host_env_inherited" {
        INHERITED.to_string()
    } else {
        std::fs::read_to_string(corpus.join(format!("{name}.lu"))).expect("read corpus row")
    };
    std::fs::write(&entry, text).expect("stage row");
    (dir, entry)
}

fn isolated(program: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("SHELL", "/bin/sh")
        .env_remove("PROBE_PAYLOAD")
        .stdin(Stdio::null());
    cmd
}

fn record(entry: &Path, dir: &Path, execute: bool, env: &[(&str, &str)]) -> serde_json::Value {
    let mut cmd = isolated(Path::new(lane_exit::wolf()), dir);
    cmd.args(["conform-run", "--json"])
        .arg(entry)
        .envs(env.iter().copied());
    if execute {
        cmd.arg("--checked");
    } else {
        cmd.arg("--phase=mem");
    }
    let out = cmd.output().expect("conform-run starts");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "conform-run failed: {out:?}");
    stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("missing conformance record: {stdout}"))
}

fn build(entry: &Path, dir: &Path, dest: &Path, release: bool, wir_only: bool) -> Output {
    let mut cmd = isolated(Path::new(lane_exit::wolf()), dir);
    cmd.args(["build", "--no-cache", "--error-limit=0"])
        .arg(entry)
        .arg("-o")
        .arg(dest);
    if release {
        cmd.arg("--release");
    }
    if wir_only {
        cmd.arg("--emit=wir");
    }
    cmd.output().expect("wolf build starts")
}

#[test]
fn host_strings_cannot_escape_their_region() {
    let mut failures = Vec::new();
    // Each refusal shows, at the place, the words that keep the text there:
    // the block's own value, or a store outside the block.
    let value =
        "the block's value would outlive the region: write `copy region { ... }` to keep it";
    let store =
        "the text is stored outside its region here: write `copy (...)` around it to keep it";
    for (name, builtin, cure) in [
        ("region_env_get_return", "env_get", value),
        ("region_fs_read_text_return", "fs_read_text", value),
        ("region_env_get_store", "env_get", store),
        ("region_fs_read_text_store", "fs_read_text", store),
    ] {
        let (dir, entry) = stage(name, "mem");
        let checked = record(&entry, &dir, false, &[]);
        if checked["verdict"].as_str() != Some("fail(E1010)") {
            failures.push(format!(
                "{name}: memory check did not refuse the escape: {checked}"
            ));
        }
        for (tier, release) in [("native", false), ("release", true)] {
            let (dir, entry) = stage(name, tier);
            let out = build(&entry, &dir, &dir.join("probe.wir"), release, true);
            let detail = String::from_utf8_lossy(&out.stderr);
            if out.status.success()
                || !detail.contains("error[E1010]")
                || !detail.contains(&format!("`{builtin}` builds this text"))
                || !detail.contains(cure)
            {
                failures.push(format!(
                    "{name}: {tier} did not name the builtin and its cure in E1010: {detail}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// What a row must do on every machine.
enum Want {
    Prints(&'static str),
    CapTrap,
}

/// Run each staged program on the checked, native and release machines,
/// with `env` in its environment.
fn run_everywhere(rows: &[(&str, Want)], env: &[(&str, &str)]) {
    let mut failures = Vec::new();
    for (name, want) in rows {
        let (dir, entry) = stage(name, "checked");
        let checked = record(&entry, &dir, true, env);
        let verdict = checked["verdict"].as_str();
        let held = match want {
            Want::Prints(text) => {
                verdict == Some("exit(0)") && checked["stdout_inline"].as_str() == Some(*text)
            }
            Want::CapTrap => verdict == Some("trap(alloc-contract)"),
        };
        if !held {
            failures.push(format!("{name}: checked: {checked}"));
        }
        for (tier, release) in [("native", false), ("release", true)] {
            let (dir, entry) = stage(name, tier);
            let exe = dir.join(format!("probe{}", std::env::consts::EXE_SUFFIX));
            let out = build(&entry, &dir, &exe, release, false);
            if lane_exit::skipped(&out, tier, "wolf build") {
                continue;
            }
            if !out.status.success() {
                failures.push(format!(
                    "{name}: {tier} build: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
                continue;
            }
            let run = isolated(&exe, &dir)
                .envs(env.iter().copied())
                .output()
                .expect("run storage probe");
            let held = match want {
                Want::Prints(text) => run.status.success() && run.stdout == text.as_bytes(),
                Want::CapTrap => {
                    run.status.code() == Some(134)
                        && String::from_utf8_lossy(&run.stderr)
                            .starts_with("wolf-trap: alloc-contract\n")
                }
            };
            if !held {
                failures.push(format!("{name}: {tier}: {run:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const CHARGED: &str = "charged true | reclaimed true | got true";

#[test]
fn successful_host_text_is_charged_and_reclaimed() {
    run_everywhere(
        &[
            ("region_env_get_charged", Want::Prints(CHARGED)),
            ("region_fs_read_text_charged", Want::Prints(CHARGED)),
        ],
        &[],
    );
}

#[test]
fn host_text_copies_out_and_empty_or_failed_answers_charge_nothing() {
    run_everywhere(
        &[(
            "region_host_text_lifetimes",
            Want::Prints("host text lifetimes hold"),
        )],
        &[],
    );
}

/// Both cures the refusal names, on every machine, after another region has
/// written over freed storage.
#[test]
fn the_named_cures_keep_the_text() {
    run_everywhere(
        &[(
            "region_host_text_kept",
            Want::Prints("env env env env | file file file file\n"),
        )],
        &[],
    );
}

#[test]
fn host_text_past_the_cap_traps() {
    run_everywhere(
        &[
            ("region_env_get_cap_trap", Want::CapTrap),
            ("region_fs_read_text_cap_trap", Want::CapTrap),
        ],
        &[],
    );
}

/// The rows above set their variable first, which the checked machine
/// answers from its own overlay. This one is inherited.
#[test]
fn an_inherited_variable_is_charged_and_reclaimed() {
    run_everywhere(
        &[("host_env_inherited", Want::Prints(CHARGED))],
        &[("PROBE_INHERITED", "region probe")],
    );
}

/// A module's own function under a builtin's name is a declared call: a
/// static answer may leave, and a view keeps its argument's region.
#[test]
fn a_declared_function_under_a_builtin_name_is_judged_by_its_body() {
    run_everywhere(
        &[(
            "region_host_name_declared",
            Want::Prints("[static] [/declared] [declared]\n"),
        )],
        &[],
    );
    let mut failures = Vec::new();
    for name in [
        "region_host_name_view_utf8",
        "region_host_name_view_env",
        "region_host_name_view_file",
    ] {
        let (dir, entry) = stage(name, "mem");
        let checked = record(&entry, &dir, false, &[]);
        if checked["verdict"].as_str() != Some("fail(E1010)") {
            failures.push(format!("{name}: {checked}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
