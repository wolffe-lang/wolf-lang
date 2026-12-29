//! A bounded resolver, a numeric multi-address dial and the absolute-end
//! park loop (`[os.net.resolve]`, `[os.net.connect.addrs]`,
//! `[os.net.io.until]`): the engines behind `net_resolve`,
//! `net_resolve_until`, `net_connect_addrs_within`,
//! `net_connect_addrs_until`, `net_read_bytes_until` and
//! `net_write_bytes_until`. The shims are `crate::net`'s.
//!
//! # One end
//!
//! Every engine here takes ONE absolute end (`std::time::Instant`), made
//! once by the shim: `now + within_ms` for a `_within` call, the
//! `time_now_ms` reading the program passed for an `_until` call
//! ([`crate::time::end_of`]). A lookup's wait, every dial attempt and every
//! park of a read or a write spend that same end; nothing renews it.
//!
//! # The resolver
//!
//! A name is checked before anything else ([`check_name`]): empty, a NUL,
//! more than [`MAX_NAME`] bytes (a trailing dot counts), a bracket, a `%`
//! (scoped addresses are not served), and a `:` in anything that is not an
//! IPv6 literal (a port is not resolver input) are `invalid`. A numeric
//! literal is parsed by the host's own numeric parser (`getaddrinfo` with
//! `AI_NUMERICHOST` on unix, which queries nothing) and answers itself.
//! Any other name goes to the host resolver with the hints `net_connect`'s
//! lookup uses (any family, stream sockets, no flags), on a worker thread.
//!
//! At most [`MAX_LOOKUPS`] lookups are in flight per process, and there is
//! no queue: a lookup past the cap answers `io` at once and starts nothing.
//! Each lookup runs on a detached thread that holds one slot of the
//! [`Pool`] until the host returns, and answers through a channel of its
//! own. A caller whose end passes drops its end of that channel and answers
//! `timeout`; the late answer is freed by the worker and can reach no other
//! request. Nothing joins a worker, so the process's exit never waits for a
//! lookup; a lookup the host never returns holds its slot for good, which
//! bounds the damage at [`MAX_LOOKUPS`] threads. Host libc memory inside a
//! lookup is not bounded here: the bound is on callers, outstanding
//! lookups and the answers kept.
//!
//! Classification: no such name, or a name with no usable address, is
//! `not_found`; everything else the resolver reports (a temporary failure,
//! a server failure, a refusing server, a system error) is `io`, never
//! `not_found`. Nothing is cached and no time-to-live is kept. The answer
//! is every numeric address in the resolver's order, the first occurrence
//! of each kept, IPv4 dotted and IPv6 in RFC 5952 text.
//!
//! # The numeric dial
//!
//! [`check_addrs`] checks the whole list before any dial: not empty, a
//! port in 1..65535, every address an IPv4 or IPv6 literal with no
//! bracket, scope or NUL. [`dial_by`] then tries each address in order,
//! each attempt given what is left of the one end; a failed attempt's
//! socket is closed before the next. The first success before the end
//! wins, and one that completes at or after the end is closed and
//! answered `timeout`. A `timeout` from an attempt, the end or the
//! kernel's own connect timeout, answers `timeout` at once, whatever
//! addresses remain. An address of a family the host does not have is
//! skipped; when every address is one, `unsupported`. When every other
//! address fails before the end: `io` if any failed for another reason,
//! else `unreachable` if any was a host or network unreachable, else
//! `refused`.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::net::NetErr;

/// The longest name handed to the resolver, in bytes, a trailing dot
/// included (wolf-lang#831's limit).
pub const MAX_NAME: usize = 253;

/// The most lookups one process has in flight at once.
pub const MAX_LOOKUPS: usize = 4;

/// The furthest end any call keeps: an end past this (about a century) is
/// this, so that no deadline arithmetic overflows or wraps.
pub const FAR: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// What a checked name is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameKind {
    /// A numeric literal, as the host's numeric parser read it.
    Literal(IpAddr),
    /// A name for the resolver.
    Host,
}

/// How a lookup failed, before it becomes a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupFail {
    /// No such name (`EAI_NONAME`, `EAI_NODATA`): `not_found`.
    NoName,
    /// A temporary or server failure (`EAI_AGAIN`, `EAI_FAIL`): `io`.
    Temporary,
    /// Anything else; the host's error number when there is one: `io`.
    Other(i32),
}

/// How one dial attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialFail {
    /// The end, or the kernel's own connect timeout.
    Timeout,
    /// Nobody listening (a connection refusal, never a resolver's).
    Refused,
    /// A host or network unreachable.
    Unreachable,
    /// The host has no such address family.
    Unsupported,
    /// Anything else.
    Io,
}

/// Check a name before any lookup ([`MAX_NAME`] and the module doc's
/// rules); a numeric literal is read by the host's numeric parser.
pub fn check_name(name: &str) -> Result<NameKind, NetErr> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err("invalid");
    }
    if name.contains(['\0', '[', ']', '%']) {
        return Err("invalid");
    }
    if let Some(ip) = numeric(name) {
        return Ok(NameKind::Literal(ip));
    }
    if name.contains(':') {
        return Err("invalid");
    }
    Ok(NameKind::Host)
}

/// The host's numeric parser: `getaddrinfo` with `AI_NUMERICHOST`, which
/// never queries a resolver. `None` when `name` is not a literal.
#[cfg(unix)]
fn numeric(name: &str) -> Option<IpAddr> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: an all-zero `addrinfo` is the documented empty hints value.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    hints.ai_flags = libc::AI_NUMERICHOST;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: a NUL-terminated node, no service, valid hints and out word.
    let rc = unsafe { libc::getaddrinfo(c.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `res` is the list getaddrinfo answered; freed once below.
    let first = unsafe { addrs_of(res) }.into_iter().next();
    unsafe { libc::freeaddrinfo(res) };
    first
}

/// Off unix the numeric parser is std's.
#[cfg(not(unix))]
fn numeric(name: &str) -> Option<IpAddr> {
    name.parse().ok()
}

/// The IPv4 and IPv6 addresses of an `addrinfo` list, in its order.
///
/// # Safety
///
/// `res` is null or a list `getaddrinfo` answered and not yet freed.
#[cfg(unix)]
unsafe fn addrs_of(mut res: *const libc::addrinfo) -> Vec<IpAddr> {
    let mut out = Vec::new();
    while !res.is_null() {
        // SAFETY: a live node of the list.
        let ai = unsafe { &*res };
        if !ai.ai_addr.is_null() {
            match ai.ai_family {
                libc::AF_INET => {
                    // SAFETY: an AF_INET node holds a sockaddr_in.
                    let sin = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in) };
                    out.push(IpAddr::from(
                        u32::from_be(sin.sin_addr.s_addr).to_be_bytes(),
                    ));
                }
                libc::AF_INET6 => {
                    // SAFETY: an AF_INET6 node holds a sockaddr_in6.
                    let sin6 = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in6) };
                    out.push(IpAddr::from(sin6.sin6_addr.s6_addr));
                }
                _ => {}
            }
        }
        res = ai.ai_next;
    }
    out
}

/// A `getaddrinfo` return code as the failure it names.
#[cfg(unix)]
pub fn gai_fail(code: i32) -> LookupFail {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    if code == libc::EAI_NODATA {
        return LookupFail::NoName;
    }
    match code {
        libc::EAI_NONAME => LookupFail::NoName,
        libc::EAI_AGAIN | libc::EAI_FAIL => LookupFail::Temporary,
        libc::EAI_SYSTEM => {
            LookupFail::Other(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
        }
        _ => LookupFail::Other(0),
    }
}

/// The host resolver, on the calling thread (a worker's): every address
/// of `name` in its order, with `net_connect`'s hints.
#[cfg(unix)]
pub fn host_lookup(name: &str) -> Result<Vec<IpAddr>, LookupFail> {
    let Ok(c) = std::ffi::CString::new(name) else {
        return Err(LookupFail::NoName);
    };
    // SAFETY: an all-zero `addrinfo` is the documented empty hints value.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: a NUL-terminated node, no service, valid hints and out word.
    let rc = unsafe { libc::getaddrinfo(c.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        return Err(gai_fail(rc));
    }
    // SAFETY: `res` is the list getaddrinfo answered; freed once below.
    let addrs = unsafe { addrs_of(res) };
    unsafe { libc::freeaddrinfo(res) };
    Ok(addrs)
}

/// Off unix, std's lookup; winsock's "no such host" and "no data" are
/// `NoName`, its "try again" `Temporary`.
#[cfg(not(unix))]
pub fn host_lookup(name: &str) -> Result<Vec<IpAddr>, LookupFail> {
    use std::net::ToSocketAddrs as _;
    match (name, 0u16).to_socket_addrs() {
        Ok(it) => Ok(it.map(|sa| sa.ip()).collect()),
        Err(e) => Err(match e.raw_os_error() {
            Some(11001) | Some(11004) => LookupFail::NoName,
            Some(11002) => LookupFail::Temporary,
            Some(n) => LookupFail::Other(n),
            None => LookupFail::Other(0),
        }),
    }
}

/// A lookup failure as its row.
pub fn lookup_tag(fail: LookupFail) -> NetErr {
    match fail {
        LookupFail::NoName => "not_found",
        LookupFail::Temporary | LookupFail::Other(_) => "io",
    }
}

/// The lookup slots one process has: at most `cap` in flight.
#[derive(Debug)]
pub struct Pool {
    in_flight: AtomicUsize,
    cap: usize,
}

/// One held slot; the worker drops it when the host returns.
struct Slot(&'static Pool);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Pool {
    /// A pool of `cap` slots, none held.
    pub const fn new(cap: usize) -> Pool {
        Pool {
            in_flight: AtomicUsize::new(0),
            cap,
        }
    }

    /// The lookups in flight now.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// A slot, or `None` when every slot is held.
    fn admit(&'static self) -> Option<Slot> {
        self.in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.cap).then_some(n + 1)
            })
            .ok()
            .map(|_| Slot(self))
    }
}

/// The process's lookup slots.
pub static POOL: Pool = Pool::new(MAX_LOOKUPS);

/// A worker's one-answer channel.
pub type Pending = std::sync::mpsc::Receiver<Result<Vec<IpAddr>, LookupFail>>;

/// The end `within_ms` from now, clamped at [`FAR`]; `None` for zero or
/// less, which the shims answer `invalid`.
pub fn end_within(within_ms: i64) -> Option<Instant> {
    let ms = u64::try_from(within_ms).ok().filter(|&m| m > 0)?;
    let span = Duration::from_millis(ms).min(FAR);
    let now = Instant::now();
    Some(now.checked_add(span).unwrap_or(now + FAR))
}

/// Resolve `name` before `end`, through `lookup` on a worker holding one
/// of `pool`'s slots (the module doc has the whole posture). `wait` waits
/// on the worker's answer until the end it is given: the runtime's is
/// [`wait_answer`].
pub fn resolve_by<L>(
    pool: &'static Pool,
    lookup: L,
    name: &str,
    end: Instant,
    wait: &mut dyn FnMut(&Pending, Instant) -> Answer,
) -> Result<Vec<String>, NetErr>
where
    L: FnOnce(&str) -> Result<Vec<IpAddr>, LookupFail> + Send + 'static,
{
    let kind = check_name(name)?;
    if Instant::now() >= end {
        return Err("timeout");
    }
    let addrs = match kind {
        NameKind::Literal(ip) => vec![ip],
        NameKind::Host => {
            let Some(slot) = pool.admit() else {
                return Err("io");
            };
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let owned = name.to_owned();
            let spawned = std::thread::Builder::new()
                .name("wolf-resolve".into())
                .spawn(move || {
                    let held = slot;
                    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                    crate::helper_rows::plant("wolf-resolve");
                    let answer = lookup(&owned);
                    // A caller that gave up dropped its receiver: the
                    // answer is freed here and reaches nobody.
                    let _ = tx.send(answer);
                    drop(held);
                });
            if spawned.is_err() {
                return Err("io");
            }
            match wait(&rx, end) {
                Answer::Got(Ok(a)) => a,
                Answer::Got(Err(fail)) => return Err(lookup_tag(fail)),
                Answer::Late => return Err("timeout"),
                Answer::Lost => return Err("io"),
            }
        }
    };
    if Instant::now() >= end {
        return Err("timeout");
    }
    let unique = unique_text(&addrs);
    if unique.is_empty() {
        return Err("not_found");
    }
    Ok(unique)
}

/// What a wait on a worker found.
#[derive(Debug)]
pub enum Answer {
    /// The worker's answer, before the end.
    Got(Result<Vec<IpAddr>, LookupFail>),
    /// The end came first.
    Late,
    /// The worker ended without an answer.
    Lost,
}

/// The runtime's wait on a worker: the channel, until `end`, with the
/// pool told the thread is waiting (`crate::host_wait`).
pub fn wait_answer(rx: &Pending, end: Instant) -> Answer {
    use std::sync::mpsc::RecvTimeoutError;
    let left = end.saturating_duration_since(Instant::now());
    match crate::host_wait(|| rx.recv_timeout(left)) {
        Ok(a) => Answer::Got(a),
        Err(RecvTimeoutError::Timeout) => Answer::Late,
        Err(RecvTimeoutError::Disconnected) => Answer::Lost,
    }
}

/// Each address's text, first occurrence kept, in order.
pub fn unique_text(addrs: &[IpAddr]) -> Vec<String> {
    let mut seen: Vec<IpAddr> = Vec::new();
    let mut out = Vec::new();
    for ip in addrs {
        if !seen.contains(ip) {
            seen.push(*ip);
            out.push(ip.to_string());
        }
    }
    out
}

/// Check a dial's whole input before any dial (the module doc's rules).
pub fn check_addrs(addrs: &[&str], port: i64) -> Result<Vec<SocketAddr>, NetErr> {
    if addrs.is_empty() {
        return Err("invalid");
    }
    let Some(port) = u16::try_from(port).ok().filter(|&p| p != 0) else {
        return Err("invalid");
    };
    let mut out = Vec::with_capacity(addrs.len());
    for a in addrs {
        if a.contains(['\0', '[', ']', '%']) {
            return Err("invalid");
        }
        let Ok(ip) = a.parse::<IpAddr>() else {
            return Err("invalid");
        };
        out.push(SocketAddr::new(ip, port));
    }
    Ok(out)
}

/// One attempt's error as the failure it names.
pub fn dial_fail(e: &std::io::Error) -> DialFail {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::TimedOut => return DialFail::Timeout,
        K::ConnectionRefused => return DialFail::Refused,
        K::HostUnreachable | K::NetworkUnreachable => return DialFail::Unreachable,
        _ => {}
    }
    #[cfg(unix)]
    if matches!(
        e.raw_os_error(),
        Some(libc::EAFNOSUPPORT) | Some(libc::EPROTONOSUPPORT)
    ) {
        return DialFail::Unsupported;
    }
    // WSAEAFNOSUPPORT, WSAEPROTONOSUPPORT.
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(10047) | Some(10043)) {
        return DialFail::Unsupported;
    }
    DialFail::Io
}

/// Dial `targets` in order before `end` through `attempt` (given each
/// address and what is left of the end); the module doc has the rules and
/// the aggregate. A success completing at or after the end is dropped
/// (closed) and answered `timeout`.
pub fn dial_by<S>(
    targets: &[SocketAddr],
    end: Instant,
    attempt: &mut dyn FnMut(SocketAddr, Duration) -> std::io::Result<S>,
) -> Result<S, NetErr> {
    let mut seen_io = false;
    let mut seen_unreachable = false;
    let mut supported = 0usize;
    for sa in targets {
        let now = Instant::now();
        if now >= end {
            crate::fs::os_error_set(0);
            return Err("timeout");
        }
        let left = end - now;
        match attempt(*sa, left) {
            Ok(s) => {
                if Instant::now() >= end {
                    drop(s);
                    crate::fs::os_error_set(0);
                    return Err("timeout");
                }
                return Ok(s);
            }
            Err(e) => {
                let fail = dial_fail(&e);
                if fail == DialFail::Unsupported {
                    continue;
                }
                crate::fs::os_error_record(&e);
                supported += 1;
                match fail {
                    DialFail::Timeout => return Err("timeout"),
                    DialFail::Refused | DialFail::Unsupported => {}
                    DialFail::Unreachable => seen_unreachable = true,
                    DialFail::Io => seen_io = true,
                }
            }
        }
    }
    if supported == 0 {
        crate::fs::os_error_set(0);
        return Err("unsupported");
    }
    Err(if seen_io {
        "io"
    } else if seen_unreachable {
        "unreachable"
    } else {
        "refused"
    })
}

/// The absolute-end park loop of `net_read_bytes_until` and
/// `net_write_bytes_until`: the syscall (`attempt`) first; on "not yet",
/// `timeout` if `deadline` has passed, else one park (`wait`) against that
/// SAME deadline, and round again. A spurious wake, an interrupted wait or
/// a partial write re-parks against the deadline the call began with, so
/// nothing renews it, and a wait that keeps waking early cannot outlive it.
pub fn park_loop<T>(
    deadline: Option<Instant>,
    attempt: &mut dyn FnMut() -> Result<Option<T>, NetErr>,
    wait: &mut dyn FnMut(Option<Instant>) -> Result<(), NetErr>,
) -> Result<T, NetErr> {
    loop {
        if let Some(answer) = attempt()? {
            return Ok(answer);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err("timeout");
        }
        wait(deadline)?;
    }
}

/// The earlier of two optional deadlines.
pub fn earlier(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar, Mutex};

    fn leak(cap: usize) -> &'static Pool {
        Box::leak(Box::new(Pool::new(cap)))
    }

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    /// A gate the stalled lookups wait behind until a test opens it.
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<bool>, Condvar)>);

    impl Gate {
        fn wait(&self) {
            let (m, c) = &*self.0;
            let mut open = m.lock().unwrap();
            while !*open {
                open = c.wait(open).unwrap();
            }
        }
        fn open(&self) {
            let (m, c) = &*self.0;
            *m.lock().unwrap() = true;
            c.notify_all();
        }
    }

    fn resolve(
        pool: &'static Pool,
        lookup: impl FnOnce(&str) -> Result<Vec<IpAddr>, LookupFail> + Send + 'static,
        name: &str,
        within: Duration,
    ) -> Result<Vec<String>, NetErr> {
        resolve_by(
            pool,
            lookup,
            name,
            Instant::now() + within,
            &mut wait_answer,
        )
    }

    fn settle(pool: &Pool, want: usize) {
        let t0 = Instant::now();
        while pool.in_flight() != want && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(pool.in_flight(), want, "slots in flight");
    }

    /// resolve-literals-no-query (the runtime's leg): a literal answers
    /// itself without the lookup, and every refused shape is `invalid`
    /// before it.
    #[test]
    fn resolve_literals_no_query() {
        let pool = leak(4);
        let asked = Arc::new(AtomicUsize::new(0));
        for (name, want) in [
            ("127.0.0.1", Ok(vec!["127.0.0.1".to_string()])),
            ("::1", Ok(vec!["::1".to_string()])),
            ("", Err("invalid")),
            ("[::1]", Err("invalid")),
            ("fe80::1%1", Err("invalid")),
            ("127.0.0.1:80", Err("invalid")),
            ("host:80", Err("invalid")),
            ("a\0b", Err("invalid")),
        ] {
            let a = asked.clone();
            let got = resolve(
                pool,
                move |_| {
                    a.fetch_add(1, Ordering::SeqCst);
                    Ok(vec![v4(192, 0, 2, 1)])
                },
                name,
                Duration::from_secs(1),
            );
            assert_eq!(got, want, "{name:?}");
        }
        let at_limit = format!("{}.", "a".repeat(MAX_NAME - 1));
        assert_eq!(check_name(&at_limit), Ok(NameKind::Host));
        let past = format!("{}.", "a".repeat(MAX_NAME));
        assert_eq!(check_name(&past), Err("invalid"));
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "no literal or refusal looked up"
        );
        assert_eq!(end_within(0), None);
        assert_eq!(end_within(-5), None);
    }

    /// resolve-host-order: the resolver's order, each address once, at its
    /// first place; IPv6 in RFC 5952 text.
    #[test]
    fn resolve_host_order() {
        let pool = leak(4);
        let six = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let doc = IpAddr::V6("2001:db8:0:0:0:0:0:1".parse().unwrap());
        let got = resolve(
            pool,
            move |_| {
                Ok(vec![
                    six,
                    v4(127, 0, 0, 1),
                    six,
                    v4(10, 0, 0, 1),
                    v4(127, 0, 0, 1),
                    doc,
                ])
            },
            "order.test",
            Duration::from_secs(1),
        );
        assert_eq!(
            got,
            Ok(vec![
                "::1".to_string(),
                "127.0.0.1".to_string(),
                "10.0.0.1".to_string(),
                "2001:db8::1".to_string()
            ])
        );
    }

    /// resolve-temporary-not-negative: no such name is `not_found`; a
    /// temporary, server or system failure is `io`; nothing is remembered.
    #[test]
    fn resolve_temporary_not_negative() {
        let pool = leak(4);
        for (fail, want) in [
            (LookupFail::NoName, "not_found"),
            (LookupFail::Temporary, "io"),
            (LookupFail::Other(5), "io"),
        ] {
            let got = resolve(pool, move |_| Err(fail), "x.test", Duration::from_secs(1));
            assert_eq!(got, Err(want), "{fail:?}");
        }
        let empty = resolve(pool, |_| Ok(Vec::new()), "x.test", Duration::from_secs(1));
        assert_eq!(empty, Err("not_found"), "no usable address");
        let after = resolve(
            pool,
            |_| Ok(vec![v4(192, 0, 2, 9)]),
            "x.test",
            Duration::from_secs(1),
        );
        assert_eq!(
            after,
            Ok(vec!["192.0.2.9".to_string()]),
            "no failure is cached"
        );
        #[cfg(unix)]
        {
            assert_eq!(gai_fail(libc::EAI_NONAME), LookupFail::NoName);
            assert_eq!(gai_fail(libc::EAI_AGAIN), LookupFail::Temporary);
            assert_eq!(gai_fail(libc::EAI_FAIL), LookupFail::Temporary);
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
            assert_eq!(gai_fail(libc::EAI_NODATA), LookupFail::NoName);
            assert_eq!(lookup_tag(gai_fail(libc::EAI_AGAIN)), "io");
            assert_eq!(lookup_tag(gai_fail(libc::EAI_MEMORY)), "io");
        }
        settle(pool, 0);
    }

    /// resolve-budget-silent: a lookup that never answers ends at
    /// `timeout` within the one end, and its late answer reaches no later
    /// request.
    #[test]
    fn resolve_budget_silent() {
        let pool = leak(4);
        let gate = Gate::default();
        let g = gate.clone();
        let t0 = Instant::now();
        let silent = resolve(
            pool,
            move |_| {
                g.wait();
                Ok(vec![v4(192, 0, 2, 1)])
            },
            "silent.test",
            Duration::from_millis(150),
        );
        let spent = t0.elapsed();
        assert_eq!(silent, Err("timeout"));
        assert!(spent >= Duration::from_millis(150), "{spent:?}");
        // The gate never opens before this point, so an unbounded wait
        // never returns; a second of slack is for a loaded host (the hosted
        // macOS runner took 293 ms for this 150 ms budget).
        assert!(spent < Duration::from_millis(1150), "{spent:?}");
        gate.open();
        let next = resolve(
            pool,
            |_| Ok(vec![v4(198, 51, 100, 7)]),
            "next.test",
            Duration::from_secs(1),
        );
        assert_eq!(
            next,
            Ok(vec!["198.51.100.7".to_string()]),
            "the late answer reached nobody"
        );
        settle(pool, 0);
    }

    /// resolve-worker-cap: four stalled lookups hold the four slots; a
    /// fifth answers `io` at once and starts nothing; the slots come back
    /// when the host returns; and a process with four stalled lookups
    /// exits without waiting for them.
    #[test]
    fn resolve_worker_cap() {
        let pool = leak(MAX_LOOKUPS);
        let gate = Gate::default();
        for k in 0..MAX_LOOKUPS {
            let g = gate.clone();
            let got = resolve(
                pool,
                move |_| {
                    g.wait();
                    Ok(vec![v4(192, 0, 2, 1)])
                },
                &format!("stalled{k}.test"),
                Duration::from_millis(20),
            );
            assert_eq!(got, Err("timeout"));
        }
        assert_eq!(pool.in_flight(), MAX_LOOKUPS);
        let started = Arc::new(AtomicBool::new(false));
        let s = started.clone();
        let t0 = Instant::now();
        let fifth = resolve(
            pool,
            move |_| {
                s.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            },
            "fifth.test",
            Duration::from_secs(1),
        );
        assert_eq!(fifth, Err("io"));
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "{:?}",
            t0.elapsed()
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !started.load(Ordering::SeqCst),
            "the fifth lookup never started"
        );
        assert_eq!(pool.in_flight(), MAX_LOOKUPS, "no fifth slot");
        gate.open();
        settle(pool, 0);
        let after = resolve(
            pool,
            |_| Ok(vec![v4(192, 0, 2, 2)]),
            "after.test",
            Duration::from_secs(1),
        );
        assert_eq!(after, Ok(vec!["192.0.2.2".to_string()]));
        // The process's exit: a child of this test binary leaves four
        // lookups stalled for good and returns; it must be gone in well
        // under its own budget.
        let me = std::env::current_exe().expect("this test binary");
        let t1 = Instant::now();
        let status = std::process::Command::new(me)
            .args([
                "--exact",
                "resolve::tests::exit_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("WOLF_RESOLVE_EXIT_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run the exit child");
        assert!(status.success(), "{status}");
        assert!(
            t1.elapsed() < Duration::from_secs(5),
            "exit waited {:?}",
            t1.elapsed()
        );
    }

    /// Not a row: `resolve_worker_cap`'s child, a no-op unless asked.
    #[test]
    fn exit_child() {
        if std::env::var_os("WOLF_RESOLVE_EXIT_CHILD").is_none() {
            return;
        }
        let pool = leak(MAX_LOOKUPS);
        let gate = Gate::default();
        for k in 0..MAX_LOOKUPS {
            let g = gate.clone();
            let got = resolve(
                pool,
                move |_| {
                    g.wait();
                    Ok(Vec::new())
                },
                &format!("stuck{k}.test"),
                Duration::from_millis(10),
            );
            assert_eq!(got, Err("timeout"));
        }
        assert_eq!(pool.in_flight(), MAX_LOOKUPS);
    }

    fn sa(ip: IpAddr) -> SocketAddr {
        SocketAddr::new(ip, 9)
    }

    fn kind(k: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::from(k)
    }

    fn no_family() -> std::io::Error {
        #[cfg(unix)]
        {
            std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT)
        }
        #[cfg(not(unix))]
        {
            std::io::Error::from_raw_os_error(10047)
        }
    }

    /// Dial three addresses whose attempts answer `script` in turn.
    fn scripted(script: Vec<std::io::Result<()>>) -> (Result<(), NetErr>, usize) {
        let targets = [
            sa(v4(192, 0, 2, 1)),
            sa(v4(192, 0, 2, 2)),
            sa(v4(192, 0, 2, 3)),
        ];
        let n = script.len();
        let mut it = script.into_iter();
        let mut tried = 0;
        let got = dial_by(
            &targets[..n],
            Instant::now() + Duration::from_secs(5),
            &mut |_, _| {
                tried += 1;
                it.next().expect("an answer per attempt")
            },
        );
        (got, tried)
    }

    /// connect-error-aggregate: every permutation of the documented
    /// precedence, the kernel's own timeout, an end already passed, and a
    /// success after failures.
    #[test]
    fn connect_error_aggregate() {
        use std::io::ErrorKind as K;
        let refused = || Err(kind(K::ConnectionRefused));
        let host = || Err(kind(K::HostUnreachable));
        let net = || Err(kind(K::NetworkUnreachable));
        let other = || Err(kind(K::PermissionDenied));
        type Case = (Vec<std::io::Result<()>>, Result<(), NetErr>);
        let cases: Vec<Case> = vec![
            (vec![refused(), refused()], Err("refused")),
            (vec![host(), net()], Err("unreachable")),
            (vec![refused(), host()], Err("unreachable")),
            (vec![net(), refused()], Err("unreachable")),
            (vec![refused(), other()], Err("io")),
            (vec![other(), host()], Err("io")),
            (vec![host(), other(), refused()], Err("io")),
            (vec![Err(no_family()), refused()], Err("refused")),
            (vec![Err(no_family()), Err(no_family())], Err("unsupported")),
            (vec![Err(no_family()), other()], Err("io")),
            (vec![refused(), Ok(())], Ok(())),
        ];
        for (script, want) in cases {
            let shown = format!("{script:?}");
            let (got, _) = scripted(script);
            assert_eq!(got, want, "{shown}");
        }
        let (got, tried) = scripted(vec![refused(), Err(kind(K::TimedOut)), refused()]);
        assert_eq!(got, Err("timeout"), "the kernel's own timeout");
        assert_eq!(tried, 2, "no attempt after a timeout");
        let mut tried = 0;
        let past = dial_by::<()>(&[sa(v4(192, 0, 2, 1))], Instant::now(), &mut |_, _| {
            tried += 1;
            Ok(())
        });
        assert_eq!(past, Err("timeout"));
        assert_eq!(tried, 0, "an end already passed dials nothing");
    }

    /// connect-unreachable-name (the runtime's leg): host and network
    /// unreachable are `unreachable`, never `refused` or `io`.
    #[test]
    fn connect_unreachable_name() {
        use std::io::ErrorKind as K;
        assert_eq!(dial_fail(&kind(K::HostUnreachable)), DialFail::Unreachable);
        assert_eq!(
            dial_fail(&kind(K::NetworkUnreachable)),
            DialFail::Unreachable
        );
        #[cfg(unix)]
        {
            assert_eq!(
                dial_fail(&std::io::Error::from_raw_os_error(libc::EHOSTUNREACH)),
                DialFail::Unreachable
            );
            assert_eq!(
                dial_fail(&std::io::Error::from_raw_os_error(libc::ENETUNREACH)),
                DialFail::Unreachable
            );
        }
        let (got, _) = scripted(vec![Err(kind(K::HostUnreachable))]);
        assert_eq!(got, Err("unreachable"));
    }

    /// connect-budget-shared (the runtime's leg): the second attempt is
    /// given only what the first left of the one end, so the whole call
    /// ends at that end.
    #[test]
    fn connect_budget_shared() {
        use std::io::ErrorKind as K;
        let targets = [sa(v4(192, 0, 2, 1)), sa(v4(192, 0, 2, 2))];
        let t0 = Instant::now();
        let mut given = Vec::new();
        let got = dial_by::<()>(&targets, t0 + Duration::from_millis(400), &mut |a, left| {
            given.push(left);
            if a == targets[0] {
                std::thread::sleep(Duration::from_millis(150));
                Err(kind(K::ConnectionRefused))
            } else {
                std::thread::sleep(left);
                Err(kind(K::TimedOut))
            }
        });
        let spent = t0.elapsed();
        assert_eq!(got, Err("timeout"));
        assert_eq!(given.len(), 2);
        assert!(
            given[1] <= Duration::from_millis(260),
            "second attempt given {:?}",
            given[1]
        );
        // The given budget above is what tells one end from a fresh one
        // per attempt; the total only has to end near the one end, with a
        // second of slack for a loaded host (the hosted macOS runner took
        // 557 ms for this 400 ms end).
        assert!(spent < Duration::from_millis(1400), "{spent:?}");
    }

    /// connect-address-validation (the runtime's leg): the whole list is
    /// checked before any dial.
    #[test]
    fn connect_address_validation() {
        assert_eq!(check_addrs(&[], 80), Err("invalid"));
        assert_eq!(check_addrs(&["127.0.0.1"], 0), Err("invalid"));
        assert_eq!(check_addrs(&["127.0.0.1"], 65536), Err("invalid"));
        assert_eq!(check_addrs(&["127.0.0.1"], -1), Err("invalid"));
        for bad in [
            "localhost",
            "[::1]",
            "fe80::1%1",
            "127.0.0.1:80",
            "",
            "127.0.0.1\0",
        ] {
            assert_eq!(
                check_addrs(&["127.0.0.1", bad], 80),
                Err("invalid"),
                "{bad:?}"
            );
        }
        assert_eq!(
            check_addrs(&["127.0.0.1", "::1"], 443),
            Ok(vec![
                SocketAddr::new(v4(127, 0, 0, 1), 443),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443)
            ])
        );
    }

    /// What one run of the park loop did: the deadline it was given, its
    /// answer, and for each wait the deadline passed on and the moment it
    /// came back.
    struct Parks {
        deadline: Instant,
        got: Result<(), NetErr>,
        waits: Vec<(Option<Instant>, Instant)>,
        ended: Instant,
    }

    /// A loop under test, as [`park_loop`] is called.
    type ParkLoop = fn(
        Option<Instant>,
        &mut dyn FnMut() -> Result<Option<()>, NetErr>,
        &mut dyn FnMut(Option<Instant>) -> Result<(), NetErr>,
    ) -> Result<(), NetErr>;

    /// Run `park` with nothing ever ready and waits that come back after
    /// `early`, or only once the deadline has passed when that is `None`.
    /// A host can hold the thread until the deadline is gone before the loop
    /// has waited at all; such a run says nothing, so it is made again with
    /// twice the time until the loop has waited `least` times.
    fn park_for_nothing(
        park: ParkLoop,
        budget: Duration,
        early: Option<Duration>,
        least: usize,
    ) -> Parks {
        let mut budget = budget;
        loop {
            let deadline = Instant::now() + budget;
            let mut waits = Vec::new();
            let got = park(Some(deadline), &mut || Ok(None), &mut |d| {
                std::thread::sleep(
                    early.unwrap_or_else(|| deadline.saturating_duration_since(Instant::now())),
                );
                waits.push((d, Instant::now()));
                Ok(())
            });
            let ended = Instant::now();
            if waits.len() >= least {
                return Parks {
                    deadline,
                    got,
                    waits,
                    ended,
                };
            }
            budget *= 2;
        }
    }

    /// What is wrong with a run, if anything. The time a run took is not
    /// judged: a host that stops the thread makes it long. What the loop
    /// did is: once a wait has come back at or after the deadline, the loop
    /// may not wait again, however long the host took over any step.
    fn park_fault(run: &Parks) -> Option<&'static str> {
        let before_last = &run.waits[..run.waits.len() - 1];
        if run.got != Err("timeout") {
            Some("the loop did not answer timeout")
        } else if run.ended < run.deadline {
            Some("the loop ended before its deadline")
        } else if run.waits.iter().any(|(d, _)| *d != Some(run.deadline)) {
            Some("a wait renewed the deadline")
        } else if before_last.iter().any(|(_, back)| *back >= run.deadline) {
            Some("the loop waited again after its deadline")
        } else {
            None
        }
    }

    /// deadline-eintr-ready-race: wakes that find nothing, early or
    /// interrupted, re-park against the deadline the call began with; the
    /// loop ends at its first look past that deadline, never renewed.
    #[test]
    fn deadline_eintr_ready_race() {
        let ms = Duration::from_millis;
        // Waits that come back early, and one that sleeps through the
        // deadline, as it does on a host that is held up.
        for (early, least) in [(Some(ms(7)), 2), (Some(ms(30)), 2), (None, 1)] {
            let run = park_for_nothing(park_loop::<()>, ms(100), early, least);
            assert_eq!(park_fault(&run), None, "waits of {early:?}");
        }
        assert_eq!(earlier(None, None), None);
        let a = Instant::now();
        let b = a + Duration::from_millis(5);
        assert_eq!(earlier(Some(b), Some(a)), Some(a));
        assert_eq!(earlier(None, Some(b)), Some(b));
    }

    /// The faults the row above is there for, each made on purpose.
    #[test]
    fn a_park_loop_that_outlives_its_deadline_is_caught() {
        fn waits_once_more(
            deadline: Option<Instant>,
            attempt: &mut dyn FnMut() -> Result<Option<()>, NetErr>,
            wait: &mut dyn FnMut(Option<Instant>) -> Result<(), NetErr>,
        ) -> Result<(), NetErr> {
            let got = park_loop(deadline, attempt, wait);
            wait(deadline)?;
            got
        }
        fn renews(
            deadline: Option<Instant>,
            attempt: &mut dyn FnMut() -> Result<Option<()>, NetErr>,
            wait: &mut dyn FnMut(Option<Instant>) -> Result<(), NetErr>,
        ) -> Result<(), NetErr> {
            park_loop(deadline, attempt, &mut |d| {
                wait(d.map(|d| d + Duration::from_millis(1)))
            })
        }
        fn gives_up_early(
            deadline: Option<Instant>,
            attempt: &mut dyn FnMut() -> Result<Option<()>, NetErr>,
            wait: &mut dyn FnMut(Option<Instant>) -> Result<(), NetErr>,
        ) -> Result<(), NetErr> {
            attempt()?;
            wait(deadline)?;
            Err("timeout")
        }
        let ms = Duration::from_millis;
        // The first wait comes back past the deadline, so the second is
        // always one too many.
        let run = park_for_nothing(waits_once_more, ms(20), None, 2);
        assert_eq!(
            park_fault(&run),
            Some("the loop waited again after its deadline")
        );
        let run = park_for_nothing(renews, ms(20), Some(ms(7)), 1);
        assert_eq!(park_fault(&run), Some("a wait renewed the deadline"));
        // An hour away: no stall reaches it.
        let run = park_for_nothing(gives_up_early, ms(3_600_000), Some(ms(1)), 1);
        assert_eq!(park_fault(&run), Some("the loop ended before its deadline"));
    }
}
