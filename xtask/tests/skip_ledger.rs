//! wolf-lang#1568: a driver test that was skipped is told apart from one
//! that passed. These rows hold `cargo xtask lanes-ledger`, the reader of
//! what the tests wrote (`WOLF_TEST_LEDGER`): it names every test that did
//! nothing, and holds a run to its list of skips (`--skips=FILE`) both
//! ways. An unlisted skip fails, and so does a listed one that did not
//! happen. The writer is held by `wolf_driver`'s `skip_lanes.rs`.

use std::path::PathBuf;
use xtask::lanes_ledger::cmd;

/// One process's ledger with nothing skipped.
const RAN: &str = "runtime\tcurrent\t-\t/t/debug/libwolf_rt.a\n\
                   row\tnative\tran\t-\tt1\twolf --native\n\
                   row\trelease\tran\t-\tt1\twolf --release\n\
                   row\tlupin\tran\t-\tt1\tt.rs:7\n";

/// A test that did nothing, and one that skipped a part.
const SKIPPED: &str = "row\tnative\tran\t-\tt1\twolf --native\n\
     skip\twhole\tlupin\tno sibling interpreter\tthe_oracle_agrees\tt.rs:9\n\
     skip\tpart\tstrace\tno strace on PATH\tthe_calls_are_counted\tt.rs:21\n\
     skip\tpart\tstrace\tno strace on PATH\tthe_calls_are_counted\tt.rs:30\n";

fn ledger(name: &str, text: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("skip-ledger-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gate_lanes-0123456789abcdef.4242.tsv"), text).unwrap();
    dir
}

/// The command on that ledger, held to `list` when there is one.
fn read(name: &str, text: &str, list: Option<&str>) -> Result<String, String> {
    let dir = ledger(name, text);
    let mut args = vec![dir.display().to_string()];
    if let Some(list) = list {
        let file = dir.join("skips.txt");
        std::fs::write(&file, list).unwrap();
        args.push(format!("--skips={}", file.display()));
    }
    cmd(&args)
}

const LISTED: &str = "# what this job cannot run\n\
     gate_lanes::the_oracle_agrees lupin    # this host has no interpreter\n\
     \n\
     gate_lanes::the_calls_are_counted strace # Linux only\n";

#[test]
fn a_test_that_did_nothing_is_named_with_its_reason() {
    let r = read("named", SKIPPED, None).expect("skips are reported, not refused");
    assert!(r.contains("tests that did nothing: 1\n"), "{r}");
    assert!(
        r.contains("gate_lanes::the_oracle_agrees: lupin: no sibling interpreter"),
        "{r}"
    );
    assert!(r.contains("tests that skipped a part: 1\n"), "{r}");
    assert!(
        r.contains("gate_lanes::the_calls_are_counted: strace: no strace on PATH (2 times)"),
        "{r}"
    );
}

#[test]
fn a_run_that_skipped_nothing_says_so() {
    let r = read("nothing", RAN, Some("")).expect("nothing was skipped, nothing is listed");
    assert!(r.contains("lupin   ran     1, skipped     0"), "{r}");
    assert!(r.contains("tests that did nothing: 0\n"), "{r}");
}

#[test]
fn a_run_that_did_what_its_list_says_passes() {
    let r = read("listed", SKIPPED, Some(LISTED));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn an_unlisted_skip_is_refused_by_name() {
    let one = LISTED.lines().take(2).collect::<Vec<_>>().join("\n");
    let e = read("unlisted", SKIPPED, Some(&one)).unwrap_err();
    assert!(
        e.contains("not listed: gate_lanes::the_calls_are_counted strace"),
        "{e}"
    );
    assert!(!e.contains("not listed: gate_lanes::the_oracle"), "{e}");
}

/// The same test skipped for another need than the listed one is unlisted.
#[test]
fn a_list_entry_is_for_one_need() {
    let other = LISTED.replace("strace #", "gdb #");
    let e = read("other-need", SKIPPED, Some(&other)).unwrap_err();
    assert!(
        e.contains("not listed: gate_lanes::the_calls_are_counted strace"),
        "{e}"
    );
    assert!(
        e.contains("did not happen: gate_lanes::the_calls_are_counted gdb"),
        "{e}"
    );
}

#[test]
fn a_listed_skip_that_did_not_happen_is_refused() {
    let e = read("stale", RAN, Some(LISTED)).unwrap_err();
    assert!(
        e.contains("did not happen: gate_lanes::the_oracle_agrees lupin"),
        "{e}"
    );
}

#[test]
fn a_list_line_with_no_reason_or_no_need_is_refused() {
    for bad in [
        "gate_lanes::the_oracle_agrees lupin\n",
        "gate_lanes::the_oracle_agrees lupin #\n",
        "gate_lanes::the_oracle_agrees # no interpreter\n",
        "the_oracle_agrees lupin # no test binary named\n",
        "gate_lanes::a lupin # once\ngate_lanes::a lupin # twice\n",
    ] {
        let e = read("bad-list", RAN, Some(bad)).unwrap_err();
        assert!(e.contains("skips.txt:"), "{bad:?}: {e}");
    }
    let e = cmd(&[
        ledger("no-list", RAN).display().to_string(),
        "--skips=/no/such/list".into(),
    ])
    .unwrap_err();
    assert!(e.contains("/no/such/list"), "{e}");
}

/// `--refuse-skips` refuses these skips too: a run that may skip nothing.
#[test]
fn refuse_skips_refuses_every_skip() {
    let dir = ledger("refuse", SKIPPED).display().to_string();
    let e = cmd(&[dir, "--refuse-skips".into()]).unwrap_err();
    assert!(!e.contains("neither"), "the lines are read as skips: {e}");
    assert!(e.contains("the_oracle_agrees"), "{e}");
    assert!(e.contains("the_calls_are_counted"), "{e}");
}

/// A `skip` line that is short, or has a scope of its own, is not read as
/// a skip and not dropped either.
#[test]
fn a_skip_line_of_another_shape_is_refused() {
    let good = read("shape-good", SKIPPED, None);
    assert!(good.is_ok(), "{good:?}");
    for bad in ["skip\twhole\tlupin\tr\tt\n", "skip\tmost\tlupin\tr\tt\tw\n"] {
        let e = read("shape", bad, None).unwrap_err();
        assert!(e.contains("neither"), "{bad:?}: {e}");
    }
}
