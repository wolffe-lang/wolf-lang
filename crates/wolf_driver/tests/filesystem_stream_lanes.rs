//! Prediction: bounded directory cursors keep the opened directory after a
//! rename; descriptor times follow the inode; exact opens neither widen rights
//! nor truncate early; no-replace rename preserves an existing destination.
//! Each witness must first fail on a compiler without the new builtins. The
//! execution backends are selected explicitly; a compile error is never a skip.

mod lane_exit;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(cmd: &mut Command, dir: &Path) -> Output {
    cmd.current_dir(dir)
        .env("SHELL", "/bin/sh")
        .env("HOME", dir.join("home"))
        .output()
        .expect("run test process")
}

fn witness(name: &str, source: &str, setup: impl Fn(&Path)) {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("filesystem_stream")
        .join(name);
    if base.exists() {
        std::fs::remove_dir_all(&base).unwrap();
    }
    let lanes = std::env::var("WOLF_FILESYSTEM_STREAM_TIERS").unwrap_or_else(|_| {
        if cfg!(windows) {
            "native,checked".into()
        } else {
            "native,release,checked".into()
        }
    });
    for lane in lanes.split(',') {
        let dir = base.join(lane);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        setup(&dir);
        let entry = dir.join("main.lu");
        std::fs::write(&entry, source).unwrap();
        assert!(
            matches!(lane, "native" | "release" | "checked"),
            "unknown tier {lane}"
        );
        let wolf = lane_exit::wolf();
        let out = if lane == "checked" {
            run(
                Command::new(wolf)
                    .args(["conform-run", "--json", "--checked"])
                    .arg(&entry),
                &dir,
            )
        } else {
            let binary = dir.join(format!("probe-{lane}{}", std::env::consts::EXE_SUFFIX));
            let mut build = Command::new(wolf);
            build
                .arg("build")
                .arg(&entry)
                .arg("--no-cache")
                .arg("-o")
                .arg(&binary);
            if lane == "release" {
                build.arg("--release");
            }
            let built = run(&mut build, &dir);
            assert!(
                built.status.success(),
                "FAIL {name} tier={lane} compile\n{}",
                String::from_utf8_lossy(&built.stderr)
            );
            run(&mut Command::new(binary), &dir)
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let pass = if lane == "checked" {
            let record = stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .next_back()
                .unwrap_or_else(|| {
                    panic!("FAIL {name} tier={lane} missing record\n{stdout}\n{stderr}")
                });
            record["verdict"] == "exit(0)"
                || (record["verdict"] == "exit" && record["exit_code"] == 0)
        } else {
            out.status.success()
        };
        assert!(pass, "FAIL {name} tier={lane}\n{stdout}\n{stderr}");
        let lines = if lane == "checked" {
            stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .next_back()
                .and_then(|v| v["stdout_inline"].as_str().map(str::to_owned))
                .unwrap_or_default()
        } else {
            stdout.to_string()
        };
        for line in lines.lines().filter(|line| line.starts_with("PASS ")) {
            eprintln!("{line} tier={lane}");
        }
        if lines.lines().any(|line| line.starts_with("SKIP ")) {
            lane_exit::absent(
                lane_exit::Scope::Part,
                "construct",
                &format!("{name} reason=backend-declines-positive-cases tier={lane}"),
            );
        } else {
            eprintln!("PASS {name} tier={lane}");
        }
    }
}

#[test]
fn directory_stream_held_directory_after_rename() {
    witness(
        "directory-stream-held-directory-after-rename",
        r#"
fn at_end(cursor: int) -> !bool {
    fs_dir_stream_next(cursor) else |e| { return match e { eof => true, _ => false } }
    false
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_dir_stream_open("tree") else |e| { return match e { unsupported => 0, _ => 1 } }
        return 2
    }
    let cursor = fs_dir_stream_open("tree")?
    fs_rename("tree", "held")?
    fs_create_dir("tree")?
    fs_write_text("tree/replacement", "wrong")?
    let (name, info) = fs_dir_stream_next(cursor)?
    if name.len != 5 || name[0] as int != 99 || info.len != 20 || info[1] != 4 { return 1 }
    if !at_end(cursor)? { return 2 }
    fs_write_text("held/later", "new")?
    if !at_end(cursor)? { return 3 }
    fs_dir_stream_close(cursor)?
    fs_dir_stream_close(cursor) else |e| { return match e { invalid => 0, _ => 4 } }
    5
}
"#,
        |d| {
            std::fs::create_dir(d.join("tree")).unwrap();
            std::fs::write(d.join("tree/child"), b"held").unwrap();
        },
    );
}

#[test]
fn file_times_explicit_nanoseconds() {
    witness(
        "file-times-explicit-nanoseconds",
        r#"
fn main() -> !int {
    let f = fs_open("file")?
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_set_times_fd(f, 1234567890, 123456789, 1500000000, 987654321) else |e| {
            fs_close(f)?
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    fs_rename("file", "held")?
    fs_write_text("file", "replacement")?
    fs_set_times_fd(f, 1234567890, 123456789, 1500000000, 987654321)?
    let info = fs_fstat_record(f)?
    fs_close(f)?
    if info[14] != 1500000000 || info[15] != 987654321 { return 1 }
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"original").unwrap();
        },
    );
}

#[test]
fn regular_open_no_truncate_tail() {
    witness(
        "regular-open-no-truncate-tail",
        r#"
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_open_regular("file", false, true, false, false, false, false, false, 384) else |e| {
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    let f = fs_open_regular("file", false, true, false, false, false, false, false, 384)?
    fs_write(f, "x")?
    fs_close(f)?
    if fs_read_text("file")? != "xong tail" { return 1 }
    let r = fs_open_regular("new", true, false, true, false, false, true, false, 384)?
    fs_close(r)?
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"long tail").unwrap();
        },
    );
}

#[test]
fn regular_open_boolean_table() {
    let mut source = String::from("fn main() -> !int {\n");
    let mut accepted = 0;
    for mask in 0u8..128 {
        let b: Vec<bool> = (0..7).map(|i| mask & (1 << i) != 0).collect();
        let valid = (b[0] || b[1]) && (!b[3] || b[1]) && (!b[4] || b[1]) && (!b[5] || b[2]);
        accepted += usize::from(valid);
        let options = b.iter().map(bool::to_string).collect::<Vec<_>>().join(", ");
        let expected = if !valid {
            "invalid"
        } else if b[5] {
            "exists"
        } else {
            "ok"
        };
        source.push_str(&format!(r#"
    var row{mask} = "ok"
    let f{mask} = fs_open_regular("file", {options}, 384) else |e| {{
        row{mask} = match e {{ invalid => "invalid", exists => "exists", unsupported => "unsupported", _ => "other" }}
        0 - 1
    }}
    if f{mask} >= 0 {{ fs_close(f{mask})? }}
    if row{mask} != "{expected}" && !(row{mask} == "unsupported" && {valid} && (os_name() == "windows" || os_name() == "freebsd")) {{ return 1 }}
"#));
    }
    assert_eq!(accepted, 54);
    source.push_str("    0\n}\n");
    witness("regular-open-boolean-table", &source, |d| {
        std::fs::write(d.join("file"), b"data").unwrap();
    });
}

#[test]
fn regular_open_write_only_no_read() {
    witness(
        "regular-open-write-only-no-read",
        r#"
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" {
        fs_open_regular("file", false, true, false, false, false, false, false, 384) else |e| {
            return match e { unsupported => 0, _ => 1 }
        }
        return 2
    }
    let f = fs_open_regular("file", false, true, false, false, false, false, false, 384)?
    fs_write(f, "x")?
    fs_close(f)?
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"data").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(d.join("file"), std::fs::Permissions::from_mode(0o200))
                    .unwrap();
                assert!(
                    std::fs::read(d.join("file")).is_err(),
                    "REFUSED write-only control can still read; use an ordinary account"
                );
            }
        },
    );
}

#[test]
fn rename_no_replace_existing_file() {
    witness(
        "rename-no-replace-existing-file",
        r#"
fn main() -> !int {
    var refused = false
    fs_rename_noreplace("from", "to") else |e| {
        refused = match e {
            exists => true,
            unsupported => os_name() == "pax" || os_name() == "windows" || os_name() == "freebsd",
            _ => false,
        }
    }
    if !refused { return 1 }
    if fs_read_text("from")? != "source" || fs_read_text("to")? != "destination" { return 2 }
    0
}
"#,
        |d| {
            std::fs::write(d.join("from"), b"source").unwrap();
            std::fs::write(d.join("to"), b"destination").unwrap();
        },
    );
}

#[test]
fn file_times_keep_range_offset_and_held_inode() {
    witness(
        "file-times-keep-range-offset-and-held-inode",
        r#"
fn check(ok: bool, row: str) {
    if !ok { print("FAIL {row}"); os_exit(1) }
    print("PASS {row}")
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" { print("SKIP positive-filesystem-cases reason=backend-declines"); return 0 }
    let f = fs_open("file")?
    fs_seek(f, 2, 0)?
    fs_rename("file", "held")?
    fs_write_text("file", "replacement")?
    fs_set_times("file", 1500000000, 0, 1500000000, 0, true)?
    fs_set_times_fd(f, 1234567890, 123456789, 1500000001, 987654321)?
    let before = fs_fstat_record(f)?
    var invalid_time = false
    fs_set_times_fd(f, 1, 0, 2, 1000000000) else |e| {
        invalid_time = match e { invalid => os_error() == 0, _ => false }
    }
    let unchanged = fs_fstat_record(f)?
    check(invalid_time && unchanged[12] == before[12] && unchanged[13] == before[13] && unchanged[14] == before[14] && unchanged[15] == before[15], "file-times-invalid-no-mutation")
    fs_set_times_fd(f, 0, -2, 1500000002, 111222333)?
    let one = fs_fstat_record(f)?
    check(one[12] == before[12] && one[13] == before[13] && one[14] == 1500000002 && one[15] == 111222333, "file-times-keep-one")
    fs_set_times_fd(f, 0, -2, 0, -2)?
    let both = fs_fstat_record(f)?
    check(both[12] == one[12] && both[13] == one[13] && both[14] == one[14] && both[15] == one[15], "file-times-keep-both")
    fs_set_times_fd(f, 0 - 1, 123, 0 - 2, 456)?
    let negative = fs_fstat_record(f)?
    check(negative[12] == 0 - 1 && negative[13] == 123 && negative[14] == 0 - 2 && negative[15] == 456, "file-times-negative-seconds")
    check(fs_tell(f)? == 2, "file-times-data-offset-unchanged")
    let named = fs_stat("file")?
    check(named[14] == 1500000000 && named[10] != negative[10], "file-times-held-inode-after-rename-and-unlink")
    fs_remove("held")?
    fs_set_times_fd(f, 1234567891, 1, 1500000003, 3)?
    let unlinked = fs_fstat_record(f)?
    check(unlinked[14] == 1500000003 && unlinked[15] == 3, "file-times-read-only-owner")
    fs_close(f)?
    var forged = false
    fs_set_times_fd(f, 0, -1, 0, -2) else |e| { forged = match e { io => os_error() == 0, _ => false } }
    check(forged, "file-times-forged-handle-io")
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"original").unwrap();
        },
    );
}

#[test]
fn regular_open_truncate_append_and_nofollow() {
    witness(
        "regular-open-truncate-append-and-nofollow",
        r#"
fn check(ok: bool, row: str) {
    if !ok { print("FAIL {row}"); os_exit(1) }
    print("PASS {row}")
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" { print("SKIP positive-filesystem-cases reason=backend-declines"); return 0 }
    let f = fs_open_regular("file", false, true, false, true, true, false, false, 384)?
    let truncated = fs_fstat_record(f)?
    check(truncated[1] == 0, "regular-open-truncate-held-inode")
    fs_write(f, "a")?
    fs_seek(f, 0, 0)?
    fs_write(f, "b")?
    fs_close(f)?
    check(fs_read_text("file")? == "ab", "regular-open-append-after-seek")
    var no_create = false
    fs_open_regular("absent", true, false, false, false, false, false, false, 384) else |e| {
        no_create = match e { not_found => true, _ => false }
        0 - 1
    }
    check(no_create && !fs_exists("absent"), "regular-open-read-only-no-create")
    var symlink = false
    fs_open_regular("link", true, false, false, false, false, false, true, 384) else |e| {
        symlink = match e { invalid => os_error() != 0, _ => false }
        0 - 1
    }
    check(symlink, "regular-open-final-nofollow-and-middle-link")
    var existing = false
    fs_open_regular("dangling", false, true, true, false, false, true, true, 384) else |e| {
        existing = match e { exists => true, _ => false }
        0 - 1
    }
    let dangling = fs_lstat("dangling")?
    check(existing && dangling[0] == 3, "regular-open-exclusive-dangling-link")
    var directory = false
    fs_open_regular("directory", true, false, false, false, false, false, false, 384) else |e| {
        directory = match e { invalid => os_error() == 0, _ => false }
        0 - 1
    }
    check(directory, "regular-open-nonregular-rejected")
    0
}
"#,
        |d| {
            std::fs::write(d.join("file"), b"long tail").unwrap();
            std::fs::create_dir(d.join("directory")).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink("file", d.join("link")).unwrap();
                std::os::unix::fs::symlink("missing", d.join("dangling")).unwrap();
            }
        },
    );
}

#[test]
fn rename_no_replace_self_entry() {
    witness(
        "rename-no-replace-self-entry",
        r#"
fn refused(from: str, to: str) -> !bool {
    fs_rename_noreplace(from, to) else |e| {
        return match e {
            exists => if os_name() == "macos" { os_error() == 0 } else { os_error() != 0 },
            _ => false,
        }
    }
    false
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" || os_name() == "pax" { print("SKIP positive-filesystem-cases reason=backend-declines-rename"); return 0 }
    let before = fs_lstat("from")?
    let same = refused("from", "from")? && refused("from", "./from")? && refused("from", "d/../from")? && refused("./from", "d/../from")? && refused("dir", "./dir")? && refused("link", "./link")?
    var missing = false
    fs_rename_noreplace("missing", "d/../missing") else |e| {
        missing = match e { not_found => os_error() != 0, _ => false }
    }
    let after = fs_lstat("from")?
    let link = fs_lstat("link")?
    if !same || !missing || before[9] != after[9] || before[10] != after[10] || fs_read_text("from")? != "source" || !fs_is_dir("dir") || link[0] != 3 {
        print("FAIL rename-no-replace-self-entry")
        return 1
    }
    print("PASS rename-no-replace-self-entry")
    0
}
"#,
        |d| {
            std::fs::write(d.join("from"), b"source").unwrap();
            std::fs::create_dir(d.join("d")).unwrap();
            std::fs::create_dir(d.join("dir")).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink("missing-target", d.join("link")).unwrap();
        },
    );
}

#[test]
fn rename_no_replace_names_links_and_topology() {
    witness(
        "rename-no-replace-names-links-and-topology",
        r#"
fn check(ok: bool, row: str) {
    if !ok { print("FAIL {row}"); os_exit(1) }
    print("PASS {row}")
}
fn exists(from: str, to: str) -> !bool {
    fs_rename_noreplace(from, to) else |e| { return match e { exists => true, _ => false } }
    false
}
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" || os_name() == "pax" { print("SKIP positive-filesystem-cases reason=backend-declines-rename"); return 0 }
    check(exists("from", "alias")?, "rename-no-replace-hardlink")
    check(exists("from", "empty")? && exists("from", "nonempty")?, "rename-no-replace-existing-directories")
    check(exists("from", "dangling")?, "rename-no-replace-dangling-link")
    fs_rename_noreplace("source-link", "moved-link")?
    let moved = fs_lstat("moved-link")?
    check(moved[0] == 3 && fs_read_text("from")? == "source", "rename-no-replace-source-symlink")
    fs_rename_noreplace("move-file", "moved-file")?
    fs_rename_noreplace("move-dir", "moved-dir")?
    check(fs_read_text("moved-file")? == "move" && fs_is_dir("moved-dir") && !fs_exists("move-file") && !fs_exists("move-dir"), "rename-no-replace-file-and-directory")
    var missing = false
    fs_rename_noreplace("no-source", "unused") else |e| { missing = match e { not_found => os_error() != 0, _ => false } }
    check(missing, "rename-no-replace-source-missing")
    var topology = false
    fs_rename_noreplace("parent", "parent/child/new") else |e| {
        topology = match e {
            io => os_name() == "linux" && os_error() != 0,
            invalid => os_name() == "macos" && os_error() != 0,
            _ => false,
        }
    }
    check(topology && fs_is_dir("parent/child"), "rename-no-replace-topology-errno")
    0
}
"#,
        |d| {
            std::fs::write(d.join("from"), b"source").unwrap();
            std::fs::hard_link(d.join("from"), d.join("alias")).unwrap();
            std::fs::create_dir(d.join("empty")).unwrap();
            std::fs::create_dir(d.join("nonempty")).unwrap();
            std::fs::write(d.join("nonempty/child"), b"child").unwrap();
            std::fs::write(d.join("move-file"), b"move").unwrap();
            std::fs::create_dir(d.join("move-dir")).unwrap();
            std::fs::create_dir_all(d.join("parent/child")).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink("missing", d.join("dangling")).unwrap();
                std::os::unix::fs::symlink("from", d.join("source-link")).unwrap();
            }
        },
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn denied_times_fixture(name: &str, variable: &str, readonly_mount: bool) {
    use std::os::unix::fs::MetadataExt;
    let Some(path) = std::env::var_os(variable).map(PathBuf::from) else {
        lane_exit::absent(
            lane_exit::Scope::Whole,
            "operator-fixture",
            &format!("{name} reason=disposable-operator-fixture-not-provided"),
        );
        return;
    };
    let path = std::fs::canonicalize(path).expect("REFUSED inaccessible disposable fixture");
    let md = std::fs::metadata(&path).expect("fixture metadata");
    assert!(md.is_file(), "REFUSED fixture is not a regular file");
    // SAFETY: geteuid has no arguments and only reads this test process's uid.
    let uid = unsafe { libc::geteuid() };
    if readonly_mount {
        assert_eq!(
            md.uid(),
            uid,
            "REFUSED read-only fixture must be owned by the test uid"
        );
    } else {
        assert_ne!(
            md.uid(),
            uid,
            "REFUSED ownership fixture needs a different uid"
        );
    }
    let errno_test = if readonly_mount {
        format!("os_error() == {}", libc::EROFS)
    } else {
        "os_error() != 0".into()
    };
    let source = format!(
        r#"
fn main() -> !int {{
    let f = fs_open("file")?
    let before = fs_fstat_record(f)?
    var refused = false
    fs_set_times_fd(f, 1500000000, 1, 1500000000, 1) else |e| {{
        refused = match e {{ denied => {errno_test}, _ => false }}
    }}
    let after = fs_fstat_record(f)?
    fs_close(f)?
    if !refused || before[12] != after[12] || before[13] != after[13] || before[14] != after[14] || before[15] != after[15] {{ return 1 }}
    0
}}
"#
    );
    witness(name, &source, |dir| {
        std::os::unix::fs::symlink(&path, dir.join("file")).unwrap();
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn file_times_owner_denied() {
    denied_times_fixture(
        "file-times-owner-denied",
        "WOLF_FILESYSTEM_TIME_FOREIGN",
        false,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn file_times_readonly_mount_denied() {
    denied_times_fixture(
        "file-times-readonly-mount-denied",
        "WOLF_FILESYSTEM_TIME_READONLY",
        true,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rename_no_replace_creator_race() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("filesystem_stream/creator-race");
    if base.exists() {
        std::fs::remove_dir_all(&base).unwrap();
    }
    std::fs::create_dir_all(base.join("home")).unwrap();
    let entry = base.join("main.lu");
    std::fs::write(
        &entry,
        r#"
fn main() -> !int {
    fs_write_text("ready", "ready")?
    var polls = 0
    while !fs_exists("start") {
        polls += 1
        if polls > 1000000 { return 2 }
    }
    var won = true
    fs_rename_noreplace("source", "destination") else |e| {
        won = match e { exists => false, _ => return 1 }
    }
    print("won={won}")
    0
}
"#,
    )
    .unwrap();
    let tiers = std::env::var("WOLF_FILESYSTEM_STREAM_TIERS")
        .unwrap_or_else(|_| "native,release,checked".into());
    for tier in tiers.split(',') {
        assert!(matches!(tier, "native" | "release" | "checked"));
        let binary = base.join(format!("race-{tier}"));
        if tier != "checked" {
            let mut cmd = Command::new(lane_exit::wolf());
            cmd.arg("build")
                .arg(&entry)
                .arg("--no-cache")
                .arg("-o")
                .arg(&binary);
            if tier == "release" {
                cmd.arg("--release");
            }
            let out = run(&mut cmd, &base);
            assert!(
                out.status.success(),
                "FAIL rename-no-replace-creator-race tier={tier} compile\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        for trial in 0..32 {
            let dir = base.join(format!("{tier}-{trial}"));
            std::fs::create_dir_all(dir.join("home")).unwrap();
            let source = format!("source-{trial}");
            let rival = format!("creator-{trial}");
            std::fs::write(dir.join("source"), &source).unwrap();
            let actor_dir = dir.clone();
            let actor_bytes = rival.clone();
            // The actor is joined for every trial. Readiness is fixture
            // synchronization, not a detached workload or external watcher.
            let actor = std::thread::spawn(move || -> std::io::Result<bool> {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !actor_dir.join("ready").exists() {
                    if Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "fixture actor did not see ready",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::fs::write(actor_dir.join("start"), b"start")?;
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(actor_dir.join("destination"))
                {
                    Ok(mut file) => {
                        file.write_all(actor_bytes.as_bytes())?;
                        Ok(true)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e),
                }
            });
            let mut cmd = if tier == "checked" {
                let mut cmd = Command::new(lane_exit::wolf());
                cmd.args(["conform-run", "--json", "--checked"]).arg(&entry);
                cmd
            } else {
                Command::new(&binary)
            };
            let out = cmd
                .current_dir(&dir)
                .env("SHELL", "/bin/sh")
                .env("HOME", dir.join("home"))
                .output();
            let actor_result = actor.join();
            let out = out.expect("run race process");
            let created = actor_result
                .expect("fixture actor joins")
                .expect("fixture actor runs");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stdout = if tier == "checked" {
                let record: serde_json::Value =
                    serde_json::from_str(stdout.trim()).expect("checked record");
                assert_eq!(
                    record["verdict"], "exit(0)",
                    "FAIL rename-no-replace-creator-race tier={tier} trial={trial}: {record}"
                );
                record["stdout_inline"]
                    .as_str()
                    .expect("short checked output")
                    .to_string()
            } else {
                assert!(
                    out.status.success(),
                    "FAIL rename-no-replace-creator-race tier={tier} trial={trial}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                stdout.to_string()
            };
            let moved = match stdout.trim() {
                "won=true" => true,
                "won=false" => false,
                _ => panic!("FAIL rename-no-replace-creator-race unexpected reply {stdout}"),
            };
            assert_ne!(
                moved, created,
                "FAIL rename-no-replace-creator-race tier={tier} trial={trial} both or neither won"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("destination")).unwrap(),
                if created {
                    rival.clone()
                } else {
                    source.clone()
                },
                "FAIL rename-no-replace-creator-race winner destroyed"
            );
            if created {
                assert_eq!(std::fs::read_to_string(dir.join("source")).unwrap(), source);
            } else {
                assert!(!dir.join("source").exists());
            }
        }
        eprintln!("PASS rename-no-replace-creator-race tier={tier} trials=32");
    }
}

#[test]
fn rename_no_replace_no_copy() {
    witness(
        "rename-no-replace-no-copy",
        r#"
fn main() -> !int {
    if os_name() == "windows" || os_name() == "freebsd" || os_name() == "pax" {
        print("SKIP positive-filesystem-cases reason=backend-declines-rename")
        return 0
    }
    let before = fs_stat("large")?
    fs_rename_noreplace("large", "moved")?
    let after = fs_stat("moved")?
    if before[9] != after[9] || before[10] != after[10] || after[1] != 16777216 || fs_exists("large") { return 1 }
    0
}
"#,
        |dir| {
            std::fs::write(dir.join("large"), vec![0x5au8; 16 * 1024 * 1024]).unwrap();
        },
    );
}
