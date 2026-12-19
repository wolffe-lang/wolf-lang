//! Exercise the real compile gate in a throwaway Git history, including
//! the synthetic merge commit that GitHub tests instead of the PR tip.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

const GVN: &str = "wir/compile/rust/wir_gvn_hits";
const FWD: &str = "wir/compile/rust/wir_forward_hits";

struct Case(PathBuf);

impl Case {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("bench")).unwrap();
        let case = Self(root);
        case.git(&["init", "-q", "-b", "trunk"]);
        case.commit("Base");
        case.git(&["checkout", "-qb", "feature"]);
        case.commit("Project one field");
        case
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.0)
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(&self, title: &str) {
        self.git(&["commit", "-qm", title, "--allow-empty"]);
    }

    fn receipt(&self, expires: &str, rows: &str, reason: &str) {
        let source = self.git(&["rev-parse", "HEAD"]);
        let path = "bench/compile-exceptions.tsv";
        std::fs::write(
            self.0.join(path),
            format!("review\t1478\t{source}\t{expires}\t{reason}\n{rows}\n"),
        )
        .unwrap();
        self.git(&["add", path]);
        self.commit("Review compile shift for #1478");
        self.git(&["checkout", "-q", "trunk"]);
        self.git(&["merge", "-q", "--no-ff", "feature", "-m", "Test merge"]);
    }

    fn run(&self, pr: &str, gate: bool, gvn: u64, forward: u64) -> (bool, String) {
        let head = self.git(&["rev-parse", "HEAD"]);
        for (file, a, b) in [("base.jsonl", 100, 100), ("new.jsonl", gvn, forward)] {
            let mut text = String::new();
            for (metric, value) in [("wir_gvn_hits", a), ("wir_forward_hits", b)] {
                let row = serde_json::json!({"bench":"wir","track":"compile","lang":"rust","metric":metric,"value":value,"unit":"hits","commit":&head[..7]});
                text.push_str(&row.to_string());
                text.push('\n');
            }
            std::fs::write(self.0.join(file), text).unwrap();
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xtask"));
        cmd.current_dir(&self.0)
            .args(["bench", "diff", "base.jsonl", "new.jsonl", "--gate"]);
        if gate {
            cmd.arg("--reviewed");
        }
        if pr == "push" {
            cmd.env("GITHUB_EVENT_NAME", "push")
                .env("GITHUB_REF", "refs/heads/trunk");
        } else {
            cmd.env("GITHUB_EVENT_NAME", "pull_request")
                .env("GITHUB_REF", format!("refs/pull/{pr}/merge"));
        }
        let out = cmd.env("GITHUB_SHA", head).output().unwrap();
        (out.status.success(), String::from_utf8(out.stderr).unwrap())
    }
}

fn shifted() -> String {
    format!("decrease\t{GVN}\t100\t90")
}

#[test]
fn reviewed_pair_applies_only_to_the_bound_pr_and_commit() {
    let c = Case::new("review_pair");
    c.receipt(
        "2099-01-01",
        &format!("{}\ndecrease\t{FWD}\t100\t84", shifted()),
        "Two redundant reads disappeared",
    );
    let (ok, log) = c.run("1478", true, 90, 84);
    assert!(
        ok && log.matches("EXCEPTION APPLIED").count() == 2
            && log.contains(GVN)
            && log.contains(FWD),
        "{log}"
    );
    assert!(!c.run("1478", false, 90, 84).0);
    assert!(!c.run("1479", true, 90, 84).0);
    assert!(!c.run("1478", true, 89, 84).0);
    c.git(&["checkout", "-q", "feature"]);
    assert!(c.run("push", true, 90, 84).0);
    c.commit("Another change");
    assert!(!c.run("push", true, 90, 84).0);
}

#[test]
fn expired_review_names_the_counter_and_fails() {
    let c = Case::new("review_expired");
    c.receipt("2001-01-01", &shifted(), "Earlier measurement");
    let (ok, log) = c.run("1478", true, 90, 100);
    assert!(!ok && log.contains("expired") && log.contains(GVN), "{log}");
    assert!(c.run("1478", false, 100, 100).0);
}

#[test]
fn unmatched_review_fails_even_on_an_unchanged_sample() {
    let c = Case::new("review_unused");
    c.receipt("2099-01-01", &shifted(), "Fewer field reads");
    let (ok, log) = c.run("1478", true, 100, 100);
    assert!(
        !ok && log.contains("unmatched") && log.contains(GVN),
        "{log}"
    );
    let (ok, log) = c.run("1478", true, 90, 80);
    assert!(
        !ok && log.contains(FWD) && log.contains("1 significant regression"),
        "{log}"
    );
}

#[test]
fn a_review_is_one_exact_counter_per_row() {
    let c = Case::new("review_wide");
    c.receipt(
        "2099-01-01",
        "decrease\twir/compile/rust/*_hits\t100\t90",
        "Not a counter",
    );
    let (ok, log) = c.run("1478", true, 90, 90);
    assert!(!ok && log.contains("not one exact counter"), "{log}");
    assert!(c.run("1478", false, 100, 100).0);
}

#[test]
fn malformed_reviews_fail_closed() {
    for (name, day, rows, reason) in [
        ("bad_day", "2099-02-29", shifted(), "Invalid date"),
        ("no_reason", "2099-01-01", shifted(), " "),
        (
            "bad_direction",
            "2099-01-01",
            shifted().replace("decrease", "either"),
            "Both ways",
        ),
        (
            "duplicate",
            "2099-01-01",
            format!("{}\n{}", shifted(), shifted()),
            "Duplicate row",
        ),
        (
            "bad_bound",
            "2099-01-01",
            shifted().replace("100", "-1"),
            "Negative",
        ),
    ] {
        let c = Case::new(name);
        c.receipt(day, &rows, reason);
        let (ok, log) = c.run("1478", true, 90, 100);
        assert!(!ok && log.contains("invalid review"), "{name}: {log}");
        assert!(c.run("1478", false, 100, 100).0);
    }
}
