//! `wolf` — the single toolchain binary (D34).
//!
//! Eventual surface: build run test bench fmt doc lsp dbg add vendor audit
//! publish fix toolchain. v0 grows at s31 (`wolf build|run`); today the
//! binary anchors the crate graph's top, serves the differential protocol
//! (`conform-run`, spec/06 [proto.invoke]) with the deepest implemented
//! phase (typecheck, s13), and fronts the s10 diagnostics engine:
//! `wolf --explain E####` renders the registry entry, and `conform-run`
//! reports diagnostics on stderr in the human CLI format (default) or
//! the diag-schema JSON line format (`--error-format=json`) while stdout
//! keeps the spec/06-minimal observation record. `wolf interface`
//! pretty-prints the s12 `wolfi` module interfaces of a package.

use std::path::{Path, PathBuf};

use wolf_diag::lint::{AllowRegion, Level, LintLevels, Selector};
use wolf_diag::{Diagnostic, HumanReporter, JsonReporter, RenderOptions, Reporter, Sources};

// Keep diagnostics byte-identical while serializing them with the transient status line.
macro_rules! eprintln { ($($arg:tt)*) => { crate::status::output(|| std::eprintln!($($arg)*)) }; }
macro_rules! eprint { ($($arg:tt)*) => { crate::status::output(|| std::eprint!($($arg)*)) }; }
macro_rules! println { ($($arg:tt)*) => { crate::status::output(|| std::println!($($arg)*)) }; }
macro_rules! print { ($($arg:tt)*) => { crate::status::output(|| std::print!($($arg)*)) }; }

mod asm;
mod checked_budget;
mod cimport_cmd;
mod code_layout;
mod doc_cmd;
mod doctest_cmd;
mod help;
mod link;
mod pkg_cmd;
mod pool;
mod prelude_cmd;
mod profile_cmd;
mod record_files;
#[cfg(test)]
mod refusal_tests;
mod script_cmd;
mod static_link;
mod status;
mod test_cmd;

/// The reference-interpreter pairing (r01 criteria row 7), read from
/// the one file that defines it. The constants this replaces were
/// hand-stamped "at tag time" and went three releases stale (#87);
/// `PAIRING` is updated with the differential ritual, and the pairing
/// test fails the gauntlet when the sibling lupin disagrees with it.
const PAIRING: &str = include_str!("../PAIRING");

/// The build's git commit (short sha), stamped as a compile-time env by
/// the invocation that built the binary — `cargo xtask dist` and the
/// release pipeline — never by a build script (D33 bans them; lupin's
/// r02 build.rs shape is adopted with the probe moved into the builder).
/// Absent means unstamped: a plain `cargo build` is a dev build that
/// cannot name its commit, and says so.
const BUILD_COMMIT: Option<&str> = option_env!("WOLF_COMMIT");

/// D57 (r03): true only when the builder stamped this build as made
/// exactly at this crate version's own `v{version}` release tag
/// (`WOLF_RELEASE=v{version}`, set by xtask's tag probe) AND the commit
/// is known. A stale stamp for some other version claims nothing.
fn build_is_release() -> bool {
    option_env!("WOLF_RELEASE") == Some(concat!("v", env!("CARGO_PKG_VERSION")))
        && BUILD_COMMIT.is_some()
}

/// The version token this build answers for itself — `--version`'s first
/// word after the command name, and the observation record's
/// `impl_version` (r03 target 3: the record carries the commit identity).
///
/// D57: a build made exactly at its own release tag prints the bare
/// crate version; every other build — trunk, branch, or no stamp at
/// all — carries `+dev.<commit>` and never claims the release.
/// Unverifiable is dev: no stamp means no release claim.
fn version_identity(version: &str, commit: Option<&str>, release: bool) -> String {
    if release {
        version.to_string()
    } else {
        format!("{version}+dev.{}", commit.unwrap_or("unknown"))
    }
}

/// `--version`'s first line: `wolf <identity> (wolfgang[, pin <commit>])`.
/// The pin clause names the wolf-lang commit the binary was built from,
/// in the exact `pin <hex>` shape wolf-std's doctor already parses from
/// a first line — so provenance becomes verifiable from the binary
/// itself (retiring the sc24-era "trusted from acquisition" WARN at
/// wolf-std's next bump). Additive: name and version tokens keep their
/// r01 positions. An unstamped build has no pin clause to offer.
fn own_version_line(version: &str, commit: Option<&str>, release: bool) -> String {
    let identity = version_identity(version, commit, release);
    match commit {
        Some(c) => format!("wolf {identity} (wolfgang, pin {c})"),
        None => format!("wolf {identity} (wolfgang)"),
    }
}

/// (version, pin) out of [`PAIRING`]. Panics on a malformed file —
/// a build whose own version output cannot be trusted should not run.
fn pairing() -> (String, String) {
    let mut version = None;
    let mut pin = None;
    for line in PAIRING.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("lupin-version =") {
            version = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("lupin-pin =") {
            pin = Some(v.trim().to_string());
        }
    }
    (
        version.expect("PAIRING names lupin-version"),
        pin.expect("PAIRING names lupin-pin"),
    )
}

/// The toolchain's OWN text — `--version`, `--help`, `--explain`,
/// `--man`, `--completions` — written to stdout without `print!`'s
/// panic (wolf-lang#282). `wolf --version | head -1` closes the pipe
/// after one line; Rust ignores SIGPIPE at startup, so the second
/// line's write answers EPIPE and `println!` panics with `failed
/// printing to stdout: Broken pipe`, on every shell that reads one
/// line of the version (the book's rig, the tap, lobo's stamp check).
/// An early-closing reader has all it asked for: EPIPE here is a
/// quiet exit 0, nothing on stderr — lupin's posture under the same
/// pipe. Any OTHER write failure is still a failure, reported and
/// exit 1: this helper narrows exactly one error kind on exactly the
/// paths whose output is the toolchain's, never a program's.
fn emit(text: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let done = out.write_all(text.as_bytes()).and_then(|()| out.flush());
    if let Err(e) = done {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("wolf: cannot write to stdout: {e}");
        std::process::exit(1);
    }
}

/// s232 (wolf-lang#681, `[os.signal.ignored]`): the SIGPIPE disposition
/// this process was started with, read before `main` — Rust's runtime
/// sets SIGPIPE to ignored before `main` runs, and a checked program's
/// `os_signal_ignored` must answer what the program inherited, not what
/// Rust chose for `wolf`. A start-up constructor (ELF `.init_array`,
/// Mach-O `__mod_init_func`) runs before the runtime's set-up; it makes
/// one read-only `sigaction` query and stores one flag.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod inherited_sigpipe {
    extern "C" fn record() {
        // SAFETY: a read-only query (null new action) into a zeroed struct.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) == 0 {
                wolf_mem::ubcheck::record_inherited_sigpipe(old.sa_sigaction == libc::SIG_IGN);
            }
        }
    }

    #[used]
    #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
    #[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
    static RECORD: extern "C" fn() = record;
}

fn main() {
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let run_mode = raw.first().is_some_and(|a| a == "run");
    let args: Vec<String> = raw
        .iter()
        .map(|a| match a.to_str() {
            Some(s) => s.to_string(),
            None if run_mode => a.to_string_lossy().into_owned(),
            None => {
                eprintln!("wolf: compiler arguments must be UTF-8");
                std::process::exit(2);
            }
        })
        .collect();
    // `wolf <command> --help` (#250). Only in the SECOND position: in
    // run mode everything after the entry file is the program's own
    // argv, and a toolchain that swallows a program's `--help` is a
    // worse bug than the one this fixes.
    if let (Some(cmd), Some(flag)) = (args.first(), args.get(1))
        && (flag == "--help" || flag == "-h")
        && help::find(cmd).is_some()
    {
        emit(&help::command_help(cmd));
        return;
    }
    // wolf-lang#1487: size the worker pool from WOLF_JOBS before anything
    // parallel runs, and refuse a malformed value for every command.
    pool::configure();
    match args.first().map(String::as_str) {
        // D38: the compiler is named wolfgang; the command stays `wolf`.
        // First line: the build's own identity (D57, r03) — bare version
        // only at the release tag, `+dev.<commit>` everywhere else, and
        // the build commit as a doctor-parseable pin clause when known.
        // Second line: the release pairing (r01 criteria row 7) — lupin is
        // the reference interpreter this release was differentially tested
        // against, read from the one PAIRING file (#87).
        Some("--version") => {
            let own = own_version_line(env!("CARGO_PKG_VERSION"), BUILD_COMMIT, build_is_release());
            let (lupin_version, lupin_pin) = pairing();
            emit(&format!(
                "{own}\npaired with lupin {lupin_version} (reference interpreter), pin {lupin_pin}\n"
            ));
        }
        Some("--explain") => explain(&args[1..]),
        // The front door (#250). `wolf help build` and `wolf build
        // --help` are the same question, so they get the same answer.
        Some("--help" | "-h" | "help") => match args.get(1).map(String::as_str) {
            None | Some("--help" | "-h" | "help") => emit(&help::overview()),
            Some(name) if help::find(name).is_some() => {
                emit(&help::command_help(name));
            }
            Some(name) => {
                eprintln!("{}", help::not_a_command(name));
                std::process::exit(2);
            }
        },
        // Generated from the one verb table, so a packager has a man
        // page and completions to install without either being a
        // hand-kept copy that goes stale.
        Some("--man") => emit(&help::man_page(env!("CARGO_PKG_VERSION"))),
        Some("--completions") => match args.get(1).map(String::as_str) {
            Some(shell) => match help::completions(shell) {
                Some(script) => emit(&script),
                None => {
                    eprintln!(
                        "wolf --completions: no completion for `{shell}` (have: {})",
                        help::SHELLS.join(", ")
                    );
                    std::process::exit(2);
                }
            },
            None => {
                eprintln!(
                    "wolf --completions: name a shell ({})",
                    help::SHELLS.join(", ")
                );
                std::process::exit(2);
            }
        },
        Some("build") => build(&args[1..]),
        Some("run") => run(&args[1..], &raw[1..]),
        Some("fix") => fix(&args[1..]),
        Some("test") => test_cmd::test_cmd(&args[1..]),
        Some("conform-run") => conform_run(&args[1..]),
        Some("interface") => interface(&args[1..]),
        Some("audit-surface") => audit_surface(&args[1..]),
        // s212 (ruling #39 = B): the ambient names as data.
        Some("prelude") => emit(&prelude_cmd::prelude(&args[1..])),
        // c10: the C header importer (s46). Runs a worker process; the
        // compiler never links a C frontend.
        Some("c-import") => cimport_cmd::c_import(&args[1..]),
        Some("fmt") => fmt(&args[1..]),
        Some("lsp") => lsp(&args[1..]),
        // The s51 package verbs (D34: the names are forever).
        Some("add") => pkg_cmd::add(&args[1..]),
        Some("rm") => pkg_cmd::rm(&args[1..]),
        Some("update") => pkg_cmd::update(&args[1..]),
        Some("audit") => pkg_cmd::audit(&args[1..]),
        Some("tree") => pkg_cmd::tree(&args[1..]),
        Some("why") => pkg_cmd::why(&args[1..]),
        // s53: documentation and the script-mode cache.
        Some("doc") => doc_cmd::doc(&args[1..]),
        Some("cache") => script_cmd::cache(&args[1..]),
        Some("profile") => profile_cmd::profile(&args[1..]),
        Some("init") => pkg_cmd::init(&args[1..]),
        // D34: the single binary grows per-campaign; stubs are honest.
        Some("vendor") => pkg_cmd::vendor(&args[1..]),
        Some("publish") => pkg_cmd::publish(&args[1..]),
        Some(cmd @ ("bench" | "dbg")) => {
            eprintln!("wolf {cmd}: not yet (grows at its own campaign; D34's single binary)");
            std::process::exit(2);
        }
        // The old one-line list of twenty-three verbs told a stranger
        // nothing and had nowhere to send them. Nothing at all is
        // someone at the front door, so they get the front door; a word
        // that is not a verb is a typo, so they get the near-miss and a
        // pointer, not a wall of text (VOICE rule 4).
        None => {
            print!("{}", help::overview());
            std::process::exit(2);
        }
        Some(cmd) => {
            eprintln!("{}", help::not_a_command(cmd));
            std::process::exit(2);
        }
    }
}

/// `wolf lsp` — the compiler serving the Language Server Protocol over
/// stdio (s52 v0, D34: one process, one truth). `--stdio` is accepted
/// for clients that pass the conventional channel flag; sockets are
/// s57's attachment story.
///
/// The std root resolves exactly as `wolf build`'s does (s235,
/// wolf-lang#724), by the same functions: `--std-root <dir>`, then
/// `WOLF_STD` — read once here, a root that is not a directory exiting
/// 2 with build's message — then, per package, a `wolf.pkg` `std` path
/// dependency beside the entry and the `std/` beside this binary
/// ([`lsp_package_roots`]). Without it, every std data-type method was a
/// false E0301 in the editor while the build was clean.
fn lsp(args: &[String]) {
    let (args, explicit) = match take_std_root(args).and_then(|(a, f)| {
        let root = effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wolf lsp: {e}");
            std::process::exit(2);
        }
    };
    for a in &args {
        if a != "--stdio" {
            eprintln!("wolf lsp: unknown flag `{a}` (v0 serves stdio only)");
            std::process::exit(2);
        }
    }
    let roots: wolf_query::RootsResolver =
        std::sync::Arc::new(move |root: &Path| lsp_package_roots(root, explicit.as_deref()));
    match wolf_lsp::run_stdio_with(Some(roots)) {
        // The lifecycle's exit code: 0 only when `exit` followed
        // `shutdown`; a bare `exit` is 1 (LSP spec).
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("wolf lsp: {e}");
            std::process::exit(1);
        }
    }
}

/// `wolf fmt <paths…>` — the zero-option formatter (s11, D34).
///
/// Files and directories (recursing into `*.lu`) reformat in place;
/// `-` formats stdin to stdout; `--check` rewrites nothing and exits
/// nonzero listing files that are not canonical. There are no other
/// flags, deliberately: one canonical style, fixed by spec/01 §7 and
/// versioned per the D36 stability policy (`wolf_fmt::STYLE_VERSION`)
/// — requests to configure are answered with the D34 rationale, not an
/// option.
fn fmt(args: &[String]) {
    let mut check = false;
    let mut paths: Vec<String> = Vec::new();
    for a in args {
        match a.as_str() {
            "--check" => check = true,
            "-" => paths.push("-".to_string()),
            _ if a.starts_with("--") => {
                eprintln!(
                    "wolf fmt: unknown flag `{a}` — wolf fmt has no options (D34): \
                     one canonical style, so no codebase ever argues about it"
                );
                std::process::exit(2);
            }
            _ => paths.push(a.clone()),
        }
    }
    if paths.is_empty() {
        crate::help::usage_exit("fmt");
    }

    let mut sm = wolf_span::SourceMap::new();
    let mut sources = Sources::new();
    let mut unformatted: Vec<String> = Vec::new();
    let mut partials: Vec<Diagnostic> = Vec::new();
    let mut failed = false;

    let mut files: Vec<std::path::PathBuf> = Vec::new();
    let mut use_stdin = false;
    for p in &paths {
        if p == "-" {
            use_stdin = true;
            continue;
        }
        let path = std::path::PathBuf::from(p);
        if path.is_dir() {
            collect_lu(&path, &mut files);
        } else if path.is_file() {
            files.push(path);
        } else {
            eprintln!("wolf fmt: no such file or directory: {p}");
            std::process::exit(2);
        }
    }
    files.sort();

    if use_stdin {
        use std::io::Read;
        let mut src = Vec::new();
        if std::io::stdin().read_to_end(&mut src).is_err() {
            eprintln!("wolf fmt: failed reading stdin");
            std::process::exit(2);
        }
        let id = sm.intern(Path::new("<stdin>"));
        sources.add(id, "<stdin>".to_string(), &src);
        let out = wolf_fmt::format_source(id, &src);
        if check {
            if out.text != src || out.partial {
                unformatted.push("<stdin>".to_string());
            }
        } else {
            use std::io::Write;
            let _ = std::io::stdout().write_all(&out.text);
        }
        if out.partial {
            partials.extend(out.diagnostics);
            partials.push(partial_diag(id, &src));
        }
    }

    for f in &files {
        let display = f.display().to_string().replace('\\', "/");
        let src = match std::fs::read(f) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("wolf fmt: read {display}: {e}");
                failed = true;
                continue;
            }
        };
        let id = sm.intern(f);
        sources.add(id, display.clone(), &src);
        // A manifest is wolf-literal DATA, not a program: `wolf fmt`
        // validates it with the manifest parser and leaves the bytes
        // alone (identity round-trip — s51). A canonical manifest
        // style would have to reprint from the typed Manifest, which
        // is lossy over comments and carried-but-inert keys; until a
        // lossless literal-CST formatter exists, honesty beats
        // mangling a manifest through the program grammar.
        if f.file_name().is_some_and(|n| n == "wolf.pkg") {
            let text = String::from_utf8_lossy(&src);
            let (_, diags) = wolf_pkg::manifest::parse(id, &text);
            let errors: Vec<&Diagnostic> = diags
                .iter()
                .filter(|d| d.severity == wolf_diag::Severity::Error)
                .collect();
            if !errors.is_empty() {
                let mut reporter = HumanReporter::new(&sources, RenderOptions::default());
                for d in &errors {
                    reporter.report(d);
                }
                eprint!("{}", reporter.take_output());
                failed = true;
            }
            continue;
        }
        let out = wolf_fmt::format_source(id, &src);
        // Invalid source is a parser refusal in both modes (#506). Keep
        // s11's partial formatting in write mode, but never call it success.
        if out.partial {
            partials.extend(out.diagnostics);
            partials.push(partial_diag(id, &src));
        }
        if out.text != src {
            if check {
                unformatted.push(display.clone());
            } else if let Err(e) = std::fs::write(f, &out.text) {
                eprintln!("wolf fmt: write {display}: {e}");
                failed = true;
            }
        }
    }

    // Report partial formats through the diagnostics engine (s10).
    if !partials.is_empty() {
        let mut reporter = HumanReporter::new(&sources, RenderOptions::default());
        for d in &partials {
            reporter.report(d);
        }
        let rendered = reporter.take_output();
        if !rendered.is_empty() {
            eprint!("{rendered}");
        }
    }
    if check && !unformatted.is_empty() {
        for f in &unformatted {
            eprintln!("wolf fmt --check: {f} is not canonically formatted");
        }
    }
    if failed || !partials.is_empty() || (check && !unformatted.is_empty()) {
        std::process::exit(1);
    }
}

fn partial_diag(file: wolf_span::FileId, src: &[u8]) -> Diagnostic {
    let span = wolf_span::Span::new(file, 0, src.len().min(1) as u32);
    Diagnostic::warning(
        wolf_fmt::codes::PARTIAL_FORMAT,
        span,
        "this file has syntax errors, so it was only partially formatted",
    )
    .with_note(
        "regions with syntax errors (and one statement around them) were left \
         byte-for-byte untouched; fix the parse errors and run `wolf fmt` again"
            .to_string(),
    )
}

fn collect_lu(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_lu(&p, out);
        } else if p.extension().is_some_and(|e| e == "lu") {
            out.push(p);
        }
    }
}

/// `wolf --explain E0101`: the registry entry's summary + extended
/// explanation. Unknown codes exit 2.
fn explain(args: &[String]) {
    let Some(code) = args.first() else {
        eprintln!("usage: wolf --explain E####");
        std::process::exit(2);
    };
    let Some(info) = wolf_diag::explain(code) else {
        eprintln!(
            "wolf --explain: `{code}` is not a registered diagnostic code \
             (codes look like E0101; see the diagnostic catalog)"
        );
        std::process::exit(2);
    };
    emit(&format!(
        "{}: {}\n\n{}\n",
        info.code,
        info.summary,
        info.explanation.trim()
    ));
}

/// Split the std-root flag out of a subcommand's arguments (F-0001):
/// `--std-root <dir>` or `--std-root=<dir>` names the directory whose
/// subdirectories back `use std.…`. Returns the remaining arguments
/// and the flag's value; a flag with no directory is an error.
fn take_std_root(args: &[String]) -> Result<(Vec<String>, Option<PathBuf>), String> {
    let mut rest = Vec::new();
    let mut root = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--std-root=") {
            root = Some(PathBuf::from(v));
        } else if a == "--std-root" {
            i += 1;
            let Some(v) = args.get(i) else {
                return Err("--std-root needs a directory".to_string());
            };
            root = Some(PathBuf::from(v));
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    Ok((rest, root))
}

/// The explicit std root: the `--std-root` flag wins, the `WOLF_STD`
/// environment variable is the fallback; neither leaves the choice to a
/// `wolf.pkg` `std` dependency and then the default beside the binary
/// ([`std_root_in_order`]). A configured root that is not a directory is
/// an error, never a silent fall-through.
fn effective_std_root(flag: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let root = flag.or_else(|| {
        std::env::var_os("WOLF_STD")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    match root {
        Some(r) if !r.is_dir() => Err(format!(
            "std root is not a directory: {} (from --std-root or WOLF_STD)",
            r.display()
        )),
        other => Ok(other),
    }
}

/// The default std root (ruling #29, wolf-lang#415): a `std` directory
/// beside the running `wolf` binary, which is where the release archive
/// stages the wolf-std its STD-PIN names. Found exactly as `libwolf_rt.a`
/// is ([`find_rt_lib`]): the directory of `current_exe`, no PATH search
/// and no ancestor walk. A `std` that is not a directory is not a root.
/// A checkout's `target/<profile>/wolf` has none beside it, so a build
/// from source keeps the prelude stub until something configures a std.
///
/// A freestanding build (`[abi.target.none]`, the thread's build target is
/// `x86_64-unknown-none`) gets no default: the shipped std is the hosted
/// library, and its home modules lower hosted-only operations — s204's
/// downstream census stopped 27 of pax's 29 kernels on a `str` comparison
/// that needs the hosted runtime. Only an explicit root reaches a kernel.
pub(crate) fn default_std_root() -> Option<PathBuf> {
    if wolf_sema::attrs::build_target() == wolf_backend::target::FREESTANDING {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join("std");
    p.is_dir().then_some(p)
}

/// The std root a command resolves against, every source in precedence
/// order: the explicit root ([`effective_std_root`]: `--std-root`, then
/// `WOLF_STD`), then a `wolf.pkg` `std` path dependency, then the
/// [`default_std_root`] beside the binary.
pub(crate) fn std_root_in_order(
    explicit: Option<&Path>,
    manifest: Option<&Path>,
) -> Option<PathBuf> {
    explicit
        .or(manifest)
        .map(Path::to_path_buf)
        .or_else(default_std_root)
}

/// The trees a package resolves against beyond its own directory: the
/// std root in [`std_root_in_order`] and the dependency roots of its
/// resolved `wolf.pkg`, when it has one. `wolf build` (through
/// [`resolve_from_entry`]) and `wolf lsp` (through
/// [`lsp_package_roots`]) both answer here.
pub(crate) fn package_roots(
    explicit: Option<&Path>,
    project: Option<&wolf_pkg::Project>,
) -> wolf_query::PackageRoots {
    wolf_query::PackageRoots {
        std_root: std_root_in_order(explicit, project.and_then(|p| p.std_root.as_deref())),
        dep_roots: project.map(|p| p.dep_roots.clone()).unwrap_or_default(),
    }
}

/// `wolf lsp`'s roots for the package rooted at `root` (the opened
/// file's directory — the server's entry rule): what `wolf build` of an
/// entry in `root` resolves against. The manifest is
/// [`pkg_cmd::project_for_build`]'s (beside the entry, no ancestor
/// walk), and a manifest whose `target` is freestanding withholds the
/// default root exactly as the build does (`default_std_root` reads the
/// thread's build target).
fn lsp_package_roots(root: &Path, explicit: Option<&Path>) -> wolf_query::PackageRoots {
    let mut sm = wolf_span::SourceMap::new();
    let project = pkg_cmd::project_for_build(root, &mut sm);
    let freestanding = project
        .as_ref()
        .and_then(|p| p.target.as_ref())
        .is_some_and(|(t, _)| {
            wolf_backend::target::Target::parse(t, &wolf_sema::attrs::host_target())
                .is_ok_and(|t| t.is_freestanding())
        });
    let _target_scope = freestanding
        .then(|| wolf_sema::attrs::enter_build_target(wolf_backend::target::FREESTANDING));
    package_roots(explicit, project.as_ref())
}

/// Run s12 resolution from an entry file; registers every loaded file
/// with `sources` and returns the resolution (package + the full
/// parse/graph/resolution diagnostic set in deterministic order).
///
/// `project` is the s51 dependency resolution, when the entry's
/// directory holds a real `wolf.pkg`: dep aliases become loader roots,
/// and a `std` path-dependency roots `use std.…` when neither the
/// `--std-root` flag nor `WOLF_STD` said otherwise (explicit beats
/// manifest), and the std beside the binary answers when nothing did
/// (ruling #29).
fn resolve_from_entry(
    entry: &Path,
    sm: &mut wolf_span::SourceMap,
    sources: &mut Sources,
    std_root: Option<&Path>,
    project: Option<&wolf_pkg::Project>,
) -> Result<wolf_sema::Resolution, String> {
    let roots = package_roots(std_root, project);
    let mut loader = wolf_sema::DiskLoader::from_entry(entry, sm)
        .ok_or_else(|| format!("cannot open package around {}", entry.display()))?
        .with_std_root(roots.std_root)
        .with_dep_roots(roots.dep_roots);
    let res = wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default())?;
    for unit in &res.package.files {
        sources.add(unit.raw.file, unit.raw.display.clone(), &unit.raw.src);
    }
    Ok(res)
}

/// `wolf interface <file-or-dir>` — resolve the package and pretty-print
/// every module's `wolfi` v0 interface, dependencies first (s12). A file
/// argument is an entry point (conform-run rules); a directory takes all
/// of its `.lu` files as the root module. Nothing is persisted — build
/// artifacts arrive with the incremental driver (s31).
fn interface(args: &[String]) {
    let (args, std_root) = match take_std_root(args).and_then(|(a, f)| {
        let root = effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wolf interface: {e}");
            std::process::exit(2);
        }
    };
    let Some(path) = args.first() else {
        crate::help::usage_exit("interface");
    };
    // No manifest is read here; the default beside the binary still
    // answers when no explicit root did (ruling #29).
    let std_root = std_root_in_order(std_root.as_deref(), None);
    let p = Path::new(path);
    let mut sm = wolf_span::SourceMap::new();
    let mut sources = Sources::new();
    let res = if p.is_file() {
        let mut loader = wolf_sema::DiskLoader::from_entry(p, &mut sm)
            .unwrap_or_else(|| {
                eprintln!("wolf interface: cannot open package around {path}");
                std::process::exit(2);
            })
            .with_std_root(std_root.clone());
        wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default())
    } else if p.is_dir() {
        let mut loader =
            wolf_sema::DiskLoader::from_dir(p, &mut sm).with_std_root(std_root.clone());
        wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default())
    } else {
        eprintln!("wolf interface: no such file or directory: {path}");
        std::process::exit(2);
    };
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wolf interface: {e}");
            std::process::exit(2);
        }
    };
    for unit in &res.package.files {
        sources.add(unit.raw.file, unit.raw.display.clone(), &unit.raw.src);
    }
    let has_errors = res
        .diagnostics
        .iter()
        .any(|d| d.severity == wolf_diag::Severity::Error);
    if !res.diagnostics.is_empty() {
        let mut reporter = HumanReporter::new(&sources, RenderOptions::default());
        for d in &res.diagnostics {
            reporter.report(d);
        }
        eprint!("{}", reporter.take_output());
    }
    if has_errors {
        eprintln!("wolf interface: the package does not resolve; fix the errors above");
        std::process::exit(1);
    }
    let ifaces = wolf_sema::build_interfaces(&res.package);
    // Sealed inferred rows (s15): module-private facts — shown for
    // humans, never serialized or hashed (private items are not
    // interface surface). `build_interfaces` iterates `pkg.topo`, so
    // ifaces[i] is module topo[i].
    let sigs = wolf_sema::build_sigs(&res.package);
    for (i, iface) in ifaces.iter().enumerate() {
        if i > 0 {
            println!();
        }
        print!("{}", wolf_sema::pretty(iface));
        let module = res.package.topo[i];
        let sealed: Vec<&(usize, String, String)> = sigs
            .sealed
            .iter()
            .filter(|(m, _, _)| *m == module)
            .collect();
        if !sealed.is_empty() {
            println!("  sealed rows (private, not hashed):");
            for (_, _, rendered) in sealed {
                println!("    {rendered}");
            }
        }
    }
}

/// `wolf audit-surface <file-or-dir>` — the I13 precursor (s22): the
/// package's complete unsafety inventory, one block per module —
/// trusted fns with their obligations, `unsafe`-block counts, `assume`
/// sites, re-entry doors, C imports, inline C/asm. Greppable,
/// diffable, CI-logged. Enforces the D11 ring-2 rule: a module with
/// `#[trusted]` code must be declared in `wolf.pkg`'s `trusted` entry
/// (E1303) — the mismatch is a build error (exit 1).
fn audit_surface(args: &[String]) {
    let (args, std_root) = match take_std_root(args).and_then(|(a, f)| {
        let root = effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wolf audit-surface: {e}");
            std::process::exit(2);
        }
    };
    let Some(path) = args.first() else {
        crate::help::usage_exit("audit-surface");
    };
    // No manifest is read here; the default beside the binary still
    // answers when no explicit root did (ruling #29).
    let std_root = std_root_in_order(std_root.as_deref(), None);
    let p = Path::new(path);
    let mut sm = wolf_span::SourceMap::new();
    let mut sources = Sources::new();
    let (res, root) = if p.is_file() {
        let mut loader = wolf_sema::DiskLoader::from_entry(p, &mut sm)
            .unwrap_or_else(|| {
                eprintln!("wolf audit-surface: cannot open package around {path}");
                std::process::exit(2);
            })
            .with_std_root(std_root.clone());
        (
            wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default()),
            p.parent().unwrap_or(Path::new(".")).to_path_buf(),
        )
    } else if p.is_dir() {
        let mut loader =
            wolf_sema::DiskLoader::from_dir(p, &mut sm).with_std_root(std_root.clone());
        (
            wolf_sema::resolve_package(&mut loader, &wolf_sema::AliasTable::default()),
            p.to_path_buf(),
        )
    } else {
        eprintln!("wolf audit-surface: no such file or directory: {path}");
        std::process::exit(2);
    };
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wolf audit-surface: {e}");
            std::process::exit(2);
        }
    };
    for unit in &res.package.files {
        sources.add(unit.raw.file, unit.raw.display.clone(), &unit.raw.src);
    }
    if res
        .diagnostics
        .iter()
        .any(|d| d.severity == wolf_diag::Severity::Error)
    {
        eprintln!("wolf audit-surface: the package does not resolve; fix its errors first");
        std::process::exit(1);
    }
    let surfaces = wolf_sema::audit::surface(&res.package);
    print!("{}", wolf_sema::audit::render(&surfaces));
    // The ring-2 manifest rule (E1303): `wolf.pkg` next to the
    // package root, s51-stub format (`trusted = mod_a, mod_b`).
    let manifest = std::fs::read_to_string(root.join("wolf.pkg")).ok();
    let diags = wolf_sema::audit::manifest_check(&res.package, manifest.as_deref());
    if !diags.is_empty() {
        let mut reporter = HumanReporter::new(&sources, RenderOptions::default());
        for d in &diags {
            reporter.report(d);
        }
        eprint!("{}", reporter.take_output());
        eprintln!(
            "wolf audit-surface: undeclared `#[trusted]` module(s) — the manifest is the deal"
        );
        std::process::exit(1);
    }
}

/// Why a native compile did not produce an executable — every case an
/// HONEST refusal or a user error, never a silent fallback.
enum BuildStop {
    /// Diagnostics were reported; the package does not compile. The
    /// payload is the code of the FIRST error in the report the reader
    /// just saw — the one `--explain` should be pointed at (#249).
    /// `None` only if nothing carried a code, which the gate makes
    /// impossible today; the footer falls back to generic phrasing.
    Errors(Option<wolf_diag::Code>),
    /// A construct the pipeline cannot handle yet (conservatism
    /// ledger): the deepest phase that DID complete + the reason.
    Refused {
        phase: &'static str,
        reason: String,
        span: Option<wolf_span::Span>,
    },
    /// Environment problem (no cc, missing libwolf_rt.a) — exit 2.
    Environment(String),
}

/// What `wolf build` emits ([--emit], s31; `llvm-ir` added s41).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Emit {
    /// Link an executable (the default).
    Bin,
    /// Stop at relocatable objects.
    Obj,
    /// Dump the canonical WIR text (s24 round-trip format).
    Wir,
    /// Dump the release tier's LLVM IR (s41; requires `--release`).
    LlvmIr,
}

/// Build options (s31 driver v0).
/// `--strip=debug|all` (`wolf build`/`run`): what the link leaves out of
/// the executable. `Keep` is every default build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Strip {
    #[default]
    Keep,
    /// No DWARF: no `.debug_*` section on ELF; no debug map and no
    /// `.dSYM` on Mach-O. The symbol table stays.
    Debug,
    /// No DWARF and no symbol table.
    All,
}

impl Strip {
    /// The flag a cc-shaped ELF link line takes for this level.
    fn elf_link_flag(self) -> Option<&'static str> {
        match self {
            Strip::Keep => None,
            Strip::Debug => Some("-Wl,--strip-debug"),
            Strip::All => Some("-Wl,--strip-all"),
        }
    }
}

struct BuildOpts {
    status: Option<status::Options>,
    /// Bypass `.lu-cache` reads AND writes (the determinism oracle:
    /// a `--no-cache` build must be bit-identical to a cached one).
    no_cache: bool,
    /// Cache-hit accounting on stderr (the D7 acceptance surface).
    verbose: bool,
    /// The `--checked` profile: quarantine allocator + checked-tier
    /// runtime hooks (plumbing only at v0; matures in s54). Folds into
    /// every rebuild key.
    checked: bool,
    /// The `--release` tier (s41/c09): the LLVM backend behind the
    /// same seam, checked semantics IDENTICAL (X3 is
    /// profile-independent — only the speed changes). Folds into
    /// every rebuild key.
    release: bool,
    /// Explicit `-g`: debug-only call-frame information, never loaded unwind tables.
    debug_frame: bool,
    cold_functions: std::collections::BTreeSet<String>,
    emit: Emit,
    /// Where `.lu-cache/` lives; `None` disables persistence entirely
    /// (conform-run's native rung — corpus directories must not grow
    /// cache droppings).
    cache_root: Option<PathBuf>,
    /// CLI lint levels (s67): `--allow/--warn/--deny <sel>`,
    /// `--deny-warnings`. Layered over the manifest's `lints.*` rules;
    /// source `#[allow]` attributes are the most local authority.
    lints: LintLevels,
    /// Render surviving warnings on stderr after a clean gate (true
    /// for `wolf build`/`run`; false for conform-run's native rung,
    /// whose own reporter renders the diagnostic set — twice would be
    /// noise).
    report_warnings: bool,
    /// `--codegen-report` (s43): dump the frozen summary index and the
    /// cluster/import decisions to stderr. OUR diagnostic surface, not
    /// a tuning knob — cluster count and size stay compiler-chosen
    /// (s43 non-target: no user-facing knobs at v1).
    codegen_report: bool,
    /// `--one-unit` (`wolf build`/`run --release`, #1238): the
    /// whole-program phase partitions with at most one cluster, so the
    /// release backend hands clang the whole program as one unit and
    /// every call is one clang may inline. Off by default: it gives up
    /// parallel codegen. The release cache keys each unit on its
    /// content, so switching it rebuilds once.
    one_unit: bool,
    /// `--strip=debug|all`: what the link leaves out (see [`Strip`]).
    strip: Strip,
    /// `--static` (`[abi.target.static]`): link against musl, loading no C
    /// library. Linux x86-64 only, off by default.
    static_link: bool,
    /// `--profile-gen[=<dir>]` (s45): build an INSTRUMENTED binary that
    /// writes a `.wprof` when it exits. The value is the directory the
    /// profile lands in; `None` means "not instrumented", which is
    /// every build that does not ask.
    profile_gen: Option<PathBuf>,
    /// `--profile=<f.wprof>` (s45): consume a profile. `None` is the
    /// default and is a NORMAL build — no warning, no nag, no
    /// degradation (D4: PGO is integrated, optional, never required).
    profile_use: Option<PathBuf>,
    /// How many diagnostics a report may print before it stops and
    /// counts the rest; `0` prints everything (`--error-limit=N`).
    /// A wall of errors is not more information than a screenful: a
    /// few kilobytes of garbage answered with hundreds of diagnostics
    /// across thousands of lines, which scrolls the *first* and most
    /// fixable one off the top of the terminal.
    error_limit: usize,
    /// `--target <triple>` (kw04, `[abi.target]`): the build's target
    /// as the flag spells it; `None` defers to the manifest, then the
    /// host.
    target: Option<String>,
    /// Whether the root manifest's `target` key may select the target.
    /// `wolf build`/`run` read it; the conform-run rungs and `wolf
    /// test` never do — a record is reproducible from the file and the
    /// flags alone.
    manifest_target: bool,
    /// An isolated test function selected as the executable's entry.
    test_entry: Option<String>,
    /// Explicit as-shaped assembler; otherwise WOLF_AS then the legacy driver.
    assembler: Option<PathBuf>,
    /// Explicit cc-shaped linker; otherwise WOLF_LD, then on Linux the
    /// ligature beside wolf, then the platform path.
    linker: Option<PathBuf>,
}

impl BuildOpts {
    fn ephemeral() -> BuildOpts {
        BuildOpts {
            status: None,
            no_cache: true,
            verbose: false,
            checked: false,
            release: false,
            debug_frame: false,
            cold_functions: std::collections::BTreeSet::new(),
            emit: Emit::Bin,
            cache_root: None,
            lints: LintLevels::new(),
            report_warnings: false,
            codegen_report: false,
            one_unit: false,
            strip: Strip::Keep,
            static_link: false,
            profile_gen: None,
            profile_use: None,
            // The differential/conformance rungs compare whole
            // diagnostic sets: never truncate what a machine reads.
            error_limit: 0,
            target: None,
            manifest_target: false,
            test_entry: None,
            assembler: None,
            linker: None,
        }
    }
}

/// The default report cap. Big enough that a real program's error list
/// arrives whole, small enough that a wrecked file does not scroll the
/// first diagnostic away.
const DEFAULT_ERROR_LIMIT: usize = 25;

/// Render at most `limit` diagnostics, with errors taking the available
/// slots before warnings and the order within each severity preserved.
/// `limit == 0` renders everything in the original order.
fn report_capped(
    sources: &Sources,
    diags: &[Diagnostic],
    limit: usize,
    opts: RenderOptions,
) -> String {
    use wolf_diag::Severity;

    let mut reporter = HumanReporter::new(sources, opts);
    if limit == 0 {
        for d in diags {
            reporter.report(d);
        }
        return reporter.take_output();
    }

    let errors = diags.iter().filter(|d| d.severity == Severity::Error);
    let warnings = diags.iter().filter(|d| d.severity == Severity::Warning);
    let mut ordered = errors.chain(warnings);
    let shown = limit.min(diags.len());
    for d in ordered.by_ref().take(shown) {
        reporter.report(d);
    }
    let mut out = reporter.take_output();
    if shown < diags.len() {
        let errors = ordered.filter(|d| d.severity == Severity::Error).count();
        let warnings = diags.len() - shown - errors;
        out.push_str(&format!(
            "{errors} more error{} and {warnings} more warning{} are not shown. \
             Run with `--error-limit=0` to see them all.\n",
            if errors == 1 { "" } else { "s" },
            if warnings == 1 { "" } else { "s" },
        ));
    }
    out
}

/// The code the compile-failure footer names (#249): the first error
/// in the report's source order, falling back to the first diagnostic
/// of any severity. A capped report puts that error first.
fn first_reported_code(diags: &[Diagnostic]) -> Option<wolf_diag::Code> {
    diags
        .iter()
        .find(|d| d.severity == wolf_diag::Severity::Error)
        .or_else(|| diags.first())
        .map(|d| d.code)
}

/// Parse a lint selector as given on a flag: shape via
/// [`Selector::parse`], and exact codes must be registered — a `--deny
/// W9999` is a user error at the CLI (the *attribute* form warns W0302
/// instead, because source outlives toolchains; a flag does not).
fn parse_lint_selector(cmd: &str, flag: &str, s: &str) -> Selector {
    let fail = |msg: &str| -> ! {
        eprintln!("wolf {cmd}: {flag}: {msg}");
        std::process::exit(2);
    };
    let sel = match Selector::parse(s) {
        Ok(sel) => sel,
        Err(e) => fail(&e),
    };
    if let Selector::Code(code) = &sel
        && wolf_diag::explain(code).is_none()
    {
        fail(&format!(
            "`{code}` is not a registered diagnostic code (see docs/diagnostics.md)"
        ));
    }
    sel
}

/// The effective lint levels for a package: the manifest's `lints.*`
/// stub entries (wolf.pkg next to the entry file), with CLI rules
/// layered after so flags win ties. A malformed manifest is a build
/// error, never silently ignored.
fn effective_lints(entry: &Path, cli: &LintLevels) -> Result<LintLevels, String> {
    let mut levels = LintLevels::new();
    let root = entry.parent().unwrap_or(Path::new("."));
    if let Ok(manifest) = std::fs::read_to_string(root.join("wolf.pkg")) {
        for (sel, lvl) in wolf_diag::lint::parse_manifest_lints(&manifest)? {
            levels.set(sel, lvl);
        }
    }
    levels.extend_from(cli);
    Ok(levels)
}

/// One acquired unit: its object bytes plus the `--verbose`
/// accounting line, deferred so parallel cluster codegen still reports
/// in unit order.
type UnitResult = Result<(Vec<u8>, Option<String>), BuildStop>;

/// One compilation unit: a sema MODULE's functions on the debug tier
/// (s31, the D7 spine), a codegen CLUSTER's functions on the release
/// tier (s43 target 5) — plus its rebuild key. One shape, because the
/// cache, the DWARF split, and the entry/trap-table rule are the same
/// question either way; only the partition differs.
#[derive(Clone)]
struct ModUnit {
    /// Cache-friendly display name (`root` for the package root on the
    /// debug tier; `c00`, `c01`, … for release clusters).
    name: String,
    funcs: Vec<wolf_wir::FuncId>,
    /// Full rebuild key (hex); the first 16 chars name the object.
    key: String,
    /// Key components, for cache-miss reason reporting.
    comps: KeyComps,
    /// This unit carries the entry shim + trap table.
    is_entry: bool,
    /// kw09 (`[mem.static]`, `[abi.link.script]`): this unit's object
    /// defines the program's module state — exactly one per build.
    statics_here: bool,
}

/// The rebuild key's components (each a sha256 hex): toolchain/ABI/
/// profile environment, module source, direct-dep interface hashes,
/// the printed-WIR codegen input, and — on the release tier — the
/// whole-program summary state this unit rests on.
#[derive(Clone)]
struct KeyComps {
    env: String,
    src: String,
    deps: String,
    wir: String,
    /// s43: `summary-format <v> <cluster content key>` for a release
    /// cluster, `-` for a debug-tier module unit (whose objects must
    /// NOT be invalidated by a summary-format bump — the dev loop is
    /// Tier-F's, D4's honest-tiers tradeoff).
    sum: String,
}

/// Compile one entry file to a native executable at `out` (s31: the
/// `wolf build` pipeline — sema → mem → wir → per-module CLIF objects
/// through the `.lu-cache` interface-hash skeleton → lld/cc link).
/// Diagnostics are rendered to stderr by the caller's `sources`.
fn compile_native(
    file: &Path,
    std_root: Option<&Path>,
    out: &Path,
    sources: &mut Sources,
    opts: &BuildOpts,
    resolved: Option<&wolf_pkg::Project>,
) -> Result<(), BuildStop> {
    if opts.verbose
        && let Some(words) = pool::describe()
    {
        eprintln!("wolf build: {words}");
    }
    let options = opts.status.as_ref().or_else(|| status::test_options());
    let mut reporter = options
        .map(|o| status::Reporter::start(o, if opts.release { "release" } else { "native" }))
        .transpose()
        .map_err(|e| BuildStop::Environment(format!("build status: {e}")))?;
    let result = compile_native_inner(file, std_root, out, sources, opts, resolved);
    if let Some(reporter) = &mut reporter {
        reporter
            .finish(result.is_ok())
            .map_err(|e| BuildStop::Environment(format!("timings: {e}")))?;
    }
    result
}

fn compile_native_inner(
    file: &Path,
    std_root: Option<&Path>,
    out: &Path,
    sources: &mut Sources,
    opts: &BuildOpts,
    // `resolved`: a dependency graph the caller already resolved —
    // script mode (s53), whose manifest rode in the script's `//!` block
    // rather than in a `wolf.pkg` on disk. `None` means "look for a
    // manifest next to the entry", the s51 project path.
    resolved: Option<&wolf_pkg::Project>,
) -> Result<(), BuildStop> {
    let progress_unit = file.file_stem().unwrap_or_default().to_string_lossy();
    let mut phase_progress =
        wolf_span::progress::span("package", &progress_unit, "load+resolve", "");
    let mut sm = wolf_span::SourceMap::new();
    // The s51 hookup: a real `wolf.pkg` next to the entry file makes
    // this a *project* build — the dependency graph resolves first
    // (path trees in place, git trees via the pinned store; reading it
    // executes nothing, D33), and its aliases become loader roots.
    let root = file.parent().unwrap_or(Path::new("."));
    let owned_project = match resolved {
        Some(_) => None,
        None => pkg_cmd::project_for_build(root, &mut sm),
    };
    let pkg_project: Option<&wolf_pkg::Project> = resolved.or(owned_project.as_ref());
    if let Some(project) = pkg_project {
        for m in &project.manifests {
            sources.add(m.file, m.display.clone(), m.text.as_bytes());
        }
        if project.has_errors() {
            let mut reporter = HumanReporter::new(sources, RenderOptions::default());
            for d in &project.diagnostics {
                reporter.report(d);
            }
            eprint!("{}", reporter.take_output());
            return Err(BuildStop::Errors(first_reported_code(&project.diagnostics)));
        }
    }
    // kw04 (`[abi.target]`, K1): the build's target — the flag, else the
    // root manifest's `target` (for `wolf build`/`run` only), else the
    // host. Selected before the front end: `cfg(target = "…")` reads it.
    let target = build_target(opts, pkg_project)?;
    // kw05 (`[abi.asm.link]`): the root manifest's assembly sources,
    // read once — for the roster now, assembled after codegen.
    let listed_asm = asm::listed(pkg_project).map_err(BuildStop::Environment)?;
    let static_files = opts
        .static_link
        .then(|| static_files(opts, target))
        .transpose()?;
    let _target_scope = if target.is_freestanding() {
        Some(wolf_backend::target::FREESTANDING)
    } else {
        static_files.is_some().then_some(static_link::TARGET)
    }
    .map(wolf_sema::attrs::enter_build_target);
    let res = resolve_from_entry(file, &mut sm, sources, std_root, pkg_project)
        .map_err(BuildStop::Environment)?;
    // The warning system (s67): source `#[allow]` regions + manifest
    // levels + CLI levels decide each warning's fate — dropped,
    // reported, or promoted to an error that stops the build.
    let scan = wolf_sema::scan_allows(&res.package);
    let levels = effective_lints(file, &opts.lints).map_err(BuildStop::Environment)?;
    let limit = opts.error_limit;
    let render = move |sources: &Sources, diags: &[Diagnostic]| {
        eprint!(
            "{}",
            report_capped(sources, diags, limit, RenderOptions::default())
        );
    };
    let has_errors =
        |ds: &[Diagnostic]| ds.iter().any(|d| d.severity == wolf_diag::Severity::Error);
    // Each phase's diagnostics pass through the level machinery, then
    // accumulate; an error (original or deny-promoted) renders
    // EVERYTHING pending and stops. `pending` carries surviving
    // warnings across phases so a clean build still reports them.
    let mut pending: Vec<Diagnostic> = Vec::new();
    // `last`: the mem rung, the front end's final one. Before it a
    // deny-promoted W1002 does not stop the build (s185, wolf-lang#469,
    // `wolf_diag::waits_for_mem`): the refusal that retires it may come
    // from a later rung, and stopping on it at resolve reported the
    // retired wrong diagnosis in place of the E1001.
    let gate = |sources: &Sources,
                pending: &mut Vec<Diagnostic>,
                diags: Vec<Diagnostic>,
                last: bool|
     -> Result<(), BuildStop> {
        pending.extend(wolf_diag::lint::apply(&levels, &scan.allows, diags));
        // #325: a mode refusal retires the `mut`-parameter lint it
        // contradicts — the accumulator is where the two phases meet.
        wolf_diag::suppress_mode_shadowed(pending);
        let stop = if last {
            has_errors(pending)
        } else {
            wolf_diag::stops_early(pending)
        };
        if stop {
            wolf_diag::sort_diagnostics(pending);
            render(sources, pending);
            return Err(BuildStop::Errors(first_reported_code(pending)));
        }
        Ok(())
    };
    // The entry's front end is a rung of its own, as on `conform-run`'s
    // ladder and in the LSP (ruling #28, wolf-lang#377): a program whose
    // entry does not lex and parse reports those diagnostics and stops,
    // so the code at the top of the screen is the code every lane's
    // record carries. Until s203 the resolve rung's reports were merged
    // in and sorted with them, and a name error above the first parse
    // error took the top line.
    let entry_id = sm.intern(&wolf_sema::anchor_entry(file));
    let front: Vec<Diagnostic> = res
        .diagnostics
        .iter()
        .filter(|d| d.primary.span.file == entry_id && wolf_diag::phase_rank(d.code) <= 1)
        .cloned()
        .collect();
    if front
        .iter()
        .any(|d| d.severity == wolf_diag::Severity::Error)
    {
        gate(sources, &mut pending, front, true)?;
    }
    let mut resolve_diags = res.diagnostics.clone();
    resolve_diags.extend(scan.diagnostics.iter().cloned());
    gate(sources, &mut pending, resolve_diags, false)?;
    if static_files.is_some()
        && opts.checked
        && let Some(span) = static_link::first_c(&res.package)
    {
        return Err(BuildStop::Refused {
            phase: "resolve",
            reason: "C code in a static build: it is read with this host's C headers, which are \
                     not musl's"
                .into(),
            span: Some(span),
        });
    }
    // I13 (s51, s217): a package whose code reaches a capability — a
    // std facade import, a host builtin from the sandbox table, a std
    // module that reaches one — must declare it in its manifest —
    // E1504, an error, never a warning.
    if let Some(project) = pkg_project {
        gate(
            sources,
            &mut pending,
            pkg_cmd::capability_diagnostics(project, &res),
            false,
        )?;
    }
    drop(phase_progress);
    phase_progress = wolf_span::progress::span("package", &progress_unit, "typecheck", "");
    let tc = wolf_sema::typecheck_package(&res);
    if let Some(nyc) = tc.not_yet.first() {
        // A rung that declines ends the front end early: a promoted
        // W1002 still waiting stops the build, as it did before #469's
        // deferral, rather than turning into the refusal.
        gate(sources, &mut pending, Vec::new(), true)?;
        return Err(BuildStop::Refused {
            phase: "resolve",
            reason: nyc.construct.to_string(),
            span: Some(nyc.span),
        });
    }
    gate(sources, &mut pending, tc.diagnostics.clone(), false)?;
    // kw05 (`[abi.asm.roster]`): on the freestanding target a package
    // that lists assembly calls only into its roster or the hooks —
    // the trap hook, the memory functions and (s223) the runtime's
    // ambient pair, which a scheduler calls at a switch.
    if target.is_freestanding() && !listed_asm.is_empty() {
        let hooks: Vec<&str> = std::iter::once(wolf_backend::target::TRAP_HOOK)
            .chain(wolf_backend::target::MEM_HOOKS)
            .chain(wolf_backend::target::AMBIENT_HOOKS)
            .collect();
        gate(
            sources,
            &mut pending,
            wolf_sema::audit::asm_roster_check(
                &tc,
                &listed_asm.roster,
                &hooks,
                &listed_asm.spelled(),
            ),
            false,
        )?;
    }
    drop(phase_progress);
    phase_progress = wolf_span::progress::span("package", &progress_unit, "mem", "");
    let mut mem = wolf_mem::check_package(&res.package, &tc);
    if let Some(nyc) = mem.not_yet.first() {
        // A rung that declines ends the front end early: a promoted
        // W1002 still waiting stops the build, as it did before #469's
        // deferral, rather than turning into the refusal.
        gate(sources, &mut pending, Vec::new(), true)?;
        return Err(BuildStop::Refused {
            phase: "typecheck",
            reason: nyc.construct.to_string(),
            span: Some(nyc.span),
        });
    }
    gate(sources, &mut pending, mem.diagnostics.clone(), true)?;
    // No later phase produces diagnostics: report the surviving
    // warnings now, whatever `--emit` does next.
    if opts.report_warnings && !pending.is_empty() {
        wolf_diag::sort_diagnostics(&mut pending);
        render(sources, &pending);
    }
    drop(phase_progress);
    phase_progress = wolf_span::progress::span("package", &progress_unit, "WIR lowering", "");
    // wolf-lang#1194, wolf-lang#1203: the facts this lowering reads come from
    // the mem rung's own lowering, so a native build lowers each body once.
    let build = wolf_wir::lower_package_with_facts(
        &res.package,
        &tc,
        opts.test_entry.is_some() && !target.is_freestanding(),
        std::mem::take(&mut mem.package_facts),
    );
    if let Some(nyc) = build.not_yet.first() {
        return Err(BuildStop::Refused {
            phase: "mem",
            reason: nyc.construct.to_string(),
            span: Some(nyc.span),
        });
    }
    let mut module = build.module;
    if let Some(entry) = opts.test_entry.as_deref().filter(|name| *name != "main") {
        if !module.funcs.iter().any(|(_, f)| f.name == entry) {
            return Err(BuildStop::Refused {
                phase: "mem",
                reason: format!("no compiled test entry `{entry}`"),
                span: None,
            });
        }
        let mut saved = "__wolf_test.saved_main".to_string();
        while module.funcs.iter().any(|(_, f)| f.name == saved) {
            saved.push('_');
        }
        // Rename references too: a test file's own main remains an ordinary
        // callable function, not an accidental entry or a dangling import.
        let rename = |name: &mut String| {
            if name.as_str() == "main" {
                *name = saved.clone();
            } else if name.as_str() == entry {
                *name = "main".to_string();
            }
        };
        // Update every symbolic reference, including function-pointer data.
        for id in module.funcs.keys() {
            let f = &mut module.funcs[id];
            rename(&mut f.name);
            for id in f.ext_funcs.keys() {
                rename(&mut f.ext_funcs[id].name);
            }
        }
        for (name, _) in &mut module.decls {
            rename(name);
        }
        for data in &mut module.data {
            for name in &mut data.funcs {
                rename(name);
            }
        }
    }
    if let Err(e) = wolf_wir::verify_module(&module) {
        eprintln!("wolf build: ICE: lowered WIR failed verification\n{e}");
        std::process::exit(2);
    }
    // `--emit=wir`: the canonical textual dump (s24 round-trip format)
    // — every stage inspectable. Deliberately BEFORE the mid-end: the
    // dump shows lowering's honest output; `--release --emit=llvm-ir`
    // shows the optimized module.
    code_layout::select_cold(&mut module, &opts.cold_functions).map_err(BuildStop::Environment)?;
    if opts.emit == Emit::Wir {
        let text = wolf_wir::print_module(&module);
        std::fs::write(out, text)
            .map_err(|e| BuildStop::Environment(format!("write {}: {e}", out.display())))?;
        return Ok(());
    }
    // kw04 (`[abi.target.none]`, `[abi.target.none.alloc]`, K10): on the
    // freestanding target every construct that needs the hosted runtime,
    // allocates, or computes with a float is refused BY NAME here, on the
    // lowered module and before the mid-end, so both tiers answer alike
    // (a construct the optimizer would fold away is still the program's).
    if target.is_freestanding()
        && let Some(r) = wolf_backend::target::freestanding_refusal(&module)
    {
        let reason = match r.span {
            Some((lo, hi)) => format!("{} @{lo}..{hi}", r.message()),
            None => r.message(),
        };
        return Err(BuildStop::Refused {
            phase: "wir",
            reason,
            span: None,
        });
    }
    // kw12: read on the same lowered module the scan read (a call the
    // mid-end later folds away still ships the archive; harmless).
    let needs_none_rt = target.is_freestanding() && wolf_backend::target::uses_none_rt(&module);
    // c28 [ct.taint.verify], first run: the constructed WIR. Refusals
    // here are the deterministic, well-spanned ones a crypto author
    // sees; the second run after the mid-end is the fail-closed
    // licensing gate. (The `--emit=wir` dump above stays available —
    // inspecting a refused program's IR is a debugging aid, emission
    // of code is what the tier gates.)
    ct_build_gate(sources, &module, &render)?;
    // The Tier-R mid-end (s42) and the whole-program phase (s43).
    //
    // `--release` compiles the module graph as ONE program (D4: LTO is
    // the model, not a flag): the s42 pipeline runs per module, bodies
    // dedup by content hash, summaries drive clustering and the import
    // decision, and cross-cluster inlining follows. The debug tier
    // keeps the plain s42 pipeline — its own dev loop, its own
    // granularity (D4's honest tiers). `WOLF_MIDEND=1` forces the s42
    // pipeline onto the debug tier (the conc-conservatism differential
    // litmus runs spawn corpus through Tier-F with and without it).
    //
    // `WOLF_MIDEND=0` is the reverse hatch, and it exists for exactly
    // one consumer: s44's IR-volume lane (#70). The contract states the
    // budget as "LLVM IR handed to LLVM <= 50% of the NAIVE s41
    // lowering", so the naive lowering has to be reachable — otherwise
    // the denominator is a guess. It is a MEASUREMENT mode, never a
    // supported build mode: the mid-end and the whole-program phase are
    // both skipped, so the build falls back to per-module units with no
    // clustering, no dedup, and no cross-module inlining.
    let ice = |e: wolf_wir::VerifyError| -> ! {
        eprintln!("wolf build: ICE: mid-end broke the module\n{e}");
        std::process::exit(2);
    };
    drop(phase_progress);
    phase_progress = wolf_span::progress::span("package", &progress_unit, "midend", "");
    let mid_stats = std::env::var("WOLF_MIDEND_STATS").as_deref() == Ok("1");
    let midend_off = std::env::var("WOLF_MIDEND").as_deref() == Ok("0");
    let mut whole: Option<wolf_wir::midend::WholeProgram> = None;
    // s45: the profile, if one was given. Read BEFORE the mid-end runs
    // — a `.wprof` this compiler cannot read is a loud build error, not
    // a silently ignored file. (Not being given one is not an error and
    // never says anything at all.)
    let profile = match &opts.profile_use {
        None => None,
        Some(p) => Some(load_profile(p)?),
    };
    let mut branch_weights: Option<wolf_codegen_llvm::BranchWeights> = None;
    if opts.release && !midend_off {
        let homes = wolf_wir::midend::summary::Homes::from_package(&res.package, &module);
        let mut mid = wolf_wir::midend::Options {
            profile: profile.clone(),
            ..wolf_wir::midend::Options::default()
        };
        // `--one-unit`: at most one cluster, so one codegen unit.
        if opts.one_unit {
            mid.thresholds.cluster_max = 1;
        }
        let wp = wolf_wir::midend::optimize_whole_program(&mut module, &homes, &mid)
            .unwrap_or_else(|e| ice(e));
        if mid_stats {
            eprintln!("{}", wp.stats);
        }
        // Counted work beside the times: one row per nonzero counter.
        for (name, n) in wp.stats.opt.counters() {
            wolf_span::progress::count("counter", &progress_unit, "midend", name, n as u64);
        }
        if opts.codegen_report {
            eprint!("{}", codegen_report(&wp));
        }
        // Stale tolerance (s45): ONE summary line, never an error, and
        // only when something was actually stale. A fully stale profile
        // produces exactly the no-profile build — the line says so
        // rather than leaving the user to wonder why PGO did nothing.
        if let (Some(p), Some(cov)) = (&opts.profile_use, &wp.stats.profile)
            && cov.stale() > 0
        {
            eprintln!(
                "wolf build: {}: {} of {} profile record(s) no longer match this build and were \
                 ignored{} — `wolf profile show {}` explains which",
                p.display(),
                cov.stale(),
                cov.records,
                if cov.fully_stale() {
                    " (nothing applied: this build is identical to one with no profile)"
                } else {
                    ""
                },
                p.display()
            );
        }
        // The block-count half of the profile, matched against the
        // FINAL bodies, on its way to LLVM as `!prof` branch weights.
        if let Some(p) = &profile {
            let w = wolf_wir::midend::branch_weights(&module, p);
            if !w.is_empty() {
                branch_weights = Some(std::sync::Arc::new(w));
            }
        }
        // Instrumentation is the LAST thing that touches the module:
        // the record key is the hash of the optimized body, so the
        // counters go in after that body is final.
        if let Some(dir) = &opts.profile_gen {
            let out_path = if dir.as_os_str().is_empty() {
                wolf_wir::midend::instrument::DEFAULT_PROFILE_FILE.to_string()
            } else {
                dir.join(wolf_wir::midend::instrument::DEFAULT_PROFILE_FILE)
                    .to_string_lossy()
                    .into_owned()
            };
            let st = wolf_wir::midend::instrument::instrument(&mut module, &out_path);
            if !st.has_entry {
                eprintln!(
                    "wolf build: --profile-gen: this module has no entry point, so nothing will \
                     ever write a profile"
                );
            } else if opts.verbose {
                eprintln!(
                    "wolf build: instrumented {} function(s), {} counter(s) -> {out_path}",
                    st.funcs, st.counters
                );
            }
        }
        whole = Some(wp);
    } else if std::env::var("WOLF_MIDEND").as_deref() == Ok("1") {
        let stats =
            wolf_wir::midend::optimize_module(&mut module, &wolf_wir::midend::Options::default())
                .unwrap_or_else(|e| ice(e));
        if mid_stats {
            eprintln!("{stats}");
        }
    }
    if (opts.release || std::env::var("WOLF_MIDEND").as_deref() == Ok("1"))
        && std::env::var("WOLF_MIDEND_DUMP").as_deref() == Ok("1")
    {
        eprintln!("{}", wolf_wir::print_module(&module));
    }
    // c28 [ct.taint.verify], second run: the FINAL pre-emission form.
    // Everything the mid-end did to this module is behind us, so an
    // optimizer transform that introduced a secret-dependent branch,
    // index, or call is refused here fail-closed — the licensing
    // question answered by verification, not per-pass audit. On a
    // clean pipeline this run agrees with the first; a
    // second-run-only refusal is a compiler finding.
    if opts.release || std::env::var("WOLF_MIDEND").as_deref() == Ok("1") {
        ct_build_gate(sources, &module, &render)?;
    }
    drop(phase_progress);
    phase_progress =
        wolf_span::progress::span("package", &progress_unit, "codegen preparation", "");
    // Backend: the driver drives the TRAIT; ClifBackend is the s28
    // implementation behind it (capabilities, never identity).
    let refuse = |phase: &'static str, e: wolf_backend::BackendError| match e {
        wolf_backend::BackendError::Unsupported(reason) => BuildStop::Refused {
            phase,
            reason,
            span: None,
        },
        wolf_backend::BackendError::Environment(reason) => BuildStop::Environment(reason),
        wolf_backend::BackendError::Internal(msg) => {
            eprintln!("wolf build: ICE: backend: {msg}");
            std::process::exit(2);
        }
    };
    // wolf-lang#1641 (`[conc.ffi.external]`): the runtime is told when C runs
    // the program back, so that a killed task leaves after the call into C
    // and never past its frames. A freestanding program has no kill.
    if !target.is_freestanding() {
        wolf_wir::midend::external::mark(&mut module);
    }
    // `[abi.target.none]`: a freestanding object has no `main` shim — its
    // entry is whatever `export fn` the boot code calls, and `main` (if
    // any) is an ordinary function.
    let shim = if target.is_freestanding() {
        None
    } else {
        Some(wolf_codegen_clif::add_entry_shim(&mut module).map_err(|e| refuse("wir", e))?)
    };

    if target.is_freestanding() {
        if !opts.cold_functions.is_empty() {
            return Err(BuildStop::Environment("--cold-function requires a hosted layout; a freestanding build controls placement through its sections and linker script".into()));
        }
        if opts.strip != Strip::Keep {
            return Err(BuildStop::Environment("--strip requires a hosted link; a freestanding build controls its sections through its linker script".into()));
        }
    } else {
        // `--strip` names the hosted link that will run, so it is refused
        // here, once the target is known to be hosted, and never by the
        // host alone: a freestanding build refuses it above on every host
        // and whatever linker is selected. The hosted Windows link has no
        // strip level yet. Every ELF linker receives the strip flag,
        // ligature included (ligature#55).
        if opts.strip != Strip::Keep && cfg!(windows) {
            return Err(BuildStop::Environment(
                "--strip is not supported for the hosted Windows link".into(),
            ));
        }
        // Every ELF link takes the stable layout, through ligature too, the
        // selected one or the one beside wolf (ligature#51).
        let existing =
            code_layout::prepare(&mut module, &res.package, !opts.cold_functions.is_empty())
                .map_err(|reason| BuildStop::Refused {
                    phase: "wir",
                    reason,
                    span: None,
                })?;
        // Informational only, so an ordinary build stays silent on stderr;
        // a refused cold request is reported above whatever the verbosity.
        if let Some(name) = existing
            && opts.verbose
        {
            eprintln!(
                "wolf build: note: the stable layout guarantee does not apply to {name}; keeping the existing function placement"
            );
        }
    }

    // `--emit=llvm-ir` (s41): the release tier's whole-module IR, one
    // inspectable text — every stage inspectable, like `--emit=wir`.
    if opts.emit == Emit::LlvmIr {
        let mut backend =
            wolf_codegen_llvm::LlvmBackend::with_options(emit_opts(branch_weights.clone(), target))
                .map_err(|e| refuse("wir", e))?;
        let all: Vec<wolf_wir::FuncId> = module.funcs.keys().collect();
        // s125: trap sites in the inspectable IR too — the emitted
        // text is the release tier's real lowering, sites included.
        {
            let mut files = std::collections::HashMap::new();
            for unit in &res.package.files {
                let idx = unit.raw.file.index() as u32;
                let mut line_starts = vec![0u32];
                for (i, &b) in unit.raw.src.iter().enumerate() {
                    if b == b'\n' {
                        line_starts.push(i as u32 + 1);
                    }
                }
                files.insert(
                    idx,
                    wolf_backend::dwarf::SourceFile {
                        path: unit.raw.display.clone(),
                        line_starts,
                    },
                );
            }
            use wolf_backend::Backend as _;
            backend.source_files(files);
        }
        wolf_codegen_clif::compile_selected(
            &mut backend,
            &module,
            &all,
            shim,
            shim.is_some(),
            true,
            false,
            &mut wolf_backend::NullDebugSink,
        )
        .map_err(|e| refuse("wir", e))?;
        std::fs::write(out, backend.module_ir())
            .map_err(|e| BuildStop::Environment(format!("write {}: {e}", out.display())))?;
        return Ok(());
    }

    // ---- per-module units (s31: the D7 spine, coarse and batch) ----
    let pkg = &res.package;
    // FileId index → sema module.
    let mut file_mod: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (mi, md) in pkg.modules.iter().enumerate() {
        for &fi in &md.files {
            file_mod.insert(pkg.files[fi].raw.file.index() as u32, mi);
        }
    }
    // Group WIR functions by defining module; synthetic functions (the
    // entry shim) ride the root module's object (index 0 by s12
    // construction).
    let mut by_module: std::collections::HashMap<usize, Vec<wolf_wir::FuncId>> =
        std::collections::HashMap::new();
    for (fid, f) in module.funcs.iter() {
        let mi = f
            .src_file
            .and_then(|fi| file_mod.get(&fi).copied())
            .unwrap_or(0);
        by_module.entry(mi).or_default().push(fid);
    }
    // s12 interfaces, topo-indexed → per-module (pkg_hash covers the
    // package-visible surface: what in-package dependents can see).
    let ifaces = wolf_sema::build_interfaces(pkg);
    let mut iface_of: std::collections::HashMap<usize, &wolf_sema::Interface> =
        std::collections::HashMap::new();
    for (i, &mi) in pkg.topo.iter().enumerate() {
        iface_of.insert(mi, &ifaces[i]);
    }
    // A dep's key contribution is its SURFACE hash — items, impls,
    // dyn records, trusted rows — deliberately NOT `pkg_hash`, whose
    // header chains dep hashes transitively: a pub edit in a leaf must
    // rebuild its direct dependents (their sema rests on the surface)
    // but not the whole downstream cone (D7's two granularities; the
    // wir component still catches genuine transitive codegen effects).
    let surface_hash = |i: &wolf_sema::Interface| -> String {
        let mut acc = String::new();
        for it in &i.items {
            acc.push_str(&format!(
                "item {:?} {:?} {} {}\n",
                it.kind, it.vis, it.name, it.sig
            ));
        }
        for im in &i.impls {
            acc.push_str(&format!(
                "impl {} [{}]\n",
                im.header,
                im.rewrites.join(", ")
            ));
        }
        for d in &i.dyns {
            acc.push_str(&format!(
                "dyn {} {} [{}]\n",
                d.name,
                d.dyn_safe,
                d.methods.join(", ")
            ));
        }
        for (m, o) in &i.trusted {
            acc.push_str(&format!("trusted {m} {o}\n"));
        }
        sha256_hex(acc.as_bytes())
    };
    // D7: a `.wprof` is a BUILD INPUT, so it keys the build like any
    // other input. The tag below is the profile file's own content
    // hash, which means:
    //   - the same source with a different profile is a different key,
    //     so a stale object is never reused across a profile change;
    //   - the same source with the same profile hits the cache, and the
    //     hit is byte-identical to a cold build (the s43 invariant,
    //     unchanged);
    //   - a build with NO profile keys as `-`, exactly as before s45,
    //     so nothing about the default path moved.
    // The `.wprof` VERSION rides too: a reader change must invalidate
    // objects even when the file's bytes did not move.
    let pgo_comp = match (&opts.profile_gen, &opts.profile_use, &profile) {
        (Some(_), _, _) => "gen".to_string(),
        (None, Some(_), Some(p)) => format!(
            "use/{}/{}",
            wolf_wir::profile::WPROF_VERSION,
            &sha256_hex(p.render().as_bytes())[..16]
        ),
        _ => "-".to_string(),
    };
    let mut env_comp = format!(
        "wolf {} commit {} abi {} profile {} pgo {}",
        env!("CARGO_PKG_VERSION"),
        option_env!("WOLF_COMMIT").unwrap_or("unknown"),
        wolf_backend::abi::CONVENTION_VERSION,
        match (opts.release, opts.checked) {
            (true, _) => "release",
            (false, true) => "checked",
            (false, false) => "debug",
        },
        pgo_comp,
    );
    // Ordered objects (sections and definition order) differ from today's,
    // which COFF keeps: a cached object never crosses between them.
    env_comp.push_str(&format!(
        " {} ordered={}",
        code_layout::cache_tag(&opts.cold_functions),
        module.funcs.values().any(|f| f.code_home.is_some())
    ));
    // Debug CFI changes object bytes independently of the selected tier.
    if opts.debug_frame {
        env_comp.push_str(" debug-frame-v1");
    }
    // kw04: a freestanding object is a different object for the same
    // source; a hosted build's key is unchanged.
    if target.is_freestanding() {
        env_comp.push_str(&format!(" target {}", wolf_backend::target::FREESTANDING));
    }
    let mut units: Vec<ModUnit> = Vec::new();
    // ---- release: cluster units (s43 target 5) -------------------------
    //
    // Release-mode incrementality is deliberately COARSE (D4): the
    // object cache is keyed per cluster on (member + import body
    // hashes, summary format, toolchain/ABI/profile). A clean hit
    // skips LLVM for that cluster; no finer promise is made, because
    // the dev loop is Tier-F's job.
    if let Some(wp) = &whole {
        // Functions minted AFTER clustering (the entry shim) belong to
        // no cluster; they ride the one that owns `main`.
        let extras: Vec<wolf_wir::FuncId> = wolf_wir::midend::unowned(&module, &wp.clusters);
        let extra_owner = wp
            .clusters
            .iter()
            .position(|c| c.members.iter().any(|m| m == "main"))
            .unwrap_or(0);
        for (i, c) in wp.clusters.iter().enumerate() {
            let mut funcs = wolf_wir::midend::member_ids(&module, c);
            if i == extra_owner {
                funcs.extend(extras.iter().copied());
                funcs.sort();
                funcs.dedup();
            }
            if funcs.is_empty() {
                continue;
            }
            let wir_text = wolf_wir::print_selected(&module, &funcs);
            // s125: canonical WIR deliberately drops srcspans (D8), but
            // trap SITES are codegen output resolved from them — a
            // line-shifting edit that leaves every body hash intact
            // must still rebuild the cluster, or a cached object serves
            // stale `  at file:line:col` coordinates. The src component
            // (previously "-") keys exactly the site-relevant inputs:
            // each member's srcspan stream plus its file's display path
            // and line-start table.
            let mut site_acc = String::new();
            let mut site_files: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
            for &fid in &funcs {
                let f = &module.funcs[fid];
                let Some(fi) = f.src_file else { continue };
                site_files.insert(fi);
                site_acc.push_str(&format!("fn {} file {fi}\n", f.name));
                for &b in &f.layout {
                    for &i in &f.blocks[b].insts {
                        if let Some(sp) = f.srcspan(i) {
                            site_acc.push_str(&format!("{}..{} ", sp.lo, sp.hi));
                        }
                    }
                }
                site_acc.push('\n');
            }
            for fi in site_files {
                if let Some(unit) = pkg.files.iter().find(|u| u.raw.file.index() as u32 == fi) {
                    site_acc.push_str(&format!("file {fi} {}\n", unit.raw.display));
                    for (i, &b) in unit.raw.src.iter().enumerate() {
                        if b == b'\n' {
                            site_acc.push_str(&format!("{} ", i + 1));
                        }
                    }
                    site_acc.push('\n');
                }
            }
            let comps = KeyComps {
                env: env_comp.clone(),
                src: sha256_hex(site_acc.as_bytes()),
                deps: "-".to_string(),
                wir: sha256_hex(format!("{wir_text}\ntags:{}", module.tags.join(",")).as_bytes()),
                sum: format!("summary-format {} {}", wp.stats.summary_version, c.key),
            };
            let key = sha256_hex(
                format!(
                    "{}\n{}\n{}\n{}\n{}\n{}",
                    comps.env, c.name, comps.src, comps.deps, comps.wir, comps.sum
                )
                .as_bytes(),
            );
            units.push(ModUnit {
                name: c.name.clone(),
                is_entry: shim.is_some_and(|s| funcs.contains(&s)),
                funcs,
                key,
                comps,
                statics_here: false,
            });
        }
        // The entry shim must land in exactly one object (none on the
        // freestanding target, which has no shim).
        debug_assert_eq!(
            units.iter().filter(|u| u.is_entry).count(),
            usize::from(shim.is_some()),
            "exactly one cluster carries the entry shim"
        );
    }
    for &mi in &pkg.topo {
        if whole.is_some() {
            break; // clusters replaced the module partition
        }
        let Some(funcs) = by_module.get(&mi) else {
            continue; // type-only modules produce no object
        };
        let md = &pkg.modules[mi];
        let dotted = md.dotted();
        let name = if dotted.is_empty() {
            "root".to_string()
        } else {
            dotted
        };
        // (a) module source: (FileId index, display, bytes) — the file
        // indices anchor the DWARF file table, so they key too.
        let mut src_acc = String::new();
        for &fi in &md.files {
            let raw = &pkg.files[fi].raw;
            src_acc.push_str(&format!("{}#{}\n", raw.file.index(), raw.display));
            src_acc.push_str(&sha256_hex(&raw.src));
            src_acc.push('\n');
        }
        // (b) direct dep interface hashes (pkg_hash chains through dep
        // export hashes, so transitive interface changes flow).
        let mut deps_acc = String::new();
        for &d in &md.deps {
            let h = iface_of
                .get(&d)
                .map(|i| surface_hash(i))
                .unwrap_or_default();
            deps_acc.push_str(&format!("{}={h}\n", pkg.modules[d].dotted()));
        }
        // (c) the exact codegen input: the canonical printed WIR of
        // this module's functions (D8 — catches everything the source
        // ⊕ iface key cannot see: CTFE folds from dep bodies, the
        // package-global error-tag table, convention-visible types).
        let wir_text = wolf_wir::print_selected(&module, funcs);
        let comps = KeyComps {
            env: env_comp.clone(),
            src: sha256_hex(src_acc.as_bytes()),
            deps: sha256_hex(deps_acc.as_bytes()),
            wir: sha256_hex(format!("{wir_text}\ntags:{}", module.tags.join(",")).as_bytes()),
            sum: "-".to_string(),
        };
        let key = sha256_hex(
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}",
                comps.env, name, comps.src, comps.deps, comps.wir, comps.sum
            )
            .as_bytes(),
        );
        let is_entry = shim.is_some_and(|s| funcs.contains(&s));
        units.push(ModUnit {
            name,
            funcs: funcs.clone(),
            key,
            comps,
            is_entry,
            statics_here: false,
        });
    }
    // kw09 (`[mem.static]`, `[abi.link.script]`): module state is defined
    // in exactly one object — the entry unit's, else the first — and
    // imported by the rest. That object's codegen input grows by the
    // state it defines, so its key folds that text in; a program with no
    // module state keys every object exactly as before.
    let statics_text = wolf_wir::print_statics(&module);
    if !statics_text.is_empty()
        && let Some(owner) = units
            .iter()
            .position(|u| u.is_entry)
            .or_else(|| (!units.is_empty()).then_some(0))
    {
        let u = &mut units[owner];
        u.statics_here = true;
        u.comps.wir = sha256_hex(format!("{}\nstatics:\n{statics_text}", u.comps.wir).as_bytes());
        u.key = sha256_hex(
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}",
                u.comps.env, u.name, u.comps.src, u.comps.deps, u.comps.wir, u.comps.sum
            )
            .as_bytes(),
        );
    }

    // The cache root (`.lu-cache/`, D7): `--no-cache` bypasses reads
    // AND writes — the determinism oracle builds fully fresh.
    //
    // An INSTRUMENTED build never touches the object cache at all
    // (s45): its objects are not release artifacts, they are a
    // measuring instrument, and the surest way to keep one out of a
    // release binary is for it never to be written down. The key would
    // have kept them apart on its own; not writing them means the
    // question cannot arise.
    let cache = if opts.no_cache || opts.profile_gen.is_some() {
        None
    } else {
        opts.cache_root.as_ref().map(|r| r.join(".lu-cache"))
    };
    // s12 interface-file emission: every module's `.wolfi` + content
    // hash persists next to the objects it keys.
    if let Some(cache) = &cache {
        let ifdir = cache.join("ifaces");
        let _ = std::fs::create_dir_all(&ifdir);
        for (i, &mi) in pkg.topo.iter().enumerate() {
            let dotted = pkg.modules[mi].dotted();
            let name = if dotted.is_empty() { "root" } else { &dotted };
            let _ = std::fs::write(
                ifdir.join(format!("{name}.wolfi")),
                wolf_sema::encode(&ifaces[i]),
            );
        }
    }

    // Mach-O has subsections via symbols, not separate function sections.
    // Native cold definitions therefore get an object of their own. This is
    // AFTER optimization: cluster membership and import decisions do not move.
    if cfg!(target_os = "macos") && !opts.release && !target.is_freestanding() {
        let mut split = Vec::new();
        for mut unit in units {
            let cold: Vec<_> = unit
                .funcs
                .iter()
                .copied()
                .filter(|&id| module.funcs[id].cold)
                .collect();
            if cold.is_empty() {
                split.push(unit);
                continue;
            }
            let mut cold_unit = unit.clone();
            cold_unit.name.push_str("$cold");
            cold_unit.key = sha256_hex(format!("{} cold", unit.key).as_bytes());
            cold_unit.funcs = cold;
            cold_unit.is_entry = shim.is_some_and(|id| cold_unit.funcs.contains(&id));
            unit.funcs.retain(|id| !module.funcs[*id].cold);
            unit.is_entry = shim.is_some_and(|id| unit.funcs.contains(&id));
            if !unit.funcs.is_empty() {
                cold_unit.statics_here = false;
                split.push(unit);
            }
            split.push(cold_unit);
        }
        units = split;
    }

    // Physical definition order is stable even when optimization clusters change.
    for unit in &mut units {
        if !unit
            .funcs
            .iter()
            .any(|&id| module.funcs[id].code_home.is_some())
        {
            continue;
        }
        unit.funcs.sort_by(|a, b| {
            let a = &module.funcs[*a];
            let b = &module.funcs[*b];
            (&a.code_home, &a.name).cmp(&(&b.code_home, &b.name))
        });
    }

    // Acquire object bytes per unit: cache hit or compile. Clusters
    // lower through the backend INDEPENDENTLY (s43 target 4), so the
    // release tier fans them out over the machine's cores — one
    // backend instance per worker, results collected IN UNIT ORDER so
    // the link inputs (and the accounting lines) stay byte-stable
    // whatever the thread schedule did (D4).
    wolf_span::progress::event(wolf_span::progress::Event::Units(units.len()));
    let acquire = |u: &ModUnit| -> UnitResult {
        let _progress = wolf_span::progress::span("unit", &u.name, "codegen", "");
        let obj_file = cache
            .as_ref()
            .map(|c| c.join("obj").join(format!("{}-{}.o", u.name, &u.key[..16])));
        let manifest_file = cache
            .as_ref()
            .map(|c| c.join("modules").join(format!("{}.json", u.name)));
        if let Some(p) = &obj_file
            && p.is_file()
        {
            let bytes = std::fs::read(p)
                .map_err(|e| BuildStop::Environment(format!("read {}: {e}", p.display())))?;
            let log = opts.verbose.then(|| {
                format!(
                    "wolf build: {}: reused object (key {})",
                    u.name,
                    &u.key[..16]
                )
            });
            wolf_span::progress::event(wolf_span::progress::Event::UnitDone { reused: true });
            return Ok((bytes, log));
        }
        let log = opts.verbose.then(|| {
            let old = manifest_file
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let reason = match old {
                None => "new".to_string(),
                Some(old) => {
                    if old["env"].as_str() != Some(&u.comps.env) {
                        "toolchain/profile changed".to_string()
                    } else if old["src"].as_str() != Some(&u.comps.src) {
                        "source changed".to_string()
                    } else if old["deps"].as_str() != Some(&u.comps.deps) {
                        "dep interface changed".to_string()
                    } else if old["sum"].as_str() != Some(&u.comps.sum) {
                        "summary/cluster changed".to_string()
                    } else if old["wir"].as_str() != Some(&u.comps.wir) {
                        "codegen input changed".to_string()
                    } else {
                        "object missing".to_string()
                    }
                }
            };
            format!("wolf build: {}: compiled ({reason})", u.name)
        });
        let bytes = compile_unit(&module, u, shim, pkg, opts, branch_weights.clone(), target)?;
        if let Some(p) = &obj_file {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
                // Prune stale keys of this unit (one live object per
                // unit; the cache never grows unboundedly).
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for e in entries.flatten() {
                        let fname = e.file_name().to_string_lossy().into_owned();
                        if fname.starts_with(&format!("{}-", u.name))
                            && fname.ends_with(".o")
                            && e.path() != *p
                        {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
            }
            let _ = std::fs::write(p, &bytes);
        }
        if let Some(p) = &manifest_file {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let manifest = serde_json::json!({
                "key": u.key,
                "env": u.comps.env,
                "src": u.comps.src,
                "deps": u.comps.deps,
                "wir": u.comps.wir,
                "sum": u.comps.sum,
            });
            let _ = std::fs::write(p, manifest.to_string());
        }
        wolf_span::progress::event(wolf_span::progress::Event::UnitDone { reused: false });
        Ok((bytes, log))
    };
    drop(phase_progress);
    phase_progress = wolf_span::progress::span("package", &progress_unit, "codegen", "");
    let codegen_start = std::time::Instant::now();
    let acquired: Vec<UnitResult> = if whole.is_some() && units.len() > 1 {
        use rayon::prelude::*;
        units.par_iter().map(&acquire).collect()
    } else {
        units.iter().map(&acquire).collect()
    };
    let codegen_wall = codegen_start.elapsed();
    let mut objects: Vec<(String, Vec<u8>)> = Vec::new();
    for (u, got) in units.iter().zip(acquired) {
        let (bytes, log) = got?;
        if let Some(log) = log {
            eprintln!("{log}");
        }
        objects.push((u.name.clone(), bytes));
    }
    if opts.verbose {
        // Phase-resolved codegen wall time: the number the parallel
        // scaling lane scrapes (the frontend and mid-end ahead of it
        // are serial, so total wall would understate the phase). No
        // colon after `codegen` — the cache-accounting scrapers key on
        // `wolf build: <unit>: <verdict>`.
        eprintln!(
            "wolf build: codegen {} unit(s) in {:.3}s",
            units.len(),
            codegen_wall.as_secs_f64()
        );
    }

    // `--emit=obj`: write the relocatable objects and stop.
    if opts.emit == Emit::Obj {
        if let [(_, bytes)] = objects.as_slice() {
            std::fs::write(out, bytes)
                .map_err(|e| BuildStop::Environment(format!("write {}: {e}", out.display())))?;
        } else {
            for (name, bytes) in &objects {
                let p = out.with_extension(format!("{name}.o"));
                std::fs::write(&p, bytes)
                    .map_err(|e| BuildStop::Environment(format!("write {}: {e}", p.display())))?;
            }
        }
        // kw05 (`[abi.asm.link]`): each listed source's object beside
        // the build's own, `K.asm-<stem>.o`, for the boot code's link.
        for (spelled, src) in &listed_asm.sources {
            let obj = asm::beside(out, spelled);
            asm::assemble(spelled, src, &obj, target, opts.assembler.as_deref())
                .map_err(BuildStop::Environment)?;
            if opts.verbose {
                eprintln!("wolf build: assembled {spelled} -> {}", obj.display());
            }
        }
        // kw12 (`[abi.target.none.alloc]`): an object that calls into the
        // freestanding runtime gets the runtime's `no_std` archive beside
        // it, `K.rt-none.a`, for the boot code's link. An object that
        // allocates nothing gets none, and imports exactly what it did.
        if needs_none_rt {
            let lib = find_none_rt_lib().ok_or_else(|| {
                BuildStop::Environment(format!(
                    "{} not found next to the `wolf` binary — this program allocates on \
                     target {} and links the freestanding runtime (build it with `cargo \
                     xtask rt-none`, or point WOLF_RT_NONE_LIB at it)",
                    wolf_backend::target::NONE_RT_LIB,
                    wolf_backend::target::FREESTANDING
                ))
            })?;
            let dst = out.with_extension("rt-none.a");
            std::fs::copy(&lib, &dst).map_err(|e| {
                BuildStop::Environment(format!("copy {} -> {}: {e}", lib.display(), dst.display()))
            })?;
            if opts.verbose {
                eprintln!(
                    "wolf build: freestanding runtime {} -> {}",
                    lib.display(),
                    dst.display()
                );
            }
        }
        return Ok(());
    }
    // kw05 (`[abi.asm.link]`): a linked build hands each listed
    // source's object to the link beside the module objects. A build
    // that lists nothing links exactly as before.
    for (spelled, src) in &listed_asm.sources {
        let tmp = std::env::temp_dir().join(format!(
            "wolf-asm-{}-{}.o",
            std::process::id(),
            objects.len()
        ));
        let assembled = asm::assemble(spelled, src, &tmp, target, opts.assembler.as_deref())
            .and_then(|()| std::fs::read(&tmp).map_err(|e| format!("read {}: {e}", tmp.display())));
        let _ = std::fs::remove_file(&tmp);
        let bytes = assembled.map_err(BuildStop::Environment)?;
        let stem = Path::new(spelled)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "asm".to_string());
        objects.push((format!("asm-{stem}"), bytes));
    }
    // `[abi.target.none.hooks]` (kw04): the hosted toolchain defines the
    // trap hook as the runtime's own report-and-exit, so a hosted program
    // that calls `wolf_trap` (as a freestanding object's logic does when
    // a hosted test links it) traps exactly as its own checks do. It is a
    // LINK-TIME alias, added only when the program imports the hook: a
    // `wolf_trap` compiled into `libwolf_rt.a` moved every hosted binary
    // (its debug info and LLVM's `.llvm.<hash>` names), and hosted
    // binaries must not move.
    let trap_hook = module.funcs.values().any(|f| {
        f.ext_funcs
            .values()
            .any(|e| e.name == format!("c.{}", wolf_backend::target::TRAP_HOOK))
    });
    drop(phase_progress);
    let _link_progress = wolf_span::progress::span("package", &progress_unit, "link", "");
    link_objects(
        &objects,
        out,
        opts.verbose,
        trap_hook,
        opts.linker.as_deref(),
        &module,
        shim,
        opts.strip,
        static_files.as_ref(),
    )
}

/// The files `--static` links with, or why this build cannot be static: said
/// before the front end runs.
fn static_files(
    opts: &BuildOpts,
    target: wolf_backend::target::Target,
) -> Result<static_link::Files, BuildStop> {
    if target.is_freestanding() {
        return Err(BuildStop::Environment(
            "--static requires a hosted link; a freestanding build links nothing".into(),
        ));
    }
    if opts.emit != Emit::Bin {
        return Err(BuildStop::Environment(
            "--static says how a program is linked; it goes with --emit=bin alone".into(),
        ));
    }
    let exe = std::env::current_exe().ok();
    static_link::supported(std::env::consts::OS, std::env::consts::ARCH)
        .and_then(|()| {
            static_link::Files::find(
                std::env::var_os(static_link::DIR_VAR),
                exe.as_deref().and_then(Path::parent),
            )
        })
        .map_err(BuildStop::Environment)
}

/// `--codegen-report` (s43): the whole-program phase's decisions, in
/// the frozen summary format plus one line per cluster. OUR diagnostic
/// surface — the partition itself stays compiler-chosen.
fn codegen_report(wp: &wolf_wir::midend::WholeProgram) -> String {
    let mut out = String::from("wolf codegen-report\n");
    out.push_str(&wp.summary.render());
    for c in &wp.clusters {
        out.push_str(&format!(
            "cluster {} size={} key={} members=[{}] imports=[{}]\n",
            c.name,
            c.size,
            &c.key[..16],
            c.members.join(","),
            c.imports.join(",")
        ));
    }
    out.push_str(&format!("{}\n", wp.stats));
    out
}

/// Release-tier emission options: `WOLF_STRIP_FACTS=1` lowers with
/// EVERY fact channel silenced — no `noalias`/`readonly`/`deref`, no
/// scoped-noalias, no `!range`/`!invariant.load`/`!prof`, alignment
/// claims dropped to 1.
///
/// This is s44's metadata-drop sentinel (D42 ruling 3), the permanent
/// nightly lane that PRICES the bonus channel: metadata is a bonus (D2)
/// — our own mid-end exploits the same facts in WIR, so dropping it
/// costs speed, never correctness. Compiling the A-family both ways per
/// commit is how channel decay (an LLVM bump quietly ignoring us) shows
/// up as a number instead of as a mystery. Never a supported build
/// mode; the flag is deliberately an env var, not a CLI switch.
/// `branch_weights` is s45's measured `!prof` channel; `None` (no
/// profile) leaves the IR byte-identical to a pre-s45 build, and
/// `WOLF_STRIP_FACTS=1` silences it with every other channel — a
/// measured weight is a fact like any other, and the sentinel prices
/// it beside them.
fn emit_opts(
    branch_weights: Option<wolf_codegen_llvm::BranchWeights>,
    target: wolf_backend::target::Target,
) -> wolf_codegen_llvm::EmitOptions {
    wolf_codegen_llvm::EmitOptions {
        strip_facts: std::env::var("WOLF_STRIP_FACTS").as_deref() == Ok("1"),
        branch_weights,
        // The host target (s127): the backend resolves `None` to the
        // host and refuses unsupported hosts by name. The freestanding
        // target (kw04) is pinned explicitly and emitted from any host.
        target: target
            .is_freestanding()
            .then_some(wolf_codegen_llvm::ReleaseTarget::X86_64None),
    }
}

/// The build's target (kw04, `[abi.target]`, K1): `--target`, else the
/// root manifest's `target` when this command reads it, else the host.
/// A freestanding build emits objects only (`[abi.target.none]`): `bin`
/// is refused by name, as are the two hosted-runtime build modes.
fn build_target(
    opts: &BuildOpts,
    project: Option<&wolf_pkg::Project>,
) -> Result<wolf_backend::target::Target, BuildStop> {
    use wolf_backend::target::{FREESTANDING, Target};
    let spelled = match &opts.target {
        Some(t) => Some(t.clone()),
        None if opts.manifest_target => {
            project.and_then(|p| p.target.as_ref().map(|(t, _)| t.clone()))
        }
        None => None,
    };
    let Some(spelled) = spelled else {
        return Ok(Target::Host);
    };
    let target = Target::parse(&spelled, &wolf_sema::attrs::host_target())
        .map_err(BuildStop::Environment)?;
    if target.is_freestanding() {
        if opts.emit == Emit::Bin {
            return Err(BuildStop::Environment(format!(
                "target {FREESTANDING} emits objects only — pass `--emit=obj` (`bin` needs a \
                 hosted target's `main` shim, runtime library and linker; the boot code that \
                 calls your `export fn` links the object)"
            )));
        }
        if opts.checked {
            return Err(BuildStop::Environment(format!(
                "--checked is the hosted runtime's checked profile; target {FREESTANDING} has \
                 no runtime"
            )));
        }
        if opts.profile_gen.is_some() {
            return Err(BuildStop::Environment(format!(
                "--profile-gen writes its profile through the hosted runtime; target \
                 {FREESTANDING} has none"
            )));
        }
    }
    Ok(target)
}

/// Read a `.wprof` for `--profile=`. A file the compiler cannot read is
/// a LOUD build error: silently continuing without it would make "PGO
/// did nothing" indistinguishable from "the file was a typo", and the
/// format's own rule is work-or-refuse, never misread.
fn load_profile(path: &Path) -> Result<wolf_wir::profile::Profile, BuildStop> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| BuildStop::Environment(format!("--profile={}: {e}", path.display())))?;
    wolf_wir::profile::Profile::parse(&text)
        .map_err(|e| BuildStop::Environment(format!("--profile={}: {e}", path.display())))
}

/// Compile one module unit to relocatable object bytes: its own
/// backend instance, its own DWARF builder over ONLY its files (the
/// object must not observe other modules' file tables — cache keys
/// don't fold them), trap table + entry shim only in the entry unit.
/// `release` selects the LLVM tier (s41) behind the SAME trait — the
/// driver branches on capabilities below, never on identity.
fn compile_unit(
    module: &wolf_wir::Module,
    u: &ModUnit,
    shim: Option<wolf_wir::FuncId>,
    pkg: &wolf_sema::Package,
    opts: &BuildOpts,
    branch_weights: Option<wolf_codegen_llvm::BranchWeights>,
    target: wolf_backend::target::Target,
) -> Result<Vec<u8>, BuildStop> {
    let refuse = |e: wolf_backend::BackendError| match e {
        wolf_backend::BackendError::Unsupported(reason) => BuildStop::Refused {
            phase: "wir",
            reason,
            span: None,
        },
        wolf_backend::BackendError::Environment(reason) => BuildStop::Environment(reason),
        wolf_backend::BackendError::Internal(msg) => {
            eprintln!("wolf build: ICE: backend: {msg}");
            std::process::exit(2);
        }
    };
    let mut backend: Box<dyn wolf_backend::Backend> = if opts.release {
        Box::new(
            wolf_codegen_llvm::LlvmBackend::with_options(emit_opts(branch_weights, target))
                .map_err(refuse)?,
        )
    } else {
        // kw09 (`[abi.link.section]`): per-function sections only for an
        // object that places a function — every other object is laid
        // out exactly as before.
        let placed = u
            .funcs
            .iter()
            .any(|&f| module.funcs[f].section.is_some() || module.funcs[f].code_home.is_some());
        Box::new(wolf_codegen_clif::ClifBackend::for_target_with(target, placed).map_err(refuse)?)
    };
    // The unit's source files as plain data — display path + line
    // starts — for two consumers with one truth: the trap-site
    // rendering (s125, every tier) and the DWARF builder (s30, the
    // debug tier). Only THIS unit's files, as before (the object must
    // not observe other modules' file tables — cache keys don't fold
    // them).
    let mut files = std::collections::HashMap::new();
    let unit_files: std::collections::HashSet<u32> = u
        .funcs
        .iter()
        .filter_map(|&f| module.funcs[f].src_file)
        .collect();
    for unit in &pkg.files {
        let idx = unit.raw.file.index() as u32;
        if !unit_files.contains(&idx) {
            continue;
        }
        let mut line_starts = vec![0u32];
        for (i, &b) in unit.raw.src.iter().enumerate() {
            if b == b'\n' {
                line_starts.push(i as u32 + 1);
            }
        }
        files.insert(
            idx,
            wolf_backend::dwarf::SourceFile {
                path: unit.raw.display.clone(),
                line_starts,
            },
        );
    }
    backend.source_files(files.clone());
    // DWARF v0 (s30): the debug tier always carries debug info — the
    // Cranelift backend IS the debug tier (release is the LLVM tier,
    // s41). The builder collects the DebugSink stream per object.
    let mut dwarf = if backend.capabilities().dwarf_fidelity != wolf_backend::DwarfFidelity::None {
        let comp_dir = std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|_| ".".to_string());
        Some(
            wolf_backend::dwarf::DwarfBuilder::new(comp_dir, files)
                .with_frame_info(opts.debug_frame),
        )
    } else {
        None
    };
    let mut null = wolf_backend::NullDebugSink;
    let sink: &mut dyn wolf_backend::DebugSink = match dwarf.as_mut() {
        Some(d) => d,
        None => &mut null,
    };
    wolf_codegen_clif::compile_selected(
        backend.as_mut(),
        module,
        &u.funcs,
        if u.is_entry { shim } else { None },
        u.is_entry,
        u.statics_here,
        true,
        sink,
    )
    .map_err(refuse)?;
    if let Some(dwarf) = &dwarf {
        let sections = dwarf.finish().unwrap_or_else(|e| {
            eprintln!("wolf build: ICE: DWARF emission failed: {e}");
            std::process::exit(2);
        });
        backend.add_debug_sections(sections).map_err(refuse)?;
    }
    let product = backend.finish().map_err(refuse)?;
    Ok(product.bytes)
}

/// Probe (once) for `ld.lld` on PATH; `Some("-fuse-ld=lld")` routes
/// the link through lld (D1: lld ships with the toolchain — packaging
/// is c13/s66's problem, the probe is v0's honest posture).
///
/// macOS carve-out (s59): v0 links through `cc` = Apple clang = Apple
/// ld, whose AUTOMATIC ad-hoc code signature is the v0 codesigning
/// story — an arm64 Mach-O executes only if signed, and Apple ld signs
/// every output by itself. lld is never routed here even when a
/// homebrew/rustup `ld.lld` sits on PATH; the NAMED condition for ever
/// routing it is passing `-Wl,-adhoc_codesign` in the same motion
/// (lld does not sign by default), which stays unbuilt until a sprint
/// needs it.
fn lld_fuse_flag() -> Option<&'static str> {
    path_lld().map(|_| "-fuse-ld=lld")
}

/// The `ld.lld` the probe found on PATH (wolf-lang#1082): where PATH
/// resolves it, and the first line of its `--version`, which `wolf build`
/// names in a note so a binary's bytes never depend on an unannounced
/// linker.
struct PathLld {
    path: PathBuf,
    version: String,
}

fn path_lld() -> Option<&'static PathLld> {
    if cfg!(target_os = "macos") {
        return None;
    }
    use std::sync::OnceLock;
    static PROBE: OnceLock<Option<PathLld>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let out = std::process::Command::new("ld.lld")
                .arg("--version")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            let version = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let path = std::env::var_os("PATH")
                .and_then(|p| {
                    std::env::split_paths(&p)
                        .map(|d| d.join("ld.lld"))
                        .find(|c| c.is_file())
                })
                .unwrap_or_else(|| PathBuf::from("ld.lld"));
            Some(PathLld { path, version })
        })
        .as_ref()
}

/// Link the module objects + the runtime staticlib into an executable.
/// Unix hosts go through the system C driver (`-fuse-ld=lld` when the
/// probe finds lld); windows goes through a COFF linker found by
/// [`windows_linker`]'s documented order. Objects are staged under
/// deterministic temp names so cached and `--no-cache` links see
/// identical inputs (the CI determinism check's ground).
#[allow(clippy::too_many_arguments)]
fn link_objects(
    objects: &[(String, Vec<u8>)],
    out: &Path,
    verbose: bool,
    trap_hook: bool,
    linker: Option<&Path>,
    module: &wolf_wir::Module,
    shim: Option<wolf_wir::FuncId>,
    strip: Strip,
    static_files: Option<&static_link::Files>,
) -> Result<(), BuildStop> {
    let selected = link::effective(linker, std::env::var_os("WOLF_LD"));
    if selected.is_some() {
        link::supported().map_err(BuildStop::Environment)?;
    }
    // A static link takes the musl runtime from its own files, whatever
    // `WOLF_RT_LIB` names.
    let rt = match static_files {
        Some(_) => PathBuf::new(),
        None => find_rt_lib().ok_or_else(|| {
            BuildStop::Environment(format!(
                "{RT_LIB_NAME} not found next to the `wolf` binary (build it with \
                 `cargo build -p wolf_rt`, or point WOLF_RT_LIB at it)"
            ))
        })?,
    };
    // The staging dir is UNIQUE per link (pid + nanos): two
    // concurrent links may stage byte-identical objects, and a shared
    // directory hands one link's post-link cleanup the other link's
    // inputs (the s59 content-hash scheme collided by design exactly
    // when content was equal — measured as a raced `remove_dir_all`
    // deleting `00-root.o` under a running `cc`). Determinism on
    // macOS, where the binary EMBEDS staging paths in its N_OSO
    // stabs, is restored below by `-oso_prefix` instead: normalize
    // the path out of the binary, never pin the directory.
    let dir = std::env::temp_dir().join(format!(
        "wolf-link-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|e| BuildStop::Environment(format!("create {}: {e}", dir.display())))?;
    let mut paths = Vec::new();
    for (i, (name, bytes)) in objects.iter().enumerate() {
        let p = dir.join(format!("{i:02}-{name}.{OBJ_EXT}"));
        std::fs::write(&p, bytes)
            .map_err(|e| BuildStop::Environment(format!("write {}: {e}", p.display())))?;
        paths.push(p);
    }
    let layout_args =
        code_layout::link_args(module, shim, &dir, objects).map_err(BuildStop::Environment)?;
    let result = if let Some(files) = static_files {
        let mut line = static_link::line(
            files,
            &paths,
            out,
            &layout_args,
            strip.elf_link_flag(),
            trap_hook,
        );
        let tool = selected.unwrap_or_else(|| {
            line.extend(lld_fuse_flag().map(Into::into));
            PathBuf::from(std::env::var_os("CC").unwrap_or_else(|| "cc".into()))
        });
        link::run_static(&tool, &line, out, verbose).map_err(BuildStop::Environment)
    } else if let Some(linker) = selected {
        link::selected(
            &linker,
            &paths,
            out,
            &rt,
            verbose,
            trap_hook,
            &layout_args,
            strip.elf_link_flag(),
        )
        .map_err(BuildStop::Environment)
    } else {
        link_staged(
            &paths,
            out,
            &rt,
            &dir,
            verbose,
            trap_hook,
            &layout_args,
            strip,
        )
    };
    // The stable layout's check reads the linked image's function symbols.
    // An ELF `--strip=all` link leaves none, so the check is skipped there
    // (the ordering arguments were still passed); on macOS `strip` runs
    // after the check.
    let checked = !(cfg!(not(target_os = "macos")) && strip == Strip::All);
    if !checked && verbose {
        eprintln!(
            "wolf build: note: --strip=all leaves no symbols, so the stable layout is not checked in {}",
            out.display()
        );
    }
    let result = result.and_then(|()| {
        if checked {
            code_layout::verify(out, module, shim).map_err(BuildStop::Environment)
        } else {
            Ok(())
        }
    });
    #[cfg(target_os = "macos")]
    let result = result.and_then(|()| {
        if strip != Strip::All {
            return Ok(());
        }
        let s = status::run_tool(std::process::Command::new("strip").arg(out))
            .map_err(|e| BuildStop::Environment(format!("cannot run `strip`: {e}")))?;
        if s.success() {
            Ok(())
        } else {
            Err(BuildStop::Environment(format!(
                "`strip {}` failed ({s})",
                out.display()
            )))
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The runtime staticlib's file name: rustc's own spelling per target
/// (`wolf_rt.lib` on MSVC, `libwolf_rt.a` everywhere else — the dist
/// stages it under the same name, 10c2bf8).
const RT_LIB_NAME: &str = if cfg!(windows) {
    "wolf_rt.lib"
} else {
    "libwolf_rt.a"
};

/// Staged object extension: `.obj` is what a COFF linker expects to
/// see; `.o` everywhere else.
const OBJ_EXT: &str = if cfg!(windows) { "obj" } else { "o" };

/// The unix link: `cc` + `-fuse-ld=lld` when found. Staged objects,
/// the rt archive, the platform's pthread/dl/m set, section GC.
#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn link_staged(
    paths: &[PathBuf],
    out: &Path,
    rt: &Path,
    dir: &Path,
    verbose: bool,
    trap_hook: bool,
    layout_args: &[std::ffi::OsString],
    strip: Strip,
) -> Result<(), BuildStop> {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let mut cmd = std::process::Command::new(&cc);
    cmd.args(layout_args);
    // macOS determinism, both halves (s59): ZERO_AR_DATE zeroes the
    // debug map's N_OSO timestamps (ld64 honors it; dsymutil treats 0
    // as "no check" — the Rust archives already do this), and
    // `-oso_prefix` strips the unique staging prefix from the N_OSO
    // paths, so cached and fresh links are bit-identical however the
    // staging dir is named. The rt archive's path is checkout-stable
    // and stays absolute, which is what lets dsymutil find it from
    // any working directory.
    #[cfg(target_os = "macos")]
    {
        cmd.env("ZERO_AR_DATE", "1");
        cmd.arg(format!("-Wl,-oso_prefix,{}/", dir.display()));
    }
    cmd.arg("-o").arg(out);
    for p in paths {
        cmd.arg(p);
    }
    // What a Rust staticlib needs from the platform. On linux that is
    // pthreads + libdl + libm as separate archives; on macOS every one
    // of those lives in libSystem, which `cc` links implicitly — an
    // explicit `-ldl` has nothing to resolve to (s59).
    cmd.arg(rt);
    #[cfg(target_os = "macos")]
    cmd.args(["-lpthread", "-lm"]);
    #[cfg(not(target_os = "macos"))]
    cmd.args(["-lpthread", "-ldl", "-lm"]);
    // No `-static-libgcc` on linux-gnu: GCC's unwinder stays in the host's
    // `libgcc_s.so.1`, loaded at start (wolf-lang#1242). Linked in from
    // `libgcc_eh.a` it saved nine system calls and about 180 kB at every
    // start, but GCC 12 and later built against glibc 2.35 or later make
    // that copy call `_dl_find_object`, a glibc 2.35 function, so every
    // program built on such a host (Ubuntu 24.04) refused to start on a
    // glibc 2.34. `glibc_floor` holds the floor.
    // s32 Target 1 ("a wolf binary that never spawns is a C binary"):
    // rustc emits function sections, so section GC drops every
    // wolf_rt entry point the program never calls — the no-spawn CI
    // test asserts no scheduler symbols survive in a no-spawn binary.
    // Debug info is unaffected (non-alloc sections are not collected).
    #[cfg(target_os = "macos")]
    cmd.arg("-Wl,-dead_strip");
    #[cfg(not(target_os = "macos"))]
    cmd.arg("-Wl,--gc-sections");
    // kw04: `wolf_trap` = the runtime's sited reporter, for a program
    // that imports the hook (see `compile_native`); the reporter is
    // forced in, since an alias alone pulls no archive member.
    if trap_hook {
        #[cfg(target_os = "macos")]
        cmd.args([
            "-Wl,-u,___wolf_rt_trap_at",
            "-Wl,-alias,___wolf_rt_trap_at,_wolf_trap",
        ]);
        #[cfg(not(target_os = "macos"))]
        cmd.args([
            "-Wl,--undefined=__wolf_rt_trap_at",
            "-Wl,--defsym=wolf_trap=__wolf_rt_trap_at",
        ]);
    }
    // `--strip`: on ELF the link drops the DWARF (`--strip-debug`) or the
    // DWARF and the symbol table (`--strip-all`); on macOS `-S` writes no
    // debug map, so there is nothing for `dsymutil` (skipped below), and
    // `--strip=all` runs `strip` after the layout check (`link_objects`).
    #[cfg(not(target_os = "macos"))]
    if let Some(flag) = strip.elf_link_flag() {
        cmd.arg(flag);
    }
    #[cfg(target_os = "macos")]
    if strip != Strip::Keep {
        cmd.arg("-Wl,-S");
    }
    if let Some(flag) = lld_fuse_flag() {
        cmd.arg(flag);
    }
    let status = status::run_tool(&mut cmd)
        .map_err(|e| BuildStop::Environment(format!("cannot run `{cc}`: {e}")));
    // macOS (s59): Apple's static link does NOT copy DWARF into the
    // executable — it writes a debug MAP whose entries point at the
    // staging objects, and `dsymutil` links those into `<out>.dSYM`.
    // That must happen BEFORE the staging dir is deleted or the map
    // dangles and no debugger ever sees wolf's line tables. The
    // `-oso_prefix` above made the staged entries RELATIVE, so
    // dsymutil runs from the staging dir (and the out path must be
    // absolute to survive that cwd change).
    #[cfg(target_os = "macos")]
    if strip == Strip::Keep && matches!(&status, Ok(s) if s.success()) {
        let out_abs = std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf());
        match status::run_tool(
            std::process::Command::new("dsymutil")
                .current_dir(dir)
                .arg(&out_abs),
        ) {
            Ok(s) if s.success() => {}
            Ok(s) => eprintln!(
                "wolf build: note: `dsymutil {}` failed ({s}) — the binary runs \
                 but carries no linked debug info (.dSYM)",
                out.display()
            ),
            Err(e) => eprintln!(
                "wolf build: note: cannot run `dsymutil`: {e} — the binary runs \
                 but carries no linked debug info (.dSYM)"
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = dir;
    if verbose {
        eprintln!("wolf build: linked {} with `{cc}`", out.display());
    }
    let status = status?;
    if !status.success() {
        return Err(BuildStop::Environment(format!(
            "`{cc}` failed linking {}{}",
            out.display(),
            link::failure_hint(Path::new(&cc))
        )));
    }
    Ok(())
}

/// The windows link (s60a, the bring-up): a COFF linker in `link.exe`
/// dialect over the staged objects, `wolf_rt.lib`, and the import
/// libraries a Rust staticlib needs on this host — exactly the set
/// `rustc --print native-static-libs` names for wolf_rt
/// (kernel32, ntdll, userenv, ws2_32, dbghelp, bcrypt) plus the
/// dynamic UCRT through `msvcrt.lib` (rustc's own default; the CRT's
/// `mainCRTStartup` is the PE entry and calls wolf's `main` shim).
/// `/SUBSYSTEM:CONSOLE` — a wolf program prints. `/OPT:REF` is the
/// `--gc-sections` twin (the no-spawn posture); `/Brepro` zeroes the
/// PE timestamp so cached and `--no-cache` links are bit-identical.
/// The lld flavors keep wolf's DWARF (`.debug_*` COFF sections) with
/// `/DEBUG:DWARF`; `link.exe` has no such switch and drops them — the
/// debugger story on windows is s60's, not the bring-up's.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn link_staged(
    paths: &[PathBuf],
    out: &Path,
    rt: &Path,
    _dir: &Path,
    verbose: bool,
    trap_hook: bool,
    layout_args: &[std::ffi::OsString],
    // Refused by name at parse time: the hosted Windows link takes no `--strip`.
    _strip: Strip,
) -> Result<(), BuildStop> {
    let linker = windows_linker()?;
    if verbose {
        eprintln!(
            "wolf build: windows linker: {} ({})",
            linker.path.display(),
            linker.how
        );
    }
    let mut cmd = std::process::Command::new(&linker.path);
    cmd.args(layout_args);
    cmd.args(linker.flavor);
    for (k, v) in &linker.env {
        cmd.env(k, v);
    }
    cmd.arg("/NOLOGO")
        .arg(format!("/OUT:{}", out.display()))
        .arg("/SUBSYSTEM:CONSOLE")
        .arg("/OPT:REF")
        .arg("/Brepro");
    if linker.is_lld {
        cmd.arg("/DEBUG:DWARF");
    }
    for p in paths {
        cmd.arg(p);
    }
    cmd.arg(rt);
    cmd.args([
        "kernel32.lib",
        "ntdll.lib",
        "userenv.lib",
        "ws2_32.lib",
        "dbghelp.lib",
        "bcrypt.lib",
        "msvcrt.lib",
    ]);
    // kw04: `wolf_trap` = the runtime's sited reporter, for a program
    // that imports the hook (see `compile_native`).
    if trap_hook {
        cmd.arg("/INCLUDE:__wolf_rt_trap_at")
            .arg("/ALTERNATENAME:wolf_trap=__wolf_rt_trap_at");
    }
    let status = status::run_tool(&mut cmd).map_err(|e| {
        BuildStop::Environment(format!(
            "cannot run the linker `{}` ({}): {e}",
            linker.path.display(),
            linker.how
        ))
    })?;
    if !status.success() {
        return Err(BuildStop::Environment(format!(
            "`{}` ({}) failed linking {}",
            linker.path.display(),
            linker.how,
            out.display()
        )));
    }
    Ok(())
}

/// A COFF linker the windows link step found, and how.
#[cfg(windows)]
struct WindowsLinker {
    path: PathBuf,
    /// Leading arguments that select the `link.exe` dialect
    /// (`rust-lld -flavor link`); empty for a native `lld-link` or
    /// `link.exe`.
    flavor: &'static [&'static str],
    /// The MSVC environment (LIB/PATH) the import libraries live in.
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    is_lld: bool,
    /// Which rung of the discovery order answered — printed under
    /// `--verbose` and in every failure, so a learner can see what
    /// the compiler chose.
    how: &'static str,
}

/// The windows linker discovery order (s60a, documented in
/// `docs/platforms.md`):
///
/// 1. `WOLF_LINKER` — an explicit path, taken as-is (the `CC` twin).
/// 2. `lld-link` on `PATH`, else the LLVM that Visual Studio bundles
///    (`VC\Tools\Llvm\x64\bin\lld-link.exe`).
/// 3. rustup's bundled `rust-lld` (`rustc --print sysroot`, then
///    `lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe`, driven
///    as `-flavor link`) — a learner with a Rust toolchain has this
///    without installing anything else.
/// 4. MSVC `link.exe`, located the way rustc locates it: the current
///    environment when this is a Developer Command Prompt, else the
///    newest Visual Studio / Build Tools install via vswhere and the
///    registry (`find-msvc-tools`, the `cc` crate's own discovery).
/// 5. A NAMED refusal that says what to install.
///
/// Every rung needs the import libraries (`kernel32.lib`, the UCRT —
/// the Windows SDK) and `msvcrt.lib` (the MSVC toolset): they come
/// with Visual Studio Build Tools' "Desktop development with C++"
/// workload, and the discovery hands their `LIB` directories to
/// whichever linker won. Bundling them so no install is needed at
/// all is s47's (mingw-w64 import libs), named in the refusal.
#[cfg(windows)]
fn windows_linker() -> Result<WindowsLinker, BuildStop> {
    const TARGET: &str = "x86_64-pc-windows-msvc";
    let msvc = find_msvc_tools::find_tool(TARGET, "link.exe");
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = msvc
        .as_ref()
        .map(|t| t.env().into_iter().cloned().collect())
        .unwrap_or_default();
    // The import libraries are the real requirement. `LIB` in the
    // caller's environment (a Developer Command Prompt) or the MSVC
    // discovery's own LIB both satisfy it; neither present means no
    // linker can finish, so say so before choosing one.
    let have_libs = env
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("LIB") && !v.is_empty())
        || std::env::var_os("LIB").is_some_and(|v| !v.is_empty());
    if !have_libs {
        return Err(BuildStop::Environment(
            "windows-native: no MSVC toolset / Windows SDK found — the import libraries every \
             linker needs (kernel32.lib, the UCRT, msvcrt.lib) come with Visual Studio Build \
             Tools' \"Desktop development with C++\" workload (MSVC x64 + Windows SDK); install \
             that, or run from a Developer Command Prompt (LIB set). Bundling the libraries so \
             no install is needed is s47's (the s60 campaign)."
                .to_string(),
        ));
    }
    let finish = |path: PathBuf, flavor: &'static [&'static str], how: &'static str| {
        let is_lld = path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase().contains("lld"))
            .unwrap_or(false);
        Ok(WindowsLinker {
            path,
            flavor,
            env: env.clone(),
            is_lld,
            how,
        })
    };
    // 1. The explicit override. A `rust-lld` named here needs its
    // dialect selected (`-flavor link`), exactly as rung 3 drives it.
    if let Some(p) = std::env::var_os("WOLF_LINKER").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        let is_rust_lld = p
            .file_name()
            .map(|n| {
                n.to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("rust-lld")
            })
            .unwrap_or(false);
        let flavor: &'static [&'static str] = if is_rust_lld {
            &["-flavor", "link"]
        } else {
            &[]
        };
        return finish(p, flavor, "WOLF_LINKER");
    }
    // 2. lld-link: on PATH, else the Visual Studio-bundled LLVM.
    let on_path = std::process::Command::new("lld-link")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok();
    if on_path {
        return finish(PathBuf::from("lld-link"), &[], "lld-link on PATH");
    }
    if let Some(t) = find_msvc_tools::find_tool(TARGET, "lld-link.exe") {
        return finish(
            t.path().to_path_buf(),
            &[],
            "lld-link bundled with Visual Studio",
        );
    }
    // 3. rustup's rust-lld.
    if let Ok(o) = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        && o.status.success()
    {
        let sysroot = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
        let p = sysroot
            .join("lib")
            .join("rustlib")
            .join(TARGET)
            .join("bin")
            .join("rust-lld.exe");
        if p.is_file() {
            return finish(p, &["-flavor", "link"], "rust-lld from the Rust toolchain");
        }
    }
    // 4. MSVC link.exe.
    if let Some(t) = msvc {
        return finish(t.path().to_path_buf(), &[], "MSVC link.exe");
    }
    // 5. Named.
    Err(BuildStop::Environment(
        "windows-native: no linker found. In order, wolf looks for WOLF_LINKER, `lld-link` \
         (on PATH or bundled with Visual Studio), rustup's `rust-lld`, then MSVC `link.exe` \
         (Developer Command Prompt or a Visual Studio / Build Tools install). Install Visual \
         Studio Build Tools with the \"Desktop development with C++\" workload, or LLVM \
         (lld-link), or set WOLF_LINKER=<path to a link.exe-compatible linker>."
            .to_string(),
    ))
}

/// The executable file name for `stem` on this host (`hello.exe` on
/// windows, `hello` elsewhere) — every path the driver runs or hands a
/// learner goes through here, so a COFF linker is never asked for an
/// extensionless image.
fn exe_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

/// Locate the runtime staticlib ([`RT_LIB_NAME`]): `WOLF_RT_LIB` wins;
/// otherwise next to the running `wolf` binary (cargo puts both in
/// target/<profile>/; the dist archive is flat).
fn find_rt_lib() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WOLF_RT_LIB").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join(RT_LIB_NAME);
    p.is_file().then_some(p)
}

/// Locate the freestanding runtime archive (kw12,
/// [`wolf_backend::target::NONE_RT_LIB`]): `WOLF_RT_NONE_LIB` wins;
/// otherwise next to the running `wolf` binary (the dist archive is
/// flat); otherwise where `cargo xtask rt-none` builds it in a checkout,
/// `target/x86_64-unknown-none/release/` beside the `wolf` binary's
/// `target/<profile>/`.
fn find_none_rt_lib() -> Option<PathBuf> {
    let name = wolf_backend::target::NONE_RT_LIB;
    if let Some(p) = std::env::var_os("WOLF_RT_NONE_LIB").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let beside = dir.join(name);
    if beside.is_file() {
        return Some(beside);
    }
    let built = dir
        .parent()?
        .join(wolf_backend::target::FREESTANDING)
        .join("release")
        .join(name);
    built.is_file().then_some(built)
}

/// Parsed `wolf build`/`wolf run` command line.
struct BuildCli {
    file: String,
    out: Option<PathBuf>,
    std_root: Option<PathBuf>,
    opts: BuildOpts,
    /// Arguments after the file (`wolf run prog.lu -- args…` or just
    /// trailing words): the program's argv.
    prog_args: Vec<std::ffi::OsString>,
    /// s53 script-mode posture (`--locked`, `--update`, `--offline`,
    /// `--yes`). Ignored by `wolf build` of a non-script.
    script: script_cmd::Posture,
}

/// Parse the shared build/run flag surface (s31): `-o|--out`,
/// `--emit=wir|obj|bin|llvm-ir`, `--no-cache`, `--verbose`,
/// `--checked`, `--debug` (the default; accepted), `--release` (the
/// s41 LLVM tier), `--std-root`.
fn parse_build_cli(cmd: &str, args: &[String], run_mode: bool) -> BuildCli {
    let usage = || -> ! { crate::help::usage_exit(cmd) };
    let fail = |msg: &str| -> ! {
        eprintln!("wolf {cmd}: {msg}");
        std::process::exit(2);
    };
    let mut std_flag = None;
    let mut file: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut opts = BuildOpts {
        status: Some(status::Options::command(cmd)),
        no_cache: false,
        verbose: false,
        checked: false,
        release: false,
        debug_frame: false,
        cold_functions: std::collections::BTreeSet::new(),
        emit: Emit::Bin,
        cache_root: None,
        lints: LintLevels::new(),
        report_warnings: true,
        codegen_report: false,
        one_unit: false,
        strip: Strip::Keep,
        static_link: false,
        profile_gen: None,
        profile_use: None,
        error_limit: DEFAULT_ERROR_LIMIT,
        target: None,
        manifest_target: true,
        test_entry: None,
        assembler: None,
        linker: None,
    };
    let mut prog_args: Vec<std::ffi::OsString> = Vec::new();
    let mut script = script_cmd::Posture::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if run_mode && file.is_some() {
            // Everything after the file belongs to the program.
            prog_args.push(a.into());
            i += 1;
            continue;
        }
        if opts
            .status
            .as_mut()
            .expect("CLI status options")
            .flag(a)
            .unwrap_or_else(|e| fail(&e))
        {
            // Reporter options never enter cache keys or compiler semantics.
        } else if let Some(path) = a.strip_prefix("--std-root=") {
            std_flag = Some(PathBuf::from(path));
        } else if a == "--std-root" {
            i += 1;
            let Some(path) = args.get(i) else {
                fail("--std-root needs a directory")
            };
            std_flag = Some(PathBuf::from(path));
        } else if a == "-o" || a == "--out" {
            i += 1;
            match args.get(i) {
                Some(v) => out = Some(PathBuf::from(v)),
                None => fail("-o/--out needs a path"),
            }
        } else if let Some(v) = a.strip_prefix("--out=") {
            out = Some(PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("-o") {
            out = Some(PathBuf::from(v));
        } else if let Some(e) = a.strip_prefix("--emit=") {
            opts.emit = match e {
                "wir" => Emit::Wir,
                "obj" => Emit::Obj,
                "bin" => Emit::Bin,
                "llvm-ir" => Emit::LlvmIr,
                other => fail(&format!("unknown emit `{other}` (wir, obj, bin, llvm-ir)")),
            };
        } else if let Some(v) = a.strip_prefix("--error-limit=") {
            match v.parse::<usize>() {
                Ok(n) => opts.error_limit = n,
                Err(_) => fail("--error-limit needs a count (0 for no limit)"),
            }
        } else if a == "--cold-function" {
            i += 1;
            match args.get(i) {
                Some(v) if !v.is_empty() => {
                    opts.cold_functions.insert(v.clone());
                }
                _ => fail("--cold-function needs a qualified function name"),
            }
        } else if let Some(v) = a.strip_prefix("--cold-function=") {
            if v.is_empty() {
                fail("--cold-function needs a qualified function name");
            }
            opts.cold_functions.insert(v.to_string());
        } else if a == "--linker" {
            i += 1;
            match args.get(i) {
                Some(v) if !v.is_empty() => opts.linker = Some(PathBuf::from(v)),
                _ => fail("--linker needs a path"),
            }
        } else if let Some(v) = a.strip_prefix("--linker=") {
            if v.is_empty() {
                fail("--linker needs a path");
            }
            opts.linker = Some(PathBuf::from(v));
        } else if a == "--assembler" {
            i += 1;
            match args.get(i) {
                Some(v) if !v.is_empty() => opts.assembler = Some(PathBuf::from(v)),
                _ => fail("--assembler needs a path"),
            }
        } else if let Some(v) = a.strip_prefix("--assembler=") {
            if v.is_empty() {
                fail("--assembler needs a path");
            }
            opts.assembler = Some(PathBuf::from(v));
        } else if a == "--target" {
            // kw04 (`[abi.target]`, K1): the build's target triple.
            i += 1;
            match args.get(i) {
                Some(v) => opts.target = Some(v.clone()),
                None => fail("--target needs a target triple (x86_64-unknown-none)"),
            }
        } else if let Some(v) = a.strip_prefix("--target=") {
            opts.target = Some(v.to_string());
        } else if a == "--deny-warnings" {
            opts.lints.deny_warnings();
        } else if let Some((flag, level)) = match a.as_str() {
            "--allow" => Some(("--allow", Level::Allow)),
            "--warn" => Some(("--warn", Level::Warn)),
            "--deny" => Some(("--deny", Level::Deny)),
            _ => None,
        } {
            i += 1;
            match args.get(i) {
                Some(v) => opts.lints.set(parse_lint_selector(cmd, flag, v), level),
                None => fail(&format!(
                    "{flag} needs a lint selector (W####, W##xx, warnings)"
                )),
            }
        } else if let Some((flag, level, v)) = a
            .strip_prefix("--allow=")
            .map(|v| ("--allow", Level::Allow, v))
            .or_else(|| {
                a.strip_prefix("--warn=")
                    .map(|v| ("--warn", Level::Warn, v))
            })
            .or_else(|| {
                a.strip_prefix("--deny=")
                    .map(|v| ("--deny", Level::Deny, v))
            })
        {
            opts.lints.set(parse_lint_selector(cmd, flag, v), level);
        } else if a == "--no-cache" {
            opts.no_cache = true;
        } else if a == "--verbose" {
            opts.verbose = true;
        } else if a == "--checked" {
            opts.checked = true;
        } else if a == "-g" {
            opts.debug_frame = true;
        } else if a == "--debug" {
            // The default tier: DWARF on, Cranelift. Accepted for
            // symmetry.
        } else if a == "--release" {
            // The s41 LLVM tier. Checked semantics are IDENTICAL (X3
            // is profile-independent) — only the speed changes.
            opts.release = true;
        } else if a == "--codegen-report" {
            // s43: dump the summary index + cluster/import decisions.
            opts.codegen_report = true;
        } else if a == "--one-unit" {
            // #1238: the whole program as one codegen unit (release).
            opts.one_unit = true;
        } else if a == "--strip" || a.starts_with("--strip=") {
            opts.strip = match a.strip_prefix("--strip=") {
                Some("debug") => Strip::Debug,
                Some("all") => Strip::All,
                _ => fail("--strip takes a level: --strip=debug or --strip=all"),
            };
        } else if a == "--static" {
            opts.static_link = true;
        } else if a == "--profile-gen" {
            // s45: instrument, dumping `default.wprof` in the CWD.
            opts.profile_gen = Some(PathBuf::new());
        } else if let Some(v) = a.strip_prefix("--profile-gen=") {
            if v.is_empty() {
                fail("--profile-gen=<dir> needs a directory (or pass bare --profile-gen)");
            }
            opts.profile_gen = Some(PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("--profile=") {
            if v.is_empty() {
                fail("--profile=<file.wprof> needs a path");
            }
            opts.profile_use = Some(PathBuf::from(v));
        } else if a == "--profile" {
            i += 1;
            match args.get(i) {
                Some(v) => opts.profile_use = Some(PathBuf::from(v)),
                None => fail("--profile needs a path to a .wprof"),
            }
        } else if a == "--locked" {
            script.locked = true;
        } else if a == "--update" {
            script.update = true;
        } else if a == "--offline" {
            script.offline = true;
        } else if a == "--yes" || a == "-y" {
            script.yes = true;
        } else if a.starts_with('-') {
            fail(&format!("unknown flag `{a}`"));
        } else {
            file = Some(a.clone());
        }
        i += 1;
    }
    let Some(file) = file else { usage() };
    if opts.debug_frame && opts.release {
        fail("-g source debug information is not implemented for the release tier");
    }
    if opts.emit == Emit::LlvmIr && !opts.release {
        fail("--emit=llvm-ir is the release tier's IR; pass --release");
    }
    if opts.one_unit && !opts.release {
        fail("--one-unit sets the release tier's codegen units; pass --release");
    }
    // Both PGO flags are release-tier surface: the consumers are the
    // s42 inliner, the s43 clusterer and the LLVM tier's block
    // placement, none of which the debug tier runs. Saying so is
    // better than silently instrumenting a build that will never use
    // the result.
    if opts.profile_gen.is_some() && !opts.release {
        fail("--profile-gen is a release-tier build; pass --release");
    }
    if opts.profile_use.is_some() && !opts.release {
        fail("--profile= is consumed by the release tier; pass --release");
    }
    if opts.profile_gen.is_some() && opts.profile_use.is_some() {
        fail("--profile-gen and --profile are the two halves of PGO, not one build");
    }
    if !Path::new(&file).is_file() {
        fail(&format!("no such file: {file}"));
    }
    // The cache lives at the package root (`.lu-cache/` next to the
    // entry file). A bare file name's parent is the EMPTY path and
    // means `.` — the same reading `wolf_sema::anchor_entry` gives it
    // for the loader, so `wolf build hello.lu` and `wolf build
    // ./hello.lu` share a cache as well as a package (#206).
    opts.cache_root = wolf_sema::anchor_entry(Path::new(&file))
        .parent()
        .map(Path::to_path_buf);
    let std_root = effective_std_root(std_flag).unwrap_or_else(|e| fail(&e));
    BuildCli {
        file,
        out,
        std_root,
        opts,
        prog_args,
        script,
    }
}

/// `[conf.exit]` (s169, wolf-lang#32 closed into #150): the front
/// door's process status names the OUTCOME CLASS of the command.
///
/// - a **rejection** — the program is illegal — is `EXIT_REJECTED`,
/// - a **refusal** — the compiler cannot lower it yet — is
///   `EXIT_REFUSED`,
/// - a **tool error** — no file, bad flag, no linker — is
///   `EXIT_TOOL_ERROR`.
///
/// Until s169 wolf spelled all of the first two `1`, and `1` is what a
/// program that RAN and returned an error out of `main` exits with.
/// The cost was measured, not hypothetical: wolf-book's sample runner
/// carried `run(exit=1)` fences green across four pin bumps for two
/// programs the compiler never built (bs46, `book/ch15/s5` and
/// `ch15/ex15-2`), and had to add a check that greps this very
/// function's closing prose to tell a compile failure from a run.
///
/// The reference interpreter already answered 2 and 4; these are the
/// same numbers, which is the point of a clause rather than a habit.
const EXIT_REJECTED: i32 = 2;
/// `[conf.exit.refused]` — the conservatism ledger's status. "Your
/// program is illegal" and "I cannot compile this yet" are different
/// facts with different owners and wolf spelled both `1`.
const EXIT_REFUSED: i32 = 4;
/// `[conf.exit.class]` — the tool could not do the job at all. Shares
/// its number with a rejection deliberately, exactly as the reference
/// interpreter's does: both mean "the program did not get to run", and
/// stderr says which.
const EXIT_TOOL_ERROR: i32 = 2;

fn render_coded_refusal(reason: &str, span: Option<wolf_span::Span>, sources: &Sources) -> bool {
    let Some(diag) = span.and_then(|span| wolf_sema::ledger_diagnostic(reason, span)) else {
        return false;
    };
    eprint!(
        "{}",
        report_capped(sources, &[diag], 0, RenderOptions::default())
    );
    true
}

fn report_build_stop(cmd: &str, stop: BuildStop, sources: &Sources) -> ! {
    match stop {
        BuildStop::Errors(first) => {
            // Every code carries an explanation, and nothing in the
            // report said so: a reader who does not already know the
            // catalog exists never finds it. The code named is the one
            // at the TOP of the report the reader just saw — a fixed
            // `E0201` sent them to a different error's entry, which is
            // worse than silence for exactly the reader this line
            // exists to help (#249).
            let explain = match first {
                Some(code) => {
                    format!("`wolf --explain {code}` explains this code, or any other, by name")
                }
                None => "`wolf --explain E####` explains any code by name".to_string(),
            };
            eprintln!("wolf {cmd}: the package does not compile; fix the errors above ({explain})");
            std::process::exit(EXIT_REJECTED);
        }
        BuildStop::Refused {
            phase,
            reason,
            span,
        } => {
            if render_coded_refusal(&reason, span, sources) {
                std::process::exit(EXIT_REFUSED);
            }
            eprintln!(
                "wolf {cmd}: cannot compile this yet — {reason} (pipeline is honest \
                 through `{phase}`; the conservatism ledger, not a bug in your program)"
            );
            if let Some(span) = span {
                eprint!(
                    "{}",
                    wolf_diag::render_source_span(span, sources, &RenderOptions::default())
                );
            }
            // s266 (#932, R-s266-1 A): a refusal whose construct names
            // a likelier mistake than a gap says so under the source.
            if let Some(note) = wolf_sema::ledger_note(&reason) {
                eprintln!("  = note: {note}");
            }
            std::process::exit(EXIT_REFUSED);
        }
        BuildStop::Environment(msg) => {
            eprintln!("wolf {cmd}: {msg}");
            std::process::exit(EXIT_TOOL_ERROR);
        }
    }
}

/// `wolf build <file.lu> [-o OUT] [--emit=…] [--no-cache] [--verbose]
/// [--checked] [--std-root <dir>]` — an entry file becomes a native
/// executable through the `.lu-cache` rebuild skeleton (s31). Refusals
/// name the construct and the deepest completed phase (the
/// conservatism ledger extends to codegen; nothing is silently
/// interpreted instead).
fn build(args: &[String]) {
    let cli = parse_build_cli("build", args, false);
    // On macOS the system linker is the DESIGN (Apple ld's automatic
    // ad-hoc signature — see `lld_fuse_flag`), so there is nothing to
    // note; windows chooses its linker by `windows_linker`'s own order
    // (`--verbose` names the choice); elsewhere a missing lld is worth
    // a heads-up.
    // Where lld IS found it is used, and the build says which one, once
    // (wolf-lang#1082): the binary's bytes depend on it.
    let default = if !cfg!(any(target_os = "macos", windows))
        && link::selection(cli.opts.linker.as_deref(), std::env::var_os("WOLF_LD")).is_none()
        && cli.opts.emit == Emit::Bin
    {
        Some(link::default_linker())
    } else {
        None
    };
    // W1: a ligature installed beside wolf is the default linker; the build
    // names it and its version once, as it names a picked lld, and names a
    // `ligature` it passes over and why.
    match &default {
        Some(link::DefaultLinker::Ligature(ligature)) => {
            let version = link::version_line(ligature);
            eprintln!(
                "wolf build: note: linking with {} ({}), installed beside wolf; --linker or \
                 WOLF_LD selects another linker",
                ligature.display(),
                if version.is_empty() {
                    "no version line"
                } else {
                    version.as_str()
                }
            );
        }
        Some(link::DefaultLinker::PassedOver(ligature, why)) => eprintln!(
            "wolf build: note: {} is beside wolf but not used: {why}",
            ligature.display()
        ),
        _ => {}
    }
    if matches!(
        default,
        Some(link::DefaultLinker::Platform | link::DefaultLinker::PassedOver(..))
    ) {
        match path_lld() {
            None => eprintln!(
                "wolf build: note: ld.lld not found on PATH — linking with the system \
                 linker (lld ships with the toolchain; packaging is c13)"
            ),
            Some(lld) => eprintln!(
                "wolf build: note: linking through {} found on PATH ({}); --linker or \
                 WOLF_LD selects another linker",
                lld.path.display(),
                if lld.version.is_empty() {
                    "no version line"
                } else {
                    lld.version.as_str()
                }
            ),
        }
    }
    let path = Path::new(&cli.file);
    let out = cli.out.clone().unwrap_or_else(|| {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "a.out".to_string());
        match cli.opts.emit {
            Emit::Bin => PathBuf::from(exe_name(&stem)),
            Emit::Obj => PathBuf::from(format!("{stem}.o")),
            Emit::Wir => PathBuf::from(format!("{stem}.wir")),
            Emit::LlvmIr => PathBuf::from(format!("{stem}.ll")),
        }
    });
    let mut sources = Sources::new();
    match compile_native(
        path,
        cli.std_root.as_deref(),
        &out,
        &mut sources,
        &cli.opts,
        None,
    ) {
        Ok(()) => {}
        Err(stop) => report_build_stop("build", stop, &sources),
    }
}

/// `wolf run <file.lu> [prog args…]` — build into the package cache
/// and exec, exit code propagated (the cargo-run sugar promised at
/// s12). All build flags apply; the binary lands in `.lu-cache/bin/`.
fn run(args: &[String], raw: &[std::ffi::OsString]) {
    let mut cli = parse_build_cli("run", args, true);
    // Parsing compiler flags uses text, but the program's suffix must
    // never round-trip through String: Unix argv is arbitrary bytes.
    let start = raw.len() - cli.prog_args.len();
    if raw[..start].iter().any(|a| a.to_str().is_none()) {
        eprintln!("wolf run: compiler arguments must be UTF-8");
        std::process::exit(2);
    }
    cli.prog_args = raw[start..].to_vec();
    if cli.opts.emit != Emit::Bin {
        eprintln!("wolf run: --emit makes no sense here; use `wolf build`");
        std::process::exit(2);
    }
    // kw04 (`[abi.target.none]`): a freestanding object has no host
    // process to run in. (A manifest-selected target is refused by the
    // build itself: `bin` is not emitted for it.)
    if let Some(t) = &cli.opts.target {
        match wolf_backend::target::Target::parse(t, &wolf_sema::attrs::host_target()) {
            Ok(target) if target.is_freestanding() => {
                eprintln!(
                    "wolf run: target {t} cannot run on this host — a freestanding program \
                     is an object for a boot stub to link (`wolf build --target {t} \
                     --emit=obj`)"
                );
                std::process::exit(2);
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("wolf run: {e}");
                std::process::exit(2);
            }
        }
    }
    // s53 script mode: a file that announces itself with `#!` or with a
    // `pkg { … }` frontmatter block is a first-class package whose state
    // lives in the cache, never next to the script.
    let text = std::fs::read_to_string(&cli.file).unwrap_or_default();
    if script_cmd::is_script(&text) {
        run_script(&mut cli, &text);
    }
    let path = Path::new(&cli.file);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "a.out".to_string());
    let out = match &cli.out {
        Some(o) => o.clone(),
        None => match (&cli.opts.cache_root, cli.opts.no_cache) {
            (Some(root), false) => {
                let bin = root.join(".lu-cache").join("bin");
                if let Err(e) = std::fs::create_dir_all(&bin) {
                    eprintln!("wolf run: create {}: {e}", bin.display());
                    std::process::exit(2);
                }
                bin.join(exe_name(&stem))
            }
            _ => std::env::temp_dir()
                .join(exe_name(&format!("wolf-run-{}-{stem}", std::process::id()))),
        },
    };
    let mut sources = Sources::new();
    match compile_native(
        path,
        cli.std_root.as_deref(),
        &out,
        &mut sources,
        &cli.opts,
        None,
    ) {
        Ok(()) => {}
        Err(stop) => report_build_stop("run", stop, &sources),
    }
    let status = std::process::Command::new(&out)
        .args(&cli.prog_args)
        .status();
    match status {
        Ok(s) => match s.code() {
            Some(code) => std::process::exit(code),
            None => {
                eprintln!("wolf run: program terminated by a signal");
                std::process::exit(2);
            }
        },
        Err(e) => {
            eprintln!("wolf run: cannot run {}: {e}", out.display());
            std::process::exit(2);
        }
    }
}

/// The script-mode half of `wolf run` (s53). Never returns: a script
/// either execs its program or exits with a reason.
///
/// The warm path is the point. Second run: read the file, hash it with
/// its pinned resolution, stat one binary, exec. No resolver, no
/// network, no compiler phase — the "instant on the second run" claim,
/// as code rather than as an aspiration.
fn run_script(cli: &mut BuildCli, text: &str) -> ! {
    let path = PathBuf::from(&cli.file);
    let mut sm = wolf_span::SourceMap::new();
    let mut sources = Sources::new();
    let mut text = text.to_string();
    let mut script = script_cmd::prepare(&path, &text, cli.script, &mut sm, &mut sources);
    // The prompt (s53 §3): in SCRIPT mode a missing dependency is a
    // question — project mode keeps the s51 error-with-fix-it, and
    // nothing here changes that. Answered once, then re-resolved: the
    // accepted entry is real frontmatter, so the second pass runs the
    // ordinary path with nothing special about it.
    let missing = script_cmd::missing_imports(&path, &text, script.project.as_ref());
    if !missing.is_empty() {
        let mut edited = false;
        for alias in &missing {
            let Some(source) = script_cmd::prompt_add(&path, alias, cli.script) else {
                std::process::exit(1);
            };
            let Some(manifest) = script_cmd::manifest_of(&path, &text) else {
                eprintln!(
                    "wolf run: `{alias}` needs a frontmatter block to be added to; \
                     write `//! pkg {{ deps: {{ … }} }}` at the head of the script"
                );
                std::process::exit(1);
            };
            match script_cmd::insert_dep(&text, &manifest, alias, &source) {
                Some(next) => {
                    text = next;
                    edited = true;
                }
                None => {
                    eprintln!("wolf run: cannot place `{alias}` in the frontmatter");
                    std::process::exit(1);
                }
            }
        }
        if edited {
            if let Err(e) = std::fs::write(&path, &text) {
                eprintln!("wolf run: write {}: {e}", path.display());
                std::process::exit(2);
            }
            let mut sm = wolf_span::SourceMap::new();
            sources = Sources::new();
            script = script_cmd::prepare(&path, &text, cli.script, &mut sm, &mut sources);
        }
    }
    let profile_hash = cli
        .opts
        .profile_use
        .as_ref()
        .and_then(|path| std::fs::read(path).ok())
        .map(|bytes| blake3::hash(&bytes).to_hex().to_string());
    let policy = format!(
        "{:?}",
        (
            BUILD_COMMIT,
            (
                cli.opts.release,
                cli.opts.one_unit,
                cli.opts.strip,
                cli.opts.checked,
                cli.opts.debug_frame,
            ),
            (&cli.opts.target, &cli.std_root, &cli.opts.lints),
            (
                &cli.opts.assembler,
                &cli.opts.linker,
                std::env::var_os("CC"),
                std::env::var_os("WOLF_AS"),
                std::env::var_os("WOLF_LD"),
                std::env::var_os("WOLF_CLANG"),
                std::env::var_os("WOLF_RT_LIB"),
                link::default_linker(),
            ),
            (&cli.opts.profile_gen, &cli.opts.profile_use, profile_hash),
            code_layout::cache_tag(&cli.opts.cold_functions),
        )
    );
    script.codegen_policy(&policy);
    let out = cli.out.clone().unwrap_or_else(|| script.binary());
    let exec = |out: &Path| -> ! {
        let status = std::process::Command::new(out)
            .args(&cli.prog_args)
            .status();
        match status {
            Ok(s) => match s.code() {
                Some(code) => std::process::exit(code),
                None => {
                    eprintln!("wolf run: program terminated by a signal");
                    std::process::exit(2);
                }
            },
            Err(e) => {
                eprintln!("wolf run: cannot run {}: {e}", out.display());
                std::process::exit(2);
            }
        }
    };
    // Warm: the artifact under this build key already exists, and a
    // build key covers every input that could change the artifact.
    if cli.opts.verbose {
        eprintln!(
            "wolf run: script {} — pin {}, build {}",
            &script.id[..12],
            script.state.display(),
            &script.build_key[..12]
        );
    }
    if !cli.opts.no_cache && cli.out.is_none() && script.warm() {
        if cli.opts.verbose {
            eprintln!("wolf run: warm — no resolver, no compiler, no network");
        }
        exec(&out);
    }
    if let Err(e) = std::fs::create_dir_all(&script.build_dir) {
        eprintln!("wolf run: create {}: {e}", script.build_dir.display());
        std::process::exit(2);
    }
    // Artifacts live in the cache, so the script's own directory is
    // never written to (s53: "no cache writes beyond builds/").
    cli.opts.cache_root = Some(script.build_dir.clone());
    let mut sources = Sources::new();
    match compile_native(
        &path,
        cli.std_root.as_deref(),
        &out,
        &mut sources,
        &cli.opts,
        script.project.as_ref(),
    ) {
        Ok(()) => {}
        Err(stop) => report_build_stop("run", stop, &sources),
    }
    exec(&out);
}

/// `wolf fix <file.lu> [--apply] [--std-root <dir>]` — promote
/// machine-applicable suggestions to applied edits (s67; the s10
/// suggestion machinery, D34's promised subcommand).
///
/// Dry-run by default: lists every fix it would make and exits 1 so
/// scripts can gate on "fixes pending"; `--apply` writes the files.
/// Only `MachineApplicable` suggestions are ever applied (the
/// applicability contract), the first such suggestion per diagnostic;
/// suggestions whose edits overlap an already-accepted fix are skipped
/// with a note. Applying a fix removes the diagnostic that carried it,
/// so the command is idempotent: a second run finds nothing to do.
fn fix(args: &[String]) {
    let (args, std_root) = match take_std_root(args).and_then(|(a, f)| {
        let root = effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wolf fix: {e}");
            std::process::exit(2);
        }
    };
    let mut apply = false;
    let mut file: Option<String> = None;
    for a in &args {
        match a.as_str() {
            "--apply" => apply = true,
            _ if a.starts_with('-') => {
                eprintln!("wolf fix: unknown flag `{a}`");
                std::process::exit(2);
            }
            _ => file = Some(a.clone()),
        }
    }
    let Some(file) = file else {
        crate::help::usage_exit("fix");
    };
    let path = Path::new(&file);
    if !path.is_file() {
        eprintln!("wolf fix: no such file: {file}");
        std::process::exit(2);
    }
    let mut sm = wolf_span::SourceMap::new();
    let mut sources = Sources::new();
    let res = match resolve_from_entry(path, &mut sm, &mut sources, std_root.as_deref(), None) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wolf fix: {e}");
            std::process::exit(2);
        }
    };
    // The ladder, tolerant of errors (fixes often live ON errors):
    // each phase's diagnostics are collected as deep as the pipeline
    // honestly gets; allowed warnings never offer their fixes.
    let levels = match effective_lints(path, &LintLevels::new()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("wolf fix: {e}");
            std::process::exit(2);
        }
    };
    let has_errors =
        |ds: &[Diagnostic]| ds.iter().any(|d| d.severity == wolf_diag::Severity::Error);
    let collect = |res: &wolf_sema::Resolution| {
        let scan = wolf_sema::scan_allows(&res.package);
        let mut diags = res.diagnostics.clone();
        let mut refused = Vec::new();
        diags.extend(scan.diagnostics.iter().cloned());
        if !has_errors(&diags) {
            let tc = wolf_sema::typecheck_package(res);
            refused.extend(tc.not_yet.iter().cloned());
            diags.extend(tc.diagnostics.iter().cloned());
            if refused.is_empty() && !has_errors(&diags) {
                let mem = wolf_mem::check_package(&res.package, &tc);
                refused.extend(mem.not_yet.iter().cloned());
                diags.extend(mem.diagnostics.iter().cloned());
                if refused.is_empty() && !has_errors(&diags) {
                    refused.extend(wolf_wir::lower_package(&res.package, &tc).not_yet);
                }
            }
        }
        let mut diags = wolf_diag::lint::apply(&levels, &scan.allows, diags);
        // #325: a mode error retires the opposite drop-the-mut edit.
        wolf_diag::suppress_mode_shadowed(&mut diags);
        wolf_diag::sort_diagnostics(&mut diags);
        (diags, refused)
    };
    let report_remaining =
        |diags: &[Diagnostic], refused: &[wolf_sema::check::NotYet], sources: &Sources| {
            let errors: Vec<_> = diags
                .iter()
                .filter(|d| d.severity == wolf_diag::Severity::Error)
                .cloned()
                .collect();
            if !errors.is_empty() {
                eprint!(
                    "{}",
                    report_capped(sources, &errors, 0, RenderOptions::default())
                );
            }
            for nyc in refused {
                eprintln!("wolf fix: cannot compile this yet — {}", nyc.construct);
                eprint!(
                    "{}",
                    wolf_diag::render_source_span(nyc.span, sources, &RenderOptions::default())
                );
            }
            !errors.is_empty() || !refused.is_empty()
        };
    let (diags, refused) = collect(&res);

    // FileId index → (display path, source bytes).
    let mut by_file: std::collections::HashMap<u32, (String, Vec<u8>)> =
        std::collections::HashMap::new();
    for unit in &res.package.files {
        by_file.insert(
            unit.raw.file.index() as u32,
            (unit.raw.display.clone(), unit.raw.src.clone()),
        );
    }
    // Accept suggestions greedily in diagnostic order; per-file
    // interval sets refuse overlaps so fixes never fight.
    let mut accepted: std::collections::HashMap<u32, Vec<(u32, u32)>> =
        std::collections::HashMap::new();
    let mut edits_by_file: std::collections::HashMap<u32, Vec<(wolf_span::Span, String)>> =
        std::collections::HashMap::new();
    let mut planned: Vec<String> = Vec::new();
    let mut skipped = 0usize;
    let mut unapplied = 0usize;
    for d in &diags {
        let span = d.span();
        let loc = match (
            sources.file_name(span.file),
            sources.line_col(span.file, span.lo),
        ) {
            (Some(file), Some((line, col))) => format!("{file}:{line}:{col}"),
            _ => "?".to_string(),
        };
        let selected = d
            .suggestions
            .iter()
            .position(|s| s.applicability == wolf_diag::Applicability::MachineApplicable);
        for (i, sug) in d.suggestions.iter().enumerate() {
            if Some(i) == selected {
                continue;
            }
            let reason = match sug.applicability {
                wolf_diag::Applicability::Maybe => "maybe: needs human review",
                wolf_diag::Applicability::HasPlaceholders => {
                    "has-placeholders: fill in the replacement"
                }
                wolf_diag::Applicability::MachineApplicable => {
                    "machine-applicable: alternative to the selected fix"
                }
            };
            eprintln!("unapplied {loc}: {}: {} ({reason})", d.code, sug.message);
            unapplied += 1;
        }
        let Some(sug) = selected.map(|i| &d.suggestions[i]) else {
            continue;
        };
        let conflicts = sug.edits.iter().any(|(sp, _)| {
            accepted
                .get(&(sp.file.index() as u32))
                .is_some_and(|ivs| ivs.iter().any(|&(lo, hi)| sp.lo < hi && lo < sp.hi))
        });
        if conflicts {
            eprintln!(
                "unapplied {loc}: {}: {} (machine-applicable: overlaps an earlier fix; rerun after applying)",
                d.code, sug.message
            );
            skipped += 1;
            unapplied += 1;
            continue;
        }
        for (sp, rep) in &sug.edits {
            let fi = sp.file.index() as u32;
            accepted.entry(fi).or_default().push((sp.lo, sp.hi));
            edits_by_file
                .entry(fi)
                .or_default()
                .push((*sp, rep.clone()));
        }
        planned.push(format!("{loc}: {}: {}", d.code, sug.message));
    }
    if planned.is_empty() {
        let invalid = report_remaining(&diags, &refused, &sources);
        if invalid {
            eprintln!("wolf fix: the file still does not compile");
        } else if unapplied == 0 {
            eprintln!("wolf fix: nothing to fix");
        }
        std::process::exit(i32::from(invalid));
    }
    for p in &planned {
        println!("{}{p}", if apply { "fixed " } else { "would fix " });
    }
    if !apply {
        eprintln!(
            "wolf fix: {} fix(es) pending — rerun with --apply to write them",
            planned.len()
        );
        std::process::exit(1);
    }
    let mut files_written = 0usize;
    for (fi, edits) in &edits_by_file {
        let Some((display, src)) = by_file.get(fi) else {
            continue;
        };
        let Some(out) = wolf_diag::suggest::apply_edits(src, edits) else {
            // Individually accepted edits cannot overlap; a refusal
            // here is a registry bug worth a loud exit.
            eprintln!("wolf fix: ICE: accepted edits failed to apply in {display}");
            std::process::exit(2);
        };
        if let Err(e) = std::fs::write(display, out) {
            eprintln!("wolf fix: write {display}: {e}");
            std::process::exit(2);
        }
        files_written += 1;
    }
    eprintln!(
        "wolf fix: applied {} fix(es) across {} file(s){}",
        planned.len(),
        files_written,
        if skipped > 0 {
            format!("; {skipped} overlapping fix(es) skipped — run `wolf fix` again")
        } else {
            String::new()
        }
    );
    // Applying an edit is not the same as repairing the program (#616).
    // Resolve fresh bytes and run the same ladder, including the lowerer.
    let mut fresh_sm = wolf_span::SourceMap::new();
    let mut fresh_sources = Sources::new();
    let fresh = match resolve_from_entry(
        path,
        &mut fresh_sm,
        &mut fresh_sources,
        std_root.as_deref(),
        None,
    ) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("wolf fix: recheck: {e}");
            std::process::exit(2);
        }
    };
    let (remaining, refused) = collect(&fresh);
    if report_remaining(&remaining, &refused, &fresh_sources) {
        eprintln!("wolf fix: the file still does not compile");
        std::process::exit(1);
    }
}

/// The s28 native rung for `conform-run --native`: compile the
/// mem-clean file to a real executable, run it, and report the run
/// verdict — `exit(N)`, or `trap(kind)` recovered from the
/// `wolf-trap:` stderr contract ([`wolf_rt::native`]). Refusals keep
/// the honest phase: `mem` when lowering refused, `wir` when the
/// backend did. `release` routes codegen through the s41 LLVM tier —
/// the differential lane that holds the two tiers to ONE behavior.
fn native_run(
    file: &Path,
    std_root: Option<&Path>,
    release: bool,
    all: Vec<Diagnostic>,
    run_stdout: &mut Option<String>,
    seed: Option<u64>,
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
) -> (&'static str, String, Vec<Diagnostic>) {
    let dir = std::env::temp_dir().join(format!(
        "wolf-native-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("wolf conform-run: cannot create {}: {e}", dir.display());
        std::process::exit(2);
    }
    let exe = dir.join(exe_name("a.out"));
    let mut scratch_sources = Sources::new();
    // Fully ephemeral: the native rung must not grow `.lu-cache`
    // droppings in corpus directories.
    let opts = BuildOpts {
        release,
        ..BuildOpts::ephemeral()
    };
    let result = compile_native(file, std_root, &exe, &mut scratch_sources, &opts, None);
    let outcome = match result {
        Ok(()) => {
            let mut cmd = std::process::Command::new(&exe);
            if let Some(s) = seed {
                // The one seed the runtime consumes (hooks.rs's
                // `root_seed`): steal victims, select tie-breaks.
                cmd.env("WOLF_SCHED_SEED", s.to_string());
            }
            let run = cmd.output();
            match run {
                Err(e) => {
                    eprintln!("wolf conform-run: cannot run {}: {e}", exe.display());
                    std::process::exit(2);
                }
                Ok(o) => {
                    *run_stdout = Some(String::from_utf8_lossy(&o.stdout).into_owned());
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    let trap_kind = stderr.lines().find_map(|l| {
                        l.trim()
                            .strip_prefix("wolf-trap:")
                            .map(|k| k.trim().to_string())
                    });
                    match (o.status.code(), trap_kind) {
                        (Some(code), Some(kind)) if code == wolf_rt::native::TRAP_EXIT_CODE => {
                            ("run", format!("trap({kind})"), all)
                        }
                        (Some(code), _) => ("run", format!("exit({code})"), all),
                        (None, _) => {
                            // Killed by a signal: not a defined wolf
                            // outcome — a compiler/runtime bug, never a
                            // verdict.
                            eprintln!(
                                "wolf conform-run: ICE: native binary died without an exit code"
                            );
                            std::process::exit(2);
                        }
                    }
                }
            }
        }
        Err(BuildStop::Errors(_)) => {
            // The static ladder already ran clean before this rung; an
            // error here is a pipeline inconsistency.
            eprintln!("wolf conform-run: ICE: native rung found errors after a clean ladder");
            std::process::exit(2);
        }
        Err(BuildStop::Refused {
            phase,
            reason,
            span,
        }) => {
            if !render_coded_refusal(&reason, span, &scratch_sources) {
                eprintln!("wolf conform-run --native: unsupported — {reason}");
                if let Some(span) = span {
                    eprint!(
                        "{}",
                        wolf_diag::render_source_span(
                            span,
                            &scratch_sources,
                            &RenderOptions::default()
                        )
                    );
                }
            }
            record_refusal(x_ext, &reason, span, &scratch_sources);
            (phase, "unsupported".to_string(), all)
        }
        Err(BuildStop::Environment(msg)) => {
            eprintln!("wolf conform-run: {msg}");
            std::process::exit(2);
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

/// Say WHY a rung declined, on stderr — the rich channel the record
/// deliberately keeps empty.
///
/// The `unsupported` verdict is the conservatism ledger: the file's
/// verdict must not rest on a half-checked run, so the record carries
/// no partial diagnostics. That is a rule about the RECORD; it was
/// never a reason for the compiler to say nothing at all. Three
/// findings asked for this half in a row (wolf-std F-0060, F-0069 and
/// F-0077 / wolf-lang#101, #47) because an unattributable
/// `unsupported` costs a reader a bisect to learn which subset they
/// left. The `--checked` and `--native` rungs already speak here; the
/// static rungs now speak in the same words, and `xtask lane-coverage`
/// reads them off stderr for the residue report.
///
/// s134 (#219): the RECORD names the construct too, as extension keys
/// (`[proto.record.ext]`): `x-unsupported-construct` and
/// `x-unsupported-span`. The `diagnostics` array stays empty — an
/// `unsupported` verdict carries no partial diagnostics, and a refusal
/// has no E-code because it is not a fault in the program — but a rig
/// reading records over a pipe was left with `{"verdict":
/// "unsupported","diagnostics":[]}` and a bisect (lobo ws13 on a proc
/// spawn). The counterparty never emits these keys, so they take no
/// part in comparison.
fn report_refusal(
    sources: &Sources,
    nyc: Option<&wolf_sema::check::NotYet>,
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
) {
    if let Some(nyc) = nyc {
        if !render_coded_refusal(nyc.construct, Some(nyc.span), sources) {
            eprintln!("wolf conform-run: unsupported — {}", nyc.construct);
            eprint!(
                "{}",
                wolf_diag::render_source_span(nyc.span, sources, &RenderOptions::default())
            );
        }
        record_refusal(x_ext, nyc.construct, Some(nyc.span), sources);
    }
}

/// The record half of a refusal (s134, #219): the construct by name
/// and, when the refusal has one, its span.
fn record_refusal(
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
    construct: &str,
    span: Option<wolf_span::Span>,
    sources: &Sources,
) {
    x_ext.push(("x-unsupported-construct", serde_json::json!(construct)));
    // s266 (#932): the refusal's note, where its construct has one.
    if let Some(note) = wolf_sema::ledger_note(construct) {
        x_ext.push(("x-unsupported-note", serde_json::json!(note)));
    }
    if let Some(span) = span {
        if let Some(diag) = wolf_sema::ledger_diagnostic(construct, span) {
            x_ext.push(("x-unsupported-code", serde_json::json!(diag.code.as_str())));
        }
        x_ext.push(("x-unsupported-span", serde_json::json!([span.lo, span.hi])));
        if let Some(file) = sources.file_name(span.file) {
            x_ext.push(("x-unsupported-file", serde_json::json!(file)));
        }
        if let Some((line, col)) = sources.line_col(span.file, span.lo) {
            x_ext.push(("x-unsupported-line", serde_json::json!(line)));
            x_ext.push(("x-unsupported-col", serde_json::json!(col)));
        }
    }
}

const PHASES: [&str; 8] = [
    "none",
    "lex",
    "parse",
    "resolve",
    "typecheck",
    "mem",
    "wir",
    "run",
];

/// Execute a mem-clean package under the s23 miri-lite UB machine and
/// shape the run-rung observation: verdicts per `[proto.record.verdict]`
/// (`exit`/`trap`/`ub(mem.ub)`), UB details as `x-ub-*` extension keys
/// (row, clause, spans — the is04-compatible surface), and the E1401
/// diagnostic naming the row, the responsible operation, and the
/// licensed optimization (the D2 pairing, executable). An honest
/// refusal keeps the ladder at `mem`/`unsupported` — the conservatism
/// ledger, never a guess.
#[allow(clippy::too_many_arguments)]
fn checked_run(
    pkg: &wolf_sema::Package,
    tc: &wolf_sema::Typecheck,
    mem: &wolf_mem::MemCheck,
    sources: &Sources,
    mut all: Vec<Diagnostic>,
    run_stdout: &mut Option<String>,
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
    seed: Option<u64>,
    argv: &[Vec<u8>],
    limits: wolf_mem::ubcheck::BudgetLimits,
) -> (&'static str, String, Vec<Diagnostic>) {
    use wolf_mem::ubcheck::{self, RunOpts, Verdict};
    // s226 (`[exec.checked.sched]`): `--seed=N` selects the checked
    // machine's schedule; absent, every decision takes its first
    // candidate (seed 0).
    match ubcheck::run_checked_with_limits(
        pkg,
        tc,
        limits,
        "",
        "main",
        seed.unwrap_or(0),
        RunOpts {
            argv,
            ..RunOpts::default()
        },
    ) {
        Err(refusal) => {
            // Surface the refusal on stderr (the rich channel); the
            // record stays `unsupported` — the conservatism ledger.
            let nyc = refusal.reason;
            if let Some(stop) = refusal.budget {
                let report = checked_budget::report(*stop, sources);
                eprintln!(
                    "wolf conform-run --checked: unsupported — {}",
                    report.message
                );
                x_ext.push(("x-checked-budget", report.record));
            } else {
                eprintln!(
                    "wolf conform-run --checked: unsupported — {}",
                    nyc.construct
                );
            }
            eprint!(
                "{}",
                wolf_diag::render_source_span(nyc.span, sources, &RenderOptions::default())
            );
            record_refusal(x_ext, nyc.construct, Some(nyc.span), sources);
            ("mem", "unsupported".to_string(), all)
        }
        Ok(outcome) => {
            // The program's `eprint` channel reaches the real stderr
            // (parity with the native lane); the record never hashes
            // it — stdout is the compared channel (spec/06).
            eprint!("{}", outcome.stderr);
            *run_stdout = Some(outcome.stdout);
            match outcome.verdict {
                Verdict::Exit(code) => ("run", format!("exit({code})"), all),
                Verdict::Trap(t) => {
                    x_ext.push(("x-trap-clause", serde_json::json!(t.clause)));
                    x_ext.push(("x-trap-span", serde_json::json!([t.span.lo, t.span.hi])));
                    // s169: the same site in the spelling a person
                    // reads, beside the bytes a machine compares. The
                    // native tier already prints `at <file>:<line>:<col>`
                    // ([conf.trap.report]); a record reader had only
                    // offsets and no source to resolve them against.
                    if let Some((line, col)) = sources.line_col(t.span.file, t.span.lo) {
                        x_ext.push(("x-trap-pos", serde_json::json!([line, col])));
                    }
                    // The program's own words for its fault
                    // ([proto.record.trap], #150). Honest-absent: a
                    // one-argument `assert` writes no message and the
                    // record invents none.
                    if let Some(msg) = t.message {
                        x_ext.push(("trap_message", serde_json::json!(msg)));
                    }
                    ("run", format!("trap({})", t.kind), all)
                }
                Verdict::Ub(f) => {
                    x_ext.push(("x-ub-row", serde_json::json!(f.row.as_str())));
                    x_ext.push(("x-ub-clause", serde_json::json!(f.row.clause())));
                    x_ext.push(("x-ub-span", serde_json::json!([f.span.lo, f.span.hi])));
                    x_ext.push((
                        "x-ub-tag-span",
                        serde_json::json!([f.tag_span.lo, f.tag_span.hi]),
                    ));
                    // The s22 attribution fact the verdict traces to.
                    if let Some((op, span)) = ubcheck::attribute(&f, &mem.facts) {
                        x_ext.push(("x-ub-op", serde_json::json!(op)));
                        x_ext.push(("x-ub-op-span", serde_json::json!([span.lo, span.hi])));
                    }
                    all.push(ubcheck::ub_diagnostic(&f));
                    wolf_diag::sort_diagnostics(&mut all);
                    ("run", "ub(mem.ub)".to_string(), all)
                }
            }
        }
    }
}

/// c28 — the build pipeline's constant-time gate ([ct.taint.verify]):
/// run the taint verifier over the module and stop the build with
/// rendered E16xx diagnostics on any refusal. Called twice — on the
/// constructed WIR and again after the mid-end — and free for every
/// module with no `#[consttime]` fn (the verifier walks nothing).
fn ct_build_gate(
    sources: &Sources,
    module: &wolf_wir::Module,
    render: &impl Fn(&Sources, &[Diagnostic]),
) -> Result<(), BuildStop> {
    let violations = wolf_wir::ct_check_module(module);
    if violations.is_empty() {
        return Ok(());
    }
    let fallback = wolf_span::Span::new(wolf_span::FileId::from_index(0), 0, 0);
    let mut ds: Vec<Diagnostic> = violations.iter().map(|v| v.diagnostic(fallback)).collect();
    wolf_diag::sort_diagnostics(&mut ds);
    render(sources, &ds);
    Err(BuildStop::Errors(first_reported_code(&ds)))
}

/// c28 — the shared constant-time gate ([ct.taint.verify]): when any
/// fn in the package carries `#[consttime]`, lower and run the taint
/// verifier BEFORE the run-rung lanes fork, so checked, native,
/// release and the default ladder all refuse a violating program with
/// the same `fail(E16xx)` at the same rung. A package the lowerer
/// refuses keeps the honest `mem`/`unsupported` verdict — an
/// execution lane must not run a consttime program the verifier
/// could not see ([ct.taint.verify]'s fail-closed clause). Packages
/// with no marked fn pay nothing: the sig scan is the whole cost.
fn ct_gate(
    sources: &Sources,
    pkg: &wolf_sema::Package,
    tc: &wolf_sema::Typecheck,
    mut all: Vec<Diagnostic>,
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
) -> Result<Vec<Diagnostic>, (&'static str, String, Vec<Diagnostic>)> {
    let mut ct_spans = tc
        .sigs
        .modules
        .iter()
        .flat_map(|m| m.values())
        .filter_map(|s| match s {
            wolf_sema::ItemSig::Fn(f) => f.consttime.as_ref().map(|c| c.span),
            _ => None,
        });
    let Some(fallback) = ct_spans.next() else {
        return Ok(all);
    };
    let build = wolf_wir::lower_package(pkg, tc);
    if !build.not_yet.is_empty() {
        report_refusal(sources, build.not_yet.first(), x_ext);
        return Err(("mem", "unsupported".to_string(), all));
    }
    let violations = wolf_wir::ct_check_module(&build.module);
    if violations.is_empty() {
        return Ok(all);
    }
    for v in &violations {
        all.push(v.diagnostic(fallback));
    }
    wolf_diag::sort_diagnostics(&mut all);
    let code = all
        .iter()
        .find(|d| d.severity == wolf_diag::Severity::Error)
        .map(|d| d.code)
        .expect("a ct refusal is an error");
    Err(("wir", format!("fail({code})"), all))
}

/// The s25 `wir` rung: Braun-construct WIR from the typed HIR of a
/// mem-clean package. Any honest refusal keeps the ladder at
/// `mem`/`unsupported` (the conservatism ledger). A lowered module
/// that fails the verifier or the print→parse→print fixpoint is a
/// compiler bug — a deterministic ICE (exit 2), never a verdict.
///
/// A CLEAN lowering is `wir`/`pass` — s169's amendment
/// ([proto.record.pass]). This is the default lane's deepest rung and
/// it executes nothing, so `pass` is the whole of what the record can
/// honestly say: the ladder completed and found nothing to report.
fn wir_rung(
    sources: &Sources,
    pkg: &wolf_sema::Package,
    tc: &wolf_sema::Typecheck,
    zstats: bool,
    all: Vec<Diagnostic>,
    x_ext: &mut Vec<(&'static str, serde_json::Value)>,
) -> (&'static str, String, Vec<Diagnostic>) {
    let build = wolf_wir::lower_package(pkg, tc);
    if !build.not_yet.is_empty() {
        report_refusal(sources, build.not_yet.first(), x_ext);
        return ("mem", "unsupported".to_string(), all);
    }
    if let Err(e) = wolf_wir::verify_module(&build.module) {
        eprintln!("wolf conform-run: ICE: lowered WIR failed verification\n{e}");
        std::process::exit(2);
    }
    let printed = wolf_wir::print_module(&build.module);
    match wolf_wir::parse_module(&printed) {
        Ok(reparsed) if wolf_wir::print_module(&reparsed) == printed => {}
        Ok(_) => {
            eprintln!("wolf conform-run: ICE: WIR dump is not a print→parse→print fixpoint");
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("wolf conform-run: ICE: canonical WIR dump does not reparse: {e}");
            std::process::exit(2);
        }
    }
    if zstats {
        let s = build.stats;
        eprintln!(
            "wir-build: insts={} fold={} identity={} gvn={} forward={} \
             instantiations_seen={} instantiations_lowered={} \
             vtables_demanded={} vtables_unique={}",
            s.insts,
            s.fold,
            s.identity,
            s.gvn,
            s.forward,
            s.instantiations_seen,
            s.instantiations_lowered,
            s.vtables_demanded,
            s.vtables_unique
        );
    }
    // s169 ([proto.record.pass], wolf-lang#150/#343): the lowering is
    // clean, so the compiler HAS NO COMPLAINT about this program —
    // and the default lane runs nothing, because there is no WIR
    // interpreter. Both of those are `pass`: an explicit `--phase=wir`
    // stop and a full-ladder run that reached this lane's deepest rung
    // are the same fact, and the record spells it the same way.
    //
    // Until s169 the second one was `unsupported`, which is a claim
    // about the PROGRAM — the conservatism ledger, a construct outside
    // scope. It was not true of a single clean program, and every
    // downstream reader had to route around it: wolf-book's runner
    // says so in its own source ("the bare verdict is useless here"),
    // and wolf-lang#343 filed six clean slice lowerings as a lowering
    // gap on the strength of it. The refusal branch above is the one
    // that means `unsupported`, and it still says so, with the
    // construct named.
    ("wir", "pass".to_string(), all)
}

/// SHA-256 (FIPS 180-4) for the observation record's `stdout_sha256`
/// and every `.lu-cache` rebuild key. The implementation lives in
/// `wolf_wir::hash` — ONE hash for the toolchain, shared with the D8
/// content addressing the whole-program phase does over bodies (s43
/// moved it there; wolf stays build-script- and heavy-dependency-free,
/// D33/D15).
fn sha256_hex(data: &[u8]) -> String {
    wolf_wir::sha256_hex(data)
}

/// Observation record ([proto.record]). The deepest implemented phase is
/// `mem` (s18): each rung either stops with `fail(code)`, passes at
/// the requested rung, or falls through deeper; a file with any
/// NotYetCheckable body stops at the last completed rung +
/// `unsupported` — the conservatism ledger keeps showing exactly what
/// the compiler cannot do yet. `--phase=none` remains the pre-s07 stub
/// record.
///
/// Diagnostics ride stderr (s10): the human CLI format by default, one
/// diag-schema JSON object per line with `--error-format=json`. The
/// stdout record's `diagnostics` array stays spec/06-minimal
/// (`{code, span, severity}`) — the record schema is frozen by the
/// protocol, the stderr stream is the rich surface.
fn conform_run(args: &[String]) {
    // The std root (F-0001): `--std-root <dir>` wins, `WOLF_STD` is
    // the fallback, neither keeps the prelude-stub `std`.
    let (args, std_root) = match take_std_root(args).and_then(|(a, f)| {
        let root = effective_std_root(f)?;
        Ok((a, root))
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wolf conform-run: {e}");
            std::process::exit(2);
        }
    };
    let args = &args[..];
    let mut file = None;
    let mut budget_flags = checked_budget::Flags::default();
    let mut phase: Option<String> = None;
    let mut error_format = "human".to_string();
    let mut dump: Option<String> = None;
    // The s23 miri-lite routing stub: `--checked` (or WOLF_CHECKED=1,
    // for harnesses that cannot add flags) executes a mem-clean file
    // under the UB machine and reports the run rung. Full `wolf run
    // --checked` integration lands s31.
    let mut checked = std::env::var("WOLF_CHECKED")
        .map(|v| v == "1")
        .unwrap_or(false);
    // The s28 native rung: `--native` (or WOLF_NATIVE=1) compiles a
    // mem-clean file through wir → Cranelift → cc and reports the RUN
    // verdict of the real binary — M1's first light. Refusals keep the
    // honest phase, exactly like `--checked`.
    let mut native = std::env::var("WOLF_NATIVE")
        .map(|v| v == "1")
        .unwrap_or(false);
    // `--release` (or WOLF_RELEASE=1) routes the native rung through
    // the s41 LLVM tier — the corpus/differ release lane.
    let mut release = std::env::var("WOLF_RELEASE")
        .map(|v| v == "1")
        .unwrap_or(false);
    // `--zstats` (s25): peephole hit-rate counters from the wir rung's
    // builder, dumped on stderr — the Click claim, measured.
    let mut zstats = false;
    // s169 (#49, wolf-std F-0046/F-0053): `--deny-warnings` reaches
    // `conform-run`. The flag is already on `build`, `test` and `doc`,
    // and wolf-std consumes the toolchain through `conform-run` and
    // the record protocol ALONE (its coupling doctrine) — so until now
    // the warning gate existed and the one repo that wanted it could
    // not reach it.
    //
    // The manifest's `lints.*` rules are deliberately NOT read here,
    // as they are not read by the unflagged run either: a record has
    // to be reproducible from the file and the flags on the command
    // line, because that is all the counterparty is given. The source
    // `#[allow]` attribute is a different thing and is honored — it is
    // part of the program (spec/01 §9.3).
    let mut lints = LintLevels::new();
    // s73: `--seed=N` reaches the native runtime (`WOLF_SCHED_SEED`
    // drives the s32/s36 scheduler PRNG) — `[proto.seed.flag]` made
    // real for the native rung; the record reports `seeded` honestly.
    let mut seed: Option<u64> = None;
    // s226: a seed reached a checked execution.
    let mut checked_seeded = false;
    let mut argv: Vec<Vec<u8>> = Vec::new();
    // kw04 (`[abi.target]`, kw00 F1 §4): `--target <triple>`. No machine
    // here runs a freestanding program — it has no `main`, no host
    // process, no runtime — so the freestanding target is refused by
    // name on every rung, never run; the host's own triple is the
    // ordinary run.
    let mut target_flag: Option<String> = None;
    let mut args_iter = args.iter();
    let mut args_seen: Vec<String> = Vec::new();
    while let Some(a) = args_iter.next() {
        if a == "--target" {
            match args_iter.next() {
                Some(v) => target_flag = Some(v.clone()),
                None => {
                    eprintln!("wolf conform-run: --target needs a target triple");
                    std::process::exit(2);
                }
            }
        } else if let Some(v) = a.strip_prefix("--target=") {
            target_flag = Some(v.to_string());
        } else {
            args_seen.push(a.clone());
        }
    }
    let freestanding = match &target_flag {
        None => false,
        Some(t) => match wolf_backend::target::Target::parse(t, &wolf_sema::attrs::host_target()) {
            Ok(target) => target.is_freestanding(),
            Err(e) => {
                eprintln!("wolf conform-run: {e}");
                std::process::exit(2);
            }
        },
    };
    let args = &args_seen[..];
    for a in args {
        if let Some(hex) = a.strip_prefix("--argv-hex=") {
            let fail = || -> ! {
                eprintln!("wolf conform-run: --argv-hex needs even hexadecimal bytes without NUL");
                std::process::exit(2);
            };
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || hex.len() % 2 != 0 {
                fail();
            }
            let bytes: Vec<u8> = hex
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| {
                    std::str::from_utf8(pair)
                        .ok()
                        .and_then(|s| u8::from_str_radix(s, 16).ok())
                        .filter(|b| *b != 0)
                        .unwrap_or_else(|| fail())
                })
                .collect();
            argv.push(bytes);
            continue;
        }
        if a == "--json" {
            continue; // accepted per [proto.invoke.cli]
        }
        if let Some(v) = a.strip_prefix("--seed=") {
            match v.parse::<u64>() {
                Ok(n) => seed = Some(n),
                Err(_) => {
                    eprintln!("wolf conform-run: --seed needs a decimal u64");
                    std::process::exit(2);
                }
            }
            continue;
        }
        if a == "--checked" {
            checked = true;
            continue;
        }
        if a == "--native" {
            native = true;
            continue;
        }
        if a == "--release" {
            release = true;
            continue;
        }
        if let Some(f) = a.strip_prefix("--error-format=") {
            if f != "human" && f != "json" {
                eprintln!("wolf conform-run: unknown error format `{f}` (human, json)");
                std::process::exit(2);
            }
            error_format = f.to_string();
            continue;
        }
        if a == "--zstats" {
            zstats = true;
            continue;
        }
        if a == "--deny-warnings" {
            lints.deny_warnings();
            continue;
        }
        if let Some(d) = a.strip_prefix("--dump=") {
            if d != "regions" && d != "cfg" && d != "wir" && d != "peel" && d != "mut-clean" {
                eprintln!(
                    "wolf conform-run: unknown dump `{d}` (regions, cfg, wir, peel, mut-clean)"
                );
                std::process::exit(2);
            }
            dump = Some(d.to_string());
            continue;
        }
        if let Some(p) = a.strip_prefix("--phase=") {
            if !PHASES.contains(&p) {
                eprintln!(
                    "wolf conform-run: unknown phase `{p}` (canonical: {})",
                    PHASES.join(", ")
                );
                std::process::exit(2);
            }
            phase = Some(p.to_string());
            continue;
        }
        match budget_flags.take(a) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                eprintln!("wolf conform-run: {e}");
                std::process::exit(2);
            }
        }
        if a.starts_with("--") {
            eprintln!("wolf conform-run: unknown flag `{a}`");
            std::process::exit(2);
        }
        file = Some(a.clone());
    }
    let Some(file) = file else {
        crate::help::usage_exit("conform-run");
    };
    if !Path::new(&file).is_file() {
        eprintln!("wolf conform-run: no such file: {file}");
        std::process::exit(2);
    }
    // s232 (#691, `[os.signal.checked]`): before any thread of this
    // process exists, a checked run blocks the catchable signals here,
    // so every thread made from now on (the compiler's, the run's tasks)
    // blocks them too, and the machine's own thread — which puts back
    // the mask this process started with — is the one a signal sent to
    // the process is handed to.
    if budget_flags.specified()
        && (!checked
            || native
            || release
            || freestanding
            || phase.as_deref().is_some_and(|p| p != "run"))
    {
        eprintln!(
            "wolf conform-run: --steps and --alloc require the checked machine at the run rung"
        );
        std::process::exit(2);
    }
    if !argv.is_empty() && (!checked || native || release) {
        eprintln!("wolf conform-run: --argv-hex requires --checked and no native/release lane");
        std::process::exit(2);
    }
    // An explicit WIR stop uses the static lowering and verification
    // path even when a flag or the environment names a machine. Clear
    // the selection before machine setup and seed accounting, not just
    // before execution ([proto.invoke.cli], [proto.record.pass]).
    if phase.as_deref() == Some("wir") {
        checked = false;
        native = false;
        release = false;
    }
    if checked {
        wolf_mem::ubcheck::route_signals_to_the_machine();
    }
    // A bare relative name is read as `./name` — the loader's reading
    // of an entry whose parent is the EMPTY path (#206). Taken here,
    // once, so the record's `file`, the interned entry, the
    // diagnostics' display and the package root all name the entry
    // the same way: `wolf conform-run hello.lu` and `wolf conform-run
    // ./hello.lu` produce byte-identical records.
    let file = wolf_sema::anchor_entry(Path::new(&file))
        .display()
        .to_string();

    let mut sources = Sources::new();
    // The index→path table for diag-schema `files` (SourceMap intern
    // order): filled after the ladder runs, when every file the run
    // loaded has been interned.
    let mut files_table: Vec<String> = Vec::new();
    // `--checked` run-rung observations (s23): the program's stdout
    // and the UB/trap extension keys ([proto.record.ext]).
    let mut run_stdout: Option<String> = None;
    let mut x_ext: Vec<(&'static str, serde_json::Value)> = Vec::new();
    // Source `#[allow]` regions (s67): part of the program, so the
    // conformance surface honors them — collected at the resolve rung,
    // applied to the final diagnostic set.
    let mut allow_regions: Vec<AllowRegion> = Vec::new();
    // kw05 (`[abi.asm.machines]`): the checked machine names a call into
    // a routine the manifest's `asm` sources define.
    if checked {
        wolf_mem::ubcheck::set_asm_roster(asm::roster_beside(Path::new(&file)));
    }
    let (phase_reached, verdict, diagnostics) = if freestanding {
        let construct = format!(
            "the freestanding target {}",
            wolf_backend::target::FREESTANDING
        );
        eprintln!(
            "wolf conform-run: unsupported — {construct} (a freestanding program is an object \
             for a boot stub; no machine here runs one)"
        );
        record_refusal(&mut x_ext, &construct, None, &sources);
        ("none", "unsupported".to_string(), Vec::new())
    } else if phase.as_deref() == Some("none") {
        ("none", "unsupported".to_string(), Vec::new())
    } else {
        let bytes = match std::fs::read(&file) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("wolf conform-run: read {file}: {e}");
                std::process::exit(2);
            }
        };
        let mut sm = wolf_span::SourceMap::new();
        let id = sm.intern(Path::new(&file));
        sources.add(id, file.replace('\\', "/"), &bytes);
        let lexed = wolf_lex::lex(id, &bytes);
        // The code a refusal carries (ruling #28, wolf-lang#377,
        // `[proto.record.first]`): the earliest byte offset, then the
        // earlier phase — `wolf_diag::first_error`, whatever order the
        // rung handed its diagnostics over in.
        let first_error = |ds: &[Diagnostic]| wolf_diag::first_error(ds).map(|d| d.code);
        // The same question asked through the lint configuration
        // (s169, #49). `--deny-warnings` must reject at the rung whose
        // analysis produced the warning, not at the end — the verdict
        // is `fail(CODE)` and `[proto.record.phase]` wants the phase
        // that failed. Used from the resolve rung down, which is where
        // the `#[allow]` regions are known; before that the plain
        // question stands, so no attribute can be missed.
        //
        // s185 (wolf-lang#469): except a promoted W1002, which waits for
        // the mem rung (`wolf_diag::waits_for_mem`) — the refusal that
        // retires it (E0804/E1014 at typecheck, #464's E1001 at mem)
        // comes later, and stopping at resolve reported the retired
        // wrong diagnosis in its place. `last` is the rung the ladder
        // ends at (the requested phase, or mem). A W1002 still standing
        // when the ladder stops is the verdict, at `resolve`, where its
        // analysis ran ([`waiting_w1002`]).
        let first_error_linted =
            |lints: &LintLevels, allows: &[AllowRegion], ds: &[Diagnostic], last: bool| {
                if lints.is_empty() {
                    return first_error(ds);
                }
                let linted = wolf_diag::lint::apply(lints, allows, ds.to_vec());
                if !last && !wolf_diag::stops_early(&linted) {
                    return None;
                }
                linted
                    .iter()
                    .find(|d| d.severity == wolf_diag::Severity::Error)
                    .map(|d| d.code)
            };
        let waiting_w1002 = |lints: &LintLevels, allows: &[AllowRegion], ds: &[Diagnostic]| {
            if lints.is_empty() {
                return None;
            }
            wolf_diag::lint::apply(lints, allows, ds.to_vec())
                .iter()
                .find(|d| wolf_diag::waits_for_mem(d))
                .map(|d| d.code)
        };
        // Phase ladder, deepest implemented: mem (s18). Each rung either
        // stops with fail(code) at that rung, passes at the requested rung,
        // or falls through deeper; past the last rung the verdict is
        // `unsupported` (conservatism ledger).
        //
        // Lex and parse are ONE rung for that question (ruling #28): the
        // parser reads the lexer's recovered stream over the whole file,
        // so a parse error that comes before the first lex error is the
        // file's first diagnostic. Until s203 a lex error stopped the
        // ladder before the parser ran and the record carried the lex
        // code wherever it sat. A lex winner keeps the lex-only record
        // it always had; a parse winner records both, sorted.
        let result = if phase.as_deref() == Some("lex") {
            match first_error(&lexed.diagnostics) {
                Some(code) => ("lex", format!("fail({code})"), lexed.diagnostics),
                None => ("lex", "pass".to_string(), lexed.diagnostics),
            }
        } else {
            let parsed = wolf_parse::parse_tokens(&lexed, &bytes);
            let lex_only = lexed.diagnostics.clone();
            let mut all = lexed.diagnostics;
            all.extend(parsed.diagnostics);
            wolf_diag::sort_diagnostics(&mut all);
            let winner = wolf_diag::first_error(&all).map(|d| d.code);
            if let Some(code) = winner {
                if wolf_diag::phase_rank(code) == 0 {
                    ("lex", format!("fail({code})"), lex_only)
                } else {
                    ("parse", format!("fail({code})"), all)
                }
            } else if phase.as_deref() == Some("parse") {
                ("parse", "pass".to_string(), all)
            } else {
                // The resolve rung (s12/D59): the module graph grows
                // from the entry file's directory; every sibling `.lu`
                // file participates unless it declares itself a
                // standalone entry (`member: false`, the `check:` +
                // `phase:` pair, or a script header). Sibling
                // directories are child modules loaded on import.
                match resolve_from_entry(
                    Path::new(&file),
                    &mut sm,
                    &mut sources,
                    std_root.as_deref(),
                    None,
                ) {
                    Err(e) => {
                        eprintln!("wolf conform-run: {e}");
                        std::process::exit(2);
                    }
                    Ok(res) => {
                        // The s67 allow scan: regions for the final
                        // filter, W030x lints into the resolve rung.
                        let scan = wolf_sema::scan_allows(&res.package);
                        allow_regions = scan.allows;
                        let mut all = res.diagnostics.clone();
                        all.extend(scan.diagnostics);
                        wolf_diag::sort_diagnostics(&mut all);
                        if let Some(code) = first_error_linted(
                            &lints,
                            &allow_regions,
                            &all,
                            phase.as_deref() == Some("resolve"),
                        ) {
                            ("resolve", format!("fail({code})"), all)
                        } else if phase.as_deref() == Some("resolve") {
                            ("resolve", "pass".to_string(), all)
                        } else {
                            // The typecheck rung (s13). The ledger
                            // contract: every body Checked and clean ⇒
                            // the rung completes; ANY NotYetCheckable
                            // body ⇒ the rung was *not* completed —
                            // phase stays `resolve`, verdict
                            // `unsupported`, and partial type errors
                            // are withheld (conservatism, not silence:
                            // the file's verdict must not rest on a
                            // half-checked run). Type errors on a
                            // fully-checkable file fail here.
                            let tc = wolf_sema::typecheck_package(&res);
                            if !tc.not_yet.is_empty() {
                                if let Some(w) = waiting_w1002(&lints, &allow_regions, &all) {
                                    ("resolve", format!("fail({w})"), all)
                                } else {
                                    report_refusal(&sources, tc.not_yet.first(), &mut x_ext);
                                    ("resolve", "unsupported".to_string(), all)
                                }
                            } else {
                                let mut all = all;
                                all.extend(tc.diagnostics.iter().cloned());
                                wolf_diag::suppress_mode_shadowed(&mut all);
                                wolf_diag::sort_diagnostics(&mut all);
                                if let Some(code) = first_error_linted(
                                    &lints,
                                    &allow_regions,
                                    &all,
                                    phase.as_deref() == Some("typecheck"),
                                ) {
                                    match waiting_w1002(&lints, &allow_regions, &all) {
                                        Some(w) => ("resolve", format!("fail({w})"), all),
                                        None => ("typecheck", format!("fail({code})"), all),
                                    }
                                } else if phase.as_deref() == Some("typecheck") {
                                    ("typecheck", "pass".to_string(), all)
                                } else {
                                    // The mem rung (s18): Tier-0
                                    // exclusivity over every typed
                                    // body. Same conservatism
                                    // contract as typecheck — ANY
                                    // NotYet (regions s19–s20,
                                    // shared/handle s21, unsafe s22,
                                    // closures c05) means the rung
                                    // was not completed and partial
                                    // memory errors are withheld.
                                    let mem = wolf_mem::check_package(&res.package, &tc);
                                    if !mem.not_yet.is_empty() {
                                        if let Some(w) = waiting_w1002(&lints, &allow_regions, &all)
                                        {
                                            ("resolve", format!("fail({w})"), all)
                                        } else {
                                            report_refusal(
                                                &sources,
                                                mem.not_yet.first(),
                                                &mut x_ext,
                                            );
                                            ("typecheck", "unsupported".to_string(), all)
                                        }
                                    } else {
                                        let mut all = all;
                                        all.extend(mem.diagnostics.iter().cloned());
                                        // s184 (#464): the mem rung's
                                        // at-return E1001 retires W1002
                                        // on the same parameter, as the
                                        // typecheck rung's mode errors do.
                                        wolf_diag::suppress_mode_shadowed(&mut all);
                                        wolf_diag::sort_diagnostics(&mut all);
                                        if let Some(code) =
                                            first_error_linted(&lints, &allow_regions, &all, true)
                                        {
                                            match waiting_w1002(&lints, &allow_regions, &all) {
                                                Some(w) => ("resolve", format!("fail({w})"), all),
                                                None => ("mem", format!("fail({code})"), all),
                                            }
                                        } else if phase.as_deref() == Some("mem") {
                                            ("mem", "pass".to_string(), all)
                                        } else {
                                            // c28 [ct.taint.verify]:
                                            // the constant-time gate
                                            // runs BEFORE the lane
                                            // fork so every lane
                                            // refuses a violating
                                            // program identically —
                                            // the checked executor
                                            // never sees WIR, and a
                                            // lane that cannot verify
                                            // must not run an
                                            // unverified secret path.
                                            // Free when no fn carries
                                            // the attribute.
                                            match ct_gate(
                                                &sources,
                                                &res.package,
                                                &tc,
                                                all,
                                                &mut x_ext,
                                            ) {
                                                Err(stop) => stop,
                                                Ok(all) => {
                                                    if checked {
                                                        // The s23 miri-lite: a
                                                        // mem-clean file executes
                                                        // under the UB machine;
                                                        // refusals stay in the
                                                        // conservatism ledger.
                                                        // (It interprets the typed
                                                        // HIR directly; the wir
                                                        // rung below serves the
                                                        // default ladder.)
                                                        checked_seeded = seed.is_some();
                                                        checked_run(
                                                            &res.package,
                                                            &tc,
                                                            &mem,
                                                            &sources,
                                                            all,
                                                            &mut run_stdout,
                                                            &mut x_ext,
                                                            seed,
                                                            &argv,
                                                            budget_flags.limits,
                                                        )
                                                    } else if native || release {
                                                        // The s28 native rung:
                                                        // machine code, executed
                                                        // (s41: --release selects
                                                        // the LLVM tier).
                                                        native_run(
                                                            Path::new(&file),
                                                            std_root.as_deref(),
                                                            release,
                                                            all,
                                                            &mut run_stdout,
                                                            seed,
                                                            &mut x_ext,
                                                        )
                                                    } else {
                                                        // The wir rung (s25):
                                                        // lower what typechecked
                                                        // and mem-passed; any
                                                        // refusal keeps the
                                                        // ladder at mem.
                                                        wir_rung(
                                                            &sources,
                                                            &res.package,
                                                            &tc,
                                                            zstats,
                                                            all,
                                                            &mut x_ext,
                                                        )
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        files_table = sm
            .paths()
            .map(|p| p.display().to_string().replace('\\', "/"))
            .collect();
        result
    };

    // The debug dump surface (s19): every lowerable body's region
    // inference (or check CFG) — stderr only, snapshot-reviewable;
    // stdout stays the protocol's.
    if let Some(kind) = &dump {
        let mut dump_sm = wolf_span::SourceMap::new();
        let mut dump_sources = Sources::new();
        if let Ok(res) = resolve_from_entry(
            Path::new(&file),
            &mut dump_sm,
            &mut dump_sources,
            std_root.as_deref(),
            None,
        ) {
            let tc = wolf_sema::typecheck_package(&res);
            let text = match kind.as_str() {
                "regions" => wolf_mem::dump_regions_package(&res.package, &tc),
                // s255 (`[mem.region.outer-write]`): every `mut`
                // parameter's ambient-clean verdict, with the first
                // keeping store — what a per-turn `region` block will
                // refuse, all at once.
                "mut-clean" => wolf_mem::dump_mut_clean_package(&res.package, &tc),
                // The lowered WIR of every lowerable body (s25);
                // refusals are listed so the dump is never silently
                // partial.
                "wir" => {
                    let build = wolf_wir::lower_package(&res.package, &tc);
                    let mut text = wolf_wir::print_module(&build.module);
                    for nyc in &build.not_yet {
                        text.push_str(&format!(
                            "; not lowered: {} @{}..{}\n",
                            nyc.construct, nyc.span.lo, nyc.span.hi
                        ));
                    }
                    text
                }
                // The survey lens (`cargo xtask peel`): the ledger's
                // fail-fast reasons plus what they mask. `ledger`
                // lines are exactly the wir rung's refusals; `behind`
                // lines were collected by skipping the failed
                // statement and lowering on, so they may be follow-on
                // noise — leads for a contract author, never a gate.
                // Not snapshotted anywhere, by design.
                "peel" => {
                    let (build, reasons) = wolf_wir::lower_package_survey(&res.package, &tc);
                    let mut text = String::new();
                    for r in &reasons {
                        if r.follow_on {
                            text.push_str(&format!(
                                "peel: behind: {} @{}..{} (fn {}, follow-on possible)\n",
                                r.construct, r.span.lo, r.span.hi, r.fn_name
                            ));
                        } else {
                            text.push_str(&format!(
                                "peel: ledger: {} @{}..{} (fn {})\n",
                                r.construct, r.span.lo, r.span.hi, r.fn_name
                            ));
                        }
                    }
                    if build.not_yet.is_empty() {
                        text.push_str("peel: clean\n");
                    }
                    text
                }
                _ => wolf_mem::dump_package(&res.package, &tc),
            };
            eprint!("{text}");
        }
    }

    // Source-level `#[allow]` suppression (s67): warnings inside an
    // allowed region drop before reporting and before the record — the
    // attribute is the program's own, so every consumer honors it.
    //
    // s169 (#49): and the ONE flag the surface takes, `--deny-warnings`,
    // layers over it. A promoted warning becomes a `severity: "error"`
    // diagnostic, which is what makes the verdict `fail(CODE)` at the
    // rung above and drops it out of the `warnings` array — the record
    // says the program was rejected, which under this configuration is
    // what happened.
    let diagnostics = wolf_diag::lint::apply(&lints, &allow_regions, diagnostics);

    // The rich diagnostic stream (s10) — stderr only, stdout is the
    // protocol's.
    let mut reporter: Box<dyn Reporter> = if error_format == "json" {
        // Every line carries the run's index→path table, so span file
        // indices are resolvable by consumers (the wolf-lsp harness's
        // secondary-file-table request; additive within schema v1).
        Box::new(JsonReporter::with_files(files_table.clone()))
    } else {
        Box::new(HumanReporter::new(&sources, RenderOptions::default()))
    };
    for d in &diagnostics {
        reporter.report(d);
    }
    let rendered = reporter.take_output();
    if !rendered.is_empty() {
        eprint!("{rendered}");
    }

    // The observation record — spec/06-minimal diagnostics, never more.
    // `[proto.record.diag]`'s file index (s181, #437): present exactly
    // when some span lies outside the entry file, so a single-file
    // record is unchanged.
    let diag_files: Vec<usize> = diagnostics.iter().map(|d| d.span().file.index()).collect();
    let file_index = record_files::file_index(
        Path::new(&file),
        &files_table,
        &diag_files,
        std_root.as_deref(),
    );
    let minimal: Vec<serde_json::Value> = diagnostics
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let mut m = serde_json::json!({
                "code": d.code.as_str(),
                "span": [d.span().lo, d.span().hi],
                "severity": d.severity.as_str(),
            });
            if let Some(ix) = &file_index {
                m["file"] = serde_json::json!(ix.per_diag[i]);
            }
            m
        })
        .collect();
    // `--checked` run observations: stdout hash/inline (required for
    // `exit` verdicts with output) and the x- extension keys.
    let (stdout_sha, stdout_inline) = match &run_stdout {
        Some(s) if !s.is_empty() => {
            let inline: String = s.chars().take(4096).collect();
            (
                serde_json::json!(sha256_hex(s.as_bytes())),
                serde_json::json!(inline),
            )
        }
        _ => (serde_json::Value::Null, serde_json::Value::Null),
    };
    // The warnings array (s67, [proto.record.warn]): every
    // warning-severity observation as `{code, span}` — additive within
    // protocol 1, present whenever the implementation runs its warning
    // analyses (wolfgang always does), honest-absent otherwise.
    let warnings: Vec<serde_json::Value> = diagnostics
        .iter()
        .filter(|d| d.severity == wolf_diag::Severity::Warning)
        .map(|d| {
            serde_json::json!({
                "code": d.code.as_str(),
                "span": [d.span().lo, d.span().hi],
            })
        })
        .collect();
    let mut record = serde_json::json!({
        "protocol": 1,
        "impl": "wolfgang",
        // r03: `impl_version` carries the D57 build identity — bare at
        // the release tag, `+dev.<commit>` off it — so a record names
        // which wolfgang made it even where `commit` alone goes stale
        // in downstream quotation. `commit` stays: [proto.record.fields]
        // requires it, and it is the machine-comparable half.
        "impl_version": version_identity(env!("CARGO_PKG_VERSION"), BUILD_COMMIT, build_is_release()),
        "commit": BUILD_COMMIT.unwrap_or("unknown"),
        "file": file.replace('\\', "/"),
        "phase_reached": phase_reached,
        // s73: true exactly when a --seed reached an execution
        // ([proto.seed.flag]): the native runtime's scheduler, or —
        // since s226 — the checked machine's.
        "seeded": seed.is_some() && (native || checked_seeded),
        "diagnostics": minimal,
        "warnings": warnings,
        "verdict": verdict,
        "stdout_sha256": stdout_sha,
        "stdout_inline": stdout_inline,
    });
    if let Some(ix) = file_index {
        record["files"] = serde_json::json!(ix.files);
    }
    for (k, v) in x_ext {
        record[k] = v;
    }
    println!("{record}");
}

#[cfg(test)]
mod version_tests {
    use super::{own_version_line, version_identity};

    /// D57 in both directions — the release direction and the dev
    /// direction each exercised, so the honesty logic's teeth are felt
    /// on every run (the pairing gate's own discipline).
    #[test]
    fn a_release_build_prints_the_bare_version() {
        assert_eq!(version_identity("0.2.0", Some("abc1234"), true), "0.2.0");
        assert_eq!(
            own_version_line("0.2.0", Some("abc1234"), true),
            "wolf 0.2.0 (wolfgang, pin abc1234)"
        );
    }

    #[test]
    fn an_off_tag_build_never_claims_the_release() {
        assert_eq!(
            version_identity("0.2.0", Some("abc1234"), false),
            "0.2.0+dev.abc1234"
        );
        assert_eq!(
            own_version_line("0.2.0", Some("abc1234"), false),
            "wolf 0.2.0+dev.abc1234 (wolfgang, pin abc1234)"
        );
    }

    #[test]
    fn an_unstamped_build_is_dev_with_no_pin_clause() {
        // Unverifiable is dev (D57): no stamp, no release claim, and no
        // pin clause the doctor could mistakenly verify against.
        assert_eq!(version_identity("0.2.0", None, false), "0.2.0+dev.unknown");
        assert_eq!(
            own_version_line("0.2.0", None, false),
            "wolf 0.2.0+dev.unknown (wolfgang)"
        );
    }
}
