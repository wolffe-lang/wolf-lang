//! A bounded resolver, a numeric multi-address dial and absolute-end byte
//! waits (`[os.net.resolve]`, `[os.net.connect.addrs]`, `[os.net.io.until]`).
//!
//! ```text
//! net_resolve(name, within_ms) / net_resolve_until(name, until_ms)
//!     -> List[str] ! {invalid, not_found, timeout, io}
//! net_connect_addrs_within(addrs, port, within_ms) / net_connect_addrs_until(addrs, port, until_ms)
//!     -> int ! {invalid, refused, unreachable, timeout, unsupported, io}
//! net_read_bytes_until(fd, max, until_ms) -> List[byte] ! {closed, timeout, io}
//! net_write_bytes_until(fd, data, until_ms) -> () ! {closed, invalid, timeout, io}
//! ```
//!
//! Each test is one named row, run on the checked machine, native and
//! release with one verdict and stdout. No row resolves a name or dials off
//! loopback: names reach the resolver only in the container leg, which
//! supplies its own hosts file and resolver configuration. The existing
//! callers' shapes (`connect_legacy_den_lobo`, `deadline_legacy_den_lobo`)
//! replay unchanged before and after.
//!
//! Every skip prints one `SKIP:` line per machine and every row prints
//! `RAN <row> on N of 3 machines`, on stderr past the harness's capture, so
//! a record counts them; a row no machine ran fails. lupin has none of these
//! builtins and is not a machine here.
mod lane_exit;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const MACHINES: [&str; 3] = ["--checked", "--native", "--release"];

/// Far past any honest run (the slowest row waits about 2 s), far short of
/// a dial or a read that waits without a bound.
const LIMIT: Duration = Duration::from_secs(60);

fn loud(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// A fixture of this file's own as `main.lu` in a scratch directory, every
/// `(from, to)` replaced once.
fn stage(name: &str, edits: &[(&str, &str)]) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/net_resolve")
        .join(format!("{name}.lu"));
    let mut body = std::fs::read_to_string(&src).expect("read the fixture");
    for (from, to) in edits {
        assert!(body.contains(from), "fixture anchor missing: {from}");
        body = body.replace(from, to);
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("net_resolve")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let entry = dir.join("main.lu");
    std::fs::write(&entry, body).expect("write the fixture");
    entry
}

fn finish(mut child: Child) -> (Option<Output>, Duration) {
    let t0 = Instant::now();
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if t0.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            return (None, t0.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().expect("wait");
    let elapsed = t0.elapsed();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_end(&mut stdout);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_end(&mut stderr);
    }
    (
        Some(Output {
            status,
            stdout,
            stderr,
        }),
        elapsed,
    )
}

fn conform(entry: &Path, machine: &str) -> Result<Option<serde_json::Value>, String> {
    let child = Command::new(env!("CARGO_BIN_EXE_wolf"))
        .args(["conform-run", "--json", machine])
        .arg(entry)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run wolf");
    let what = format!("{machine} {}", entry.display());
    let (out, elapsed) = finish(child);
    let Some(out) = out else {
        return Err(format!("{what}: no answer in {elapsed:?} (a stall)"));
    };
    if machine != "--checked" && lane_exit::environment_refusal(&out, machine) {
        assert!(
            std::env::var_os("WOLF_TEST_NATIVE_REQUIRE").is_none(),
            "required {machine} unavailable: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        loud(&format!(
            "SKIP: {what}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
        return Ok(None);
    }
    if !out.status.success() {
        return Err(format!(
            "{what}: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map(Some)
        .map_err(|e| format!("{what}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
}

/// `verdict` and `stdout` from every machine; each runs before the verdict,
/// so a red run reports each one's answer (`REPORT` lines).
fn answers(row: &str, entry: &Path, verdict: &str, stdout: &str) {
    let mut wrong = Vec::new();
    let mut ran = 0;
    for machine in MACHINES {
        match conform(entry, machine) {
            Err(why) => {
                eprintln!("REPORT {row} {why}");
                wrong.push(why);
            }
            Ok(None) => {}
            Ok(Some(rec)) => {
                ran += 1;
                eprintln!(
                    "REPORT {row} {machine}: {} {} {}",
                    rec["verdict"], rec["stdout_inline"], rec["diagnostics"]
                );
                if rec["verdict"] != verdict || rec["stdout_inline"] != stdout {
                    wrong.push(format!("{machine}: {rec}"));
                }
            }
        }
    }
    loud(&format!(
        "RAN {row} on {ran} of {} machines",
        MACHINES.len()
    ));
    assert!(wrong.is_empty(), "{row}: {}", wrong.join("\n"));
    assert!(ran > 0, "no machine ran {row}");
}

#[test]
fn resolve_literals_no_query() {
    answers(
        "resolve-literals-no-query",
        &stage("literals", &[]),
        "exit(0)",
        "v4 ok 127.0.0.1\nv6 ok ::1\nempty invalid\nbracket invalid\nscoped invalid\n\
         port invalid\nnul invalid\nlong invalid\nzero invalid\nnegative invalid\n\
         until-ok ok 127.0.0.1\nuntil-expired timeout\nuntil-invalid-first invalid\n",
    );
}

#[test]
fn connect_address_validation() {
    answers(
        "connect-address-validation",
        &stage("dial_validation", &[]),
        "exit(0)",
        "empty invalid\nport-zero invalid\nport-high invalid\nname invalid\nbracket invalid\n\
         scoped invalid\nported invalid\nmixed invalid\nnul invalid\nblank invalid\n\
         zero invalid\nuntil-invalid-first invalid\nquiet true\nok ok\nuntil-ok ok\n\
         until-expired timeout\nquiet-after true\n",
    );
}

#[test]
fn connect_refused_name() {
    answers(
        "connect-refused-name",
        &stage("refused", &[]),
        "exit(0)",
        "one refused\ntwo refused\nuntil refused\n",
    );
}

/// The refusing first address: linux routes all of 127/8 to loopback, so
/// 127.0.0.2 refuses; macOS configures 127.0.0.1 alone, and ::1 refuses.
#[cfg(unix)]
#[test]
fn connect_budget_shared() {
    let second = if cfg!(target_os = "linux") {
        "127.0.0.2"
    } else {
        "::1"
    };
    answers(
        "connect-budget-shared",
        &stage("budget_shared", &[("@SECOND@", second)]),
        "exit(0)",
        "full true answer -1 bounded true\n",
    );
}

#[test]
fn deadline_clock_domain() {
    answers(
        "deadline-clock-domain",
        &stage("clock_domain", &[]),
        "exit(0)",
        "answer timeout no-earlier true bounded true\n",
    );
}

#[test]
fn deadline_already_expired() {
    answers(
        "deadline-already-expired",
        &stage("already_expired", &[]),
        "exit(0)",
        "read timeout\nkept 3\nwrite timeout\nsent 0\nresolve timeout\ndial -1 quiet true\n",
    );
}

#[test]
fn deadline_read_write_sequence() {
    answers(
        "deadline-read-write-sequence",
        &stage("read_write_sequence", &[]),
        "exit(0)",
        "before ok/ok1 ok/ok1 ok/ok1\nafter timeout timeout\n",
    );
}

#[test]
fn deadline_write_timeout_typed() {
    answers(
        "deadline-write-timeout-typed",
        &stage("write_timeout_typed", &[]),
        "exit(0)",
        "answer timeout bounded true\n",
    );
}

#[test]
fn deadline_relative_budget_compose() {
    answers(
        "deadline-relative-budget-compose",
        &stage("relative_budget_compose", &[]),
        "exit(0)",
        "budget-wins timeout true\nend-wins timeout true\nbudget-kept timeout 0 true\n",
    );
}

#[test]
fn connect_legacy_den_lobo() {
    answers(
        "connect-legacy-den-lobo",
        &stage("legacy_connect", &[]),
        "exit(0)",
        "open 200 true ok invalid\nclosed 502 false refused\n",
    );
}

#[test]
fn deadline_legacy_den_lobo() {
    answers(
        "deadline-legacy-den-lobo",
        &stage("legacy_deadline", &[]),
        "exit(0)",
        "bytes 0 3\ntext howl\nsilent 1 0\nended 0 0\n",
    );
}
