//! The bounded resolver and the numeric dial pinned across the seam
//! (`[os.net.resolve]`, `[os.net.connect.addrs]`): wolf_rt and wolf_mem may
//! not see each other (D15), so each carries the rules by hand, and this
//! test is where they are proved the same — the `net_parity` precedent.
//! Every name check, address check, attempt classification, aggregate,
//! resolver code and limit is compared, one table for both.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

const NAMES: &[&str] = &[
    "127.0.0.1",
    "::1",
    "2001:db8::1",
    "localhost",
    "example.test.",
    "",
    "[::1]",
    "fe80::1%1",
    "127.0.0.1:80",
    "host:80",
    "a\0b",
    "a b",
    "999.1.1.1",
];

fn rt_name(name: &str) -> String {
    match wolf_rt::resolve::check_name(name) {
        Ok(wolf_rt::resolve::NameKind::Literal(ip)) => format!("literal {ip}"),
        Ok(wolf_rt::resolve::NameKind::Host) => "host".to_string(),
        Err(t) => t.to_string(),
    }
}

fn checked_name(name: &str) -> String {
    match wolf_mem::net_resolve::check_name(name) {
        Ok(wolf_mem::net_resolve::NameKind::Literal(ip)) => format!("literal {ip}"),
        Ok(wolf_mem::net_resolve::NameKind::Host) => "host".to_string(),
        Err(t) => t.to_string(),
    }
}

#[test]
fn names_are_checked_alike() {
    let long = "a".repeat(wolf_rt::resolve::MAX_NAME + 1);
    let edge = format!("{}.", "a".repeat(wolf_rt::resolve::MAX_NAME - 1));
    for name in NAMES.iter().copied().chain([long.as_str(), edge.as_str()]) {
        assert_eq!(rt_name(name), checked_name(name), "{name:?}");
    }
    assert_eq!(wolf_rt::resolve::MAX_NAME, wolf_mem::net_resolve::MAX_NAME);
    assert_eq!(
        wolf_rt::resolve::MAX_LOOKUPS,
        wolf_mem::net_resolve::MAX_LOOKUPS
    );
    assert_eq!(wolf_rt::resolve::FAR, wolf_mem::net_resolve::FAR);
}

#[test]
fn addresses_are_checked_alike() {
    let lists: &[(&[&str], i64)] = &[
        (&[], 80),
        (&["127.0.0.1"], 0),
        (&["127.0.0.1"], 65535),
        (&["127.0.0.1"], 65536),
        (&["127.0.0.1"], -1),
        (&["127.0.0.1", "::1"], 443),
        (&["localhost"], 80),
        (&["[::1]"], 80),
        (&["fe80::1%1"], 80),
        (&["127.0.0.1:80"], 80),
        (&["127.0.0.1", ""], 80),
        (&["127.0.0.1\0"], 80),
    ];
    for (addrs, port) in lists {
        assert_eq!(
            wolf_rt::resolve::check_addrs(addrs, *port),
            wolf_mem::net_resolve::check_addrs(addrs, *port),
            "{addrs:?} {port}"
        );
    }
}

fn errors() -> Vec<std::io::Error> {
    let mut v: Vec<std::io::Error> = [
        ErrorKind::TimedOut,
        ErrorKind::ConnectionRefused,
        ErrorKind::HostUnreachable,
        ErrorKind::NetworkUnreachable,
        ErrorKind::PermissionDenied,
        ErrorKind::AddrNotAvailable,
        ErrorKind::ConnectionReset,
        ErrorKind::Other,
    ]
    .into_iter()
    .map(std::io::Error::from)
    .collect();
    #[cfg(unix)]
    for n in [
        libc::EAFNOSUPPORT,
        libc::EPROTONOSUPPORT,
        libc::EHOSTUNREACH,
        libc::ENETUNREACH,
        libc::ECONNREFUSED,
        libc::ETIMEDOUT,
        libc::EADDRNOTAVAIL,
    ] {
        v.push(std::io::Error::from_raw_os_error(n));
    }
    v
}

#[test]
fn attempts_are_classified_alike() {
    for e in errors() {
        assert_eq!(
            format!("{:?}", wolf_rt::resolve::dial_fail(&e)),
            format!("{:?}", wolf_mem::net_resolve::dial_fail(&e)),
            "{e:?}"
        );
    }
}

/// Every ordered pair and triple of the classified failures, through both
/// dials, end to end.
#[test]
fn aggregates_are_alike() {
    let sample = errors();
    let targets: Vec<SocketAddr> = (1..=3)
        .map(|k| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, k)), 9))
        .collect();
    let mut scripts: Vec<Vec<usize>> = Vec::new();
    for a in 0..sample.len() {
        for b in 0..sample.len() {
            scripts.push(vec![a, b]);
            for c in [0, 1, 2, 4] {
                scripts.push(vec![a, b, c]);
            }
        }
    }
    let make = |k: usize| -> std::io::Error {
        let e = &sample[k];
        match e.raw_os_error() {
            Some(n) => std::io::Error::from_raw_os_error(n),
            None => std::io::Error::from(e.kind()),
        }
    };
    for script in scripts {
        let end = Instant::now() + Duration::from_secs(5);
        let mut i = 0;
        let rt = wolf_rt::resolve::dial_by::<()>(&targets[..script.len()], end, &mut |_, _| {
            let e = make(script[i]);
            i += 1;
            Err(e)
        });
        let mut j = 0;
        let checked =
            wolf_mem::net_resolve::dial_by::<()>(&targets[..script.len()], end, &mut |_, _| {
                let e = make(script[j]);
                j += 1;
                Err(e)
            });
        assert_eq!(rt.err(), checked.err().map(|(t, _)| t), "{script:?}");
        assert_eq!(i, j, "attempts made for {script:?}");
    }
}

#[cfg(unix)]
#[test]
fn resolver_codes_are_read_alike() {
    let mut codes = vec![
        libc::EAI_NONAME,
        libc::EAI_AGAIN,
        libc::EAI_FAIL,
        libc::EAI_MEMORY,
        libc::EAI_FAMILY,
        libc::EAI_SERVICE,
        libc::EAI_SOCKTYPE,
        libc::EAI_BADFLAGS,
    ];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    codes.push(libc::EAI_NODATA);
    for c in codes {
        let rt = wolf_rt::resolve::lookup_tag(wolf_rt::resolve::gai_fail(c));
        let checked = wolf_mem::net_resolve::lookup_tag(wolf_mem::net_resolve::gai_fail(c));
        assert_eq!(rt, checked, "EAI code {c}");
    }
}

#[test]
fn answers_are_kept_alike() {
    let six: IpAddr = "::1".parse().unwrap();
    let doc: IpAddr = "2001:db8:0:0:0:0:0:1".parse().unwrap();
    let four = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let addrs = [six, four, six, doc, four];
    assert_eq!(
        wolf_rt::resolve::unique_text(&addrs),
        wolf_mem::net_resolve::unique_text(&addrs)
    );
    for within in [i64::MIN, -1, 0] {
        assert_eq!(wolf_rt::resolve::end_within(within), None);
        assert_eq!(wolf_mem::net_resolve::end_within(within), None);
    }
}
