//! wolf-lang#1283: literal paths keep ENOTDIR; PATH searches skip it.
//! Each literal spawn form has a named row, independent of the controls.
//! A single-entry PATH containing a regular file is still a search.
//! Routes: `map` (a non-empty map) and `job` (group 0) always end with the
//! runtime's exec plan; `plain` does too off glibc, and on glibc keeps the
//! C library's spawn, whose search answers differently (see `controls`).
//! Optional fully static Linux coverage uses WOLF_TEST_STATIC_LINKER (a
//! cc-shaped static musl driver) and WOLF_TEST_STATIC_RT (matching runtime).
//! Missing tools never turn a compile failure into a passing row.

#![cfg(unix)]

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

struct Runs {
    search: String,
    file_only: String,
}

fn command(program: impl AsRef<std::ffi::OsStr>, dir: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(dir)
        .env("SHELL", "/bin/sh")
        .env("HOME", dir.join("home"))
        .env_remove("WOLF_LD")
        .env_remove("WOLF_RT_LIB")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn success(out: Output, label: &str) -> Output {
    assert!(out.status.success(), "{label}: {out:?}");
    out
}

fn stage(tier: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("spawn_path_errno_lanes")
        .join(tier);
    let _ = std::fs::remove_dir_all(&d);
    for sub in ["home", "denied", "later"] {
        std::fs::create_dir_all(d.join(sub)).unwrap();
    }
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spawn_path_errno/main.lu"),
        d.join("main.lu"),
    )
    .unwrap();
    for file in ["file", "nox", "denied/noxcmd", "denied/okcmd"] {
        std::fs::write(d.join(file), "#!/bin/sh\nexit 7\n").unwrap();
        std::fs::set_permissions(d.join(file), std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::write(d.join("later/okcmd"), "#!/bin/sh\nexit 7\n").unwrap();
    std::fs::set_permissions(
        d.join("later/okcmd"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    d
}

fn collect(tier: &str) -> Option<Runs> {
    let d = stage(tier);
    let wolf = env!("CARGO_BIN_EXE_wolf");
    let exe = d.join("probe");
    if tier != "checked" {
        if tier != "fully_static" {
            static RT: OnceLock<()> = OnceLock::new();
            RT.get_or_init(|| {
                success(
                    Command::new(env!("CARGO"))
                        .args(["build", "-p", "wolf_rt"])
                        .output()
                        .expect("build runtime"),
                    "runtime build",
                );
            });
        }
        let mut b = command(wolf, &d);
        b.args(["build", "main.lu", "--no-cache", "-o"]).arg(&exe);
        if tier == "release" {
            b.arg("--release");
        }
        // The fully static tier's rows exist only on Linux (`tier_rows!`
        // below), so its link and its ELF check compile only there.
        #[cfg(target_os = "linux")]
        if tier == "fully_static" {
            let linker = std::env::var_os("WOLF_TEST_STATIC_LINKER");
            let rt = std::env::var_os("WOLF_TEST_STATIC_RT");
            if linker.is_none() && rt.is_none() {
                eprintln!("SKIP: static: set WOLF_TEST_STATIC_LINKER and WOLF_TEST_STATIC_RT");
                return None;
            }
            b.arg("--linker")
                .arg(linker.expect("static linker required"))
                .env("WOLF_RT_LIB", rt.expect("matching static runtime required"));
        }
        let out = b.output().expect("wolf build");
        if tier == "release" && lane_exit::environment_refusal(&out, tier) {
            eprintln!("SKIP: release: {}", String::from_utf8_lossy(&out.stderr));
            return None;
        }
        success(
            out,
            &format!("{tier} build (a compile failure is not a red witness)"),
        );
        #[cfg(target_os = "linux")]
        if tier == "fully_static" {
            use object::Object as _;
            let bytes = std::fs::read(&exe).unwrap();
            let elf = object::File::parse(&*bytes).expect("static ELF");
            assert_eq!(elf.format(), object::BinaryFormat::Elf);
            assert_eq!(elf.kind(), object::ObjectKind::Executable);
            assert!(
                elf.section_by_name(".interp").is_none(),
                "static ELF has an interpreter"
            );
            assert!(
                elf.section_by_name(".dynamic").is_none(),
                "static ELF has a dynamic section"
            );
        }
    }
    let run = |path: &str| {
        let mut c = command(
            if tier == "checked" {
                Path::new(wolf)
            } else {
                &exe
            },
            &d,
        );
        if tier == "checked" {
            c.args(["conform-run", "--json", "--checked", "main.lu"]);
        }
        c.env("PATH", path);
        let out = success(c.output().expect("probe runs"), tier);
        let text = if tier == "checked" {
            let rec: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("checked record");
            assert_eq!(rec["verdict"], "exit(0)", "{rec}");
            rec["stdout_inline"].as_str().unwrap().to_string()
        } else {
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(
            text.lines().filter(|l| *l == "stale os_error=21").count(),
            18,
            "{tier}: every spawn must follow a fresh EISDIR: {text}"
        );
        assert_eq!(
            text.lines().count(),
            36,
            "{tier}: unexpected probe output: {text}"
        );
        text
    };
    Some(Runs {
        search: run("./file:./denied:./later"),
        file_only: run("./file"),
    })
}

fn runs(tier: &str) -> Option<&'static Runs> {
    static NATIVE: OnceLock<Option<Runs>> = OnceLock::new();
    static CHECKED: OnceLock<Option<Runs>> = OnceLock::new();
    static RELEASE: OnceLock<Option<Runs>> = OnceLock::new();
    static STATIC: OnceLock<Option<Runs>> = OnceLock::new();
    let cell = match tier {
        "native" => &NATIVE,
        "checked" => &CHECKED,
        "release" => &RELEASE,
        "fully_static" => &STATIC,
        _ => unreachable!(),
    };
    cell.get_or_init(|| collect(tier)).as_ref()
}

fn line(text: &str, want: &str) {
    assert!(
        text.lines().any(|got| got == want),
        "missing {want:?}\n{text}"
    );
}

fn literal(tier: &str, call: &str) {
    let Some(r) = runs(tier) else { return };
    for text in [&r.search, &r.file_only] {
        line(text, &format!("{call} literal-notdir: io os_error=20"));
    }
    eprintln!("PASS {tier}_{call}_literal_enotdir");
}

fn controls(tier: &str) {
    let Some(r) = runs(tier) else { return };
    for call in ["plain", "map", "job"] {
        for text in [&r.search, &r.file_only] {
            line(
                text,
                &format!("{call} literal-missing: not_found os_error=2"),
            );
            line(text, &format!("{call} literal-denied: denied os_error=13"));
        }
        line(
            &r.search,
            &format!("{call} path-missing: not_found os_error=2"),
        );
        line(
            &r.search,
            &format!("{call} path-denied: denied os_error=13"),
        );
        line(&r.search, &format!("{call} path-later: ran status=7"));
        // PATH is one regular file, so a bare name's only candidate fails
        // with ENOTDIR. The exec plan skips it as a miss and ends with
        // ENOENT: still a search, not a literal path. glibc's own search
        // keeps the last candidate's error when none was EACCES.
        let want = if call == "plain" && plain_is_glibc_spawn(tier) {
            "io os_error=20"
        } else {
            "not_found os_error=2"
        };
        for label in ["path-missing", "path-denied", "path-later"] {
            line(&r.file_only, &format!("{call} {label}: {want}"));
        }
    }
    eprintln!("PASS {tier}_path_enoent_eacces_controls");
}

/// Whether `tier`'s plain spawn is the C library's (`posix_spawn`, no
/// hook) rather than the runtime's exec plan: only on glibc, where the
/// fully static tier's musl runtime does not count.
fn plain_is_glibc_spawn(tier: &str) -> bool {
    cfg!(all(target_os = "linux", target_env = "gnu")) && tier != "fully_static"
}

macro_rules! tier_rows {
    ($tier:ident) => {
        mod $tier {
            #[test]
            fn map_literal_enotdir() {
                super::literal(stringify!($tier), "map");
            }
            #[test]
            fn job_literal_enotdir() {
                super::literal(stringify!($tier), "job");
            }
            #[test]
            fn plain_literal_enotdir() {
                super::literal(stringify!($tier), "plain");
            }
            #[test]
            fn path_enoent_eacces_controls() {
                super::controls(stringify!($tier));
            }
        }
    };
}

tier_rows!(native);
tier_rows!(checked);
tier_rows!(release);
#[cfg(target_os = "linux")]
tier_rows!(fully_static);
