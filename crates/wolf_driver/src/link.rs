//! Opt-in cc-shaped linker seam. The platform's default link remains in
//! main::link_staged; a selected tool is invoked once and never falls back.
use std::path::{Path, PathBuf};

pub fn selection(cli: Option<&Path>, env: Option<std::ffi::OsString>) -> Option<PathBuf> {
    cli.map(Path::to_path_buf)
        .or_else(|| env.filter(|value| !value.is_empty()).map(PathBuf::from))
}

/// What a hosted Linux link uses when neither `--linker` nor `WOLF_LD` names
/// a linker: the ligature installed beside `wolf`, where its runtime archive
/// and std are found too (W1). Elsewhere, and without one, today's link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultLinker {
    /// Link with the ligature beside wolf.
    Ligature(PathBuf),
    /// A `ligature` is beside wolf but is not used, for the reason given; the
    /// link is today's.
    PassedOver(PathBuf, &'static str),
    /// `--strip` was asked, which ligature cannot do yet, and it is the only
    /// linker installed: the build stops by name (CANNOT_STRIP).
    CannotStrip(PathBuf),
    /// Nothing beside wolf, or not Linux: today's link.
    Platform,
}

/// The default for a hosted link; `strip` is whether `--strip` was asked,
/// which ligature cannot do yet, so the link keeps today's tool for it.
pub fn default_linker(strip: bool) -> DefaultLinker {
    if !cfg!(target_os = "linux") {
        return DefaultLinker::Platform;
    }
    let Some(candidate) = beside_wolf() else {
        return DefaultLinker::Platform;
    };
    if std::fs::symlink_metadata(&candidate).is_err() {
        return DefaultLinker::Platform;
    }
    if !executable(&candidate) {
        return DefaultLinker::PassedOver(candidate, "not executable");
    }
    if strip {
        if !cc_installed() {
            return DefaultLinker::CannotStrip(candidate);
        }
        return DefaultLinker::PassedOver(candidate, "ligature cannot strip yet (`--strip`)");
    }
    DefaultLinker::Ligature(candidate)
}

/// The linker a hosted link runs, if not today's: `--linker`, then
/// `WOLF_LD`, then the ligature beside wolf (on Linux).
pub fn effective(
    cli: Option<&Path>,
    env: Option<std::ffi::OsString>,
    strip: bool,
) -> Option<PathBuf> {
    selection(cli, env).or_else(|| match default_linker(strip) {
        DefaultLinker::Ligature(path) => Some(path),
        DefaultLinker::PassedOver(..) | DefaultLinker::CannotStrip(_) | DefaultLinker::Platform => {
            None
        }
    })
}

/// Why a `--strip` build stops where the ligature beside wolf is the only
/// linker (PAX once cc and ld.lld leave the image).
pub const CANNOT_STRIP: &str = "ligature cannot strip yet; no other linker is installed";

/// Whether today's hosted link has a C driver to run: `CC` (a path, or a name
/// on PATH), else `cc` on PATH.
fn cc_installed() -> bool {
    let cc = std::env::var_os("CC")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cc".into());
    let cc = PathBuf::from(cc);
    if cc.components().count() > 1 {
        return executable(&cc);
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| executable(&dir.join(&cc))))
}

/// The first line of `tool --version`, for the note that names the linker
/// (empty when it prints none).
pub fn version_line(tool: &Path) -> String {
    std::process::Command::new(tool)
        .arg("--version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .unwrap_or_default()
}

fn beside_wolf() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("ligature"))
}

/// ligature, the linker this seam was built for, cannot order input sections
/// yet (ligature#38). A selection whose executable is named `ligature` gets
/// the cc-shaped line below unchanged and objects in today's layout; any other
/// selected driver receives the stable-layout arguments.
pub fn is_ligature(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("ligature"))
}

/// The ligature installed beside the running `wolf`: the directory of
/// `current_exe`, where the runtime archive and the std are found too (no PATH
/// search, no ancestor walk). A failed link names it as the linker to use.
pub fn ligature_beside() -> Option<PathBuf> {
    let candidate = beside_wolf()?;
    executable(&candidate).then_some(candidate)
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// What a failed link adds after its own message: the ligature beside `wolf`,
/// unless that ligature is the linker that failed. It never names `cc`: on an
/// image whose `cc` is the link step that failed, that advice leads straight
/// back to the same failure (PAX 6.9's default note did exactly that).
pub fn failure_hint(failed: &Path) -> String {
    match ligature_beside() {
        Some(ligature) if !same_file(&ligature, failed) => format!(
            "; a ligature is installed beside wolf: WOLF_LD={} links with it",
            ligature.display()
        ),
        _ => String::new(),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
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

#[allow(clippy::too_many_arguments)]
pub fn selected(
    linker: &Path,
    paths: &[PathBuf],
    out: &Path,
    rt: &Path,
    verbose: bool,
    trap_hook: bool,
    layout_args: &[std::ffi::OsString],
    strip_flag: Option<&str>,
) -> Result<(), String> {
    let mut command = std::process::Command::new(linker);
    command.args(layout_args);
    command.arg("-o").arg(out).args(paths).arg(rt);
    command.args(["-lpthread", "-ldl", "-lm", "-Wl,--gc-sections"]);
    // `--strip=debug|all` (a selection named ligature refuses it earlier).
    if let Some(flag) = strip_flag {
        command.arg(flag);
    }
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
            "selected linker: {command:?} failed linking {} ({status}){}",
            out.display(),
            failure_hint(linker)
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
