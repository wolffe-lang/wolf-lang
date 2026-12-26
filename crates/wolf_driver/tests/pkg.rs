//! s51 acceptance — the package manager through the driver.
//!
//! - The dogfood: a fixture project depending on a second fixture
//!   package (`path:` source) builds AND runs end-to-end.
//! - The D33 witness: a dependency carrying a build.rs-analog is
//!   refused with E1503 before its content is trusted for anything.
//! - The I13 witness: undeclared `std.net` use fails E1504; the
//!   declared twin builds — with std itself resolved as a `path:`
//!   dependency from the manifest (the s51 acceptance story).
//! - The verbs: `wolf add/rm/update/audit/tree/why` — manifest edits
//!   land whole, the ledger is byte-stable, and a dependency that
//!   acquires a capability fails `wolf audit --ci` BEFORE the ledger
//!   is refreshed.
//! - Integrity: a git dependency pins into `wolf.sum`; a tampered
//!   store tree fails E1506 (skips loudly when `git` is absent).
//!
//! Native codegen is linux/x86-64 in c06; off-target the file
//! compiles away (the refusal tests would run anywhere, but one
//! honest gate beats two).
//!
//! Exit statuses here follow `[conf.exit]` (s169): a static
//! rejection is **2**, not 1 — 1 is what a program that RAN and
//! returned an error out of `main` exits with, and the two were
//! indistinguishable at the process level until the clause ruled.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pkg")
}

/// Copy a fixture tree into a fresh tmp case dir (fixtures stay
/// pristine; builds may drop `.lu-cache`/`wolf.sum` in the copy).
fn stage(case: &str, fixture: &str) -> PathBuf {
    let dest = Path::new(env!("CARGO_TARGET_TMPDIR")).join(case);
    let _ = std::fs::remove_dir_all(&dest);
    copy_tree(&fixtures().join(fixture), &dest);
    dest
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("read fixture dir").flatten() {
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).expect("copy fixture file");
        }
    }
}

/// Run `wolf` with args in `dir`, WOLF_STD scrubbed (fixtures carry
/// their own std when they need one).
fn run_wolf(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(wolf());
    cmd.args(args).current_dir(dir).env_remove("WOLF_STD");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("wolf runs")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Exit 2 from a build = environment (no cc/rt lib): skip loudly,
/// exactly like the other native suites — unless it names an internal
/// compiler error, which fails the test (wolf-lang#471, `lane_exit`).
fn env_skip(out: &Output, what: &str) -> bool {
    if lane_exit::skipped(out, lane_exit::Machine::Native, what) {
        eprintln!("SKIP {what}: {}", stderr(out).trim());
        return true;
    }
    false
}

// ------------------------------------------------------------ dogfood ----

#[test]
fn dogfood_path_dep_builds_and_runs() {
    let dir = stage("pkg_dogfood_run", "dogfood");
    let out = run_wolf(&dir, &["run", "app/main.lu"], &[]);
    if env_skip(&out, "dogfood") {
        return;
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr:\n{}\nstdout:\n{}",
        stderr(&out),
        stdout(&out)
    );
    assert_eq!(stdout(&out), "twist(20) = 41\n");
}

#[test]
fn dogfood_dep_diagnostics_use_pkg_scheme() {
    // D7: a dependency's on-disk location never leaks — break util,
    // and the error's file display is pkg://util/…, not a tmp path.
    let dir = stage("pkg_dogfood_display", "dogfood");
    std::fs::write(
        dir.join("util/util.lu"),
        "pub fn twist(x: int) -> int {\n    2 * x + undefined_name\n}\n",
    )
    .expect("break util");
    let out = run_wolf(&dir, &["build", "app/main.lu"], &[]);
    assert_eq!(out.status.code(), Some(2), "stderr:\n{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("pkg://util/util.lu"), "{err}");
    assert!(
        !err.contains("pkg_dogfood_display"),
        "location leaked:\n{err}"
    );
}

// ---------------------------------------------------------------- D33 ----

#[test]
fn hostile_build_script_dep_is_refused_e1503() {
    let dir = stage("pkg_hostile", "hostile");
    let out = run_wolf(&dir, &["build", "app/main.lu"], &[]);
    assert_eq!(out.status.code(), Some(2), "stderr:\n{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("E1503"), "{err}");
    assert!(err.contains("no build scripts, ever"), "{err}");
    // Refused at the manifest, before the dep's code is in the build.
    assert!(err.contains("E1505"), "the dep entry is named too:\n{err}");
}

// ---------------------------------------------------------------- I13 ----

#[test]
fn undeclared_capability_fails_e1504() {
    let dir = stage("pkg_caps_bad", "caps");
    let out = run_wolf(&dir, &["build", "app/main.lu"], &[]);
    assert_eq!(out.status.code(), Some(2), "stderr:\n{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("E1504"), "{err}");
    assert!(err.contains("`net` capability"), "{err}");
}

#[test]
fn declared_capability_builds_with_std_as_path_dep() {
    // The acceptance story: std by path in the manifest, no
    // --std-root flag, and the program builds and runs.
    let dir = stage("pkg_caps_ok", "caps");
    let out = run_wolf(&dir, &["run", "app-ok/main.lu"], &[]);
    if env_skip(&out, "caps-ok") {
        return;
    }
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert_eq!(stdout(&out), "localhost\n");
}

// -------------------------------------------------------------- verbs ----

/// wolf-lang#175: `wolf add` writes a manifest that the next command,
/// and `wolf add` itself, read back. A dependency directory whose name
/// holds a backslash, a brace or a quote (made here: a Windows checkout
/// cannot hold such names) used to write `path: "../dep\q"`, which the
/// lexer refuses (E0101), and the add rolled back.
#[cfg(unix)]
#[test]
fn add_writes_a_manifest_that_reads_back() {
    for (case, dirname, spelled) in [
        ("pkg_add_backslash", "dep\\q", r#""../dep\\q""#),
        ("pkg_add_brace", "dep{1}", r#""../dep{{1}}""#),
        ("pkg_add_quote", "dep\"q", r#""../dep\"q""#),
        ("pkg_add_hex", "dep\\x", r#""../dep\\x""#),
    ] {
        let dir = stage(case, "dogfood");
        std::fs::rename(dir.join("util"), dir.join(dirname)).expect("rename the dependency");
        let app = dir.join("app");
        std::fs::remove_file(app.join("wolf.pkg")).expect("rm manifest");
        let path = format!("../{dirname}");
        let out = run_wolf(&dir, &["add", "util", "--path", &path, "--dir", "app"], &[]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{dirname}: stderr:\n{}",
            stderr(&out)
        );
        let manifest = std::fs::read_to_string(app.join("wolf.pkg")).expect("manifest exists");
        let want = format!("util: {{ path: {spelled} }}");
        assert!(
            manifest.contains(&want),
            "{dirname}: wants {want}:\n{manifest}"
        );
        let out = run_wolf(&dir, &["run", "app/main.lu"], &[]);
        if env_skip(&out, "add-reads-back") {
            continue;
        }
        assert_eq!(
            out.status.code(),
            Some(0),
            "{dirname}: stderr:\n{}",
            stderr(&out)
        );
        assert_eq!(stdout(&out), "twist(20) = 41\n", "{dirname}");
    }
}

#[cfg(windows)]
#[test]
fn add_writes_a_manifest_that_reads_back() {
    lane_exit::absent(
        lane_exit::Scope::Whole,
        "unix",
        "add-reads-back: a Windows directory name cannot hold a quote, and a backslash \
         is its separator; the wolf_pkg round trip holds the same values on every host",
    );
}

#[test]
fn add_rm_round_trip_with_lockfile() {
    let dir = stage("pkg_add_rm", "dogfood");
    let app = dir.join("app");
    // Start from a manifest-less project: wolf add creates one.
    std::fs::remove_file(app.join("wolf.pkg")).expect("rm manifest");
    let out = run_wolf(
        &dir,
        &["add", "util", "--path", "../util", "--dir", "app"],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    // wolf-lang#222: the status line spells its path the way every
    // diagnostic does — forward slashes on every host (`app/wolf.pkg`,
    // never `app\wolf.pkg`), so one binary has one path spelling.
    assert!(
        stderr(&out).contains("wolf add: created app/wolf.pkg (minimal manifest)"),
        "stderr:\n{}",
        stderr(&out)
    );
    let manifest = std::fs::read_to_string(app.join("wolf.pkg")).expect("manifest exists");
    assert!(
        manifest.contains("util: { path: \"../util\" }"),
        "{manifest}"
    );
    let sum = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger written");
    assert!(sum.contains("util 0.2.0 - caps=-"), "{sum}");
    // Byte-stable: update with nothing changed rewrites identically.
    let out = run_wolf(&dir, &["update", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(app.join("wolf.sum")).expect("ledger"),
        sum
    );
    // And the project builds (the created manifest is real).
    let out = run_wolf(&dir, &["run", "app/main.lu"], &[]);
    if !env_skip(&out, "add-built") {
        assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
        assert_eq!(stdout(&out), "twist(20) = 41\n");
    }
    // rm: the entry leaves the manifest, the ledger empties away.
    let out = run_wolf(&dir, &["rm", "util", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let manifest = std::fs::read_to_string(app.join("wolf.pkg")).expect("manifest");
    assert!(!manifest.contains("util:"), "{manifest}");
    assert!(!app.join("wolf.sum").exists(), "empty ledger file lingers");
    // Adding a duplicate alias is refused.
    let out = run_wolf(
        &dir,
        &["add", "util", "--path", "../util", "--dir", "app"],
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    let out = run_wolf(
        &dir,
        &["add", "util", "--path", "../util", "--dir", "app"],
        &[],
    );
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    assert!(
        stderr(&out).contains("already a dependency"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn audit_tree_and_ci_gate_on_capability_acquisition() {
    let dir = stage("pkg_audit", "dogfood");
    let app = dir.join("app");
    // Record today's world in the ledger.
    let out = run_wolf(&dir, &["update", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    // The tree witness.
    let out = run_wolf(&dir, &["audit", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let tree = stdout(&out);
    assert!(tree.contains("capability tree (I13)"), "{tree}");
    assert!(tree.contains("demo/app 0.1.0 (root) caps=[]"), "{tree}");
    assert!(tree.contains("└── util 0.2.0 caps=[]"), "{tree}");
    assert!(tree.contains("effective: []"), "{tree}");
    // The upgrade demo: util acquires `exec`. The audit surfaces it
    // and --ci refuses — BEFORE any verb rewrites the ledger.
    std::fs::write(
        dir.join("util/wolf.pkg"),
        "pkg {\n    name:    \"demo/util\",\n    version: \"0.3.0\",\n    edition: \"1\",\n\n    capabilities: [exec],\n}\n",
    )
    .expect("upgrade util");
    let out = run_wolf(&dir, &["audit", "--ci", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    // The finding is the verb's DATA, so it rides stdout with the
    // tree and survives a pipe (s157, wolf-lang#157: it used to go to
    // stderr, so `wolf audit | tee report.txt` dropped the one line
    // the report was for).
    let found = stdout(&out);
    assert!(found.contains("ACQUIRES capability `exec`"), "{found}");
    assert!(
        !stderr(&out).contains("ACQUIRES"),
        "the finding belongs on stdout only:\n{}",
        stderr(&out)
    );
    // The ledger did not move.
    let sum = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    assert!(sum.contains("util 0.2.0"), "{sum}");
    // `wolf update` accepts the world and re-records it.
    let out = run_wolf(&dir, &["update", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let sum = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    assert!(sum.contains("util 0.3.0 - caps=exec"), "{sum}");
    let out = run_wolf(&dir, &["audit", "--ci", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
}

#[test]
fn tree_and_why_explain_the_graph() {
    let dir = stage("pkg_why", "dogfood");
    let out = run_wolf(&dir, &["tree", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert!(stdout(&out).contains("util 0.2.0"), "{}", stdout(&out));
    let out = run_wolf(&dir, &["why", "util", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert_eq!(stdout(&out), "demo/app (root) -> util 0.2.0\n");
    let out = run_wolf(&dir, &["why", "ghost", "--dir", "app"], &[]);
    assert_eq!(out.status.code(), Some(1));
}

// ---------------------------------------------------------- integrity ----

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn git_dep_pins_and_tamper_fails_e1506() {
    if !git_available() {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "git",
            "git integrity: no git on PATH",
        );
        return;
    }
    let dir = stage("pkg_git", "dogfood");
    let store = dir.join("store");
    let store_env: &[(&str, &str)] = &[("WOLF_STORE", store.to_str().unwrap())];
    // A local git repo holding the util package, tagged.
    let repo = dir.join("util-repo");
    copy_tree(&dir.join("util"), &repo);
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.org",
                // A fixture commit is never signed: a host whose git
                // signs by default (hasu's) would otherwise wait on a
                // pinentry and fail the test on the host, not the code.
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "--quiet"]);
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "util fixture"]);
    git(&["tag", "v0.2.0"]);
    // A file URL wants forward slashes (RFC 8089) — and a backslash
    // path written into wolf.pkg would not re-lex (\a is no escape);
    // wolf add writing a manifest it cannot re-read is filed as its
    // own hardening row.
    let url = format!("file://{}", repo.display().to_string().replace('\\', "/"));

    // add --git: fetches into the store, pins into wolf.sum.
    let app = dir.join("app");
    std::fs::remove_file(app.join("wolf.pkg")).expect("fresh app");
    let out = run_wolf(
        &dir,
        &[
            "add", "gutil", "--git", &url, "--tag", "v0.2.0", "--dir", "app",
        ],
        store_env,
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let sum = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    assert!(sum.contains("gutil 0.2.0 b3:"), "{sum}");
    // The program builds offline from the store (no re-fetch path).
    std::fs::write(
        app.join("main.lu"),
        "use gutil\n\nfn main() -> !int {\n    let t = gutil.twist(20)\n    print(\"{t}\")\n    0\n}\n",
    )
    .expect("rewrite main");
    let out = run_wolf(&dir, &["run", "app/main.lu"], store_env);
    if !env_skip(&out, "git-built") {
        assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
        assert_eq!(stdout(&out), "41\n");
    }
    // Tamper: edit the store tree under its address. The next build
    // re-derives the hash and refuses with E1506.
    let hash = sum
        .lines()
        .find(|l| l.starts_with("gutil"))
        .and_then(|l| l.split_whitespace().nth(2))
        .expect("hash field")
        .trim_start_matches("b3:");
    let victim = store.join(hash).join("util.lu");
    let mut code = std::fs::read_to_string(&victim).expect("store tree");
    code = code.replace("2 * x + 1", "0 * x");
    std::fs::write(&victim, code).expect("tamper");
    let out = run_wolf(&dir, &["build", "app/main.lu"], store_env);
    assert_eq!(out.status.code(), Some(2), "stderr:\n{}", stderr(&out));
    assert!(stderr(&out).contains("E1506"), "{}", stderr(&out));
}

// ---------------------------------------------------------- s51: vendor ----

/// Run git in `repo` with fixture identity; panic loudly on failure.
fn git_in(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.org",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `wolf vendor` writes a store-mirror the next build PREFERS: with
/// the user store emptied and the git URL gone, the build still runs —
/// and a tampered vendor tree fails E1506 exactly like a tampered
/// store (mirrors are untrusted by construction).
#[test]
fn vendor_builds_offline_and_vendor_tamper_fails_e1506() {
    if !git_available() {
        lane_exit::absent(lane_exit::Scope::Whole, "git", "vendor: no git on PATH");
        return;
    }
    let dir = stage("pkg_vendor", "dogfood");
    let store = dir.join("store");
    let store_env: &[(&str, &str)] = &[("WOLF_STORE", store.to_str().unwrap())];
    let repo = dir.join("util-repo");
    copy_tree(&dir.join("util"), &repo);
    git_in(&repo, &["init", "--quiet"]);
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "--quiet", "-m", "util fixture"]);
    git_in(&repo, &["tag", "v0.2.0"]);
    // A file URL wants forward slashes (RFC 8089) — and a backslash
    // path written into wolf.pkg would not re-lex (\a is no escape);
    // wolf add writing a manifest it cannot re-read is filed as its
    // own hardening row.
    let url = format!("file://{}", repo.display().to_string().replace('\\', "/"));

    let app = dir.join("app");
    std::fs::remove_file(app.join("wolf.pkg")).expect("fresh app");
    let out = run_wolf(
        &dir,
        &[
            "add", "gutil", "--git", &url, "--tag", "v0.2.0", "--dir", "app",
        ],
        store_env,
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    std::fs::write(
        app.join("main.lu"),
        "use gutil\n\nfn main() -> !int {\n    let t = gutil.twist(20)\n    print(\"{t}\")\n    0\n}\n",
    )
    .expect("main");

    // Vendor, then take BOTH the store and the URL away.
    let out = run_wolf(&dir, &["vendor", "--dir", "app"], store_env);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert!(
        app.join("vendor").join("wolf").is_dir(),
        "vendor tree written"
    );
    std::fs::remove_dir_all(&store).expect("empty the store");
    std::fs::remove_dir_all(&repo).expect("unreachable url");
    let out = run_wolf(&dir, &["run", "app/main.lu"], store_env);
    if !env_skip(&out, "vendor-built") {
        assert_eq!(
            out.status.code(),
            Some(0),
            "offline vendor build failed:\n{}",
            stderr(&out)
        );
        assert_eq!(stdout(&out), "41\n");
    }

    // Tamper the vendor tree: the next build re-derives and refuses.
    let sum = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    let hash = sum
        .lines()
        .find(|l| l.starts_with("gutil"))
        .and_then(|l| l.split_whitespace().nth(2))
        .expect("hash field")
        .trim_start_matches("b3:");
    let victim = app.join("vendor").join("wolf").join(hash).join("util.lu");
    let mut code = std::fs::read_to_string(&victim).expect("vendor tree");
    code = code.replace("2 * x + 1", "0 * x");
    std::fs::write(&victim, code).expect("tamper");
    let out = run_wolf(&dir, &["build", "app/main.lu"], store_env);
    assert_eq!(out.status.code(), Some(2), "stderr:\n{}", stderr(&out));
    assert!(stderr(&out).contains("E1506"), "{}", stderr(&out));
}

/// The acceptance diamond: b and c share util@v1 (one node), the app
/// itself holds the v2 major beside it (two entries, two majors
/// coexisting), and the ledger is byte-stable across a re-resolution.
#[test]
fn diamond_with_two_majors_resolves_and_sum_is_byte_stable() {
    if !git_available() {
        lane_exit::absent(lane_exit::Scope::Whole, "git", "diamond: no git on PATH");
        return;
    }
    let dir = stage("pkg_diamond", "dogfood");
    let store = dir.join("store");
    let store_env: &[(&str, &str)] = &[("WOLF_STORE", store.to_str().unwrap())];
    let repo = dir.join("util-repo");
    std::fs::create_dir_all(&repo).expect("repo dir");
    std::fs::write(
        repo.join("wolf.pkg"),
        "pkg {\n    name:    \"acme/util\",\n    version: \"1.0.0\",\n}\n",
    )
    .expect("v1 manifest");
    std::fs::write(
        repo.join("util.lu"),
        "pub fn twist(x: int) -> int {\n    x + 1\n}\n",
    )
    .expect("v1 body");
    git_in(&repo, &["init", "--quiet"]);
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "--quiet", "-m", "v1"]);
    git_in(&repo, &["tag", "v1.0.0"]);
    std::fs::write(
        repo.join("wolf.pkg"),
        "pkg {\n    name:    \"acme/util\",\n    version: \"2.0.0\",\n}\n",
    )
    .expect("v2 manifest");
    std::fs::write(
        repo.join("util.lu"),
        "pub fn twist(x: int) -> int {\n    x + 2\n}\n",
    )
    .expect("v2 body");
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "--quiet", "-m", "v2"]);
    git_in(&repo, &["tag", "v2.0.0"]);
    // A file URL wants forward slashes (RFC 8089) — and a backslash
    // path written into wolf.pkg would not re-lex (\a is no escape);
    // wolf add writing a manifest it cannot re-read is filed as its
    // own hardening row.
    let url = format!("file://{}", repo.display().to_string().replace('\\', "/"));

    let app = dir.join("app");
    std::fs::remove_file(app.join("wolf.pkg")).expect("fresh app");
    std::fs::remove_dir_all(dir.join("util")).expect("fixture util unused");
    for leg in ["b", "c"] {
        let d = app.join(leg);
        std::fs::create_dir_all(&d).expect("leg dir");
        std::fs::write(
            d.join("wolf.pkg"),
            format!(
                "pkg {{\n    name:    \"acme/{leg}\",\n    version: \"0.1.0\",\n\n    deps: {{\n        util: {{ git: \"{url}\", tag: \"v1.0.0\" }},\n    }},\n}}\n"
            ),
        )
        .expect("leg manifest");
        std::fs::write(
            d.join(format!("{leg}.lu")),
            "use util\n\npub fn go(x: int) -> int {\n    util.twist(x)\n}\n",
        )
        .expect("leg body");
    }
    std::fs::write(
        app.join("wolf.pkg"),
        format!(
            "pkg {{\n    name:    \"demo/app\",\n    version: \"0.1.0\",\n\n    deps: {{\n        b:      {{ path: \"b\" }},\n        c:      {{ path: \"c\" }},\n        utilv2: {{ git: \"{url}\", tag: \"v2.0.0\" }},\n    }},\n}}\n"
        ),
    )
    .expect("app manifest");
    std::fs::write(
        app.join("main.lu"),
        "use b\nuse c\nuse utilv2\n\nfn main() -> !int {\n    let one = b.go(10)\n    let two = c.go(20)\n    let three = utilv2.twist(30)\n    print(\"{one} {two} {three}\")\n    0\n}\n",
    )
    .expect("main");

    // `wolf update` fetches + writes the ledger; run twice, compare bytes.
    let out = run_wolf(&dir, &["update", "--dir", "app"], store_env);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let sum1 = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    assert!(sum1.contains("util 1.0.0"), "{sum1}");
    assert!(sum1.contains("utilv2 2.0.0"), "{sum1}");
    let out = run_wolf(&dir, &["update", "--dir", "app"], store_env);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let sum2 = std::fs::read_to_string(app.join("wolf.sum")).expect("ledger");
    assert_eq!(sum1, sum2, "wolf.sum is not byte-stable");

    let out = run_wolf(&dir, &["run", "app/main.lu"], store_env);
    if !env_skip(&out, "diamond-built") {
        assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
        assert_eq!(stdout(&out), "11 21 32\n");
    }
}

// --------------------------------------------------------- s51: publish ----

/// The transparency-log round trip (acceptance + the X7 gate): publish
/// into a static log; a fresh consumer verifies inclusion under the
/// signed head; a tampered tree with the correct name fails loudly;
/// and the SAME client verification passes against a mock-registry
/// layout — dumb files at a different path, which is exactly the c15
/// transport change and nothing else.
#[test]
fn publish_log_round_trip_and_tamper_fails() {
    if !git_available() {
        lane_exit::absent(lane_exit::Scope::Whole, "git", "publish: no git on PATH");
        return;
    }
    let dir = stage("pkg_publish", "dogfood");
    let store = dir.join("store");
    let logd = dir.join("static-log");
    let keyf = dir.join("log.key");
    std::fs::write(&keyf, "ab".repeat(32)).expect("key");

    // The util package publishes: name must be scoped, so rewrite it.
    let util = dir.join("util");
    std::fs::write(
        util.join("wolf.pkg"),
        "pkg {\n    name:    \"acme/util\",\n    version: \"0.2.0\",\n}\n",
    )
    .expect("scoped manifest");
    let out = run_wolf(
        &dir,
        &[
            "publish",
            "--dir",
            "util",
            "--log",
            logd.to_str().unwrap(),
            "--key",
            keyf.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert!(logd.join("log").is_file() && logd.join("log.head").is_file());

    // Append-only: republishing the same version is refused.
    let out = run_wolf(
        &dir,
        &[
            "publish",
            "--dir",
            "util",
            "--log",
            logd.to_str().unwrap(),
            "--key",
            keyf.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("immutable"), "{}", stderr(&out));

    // A fresh consumer fetches the same tree from git and verifies it
    // against the log (WOLF_LOG + WOLF_LOG_KEY).
    let repo = dir.join("util-repo");
    copy_tree(&util, &repo);
    git_in(&repo, &["init", "--quiet"]);
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "--quiet", "-m", "published util"]);
    git_in(&repo, &["tag", "v0.2.0"]);
    // A file URL wants forward slashes (RFC 8089) — and a backslash
    // path written into wolf.pkg would not re-lex (\a is no escape);
    // wolf add writing a manifest it cannot re-read is filed as its
    // own hardening row.
    let url = format!("file://{}", repo.display().to_string().replace('\\', "/"));
    let app = dir.join("app");
    std::fs::remove_file(app.join("wolf.pkg")).expect("fresh app");
    let env: &[(&str, &str)] = &[
        ("WOLF_STORE", store.to_str().unwrap()),
        ("WOLF_LOG", logd.to_str().unwrap()),
        ("WOLF_LOG_KEY", &"ab".repeat(32)),
    ];
    let out = run_wolf(
        &dir,
        &[
            "add", "util", "--git", &url, "--tag", "v0.2.0", "--dir", "app",
        ],
        env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "verified add failed:\n{}",
        stderr(&out)
    );

    // The mock-registry transport: the SAME dumb files at a different
    // path, the SAME client code — verification still passes.
    let mock = dir.join("mock-registry").join("v1").join("acme");
    std::fs::create_dir_all(&mock).expect("mock layout");
    std::fs::copy(logd.join("log"), mock.join("log")).expect("serve log");
    std::fs::copy(logd.join("log.head"), mock.join("log.head")).expect("serve head");
    let out = run_wolf(
        &dir,
        &["update", "--dir", "app"],
        &[
            ("WOLF_STORE", store.to_str().unwrap()),
            ("WOLF_LOG", mock.to_str().unwrap()),
            ("WOLF_LOG_KEY", &"ab".repeat(32)),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "mock-registry verify failed:\n{}",
        stderr(&out)
    );

    // Tamper: same name@version, different bits. Republish under a new
    // patch version whose repo tree differs from what gets tagged —
    // simplest honest tamper: edit the repo AFTER tagging a new
    // version the log never saw matching these bits.
    std::fs::write(
        repo.join("wolf.pkg"),
        "pkg {\n    name:    \"acme/util\",\n    version: \"0.3.0\",\n}\n",
    )
    .expect("bump");
    let mut body = std::fs::read_to_string(repo.join("util.lu")).expect("body");
    body = body.replace("2 * x + 1", "666 * x");
    std::fs::write(repo.join("util.lu"), body).expect("evil body");
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "--quiet", "-m", "evil 0.3.0"]);
    git_in(&repo, &["tag", "v0.3.0"]);
    // Publish an honest 0.3.0 from the ORIGINAL tree (what the author
    // meant to ship): bump the local util manifest only.
    std::fs::write(
        util.join("wolf.pkg"),
        "pkg {\n    name:    \"acme/util\",\n    version: \"0.3.0\",\n}\n",
    )
    .expect("honest bump");
    let out = run_wolf(
        &dir,
        &[
            "publish",
            "--dir",
            "util",
            "--log",
            logd.to_str().unwrap(),
            "--key",
            keyf.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    // The consumer upgrades to 0.3.0 and gets the EVIL tree from git:
    // the log records the honest one — refused, named, nothing written.
    let out = run_wolf(&dir, &["rm", "util", "--dir", "app"], env);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let out = run_wolf(
        &dir,
        &[
            "add", "util", "--git", &url, "--tag", "v0.3.0", "--dir", "app",
        ],
        env,
    );
    assert_eq!(out.status.code(), Some(1), "tampered add passed?!");
    let err = stderr(&out);
    assert!(
        err.contains("not the published bits"),
        "wrong failure:\n{err}"
    );
    assert!(
        !app.join("wolf.sum").exists() || {
            let s = std::fs::read_to_string(app.join("wolf.sum")).unwrap();
            !s.contains("0.3.0")
        }
    );
}

/// `[pkg.manifest.fmt]`: a manifest round-trips through the formatter
/// as an identity — validated with the manifest parser, bytes
/// untouched — and a broken one fails fmt rather than getting mangled
/// through the program grammar.
#[test]
fn manifest_round_trips_through_fmt_as_identity() {
    let dir = stage("pkg_fmt", "dogfood");
    let manifest = dir.join("app").join("wolf.pkg");
    let before = std::fs::read(&manifest).expect("fixture manifest");
    let out = run_wolf(&dir, &["fmt", manifest.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    assert_eq!(
        std::fs::read(&manifest).expect("after"),
        before,
        "fmt rewrote a manifest"
    );
    let out = run_wolf(&dir, &["fmt", "--check", manifest.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(0), "check mode:\n{}", stderr(&out));
    std::fs::write(&manifest, "pkg {\n    deps: 7,\n}\n").expect("break it");
    let out = run_wolf(&dir, &["fmt", manifest.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(1), "broken manifest passed fmt");
    assert!(stderr(&out).contains("E1502"), "{}", stderr(&out));
}
