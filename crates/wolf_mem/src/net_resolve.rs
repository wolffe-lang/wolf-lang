//! The checked machine's bounded resolver and numeric dial
//! (`[os.net.resolve]`, `[os.net.connect.addrs]`): the HAND MIRROR of
//! `wolf_rt::resolve`. wolf_mem and wolf_rt may not see each other (the
//! locked graph, D15), so the rules are implemented here directly, call for
//! call, and the driver's `net_parity` test pins every table and scripted
//! outcome of the two against each other.
//!
//! One difference of shape, none of meaning: the runtime's resolver waits
//! for its worker inside one call; the checked machine starts the lookup
//! ([`begin`]), waits itself so that its other tasks run between polls
//! (`[exec.checked.task]`), and hands the answer to [`finish`].

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A row tag.
pub type Tag = &'static str;

/// The longest name handed to the resolver, in bytes, a trailing dot
/// included.
pub const MAX_NAME: usize = 253;

/// The most lookups one process has in flight at once.
pub const MAX_LOOKUPS: usize = 4;

/// The furthest end any call keeps (about a century).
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
    /// No such name: `not_found`.
    NoName,
    /// A temporary or server failure: `io`.
    Temporary,
    /// Anything else, with the host's error number when there is one: `io`.
    Other(i32),
}

/// How one dial attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialFail {
    /// The end, or the kernel's own connect timeout.
    Timeout,
    /// Nobody listening.
    Refused,
    /// A host or network unreachable.
    Unreachable,
    /// The host has no such address family.
    Unsupported,
    /// Anything else.
    Io,
}

/// Check a name before any lookup.
pub fn check_name(name: &str) -> Result<NameKind, Tag> {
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
    // SAFETY: the list getaddrinfo answered; freed once below.
    let first = unsafe { addrs_of(res) }.into_iter().next();
    unsafe { libc::freeaddrinfo(res) };
    first
}

#[cfg(not(unix))]
fn numeric(name: &str) -> Option<IpAddr> {
    name.parse().ok()
}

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

/// The host resolver, with `net_connect`'s hints.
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
    // SAFETY: the list getaddrinfo answered; freed once below.
    let addrs = unsafe { addrs_of(res) };
    unsafe { libc::freeaddrinfo(res) };
    Ok(addrs)
}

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
pub fn lookup_tag(fail: LookupFail) -> Tag {
    match fail {
        LookupFail::NoName => "not_found",
        LookupFail::Temporary | LookupFail::Other(_) => "io",
    }
}

/// The lookup slots one process has.
#[derive(Debug)]
pub struct Pool {
    in_flight: AtomicUsize,
    cap: usize,
}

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

    fn admit(&'static self) -> Option<Slot> {
        self.in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.cap).then_some(n + 1)
            })
            .ok()
            .map(|_| Slot(self))
    }
}

/// The checked machine's lookup slots (one process, the `wolf` running it).
pub static POOL: Pool = Pool::new(MAX_LOOKUPS);

/// A worker's channel.
pub type Pending = std::sync::mpsc::Receiver<Result<Vec<IpAddr>, LookupFail>>;

/// A started resolution.
#[derive(Debug)]
pub enum Begun {
    /// A literal: no lookup.
    Literal(IpAddr),
    /// A lookup on a worker holding one slot.
    Pending(Pending),
}

/// Check `name`, then start its lookup on a worker holding one of `pool`'s
/// slots, or answer a literal. `io` when every slot is held or no thread
/// can start. The caller has checked the end in between.
pub fn begin<L>(pool: &'static Pool, lookup: L, name: &str) -> Result<Begun, Tag>
where
    L: FnOnce(&str) -> Result<Vec<IpAddr>, LookupFail> + Send + 'static,
{
    match check_name(name)? {
        NameKind::Literal(ip) => Ok(Begun::Literal(ip)),
        NameKind::Host => {
            let Some(slot) = pool.admit() else {
                return Err("io");
            };
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let owned = name.to_owned();
            let spawned = std::thread::Builder::new()
                .name("wolf-checked-resolve".into())
                .spawn(move || {
                    let held = slot;
                    let answer = lookup(&owned);
                    let _ = tx.send(answer);
                    drop(held);
                });
            if spawned.is_err() {
                return Err("io");
            }
            Ok(Begun::Pending(rx))
        }
    }
}

/// Start `dial` on a host thread of its own; its answer comes on the
/// channel. `Err` is the host's refusal of the thread.
pub(crate) fn dial_thread<S: Send + 'static>(
    dial: impl FnOnce() -> std::io::Result<S> + Send + 'static,
) -> std::io::Result<std::sync::mpsc::Receiver<std::io::Result<S>>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("wolf-checked-dial".into())
        .spawn(move || {
            let _ = tx.send(dial());
        })?;
    Ok(rx)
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

/// The answer as the row the runtime gives: the end checked once more,
/// each address once, `not_found` for none.
pub fn finish(answer: Answer, end: Instant) -> Result<Vec<String>, Tag> {
    let addrs = match answer {
        Answer::Got(Ok(a)) => a,
        Answer::Got(Err(fail)) => return Err(lookup_tag(fail)),
        Answer::Late => return Err("timeout"),
        Answer::Lost => return Err("io"),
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

/// The end `within_ms` from now, clamped at [`FAR`]; `None` for zero or
/// less.
pub fn end_within(within_ms: i64) -> Option<Instant> {
    let ms = u64::try_from(within_ms).ok().filter(|&m| m > 0)?;
    let span = Duration::from_millis(ms).min(FAR);
    let now = Instant::now();
    Some(now.checked_add(span).unwrap_or(now + FAR))
}

/// The end an `until_ms` reading names on the anchor `t0` the machine's
/// `time_now_ms` counts from; `None` when already reached.
pub fn end_of(t0: Instant, until_ms: i64) -> Option<Instant> {
    let ms = u64::try_from(until_ms).ok()?;
    let now = Instant::now();
    let far = now + FAR;
    let end = t0
        .checked_add(Duration::from_millis(ms))
        .map_or(far, |t| t.min(far));
    (now < end).then_some(end)
}

/// The earlier of two optional deadlines.
pub fn earlier(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// Check a dial's whole input before any dial.
pub fn check_addrs(addrs: &[&str], port: i64) -> Result<Vec<SocketAddr>, Tag> {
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
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(10047) | Some(10043)) {
        return DialFail::Unsupported;
    }
    DialFail::Io
}

/// Dial `targets` in order before `end` through `attempt`; the runtime's
/// rules and aggregate. `Err` carries the row and the last attempt's error
/// (`None` for the end, or when no attempt was made), whose number the
/// machine keeps (`[os.fs.error]`).
pub fn dial_by<S>(
    targets: &[SocketAddr],
    end: Instant,
    attempt: &mut dyn FnMut(SocketAddr, Duration) -> std::io::Result<S>,
) -> Result<S, (Tag, Option<std::io::Error>)> {
    let mut seen_io = false;
    let mut seen_unreachable = false;
    let mut supported = 0usize;
    let mut last = None;
    for sa in targets {
        let now = Instant::now();
        if now >= end {
            return Err(("timeout", None));
        }
        let left = end - now;
        match attempt(*sa, left) {
            Ok(s) => {
                if Instant::now() >= end {
                    drop(s);
                    return Err(("timeout", None));
                }
                return Ok(s);
            }
            Err(e) => {
                let fail = dial_fail(&e);
                if fail == DialFail::Unsupported {
                    continue;
                }
                supported += 1;
                match fail {
                    DialFail::Timeout => return Err(("timeout", Some(e))),
                    DialFail::Refused | DialFail::Unsupported => {}
                    DialFail::Unreachable => seen_unreachable = true,
                    DialFail::Io => seen_io = true,
                }
                last = Some(e);
            }
        }
    }
    if supported == 0 {
        return Err(("unsupported", None));
    }
    let tag = if seen_io {
        "io"
    } else if seen_unreachable {
        "unreachable"
    } else {
        "refused"
    };
    Err((tag, last))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn leak(cap: usize) -> &'static Pool {
        Box::leak(Box::new(Pool::new(cap)))
    }

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    /// `[conc.task.helper]` on the checked machine: a panic in the thread of
    /// a lookup or of a dial, in a child that is this test binary again, ends
    /// it with the runtime's one line and the runtime's status.
    #[cfg(unix)]
    #[test]
    fn a_panic_in_a_helper_thread_ends_the_program() {
        use std::os::unix::process::ExitStatusExt as _;
        const ROW: &str = "WOLF_CHECKED_HELPER";
        let threads = ["wolf-checked-resolve", "wolf-checked-dial"];
        if let Ok(thread) = std::env::var(ROW) {
            if thread == threads[0] {
                let _ = begin(leak(1), |_| panic!("planted"), "planted.test");
            } else {
                let _ = dial_thread(|| -> std::io::Result<()> { panic!("planted") });
            }
            std::thread::sleep(Duration::from_secs(3));
            std::process::exit(0);
        }
        for thread in threads {
            let o = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "net_resolve::tests::a_panic_in_a_helper_thread_ends_the_program",
                    "--nocapture",
                ])
                .env(ROW, thread)
                .output()
                .expect("the child");
            let err = String::from_utf8_lossy(&o.stderr).into_owned();
            assert_eq!(o.status.signal(), Some(libc::SIGABRT), "{thread}: {err}");
            let line = format!(
                "wolf-rt: the runtime's own thread {thread} panicked, so the program ends: planted ("
            );
            assert!(
                err.starts_with(&line) && err.matches('\n').count() == 1,
                "{err}"
            );
        }
    }

    /// resolve-worker-cap (the checked machine's leg): four stalled
    /// lookups hold the slots, a fifth is `io` and starts nothing, and the
    /// slots come back.
    #[test]
    fn resolve_worker_cap() {
        let pool = leak(MAX_LOOKUPS);
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Arc::new(std::sync::Mutex::new(gate_rx));
        let mut pending = Vec::new();
        for k in 0..MAX_LOOKUPS {
            let g = gate.clone();
            let begun = begin(
                pool,
                move |_| {
                    let _ = g.lock().unwrap().recv();
                    Ok(vec![v4(192, 0, 2, 1)])
                },
                &format!("stalled{k}.test"),
            );
            pending.push(begun.expect("a slot"));
        }
        assert_eq!(pool.in_flight(), MAX_LOOKUPS);
        let fifth = begin(pool, |_| Ok(Vec::new()), "fifth.test");
        assert!(matches!(fifth, Err("io")), "{fifth:?}");
        drop(pending);
        drop(gate_tx);
        let t0 = Instant::now();
        while pool.in_flight() != 0 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(pool.in_flight(), 0);
    }

    /// resolve-temporary-not-negative (the checked machine's leg).
    #[test]
    fn resolve_temporary_not_negative() {
        let end = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            finish(Answer::Got(Err(LookupFail::NoName)), end),
            Err("not_found")
        );
        assert_eq!(
            finish(Answer::Got(Err(LookupFail::Temporary)), end),
            Err("io")
        );
        assert_eq!(
            finish(Answer::Got(Err(LookupFail::Other(5))), end),
            Err("io")
        );
        assert_eq!(finish(Answer::Got(Ok(Vec::new())), end), Err("not_found"));
        assert_eq!(finish(Answer::Late, end), Err("timeout"));
        assert_eq!(finish(Answer::Lost, end), Err("io"));
    }
}
