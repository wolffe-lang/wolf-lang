//! The bounded resolver against a real host resolver (`[os.net.resolve]`,
//! `[os.net.connect.addrs]`): the rows that need a hosts file, a resolver
//! configuration and a name server of the row's own. They run only inside
//! a throwaway linux container — never on the runner itself, never on
//! macOS, whose system resolver cannot be given a configuration of the
//! row's own — with:
//!
//! - no network but loopback (`--network none`): no row reaches a public
//!   name server or dials off the host; a dial to the documentation
//!   address `192.0.2.1` is answered "network unreachable" by the kernel;
//! - `tests/fixtures/net_resolve/container/{hosts,resolv.conf,nsswitch.conf}`
//!   mounted read-only over the image's own, checked byte for byte inside
//!   before any row is judged;
//! - this test binary, mounted read-only, started inside as the row's name
//!   server on `127.0.0.1:53` (`resolver_stub_child`), answering names
//!   under `resolver.test` (a name for testing, RFC 6761) by a fixed table:
//!   `dns.` has one address, `nx.` does not exist, `servfail.` and
//!   `refused.` fail, and `silent-*.` are never answered;
//! - the same binary as the oracle (`resolver_probe_child`): what the C
//!   library's `getaddrinfo` answers for each name in the same container,
//!   any family, stream sockets, no flags, as the runtime asks.
//!
//! Each row runs on the checked machine (`conform-run`), native and release
//! (built on the runner, run inside), one container each. Without an
//! engine each row prints one `SKIP:` line; with
//! `WOLF_RESOLVER_REQUIRE_CONTAINER` set that is a failure. Every row
//! prints `RAN <row> on N of 3 machines` on stderr.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

mod lane_exit;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const MACHINES: [&str; 3] = ["checked", "native", "release"];

fn loud(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn wolf() -> &'static str {
    lane_exit::wolf()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/net_resolve/container")
}

fn required() -> bool {
    std::env::var_os("WOLF_RESOLVER_REQUIRE_CONTAINER").is_some()
}

fn image() -> String {
    std::env::var("WOLF_RESOLVER_IMAGE").unwrap_or_else(|_| "docker.io/library/ubuntu:24.04".into())
}

/// The name server's table, by the name asked (lower case, no final dot).
/// `None` is silence; otherwise the response code and the IPv4 answer.
fn table(name: &str, qtype: u16) -> Option<(u8, Option<[u8; 4]>)> {
    const A: u16 = 1;
    match name {
        "dns.resolver.test" if qtype == A => Some((0, Some([127, 0, 0, 4]))),
        "dns.resolver.test" => Some((0, None)),
        "servfail.resolver.test" => Some((2, None)),
        "refused.resolver.test" => Some((5, None)),
        n if n.starts_with("silent-") && n.ends_with(".resolver.test") => None,
        _ => Some((3, None)),
    }
}

/// One response to one query datagram, or `None` for silence or a
/// datagram that is not a single question.
fn respond(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 12 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) != 1 {
        return None;
    }
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let n = *q.get(at)? as usize;
        at += 1;
        if n == 0 {
            break;
        }
        if n > 63 {
            return None;
        }
        labels.push(String::from_utf8_lossy(q.get(at..at + n)?).to_ascii_lowercase());
        at += n;
    }
    let qtype = u16::from_be_bytes([*q.get(at)?, *q.get(at + 1)?]);
    let question = q.get(12..at + 4)?;
    let (rcode, addr) = table(&labels.join("."), qtype)?;
    let mut r = Vec::with_capacity(64);
    r.extend_from_slice(&q[0..2]);
    r.push(0x80 | (q[2] & 0x01) | 0x04);
    r.push(0x80 | rcode);
    r.extend_from_slice(&[0, 1, 0, u8::from(addr.is_some()), 0, 0, 0, 0]);
    r.extend_from_slice(question);
    if let Some(a) = addr {
        r.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        r.extend_from_slice(&a);
    }
    Some(r)
}

/// Inside the container only: the row's name server. Binds, says so with
/// `/tmp/stub-ready`, and answers until the container ends.
#[test]
fn resolver_stub_child() {
    if std::env::var_os("WOLF_RESOLVER_STUB_CHILD").is_none() {
        return;
    }
    let sock = std::net::UdpSocket::bind("127.0.0.1:53").expect("bind 127.0.0.1:53");
    std::fs::write("/tmp/stub-ready", b"ready\n").expect("ready file");
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if let Some(r) = respond(&buf[..n]) {
            let _ = sock.send_to(&r, from);
        }
    }
}

/// Inside the container only: what `getaddrinfo` answers for each name in
/// `WOLF_RESOLVER_PROBE` (comma-separated), one `PROBE` line each, the
/// addresses in its order, every one kept; then a `FILES` line naming any
/// of the three files that differs from the fixture mounted at `/fx`, and
/// an `IFACES` line.
#[cfg(target_os = "linux")]
#[test]
fn resolver_probe_child() {
    let Ok(names) = std::env::var("WOLF_RESOLVER_PROBE") else {
        return;
    };
    for name in names.split(',') {
        let line = match getaddrinfo(name) {
            Ok(v) => format!("PROBE {name} ok {}", v.join(" ")),
            Err(c) => format!("PROBE {name} eai {}", eai_name(c)),
        };
        println!("{line}");
    }
    let mut differs = Vec::new();
    for (etc, fx) in [
        ("/etc/hosts", "/fx/hosts"),
        ("/etc/resolv.conf", "/fx/resolv.conf"),
        ("/etc/nsswitch.conf", "/fx/nsswitch.conf"),
    ] {
        if std::fs::read(etc).ok() != std::fs::read(fx).ok() {
            differs.push(etc);
        }
    }
    println!("FILES differ=[{}]", differs.join(","));
    let mut ifaces: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    ifaces.sort();
    println!("IFACES {}", ifaces.join(","));
}

#[cfg(target_os = "linux")]
fn eai_name(c: i32) -> String {
    match c {
        libc::EAI_NONAME => "NONAME".into(),
        libc::EAI_AGAIN => "AGAIN".into(),
        libc::EAI_FAIL => "FAIL".into(),
        libc::EAI_NODATA => "NODATA".into(),
        libc::EAI_SYSTEM => "SYSTEM".into(),
        other => format!("{other}"),
    }
}

#[cfg(target_os = "linux")]
fn getaddrinfo(name: &str) -> Result<Vec<String>, i32> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let c = std::ffi::CString::new(name).expect("no NUL");
    // SAFETY: a zeroed addrinfo is the documented empty hints value.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: valid C string, hints and out pointer; the list is freed below.
    let rc = unsafe { libc::getaddrinfo(c.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        return Err(rc);
    }
    let mut out = Vec::new();
    let mut p = res;
    while !p.is_null() {
        // SAFETY: p walks the list getaddrinfo returned; each ai_addr is
        // a sockaddr of the length and family the entry states.
        let ai = unsafe { &*p };
        let ip = match ai.ai_family {
            libc::AF_INET => {
                let sa = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in) };
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr))))
            }
            libc::AF_INET6 => {
                let sa = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in6) };
                Some(IpAddr::V6(Ipv6Addr::from(sa.sin6_addr.s6_addr)))
            }
            _ => None,
        };
        if let Some(ip) = ip {
            out.push(ip.to_string());
        }
        p = ai.ai_next;
    }
    // SAFETY: res came from a successful getaddrinfo and is freed once.
    unsafe { libc::freeaddrinfo(res) };
    Ok(out)
}

/// The engine that runs the image with no network, or a loud skip (a
/// failure under `WOLF_RESOLVER_REQUIRE_CONTAINER`).
#[cfg(target_os = "linux")]
fn engine(row: &str) -> Option<String> {
    let candidates: Vec<String> = match std::env::var("WOLF_RESOLVER_ENGINE") {
        Ok(e) => vec![e],
        Err(_) => vec!["docker".into(), "podman".into()],
    };
    let mut why = Vec::new();
    for e in &candidates {
        match Command::new(e)
            .args(["run", "--rm", "--network", "none", "--init"])
            .arg(image())
            .args(["true"])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => return Some(e.clone()),
            Ok(o) => why.push(format!(
                "{e}: {}",
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .next()
                    .unwrap_or("")
            )),
            Err(err) => why.push(format!("{e}: {err}")),
        }
    }
    assert!(
        !required(),
        "WOLF_RESOLVER_REQUIRE_CONTAINER is set and no engine ran {} — {row} did not run: {why:?}",
        image()
    );
    lane_exit::absent(
        lane_exit::Scope::Whole,
        "container",
        &format!("{row}: no container engine ran {} ({why:?})", image()),
    );
    None
}

#[cfg(not(target_os = "linux"))]
fn engine(row: &str) -> Option<String> {
    lane_exit::absent(
        lane_exit::Scope::Whole,
        "linux",
        &format!("{row}: the resolver rows run only in a linux container"),
    );
    None
}

/// One throwaway container with the row's name server running: no
/// network, an init, the three files over the image's own, every mount
/// read-only, `argv` run once the server is ready.
fn contained(engine: &str, scratch: &Path, env: &[(&str, &str)], argv: &[&str]) -> Output {
    let me = std::env::current_exe().expect("this test binary");
    let fx = fixtures();
    let mut cmd = Command::new(engine);
    cmd.args(["run", "--rm", "--network", "none", "--init"]);
    cmd.args(["-e", "WOLF_RESOLVER_STUB_CHILD=1"]);
    for (k, v) in env {
        cmd.arg("-e").arg(format!("{k}={v}"));
    }
    for (host, at) in [
        (me.as_path(), "/machines/rows"),
        (Path::new(wolf()), "/machines/wolf"),
        (fx.as_path(), "/fx"),
        (scratch, "/w"),
        (fx.join("hosts").as_path(), "/etc/hosts"),
        (fx.join("resolv.conf").as_path(), "/etc/resolv.conf"),
        (fx.join("nsswitch.conf").as_path(), "/etc/nsswitch.conf"),
    ] {
        cmd.arg("-v").arg(format!("{}:{at}:ro", host.display()));
    }
    cmd.args(["-w", "/tmp"]).arg(image()).args([
        "sh",
        "-c",
        "/machines/rows --exact resolver_stub_child --test-threads=1 >/tmp/stub.log 2>&1 &\n\
         i=0; while [ ! -e /tmp/stub-ready ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\n\
         [ -e /tmp/stub-ready ] || { echo 'the name server did not start' >&2; cat /tmp/stub.log >&2; exit 97; }\n\
         exec \"$@\"",
        "sh",
    ]);
    cmd.args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("the engine runs")
}

fn scratch(row: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("net_resolve_container")
        .join(row);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch");
    d
}

/// What `getaddrinfo` answers inside the container for each name, after
/// the leg itself is checked: the three files are the fixtures and `lo` is
/// the only interface, or the row fails rather than resolve through a
/// configuration it did not make.
fn probe(engine: &str, scratch: &Path, names: &[&str]) -> Vec<(String, String)> {
    let joined = names.join(",");
    let out = contained(
        engine,
        scratch,
        &[("WOLF_RESOLVER_PROBE", &joined)],
        &[
            "/machines/rows",
            "--exact",
            "resolver_probe_child",
            "--nocapture",
            "--test-threads=1",
        ],
    );
    // The harness prints `test resolver_probe_child ... ` and no newline
    // before the test's own first line, so a probe line is found where it
    // starts, not only at the start of a line.
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let after = |l: &str, tag: &str| l.find(tag).map(|i| l[i + tag.len()..].to_string());
    loud(&format!(
        "PROBE-RUN exit {:?}\n{text}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    ));
    assert!(out.status.success(), "the probe failed");
    assert!(
        text.lines()
            .any(|l| after(l, "FILES ").as_deref() == Some("differ=[]")),
        "the container's resolver files are not the row's own"
    );
    assert!(
        text.lines()
            .any(|l| after(l, "IFACES ").as_deref() == Some("lo")),
        "the container has an interface other than loopback"
    );
    names
        .iter()
        .map(|n| {
            let prefix = format!("PROBE {n} ");
            let answer = text
                .lines()
                .find_map(|l| after(l, &prefix))
                .unwrap_or_else(|| panic!("no probe line for {n}"));
            ((*n).to_string(), answer)
        })
        .collect()
}

/// The runtime's answer from `getaddrinfo`'s: every address once, first
/// occurrence kept, after `ok`.
fn kept(probe: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for a in probe.strip_prefix("ok ").unwrap_or("").split(' ') {
        if !a.is_empty() && !seen.contains(&a) {
            seen.push(a);
        }
    }
    let mut out = "ok".to_string();
    for a in seen {
        out.push(' ');
        out.push_str(a);
    }
    out
}

/// `fixture` (with each `(from, to)` replaced once) on every machine, each
/// in a container of its own; `want` is the stdout every machine must
/// print, with exit 0.
fn every_machine(
    row: &str,
    engine: &str,
    dir: &Path,
    fixture: &str,
    edits: &[(&str, &str)],
    want: &str,
) {
    let mut body = std::fs::read_to_string(fixtures().join(fixture)).expect("fixture");
    for (from, to) in edits {
        assert!(body.contains(from), "fixture anchor missing: {from}");
        body = body.replace(from, to);
    }
    let entry = dir.join("main.lu");
    std::fs::write(&entry, body).expect("stage the fixture");
    let mut wrong = Vec::new();
    let mut ran = 0;
    for machine in MACHINES {
        let out = if machine == "checked" {
            let out = contained(
                engine,
                dir,
                &[],
                &[
                    "/machines/wolf",
                    "conform-run",
                    "--json",
                    "--checked",
                    "/w/main.lu",
                ],
            );
            let rec: serde_json::Value = match serde_json::from_slice(&out.stdout) {
                Ok(v) => v,
                Err(e) => {
                    wrong.push(format!(
                        "checked: {e}: {} {}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ));
                    continue;
                }
            };
            loud(&format!(
                "REPORT {row} checked: {} {} {}",
                rec["verdict"], rec["stdout_inline"], rec["diagnostics"]
            ));
            ran += 1;
            if rec["verdict"] != "exit(0)" || rec["stdout_inline"] != want {
                wrong.push(format!("checked: {rec}"));
            }
            continue;
        } else {
            let exe = dir.join(format!("a-{machine}"));
            let mut b = Command::new(wolf());
            b.arg("build")
                .arg(&entry)
                .arg("-o")
                .arg(&exe)
                .arg("--no-cache");
            if machine == "release" {
                b.arg("--release");
            }
            let built = b
                .current_dir(dir)
                .stdin(Stdio::null())
                .output()
                .expect("wolf build");
            if lane_exit::skipped(&built, machine, "wolf build") {
                loud(&format!(
                    "SKIP: {row} {machine}: {}",
                    String::from_utf8_lossy(&built.stderr).trim()
                ));
                continue;
            }
            assert!(
                built.status.success(),
                "{machine} build failed: {}",
                String::from_utf8_lossy(&built.stderr)
            );
            contained(engine, dir, &[], &[&format!("/w/a-{machine}")])
        };
        ran += 1;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        loud(&format!(
            "REPORT {row} {machine}: exit {:?} {stdout:?} {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        ));
        if out.status.code() != Some(0) || stdout != want {
            wrong.push(format!(
                "{machine}: exit {:?} {stdout:?}",
                out.status.code()
            ));
        }
    }
    loud(&format!(
        "RAN {row} on {ran} of {} machines",
        MACHINES.len()
    ));
    assert!(
        wrong.is_empty(),
        "{row}: want {want:?}\n{}",
        wrong.join("\n")
    );
    assert!(ran > 0, "no machine ran {row}");
}

#[test]
fn resolve_host_order() {
    let row = "resolve-host-order";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    let p = probe(&engine, &dir, &["multi.resolver.test", "dns.resolver.test"]);
    assert_eq!(
        p[1].1, "ok 127.0.0.4",
        "the name server's answer reached the probe"
    );
    let want = format!("multi {}\ndns {}\n", kept(&p[0].1), kept(&p[1].1));
    every_machine(row, &engine, &dir, "host_order.lu", &[], &want);
}

#[test]
fn resolve_localhost_special() {
    let row = "resolve-localhost-special";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    let p = probe(&engine, &dir, &["localhost"]);
    assert!(p[0].1.split(' ').any(|a| a == "127.0.0.1"), "{p:?}");
    let want = format!("localhost {}\n", kept(&p[0].1));
    every_machine(row, &engine, &dir, "localhost.lu", &[], &want);
}

#[test]
fn resolve_not_found() {
    let row = "resolve-not-found";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    let p = probe(&engine, &dir, &["nx.resolver.test", "none.resolver.test"]);
    assert!(p.iter().all(|(_, a)| a == "eai NONAME"), "{p:?}");
    every_machine(
        row,
        &engine,
        &dir,
        "answers.lu",
        &[("@A@", "nx.resolver.test"), ("@B@", "none.resolver.test")],
        "nx.resolver.test not_found not_found\nnone.resolver.test not_found not_found\n",
    );
}

#[test]
fn resolve_temporary_not_negative() {
    let row = "resolve-temporary-not-negative";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    let p = probe(
        &engine,
        &dir,
        &["servfail.resolver.test", "refused.resolver.test"],
    );
    assert!(
        p.iter()
            .all(|(_, a)| a.starts_with("eai ") && a != "eai NONAME"),
        "{p:?}"
    );
    every_machine(
        row,
        &engine,
        &dir,
        "answers.lu",
        &[
            ("@A@", "servfail.resolver.test"),
            ("@B@", "refused.resolver.test"),
        ],
        "servfail.resolver.test io io\nrefused.resolver.test io io\n",
    );
}

#[test]
fn resolve_budget_silent() {
    let row = "resolve-budget-silent";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    every_machine(
        row,
        &engine,
        &dir,
        "budget_silent.lu",
        &[],
        "within timeout bounded true\nuntil timeout bounded true\n",
    );
}

#[test]
fn resolve_worker_cap() {
    let row = "resolve-worker-cap";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    every_machine(
        row,
        &engine,
        &dir,
        "worker_cap.lu",
        &[],
        "silent 0 timeout\nsilent 1 timeout\nsilent 2 timeout\nsilent 3 timeout\n\
         fifth io quick true\nfreed true\n",
    );
}

#[test]
fn connect_unreachable_name() {
    let row = "connect-unreachable-name";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    let p = probe(&engine, &dir, &["far.resolver.test"]);
    assert_eq!(p[0].1, "ok 192.0.2.1", "{p:?}");
    every_machine(
        row,
        &engine,
        &dir,
        "unreachable.lu",
        &[],
        "far 192.0.2.1\nname-dial unreachable\nrefused-only refused\nmixed unreachable\n",
    );
}

#[test]
fn resolve_connect_chain() {
    let row = "resolve-connect-chain";
    let Some(engine) = engine(row) else {
        return;
    };
    let dir = scratch(row);
    every_machine(row, &engine, &dir, "chain.lu", &[], "chain 1 4 true\n");
}
