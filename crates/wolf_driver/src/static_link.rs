//! `wolf build --static` (`[abi.target.static]`): the link of a program that
//! loads no C library, against musl, on Linux x86-64.
//!
//! The objects are the ones every other build makes. The link differs: it
//! names musl's start files and archives itself, in place of the C driver's
//! own, and takes the runtime built for musl. Those six files come from the
//! release's `wolf-rt-<version>-x86_64-unknown-linux-musl` archive.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub use wolf_sema::attrs::MUSL_TARGET as TARGET;

/// What the link reads from the directory of [`Files`].
pub const NAMES: [&str; 6] = [
    "libwolf_rt.a",
    "crt1.o",
    "crti.o",
    "crtn.o",
    "libc.a",
    "libunwind.a",
];

/// Names a directory of [`NAMES`] in place of the one beside `wolf`.
pub const DIR_VAR: &str = "WOLF_STATIC_DIR";

/// The directory the release archive unpacks to.
pub fn archive_stem() -> String {
    format!("wolf-rt-{}-{TARGET}", env!("CARGO_PKG_VERSION"))
}

/// Whether this host makes static programs, or why not.
pub fn supported(os: &str, arch: &str) -> Result<(), String> {
    if (os, arch) == ("linux", "x86_64") {
        Ok(())
    } else {
        Err(format!(
            "--static links for {TARGET}, on Linux x86-64 only; this host is {arch} {os}"
        ))
    }
}

/// The directory that holds [`NAMES`], every one of them seen.
#[derive(Debug, PartialEq, Eq)]
pub struct Files(PathBuf);

impl Files {
    /// `named` ([`DIR_VAR`], unless empty), else the unpacked release archive
    /// in `beside`, the directory `wolf` is in.
    pub fn find(named: Option<OsString>, beside: Option<&Path>) -> Result<Files, String> {
        let stem = archive_stem();
        let dir = match (named.filter(|v| !v.is_empty()), beside) {
            (Some(named), _) => PathBuf::from(named),
            (None, Some(beside)) => beside.join(&stem),
            (None, None) => PathBuf::from(&stem),
        };
        match NAMES.iter().find(|name| !dir.join(name).is_file()) {
            None => Ok(Files(dir)),
            Some(name) => Err(format!(
                "--static: no {name} in {}; unpack the release's {stem}.tar.gz beside `wolf`, or \
                 name its directory in {DIR_VAR}",
                dir.display()
            )),
        }
    }

    fn path(&self, name: &str) -> OsString {
        self.0.join(name).into_os_string()
    }
}

/// The cc-shaped line, without the tool. It does not ask for the table an
/// unwinder looks frames up in (`--eh-frame-hdr`), which a C driver leaves out
/// of a static link: nothing in a compiled program unwinds. A contained trap
/// and a kill leave by a jump, and a panic in the runtime's own part ends the
/// program before anything unwinds (`[conc.task.helper]`).
pub fn line(
    files: &Files,
    objects: &[PathBuf],
    out: &Path,
    layout: &[OsString],
    strip: Option<&str>,
    trap_hook: bool,
) -> Vec<OsString> {
    let mut line: Vec<OsString> = layout.to_vec();
    let mut say = |words: &[&OsStr]| line.extend(words.iter().map(|w| w.to_os_string()));
    say(&["-static".as_ref(), "-nostdlib".as_ref()]);
    say(&["-o".as_ref(), out.as_os_str()]);
    say(&[&files.path("crt1.o"), &files.path("crti.o")]);
    say(&["-Wl,--start-group".as_ref()]);
    for object in objects {
        say(&[object.as_os_str()]);
    }
    say(&[
        &files.path("libwolf_rt.a"),
        &files.path("libc.a"),
        &files.path("libunwind.a"),
    ]);
    say(&["-Wl,--end-group".as_ref(), &files.path("crtn.o")]);
    say(&["-Wl,--gc-sections".as_ref()]);
    if let Some(flag) = strip {
        say(&[flag.as_ref()]);
    }
    if trap_hook {
        say(&[
            "-Wl,--undefined=__wolf_rt_trap_at".as_ref(),
            "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at".as_ref(),
        ]);
    }
    line
}

/// Whether the ELF image `bytes` loads nothing: no interpreter is named.
pub fn loads_nothing(bytes: &[u8]) -> bool {
    use object::read::elf::{FileHeader as _, ProgramHeader as _};
    let Ok(header) = object::elf::FileHeader64::<object::Endianness>::parse(bytes) else {
        return false;
    };
    let Ok(endian) = header.endian() else {
        return false;
    };
    header.program_headers(endian, bytes).is_ok_and(|all| {
        all.iter()
            .all(|p| p.p_type(endian) != object::elf::PT_INTERP)
    })
}

/// The first `import c` or inline C in `package`. C is read with the host's
/// headers, which describe the host's C library and not musl.
pub fn first_c(package: &wolf_sema::Package) -> Option<wolf_span::Span> {
    fn find(node: &wolf_ast::GreenNode) -> Option<wolf_span::Span> {
        use wolf_ast::SyntaxKind::{ImportCDecl, InlineC};
        if matches!(node.kind, ImportCDecl | InlineC) {
            return Some(node.span);
        }
        node.nodes().find_map(find)
    }
    package.files.iter().find_map(|unit| find(&unit.parse.root))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str, names: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wolf-static-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in names {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        dir
    }

    #[test]
    fn only_linux_x86_64_makes_static_programs() {
        assert_eq!(supported("linux", "x86_64"), Ok(()));
        for (os, arch) in [
            ("linux", "aarch64"),
            ("macos", "aarch64"),
            ("windows", "x86_64"),
        ] {
            let why = supported(os, arch).unwrap_err();
            assert!(why.contains(os) && why.contains(arch), "{why}");
        }
    }

    #[test]
    fn a_missing_file_is_named_with_the_archive_that_has_it() {
        let dir = scratch("missing", &NAMES[..4]);
        let why = Files::find(Some(dir.clone().into()), None).unwrap_err();
        assert!(why.contains("no libc.a in"), "{why}");
        assert!(
            why.contains(&archive_stem()) && why.contains(DIR_VAR),
            "{why}"
        );
        for name in &NAMES[4..] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        assert_eq!(
            Files::find(Some(dir.clone().into()), None),
            Ok(Files(dir.clone()))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_variable_is_the_directory_beside_wolf() {
        let why = Files::find(Some("".into()), Some(Path::new("/opt/wolf"))).unwrap_err();
        let beside = Path::new("/opt/wolf").join(archive_stem());
        assert!(why.contains(&beside.display().to_string()), "{why}");
    }

    #[test]
    fn the_line_is_musls_start_files_around_one_group() {
        let files = Files(PathBuf::from("/m"));
        let objects = [PathBuf::from("a.o"), PathBuf::from("b.o")];
        let words = |strip, hook| -> Vec<String> {
            line(
                &files,
                &objects,
                Path::new("prog"),
                &["-Wl,--sort-section=name".into()],
                strip,
                hook,
            )
            .into_iter()
            .map(|w| w.into_string().unwrap().replace('\\', "/"))
            .collect()
        };
        let plain = [
            "-Wl,--sort-section=name",
            "-static",
            "-nostdlib",
            "-o",
            "prog",
            "/m/crt1.o",
            "/m/crti.o",
            "-Wl,--start-group",
            "a.o",
            "b.o",
            "/m/libwolf_rt.a",
            "/m/libc.a",
            "/m/libunwind.a",
            "-Wl,--end-group",
            "/m/crtn.o",
            "-Wl,--gc-sections",
        ];
        assert_eq!(words(None, false), plain);
        let all = words(Some("-Wl,--strip-all"), true);
        assert_eq!(all[..plain.len()], plain);
        assert_eq!(
            all[plain.len()..],
            [
                "-Wl,--strip-all",
                "-Wl,--undefined=__wolf_rt_trap_at",
                "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at",
            ]
        );
    }

    /// An ELF64 header and one program header of type `kind`.
    fn image(kind: u32) -> Vec<u8> {
        let mut b = vec![0u8; 64 + 56];
        b[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        b[32] = 64; // e_phoff
        b[52] = 64; // e_ehsize
        b[54] = 56; // e_phentsize
        b[56] = 1; // e_phnum
        b[64..68].copy_from_slice(&kind.to_le_bytes());
        b
    }

    #[test]
    fn an_image_that_names_an_interpreter_is_not_static() {
        assert!(loads_nothing(&image(object::elf::PT_LOAD)));
        assert!(!loads_nothing(&image(object::elf::PT_INTERP)));
        assert!(!loads_nothing(b"not an image"));
    }
}
