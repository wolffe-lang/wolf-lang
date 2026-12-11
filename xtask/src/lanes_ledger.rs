//! wolf-lang#1366: the lanes ledger, read.
//!
//! Every driver test that runs a compiled machine judges each native or
//! release outcome through `lane_exit::skipped`
//! (`crates/wolf_driver/tests/lane_exit/mod.rs`). With `WOLF_TEST_LEDGER`
//! set to a directory, each test process appends tab-separated lines to
//! `<dir>/<binary>.<pid>.tsv`:
//!
//! ```text
//! runtime  built|current|override  <seconds or ->  <archive>
//! row      native|release          ran|skipped     <reason or ->  <test>  <what>
//! ```
//!
//! [`read`] sums a directory of them; [`refusals`] is what a gate refuses:
//! an empty ledger, a line it cannot read, a machine the gate requires that
//! ran no row, and (when asked) any skip at all. `cargo xtask lanes-ledger`
//! prints the sum and refuses; `cargo xtask ci` refuses a `test` step in
//! which a machine this host serves ran no row.

use std::collections::BTreeMap;
use std::path::Path;

/// The compiled machines a ledger counts.
pub const MACHINES: [&str; 2] = ["native", "release"];

/// A ledger directory, summed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Ledger files read: one per test process that wrote any line.
    pub files: usize,
    /// `runtime` lines by their kind (`built`, `current`, `override`).
    pub runtime: BTreeMap<String, usize>,
    /// Rows that ran, by machine.
    pub ran: BTreeMap<String, usize>,
    /// Rows skipped, by machine and reason.
    pub skipped: BTreeMap<(String, String), usize>,
    /// Lines that are neither shape, as `file:line: text`.
    pub malformed: Vec<String>,
}

impl Summary {
    /// Rows that ran on `machine`.
    pub fn ran(&self, machine: &str) -> usize {
        self.ran.get(machine).copied().unwrap_or(0)
    }

    /// Rows skipped on `machine`, any reason.
    pub fn skipped(&self, machine: &str) -> usize {
        self.skipped
            .iter()
            .filter(|((m, _), _)| m == machine)
            .map(|(_, n)| n)
            .sum()
    }

    /// One ledger file's text, added in.
    pub fn add(&mut self, name: &str, text: &str) {
        self.files += 1;
        for (i, line) in text.lines().enumerate() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.as_slice() {
                ["runtime", kind, _, _] if ["built", "current", "override"].contains(kind) => {
                    *self.runtime.entry(kind.to_string()).or_default() += 1;
                }
                ["row", m, "ran", _, _, _] if MACHINES.contains(m) => {
                    *self.ran.entry(m.to_string()).or_default() += 1;
                }
                ["row", m, "skipped", reason, _, _] if MACHINES.contains(m) => {
                    *self
                        .skipped
                        .entry((m.to_string(), reason.to_string()))
                        .or_default() += 1;
                }
                _ => self.malformed.push(format!("{name}:{}: {line}", i + 1)),
            }
        }
    }

    /// The sum, one line a machine.
    pub fn render(&self) -> String {
        let rt = |k: &str| self.runtime.get(k).copied().unwrap_or(0);
        let mut s = format!(
            "lanes ledger: {} test process(es); runtime built {}, current {}, override {}\n",
            self.files,
            rt("built"),
            rt("current"),
            rt("override")
        );
        for m in MACHINES {
            s += &format!(
                "  {m:<7} ran {:>5}, skipped {:>5}\n",
                self.ran(m),
                self.skipped(m)
            );
            for ((sm, reason), n) in &self.skipped {
                if sm == m {
                    s += &format!("    {n:>5} skipped: {reason}\n");
                }
            }
        }
        if !self.malformed.is_empty() {
            s += &format!("  {} line(s) not read\n", self.malformed.len());
        }
        s
    }
}

/// Every `*.tsv` file in `dir`, summed. A directory that does not exist
/// is an error; an empty one is a [`Summary`] with no files (which
/// [`refusals`] refuses).
pub fn read(dir: &Path) -> Result<Summary, String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("lanes ledger {}: {e}", dir.display()))?;
    let mut names: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "tsv"))
        .collect();
    names.sort();
    let mut sum = Summary::default();
    for p in names {
        let text = std::fs::read_to_string(&p)
            .map_err(|e| format!("lanes ledger {}: {e}", p.display()))?;
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        sum.add(&name.unwrap_or_default(), &text);
    }
    Ok(sum)
}

/// The compiled machines this host's backends serve (the hosts are
/// `wolf_codegen_clif`'s and `wolf_codegen_llvm`'s own).
pub fn served() -> Vec<&'static str> {
    let mut m = Vec::new();
    if cfg!(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )) {
        m.push("native");
    }
    if cfg!(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )) {
        m.push("release");
    }
    m
}

/// What a gate refuses in `sum`: no ledger at all, a line it cannot
/// read, a machine in `require` that ran no row, and, with
/// `refuse_skips`, every skip. Empty: the ledger passes.
pub fn refusals(sum: &Summary, require: &[&str], refuse_skips: bool) -> Vec<String> {
    let mut why = Vec::new();
    if sum.files == 0 {
        why.push(
            "the ledger is empty: no test process wrote it (is WOLF_TEST_LEDGER reaching the \
             tests?)"
                .to_string(),
        );
    }
    for l in &sum.malformed {
        why.push(format!(
            "a ledger line is neither a runtime nor a row line: {l}"
        ));
    }
    for m in require {
        if sum.ran(m) == 0 {
            why.push(format!(
                "the {m} machine ran no row, and this gate requires it (wolf-lang#1366)"
            ));
        }
    }
    if refuse_skips {
        for ((m, reason), n) in &sum.skipped {
            why.push(format!("{n} {m} row(s) skipped: {reason}"));
        }
    }
    why
}

/// `cargo xtask lanes-ledger DIR [--refuse-skips] [--require=native,release|served]`.
pub fn cmd(args: &[String]) -> Result<String, String> {
    let usage = "usage: cargo xtask lanes-ledger DIR [--refuse-skips] \
                 [--require=native,release|served]";
    let mut dir = None;
    let mut refuse_skips = false;
    let mut require: Vec<&str> = Vec::new();
    for a in args {
        if a == "--refuse-skips" {
            refuse_skips = true;
        } else if let Some(list) = a.strip_prefix("--require=") {
            for m in list.split(',').filter(|m| !m.is_empty()) {
                match m {
                    "served" => require.extend(served()),
                    "native" => require.push("native"),
                    "release" => require.push("release"),
                    other => return Err(format!("--require: {other:?} is not a machine\n{usage}")),
                }
            }
        } else if dir.is_none() && !a.starts_with("--") {
            dir = Some(a.clone());
        } else {
            return Err(format!("unknown argument {a:?}\n{usage}"));
        }
    }
    let dir = dir.ok_or_else(|| usage.to_string())?;
    let sum = read(Path::new(&dir))?;
    let report = sum.render();
    let why = refusals(&sum, &require, refuse_skips);
    if why.is_empty() {
        Ok(report)
    } else {
        Err(format!("{report}refused:\n  {}", why.join("\n  ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "runtime\tbuilt\t2.6\t/t/debug/libwolf_rt.a\n\
                       row\tnative\tran\t-\tt1\twolf --native\n\
                       row\trelease\tran\t-\tt1\twolf --release\n\
                       row\trelease\tskipped\tplatform: the tier does not serve this host\tt2\tx\n";

    fn sum(files: &[&str]) -> Summary {
        let mut s = Summary::default();
        for (i, f) in files.iter().enumerate() {
            s.add(&format!("f{i}.tsv"), f);
        }
        s
    }

    #[test]
    fn a_ledger_sums_rows_skips_and_runtime_lines() {
        let s = sum(&[ONE, "runtime\tcurrent\t-\t/t/debug/libwolf_rt.a\n"]);
        assert_eq!(s.files, 2);
        assert_eq!((s.ran("native"), s.ran("release")), (1, 1));
        assert_eq!((s.skipped("native"), s.skipped("release")), (0, 1));
        assert_eq!(s.runtime.get("built"), Some(&1));
        assert_eq!(s.runtime.get("current"), Some(&1));
        assert!(s.malformed.is_empty());
        let r = s.render();
        assert!(r.contains("runtime built 1, current 1, override 0"), "{r}");
        assert!(r.contains("1 skipped: platform"), "{r}");
    }

    /// wolf-lang#1366's own failure: a run in which nothing reached the
    /// ledger, or a machine ran nothing, is refused.
    #[test]
    fn an_empty_ledger_is_refused() {
        let why = refusals(&Summary::default(), &[], false);
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(why[0].contains("the ledger is empty"), "{why:?}");
        let dir = std::env::temp_dir().join(format!("lanes-ledger-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = cmd(&[dir.display().to_string()]).unwrap_err();
        assert!(e.contains("the ledger is empty"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_required_machine_that_ran_nothing_is_refused() {
        let s = sum(&["runtime\tbuilt\t1.0\tx\nrow\tnative\tran\t-\tt\tw\n"]);
        assert!(refusals(&s, &["native"], false).is_empty());
        let why = refusals(&s, &["native", "release"], false);
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(why[0].contains("the release machine ran no row"), "{why:?}");
    }

    #[test]
    fn skips_are_refused_only_when_asked() {
        let s = sum(&[ONE]);
        assert!(refusals(&s, &["native", "release"], false).is_empty());
        let why = refusals(&s, &[], true);
        assert_eq!(why.len(), 1, "{why:?}");
        assert!(
            why[0].contains("1 release row(s) skipped: platform"),
            "{why:?}"
        );
    }

    #[test]
    fn a_line_of_neither_shape_is_refused() {
        let s = sum(&["row\tnative\tran\t-\tt\n", "row\tchecked\tran\t-\tt\tw\n"]);
        assert_eq!(s.malformed.len(), 2, "{:?}", s.malformed);
        assert_eq!(refusals(&s, &[], false).len(), 2);
    }

    #[test]
    fn the_command_reads_a_directory_and_its_flags() {
        let dir = std::env::temp_dir().join(format!("lanes-ledger-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.1.tsv"), ONE).unwrap();
        std::fs::write(dir.join("notes.txt"), "not a ledger").unwrap();
        let d = dir.display().to_string();
        let ok = cmd(&[d.clone(), "--require=native,release".into()]).unwrap();
        assert!(ok.contains("1 test process(es)"), "{ok}");
        let e = cmd(&[d.clone(), "--refuse-skips".into()]).unwrap_err();
        assert!(e.contains("skipped: platform"), "{e}");
        assert!(cmd(&[d.clone(), "--require=checked".into()]).is_err());
        assert!(cmd(&["--refuse-skips".into()]).is_err());
        assert!(cmd(&[dir.join("absent").display().to_string()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn this_host_serves_what_its_backends_serve() {
        let s = served();
        if cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || cfg!(all(target_os = "macos", target_arch = "aarch64"))
        {
            assert_eq!(s, ["native", "release"]);
        }
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            assert_eq!(s, ["native"]);
        }
    }
}
