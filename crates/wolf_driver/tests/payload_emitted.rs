//! End-to-end payload observation: actual Wolf objects plus a Rust-owned oracle.
//! Marker callbacks expose no counts to the Wolf source and add no runtime ABI.
#![cfg(feature = "payload-observe")]

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

fn checked(command: &mut Command) -> Output {
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(
        out.status.success(),
        "{command:?}: {:?}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

const COVERAGE: &str = include_str!("../../wolf_mem/tests/fixtures/payload_observer/coverage.tsv");

/// The observation inventory's scope for this host family. An undeclared
/// family refuses rather than skipping as if it were out of scope.
fn host_status() -> &'static str {
    let family = std::env::consts::FAMILY;
    COVERAGE
        .lines()
        .find_map(|line| {
            let columns: Vec<_> = line.splitn(4, '\t').collect();
            (columns.len() == 4 && columns[0] == "emitted" && columns[1] == family)
                .then_some(columns[2])
        })
        .unwrap_or_else(|| panic!("undeclared emitted payload host family {family}"))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/payload_observer")
        .join(name)
}

fn runtime() -> &'static Path {
    static RUNTIME: OnceLock<PathBuf> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        // An isolated target prevents the instrumented archive from replacing
        // the production archive used by unrelated compiler integration tests.
        let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("payload-observer-runtime");
        checked(
            Command::new(env!("CARGO"))
                .args([
                    "build",
                    "--locked",
                    "-j2",
                    "-p",
                    "wolf_rt",
                    "--features",
                    "payload-observe",
                    "--target-dir",
                ])
                .arg(&target)
                .arg("--manifest-path")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml")),
        );
        target.join("debug")
    })
}

fn run(release: bool) {
    if host_status() != "observed" {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "unix",
            &format!(
                "emitted payload observation is out of scope on {} hosts",
                std::env::consts::FAMILY
            ),
        );
        assert!(
            std::env::var_os("WOLF_PAYLOAD_REQUIRE").is_none(),
            "required emitted payload host unavailable"
        );
        return;
    }
    let tier = if release { "release" } else { "native" };
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("payload-observer-{tier}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::copy(fixture("main.lu"), directory.join("main.lu")).unwrap();
    let mut build = Command::new(lane_exit::wolf());
    build
        .current_dir(&directory)
        .args(["build", "main.lu", "--emit=obj", "-o", "wolf.o"]);
    if release {
        build.arg("--release");
    }
    checked(&mut build);
    let mut objects: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "o"))
        .collect();
    objects.sort();
    assert!(!objects.is_empty(), "compiler emitted no objects");
    let runtime = runtime();
    let harness = directory.join("libpayload_harness.a");
    let built = checked(
        Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-type=staticlib",
                "--crate-name=payload_harness",
                "--print=native-static-libs",
            ])
            .arg(fixture("harness.rs"))
            .arg("--extern")
            .arg(format!(
                "wolf_rt={}",
                runtime.join("libwolf_rt.rlib").display()
            ))
            .arg("-L")
            .arg(format!("dependency={}", runtime.join("deps").display()))
            .arg("-o")
            .arg(&harness),
    );
    let linker_notes = String::from_utf8(built.stderr).unwrap();
    let libraries = linker_notes
        .lines()
        .find_map(|line| {
            line.split_once("native-static-libs:")
                .map(|(_, libraries)| libraries)
        })
        .expect("rustc describes its platform's static libraries");
    let executable = directory.join("observe");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    checked(
        Command::new(cc)
            .args(&objects)
            .arg(&harness)
            .args(libraries.split_whitespace())
            .arg("-o")
            .arg(&executable),
    );
    let observation = checked(&mut Command::new(&executable));
    let stdout = String::from_utf8(observation.stdout).unwrap();
    for n in [4, 64, 4096] {
        for repeats in [1, 128] {
            for row in ["emitted_payload_read_zero", "emitted_payload_copy_control"] {
                assert!(
                    stdout.contains(&format!("PASS {row} n={n} repeats={repeats} ")),
                    "{tier} omitted {row} at n={n}, repeats={repeats}: {stdout}"
                );
            }
        }
    }
    eprintln!("{stdout}PASS emitted_payload_{tier}");
}

#[test]
fn emitted_payload_native() {
    run(false);
}

#[test]
fn emitted_payload_release() {
    run(true);
}

#[test]
fn emitted_payload_host_is_declared() {
    // The harness links with the host C compiler and rustc's static library
    // list, which is implemented for unix hosts only.
    let expected = if cfg!(unix) {
        "observed"
    } else {
        "out_of_scope"
    };
    assert_eq!(host_status(), expected);
}
