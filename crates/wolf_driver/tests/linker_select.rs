//! ld02b: opt-in cc-shaped linker protocol and process-level refusal witnesses.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn package(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("linker_select")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("wolf.pkg"),
        "pkg {\n name: \"ld02b/test\"\n version: \"0.0.1\"\n}\n",
    )
    .unwrap();
    std::fs::write(dir.join("main.lu"), "fn main() -> int { 7 }\n").unwrap();
    dir
}

fn build(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_wolf"));
    c.current_dir(dir)
        .env_remove("WOLF_LD")
        .env_remove("CC")
        .args(["build", "main.lu", "--no-cache", "-o", "output program"]);
    c
}

fn refused(out: Output, fragments: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    for fragment in fragments {
        assert!(err.contains(fragment), "missing {fragment:?}: {err}");
    }
}

#[test]
fn linker_option_requires_a_nonempty_path() {
    let dir = package("usage");
    for args in [vec!["--linker"], vec!["--linker="], vec!["--linker", ""]] {
        refused(
            build(&dir).args(args).output().unwrap(),
            &["--linker needs a path"],
        );
    }
}

#[test]
fn selected_linker_does_not_enable_foreign_targets() {
    let dir = package("foreign target");
    refused(
        build(&dir)
            .args(["--target=not-a-wolf-target", "--linker=missing"])
            .output()
            .unwrap(),
        &["unknown target `not-a-wolf-target`"],
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn selected_linker_refuses_unsupported_host_by_name() {
    let dir = package("unsupported host");
    let message = if cfg!(windows) {
        "hosted Windows is unsupported"
    } else {
        "only native Linux ELF targets are supported"
    };
    refused(
        build(&dir).arg("--linker=missing").output().unwrap(),
        &[message],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(at: &Path, name: &str, body: &str) -> PathBuf {
        std::fs::create_dir_all(at).unwrap();
        let path = at.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The seam's own tool: an executable named `ligature`, under a
    /// directory whose name has spaces and a quote. ligature orders input
    /// sections (ligature#51), so it receives the stable layout's ordering
    /// block ahead of the cc-shaped argv, as any selected driver does.
    fn tool(dir: &Path, body: &str) -> PathBuf {
        script(&dir.join("linker with spaces and 'quote"), "ligature", body)
    }

    fn success(out: Output) {
        assert!(
            out.status.success(),
            "exit {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn fallback(dir: &Path) -> PathBuf {
        let path = dir.join("cc fallback");
        std::fs::write(&path, "#!/bin/sh\ntouch cc-was-called\nexec cc \"$@\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn configured_path_and_output_spaces_preserve_cc_argv() {
        let dir = package("argv");
        let path = tool(&dir, "printf '%s\\n' \"$@\" > argv.txt\nexec cc \"$@\"");
        success(build(&dir).arg("--linker").arg(path).output().unwrap());
        let args = argv(&dir);
        let all = args.join("\n");
        assert_cc_shaped(after_layout(&args, false, &all), &all);
        assert_eq!(
            Command::new(dir.join("output program"))
                .status()
                .unwrap()
                .code(),
            Some(7)
        );
    }

    #[test]
    fn cli_linker_overrides_environment() {
        let dir = package("precedence");
        let path = tool(&dir, "exec cc \"$@\"");
        success(
            build(&dir)
                .env("WOLF_LD", "/missing/env-linker")
                .arg(format!("--linker={}", path.display()))
                .output()
                .unwrap(),
        );
    }

    #[test]
    fn release_uses_selected_linker_without_replacing_clang_codegen() {
        let dir = package("release selection");
        success(
            build(&dir)
                .args(["--release", "--linker=cc"])
                .env("CC", "/missing/cc")
                .output()
                .unwrap(),
        );
        assert_eq!(
            Command::new(dir.join("output program"))
                .status()
                .unwrap()
                .code(),
            Some(7)
        );
    }

    #[test]
    fn environment_linker_overrides_cc() {
        let dir = package("environment");
        let path = tool(&dir, "exec cc \"$@\"");
        success(
            build(&dir)
                .env("WOLF_LD", path)
                .env("CC", "/missing/cc")
                .output()
                .unwrap(),
        );
    }

    #[test]
    fn empty_environment_and_no_selection_keep_cc() {
        let dir = package("default cc");
        for empty in [false, true] {
            let mut c = build(&dir);
            c.env("CC", fallback(&dir));
            if empty {
                c.env("WOLF_LD", "");
            }
            success(c.output().unwrap());
            assert!(dir.join("cc-was-called").is_file());
            std::fs::remove_file(dir.join("cc-was-called")).unwrap();
        }
    }

    #[test]
    fn absent_selected_linker_is_final() {
        let dir = package("absent");
        refused(
            build(&dir)
                .env("CC", fallback(&dir))
                .arg("--linker=/missing/ld02b-tool")
                .output()
                .unwrap(),
            &["selected linker: cannot run", "/missing/ld02b-tool"],
        );
        assert!(!dir.join("cc-was-called").exists());
    }

    #[test]
    fn failed_selected_linker_is_final() {
        let dir = package("failed");
        let path = tool(&dir, "echo LD02B_TOOL_ERROR >&2\nexit 37");
        refused(
            build(&dir)
                .env("CC", fallback(&dir))
                .arg("--linker")
                .arg(path)
                .output()
                .unwrap(),
            &["LD02B_TOOL_ERROR", "failed linking", "37"],
        );
        assert!(!dir.join("cc-was-called").exists());
    }

    #[test]
    fn successful_no_output_cannot_reuse_stale_executable() {
        let dir = package("stale");
        success(build(&dir).arg("--linker=cc").output().unwrap());
        let path = tool(&dir, "exit 0");
        refused(
            build(&dir).arg("--linker").arg(path).output().unwrap(),
            &["selected linker: read output program"],
        );
        assert!(!dir.join("output program").exists());
    }

    /// The tool writes `bad output` where `-o` names, wherever `-o` falls:
    /// a tool named `ligature` gets the ordering block ahead of it.
    fn corrupt_output(case: &str, bytes: &[u8]) {
        let dir = package(case);
        std::fs::write(dir.join("bad output"), bytes).unwrap();
        let path = tool(
            &dir,
            "while [ $# -gt 1 ]; do [ \"$1\" = -o ] && exec cp 'bad output' \"$2\"; shift; done\nexit 1",
        );
        refused(
            build(&dir)
                .env("CC", fallback(&dir))
                .arg("--linker")
                .arg(path)
                .output()
                .unwrap(),
            &["did not produce an ELF64 little-endian X86_64 executable"],
        );
        assert!(!dir.join("cc-was-called").exists());
    }

    #[test]
    fn malformed_selected_output_is_refused() {
        corrupt_output("malformed", b"not an executable");
        let mut bytes = vec![0; 20];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18] = 62;
        corrupt_output("truncated", &bytes);
    }

    #[test]
    fn foreign_selected_output_is_refused() {
        let dir = package("foreign seed");
        success(build(&dir).output().unwrap());
        let original = std::fs::read(dir.join("output program")).unwrap();
        let mut bytes = original.clone();
        bytes[18] = 183; // EM_AARCH64.
        corrupt_output("wrong machine", &bytes);
        bytes = original.clone();
        bytes[4] = 1; // ELFCLASS32.
        corrupt_output("wrong class", &bytes);
        bytes = original.clone();
        bytes[24..32].fill(0); // No executable entry, as in a shared library.
        corrupt_output("missing entry", &bytes);
        bytes = original;
        bytes[16] = 1; // ET_REL, not an executable.
        corrupt_output("relocatable", &bytes);
        corrupt_output("macho", &[0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1]);
        corrupt_output("coff", &[0x64, 0x86, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn object_emission_does_not_invoke_linker() {
        let dir = package("object only");
        success(
            build(&dir)
                .args(["--emit=obj", "--linker=/missing/unused"])
                .output()
                .unwrap(),
        );
    }

    #[test]
    fn run_uses_selected_linker_before_entry() {
        let dir = package("run");
        let out = Command::new(env!("CARGO_BIN_EXE_wolf"))
            .current_dir(&dir)
            .env("WOLF_LD", "/missing/env")
            .args(["run", "--linker=cc", "main.lu"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn assembly_package(dir: &Path) {
        std::fs::write(dir.join("wolf.pkg"), "pkg {\n name: \"ld02b/assembly\"\n version: \"0.0.1\"\n capabilities: [ffi]\n asm: [\"seven source.S\"]\n}\n").unwrap();
        std::fs::write(dir.join("seven source.S"), ".text\n.globl kw_seven\nkw_seven:\n mov $7, %eax\n ret\n.section .note.GNU-stack,\"\",@progbits\n").unwrap();
    }

    #[test]
    fn root_assembly_objects_and_trap_aliases_reach_selected_linker() {
        let dir = package("assembly and trap");
        assembly_package(&dir);
        std::fs::write(dir.join("main.lu"), "extern \"c\" fn kw_seven() -> i64\nextern \"c\" fn wolf_trap(kind: i32, file: i64, file_len: i64, line: i64, col: i64)\nfn main() -> int {\n let n = unsafe { kw_seven() }\n unsafe { wolf_trap(1, 0, 0, 0, 0) }\n n as int\n}\n").unwrap();
        let path = tool(&dir, "printf '%s\\n' \"$@\" > argv.txt\nexec cc \"$@\"");
        for release in [false, true] {
            let mut c = build(&dir);
            c.arg("--linker")
                .arg(&path)
                .arg("--assembler=as")
                .env("CC", "/missing/cc");
            if release {
                c.arg("--release");
            }
            success(c.output().unwrap());
            let args = argv(&dir);
            let all = format!("release={release}\n{}", args.join("\n"));
            let args = after_layout(&args, false, &all);
            let module = if release { "00-c00.o" } else { "00-root.o" };
            assert_eq!(&args[..2], ["-o", "output program"], "{all}");
            assert!(args[2].ends_with(module), "{all}");
            assert!(args[3].ends_with("01-asm-seven source.o"), "{all}");
            assert_eq!(
                &args[args.len() - 2..],
                [
                    "-Wl,--undefined=__wolf_rt_trap_at",
                    "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at"
                ],
                "{all}"
            );
        }
    }

    /// Two functions, so a cold request names something besides the entry.
    const HELPER: &str = "fn helper() -> int { 7 }\nfn main() -> int { helper() }\n";

    /// As [`HELPER`], but the call survives the release tier: the argument is
    /// the argument count, which no optimizer knows, so `helper` (a cold
    /// function is never inlined) stays called and its section stays live
    /// under `--gc-sections`. With no arguments the program exits 7. A
    /// constant `helper` is folded into `main` on the release tier, and its
    /// section is collected: no cold page is left to check.
    const LIVE_HELPER: &str =
        "fn helper(n: int) -> int { n + 7 }\nfn main() -> int { helper(env_args().len) }\n";

    /// [`LIVE_HELPER`]'s package: `env_args` reaches the `env` capability,
    /// which a package declares or does not compile (I13, E1504).
    const LIVE_MANIFEST: &str =
        "pkg {\n name: \"ld02b/test\"\n version: \"0.0.1\"\n capabilities: [env]\n}\n";

    /// A recording driver: its argv, a copy of each staged object and each
    /// generated linker script (they exist only during the link), then cc.
    const RECORD: &str = "printf '%s\\n' \"$@\" > argv.txt\nrm -rf seen\nmkdir seen\nfor a in \"$@\"; do case $a in *.o|*.ld) cp \"$a\" \"seen/${a##*/}\";; esac; done\nexec cc \"$@\"";

    /// `build` with the object cache on.
    fn cached(dir: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_wolf"));
        c.current_dir(dir)
            .env_remove("WOLF_LD")
            .env_remove("CC")
            .args(["build", "main.lu", "-o", "output program"]);
        c
    }

    fn argv(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("argv.txt"))
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The cc-shaped line from `-o` on, exactly as before stable layout, the
    /// same for the platform's default link (`link_staged`) and a selected
    /// linker. Neither carries `-static-libgcc`: GCC's unwinder stays in the
    /// host's `libgcc_s.so.1` (wolf-lang#1242), which `unwind_foreign_lanes`
    /// reads from the other side, from the line its own CC receives.
    fn assert_cc_shaped(args: &[String], all: &str) {
        assert_eq!(&args[..2], ["-o", "output program"], "{all}");
        assert!(args[2].ends_with("00-root.o"), "{all}");
        assert!(args[3].ends_with("libwolf_rt.a"), "{all}");
        assert_eq!(
            &args[4..],
            ["-lpthread", "-ldl", "-lm", "-Wl,--gc-sections"],
            "{all}"
        );
    }

    /// The ordering block wolf puts ahead of every ELF link line, a
    /// selected ligature's included: section sorting, hot.ld, then cold.ld
    /// when functions are marked cold. Returns the line after it.
    fn after_layout<'a>(args: &'a [String], cold: bool, all: &str) -> &'a [String] {
        assert!(args.len() > 5, "no ordering block:\n{all}");
        assert_eq!(
            &args[..4],
            ["-Wl,--sort-section=name", "-Xlinker", "-T", "-Xlinker"],
            "the ordering block first:\n{all}"
        );
        assert!(args[4].ends_with("/hot.ld"), "{all}");
        let mut rest = &args[5..];
        if cold {
            assert_eq!(&rest[..3], ["-Xlinker", "-T", "-Xlinker"], "{all}");
            assert!(rest[3].ends_with("/cold.ld"), "{all}");
            rest = &rest[4..];
        }
        rest
    }

    /// The linked image's `.wolf.cold`: whole 4 KiB pages, holding `helper`.
    fn cold_pages(exe: &Path, all: &str) {
        use object::{Object, ObjectSection, ObjectSymbol};
        let bytes = std::fs::read(exe).unwrap();
        let file = object::File::parse(&*bytes).unwrap();
        let cold = file
            .section_by_name(".wolf.cold")
            .unwrap_or_else(|| panic!("no .wolf.cold in the image:\n{all}"));
        let (start, size) = (cold.address(), cold.size());
        assert!(
            size > 0 && start.is_multiple_of(4096) && size.is_multiple_of(4096),
            ".wolf.cold at {start:#x}, {size:#x} bytes:\n{all}"
        );
        assert!(
            file.symbols()
                .any(|s| s.name().is_ok_and(|n| n.starts_with("_Whelper$"))
                    && (start..start + size).contains(&s.address())),
            "helper is not in .wolf.cold:\n{all}"
        );
    }

    /// The linked image's `.text.wolf`, where the keyed functions went.
    fn text_wolf(exe: &Path, all: &str) {
        use object::{Object, ObjectSection};
        let bytes = std::fs::read(exe).unwrap();
        let file = object::File::parse(&*bytes).unwrap();
        assert!(
            file.section_by_name(".text.wolf")
                .is_some_and(|s| s.size() > 0),
            "no .text.wolf in the image:\n{all}"
        );
    }

    /// Stable-layout input sections over every staged object the recording
    /// driver kept.
    fn ordered_in_seen(dir: &Path) -> usize {
        std::fs::read_dir(dir.join("seen"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "o"))
            .map(|p| ordered_sections(&p))
            .sum()
    }

    /// Stable-layout input sections (hot or cold) in one staged object.
    fn ordered_sections(path: &Path) -> usize {
        use object::{Object, ObjectSection};
        let bytes = std::fs::read(path).unwrap();
        let file = object::File::parse(&*bytes).unwrap();
        file.sections()
            .filter(|s| {
                s.name()
                    .is_ok_and(|n| n.starts_with(".text.wolf.") || n.starts_with(".wolf.cold."))
            })
            .count()
    }

    fn runs_seven(dir: &Path) {
        assert_eq!(
            Command::new(dir.join("output program"))
                .status()
                .unwrap()
                .code(),
            Some(7)
        );
    }

    /// A cold request through ligature links (ligature#51 owns whole pages
    /// for `.wolf.cold`), selected through `--linker` or `WOLF_LD`, quiet or
    /// verbose, with no note that the guarantee does not apply.
    #[test]
    fn ligature_links_cold_requests_whatever_the_verbosity() {
        let dir = package("ligature cold");
        std::fs::write(dir.join("main.lu"), HELPER).unwrap();
        let path = tool(&dir, RECORD);
        for (verbose, environment) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut c = build(&dir);
            c.args(["--cold-function", "helper"])
                .env("CC", fallback(&dir));
            if environment {
                c.env("WOLF_LD", &path);
            } else {
                c.arg("--linker").arg(&path);
            }
            if verbose {
                c.arg("--verbose");
            }
            let out = c.output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            let leg = format!("verbose={verbose} environment={environment}");
            assert!(
                out.status.success(),
                "{leg}: exit {:?}: {err}",
                out.status.code()
            );
            assert!(
                !err.contains("stable layout guarantee does not apply"),
                "{leg}: {err}"
            );
            let args = argv(&dir);
            let all = format!("{leg}\n{}", args.join("\n"));
            assert_cc_shaped(after_layout(&args, true, &all), &all);
            assert!(!dir.join("cc-was-called").exists(), "{leg}");
            cold_pages(&dir.join("output program"), &all);
            runs_seven(&dir);
        }
    }

    /// ligature receives the stable layout like any selected driver: ordered
    /// objects and the ordering scripts, through the object cache both ways
    /// (a system driver's cached objects are ligature's too), and an ordinary
    /// or verbose build says nothing about the guarantee.
    #[test]
    fn ligature_takes_the_stable_layout_and_says_nothing() {
        let dir = package("ligature layout");
        std::fs::write(dir.join("main.lu"), HELPER).unwrap();
        let ligature = tool(&dir, RECORD);
        let system = script(&dir.join("system driver"), "system cc", RECORD);
        for round in 0..2 {
            for (name, driver) in [("system cc", &system), ("ligature", &ligature)] {
                let out = cached(&dir).arg("--linker").arg(driver).output().unwrap();
                let err = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(out.status.success(), "{err}");
                assert_eq!(err, "", "round {round}: an ordinary {name} build is silent");
                let args = argv(&dir);
                let all = format!("round {round}, {name}\n{}", args.join("\n"));
                assert_cc_shaped(after_layout(&args, false, &all), &all);
                assert!(
                    ordered_sections(&dir.join("seen/00-root.o")) > 0,
                    "{name} links ordered objects:\n{all}"
                );
                assert!(
                    dir.join("seen/hot.ld").exists() && !dir.join("seen/cold.ld").exists(),
                    "{all}"
                );
                runs_seven(&dir);
            }
        }
        let out = build(&dir)
            .arg("--verbose")
            .arg("--linker")
            .arg(&ligature)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{err}");
        assert!(
            !err.contains("stable layout guarantee does not apply"),
            "{err}"
        );
        runs_seven(&dir);
    }

    #[test]
    fn system_linker_paths_receive_the_ordering_scripts() {
        let dir = package("system layout");
        std::fs::write(dir.join("main.lu"), HELPER).unwrap();
        let system = script(
            &dir.join("linker with spaces and 'quote"),
            "system cc",
            RECORD,
        );
        // A driver named `ligature` is one more selected driver (ligature#51).
        let ligature = tool(&dir, RECORD);
        for (driver, how, cold) in [
            (&system, "CC", false),
            (&system, "CC", true),
            (&system, "--linker", false),
            (&system, "--linker", true),
            (&ligature, "--linker", false),
            (&ligature, "--linker", true),
            (&ligature, "WOLF_LD", false),
            (&ligature, "WOLF_LD", true),
        ] {
            let default_path = how == "CC";
            let mut c = build(&dir);
            match how {
                "CC" => {
                    c.env("CC", driver);
                }
                "--linker" => {
                    c.arg("--linker").arg(driver).env("CC", "/missing/cc");
                }
                _ => {
                    c.env("WOLF_LD", driver).env("CC", "/missing/cc");
                }
            }
            if cold {
                c.args(["--cold-function", "helper"]);
            }
            success(c.output().unwrap());
            let args = argv(&dir);
            let all = format!(
                "{} through {how}, cold={cold}\n{}",
                driver.display(),
                args.join("\n")
            );
            // The ordering block first: section sorting, then each script.
            assert_eq!(
                &args[..4],
                ["-Wl,--sort-section=name", "-Xlinker", "-T", "-Xlinker"],
                "{all}"
            );
            assert!(args[4].ends_with("/hot.ld"), "{all}");
            let mut rest = &args[5..];
            if cold {
                assert_eq!(&rest[..3], ["-Xlinker", "-T", "-Xlinker"], "{all}");
                assert!(rest[3].ends_with("/cold.ld"), "{all}");
                rest = &rest[4..];
            }
            // Then the cc-shaped line unchanged; the default link may ask for lld.
            if default_path && rest.last().is_some_and(|a| a == "-fuse-ld=lld") {
                rest = &rest[..rest.len() - 1];
            }
            assert_cc_shaped(rest, &all);
            let hot = std::fs::read_to_string(dir.join("seen/hot.ld")).unwrap();
            assert!(
                hot.contains("*(SORT_BY_NAME(.text.wolf.*))")
                    && hot.contains("INSERT BEFORE .text"),
                "{hot}"
            );
            let cold_script = dir.join("seen/cold.ld");
            if cold {
                let text = std::fs::read_to_string(&cold_script).unwrap();
                assert!(
                    text.contains("*(SORT_BY_NAME(.wolf.cold.*))")
                        && text.contains("INSERT AFTER .text"),
                    "{text}"
                );
            } else {
                assert!(!cold_script.exists(), "{all}");
            }
            assert!(ordered_sections(&dir.join("seen/00-root.o")) > 0, "{all}");
            runs_seven(&dir);
        }
    }

    #[test]
    fn every_root_manifest_program_links_with_real_ligature_on_both_tiers() {
        let linker = std::env::var_os("WOLF_TEST_LIGATURE")
            .expect("real ligature is required: run ci/build-test-ligature and ci/fetch-test-link-bundle (ligature#13)");
        let rt = std::env::var_os("WOLF_TEST_LIGATURE_RT").expect("matching musl runtime required");
        assert!(Path::new(&linker).is_file());
        assert!(Path::new(&rt).is_file());
        let cases = [
            ("exit", "fn main() -> int { 7 }\n", 7, ""),
            (
                "hello",
                "fn main() { print(\"ld02b hello\") }\n",
                0,
                "ld02b hello\n",
            ),
            (
                "assembly",
                "extern \"c\" fn kw_seven() -> i64\nfn main() -> int {\n let n = unsafe { kw_seven() }\n n as int\n}\n",
                7,
                "",
            ),
        ];
        // Compile every fixture on both tiers before the expensive links.
        // A source error must not hide behind several long real-tool calls.
        for (name, source, _, _) in cases {
            let dir = package(&format!("preflight {name}"));
            std::fs::write(dir.join("main.lu"), source).unwrap();
            if name == "assembly" {
                assembly_package(&dir);
            }
            for release in [false, true] {
                let mut c = build(&dir);
                c.args(["--emit=obj", "--assembler=as"]);
                if release {
                    c.arg("--release");
                }
                success(c.output().unwrap());
            }
        }
        for (name, source, code, stdout) in cases {
            let dir = package(&format!("real {name}"));
            std::fs::write(dir.join("main.lu"), source).unwrap();
            if name == "assembly" {
                assembly_package(&dir);
            }
            for release in [false, true] {
                let mut c = build(&dir);
                c.arg("--assembler=as")
                    .arg("--linker")
                    .arg(&linker)
                    .env("WOLF_RT_LIB", &rt)
                    .env("CC", "/missing/cc");
                if release {
                    c.arg("--release");
                }
                let tier = if release { "release" } else { "native" };
                let started = std::time::Instant::now();
                let start_unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis();
                eprintln!(
                    "LINK_CASE_START scope=BUILD+LINK program={name} tier={tier} start_unix_ms={start_unix_ms}"
                );
                let output = c.output();
                eprintln!(
                    "LINK_CASE_END scope=BUILD+LINK program={name} tier={tier} elapsed_ms={} status={:?}",
                    started.elapsed().as_millis(),
                    output.as_ref().map(|out| out.status.code())
                );
                success(output.unwrap());
                let exe = dir.join("output program");
                success(
                    Command::new(&linker)
                        .arg("verify")
                        .arg(&exe)
                        .output()
                        .unwrap(),
                );
                let out = Command::new(&exe).output().unwrap();
                assert_eq!(out.status.code(), Some(code), "{name} release={release}");
                assert_eq!(out.stdout, stdout.as_bytes());
                assert!(
                    out.stderr.is_empty(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                eprintln!("PASS: real ligature root-manifest program {name}, release={release}");
            }
        }
    }

    /// The real ligature `ci/build-test-ligature` pins, and its matching
    /// musl runtime (`ci/fetch-test-link-bundle`).
    fn real_ligature() -> (std::ffi::OsString, std::ffi::OsString) {
        let linker = std::env::var_os("WOLF_TEST_LIGATURE")
            .expect("real ligature is required: run ci/build-test-ligature and ci/fetch-test-link-bundle (ligature#13)");
        let rt = std::env::var_os("WOLF_TEST_LIGATURE_RT").expect("matching musl runtime required");
        assert!(Path::new(&linker).is_file());
        assert!(Path::new(&rt).is_file());
        (linker, rt)
    }

    /// A recording driver named `ligature` in front of the real one: its argv
    /// and copies of the staged objects and scripts, then the real link.
    fn real_wrapper(dir: &Path, real: &std::ffi::OsStr) -> PathBuf {
        let real = Path::new(real).display().to_string();
        assert!(!real.contains('\''), "{real}");
        tool(
            dir,
            &format!(
                "printf '%s\\n' \"$@\" > argv.txt\nrm -rf seen\nmkdir seen\nfor a in \"$@\"; do case $a in *.o|*.ld) cp \"$a\" \"seen/${{a##*/}}\";; esac; done\nexec '{real}' \"$@\""
            ),
        )
    }

    /// wolf-lang#1355's witness: the pinned ligature receives the stable
    /// layout's line, links the ordered objects, and its image passes wolf's
    /// own check of the function symbols (the build fails otherwise), on both
    /// tiers, with and without a cold function that is still called there.
    #[test]
    fn the_pinned_ligature_takes_the_stable_layout_and_passes_its_check() {
        let (real, rt) = real_ligature();
        for release in [false, true] {
            for cold in [false, true] {
                let dir = package(&format!("real layout release={release} cold={cold}"));
                std::fs::write(dir.join("wolf.pkg"), LIVE_MANIFEST).unwrap();
                std::fs::write(dir.join("main.lu"), LIVE_HELPER).unwrap();
                let wrapper = real_wrapper(&dir, &real);
                let mut c = build(&dir);
                c.arg("--linker")
                    .arg(&wrapper)
                    .env("WOLF_RT_LIB", &rt)
                    .env("CC", "/missing/cc");
                if release {
                    c.arg("--release");
                }
                if cold {
                    c.args(["--cold-function", "helper"]);
                }
                let out = c.output().unwrap();
                let err = String::from_utf8_lossy(&out.stderr).into_owned();
                // A build that stops before its link leaves no argv.txt: say so with wolf's own words.
                assert!(
                    dir.join("argv.txt").exists(),
                    "release={release} cold={cold}: the build never ran the linker, exit {:?}:\n{err}",
                    out.status.code()
                );
                let args = argv(&dir);
                let all = format!(
                    "release={release} cold={cold}\n{}\nstderr:\n{err}",
                    args.join("\n")
                );
                let rest = after_layout(&args, cold, &all);
                assert_eq!(&rest[..2], ["-o", "output program"], "{all}");
                assert!(out.status.success(), "exit {:?}:\n{all}", out.status.code());
                assert!(ordered_in_seen(&dir) > 0, "ordered objects:\n{all}");
                let exe = dir.join("output program");
                text_wolf(&exe, &all);
                if cold {
                    cold_pages(&exe, &all);
                }
                success(
                    Command::new(&real)
                        .arg("verify")
                        .arg(&exe)
                        .output()
                        .unwrap(),
                );
                runs_seven(&dir);
                eprintln!("PASS: the pinned ligature, release={release} cold={cold}");
            }
        }
    }

    /// The pinned ligature strips (ligature#55): `--strip=debug` leaves no
    /// `.debug_*` section and keeps the symbol table, `--strip=all` leaves
    /// neither, and the program runs.
    #[test]
    fn the_pinned_ligature_strips() {
        let (real, rt) = real_ligature();
        for (level, flag, symtab) in [
            ("--strip=debug", "-Wl,--strip-debug", true),
            ("--strip=all", "-Wl,--strip-all", false),
        ] {
            let dir = package(&format!("real strip {level}"));
            std::fs::write(dir.join("main.lu"), HELPER).unwrap();
            let wrapper = real_wrapper(&dir, &real);
            let out = build(&dir)
                .arg(level)
                .arg("--linker")
                .arg(&wrapper)
                .env("WOLF_RT_LIB", &rt)
                .env("CC", "/missing/cc")
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(
                out.status.success(),
                "{level}: exit {:?}: {err}",
                out.status.code()
            );
            let args = argv(&dir);
            assert!(
                args.iter().any(|a| a == flag),
                "{level}: {flag} not passed:\n{}",
                args.join("\n")
            );
            use object::{Object, ObjectSection};
            let bytes = std::fs::read(dir.join("output program")).unwrap();
            let file = object::File::parse(&*bytes).unwrap();
            let debug: Vec<_> = file
                .sections()
                .filter_map(|s| s.name().ok().map(str::to_owned))
                .filter(|n| n.starts_with(".debug_"))
                .collect();
            assert!(debug.is_empty(), "{level}: {debug:?}");
            assert_eq!(file.section_by_name(".symtab").is_some(), symtab, "{level}");
            runs_seven(&dir);
            eprintln!("PASS: the pinned ligature, {level}");
        }
    }
}
