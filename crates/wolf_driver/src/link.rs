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
    /// Nothing beside wolf, or not Linux: today's link.
    Platform,
}

/// The default for a hosted link. The ligature beside wolf takes every link
/// any selected linker takes: the stable layout (ligature#51) and `--strip`
/// (ligature#55).
pub fn default_linker() -> DefaultLinker {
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
    DefaultLinker::Ligature(candidate)
}

/// The linker a hosted link runs, if not today's: `--linker`, then
/// `WOLF_LD`, then the ligature beside wolf (on Linux).
pub fn effective(cli: Option<&Path>, env: Option<std::ffi::OsString>) -> Option<PathBuf> {
    selection(cli, env).or_else(|| match default_linker() {
        DefaultLinker::Ligature(path) => Some(path),
        DefaultLinker::PassedOver(..) | DefaultLinker::Platform => None,
    })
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
    // `--strip=debug|all`.
    if let Some(flag) = strip_flag {
        command.arg(flag);
    }
    if trap_hook {
        command.args([
            "-Wl,--undefined=__wolf_rt_trap_at",
            "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at",
        ]);
    }
    run(linker, command, out, verbose, false)
}

/// The static link (`--static`): `tool` with [`crate::static_link::line`].
pub fn run_static(
    tool: &Path,
    line: &[std::ffi::OsString],
    out: &Path,
    verbose: bool,
) -> Result<(), String> {
    let mut command = std::process::Command::new(tool);
    command.args(line);
    run(tool, command, out, verbose, true)
}

/// Run the link once and hold what it wrote to this host's executables.
fn run(
    linker: &Path,
    mut command: std::process::Command,
    out: &Path,
    verbose: bool,
    is_static: bool,
) -> Result<(), String> {
    let what = if is_static {
        "static link"
    } else {
        "selected linker"
    };
    // A no-output success cannot validate a prior executable.
    match std::fs::remove_file(out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{what}: remove {}: {e}", out.display())),
    }
    let status = crate::status::run_tool(&mut command)
        .map_err(|e| format!("{what}: cannot run {command:?}: {e}"))?;
    if !status.success() {
        return Err(format!(
            "{what}: {command:?} failed linking {} ({status}){}",
            out.display(),
            failure_hint(linker)
        ));
    }
    use object::{Object, ObjectSegment};
    let bytes = std::fs::read(out).map_err(|e| format!("{what}: read {}: {e}", out.display()))?;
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
            "{what}: {command:?} did not produce an ELF64 little-endian {arch:?} executable"
        ));
    }
    if is_static && !crate::static_link::loads_nothing(&bytes) {
        return Err(format!(
            "{what}: {command:?} wrote a program that needs an interpreter, so it is not static"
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
