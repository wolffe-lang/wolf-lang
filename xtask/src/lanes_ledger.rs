//! wolf-lang#1366, wolf-lang#1568: the lanes ledger, read.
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
//! row      lupin                   ran             -              <test>  <where>
//! skip     whole|part              <need>          <reason>       <test>  <where>
//! ```
//!
//! A `skip` line is a test that did less than its name says, or nothing at
//! all (`whole`), because something it needs is not here. Cargo reports
//! both as `ok`, so [`Summary::render`] names each such test.
//!
//! [`read`] sums a directory of them; [`refusals`] is what a gate refuses:
//! an empty ledger, a line it cannot read, a machine the gate requires that
//! ran no row, and (when asked) any skip at all. [`Skips`] is a job's list of
//! what it cannot run (`ci/skips/`), held both ways: a skip that is not on it
//! is refused, and so is an entry that did not happen. `cargo xtask
//! lanes-ledger` prints the sum and refuses; `cargo xtask ci` refuses a
//! `test` step in which a machine this host serves ran no row, and holds it
//! to the list `WOLF_TEST_SKIPS` names.

use std::collections::BTreeMap;
use std::path::Path;

/// The compiled machines a ledger counts.
pub const MACHINES: [&str; 2] = ["native", "release"];

/// The reference interpreter's name in a ledger.
const LUPIN: &str = "lupin";

/// One test's skips for one need: which, and how often.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    /// The test did nothing without it.
    pub whole: bool,
    /// The first reason given.
    pub why: String,
    /// How many times the test met it.
    pub times: usize,
}

/// `<test binary>::<test>` and the need: how a list names a skip.
pub type Key = (String, String);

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
    /// Tests that did less than their name says, by test and need.
    pub skips: BTreeMap<Key, Skip>,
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

    /// Tests that did nothing.
    pub fn did_nothing(&self) -> usize {
        self.named(true).len()
    }

    /// The tests with a skip of this scope, each with its needs. A test
    /// that did nothing for want of one thing is not listed again for
    /// another it only lost a part to.
    fn named(&self, whole: bool) -> BTreeMap<&str, Vec<(&str, &Skip)>> {
        let mut out: BTreeMap<&str, Vec<(&str, &Skip)>> = BTreeMap::new();
        for ((test, need), skip) in &self.skips {
            out.entry(test).or_default().push((need, skip));
        }
        out.retain(|_, v| v.iter().any(|(_, s)| s.whole) == whole);
        out
    }

    /// The tests [`Summary::named`] gives, one line for each need.
    fn list(&self, whole: bool) -> String {
        let mut s = String::new();
        for (test, needs) in self.named(whole) {
            for (need, skip) in needs {
                let times = match skip.times {
                    1 => String::new(),
                    n => format!(" ({n} times)"),
                };
                s += &format!("    {test}: {need}: {}{times}\n", skip.why);
            }
        }
        s
    }

    /// One ledger file's text, added in.
    pub fn add(&mut self, name: &str, text: &str) {
        self.files += 1;
        let binary = binary_of(name);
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
                ["row", LUPIN, "ran", _, _, _] => {
                    *self.ran.entry(LUPIN.to_string()).or_default() += 1;
                }
                ["skip", scope @ ("whole" | "part"), need, why, test, _] => {
                    let skip = self
                        .skips
                        .entry((format!("{binary}::{test}"), need.to_string()))
                        .or_insert_with(|| Skip {
                            whole: false,
                            why: why.to_string(),
                            times: 0,
                        });
                    skip.whole |= *scope == "whole";
                    skip.times += 1;
                }
                _ => self.malformed.push(format!("{name}:{}: {line}", i + 1)),
            }
        }
    }

    /// The sum: one line a machine, then every test that did nothing and
    /// every test that skipped a part, by name.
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
        let missed: usize = self
            .skips
            .iter()
            .filter(|((_, need), _)| need == LUPIN)
            .map(|(_, skip)| skip.times)
            .sum();
        s += &format!(
            "  {LUPIN:<7} ran {:>5}, skipped {missed:>5}\n",
            self.ran(LUPIN)
        );
        s += &format!("  tests that did nothing: {}\n", self.did_nothing());
        s += &self.list(true);
        s += &format!("  tests that skipped a part: {}\n", self.named(false).len());
        s += &self.list(false);
        if !self.malformed.is_empty() {
            s += &format!("  {} line(s) not read\n", self.malformed.len());
        }
        s
    }
}

/// The test binary a ledger file is from: `spawn_env_lanes` of
/// `spawn_env_lanes-1f0c77c3be0f7a11.4242.tsv` (cargo's hash and the
/// process id taken off).
fn binary_of(file: &str) -> &str {
    let stem = file.split('.').next().unwrap_or(file);
    match stem.rsplit_once('-') {
        Some((name, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            name
        }
        _ => stem,
    }
}

/// What a job says it cannot run: one line for each test and need,
/// `<test binary>::<test> <need> # <why>`. Empty lines and lines that are
/// only a comment are not read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Skips(BTreeMap<Key, usize>);

impl Skips {
    /// The list in `text`; `name` is for the messages. A line with no
    /// reason, or a second one for the same test and need, is an error.
    pub fn parse(name: &str, text: &str) -> Result<Skips, String> {
        let mut list = Skips::default();
        for (i, line) in text.lines().enumerate() {
            let bad = |why: &str| {
                format!(
                    "{name}:{}: {why}: {line:?}; a line is `binary::test need # why`",
                    i + 1
                )
            };
            let (entry, why) = match line.split_once('#') {
                Some((e, w)) => (e.trim(), w.trim()),
                None => (line.trim(), ""),
            };
            if entry.is_empty() {
                continue;
            }
            let words: Vec<&str> = entry.split_whitespace().collect();
            let [test, need] = words[..] else {
                return Err(bad("it does not name one test and one need"));
            };
            if !test.contains("::") {
                return Err(bad("it names no test binary"));
            }
            if why.is_empty() {
                return Err(bad("it gives no reason"));
            }
            let key = (test.to_string(), need.to_string());
            if list.0.insert(key, i + 1).is_some() {
                return Err(bad("it is there twice"));
            }
        }
        Ok(list)
    }

    /// The list in the file `path`.
    pub fn read(path: &Path) -> Result<Skips, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("the list of skips {}: {e}", path.display()))?;
        Skips::parse(&path.display().to_string(), &text)
    }

    /// What differs between the list and what `sum` skipped, both ways.
    pub fn refusals(&self, sum: &Summary) -> Vec<String> {
        let mut why = Vec::new();
        for ((test, need), skip) in &sum.skips {
            if !self.0.contains_key(&(test.clone(), need.clone())) {
                why.push(format!("not listed: {test} {need} # {}", skip.why));
            }
        }
        for ((test, need), line) in &self.0 {
            if !sum.skips.contains_key(&(test.clone(), need.clone())) {
                why.push(format!(
                    "listed on line {line} and did not happen: {test} {need} (it ran, or it is \
                     gone: take the line out)"
                ));
            }
        }
        why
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
        for ((test, need), skip) in &sum.skips {
            why.push(format!("{test} skipped for want of {need}: {}", skip.why));
        }
    }
    why
}

/// `cargo xtask lanes-ledger DIR [--refuse-skips] [--require=native,release|served]
/// [--skips=FILE]`.
pub fn cmd(args: &[String]) -> Result<String, String> {
    let usage = "usage: cargo xtask lanes-ledger DIR [--refuse-skips] \
                 [--require=native,release|served] [--skips=FILE]";
    let mut dir = None;
    let mut skips: Option<Skips> = None;
    let mut refuse_skips = false;
    let mut require: Vec<&str> = Vec::new();
    for a in args {
        if a == "--refuse-skips" {
            refuse_skips = true;
        } else if let Some(file) = a.strip_prefix("--skips=") {
            skips = Some(Skips::read(Path::new(file))?);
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
    let mut why = refusals(&sum, &require, refuse_skips);
    if let Some(list) = &skips {
        why.extend(list.refusals(&sum));
    }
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
