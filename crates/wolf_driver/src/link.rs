//! Opt-in cc-shaped linker seam. The platform's default link remains in
//! main::link_staged; a selected tool is invoked once and never falls back.
use std::path::{Path, PathBuf};

pub fn selection(cli: Option<&Path>, env: Option<std::ffi::OsString>) -> Option<PathBuf> {
    cli.map(Path::to_path_buf)
        .or_else(|| env.filter(|value| !value.is_empty()).map(PathBuf::from))
}

/// ligature, the linker this seam was built for, cannot order input sections
/// yet (ligature#38). A selection whose executable is named `ligature` gets
/// the cc-shaped line below unchanged and objects in today's layout; any other
/// selected driver receives the stable-layout arguments.
pub fn is_ligature(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("ligature"))
}

pub fn supported() -> Result<(), String> {
    if cfg!(windows) {
        Err("selected linker: hosted Windows is unsupported by the cc-shaped ELF seam; use the existing WOLF_LINKER COFF path".into())
    } else if !cfg!(target_os = "linux") {
        Err("selected linker: only native Linux ELF targets are supported; the platform link path is unchanged".into())
    } else {
        Ok(())
    }
}

/// wolf-lang#1243: define `pidfd_spawnp` and `pidfd_getpid` as null in the
/// program itself, on every linux-gnu link the driver makes (the default
/// line and a selected one), so a program needs only what it calls.
///
/// The runtime spawns through the Rust standard library's `Command`, whose
/// glibc `posix_spawn` path declares both as extern-weak statics (Rust
/// 1.97.1, `library/std/src/sys/process/unix/unix.rs`; `weak!` is
/// `#[linkage = "extern_weak"]` on ELF, `sys/pal/unix/weak/weak_linkage.rs`).
/// A link on a glibc 2.39 host finds them in `libc.so.6` and imports both
/// at `GLIBC_2.39`, with a version need the loader enforces, so the program
/// would not start on any older glibc. std reads the two pointers only under
/// `get_create_pidfd()`, the unstable `CommandExt::create_pidfd`, which the
/// runtime never asks for. With both defined null here, a 2.39 link behaves
/// as a pre-2.39 link already does: both pointers null, nothing imported, no
/// version need. Not covered: a program linked by hand against
/// `libwolf_rt.a`, not through the driver.
///
/// If a later std reaches either function on a stable path, a program
/// linked here keeps std's pre-2.39 fallback, which std keeps for the older
/// glibc it supports: it still spawns, without a pidfd. The row
/// `spawn_asks_for_no_pidfd` traces a binary linked as trunk links and fails
/// on any pidfd asked for, so that day is a decision, not a silent change.
///
/// Only linux-gnu: macOS links Mach-O and windows COFF through their own
/// paths, the driver makes no musl or wasm link, and a freestanding target
/// links nothing. Hosted links are for the host, so the flag never reaches a
/// link for another target.
pub fn unversioned_weak() -> &'static [&'static str] {
    if cfg!(all(target_os = "linux", target_env = "gnu")) {
        &[
            "-Wl,--defsym=pidfd_spawnp_planted=0",
            "-Wl,--defsym=pidfd_getpid_planted=0",
        ]
    } else {
        &[]
    }
}

pub fn selected(
    linker: &Path,
    paths: &[PathBuf],
    out: &Path,
    rt: &Path,
    verbose: bool,
    trap_hook: bool,
    layout_args: &[std::ffi::OsString],
) -> Result<(), String> {
    let mut command = std::process::Command::new(linker);
    command.args(layout_args);
    command.arg("-o").arg(out).args(paths).arg(rt);
    command.args(["-lpthread", "-ldl", "-lm", "-Wl,--gc-sections"]);
    command.args(unversioned_weak());
    if trap_hook {
        command.args([
            "-Wl,--undefined=__wolf_rt_trap_at",
            "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at",
        ]);
    }
    // A no-output success cannot validate a prior executable.
    match std::fs::remove_file(out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("selected linker: remove {}: {e}", out.display())),
    }
    let status = crate::status::run_tool(&mut command)
        .map_err(|e| format!("selected linker: cannot run {command:?}: {e}"))?;
    if !status.success() {
        return Err(format!(
            "selected linker: {command:?} failed linking {} ({status})",
            out.display()
        ));
    }
    use object::{Object, ObjectSegment};
    let bytes =
        std::fs::read(out).map_err(|e| format!("selected linker: read {}: {e}", out.display()))?;
    let arch = if cfg!(target_arch = "x86_64") {
        object::Architecture::X86_64
    } else {
        object::Architecture::Aarch64
    };
    let valid = object::File::parse(&*bytes).is_ok_and(|file| {
        file.format() == object::BinaryFormat::Elf
            && file.is_64()
            && file.is_little_endian()
            && file.architecture() == arch
            && matches!(
                file.kind(),
                object::ObjectKind::Executable | object::ObjectKind::Dynamic
            )
            && file.entry() != 0
            && file.segments().any(|segment| {
                matches!(segment.flags(), object::SegmentFlags::Elf { p_flags } if p_flags & 1 != 0)
                    && file
                        .entry()
                        .checked_sub(segment.address())
                        .is_some_and(|offset| {
                            segment.data().is_ok_and(|data| offset < data.len() as u64)
                        })
            })
    });
    if !valid {
        return Err(format!(
            "selected linker: {command:?} did not produce an ELF64 little-endian {arch:?} executable"
        ));
    }
    if verbose {
        eprintln!("wolf build: linked {} with {command:?}", out.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ligature_is_recognized_by_its_executable_name_only() {
        assert!(is_ligature(Path::new("ligature")));
        assert!(is_ligature(Path::new("tools with spaces/ligature")));
        assert!(!is_ligature(Path::new("cc")));
        assert!(!is_ligature(Path::new("ligature-wrapper")));
        assert!(!is_ligature(Path::new("ligature/cc")));
    }

    #[test]
    fn linker_cli_over_environment_over_default() {
        assert_eq!(
            selection(Some(Path::new("cli tool")), Some("env tool".into())),
            Some("cli tool".into())
        );
        assert_eq!(
            selection(None, Some("env tool".into())),
            Some("env tool".into())
        );
        assert_eq!(selection(None, Some("".into())), None);
        assert_eq!(selection(None, None), None);
    }
}
