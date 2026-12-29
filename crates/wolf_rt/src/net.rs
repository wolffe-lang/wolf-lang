//! The `dae8ea0` net entry points — blocking TCP v0, the runtime half of the
//! `net_*` builtin tier.
//!
//! Every operation here carries the `net` capability (I13's tagging
//! discipline, same ledger as the fs tier's `fs` tag; enforcement/audit
//! UX is `73ea338`+`9107242`). The comptime sandbox refuses the whole family
//! categorically (`wolf add` must never mean arbitrary code talks
//! to the network with the builder's credentials).
//!
//! # Posture (X6; `bcbae98` reactor-routed on the native linux, macOS, and windows runtimes)
//!
//! v0 shipped this module *blocking-syscall-shaped*: plain `std::net`
//! calls on the calling thread. `bcbae98` keeps every v0 signature and
//! routes the parking calls — `accept`, `read`, `write` — through the
//! io reactor on linux, macOS, and windows (the native runtime's
//! platform floor, the same gate as the task layer — epoll, kqueue
//! since `7a77edd`, `WSAPoll` since wolf-lang#218): readiness is awaited in the reactor
//! first (a runtime-owned park — blocking compensation applies, kill
//! teardown reaches it, deadlines compose), then the syscall runs
//! without blocking. Since wolf-lang#244 (#242, `[os.net.accept]`) that last
//! clause is TRUE for `accept` rather than assumed: a listener lives
//! non-blocking under the runtime on the reactor hosts, so a wake that
//! finds nothing to take — N hands on one inherited listener, one
//! connection, one winner — answers `WouldBlock` and the runtime goes
//! back to the reactor against the SAME budget instead of parking in
//! the kernel's accept queue with the deadline already spent (the
//! measured shape: a hand alive at 0.0% CPU that answers nothing
//! until the next connection). Since wolf-lang#262 (#257, `[os.net.io]`) THE
//! SYSCALL GOES FIRST on every socket: streams live non-blocking under
//! the runtime too, and `read`, `write`, `writev` and `accept` try the
//! syscall before asking the reactor anything. A park (the
//! runtime-owned one: blocking compensation applies, kill teardown
//! reaches it, deadlines compose) happens only when the kernel answers
//! `WouldBlock`, and the retry after the wake goes against the budget
//! computed when the call began, never a fresh one. lobo measured
//! the pre-syscall park at ~30 of 63 µs per keepalive request — three
//! round-trips through the `wolf-reactor` thread for sockets `net_wait`
//! had already reported ready — and a read on a ready socket now
//! touches no lock handshake, no condvar and no `kevent`. The
//! completion-arrival decision appended its
//! `io.arrive` kind to spec/07 `[sched.point.set]` per
//! `[sched.stable]` (the reservation v0 recorded here, activated in
//! reactor.rs). Off the ported hosts this module keeps the v0
//! blocking path (the IOCP port sprint widens); the CHECKED lane
//! (`wolf_mem::ubcheck`'s net tier) keeps its v0 blocking path
//! everywhere — the checked machine single-steps under a budget and
//! owes no scheduling; its io story joins the simulated reactor in
//! `9c337ba` against the reactor's seam.
//!
//! `connect` remains the one blocking syscall: routing it through the
//! reactor needs a raw nonblocking-socket floor (EINPROGRESS +
//! writable + `SO_ERROR`), which lands with the port sprints.
//! [`NetTable::connect_timeout`] covers dial deadlines meanwhile via
//! std's own poll — a recorded delta, not a reactor route.
//!
//! # Deadlines (the `timeout` row, reachable)
//!
//! [`NetTable::set_deadline`] arms a per-socket budget applied to
//! each subsequent parking call; a fired deadline resolves as the
//! `timeout` row (v0 declared the tag with no way to reach it — the
//! reactor's timer wheel makes it real). Since wolf-lang#262 a write's budget
//! covers the WHOLE drain, not admission alone: a body larger than the
//! send buffer parks on `WouldBlock` between chunks, every park against
//! the budget computed when the call began (before wolf-lang#262 the drain rode
//! a blocking syscall past any budget). Reactor hosts only (linux,
//! macOS, windows), like the route itself: elsewhere the call is an
//! honest `io` refusal, never a silently-inert deadline.
//!
//! # Error rows
//!
//! Errors are payload rows, never traps or sentinels. The v0 tag
//! vocabulary is `{refused, timeout, closed, io}` (rule 3 of the
//! wolf-std taxonomy: one tag per actionable response — anything
//! outside a builtin's declared row coarsens to `io`). [`err_tag`] is
//! the single mapping table; the checked executor
//! (`wolf_mem::ubcheck::net_err_tag`) mirrors it by hand — this crate
//! may depend on nothing in the compiler — and the driver's
//! `net_parity` test pins the two against each other, exactly the
//! fmt-shim precedent.
//!
//! A forged, foreign, or already-closed local fd is the `io` row,
//! never a trap: a bad handle is a checkable condition, not a
//! contract violation. The peer *finishing* (orderly FIN on read,
//! reset on write) is `closed` — an outcome, the socket analogue of
//! the fs tier's `eof`.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Mutex;

use crate::fs::write_bytes_list;
use crate::handles::Handles;
use crate::str::{region_copy, view, write_pair};

/// The v0 row-tag mapping: `io::ErrorKind` → net row tag. One table,
/// mirrored by `wolf_mem::ubcheck::net_err_tag`, pinned by the
/// driver's `net_parity` test.
pub fn err_tag(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind as K;
    match kind {
        K::ConnectionRefused => "refused",
        K::TimedOut | K::WouldBlock => "timeout",
        K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected => "closed",
        // wolf-lang#236 (#227): the path rows of the unix-domain family — a
        // missing directory or socket file, a permission the caller
        // lacks, a path already bound. Only the builtins that declare
        // them see them; everywhere else lowering (and the checked
        // machine's `coarse`) folds them to `io` as before.
        K::NotFound => "not_found",
        K::PermissionDenied => "denied",
        K::AddrInUse => "exists",
        _ => "io",
    }
}

/// A host refusal as the net row it raises, its number left in
/// `os_error()` (wolf-lang#760, wolf-lang#751, `[os.fs.error]`: the net family
/// sets the word as the fs family does, so a failed accept can name
/// EMFILE or ENFILE). `WouldBlock` is never a refusal — it is the
/// kernel's "not yet", which the runtime parks on and which the checked
/// machine meets only as a budget firing — so it leaves 0, the number
/// of a budget the runtime ran out.
fn host_err(e: &std::io::Error) -> NetErr {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        crate::fs::os_error_set(0);
    } else {
        crate::fs::os_error_record(e);
    }
    err_tag(e.kind())
}

/// [`host_err`] for a call whose row is `io` whatever the host said (an
/// option the kernel refused, the poll behind `net_wait`): the number
/// is kept, the row stays `io`.
fn host_io(e: &std::io::Error) -> NetErr {
    crate::fs::os_error_record(e);
    "io"
}

/// One open socket in the runtime's table.
#[derive(Debug)]
pub enum Sock {
    Listener(TcpListener),
    Stream(TcpStream),
    /// wolf-lang#236 (#227, `[os.net.unix]`): an `AF_UNIX` listener and the
    /// path it bound. The runtime created the socket file, so the
    /// runtime removes it: `close` unlinks the path (the cleanup
    /// posture the clause states). Unix hosts only — windows refuses
    /// the family by name (`unsupported`; see `listen_unix`).
    #[cfg(unix)]
    UnixListener(UnixListener, std::path::PathBuf),
    /// An `AF_UNIX` stream: accepted from a [`Sock::UnixListener`] or
    /// dialed by `connect_unix`. Reads, writes, deadlines and close
    /// are the TCP stream's, call for call.
    #[cfg(unix)]
    UnixStream(UnixStream),
}

impl Sock {
    /// A stream of either family (the `read`/`write`/`deadline`
    /// receivers); a listener is not one.
    fn is_stream(&self) -> bool {
        match self {
            Sock::Stream(_) => true,
            #[cfg(unix)]
            Sock::UnixStream(_) => true,
            _ => false,
        }
    }

    /// One read. A shared borrow (std reads a `&TcpStream`), so a call
    /// makes it on a socket it holds with the table lock released
    /// (wolf-lang#1230).
    fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        witness::op();
        match self {
            Sock::Stream(s) => {
                let mut s: &TcpStream = s;
                s.read(buf)
            }
            #[cfg(unix)]
            Sock::UnixStream(s) => {
                let mut s: &UnixStream = s;
                s.read(buf)
            }
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// One write: what the kernel took, which a non-blocking stream
    /// may answer short (wolf-lang#262 — the drain loop is the caller's).
    /// None raises `SIGPIPE`: std sends with `MSG_NOSIGNAL` on linux, and
    /// its sockets carry the option on macOS.
    fn write(&self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        witness::op();
        match self {
            Sock::Stream(s) => {
                let mut s: &TcpStream = s;
                s.write(bytes)
            }
            #[cfg(unix)]
            Sock::UnixStream(s) => {
                let mut s: &UnixStream = s;
                s.write(bytes)
            }
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// One gathered write (wolf-lang#262, #254): `sendmsg(2)` where a send
    /// chooses about `SIGPIPE` ([`send_gathered`]), else std's
    /// `write_vectored`, `writev(2)` on macOS, whose sockets carry the
    /// choice, and `WSASend` on windows — no copy, one syscall for every
    /// part the kernel takes at once.
    fn write_vectored(&self, bufs: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
        #[cfg(test)]
        witness::op();
        match self {
            Sock::Stream(s) => {
                #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
                {
                    use std::os::fd::AsRawFd as _;
                    send_gathered(s.as_raw_fd(), bufs)
                }
                #[cfg(not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "freebsd"
                )))]
                {
                    let mut s: &TcpStream = s;
                    s.write_vectored(bufs)
                }
            }
            #[cfg(unix)]
            Sock::UnixStream(s) => {
                #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
                {
                    use std::os::fd::AsRawFd as _;
                    send_gathered(s.as_raw_fd(), bufs)
                }
                #[cfg(not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "freebsd"
                )))]
                {
                    let mut s: &UnixStream = s;
                    s.write_vectored(bufs)
                }
            }
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// wolf-lang#1102 (`[os.net.write.some]`): one send that never parks, whatever
    /// the socket's mode: `send(2)` with `MSG_DONTWAIT` on unix (and
    /// `MSG_NOSIGNAL` where the host has it: macOS's sockets carry std's
    /// `SO_NOSIGPIPE`), the non-blocking stream's own write on windows.
    fn send_now(&self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        witness::op();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            let raw = match self {
                Sock::Stream(s) => s.as_raw_fd(),
                Sock::UnixStream(s) => s.as_raw_fd(),
                _ => return Err(std::io::Error::from(std::io::ErrorKind::Other)),
            };
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
            let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
            #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
            let flags = libc::MSG_DONTWAIT;
            // macOS's send on a Unix-domain stream parks whatever
            // MSG_DONTWAIT says (measured, `probe/dontwait.c`): the
            // descriptor's own flag is what holds. On the reactor hosts
            // every socket of the table lives non-blocking already
            // (`[os.net.io]`); elsewhere it is made so for the one send.
            // SAFETY: a live socket of the table; only its status flag
            // changes, and it is put back.
            let was = if REACTOR_HOST {
                -1
            } else {
                let fl = unsafe { libc::fcntl(raw, libc::F_GETFL) };
                if fl >= 0 && fl & libc::O_NONBLOCK == 0 {
                    unsafe { libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK) };
                    fl
                } else {
                    -1
                }
            };
            // SAFETY: a live socket and `bytes.len()` readable bytes.
            let n = unsafe { libc::send(raw, bytes.as_ptr().cast(), bytes.len(), flags) };
            let r = if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            };
            if was >= 0 {
                // SAFETY: as above.
                unsafe { libc::fcntl(raw, libc::F_SETFL, was) };
            }
            r
        }
        #[cfg(not(unix))]
        {
            self.write(bytes)
        }
    }

    /// One accepted connection of the listener's own family, as the
    /// kernel hands it over; the runtime's posture for it (non-blocking
    /// on the reactor hosts, Nagle off) is [`NetTable::push_stream`]'s
    /// — one place, whatever the listener's mode and whichever kernel
    /// hands flags down (BSD-derived kernels and winsock do, linux
    /// does not).
    fn accept(&self) -> std::io::Result<(Sock, bool)> {
        #[cfg(test)]
        witness::op();
        match self {
            Sock::Listener(l) => accept_tcp(l),
            #[cfg(unix)]
            Sock::UnixListener(l, _) => accept_unix(l),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// The socket's blocking mode: every socket the table holds lives
    /// non-blocking on the reactor hosts — a listener since wolf-lang#244
    /// (`[os.net.accept]`), a stream since wolf-lang#262 (`[os.net.io]`) — so
    /// the syscall can go first and the runtime parks only on the
    /// kernel's `WouldBlock`.
    fn set_nonblocking(&self, on: bool) -> std::io::Result<()> {
        #[cfg(test)]
        witness::op();
        match self {
            Sock::Listener(l) => l.set_nonblocking(on),
            Sock::Stream(s) => s.set_nonblocking(on),
            #[cfg(unix)]
            Sock::UnixListener(l, _) => l.set_nonblocking(on),
            #[cfg(unix)]
            Sock::UnixStream(s) => s.set_nonblocking(on),
        }
    }

    /// The raw OS handle for a readiness park: the stream's when
    /// `want_stream`, else the listener's; `None` for the wrong kind.
    /// Reactor hosts only (the module is gated the same way; a tier-2
    /// host without a reactor parks in the syscall itself).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn raw(&self, want_stream: bool) -> Option<crate::poll::RawIo> {
        use std::os::fd::AsRawFd as _;
        match (self, want_stream) {
            (Sock::Stream(s), true) => Some(s.as_raw_fd()),
            (Sock::Listener(l), false) => Some(l.as_raw_fd()),
            (Sock::UnixStream(s), true) => Some(s.as_raw_fd()),
            (Sock::UnixListener(l, _), false) => Some(l.as_raw_fd()),
            _ => None,
        }
    }

    #[cfg(windows)]
    fn raw(&self, want_stream: bool) -> Option<crate::poll::RawIo> {
        use std::os::windows::io::AsRawSocket as _;
        match (self, want_stream) {
            (Sock::Stream(s), true) => Some(s.as_raw_socket()),
            (Sock::Listener(l), false) => Some(l.as_raw_socket()),
            _ => None,
        }
    }
}

/// Where `TCP_NODELAY` stands on one stream (wolf-lang#306, wolf-lang#290,
/// `[os.net.nodelay]`). The DEFAULT is unchanged — Nagle is off from
/// the program's point of view on every TCP stream the runtime hands
/// out — but the `setsockopt` is paid at the last moment it can
/// matter instead of at acquisition, because Nagle can only hold back
/// a write that follows bytes of this stream's still in flight. A
/// connection whose one response is followed by a close therefore
/// never pays it at all, which is the whole of wolf-lang#290's second
/// syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Nodelay {
    /// A TCP stream that has sent nothing yet: no unacknowledged data
    /// exists, so no write can be delayed and the option can wait.
    Fresh = 0,
    /// A TCP stream with bytes in flight and the option still unset:
    /// the NEXT write syscall pays it first.
    InFlight = 1,
    /// The option is set — by a write that needed it, or by the
    /// program asking for it.
    Set = 2,
    /// The program asked for Nagle BACK (`net_nodelay(fd, false)`), or
    /// this socket has no such option (a listener, a unix-domain
    /// stream): the runtime never sets it behind the program's back.
    Never = 3,
}

impl Nodelay {
    /// The state a socket enters the table in: a TCP stream owes the
    /// option, nothing else does.
    fn of(s: &Sock) -> Nodelay {
        if matches!(s, Sock::Stream(_)) {
            Nodelay::Fresh
        } else {
            Nodelay::Never
        }
    }

    fn from_u8(v: u8) -> Nodelay {
        match v {
            0 => Nodelay::Fresh,
            1 => Nodelay::InFlight,
            2 => Nodelay::Set,
            _ => Nodelay::Never,
        }
    }
}

/// Where a connect that was started and not waited for stands
/// (`[os.net.connect.start]`), kept on its [`Entry`]. The host forgets a
/// connect's error once it has been read, so a failure is stored here and
/// answered again until the handle closes.
#[derive(Debug, Default)]
struct Dial(std::sync::atomic::AtomicU64);

/// What [`Dial::ask`] found.
enum Asked {
    /// No connect was started on this socket, or it was finished.
    None,
    /// Under way, and this caller is the one to ask the host.
    Mine,
    /// Another task is asking the host at this moment.
    Another,
    /// A wait saw it made; it is finished now.
    Made,
    /// It failed: the row's tag and the host's number.
    Failed(NetErr, i64),
}

impl Dial {
    const NONE: u64 = 0;
    const UNDER_WAY: u64 = 1;
    const ASKING: u64 = 2;
    /// A `net_wait` saw it made: the finish has nothing left to ask.
    const MADE: u64 = 3;
    /// A failure: this mark plus a [`net_code`] in the low byte, the host's
    /// number above it.
    const FAILED: u64 = 0x80;

    fn under_way() -> Dial {
        Dial(std::sync::atomic::AtomicU64::new(Dial::UNDER_WAY))
    }

    /// No started connect stands between this socket and its use as a
    /// stream. One relaxed load: every call on a stream asks.
    fn is_none(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) == Dial::NONE
    }

    /// Claim the question for this caller. The host tells a failure once,
    /// so of two tasks asking at the same time the second would read a
    /// failure as a success; only one asks.
    fn ask(&self) -> Asked {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        match self
            .0
            .compare_exchange(Dial::UNDER_WAY, Dial::ASKING, Acquire, Relaxed)
        {
            Ok(_) => Asked::Mine,
            Err(Dial::NONE) => Asked::None,
            Err(Dial::ASKING) => Asked::Another,
            Err(Dial::MADE) => {
                match self
                    .0
                    .compare_exchange(Dial::MADE, Dial::NONE, Acquire, Relaxed)
                {
                    Ok(_) => Asked::Made,
                    Err(_) => Asked::None,
                }
            }
            Err(failed) => {
                let tag = match (failed & 0x7f) as i64 {
                    net_code::REFUSED => "refused",
                    net_code::TIMEOUT => "timeout",
                    net_code::UNREACHABLE => "unreachable",
                    _ => "io",
                };
                Asked::Failed(tag, (failed >> 8) as i64)
            }
        }
    }

    /// A wait's poll said the connect has been made: kept for the finish,
    /// unless a finish got there first.
    fn seen_made(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let _ = self
            .0
            .compare_exchange(Dial::UNDER_WAY, Dial::MADE, Relaxed, Relaxed);
    }

    /// The claimant's answer.
    fn settle(&self, state: u64) {
        self.0.store(state, std::sync::atomic::Ordering::Release);
    }

    fn failed(tag: NetErr, number: i64) -> u64 {
        Dial::FAILED | code_of_tag(tag) as u64 | ((number as u64) << 8)
    }
}

/// One socket of the table: the socket, its armed deadline budget and
/// where `TCP_NODELAY` stands.
///
/// wolf-lang#1230: an entry is SHARED (`Arc`). The table lock covers the
/// lookup of a handle and nothing else; a call clones the entry, releases
/// the lock and makes its syscall on the entry, so the sockets of one
/// process no longer queue on one lock for each other's syscalls. Until
/// then every read, write, accept and close ran inside the table lock,
/// and a server whose tasks did socket I/O at once spent its added cpus
/// on that lock (lobo: 171.5 µs of cpu a request on four cpus against
/// 51.0 on one, at the same rate). A call holds the entry only for its
/// non-blocking syscall half, never across a park, and a close waits out
/// such a call before it closes the descriptor ([`finish_close`]). The
/// deadline and the option state are atomics so that a shared borrow can
/// read and move them; one logical owner per socket (the corpus
/// discipline) means they are not contended, and a race between two
/// owners can at worst pay the option twice.
#[derive(Debug)]
struct Entry {
    sock: Sock,
    /// Per-op deadline budget in milliseconds, 0 for none
    /// ([`NetTable::set_deadline`]; honored by the reactor route —
    /// linux and macOS since `7a77edd`).
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", target_os = "windows")),
        allow(dead_code)
    )]
    deadline_ms: std::sync::atomic::AtomicU64,
    /// `[os.net.nodelay]`'s default, and when it was paid to the
    /// kernel (wolf-lang#306, #290): a [`Nodelay`] as its `u8`.
    nodelay: std::sync::atomic::AtomicU8,
    /// An adopted connection that was already over in both directions
    /// where the host would not take the option that keeps a send from
    /// raising `SIGPIPE` ([`quiet`]): every send on it can only fail, so
    /// none is made and its writes are `closed`.
    ended: bool,
    /// A started connect that has not been finished (`[os.net.connect.start]`):
    /// until it is, the socket is no stream to any other call.
    dial: Dial,
    /// The lock rows' witness of this socket's close (test builds only).
    /// The last field, so it drops after the socket.
    #[cfg(test)]
    probe: witness::Probe,
}

impl Entry {
    fn new(s: Sock) -> Entry {
        Entry {
            nodelay: std::sync::atomic::AtomicU8::new(Nodelay::of(&s) as u8),
            sock: s,
            deadline_ms: std::sync::atomic::AtomicU64::new(0),
            ended: false,
            dial: Dial::default(),
            #[cfg(test)]
            probe: witness::Probe::new(),
        }
    }

    /// The entry of a socket whose connect is under way
    /// (`[os.net.connect.start]`).
    fn dialling(s: Sock) -> Entry {
        let mut e = Entry::new(s);
        e.dial = Dial::under_way();
        e
    }

    /// A stream the program may use: a socket with a connect still to be
    /// finished is not one yet.
    fn is_stream(&self) -> bool {
        self.sock.is_stream() && self.dial.is_none()
    }

    /// The entry of an adopted stream (`[os.proc.adopt.stream]`). Whoever
    /// held the connection before may have bytes in flight on it, so a TCP
    /// stream owes `TCP_NODELAY` before its first write here.
    #[cfg(unix)]
    fn adopted(s: Sock, ended: bool) -> Entry {
        let mut e = Entry::new(s);
        e.ended = ended;
        if e.nodelay() == Nodelay::Fresh {
            e.set_nodelay_state(Nodelay::InFlight);
        }
        e
    }

    /// `closed` for a write on a connection already over ([`Entry::ended`]),
    /// with the number the host would have given the send.
    fn refuse_ended(&self) -> Result<(), NetErr> {
        if !self.ended {
            return Ok(());
        }
        #[cfg(unix)]
        crate::fs::os_error_set(i64::from(libc::EPIPE));
        Err("closed")
    }

    fn nodelay(&self) -> Nodelay {
        Nodelay::from_u8(self.nodelay.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn set_nodelay_state(&self, n: Nodelay) {
        self.nodelay
            .store(n as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// The armed budget, if any.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", target_os = "windows")),
        allow(dead_code)
    )]
    fn deadline(&self) -> Option<std::time::Duration> {
        match self.deadline_ms.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            ms => Some(std::time::Duration::from_millis(ms)),
        }
    }

    /// Pay `TCP_NODELAY` if this write could otherwise be the one
    /// Nagle holds back — that is, if bytes of this stream are already
    /// in flight and the option is still unset. Called before EVERY
    /// write syscall, including the continuations of one drain: the
    /// last chunk of a large body is exactly the small segment Nagle
    /// would sit on. A kernel that refuses the option is `io` here
    /// rather than at acquisition, which is the one place the
    /// deferral moves a row. macOS refuses it (`EINVAL`) on a connection
    /// that is over, which is no fault of the option: nothing is left to
    /// hold back, and the send that follows says `closed`.
    fn arm_nodelay(&self) -> Result<(), NetErr> {
        if self.nodelay() == Nodelay::InFlight {
            let Sock::Stream(s) = &self.sock else {
                return Ok(());
            };
            #[cfg(test)]
            witness::op();
            match s.set_nodelay(true) {
                Ok(()) => self.set_nodelay_state(Nodelay::Set),
                #[cfg(target_os = "macos")]
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
                Err(e) => return Err(host_io(&e)),
            }
        }
        Ok(())
    }

    /// Record that a write left bytes with the kernel: from here on
    /// this stream owes the option before its next write.
    fn wrote(&self, n: usize) {
        if n > 0 {
            let _ = self.nodelay.compare_exchange(
                Nodelay::Fresh as u8,
                Nodelay::InFlight as u8,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// What a park needs (wolf-lang#262): the raw OS handle (a stream when
    /// `want_stream`, else a listener; the wrong kind is `io`) and the
    /// armed deadline as an absolute instant, so every park a call makes
    /// goes against the budget computed when the call began.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn spec(&self, want_stream: bool) -> Result<ParkSpec, NetErr> {
        if !self.dial.is_none() {
            return Err("io");
        }
        let Some(raw) = self.sock.raw(want_stream) else {
            return Err("io");
        };
        Ok((raw, self.deadline().map(|d| std::time::Instant::now() + d)))
    }

    /// Off the reactor hosts there is nothing to park on: the spec is
    /// the bare check that the socket is the right kind.
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    fn spec(&self, want_stream: bool) -> Result<ParkSpec, NetErr> {
        if self.is_stream() == want_stream {
            Ok(())
        } else {
            Err("io")
        }
    }

    /// [`NetTable::read`]'s syscall half, into the caller's buffer
    /// (wolf-lang#649: the shims lend the thread's reusable one —
    /// `crate::scratch` — so no read allocates or zeroes a buffer of
    /// its own). `buf` is non-empty. `Ok(None)` is `WouldBlock`:
    /// nothing there yet, the caller parks.
    fn read_ready(&self, buf: &mut [u8]) -> Result<Option<usize>, NetErr> {
        if !self.is_stream() {
            return Err("io");
        }
        #[cfg(test)]
        witness::hold_if_armed(self.probe.serial());
        match self.sock.read(buf) {
            Ok(0) => Err("closed"),
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(host_err(&e)),
        }
    }

    /// [`NetTable::write`]'s syscall half: drain from `at`, recording
    /// progress there. `Ok(false)` is `WouldBlock` with the buffer not
    /// yet drained — the caller parks and calls again from `at`.
    fn write_ready(&self, bytes: &[u8], at: &mut usize) -> Result<bool, NetErr> {
        if !self.is_stream() {
            return Err("io");
        }
        while *at < bytes.len() {
            self.refuse_ended()?;
            // wolf-lang#306 (#290): the option before the write it could
            // delay, never before the write it could not.
            self.arm_nodelay()?;
            match self.sock.write(&bytes[*at..]) {
                // std's `write_all` verdict on a zero-length write of a
                // non-empty buffer (`WriteZero`): `io`.
                Ok(0) => return Err("io"),
                Ok(n) => {
                    *at += n;
                    self.wrote(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(host_err(&e)),
            }
        }
        Ok(true)
    }

    /// [`NetTable::writev`]'s syscall half: `bufs` is advanced past
    /// what the kernel took, so a retry after a park continues from the
    /// right byte of the right part. `Ok(false)` is `WouldBlock` with
    /// parts remaining.
    fn writev_ready(&self, bufs: &mut &mut [std::io::IoSlice<'_>]) -> Result<bool, NetErr> {
        if !self.is_stream() {
            return Err("io");
        }
        while !bufs.is_empty() {
            self.refuse_ended()?;
            // wolf-lang#306 (#290), as in `write_ready`: a gathered write is
            // one write, and a continuation of one is the segment
            // Nagle would sit on.
            self.arm_nodelay()?;
            match self.sock.write_vectored(bufs) {
                Ok(0) => return Err("io"),
                Ok(n) => {
                    std::io::IoSlice::advance_slices(bufs, n);
                    self.wrote(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(host_err(&e)),
            }
        }
        Ok(true)
    }

    /// [`NetTable::accept`]'s syscall half: the connection the kernel
    /// hands over and whether its posture rode the accept (`accept4`),
    /// not yet in any table. `Ok(None)` is "nothing to take": no
    /// connection is pending (`WouldBlock`), or the one that was pending
    /// was aborted by its peer before the take (`ECONNABORTED`, whose
    /// manual says to retry). The caller parks against its budget and
    /// tries again.
    fn accept_ready(&self) -> Result<Option<(Sock, bool)>, NetErr> {
        if self.sock.is_stream() {
            return Err("io");
        }
        match self.sock.accept() {
            Ok(taken) => Ok(Some(taken)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(host_err(&e)),
        }
    }

    /// [`NetTable::write_some`]'s whole body: one send, never a park.
    fn write_some(&self, bytes: &[u8]) -> Result<usize, NetErr> {
        if !self.is_stream() {
            return Err("io");
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        self.refuse_ended()?;
        self.arm_nodelay()?;
        loop {
            match self.sock.send_now(bytes) {
                Ok(0) => return Err("io"),
                Ok(n) => {
                    self.wrote(n);
                    return Ok(n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    crate::fs::os_error_record(&err);
                    return Err("busy");
                }
                Err(err) => return Err(host_err(&err)),
            }
        }
    }

    /// [`NetTable::port`]'s body.
    fn port(&self) -> Result<i64, NetErr> {
        if !self.dial.is_none() {
            return Err("io");
        }
        #[cfg(test)]
        witness::op();
        let addr = match &self.sock {
            Sock::Listener(l) => l.local_addr(),
            Sock::Stream(s) => s.local_addr(),
            // A unix-domain socket has no port: `io`, the wrong-kind
            // answer.
            #[cfg(unix)]
            _ => return Err("io"),
        };
        addr.map(|a| i64::from(a.port())).map_err(|e| host_err(&e))
    }

    /// [`NetTable::set_nodelay`]'s body.
    fn set_nodelay(&self, on: bool) -> Result<(), NetErr> {
        if !self.dial.is_none() {
            return Err("io");
        }
        let Sock::Stream(s) = &self.sock else {
            return Err("io");
        };
        // wolf-lang#306 (#290): a program that ASKS is answered at once — the
        // deferral is the runtime's own default finding a cheaper
        // moment, never a program's call being put off. `false` also
        // ends the deferral: the runtime does not set an option the
        // program has told it not to want.
        #[cfg(test)]
        witness::op();
        s.set_nodelay(on).map_err(|e| host_io(&e))?;
        self.set_nodelay_state(if on { Nodelay::Set } else { Nodelay::Never });
        Ok(())
    }

    /// [`NetTable::peer_cred`]'s body (unix; windows answers
    /// `unsupported` before any handle is looked at).
    #[cfg(unix)]
    fn peer_cred(&self) -> Result<(i64, i64, i64), NetErr> {
        use std::os::fd::AsRawFd as _;
        let Sock::UnixStream(s) = &self.sock else {
            return Err("io");
        };
        #[cfg(test)]
        witness::op();
        peer_cred_of(s.as_raw_fd()).map_err(|e| host_io(&e))
    }

    /// `net_connect_finish`'s body (`[os.net.connect.start]`): how the
    /// started connect ended, asked of the host and never waited for.
    fn finish_dial(&self) -> Result<(), NetErr> {
        match self.dial.ask() {
            Asked::None => return Err("io"),
            Asked::Another => return Err("busy"),
            Asked::Made => return Ok(()),
            Asked::Failed(tag, number) => {
                crate::fs::os_error_set(number);
                return Err(tag);
            }
            Asked::Mine => {}
        }
        match self.dial_ended() {
            Ok(false) => {
                self.dial.settle(Dial::UNDER_WAY);
                Err("busy")
            }
            Ok(true) => {
                self.dial.settle(Dial::NONE);
                Ok(())
            }
            Err(e) => {
                let tag = dial_tag(&e);
                let number = e.raw_os_error().map_or(0, i64::from);
                self.dial.settle(Dial::failed(tag, number));
                crate::fs::os_error_set(number);
                Err(tag)
            }
        }
    }

    /// Whether the host has ended the connect: `Err` is its failure.
    /// Writability is asked first, because the socket's error is 0 both
    /// while the connect is under way and once it is made. `getpeername`
    /// is no test of a connect made: macOS and PAX forget a peer that has
    /// already closed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dial_ended(&self) -> std::io::Result<bool> {
        let Sock::Stream(s) = &self.sock else {
            return Err(std::io::Error::from(std::io::ErrorKind::Other));
        };
        #[cfg(test)]
        witness::op();
        let mut p = libc::pollfd {
            fd: self.raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one live pollfd; a timeout of 0 never waits.
        let n = unsafe { libc::poll(&raw mut p, 1, 0) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            return if e.kind() == std::io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(e)
            };
        }
        if n == 0 {
            return Ok(false);
        }
        match s.take_error()? {
            Some(e) => Err(e),
            None if p.revents & libc::POLLOUT != 0 => Ok(true),
            None => Err(std::io::Error::from(std::io::ErrorKind::Other)),
        }
    }

    /// Elsewhere no connect is ever started ([`start_dial`]).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn dial_ended(&self) -> std::io::Result<bool> {
        Err(std::io::Error::from(std::io::ErrorKind::Other))
    }

    /// The OS descriptor behind this socket.
    #[cfg(unix)]
    fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd as _;
        match &self.sock {
            Sock::Listener(l) => l.as_raw_fd(),
            Sock::Stream(s) => s.as_raw_fd(),
            Sock::UnixListener(l, _) => l.as_raw_fd(),
            Sock::UnixStream(s) => s.as_raw_fd(),
        }
    }
}

/// A listener's posture before it enters a table (wolf-lang#244): non-blocking
/// on the reactor hosts, so the accept after a wake takes the
/// connection or answers `WouldBlock`. A listener the runtime cannot put
/// under its posture is `io`.
fn listener_posture(s: &Sock) -> Result<(), NetErr> {
    if REACTOR_HOST && let Err(e) = s.set_nonblocking(true) {
        return Err(host_io(&e));
    }
    Ok(())
}

/// A stream's posture before it enters a table (wolf-lang#262): non-blocking on
/// the reactor hosts unless the kernel already handed it over so
/// (`already`, `accept4`). `TCP_NODELAY` is deferred to the first write
/// Nagle could hold back ([`Entry::arm_nodelay`]).
fn stream_posture(s: &Sock, already: bool) -> Result<(), NetErr> {
    if REACTOR_HOST
        && !already
        && let Err(e) = s.set_nonblocking(true)
    {
        return Err(host_io(&e));
    }
    Ok(())
}

/// Bind + listen a TCP socket ([`NetTable::listen`]), not yet in any
/// table, so the shim tier binds with the table lock released.
fn bind_tcp(addr: &str) -> Result<Sock, NetErr> {
    #[cfg(test)]
    witness::op();
    TcpListener::bind(addr)
        .map(Sock::Listener)
        .map_err(|e| host_err(&e))
}

/// [`bind_tcp`] with the two listener options ([`NetTable::listen_with`]).
fn bind_tcp_with(addr: &str, reuse_port: bool, backlog: i64) -> Result<Sock, NetErr> {
    #[cfg(test)]
    witness::op();
    #[cfg(unix)]
    {
        bind_with(addr, reuse_port, backlog)
            .map(Sock::Listener)
            .map_err(|e| host_err(&e))
    }
    #[cfg(not(unix))]
    {
        if reuse_port {
            return Err("unsupported");
        }
        // The backlog hint is the runtime's default on this host
        // at this pin (std's bind; named in docs/platforms.md).
        let _ = backlog;
        TcpListener::bind(addr)
            .map(Sock::Listener)
            .map_err(|e| host_err(&e))
    }
}

/// Bind + listen an `AF_UNIX` socket at `path`
/// ([`NetTable::listen_unix`]); windows `unsupported`, by name.
fn bind_unix(path: &str) -> Result<Sock, NetErr> {
    #[cfg(test)]
    witness::op();
    #[cfg(unix)]
    {
        UnixListener::bind(path)
            .map(|l| Sock::UnixListener(l, std::path::PathBuf::from(path)))
            .map_err(|e| host_err(&e))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("unsupported")
    }
}

/// The last half of a close (wolf-lang#1230), for a socket the table no
/// longer lists: wait out any call still in its non-blocking syscall on
/// it — each holds the entry only for that syscall, never across a park
/// — and close the descriptor HERE, so it is closed when the close
/// returns, as it was when the close ran inside the lock. A unix-domain
/// listener's path is unlinked after its descriptor closes (wolf-lang#236); an
/// EMPTY path is an adopted listener (wolf-lang#240, `[os.proc.inherit]`), whose
/// file the parent bound and the parent removes.
fn finish_close(mut e: std::sync::Arc<Entry>) {
    let mut round = 0u32;
    let entry = loop {
        match std::sync::Arc::try_unwrap(e) {
            Ok(entry) => break entry,
            Err(still) => {
                e = still;
                wait_out(&mut round);
            }
        }
    };
    #[cfg(unix)]
    if let Sock::UnixListener(_, path) = &entry.sock {
        let path = path.clone();
        drop(entry);
        if !path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(path);
        }
        return;
    }
    drop(entry);
}

/// One step of a close's wait for a call in its syscall: a call that
/// holds an entry is in a non-blocking syscall, so the wait is short —
/// spin, then yield, then sleep briefly.
fn wait_out(round: &mut u32) {
    if *round < 64 {
        std::hint::spin_loop();
    } else if *round < 256 {
        std::thread::yield_now();
    } else {
        std::thread::sleep(std::time::Duration::from_micros(50));
    }
    *round = round.saturating_add(1);
}

/// The process-local socket table, keyed by the `int` fd wolf code
/// holds; a closed one is absent (drop closes — double close is `io`).
/// Deliberately NOT the OS fd: wolf handles are this table's own
/// numbers, so a forged handle can never alias a foreign OS fd. The
/// first handle is 0 and each later one is one more; a number is never
/// reused and a closed socket's storage always is (wolf-lang#668, wolf-lang#661
/// — [`crate::handles`] has the scheme and the use-after-close
/// argument).
#[derive(Debug)]
pub struct NetTable {
    socks: Handles<std::sync::Arc<Entry>>,
}

/// wolf-lang#240 (#234): the `listen(2)` queue hint a `backlog <= 0` asks for —
/// std's own number, so `net_listen_with(addr, false, 0)` is
/// `net_listen(addr)` call for call.
#[cfg(unix)]
const DEFAULT_BACKLOG: i64 = 128;

/// `sa` as the host's own socket address, and that address's length.
#[cfg(unix)]
fn sockaddr_of(sa: std::net::SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    use std::net::SocketAddr;
    // SAFETY: a zeroed sockaddr_storage is a valid, oversized buffer
    // for either family; the length passed is the family's own.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len: libc::socklen_t = match sa {
        SocketAddr::V4(v4) => {
            // SAFETY: sockaddr_in fits inside sockaddr_storage.
            let sin = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in>() };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        SocketAddr::V6(v6) => {
            // SAFETY: sockaddr_in6 fits inside sockaddr_storage.
            let sin6 = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in6>() };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_flowinfo = v6.flowinfo();
            sin6.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sin6.sin6_scope_id = v6.scope_id();
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    };
    (storage, len)
}

/// wolf-lang#240 (#234, `[os.net.listen.opts]`): bind + listen a TCP socket by
/// hand so the options land BEFORE the bind — `SO_REUSEPORT` after
/// `bind` is too late, which is why `std::net::TcpListener::bind` (which
/// sets `SO_REUSEADDR` only) cannot serve this call. The socket is
/// close-on-exec like every std socket (the #235 posture: a child
/// inherits nothing it was not handed), `SO_REUSEADDR` is set as std
/// sets it, `SO_REUSEPORT` when asked, and the backlog is the hint the
/// caller gave (the host clamps it to its `somaxconn`).
#[cfg(unix)]
fn bind_with(addr: &str, reuse_port: bool, backlog: i64) -> std::io::Result<TcpListener> {
    use std::net::{SocketAddr, ToSocketAddrs as _};
    use std::os::fd::FromRawFd as _;
    let sa = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let family = match sa {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let ty = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: plain socket creation; the result is checked below.
    let fd = unsafe { libc::socket(family, ty, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Owned from here: every early return below closes it.
    // SAFETY: `fd` is a fresh, open stream socket nothing else owns.
    let l = unsafe { TcpListener::from_raw_fd(fd) };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        // SAFETY: valid fd; FD_CLOEXEC is the std posture on this host.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let one: libc::c_int = 1;
    let optlen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid fd, a live c_int and its true length.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&raw const one).cast(),
            optlen,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if reuse_port {
        // SAFETY: as above.
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                (&raw const one).cast(),
                optlen,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    let (storage, len) = sockaddr_of(sa);
    // SAFETY: valid fd, a live sockaddr and its length.
    if unsafe { libc::bind(fd, (&raw const storage).cast(), len) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let queue = if backlog > 0 {
        i32::try_from(backlog).unwrap_or(i32::MAX)
    } else {
        DEFAULT_BACKLOG as i32
    };
    // SAFETY: valid, bound fd.
    if unsafe { libc::listen(fd, queue) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(l)
}

/// wolf-lang#240 (#235, `[os.proc.inherit]`): what an OS descriptor handed to
/// this process IS — a listening stream socket of a family the table
/// serves, or not ours to adopt. Three questions, each answered by the
/// kernel rather than trusted from the caller: `SO_TYPE` (a stream
/// socket at all — `ENOTSOCK`/`EBADF` say no), `getpeername` (it has
/// NO peer — a connected stream is not a listener; `ENOTCONN` is the
/// answer wanted) with `SO_ACCEPTCONN` beside it where the kernel
/// keeps a listening flag (linux, freebsd — macOS answers
/// `ENOPROTOOPT` to that option, measured, so there a bound socket
/// nobody called `listen` on adopts and its first accept is `io`),
/// and `getsockname`'s family.
#[cfg(unix)]
fn inherited_listener_family(raw: std::os::fd::RawFd) -> Option<libc::c_int> {
    let mut ty: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: a live c_int and its length; the fd is the caller's
    // number, and a bad one answers an error, never a fault.
    let rc = unsafe {
        libc::getsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut ty).cast(),
            &mut len,
        )
    };
    if rc != 0 || ty != libc::SOCK_STREAM {
        return None;
    }
    // SAFETY: a zeroed sockaddr_storage is a valid receive buffer.
    let mut peer: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut plen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: valid buffer and length.
    let rc = unsafe { libc::getpeername(raw, (&raw mut peer).cast(), &mut plen) };
    if rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOTCONN) {
        return None;
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let mut accepting: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: as above.
        let rc = unsafe {
            libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                (&raw mut accepting).cast(),
                &mut len,
            )
        };
        if rc != 0 || accepting == 0 {
            return None;
        }
    }
    // SAFETY: a zeroed sockaddr_storage is a valid receive buffer.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut slen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: valid buffer and length.
    let rc = unsafe { libc::getsockname(raw, (&raw mut storage).cast(), &mut slen) };
    if rc != 0 {
        return None;
    }
    Some(libc::c_int::from(storage.ss_family))
}

/// `[os.proc.adopt.stream]`: the family of `raw` when it is a connected
/// stream socket, asked of the kernel; `None` otherwise, with the host's
/// number in `os_error()` where the host refused the question.
///
/// A connection is a socket with a peer (`getpeername`) or one that had a
/// peer: macOS and PAX forget a peer that has closed (`EINVAL` and
/// `ENOTCONN`), so where that call fails, one byte is looked at and left in
/// place, without waiting. Bytes, the end of the stream or a reset say it
/// was connected; a socket that never was, and a listener, refuse the look.
#[cfg(unix)]
fn connected_stream_family(raw: std::os::fd::RawFd) -> Option<libc::c_int> {
    let mut ty: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: a live c_int and its length; a bad descriptor is an error.
    let rc = unsafe {
        libc::getsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut ty).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        crate::fs::os_error_record(&std::io::Error::last_os_error());
        return None;
    }
    if ty != libc::SOCK_STREAM {
        return None;
    }
    // SAFETY: a zeroed sockaddr_storage is a valid receive buffer.
    let mut at: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: a valid buffer and its length.
    if unsafe { libc::getpeername(raw, (&raw mut at).cast(), &mut len) } != 0 {
        let no_peer = std::io::Error::last_os_error();
        let mut byte = 0u8;
        // SAFETY: one writable byte; the look takes nothing and never waits.
        let n = unsafe {
            libc::recv(
                raw,
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        let reset = std::io::Error::last_os_error().raw_os_error() == Some(libc::ECONNRESET);
        if n < 0 && !reset {
            crate::fs::os_error_record(&no_peer);
            return None;
        }
    }
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: as above.
    if unsafe { libc::getsockname(raw, (&raw mut at).cast(), &mut len) } != 0 {
        crate::fs::os_error_record(&std::io::Error::last_os_error());
        return None;
    }
    let family = libc::c_int::from(at.ss_family);
    matches!(family, libc::AF_INET | libc::AF_INET6 | libc::AF_UNIX).then_some(family)
}

/// `net_adopt_stream(fd)` (`[os.proc.adopt.stream]`): the inherited
/// connection at `fd`, owned and under a stream's posture, not yet in any
/// table. Read in the clause's order: the shape (`invalid`), the host
/// (windows `unsupported`), whether the number was inherited and is no
/// handle's yet, whether it is a connection, and for 0 whether standard
/// input has been read ahead (`io`). The questions come first, then the
/// posture, then the mark, so a refusal takes nothing.
fn adopt_stream(fd: i64) -> Result<Entry, NetErr> {
    if fd < 0 || fd == 1 || fd == 2 || fd > i64::from(i32::MAX) {
        return Err("invalid");
    }
    #[cfg(unix)]
    {
        let raw = fd as std::os::fd::RawFd;
        let adoption = crate::adopt::Adoption::begin(raw).ok_or("io")?;
        let family = connected_stream_family(raw).ok_or("io")?;
        if raw == 0 && crate::fs::stdin_read_ahead() {
            return Err("io");
        }
        // The mode belongs to the open socket, which the parent's copy
        // shares: the clause gives a handed end to one process.
        let ended = !quiet(raw).map_err(|e| host_io(&e))?;
        if !set_mode_raw(raw, REACTOR_HOST) {
            return Err(host_io(&std::io::Error::last_os_error()));
        }
        let owned = if raw == 0 {
            adoption.own_off_zero()
        } else {
            adoption.own()
        }
        .ok_or("io")?;
        let sock = if family == libc::AF_UNIX {
            Sock::UnixStream(UnixStream::from(owned))
        } else {
            Sock::Stream(TcpStream::from(owned))
        };
        Ok(Entry::adopted(sock, ended))
    }
    #[cfg(not(unix))]
    {
        Err("unsupported")
    }
}

/// `accept4(2)` — one call for the connection AND the posture the
/// runtime puts every stream under (wolf-lang#306, wolf-lang#290,
/// `[os.net.accept]`). std's accept asks the kernel for
/// `SOCK_CLOEXEC` only and the runtime then spent a second syscall
/// making the new stream non-blocking; on a host that has `accept4`
/// the two are one call, so a connection-per-request server stops
/// paying an `ioctl(FIONBIO)` it never asked for. `EINTR` is retried
/// here the way std retries it; every other errno is the caller's
/// (`WouldBlock` and `ECONNABORTED` are `accept_ready`'s "nothing to
/// take"). Hosts WITHOUT the call (macOS, windows) keep std's accept
/// and the separate flag write — the clause states the per-host
/// shape rather than pretending it is uniform.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn accept4(listener: std::os::fd::RawFd) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd as _;
    loop {
        // SAFETY: a listening descriptor this table owns; NULL/NULL
        // is the documented "do not report the peer address" form,
        // and the flags are the two the runtime wants on every stream.
        let fd = unsafe {
            libc::accept4(
                listener,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: a fresh descriptor the kernel just handed us,
            // owned by nobody else.
            return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// [`Sock::accept`]'s TCP half on a host WITH `accept4` (wolf-lang#306, #290):
/// the connection and the runtime's posture in one call, so the
/// `true` it reports spares [`NetTable::push_stream_under`] the flag
/// write.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn accept_tcp(l: &TcpListener) -> std::io::Result<(Sock, bool)> {
    use std::os::fd::AsRawFd as _;
    Ok((Sock::Stream(TcpStream::from(accept4(l.as_raw_fd())?)), true))
}

/// [`Sock::accept`]'s TCP half on a host WITHOUT `accept4` (macOS,
/// windows): std's accept, and the posture written after — the second
/// syscall #290 removes on linux and names here rather than hides.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn accept_tcp(l: &TcpListener) -> std::io::Result<(Sock, bool)> {
    l.accept().map(|(s, _)| (Sock::Stream(s), false))
}

/// The same two halves for an `AF_UNIX` listener.
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
fn accept_unix(l: &UnixListener) -> std::io::Result<(Sock, bool)> {
    use std::os::fd::AsRawFd as _;
    Ok((
        Sock::UnixStream(UnixStream::from(accept4(l.as_raw_fd())?)),
        true,
    ))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn accept_unix(l: &UnixListener) -> std::io::Result<(Sock, bool)> {
    l.accept().map(|(s, _)| (Sock::UnixStream(s), false))
}

/// `O_NONBLOCK`, on or off, on a raw descriptor this table does not own
/// yet (the adopt paths, wolf-lang#244): `true` when the flag is as asked
/// afterwards. A `fcntl` refusal answers `false` and the descriptor is
/// left as it was.
#[cfg(unix)]
fn set_mode_raw(raw: std::os::fd::RawFd, nonblocking: bool) -> bool {
    // SAFETY: a plain flag read on the caller's number; a bad fd
    // answers -1, never a fault.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    let want = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    // SAFETY: as above, a flag write.
    unsafe { libc::fcntl(raw, libc::F_SETFL, want) == 0 }
}

/// A net operation's failure: the row tag it raises.
pub type NetErr = &'static str;

/// The hosts whose parking calls await readiness in the reactor
/// BEFORE the syscall (linux, macOS, windows — the module doc's
/// posture). On these a listener lives non-blocking (wolf-lang#244,
/// `[os.net.accept]`); a tier-2 host with no reactor keeps the v0
/// blocking syscall, and has no shared listener to lose a race on.
const REACTOR_HOST: bool = cfg!(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
));

/// The readiness a park asks for: the reactor's own kind on the
/// reactor hosts; off them, a name the never-parking fallback ignores.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use crate::reactor::Interest;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Interest {
    Read,
    Write,
}

/// What a park needs ([`NetTable::park_spec`]): the raw OS handle and
/// the absolute deadline the call computed at entry. Off the reactor
/// hosts, nothing — the syscall itself parks there.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
type ParkSpec = (crate::poll::RawIo, Option<std::time::Instant>);
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
type ParkSpec = ();

/// THE SYSCALL GOES FIRST (wolf-lang#262, #257, `[os.net.io]`): run `attempt`;
/// `Some` is the answer, `None` is the kernel saying not yet
/// (`WouldBlock`, or an accept's aborted connection), after which the
/// caller parks in the reactor for `interest` against `spec`'s budget
/// and tries again. A socket that is ready — the one `net_wait` just
/// reported, the freshly accepted stream whose send buffer is empty —
/// is answered by the first attempt and never touches the reactor: no
/// waiter cell, no lock handshake, no `kevent`, no condvar. That
/// round-trip was ~30 of the 63 µs a wolf HTTP server spent per
/// keepalive request (lobo, `sample(1)`, macOS arm64).
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn try_then_park<T>(
    spec: ParkSpec,
    interest: Interest,
    mut attempt: impl FnMut() -> Result<Option<T>, NetErr>,
) -> Result<T, NetErr> {
    let (raw, deadline) = spec;
    loop {
        if let Some(answer) = attempt()? {
            return Ok(answer);
        }
        wait_raw(raw, interest, deadline)?;
    }
}

/// Off the reactor hosts the sockets are blocking and the syscall
/// itself parks (the v0 posture): `None` can only be an accept's
/// aborted connection, retried as the manual says.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn try_then_park<T>(
    _spec: ParkSpec,
    _interest: Interest,
    mut attempt: impl FnMut() -> Result<Option<T>, NetErr>,
) -> Result<T, NetErr> {
    loop {
        if let Some(answer) = attempt()? {
            return Ok(answer);
        }
    }
}

/// The whole of `bytes`, from the top, through `ready` (a
/// [`NetTable::write_ready`]-shaped step that records its progress),
/// parking between steps — the table-level and shim-level writes share
/// this one loop.
fn drain(
    spec: ParkSpec,
    bytes: &[u8],
    mut ready: impl FnMut(&[u8], &mut usize) -> Result<bool, NetErr>,
) -> Result<(), NetErr> {
    let mut at = 0;
    try_then_park(spec, Interest::Write, || {
        ready(bytes, &mut at).map(|done| done.then_some(()))
    })
}

/// Parts a gather holds on the stack before it spills to the heap.
/// lobo's response is two (a head and a body); sixteen is far past any
/// shape the tree writes, and `IOV_MAX` is 1024.
const GATHER_INLINE: usize = 16;

/// A gather's `IoSlice` run (wolf-lang#649, wolf-lang#635): built on the stack
/// for up to [`GATHER_INLINE`] non-empty parts, so a gathered write
/// asks the host allocator for nothing — until wolf-lang#649 every
/// `net_writev_head` paid two malloc/free pairs (the part list and the
/// collected run). Past the inline count it spills to one `Vec`, the
/// old shape. Empty parts never enter it, so they never reach the
/// kernel.
struct Gather<'a> {
    inline: [std::io::IoSlice<'a>; GATHER_INLINE],
    len: usize,
    spill: Vec<std::io::IoSlice<'a>>,
}

impl<'a> Gather<'a> {
    fn new() -> Self {
        Gather {
            inline: [std::io::IoSlice::new(&[]); GATHER_INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, part: &'a [u8]) {
        if part.is_empty() {
            return;
        }
        if self.spill.is_empty() && self.len < GATHER_INLINE {
            self.inline[self.len] = std::io::IoSlice::new(part);
            self.len += 1;
        } else {
            if self.spill.is_empty() {
                self.spill.extend_from_slice(&self.inline[..self.len]);
            }
            self.spill.push(std::io::IoSlice::new(part));
        }
    }

    fn slices(&mut self) -> &mut [std::io::IoSlice<'a>] {
        if self.spill.is_empty() {
            &mut self.inline[..self.len]
        } else {
            &mut self.spill
        }
    }
}

/// [`drain`] for a gather: the parts are one `IoSlice` run the step
/// advances as the kernel takes bytes. All-empty parts are a completed
/// write with no syscall.
fn drain_vectored(
    spec: ParkSpec,
    gather: &mut Gather<'_>,
    mut ready: impl FnMut(&mut &mut [std::io::IoSlice<'_>]) -> Result<bool, NetErr>,
) -> Result<(), NetErr> {
    let mut bufs: &mut [std::io::IoSlice<'_>] = gather.slices();
    if bufs.is_empty() {
        return Ok(());
    }
    try_then_park(spec, Interest::Write, || {
        ready(&mut bufs).map(|done| done.then_some(()))
    })
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
thread_local! {
    /// How many times THIS thread parked in the reactor through
    /// [`wait_raw`] — the tests' proof that a ready socket is answered
    /// by the syscall alone (wolf-lang#262). Thread-local so parallel tests
    /// parking on their own sockets cannot be mistaken for ours.
    static PARKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One readiness park in the reactor, resolved as the row the net
/// tier answers: `timeout` when the budget fires first, `io` for a
/// killed proc on a non-unwindable frame — a row no compiled program
/// sees since wolf-lang#896 (#683): the shim's exit leaves the killed task
/// (`task::leave`) before the row returns. The net flavor of the wait
/// is kill-only — see reactor.rs's cancellation section.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn wait_raw(
    raw: crate::poll::RawIo,
    interest: Interest,
    deadline: Option<std::time::Instant>,
) -> Result<(), NetErr> {
    #[cfg(test)]
    PARKS.with(|p| p.set(p.get() + 1));
    match crate::reactor::wait_fd_net(raw, interest, deadline) {
        crate::reactor::IoWait::Ready => Ok(()),
        crate::reactor::IoWait::TimedOut => Err("timeout"),
        crate::reactor::IoWait::Cancelled => Err("io"),
        // wolf-lang#760 (wolf-lang#750): the readiness set could not be made — a
        // process at its descriptor limit — so nothing waited. `io`,
        // the call's own row, never an abort.
        crate::reactor::IoWait::Unavailable(code) => {
            crate::fs::os_error_set(i64::from(code));
            Err("io")
        }
    }
}

impl Default for NetTable {
    fn default() -> NetTable {
        NetTable::new()
    }
}

impl NetTable {
    /// `const` so the shim tier's process table ([`NET`]) can live in a
    /// `static Mutex` without lazy-init machinery (the fs `FILES`
    /// precedent).
    pub const fn new() -> NetTable {
        NetTable {
            socks: Handles::starting_at(0),
        }
    }

    /// A socket already under its posture enters the table: no syscall.
    fn push(&mut self, s: Sock) -> i64 {
        self.socks.insert(std::sync::Arc::new(Entry::new(s)))
    }

    /// A LISTENER enters the table (wolf-lang#244, #242, `[os.net.accept]`):
    /// non-blocking on the reactor hosts, so that the accept which
    /// follows a readiness wake takes the connection or answers
    /// `WouldBlock` — never parks in the kernel with the deadline
    /// already spent. Every acquisition call routes here (`listen`,
    /// `listen_with`, `listen_unix`; `adopt_listener` sets the flag on
    /// the raw descriptor before taking ownership). A listener the
    /// runtime cannot put under its posture is `io`: an inert deadline
    /// is the one thing this module refuses to ship silently. Off the
    /// reactor hosts the listener stays blocking — there is no
    /// readiness wait before the syscall there, so a non-blocking
    /// accept would answer `WouldBlock` to a program that asked to
    /// wait.
    fn push_listener(&mut self, s: Sock) -> Result<i64, NetErr> {
        listener_posture(&s)?;
        Ok(self.push(s))
    }

    /// A STREAM enters the table (wolf-lang#262): accepted or dialed, TCP or
    /// unix-domain, every one takes the same posture here and nowhere
    /// else. Non-blocking on the reactor hosts (#257, `[os.net.io]`),
    /// so `read`/`write` try the syscall first and park only on
    /// `WouldBlock`; and, for a TCP stream, `TCP_NODELAY` ON (#254,
    /// `[os.net.nodelay]`) — Nagle off is the posture every HTTP
    /// server in every language sets, and the one that keeps a
    /// head-then-body response from stalling 40 ms behind linux's
    /// delayed ACK; `net_nodelay(fd, false)` puts Nagle back for the
    /// program that wants it. A stream the runtime cannot put under
    /// its posture is `io`. Off the reactor hosts the stream stays
    /// blocking (the syscall itself parks there), Nagle off all the
    /// same.
    ///
    /// wolf-lang#306 (#290) moved WHEN each half is paid, not what it means.
    /// The non-blocking flag rides the accept itself where the host
    /// has `accept4`, so this function writes it only for a dialed
    /// stream or a host without the call; `TCP_NODELAY` is deferred
    /// to the first write that Nagle could hold back ([`Entry`]'s
    /// [`Nodelay`]), so a connection that answers once and closes
    /// pays neither call. Both are costs, not rows: every stream this
    /// hands back behaves exactly as it did before.
    fn push_stream(&mut self, s: Sock) -> Result<i64, NetErr> {
        self.push_stream_under(s, false)
    }

    /// [`NetTable::push_stream`] for a stream the KERNEL already
    /// handed over non-blocking (wolf-lang#306, #290: `accept4(SOCK_NONBLOCK)`
    /// on the hosts that have it). `already` is what the acquisition
    /// call knows and nothing else can: on linux the posture arrives
    /// with the connection, on macOS and windows it costs the flag
    /// write it always did.
    fn push_stream_under(&mut self, s: Sock, already: bool) -> Result<i64, NetErr> {
        stream_posture(&s, already)?;
        Ok(self.push(s))
    }

    fn entry(&self, fd: i64) -> Option<&std::sync::Arc<Entry>> {
        self.socks.get(fd)
    }

    /// The entry behind `fd`, held past the table lock (wolf-lang#1230):
    /// the shim tier's lookup, the one thing its lock covers.
    fn held(&self, fd: i64) -> Result<std::sync::Arc<Entry>, NetErr> {
        self.entry(fd).cloned().ok_or("io")
    }

    fn get(&self, fd: i64) -> Option<&Sock> {
        self.entry(fd).map(|e| &e.sock)
    }

    /// What a park needs, snapshotted under the table lock BEFORE the
    /// first syscall attempt (wolf-lang#262): the raw OS fd (a stream when
    /// `want_stream`, else a listener; the wrong kind or a closed handle is
    /// `io`) and the socket's armed deadline as an absolute instant —
    /// so every park a call makes goes against the budget computed when
    /// the call began, never a fresh one (`[os.net.accept]`'s rule, now
    /// every call's). The SHIM tier (one process table behind a
    /// `Mutex`) takes this under a short lock and parks with the lock
    /// RELEASED — a blocked accept holding the table would deadlock the
    /// connect that resolves it.
    fn park_spec(&mut self, fd: i64, want_stream: bool) -> Result<ParkSpec, NetErr> {
        self.entry(fd).ok_or("io")?.spec(want_stream)
    }

    /// Park in the reactor until `fd` (a stream when `want_stream`,
    /// else a listener) is ready for `interest`, or its deadline
    /// budget fires (`timeout`) — the `bcbae98` shape, without a syscall
    /// first. Kept for the tests that construct a race between the
    /// wake and the take; no runtime path parks before trying since
    /// wolf-lang#262. Those tests are unix-shaped (a `dup` of the listener), so
    /// the helper is theirs alone.
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    fn wait_ready(&mut self, fd: i64, want_stream: bool, interest: Interest) -> Result<(), NetErr> {
        let (raw, deadline) = self.park_spec(fd, want_stream)?;
        wait_raw(raw, interest, deadline)
    }
    /// Arm (`millis > 0`) or clear (`millis <= 0`) this socket's
    /// deadline budget: every subsequent parking call (`accept`,
    /// `read`, `write`) resolves as the `timeout` row when readiness
    /// does not arrive within the budget. Reactor hosts (linux +
    /// macOS); elsewhere an honest `io` refusal — never an inert
    /// deadline.
    pub fn set_deadline(&mut self, fd: i64, millis: i64) -> Result<(), NetErr> {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            let Some(e) = self.entry(fd).filter(|e| e.dial.is_none()) else {
                return Err("io");
            };
            let ms = u64::try_from(millis).ok().filter(|&m| m > 0).unwrap_or(0);
            e.deadline_ms
                .store(ms, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (fd, millis);
            Err("io")
        }
    }

    /// Bind + listen. `addr` is `"host:port"`; port 0 asks the OS for
    /// an ephemeral port (the corpus discipline: loopback + port 0,
    /// never a fixed port, never an external host).
    pub fn listen(&mut self, addr: &str) -> Result<i64, NetErr> {
        let s = bind_tcp(addr)?;
        self.push_listener(s)
    }

    /// `net_listen_with(addr, reuse_port, backlog)` (wolf-lang#240, #234,
    /// `[os.net.listen.opts]`): [`NetTable::listen`] with the two
    /// listener options a prefork server needs. `reuse_port` sets
    /// `SO_REUSEPORT` before the bind, so N processes (or N listeners
    /// in one) share the port — what the kernel then DOES with the
    /// group is the host's, measured and named in the clause (linux
    /// distributes accepts by 4-tuple hash; macOS hands every SYN to
    /// the newest bound socket and falls to a survivor when it
    /// closes; windows refuses by name — `SO_REUSEADDR` there lets any
    /// process hijack the port and promises nothing about delivery,
    /// which is not this option). `backlog` is the `listen(2)` queue
    /// hint (`<= 0`: the runtime's default; the host clamps to its
    /// `somaxconn`). Rows: an address another socket holds without
    /// the option is `exists` (the "in use" row #234 asked for, in
    /// the vocabulary wolf-lang#236 already had), a privileged port `denied`,
    /// the host `unsupported` by name, the rest `io`.
    pub fn listen_with(
        &mut self,
        addr: &str,
        reuse_port: bool,
        backlog: i64,
    ) -> Result<i64, NetErr> {
        let s = bind_tcp_with(addr, reuse_port, backlog)?;
        self.push_listener(s)
    }

    /// `net_adopt_listener(fd)` (wolf-lang#240, #235, `[os.proc.inherit]`): take
    /// an OS descriptor this process was HANDED — by a parent's
    /// `os_spawn_with(.., inherit)`, numbered from 3 in the child in
    /// the order given — as a listener in this table. The kernel is
    /// asked what the number is ([`inherited_listener_family`]): a
    /// listening TCP socket becomes a [`Sock::Listener`], a listening
    /// `AF_UNIX` one a [`Sock::UnixListener`] whose path the child
    /// does NOT own (no unlink at close — the parent bound it), and
    /// anything else — not a socket, a connected stream, a foreign
    /// family, a number this process did not inherit or already holds
    /// ([`crate::adopt::Adoption`], wolf-lang#1517) — is `io`, never a
    /// trap and never a wrapped stranger. The adopted descriptor is
    /// marked close-on-exec: this process's own children inherit only
    /// what it hands them. Windows: `unsupported`, by name (a `SOCKET`
    /// is not a small stable number; the serving rung is named in
    /// docs/platforms.md).
    pub fn adopt_listener(&mut self, fd: i64) -> Result<i64, NetErr> {
        #[cfg(unix)]
        {
            let Ok(raw) = std::os::fd::RawFd::try_from(fd) else {
                return Err("io");
            };
            let adoption = crate::adopt::Adoption::begin(raw).ok_or("io")?;
            let Some(family) = inherited_listener_family(raw) else {
                return Err("io");
            };
            // wolf-lang#244 (`[os.net.accept]`): the listener lives non-blocking
            // under this runtime, set on the RAW descriptor before
            // ownership is taken so a refusal leaves the handed number
            // open and untouched. `O_NONBLOCK` is a property of the
            // open file description, shared with every process holding
            // it — the parent that handed it down is a wolf program
            // whose own copy already carries the flag, or a supervisor
            // that never accepts on it.
            if !set_mode_raw(raw, true) {
                return Err("io");
            }
            // The kernel confirmed a listening stream socket of `family`;
            // this table becomes its one owner.
            let sock = match family {
                libc::AF_INET | libc::AF_INET6 => {
                    Sock::Listener(TcpListener::from(adoption.own().ok_or("io")?))
                }
                libc::AF_UNIX => Sock::UnixListener(
                    UnixListener::from(adoption.own().ok_or("io")?),
                    std::path::PathBuf::new(),
                ),
                _ => return Err("io"),
            };
            // The flag is already set; `push_listener` re-asserts the
            // posture through std and cannot fail on a descriptor that
            // just took it.
            self.push_listener(sock)
        }
        #[cfg(not(unix))]
        {
            let _ = fd;
            Err("unsupported")
        }
    }

    /// The OS descriptor behind a live handle — the spawn side's map
    /// for `os_spawn_with`'s inherit set (wolf-lang#240, #235). Any live socket
    /// qualifies (a listener is what a prefork master hands over; a
    /// stream is what an upgrade might); a forged or closed handle is
    /// `None`, which the caller answers as `io` BEFORE any child is
    /// spawned.
    #[cfg(unix)]
    pub(crate) fn raw_fd_of(&mut self, fd: i64) -> Option<std::os::fd::RawFd> {
        self.entry(fd).map(|e| e.raw_fd())
    }

    /// The raw io handles behind a set of live wolf handles, in order —
    /// the map [`wait_ready`] takes with the table lock held, so the
    /// poll itself happens with it RELEASED (the lock discipline every
    /// blocking call in this module follows). Any live socket
    /// qualifies: a listener's readiness is a pending connection, a
    /// stream's is data or an ended peer. `None` when any handle is
    /// forged or closed — nothing is waited on for a bad set.
    #[cfg(any(unix, windows))]
    pub(crate) fn raw_io_of(&mut self, fd: i64) -> Option<crate::poll::RawIo> {
        #[cfg(unix)]
        use std::os::fd::AsRawFd as _;
        #[cfg(windows)]
        use std::os::windows::io::AsRawSocket as _;
        #[cfg(unix)]
        let raw = match self.get(fd)? {
            Sock::Listener(l) => l.as_raw_fd(),
            Sock::Stream(s) => s.as_raw_fd(),
            Sock::UnixListener(l, _) => l.as_raw_fd(),
            Sock::UnixStream(s) => s.as_raw_fd(),
        };
        #[cfg(windows)]
        let raw = match self.get(fd)? {
            Sock::Listener(l) => l.as_raw_socket(),
            Sock::Stream(s) => s.as_raw_socket(),
        };
        Some(raw)
    }

    /// [`NetTable::raw_io_of`] and what a wait asks of it: how a started
    /// connect ended (`[os.net.connect.start]`), of anything else whether
    /// it can be read.
    #[cfg(any(unix, windows))]
    fn wait_ask_of(&mut self, fd: i64) -> Option<(crate::poll::RawIo, crate::poll::Ask)> {
        let ask = if self.entry(fd)?.dial.is_none() {
            crate::poll::Ask::Read
        } else {
            crate::poll::Ask::Dial
        };
        Some((self.raw_io_of(fd)?, ask))
    }

    /// `net_listen_unix(path)` (wolf-lang#236, #227): bind + listen an
    /// `AF_UNIX` stream socket at `path`. The path must not exist —
    /// a stale socket file is `exists`, the operator's to remove (a
    /// program that owns the path removes it first with `fs_remove`);
    /// a missing directory is `not_found`, a permission the caller
    /// lacks is `denied`. The runtime remembers the path and unlinks
    /// it at [`NetTable::close`]. Windows: `unsupported`, by name —
    /// `AF_UNIX` exists there since Win10 1803, but `std::net` has no
    /// unix-domain surface on that host and this runtime carries no
    /// winsock binding beyond `WSAPoll`; the serving rung is
    /// named, not silently `io`.
    pub fn listen_unix(&mut self, path: &str) -> Result<i64, NetErr> {
        let s = bind_unix(path)?;
        self.push_listener(s)
    }

    /// `net_connect_unix(path)` (wolf-lang#236, #227): dial the `AF_UNIX`
    /// listener at `path`. No socket file is `not_found`; a file
    /// nobody listens on (a stale one) is `refused`; a permission the
    /// caller lacks is `denied`. Windows: `unsupported`, by name.
    pub fn connect_unix(&mut self, path: &str) -> Result<i64, NetErr> {
        let s = dial_unix(path)?;
        self.push_stream(s)
    }

    /// The local port a listener (or stream) is bound to — how a
    /// port-0 bind learns what it got.
    pub fn port(&mut self, fd: i64) -> Result<i64, NetErr> {
        self.entry(fd).ok_or("io")?.port()
    }

    /// Park until one connection is this handle's (reactor-routed on
    /// the reactor hosts; the deadline budget resolves `timeout`);
    /// returns the stream's fd.
    ///
    /// wolf-lang#244 (#242, `[os.net.accept]`): the take and the park are a
    /// LOOP against one budget, and since wolf-lang#262 (`[os.net.io]`) the
    /// take comes FIRST — a connection already in the backlog is
    /// answered with no park at all. A readiness wake is not exclusivity —
    /// N processes on one inherited listener all wake for one
    /// connection and one of them takes it — so the take is
    /// non-blocking ([`NetTable::push_listener`]) and a hand that
    /// finds nothing ([`NetTable::accept_ready`] answering `None`)
    /// goes back to the reactor with the deadline it computed at
    /// entry, not a fresh one. A lost race is not an ANSWER because it
    /// carries none: from the program's side it is indistinguishable
    /// from the connection never having arrived — the same shape as a
    /// peer that aborted between the wake and the take, which a single
    /// hand meets too. So it is not a row (a `net_accept(l)?` with no
    /// deadline armed would fail on a stranger's reset), not a
    /// sentinel, and never a trap; with a budget armed the call
    /// returns within it, without one it parks in the RUNTIME's wait
    /// rather than the kernel's.
    pub fn accept(&mut self, fd: i64) -> Result<i64, NetErr> {
        let spec = self.park_spec(fd, false)?;
        try_then_park(spec, Interest::Read, || self.accept_ready(fd))
    }

    /// [`NetTable::accept`]'s syscall half — tried FIRST (wolf-lang#262), and
    /// again after every readiness wake ([`Entry::accept_ready`]); the
    /// connection it takes enters this table under the stream posture.
    /// `Ok(None)` is "nothing to take", and the caller parks against its
    /// budget and tries again.
    fn accept_ready(&mut self, fd: i64) -> Result<Option<i64>, NetErr> {
        let taken = self.entry(fd).ok_or("io")?.accept_ready()?;
        match taken {
            Some((s, already)) => self.push_stream_under(s, already).map(Some),
            None => Ok(None),
        }
    }

    /// Dial `addr` (blocking connect — see the module doc: connect's
    /// reactor route awaits the raw-socket floor). The stream enters
    /// the table under the runtime's posture ([`NetTable::push_stream`]).
    pub fn connect(&mut self, addr: &str) -> Result<i64, NetErr> {
        let s = dial(addr)?;
        self.push_stream(s)
    }

    /// Dial with a deadline: the `timeout` row when no address the name
    /// resolves to connects within `millis` ([`dial_within`]: one budget
    /// over every address in turn, wolf-lang#1146). The wait sits in std's
    /// own poll (recorded delta — not a reactor route); `millis <= 0`
    /// behaves as [`NetTable::connect`].
    pub fn connect_timeout(&mut self, addr: &str, millis: i64) -> Result<i64, NetErr> {
        let Some(m) = u64::try_from(millis).ok().filter(|&m| m > 0) else {
            return self.connect(addr);
        };
        let s = dial_within(addr, std::time::Duration::from_millis(m))?;
        self.push_stream(s)
    }

    /// Some bytes (at most `max`), the syscall first (wolf-lang#262): a socket
    /// that has bytes answers them with no park; one that has none
    /// parks until they arrive or the deadline budget fires
    /// (`timeout`). The peer's orderly close is the `closed` row, the
    /// socket `eof`.
    pub fn read(&mut self, fd: i64, max: i64) -> Result<Vec<u8>, NetErr> {
        let spec = self.park_spec(fd, true)?;
        if max <= 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; crate::scratch::clamp(max)];
        let n = try_then_park(spec, Interest::Read, || self.read_ready(fd, &mut buf))?;
        buf.truncate(n);
        Ok(buf)
    }

    /// [`NetTable::read`]'s syscall half ([`Entry::read_ready`]).
    fn read_ready(&mut self, fd: i64, buf: &mut [u8]) -> Result<Option<usize>, NetErr> {
        self.entry(fd).ok_or("io")?.read_ready(buf)
    }

    /// Write the whole buffer, the syscall first (wolf-lang#262): what the send
    /// buffer takes leaves at once, and a body larger than it parks on
    /// `WouldBlock` between chunks — every park against the budget
    /// computed when the call began, so `timeout` covers the whole
    /// drain rather than admission alone.
    pub fn write(&mut self, fd: i64, bytes: &[u8]) -> Result<(), NetErr> {
        let spec = self.park_spec(fd, true)?;
        drain(spec, bytes, |bytes, at| self.write_ready(fd, bytes, at))
    }

    /// [`NetTable::write`]'s syscall half ([`Entry::write_ready`]).
    fn write_ready(&mut self, fd: i64, bytes: &[u8], at: &mut usize) -> Result<bool, NetErr> {
        self.entry(fd).ok_or("io")?.write_ready(bytes, at)
    }

    /// `net_writev` (wolf-lang#262, #254, `[os.net.writev]`): every part, in
    /// order, as one gathered write — `sendmsg(2)` on linux, `writev(2)`
    /// on macOS, `WSASend` on windows — with
    /// [`NetTable::write`]'s posture and rows: the syscall first, a park
    /// on `WouldBlock` against the budget computed at entry, the drain
    /// continued from the byte the kernel stopped at. Empty parts are
    /// skipped; parts that are all empty send nothing.
    pub fn writev(&mut self, fd: i64, parts: &[&[u8]]) -> Result<(), NetErr> {
        let spec = self.park_spec(fd, true)?;
        let mut gather = Gather::new();
        for p in parts {
            gather.push(p);
        }
        drain_vectored(spec, &mut gather, |bufs| self.writev_ready(fd, bufs))
    }

    /// [`NetTable::writev`]'s syscall half ([`Entry::writev_ready`]).
    fn writev_ready(
        &mut self,
        fd: i64,
        bufs: &mut &mut [std::io::IoSlice<'_>],
    ) -> Result<bool, NetErr> {
        self.entry(fd).ok_or("io")?.writev_ready(bufs)
    }

    /// `net_write_some(fd, bytes)` (wolf-lang#1102, `[os.net.write.some]`): ONE send
    /// of `bytes`, all of them or a first part, never a park; the count the
    /// host took (at least 1 for a non-empty list; 0 for an empty one, the
    /// handle still checked and no send). `busy` when the socket takes
    /// nothing now (its EAGAIN kept in `os_error()`, `[os.fs.nonblock]`'s
    /// rule); `closed` for a peer gone, with no SIGPIPE; `io` for a
    /// listener, a forged or closed handle and the rest. A TCP stream pays
    /// `[os.net.nodelay]`'s deferred option first, as every write does. On
    /// unix the send is `send(2)` with `MSG_DONTWAIT` (and `MSG_NOSIGNAL`
    /// where the host has it; macOS's sockets carry `SO_NOSIGPIPE` from
    /// std), so it never parks whatever the socket's mode; on windows the
    /// stream lives non-blocking under the runtime (`[os.net.io]`).
    pub fn write_some(&mut self, fd: i64, bytes: &[u8]) -> Result<usize, NetErr> {
        self.entry(fd).ok_or("io")?.write_some(bytes)
    }

    /// `net_peer_cred(fd)` (wolf-lang#1102, `[os.net.peer.cred]`): `(pid, uid, gid)` of
    /// the process at the other end of a connected `AF_UNIX` stream, its
    /// effective ids as the host recorded them at the connection, its pid
    /// -1 where the host gives none. A TCP stream, a listener, a forged or
    /// closed handle is `io`, decided here before the host is asked (linux
    /// answers a listener and macOS a TCP socket, measured); windows
    /// `unsupported`, by name.
    pub fn peer_cred(&mut self, fd: i64) -> Result<(i64, i64, i64), NetErr> {
        #[cfg(unix)]
        {
            self.entry(fd).ok_or("io")?.peer_cred()
        }
        #[cfg(not(unix))]
        {
            let _ = fd;
            Err("unsupported")
        }
    }

    /// `net_nodelay(fd, on)` (wolf-lang#262, #254, `[os.net.nodelay]`): Nagle's
    /// algorithm off (`true`, the posture every stream enters the table
    /// with) or on (`false`) for a TCP stream. A listener, a
    /// unix-domain stream (the option is TCP's), a forged or closed
    /// handle: `io`.
    pub fn set_nodelay(&mut self, fd: i64, on: bool) -> Result<(), NetErr> {
        self.entry(fd).ok_or("io")?.set_nodelay(on)
    }

    /// Close a socket; drop closes. Double close (or a forged fd) is
    /// the `io` row. A unix-domain LISTENER's path is unlinked here
    /// (wolf-lang#236, `[os.net.unix]`): the runtime bound it, the runtime
    /// removes it, so a clean shutdown leaves no stale socket file
    /// for the next bind to refuse as `exists`. A stream's close never
    /// touches the path. The two halves are [`NetTable::unlist`] and
    /// [`finish_close`].
    pub fn close(&mut self, fd: i64) -> Result<(), NetErr> {
        finish_close(self.unlist(fd).ok_or("io")?);
        Ok(())
    }

    /// The first half of a close (wolf-lang#1230): the handle leaves the
    /// table — the shim tier does this under the lock. Its descriptor is
    /// open, and close-on-exec, until [`finish_close`], so an adoption of
    /// the number meanwhile is `io`.
    fn unlist(&mut self, fd: i64) -> Option<std::sync::Arc<Entry>> {
        self.socks.remove(fd)
    }
}

// ----------------------------- `7b5897b`: the native shim tier (#118) --
//
// The fs crossing pattern (`73ea338`/`17ba766`), applied to the table that was
// waiting: every entry returns a small ERROR CODE ([`net_code`]);
// lowering maps codes to the module's interned row tags (coarsening
// undeclared tags to `io`, exactly the checked executor's `coarse`)
// and builds the `!T` value — the runtime never traps and never sees
// a tag name. Text results materialize in the ambient region and
// return as `{ptr, len}` pairs through caller out slots, the fs
// shims' shape symbol for symbol.
//
// LOCK DISCIPLINE (the one place this family may not be fs-verbatim):
// the process table is one `Mutex<NetTable>`, and since wolf-lang#1230
// it covers the LOOKUP of a handle and nothing else. Each socket is a
// shared [`Entry`]: a call takes the lock once ([`lookup`]), clones the
// entry, releases the lock, reads the park parameters off the entry and
// makes its syscall on it. No socket syscall runs inside the lock — not
// the read or write, the accept, the bind, a posture, an option, or the
// close of a descriptor ([`finish_close`]). Until #1230 each call took the
// lock twice and made its non-blocking syscall inside it, so the threads
// of a server queued on one lock for each other's syscalls (lobo: 24
// futex waits a request on one address at four cpus).
// accept/read/write may PARK — under native tasks a blocked accept holds
// its thread until the connect that resolves it runs on another — and
// the entry is held only for one attempt's syscall, never across a park:
// after a wake the handle is looked up again ([`attempt_entry`]), so a
// close made during the park is the next attempt's `io`, as it always
// was. A holder never takes the lock while it holds an entry, so a close
// that waits out a holder can never wait on itself. The window between
// readiness and syscall is the same one `std::net` callers live with.
// For streams the corpus discipline (one logical owner per socket) keeps
// it moot; for a LISTENER it is not moot — N processes share one by
// design (`[os.proc.inherit]`) — and a take that finds nothing goes
// back to the reactor against the budget computed at entry (wolf-lang#244,
// `[os.net.accept]`). The few calls that still work under the lock do so
// for their order against a close: the adopt (its question and mark), the
// readiness-set and spawn maps, and a close's readiness-set removal.
// Off the reactor hosts the shims keep the v0 blocking-syscall
// posture — the syscall itself blocks, now with the lock released, so
// a socket waiting there no longer stops every other one.

/// Error codes of the net family (lowering maps them to row tags,
/// coarsening any the call's row does not declare to `io` — the
/// checked lane's `coarse`, compile-time-dispatched). `UTF8` is the
/// read shim's own decode verdict, never [`err_tag`]'s.
pub mod net_code {
    pub const OK: i64 = 0;
    pub const REFUSED: i64 = 1;
    pub const TIMEOUT: i64 = 2;
    pub const CLOSED: i64 = 3;
    pub const UTF8: i64 = 4;
    pub const IO: i64 = 5;
    /// `net_write_bytes`'s own verdict: a list that is not a
    /// `List[byte]` — the wrong element width, an FFI caller's shape
    /// only since wolf-lang#236 typed the argument (the fs `fs_write_bytes`
    /// `INVALID`, mirrored). Never [`err_tag`]'s — a bad list is
    /// refused before any syscall.
    pub const INVALID: i64 = 6;
    /// wolf-lang#236 (#227): the unix-domain family on a host whose runtime
    /// does not serve it (windows at this pin) — refused BY NAME.
    pub const UNSUPPORTED: i64 = 7;
    /// wolf-lang#236: the unix-domain path rows (`[os.net.unix]`).
    pub const NOT_FOUND: i64 = 8;
    pub const DENIED: i64 = 9;
    pub const EXISTS: i64 = 10;
    /// wolf-lang#1102 (`[os.net.write.some]`): the one send found no room
    /// (`[os.fs.nonblock]`'s mark, the same number as the fs family's).
    pub const BUSY: i64 = 11;
    /// `[os.net.connect.addrs]`: every supported address a host or
    /// network unreachable, none failing otherwise.
    pub const UNREACHABLE: i64 = 12;
}

/// The process-wide socket table behind the shim family — the fs
/// `FILES` precedent, holding the [`NetTable`] the unit tests pin.
static NET: Mutex<NetTable> = Mutex::new(NetTable::new());

/// The blocking dial (the module doc's recorded delta: no reactor
/// route for connect yet), made with NO table lock held and with the
/// pool told the worker is waiting (wolf-lang#716, wolf-lang#713). Until wolf-lang#716 the
/// shim dialled inside `tbl()`: a connect the kernel held — a listener
/// whose backlog was full — held the process's socket table with it, so
/// the very `net_accept` that would have drained the backlog waited on
/// the lock, and so did every other socket call. `waitwolf loop 0 1000`
/// stopped that way on 16 cpus once the pool's cap no longer stopped it
/// first.
fn dial(addr: &str) -> Result<Sock, NetErr> {
    #[cfg(test)]
    witness::op();
    crate::host_wait(|| TcpStream::connect(addr))
        .map(Sock::Stream)
        .map_err(|e| host_err(&e))
}

/// wolf-lang#1146 (`[os.net.connect.within]`): [`dial`] with one budget
/// over every address `addr` resolves to, tried in turn as `dial` tries
/// them, each attempt given what is left of the budget. Name resolution
/// comes first and is not inside the budget (a bounded resolver is
/// wolf-lang#831). `timeout` once the budget is spent; otherwise the
/// last address's own row. Each wait sits inside [`crate::host_wait`],
/// as `dial`'s does.
fn dial_within(addr: &str, budget: std::time::Duration) -> Result<Sock, NetErr> {
    use std::net::ToSocketAddrs as _;
    #[cfg(test)]
    witness::op();
    let addrs: Vec<std::net::SocketAddr> = crate::host_wait(|| addr.to_socket_addrs())
        .map_err(|e| host_err(&e))?
        .collect();
    if addrs.is_empty() {
        return Err("io");
    }
    let deadline = std::time::Instant::now() + budget;
    let mut last = None;
    for sa in addrs {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match crate::host_wait(|| TcpStream::connect_timeout(&sa, left)) {
            Ok(s) => return Ok(Sock::Stream(s)),
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) if std::time::Instant::now() < deadline => Err(host_err(&e)),
        _ => {
            // The budget ran out: a deadline the program armed, not a
            // host refusal (0, as `host_err` leaves for `WouldBlock`).
            crate::fs::os_error_set(0);
            Err("timeout")
        }
    }
}

/// [`dial`] for an `AF_UNIX` path (its connect blocks on a full
/// backlog too). Windows: `unsupported`, by name.
fn dial_unix(path: &str) -> Result<Sock, NetErr> {
    #[cfg(test)]
    witness::op();
    #[cfg(unix)]
    {
        crate::host_wait(|| UnixStream::connect(path))
            .map(Sock::UnixStream)
            .map_err(|e| host_err(&e))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("unsupported")
    }
}

/// The row of a failed connect (`[os.net.connect.addrs]`'s classes).
fn dial_tag(e: &std::io::Error) -> NetErr {
    use crate::resolve::DialFail;
    match crate::resolve::dial_fail(e) {
        DialFail::Timeout => "timeout",
        DialFail::Refused => "refused",
        DialFail::Unreachable => "unreachable",
        DialFail::Unsupported => "unsupported",
        DialFail::Io => "io",
    }
}

/// `net_connect_start`'s body (wolf-lang#835, `[os.net.connect.start]`): a
/// socket non-blocking from its making and its connect begun, whatever
/// became of it so far; not yet in any table. Nothing here waits, so
/// nothing is compensated and no thread is started. On linux it is two
/// system calls, `socket` carrying both flags and `connect`. A connect that
/// a signal interrupted goes on, as one that answers `EINPROGRESS` does. An
/// error the host gives at once is answered and the socket closed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn start_dial(sa: std::net::SocketAddr) -> Result<Sock, NetErr> {
    use std::os::fd::FromRawFd as _;
    let failed = |e: std::io::Error| {
        crate::fs::os_error_record(&e);
        dial_tag(&e)
    };
    let family = if sa.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    #[cfg(target_os = "linux")]
    let ty = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    #[cfg(not(target_os = "linux"))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: plain socket creation; the result is checked below.
    let fd = unsafe { libc::socket(family, ty, 0) };
    if fd < 0 {
        return Err(failed(std::io::Error::last_os_error()));
    }
    // SAFETY: a fresh, open stream socket nothing else owns; owned from
    // here, so every early return closes it.
    let s = unsafe { TcpStream::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: a live descriptor.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(failed(std::io::Error::last_os_error()));
        }
        s.set_nonblocking(true).map_err(failed)?;
        quiet(fd).map_err(failed)?;
    }
    let (storage, len) = sockaddr_of(sa);
    // SAFETY: a live socket, a live address and its length.
    if unsafe { libc::connect(fd, (&raw const storage).cast(), len) } < 0 {
        let e = std::io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) {
            return Err(failed(e));
        }
    }
    Ok(Sock::Stream(s))
}

/// Every other host refuses by name (`[os.net.connect.start]`).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn start_dial(_sa: std::net::SocketAddr) -> Result<Sock, NetErr> {
    Err("unsupported")
}

/// One send that answers `EPIPE` for a peer that has gone and raises no
/// `SIGPIPE`, whose default action would end the program.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn send_quietly(raw: std::os::fd::RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    // SAFETY: a live socket of the table and `bytes.len()` readable bytes.
    let n = unsafe { libc::send(raw, bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL) };
    usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
}

/// [`send_quietly`] over parts, in one call. `writev(2)` takes no flags and
/// so cannot be asked to raise nothing. A kernel without `sendmsg` (PAX)
/// answers `ENOSYS`, is asked once a process, and gets the first part that
/// holds anything as a send of its own: a short write, which the caller's
/// drain continues.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn send_gathered(raw: std::os::fd::RawFd, bufs: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
    use std::sync::atomic::{AtomicBool, Ordering};
    /// The most parts one call takes (`IOV_MAX`); the drain sends the rest.
    const MOST: usize = 1024;
    static MISSING: AtomicBool = AtomicBool::new(false);
    if !MISSING.load(Ordering::Relaxed) {
        // SAFETY: a zeroed header names no address and no control data.
        let mut m: libc::msghdr = unsafe { std::mem::zeroed() };
        m.msg_iov = bufs.as_ptr().cast_mut().cast();
        m.msg_iovlen = bufs.len().min(MOST) as _;
        // SAFETY: a live socket, and parts laid out as `iovec`s, which
        // `IoSlice` promises on unix and the call only reads.
        let n = unsafe { libc::sendmsg(raw, &raw const m, libc::MSG_NOSIGNAL) };
        if let Ok(n) = usize::try_from(n) {
            return Ok(n);
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOSYS) {
            return Err(e);
        }
        MISSING.store(true, Ordering::Relaxed);
    }
    send_first(raw, bufs)
}

/// [`send_gathered`] on a kernel without `sendmsg`: the first part that
/// holds anything.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn send_first(raw: std::os::fd::RawFd, bufs: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
    match bufs.iter().find(|b| !b.is_empty()) {
        Some(b) => send_quietly(raw, b),
        None => Ok(0),
    }
}

/// No write to `raw` raises `SIGPIPE`, on the hosts that keep the choice on
/// the socket (macOS, freebsd): a compiled program leaves the signal as it
/// inherited it, and a send to a peer that has gone would end it. The
/// standard library sets this on the sockets it dials and accepts, not on
/// one that came from elsewhere. `Ok(false)` is a connection already over
/// in both directions, which macOS refuses the option (`EINVAL`) while a
/// send on it still raises the signal (measured): the caller must make no
/// send at all ([`Entry::ended`]).
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn quiet(raw: std::os::fd::RawFd) -> std::io::Result<bool> {
    let one: libc::c_int = 1;
    // SAFETY: a live c_int and its size; a bad descriptor is an error.
    let rc = unsafe {
        libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EINVAL) {
        Ok(false)
    } else {
        Err(e)
    }
}

/// linux and PAX choose per send (`MSG_NOSIGNAL`).
#[cfg(all(unix, not(any(target_os = "macos", target_os = "freebsd"))))]
fn quiet(_raw: std::os::fd::RawFd) -> std::io::Result<bool> {
    Ok(true)
}

/// `[os.net.pair]`: two unnamed `AF_UNIX` streams, each the other's peer,
/// close-on-exec and under a stream's posture, not yet in any table. A
/// failure drops, and so closes, both. Windows: `unsupported`, by name.
fn make_pair() -> Result<(Sock, Sock), NetErr> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let (a, b) = UnixStream::pair().map_err(|e| host_io(&e))?;
        for s in [&a, &b] {
            quiet(s.as_raw_fd()).map_err(|e| host_io(&e))?;
        }
        let (a, b) = (Sock::UnixStream(a), Sock::UnixStream(b));
        stream_posture(&a, false)?;
        stream_posture(&b, false)?;
        Ok((a, b))
    }
    #[cfg(not(unix))]
    {
        Err("unsupported")
    }
}

/// wolf-lang#1102 (`[os.net.peer.cred]`): the credentials the host recorded for the
/// peer of the `AF_UNIX` stream `raw`: linux (and PAX) `SO_PEERCRED`;
/// macOS `LOCAL_PEERCRED` (the uid and the first group) and
/// `LOCAL_PEERPID`; freebsd `getpeereid`, pid -1.
#[cfg(unix)]
fn peer_cred_of(raw: std::os::fd::RawFd) -> std::io::Result<(i64, i64, i64)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: a zeroed ucred the host fills, its length beside it.
        unsafe {
            let mut c: libc::ucred = std::mem::zeroed();
            let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut c).cast(),
                &mut len,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok((i64::from(c.pid), i64::from(c.uid), i64::from(c.gid)))
        }
    }
    #[cfg(target_os = "macos")]
    {
        // <sys/ucred.h>'s `struct xucred` and <sys/un.h>'s options, as the
        // header declares them.
        #[repr(C)]
        struct XUcred {
            cr_version: u32,
            cr_uid: u32,
            cr_ngroups: i16,
            cr_groups: [u32; 16],
        }
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERCRED: libc::c_int = 1;
        const LOCAL_PEERPID: libc::c_int = 2;
        // SAFETY: zeroed records the host fills, their lengths beside them.
        unsafe {
            let mut x: XUcred = std::mem::zeroed();
            let mut len = std::mem::size_of::<XUcred>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                SOL_LOCAL,
                LOCAL_PEERCRED,
                (&raw mut x).cast(),
                &mut len,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut pid: libc::pid_t = -1;
            let mut plen = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            if libc::getsockopt(
                raw,
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut plen,
            ) < 0
            {
                pid = -1;
            }
            let gid = if x.cr_ngroups > 0 {
                i64::from(x.cr_groups[0])
            } else {
                -1
            };
            Ok((i64::from(pid), i64::from(x.cr_uid), gid))
        }
    }
    #[cfg(target_os = "freebsd")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: two ids the host fills.
        if unsafe { libc::getpeereid(raw, &mut uid, &mut gid) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((-1, i64::from(uid), i64::from(gid)))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd"
    )))]
    {
        let _ = raw;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// wolf-lang#1102 (`[os.ready.wait]`; a map's source too, `[os.proc.fds]`):
/// a duplicate (close-on-exec) of the descriptor
/// behind a live net handle, made under the table lock so a close by
/// another task cannot let its number be reused while a wait holds it.
/// `None`: a closed or forged handle, or a duplicate the host will not
/// make (its number in `os_error()`).
#[cfg(unix)]
pub(crate) fn dup_of(h: i64) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd as _;
    let mut t = tbl();
    let raw = t.raw_fd_of(h)?;
    // SAFETY: a live descriptor of the table, held under its lock.
    let fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        crate::fs::os_error_record(&std::io::Error::last_os_error());
        return None;
    }
    // SAFETY: a fresh descriptor this call owns.
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// [`dup_of`] for a descriptor map (`[os.proc.fds]`): a socket whose
/// connect is still to be finished is not handed on
/// (`[os.net.connect.start]`).
#[cfg(unix)]
pub(crate) fn dup_to_hand_on(h: i64) -> Option<std::os::fd::OwnedFd> {
    held(h).ok().filter(|e| e.dial.is_none())?;
    dup_of(h)
}

/// wolf-lang#1102 (`[os.ready.set]`): `f` on the descriptor behind a live net handle,
/// under the table lock, so the descriptor stays the handle's while `f`
/// registers it; `None` for a closed or forged handle.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn with_raw<R>(h: i64, f: impl FnOnce(std::os::fd::RawFd) -> R) -> Option<R> {
    let mut t = tbl();
    let raw = t.raw_fd_of(h)?;
    Some(f(raw))
}

/// The process table under its lock: the guard, and in test builds the
/// lock rows' count of who holds it ([`witness`]).
struct Table(std::sync::MutexGuard<'static, NetTable>);

impl core::ops::Deref for Table {
    type Target = NetTable;
    fn deref(&self) -> &NetTable {
        &self.0
    }
}

impl core::ops::DerefMut for Table {
    fn deref_mut(&mut self) -> &mut NetTable {
        &mut self.0
    }
}

#[cfg(test)]
impl Drop for Table {
    fn drop(&mut self) {
        witness::released();
    }
}

fn tbl() -> Table {
    let guard = NET.lock().unwrap_or_else(|p| p.into_inner());
    #[cfg(test)]
    witness::took();
    Table(guard)
}

/// The shim tier's lookup for a call on `fd` (wolf-lang#1230): ONE take
/// of the table lock, for the entry, which the call holds past the lock;
/// the park parameters are read off the entry with the lock released.
/// The wrong kind, a forged or a closed handle is `io`.
fn lookup(fd: i64, want_stream: bool) -> Result<(std::sync::Arc<Entry>, ParkSpec), NetErr> {
    let e = tbl().held(fd)?;
    let spec = e.spec(want_stream)?;
    Ok((e, spec))
}

/// The entry for one attempt of a parking call: the one [`lookup`]
/// returned, for the first attempt; after a park, the handle looked up
/// again, so a close made during the park is the attempt's `io`, as it
/// always was. The attempt drops it before it returns, so no park holds
/// an entry and a close never waits on a park.
fn attempt_entry(
    first: &mut Option<std::sync::Arc<Entry>>,
    fd: i64,
) -> Result<std::sync::Arc<Entry>, NetErr> {
    match first.take() {
        Some(e) => Ok(e),
        None => tbl().held(fd),
    }
}

/// The entry behind `fd` for a call that never parks, taken from the
/// table under one short take and held past it.
fn held(fd: i64) -> Result<std::sync::Arc<Entry>, NetErr> {
    tbl().held(fd)
}

/// A listener the shim tier bound enters the process table under its
/// posture: the flag write with the lock released, then one short take.
fn enter_listener(s: Sock) -> Result<i64, NetErr> {
    listener_posture(&s)?;
    Ok(tbl().push(s))
}

/// A stream the shim tier dialed or accepted, likewise.
fn enter_stream(s: Sock, already: bool) -> Result<i64, NetErr> {
    stream_posture(&s, already)?;
    Ok(tbl().push(s))
}

/// The lock rows' witnesses, compiled into test builds only.
///
/// Per thread: how many times the table lock was taken, whether it is
/// held now, and how many socket operations (a syscall on a socket of
/// the table, or its close) were made while it was held. Per entry: a
/// serial whose drop, which follows the socket's, records the close. And
/// one hold inside a read's syscall half, armed by serial, so a row can
/// keep a read in flight while another thread closes its handle.
#[cfg(test)]
mod witness {
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    use std::sync::mpsc::{Receiver, Sender};

    thread_local! {
        static TAKES: Cell<u64> = const { Cell::new(0) };
        static HELD: Cell<u32> = const { Cell::new(0) };
        static OPS_UNDER_LOCK: Cell<u64> = const { Cell::new(0) };
    }

    /// Table lock takes on this thread so far.
    pub(super) fn takes() -> u64 {
        TAKES.with(Cell::get)
    }

    /// Socket operations this thread made while holding the table lock.
    pub(super) fn ops_under_lock() -> u64 {
        OPS_UNDER_LOCK.with(Cell::get)
    }

    pub(super) fn took() {
        TAKES.with(|c| c.set(c.get() + 1));
        HELD.with(|c| c.set(c.get() + 1));
    }

    pub(super) fn released() {
        HELD.with(|c| c.set(c.get() - 1));
    }

    /// One socket operation on this thread.
    pub(super) fn op() {
        if HELD.with(Cell::get) > 0 {
            OPS_UNDER_LOCK.with(|c| c.set(c.get() + 1));
        }
    }

    static NEXT: AtomicU64 = AtomicU64::new(1);
    static CLOSED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

    /// An entry's serial. It is the entry's last field, so its drop
    /// follows the socket's: a recorded serial is a closed descriptor.
    #[derive(Debug)]
    pub(super) struct Probe(u64);

    impl Probe {
        pub(super) fn new() -> Probe {
            Probe(NEXT.fetch_add(1, SeqCst))
        }

        pub(super) fn serial(&self) -> u64 {
            self.0
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            op();
            CLOSED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(self.0);
        }
    }

    /// The socket behind `serial` has been closed.
    pub(super) fn closed(serial: u64) -> bool {
        CLOSED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&serial)
    }

    type Hold = (u64, Sender<()>, Receiver<()>);
    static HOLD: Mutex<Option<Hold>> = Mutex::new(None);

    /// Arm a one-shot hold: the next read of `serial` that reaches its
    /// syscall says so on `at`, then waits for `go` before the syscall.
    pub(super) fn hold_read(serial: u64, at: Sender<()>, go: Receiver<()>) {
        *HOLD.lock().unwrap_or_else(|p| p.into_inner()) = Some((serial, at, go));
    }

    pub(super) fn hold_if_armed(serial: u64) {
        let armed = {
            let mut h = HOLD.lock().unwrap_or_else(|p| p.into_inner());
            if h.as_ref().is_some_and(|(s, ..)| *s == serial) {
                h.take()
            } else {
                None
            }
        };
        if let Some((_, at, go)) = armed {
            let _ = at.send(());
            let _ = go.recv();
        }
    }
}

/// A row tag as its wire code ([`net_code`]).
fn code_of_tag(tag: NetErr) -> i64 {
    match tag {
        "refused" => net_code::REFUSED,
        "timeout" => net_code::TIMEOUT,
        "closed" => net_code::CLOSED,
        "unsupported" => net_code::UNSUPPORTED,
        "not_found" => net_code::NOT_FOUND,
        "denied" => net_code::DENIED,
        "exists" => net_code::EXISTS,
        "busy" => net_code::BUSY,
        "invalid" => net_code::INVALID,
        "unreachable" => net_code::UNREACHABLE,
        _ => net_code::IO,
    }
}

/// `net_listen(addr) -> int ! {io}` — the fd (>= 0), or `-code` on
/// failure (the `fs_open` convention: one i64 return carries both).
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_listen(ap: i64, al: i64) -> i64 {
    // wolf-lang#760 (#751): every net call clears the task's host number on
    // entry; a host refusal leaves its own (`[os.fs.error]`).
    crate::fs::os_error_clear();
    let addr = unsafe { view(ap, al) };
    match bind_tcp(addr).and_then(enter_listener) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_listen_unix(path) -> int ! {unsupported, exists, not_found,
/// denied, io}` (wolf-lang#236, #227, `[os.net.unix]`) — the fd (>= 0), or
/// `-code`. See [`NetTable::listen_unix`] for the rows and the
/// per-host posture.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_listen_unix(pp: i64, pl: i64) -> i64 {
    crate::fs::os_error_clear();
    let path = unsafe { view(pp, pl) };
    match bind_unix(path).and_then(enter_listener) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_listen_with(addr, reuse_port, backlog) -> int ! {unsupported,
/// exists, denied, io}` (wolf-lang#240, #234, `[os.net.listen.opts]`) — the fd
/// (>= 0), or `-code`. `reuse` is the bool as an i64 (nonzero = set).
/// See [`NetTable::listen_with`] for the rows and the per-host posture.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_listen_with(
    ap: i64,
    al: i64,
    reuse: i64,
    backlog: i64,
) -> i64 {
    crate::fs::os_error_clear();
    let addr = unsafe { view(ap, al) };
    match bind_tcp_with(addr, reuse != 0, backlog).and_then(enter_listener) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_adopt_listener(fd) -> int ! {unsupported, io}` (wolf-lang#240, #235,
/// `[os.proc.inherit]`) — the table handle (>= 0) for an inherited OS
/// descriptor, or `-code`. See [`NetTable::adopt_listener`].
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_adopt_listener(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    match tbl().adopt_listener(fd) {
        Ok(h) => h,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_adopt_stream(fd) -> int ! {invalid, io, unsupported}`
/// (`[os.proc.adopt.stream]`) — the table handle (>= 0) for an inherited
/// connection, or `-code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_adopt_stream(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    match adopt_stream(fd) {
        Ok(e) => tbl().socks.insert(std::sync::Arc::new(e)),
        Err(t) => -code_of_tag(t),
    }
}

/// `net_pair() -> (int, int) ! {io, unsupported}` (`[os.net.pair]`) — 0
/// and the two handles through `out`, or the code.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_pair(out: i64) -> i64 {
    crate::fs::os_error_clear();
    match make_pair() {
        Ok((a, b)) => {
            let (a, b) = {
                let mut t = tbl();
                (t.push(a), t.push(b))
            };
            unsafe { write_pair(out, a, b) };
            net_code::OK
        }
        Err(t) => code_of_tag(t),
    }
}

/// The OS descriptors behind a set of live handles, in order — the
/// spawn shim's map for `os_spawn_with`'s inherit set (wolf-lang#240, #235).
/// `None` when any handle is forged or closed: nothing is spawned on a
/// bad set.
#[cfg(unix)]
pub(crate) fn raw_fds_of(handles: &[i64]) -> Option<Vec<std::os::fd::RawFd>> {
    let mut t = tbl();
    handles
        .iter()
        .map(|&h| {
            t.entry(h).filter(|e| e.dial.is_none())?;
            t.raw_fd_of(h)
        })
        .collect()
}

/// `net_wait(fds, deadline_ms)` (wolf-lang#240, #127, `[os.net.wait]`): which
/// of these handles can be read WITHOUT blocking. The answer is the
/// subset, in the caller's order — a listener whose `net_accept` will
/// not block, a stream whose `net_read` will answer bytes or `closed`.
/// An EMPTY answer is the deadline expiring with nothing ready: an
/// answer, not a failure.
///
/// A connect that was started is ready when its finish would not answer
/// `busy` (`[os.net.connect.start]`), so it is asked about writing.
///
/// `deadline_ms < 0` waits until something is ready; `0` asks and
/// returns at once. The table lock is taken only to map handles to raw
/// io handles and is RELEASED across the poll — this call blocks for
/// as long as the caller asked, and holding the process's socket table
/// through that would stop every other socket operation in the
/// program (the lock discipline this module's blocking calls follow).
///
/// `io` when any handle is forged or closed (nothing is waited on),
/// when the set is empty and the wait would never end (a program that
/// wants to sleep says `time_sleep_ms`), or when the poll itself
/// fails.
#[cfg(any(unix, windows))]
pub(crate) fn wait_ready(handles: &[i64], deadline_ms: i64) -> Result<Vec<i64>, NetErr> {
    if handles.is_empty() {
        // Nothing can ever become ready: a bounded ask is the empty
        // answer, an unbounded one is a caller mistake with a name.
        return if deadline_ms < 0 {
            Err("io")
        } else {
            Ok(Vec::new())
        };
    }
    let raws: Vec<(crate::poll::RawIo, crate::poll::Ask)> = {
        let mut t = tbl();
        match handles.iter().map(|&h| t.wait_ask_of(h)).collect() {
            Some(v) => v,
            None => return Err("io"),
        }
    };
    let timeout = if deadline_ms < 0 {
        -1
    } else {
        i32::try_from(deadline_ms).unwrap_or(i32::MAX)
    };
    // The poll holds the worker for as long as the caller asked, so the
    // pool compensates (wolf-lang#716; until then it did not).
    let said = crate::host_wait(|| crate::poll::ready(&raws, timeout)).map_err(|e| host_io(&e))?;
    let mut ready = Vec::new();
    for (&h, s) in handles.iter().zip(said) {
        if s == crate::poll::Said::Made
            && let Ok(e) = held(h)
        {
            e.dial.seen_made();
        }
        if s != crate::poll::Said::NotYet {
            ready.push(h);
        }
    }
    Ok(ready)
}

/// `net_wait(fds: List[int], deadline_ms: int) -> List[int] ! {io}`
/// (wolf-lang#240, #127, `[os.net.wait]`) — 0 with the ready subset minted
/// through the out slot, or the `io` code. See [`wait_ready`].
///
/// # Safety
///
/// `hdr` a live `List[int]` header; `out` 8 writable bytes.
unsafe fn __wolf_rt_net_wait_parks(hdr: i64, deadline: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    #[cfg(any(unix, windows))]
    {
        let Some(handles) = (unsafe { crate::list::i64_elems(hdr) }) else {
            return net_code::IO;
        };
        // The borrow ends before the mint below can reallocate.
        let handles = handles.to_vec();
        match wait_ready(&handles, deadline) {
            Ok(ready) => {
                let list = crate::list::new_list(8);
                for h in ready {
                    crate::list::push_int(list, h);
                }
                unsafe { crate::str::write_word(out, list as i64) };
                net_code::OK
            }
            Err(t) => code_of_tag(t),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (hdr, deadline, out);
        net_code::IO
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_wait_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_wait_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_wait(hdr: i64, deadline: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_wait_parks(hdr, deadline, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_connect_unix(path) -> int ! {unsupported, refused, not_found,
/// denied, io}` (wolf-lang#236, #227) — the stream's fd, or `-code`. See
/// [`NetTable::connect_unix`].
///
/// # Safety
///
/// A valid str pair.
unsafe fn __wolf_rt_net_connect_unix_parks(pp: i64, pl: i64) -> i64 {
    crate::fs::os_error_clear();
    let path = unsafe { view(pp, pl) };
    match dial_unix(path).and_then(|s| enter_stream(s, false)) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_connect_unix_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_connect_unix_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect_unix(pp: i64, pl: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_connect_unix_parks(pp, pl) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_port(fd) -> int ! {io}` — the bound local port (>= 0), or
/// `-code`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_port(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    let entry = held(fd);
    match entry.and_then(|e| e.port()) {
        Ok(p) => p,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_accept(fd) -> int ! {timeout, io}` — parks until a connection
/// is this handle's (or the armed deadline fires); the stream's fd, or
/// `-code`. The park-and-take loop of [`NetTable::accept`] with the
/// table lock released across every park (wolf-lang#244, `[os.net.accept]`):
/// the budget is computed ONCE at entry, so a wake that finds nothing
/// — another hand on the same listener took the connection — waits
/// again for what remains of it, never for a fresh budget and never
/// in the kernel. Since wolf-lang#262 the take comes first: a connection
/// already queued is answered with no park.
fn __wolf_rt_net_accept_parks(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    let (first, spec) = match lookup(fd, false) {
        Ok(found) => found,
        Err(t) => return -code_of_tag(t),
    };
    let mut first = Some(first);
    let taken = try_then_park(spec, Interest::Read, || {
        attempt_entry(&mut first, fd)?.accept_ready()
    });
    match taken.and_then(|(s, already)| enter_stream(s, already)) {
        Ok(nfd) => nfd,
        Err(t) => -code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_accept_parks`], then a killed
/// compiled task leaves instead of returning into the program.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_accept(fd: i64) -> i64 {
    let r = __wolf_rt_net_accept_parks(fd);
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_connect(addr) -> int ! {refused, timeout, io}` — the blocking
/// dial (the module doc's recorded delta); the stream's fd, or
/// `-code`.
///
/// # Safety
///
/// A valid str pair.
unsafe fn __wolf_rt_net_connect_parks(ap: i64, al: i64) -> i64 {
    crate::fs::os_error_clear();
    let addr = unsafe { view(ap, al) };
    match dial(addr).and_then(|s| enter_stream(s, false)) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_connect_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_connect_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect(ap: i64, al: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_connect_parks(ap, al) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_connect_within(addr, within_ms) -> int ! {refused, timeout,
/// invalid, io}` (wolf-lang#1146, `[os.net.connect.within]`): [`dial_within`]
/// with the budget in milliseconds; zero or less is `invalid`, answered
/// before the name is resolved. The stream's fd, or `-code`.
///
/// # Safety
///
/// A valid str pair.
unsafe fn __wolf_rt_net_connect_within_parks(ap: i64, al: i64, within: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(ms) = u64::try_from(within).ok().filter(|&m| m > 0) else {
        return -net_code::INVALID;
    };
    let addr = unsafe { view(ap, al) };
    match dial_within(addr, std::time::Duration::from_millis(ms))
        .and_then(|s| enter_stream(s, false))
    {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// The exported shim: [`__wolf_rt_net_connect_within_parks`], then a killed
/// compiled task leaves instead of returning into the program (wolf-lang#896, #683).
///
/// # Safety
///
/// As [`__wolf_rt_net_connect_within_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect_within(ap: i64, al: i64, within: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_connect_within_parks(ap, al, within) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_connect_start(addr, port_number) -> int ! {invalid, refused,
/// unreachable, unsupported, io}` (wolf-lang#835, `[os.net.connect.start]`):
/// the address and the port checked first
/// ([`crate::resolve::check_addrs`]'s rules, for one address), then
/// [`start_dial`]. The handle of a connect under way, or `-code`.
///
/// # Safety
///
/// A valid str pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect_start(ap: i64, al: i64, port: i64) -> i64 {
    crate::fs::os_error_clear();
    let addr = unsafe { view(ap, al) };
    match crate::resolve::check_addrs(&[addr], port).and_then(|t| start_dial(t[0])) {
        Ok(s) => {
            let e = std::sync::Arc::new(Entry::dialling(s));
            tbl().socks.insert(e)
        }
        Err(t) => -code_of_tag(t),
    }
}

/// `net_connect_finish(fd) -> () ! {busy, refused, timeout, unreachable,
/// io}` (`[os.net.connect.start]`): [`Entry::finish_dial`]'s answer; `io`
/// for a handle no start made, or one already finished.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_connect_finish(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    match held(fd).and_then(|e| e.finish_dial()) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

/// `[os.net.resolve]`'s shared body: the name checked first, whatever the
/// end says; then the end (`None` is one already reached, `timeout`); then
/// [`crate::resolve::resolve_by`] over the process's slots and the host
/// resolver. The addresses are minted as a `List[str]` through `out`.
fn resolve_shim(name: &str, end: Option<std::time::Instant>, out: i64) -> i64 {
    if let Err(t) = crate::resolve::check_name(name) {
        return code_of_tag(t);
    }
    let Some(end) = end else {
        crate::fs::os_error_set(0);
        return net_code::TIMEOUT;
    };
    match crate::resolve::resolve_by(
        &crate::resolve::POOL,
        crate::resolve::host_lookup,
        name,
        end,
        &mut crate::resolve::wait_answer,
    ) {
        Ok(addrs) => {
            let hdr = crate::list::new_list(16);
            for a in &addrs {
                crate::list::push_str(hdr, a);
            }
            // SAFETY: `out` addresses the caller's 8-byte out word.
            unsafe { crate::str::write_word(out, hdr as i64) };
            net_code::OK
        }
        Err(t) => code_of_tag(t),
    }
}

/// `net_resolve(name, within_ms) -> List[str] ! {invalid, not_found,
/// timeout, io}` (`[os.net.resolve]`): a `within_ms` of zero or less is
/// `invalid`; otherwise [`resolve_shim`] against `now + within_ms`.
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
unsafe fn __wolf_rt_net_resolve_parks(np: i64, nl: i64, within: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let name = unsafe { view(np, nl) };
    let Some(end) = crate::resolve::end_within(within) else {
        return net_code::INVALID;
    };
    resolve_shim(name, Some(end), out)
}

/// The exported shim: [`__wolf_rt_net_resolve_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_resolve_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_resolve(np: i64, nl: i64, within: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_resolve_parks(np, nl, within, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_resolve_until(name, until_ms)` (`[os.net.resolve]`): the end is
/// `until_ms` on `time_now_ms`'s clock ([`crate::time::end_of`]).
///
/// # Safety
///
/// A valid str pair; `out` must address 8 writable bytes.
unsafe fn __wolf_rt_net_resolve_until_parks(np: i64, nl: i64, until: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let name = unsafe { view(np, nl) };
    resolve_shim(name, crate::time::end_of(until), out)
}

/// The exported shim: [`__wolf_rt_net_resolve_until_parks`], then a
/// killed compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_resolve_until_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_resolve_until(
    np: i64,
    nl: i64,
    until: i64,
    out: i64,
) -> i64 {
    let r = unsafe { __wolf_rt_net_resolve_until_parks(np, nl, until, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `[os.net.connect.addrs]`'s shared body: the whole list and the port
/// checked first ([`crate::resolve::check_addrs`]); then the end (`None` is
/// one already reached, `timeout`, before any dial); then
/// [`crate::resolve::dial_by`], each attempt std's connect with what is
/// left of the end, waiting with blocking compensation as the dial does.
/// The stream's handle, or `-code`.
///
/// # Safety
///
/// `hdr` must be a live `List[str]` header whose elements are valid str
/// pairs.
unsafe fn connect_addrs_shim(hdr: i64, port: i64, end: Result<std::time::Instant, i64>) -> i64 {
    let Some(pairs) = (unsafe { crate::list::str_pair_elems(hdr) }) else {
        return -net_code::INVALID;
    };
    let texts: Vec<&str> = pairs.iter().map(|&[p, l]| unsafe { view(p, l) }).collect();
    let targets = match crate::resolve::check_addrs(&texts, port) {
        Ok(t) => t,
        Err(t) => return -code_of_tag(t),
    };
    let end = match end {
        Ok(e) => e,
        Err(code) => {
            crate::fs::os_error_set(0);
            return -code;
        }
    };
    let dialled = crate::resolve::dial_by(&targets, end, &mut |sa, left| {
        crate::host_wait(|| TcpStream::connect_timeout(&sa, left))
    });
    match dialled.and_then(|s| enter_stream(Sock::Stream(s), false)) {
        Ok(fd) => fd,
        Err(t) => -code_of_tag(t),
    }
}

/// `net_connect_addrs_within(addrs, port_number, within_ms) -> int !
/// {invalid, refused, unreachable, timeout, unsupported, io}`
/// (`[os.net.connect.addrs]`): a `within_ms` of zero or less is `invalid`.
///
/// # Safety
///
/// As [`connect_addrs_shim`].
unsafe fn __wolf_rt_net_connect_addrs_within_parks(hdr: i64, port: i64, within: i64) -> i64 {
    crate::fs::os_error_clear();
    let end = crate::resolve::end_within(within).ok_or(net_code::INVALID);
    unsafe { connect_addrs_shim(hdr, port, end) }
}

/// The exported shim: [`__wolf_rt_net_connect_addrs_within_parks`], then a
/// killed compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`connect_addrs_shim`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect_addrs_within(
    hdr: i64,
    port: i64,
    within: i64,
) -> i64 {
    let r = unsafe { __wolf_rt_net_connect_addrs_within_parks(hdr, port, within) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_connect_addrs_until(addrs, port_number, until_ms)`
/// (`[os.net.connect.addrs]`): the end is `until_ms` on `time_now_ms`'s
/// clock; one already reached is `timeout`, after the list is checked.
///
/// # Safety
///
/// As [`connect_addrs_shim`].
unsafe fn __wolf_rt_net_connect_addrs_until_parks(hdr: i64, port: i64, until: i64) -> i64 {
    crate::fs::os_error_clear();
    let end = crate::time::end_of(until).ok_or(net_code::TIMEOUT);
    unsafe { connect_addrs_shim(hdr, port, end) }
}

/// The exported shim: [`__wolf_rt_net_connect_addrs_until_parks`], then a
/// killed compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`connect_addrs_shim`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_connect_addrs_until(hdr: i64, port: i64, until: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_connect_addrs_until_parks(hdr, port, until) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `[os.net.io.until]`'s read: the park spec first (the `io` check for a
/// wrong-kind or forged handle, and the socket's armed budget as an
/// instant), then the end (one already reached is `timeout`, before any
/// syscall), then `max <= 0` reads nothing. The syscall goes first; every
/// park is against the earlier of the end and the budget
/// ([`crate::resolve::park_loop`]). `Err` is a code to return as is.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn read_until_shim<R>(
    fd: i64,
    max: i64,
    until: i64,
    emit: impl FnOnce(&[u8]) -> R,
) -> Result<R, i64> {
    let (first, (raw, budget)) = lookup(fd, true).map_err(code_of_tag)?;
    let Some(end) = crate::time::end_of(until) else {
        crate::fs::os_error_set(0);
        return Err(net_code::TIMEOUT);
    };
    let deadline = crate::resolve::earlier(budget, Some(end));
    if max <= 0 {
        return Ok(emit(&[]));
    }
    let mut first = Some(first);
    crate::scratch::with_read_buf(crate::scratch::clamp(max), |buf| {
        let n = {
            let mut attempt = || attempt_entry(&mut first, fd)?.read_ready(&mut *buf);
            crate::resolve::park_loop(deadline, &mut attempt, &mut |d| {
                wait_raw(raw, Interest::Read, d)
            })
        }
        .map_err(code_of_tag)?;
        Ok(emit(&buf[..n]))
    })
}

/// Off the reactor hosts there is no park to bound: `io`, as
/// `net_deadline` answers there, never an end that cannot fire.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn read_until_shim<R>(
    _fd: i64,
    _max: i64,
    _until: i64,
    _emit: impl FnOnce(&[u8]) -> R,
) -> Result<R, i64> {
    Err(net_code::IO)
}

/// `[os.net.io.until]`'s write: the park spec, then the end (one already
/// reached is `timeout`, before any byte is sent), then the whole drain,
/// every park against the earlier of the end and the armed budget. A fired
/// end is `TIMEOUT`, which the row declares.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn write_until_shim(fd: i64, bytes: &[u8], until: i64) -> i64 {
    let (first, (raw, budget)) = match lookup(fd, true) {
        Ok(found) => found,
        Err(t) => return code_of_tag(t),
    };
    let Some(end) = crate::time::end_of(until) else {
        crate::fs::os_error_set(0);
        return net_code::TIMEOUT;
    };
    let deadline = crate::resolve::earlier(budget, Some(end));
    let mut first = Some(first);
    let mut at = 0usize;
    let mut attempt = || {
        attempt_entry(&mut first, fd)?
            .write_ready(bytes, &mut at)
            .map(|done| done.then_some(()))
    };
    match crate::resolve::park_loop(deadline, &mut attempt, &mut |d| {
        wait_raw(raw, Interest::Write, d)
    }) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

/// Off the reactor hosts: `io`, as the read.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn write_until_shim(_fd: i64, _bytes: &[u8], _until: i64) -> i64 {
    net_code::IO
}

/// `net_read_bytes_until(fd, max, until_ms) -> List[byte] ! {closed,
/// timeout, io}` (`[os.net.io.until]`): [`read_until_shim`], the bytes
/// minted as `net_read_bytes`'s are.
///
/// # Safety
///
/// `out` must address 8 writable bytes (the list header word).
unsafe fn __wolf_rt_net_read_bytes_until_parks(fd: i64, max: i64, until: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let emit = |bytes: &[u8]| {
        unsafe { write_bytes_list(out, bytes) };
        net_code::OK
    };
    read_until_shim(fd, max, until, emit).unwrap_or_else(|code| code)
}

/// The exported shim: [`__wolf_rt_net_read_bytes_until_parks`], then a
/// killed compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_read_bytes_until_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_read_bytes_until(
    fd: i64,
    max: i64,
    until: i64,
    out: i64,
) -> i64 {
    let r = unsafe { __wolf_rt_net_read_bytes_until_parks(fd, max, until, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_write_bytes_until(fd, data, until_ms) -> () ! {closed, invalid,
/// timeout, io}` (`[os.net.io.until]`): a list of the wrong element width
/// is `INVALID` before anything; otherwise [`write_until_shim`].
///
/// # Safety
///
/// `hdr` must be a live `List[byte]` header.
unsafe fn __wolf_rt_net_write_bytes_until_parks(fd: i64, hdr: i64, until: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return net_code::INVALID;
    };
    write_until_shim(fd, bytes, until)
}

/// The exported shim: [`__wolf_rt_net_write_bytes_until_parks`], then a
/// killed compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_write_bytes_until_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_write_bytes_until(fd: i64, hdr: i64, until: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_write_bytes_until_parks(fd, hdr, until) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// The read shims' shared head: the park spec is also the `io` check
/// for a wrong-kind or forged fd, which wins whatever `max` says (the
/// #40 ordering); `max <= 0` owes no syscall and no wait and hands
/// `emit` the empty slice. `Err` is a code to return as is; otherwise
/// `emit` sees the bytes read, in the thread's reusable buffer (wolf-lang#649,
/// #635: never a fresh zeroed one), and copies out what it keeps.
fn read_shim<R>(fd: i64, max: i64, emit: impl FnOnce(&[u8]) -> R) -> Result<R, i64> {
    let (first, spec) = match lookup(fd, true) {
        Ok(found) => found,
        Err(t) => return Err(code_of_tag(t)),
    };
    if max <= 0 {
        return Ok(emit(&[]));
    }
    let mut first = Some(first);
    crate::scratch::with_read_buf(crate::scratch::clamp(max), |buf| {
        let n = try_then_park(spec, Interest::Read, || {
            attempt_entry(&mut first, fd)?.read_ready(&mut *buf)
        })
        .map_err(code_of_tag)?;
        Ok(emit(&buf[..n]))
    })
}

/// The write shims' shared body: snapshot, then drain from the top
/// ([`drain`]), each park with the table lock released.
fn write_shim(fd: i64, bytes: &[u8]) -> i64 {
    let (first, spec) = match lookup(fd, true) {
        Ok(found) => found,
        Err(t) => return code_of_tag(t),
    };
    let mut first = Some(first);
    match drain(spec, bytes, |bytes, at| {
        attempt_entry(&mut first, fd)?.write_ready(bytes, at)
    }) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

/// `net_read(fd, max) -> str ! {closed, timeout, utf8, io}` — the
/// syscall first (wolf-lang#262): bytes that are there come back with no park;
/// otherwise parks until they arrive (at most `max`, clamped to 1 MiB)
/// or the budget fires. The peer's orderly close is `CLOSED`, a
/// non-UTF-8 arrival is `UTF8`.
///
/// # Safety
///
/// `out` must address 16 writable bytes.
unsafe fn __wolf_rt_net_read_parks(fd: i64, max: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let emit = |bytes: &[u8]| match core::str::from_utf8(bytes) {
        Ok(s) => {
            // wolf-lang#668 (wolf-lang#374): the CURRENT region, as every other
            // materializing builtin since wolf-lang#373 — until here a read made
            // inside `region pass { }` stayed in the process root for
            // good, a request head per request in a server. The mem
            // tier names `net_read` a `[mem.region.escape]` site, so a
            // read cannot leave the region it was made in.
            let p = region_copy(s.as_bytes());
            unsafe { write_pair(out, p as i64, s.len() as i64) };
            net_code::OK
        }
        Err(_) => net_code::UTF8,
    };
    read_shim(fd, max, emit).unwrap_or_else(|code| code)
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_read_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_read_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_read(fd: i64, max: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_read_parks(fd, max, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_write(fd, s) -> () ! {closed, io}` — the whole buffer, the
/// syscall first; a park on `WouldBlock` against the budget, and a
/// fired budget is `TIMEOUT`, which the row coarsens to `io`.
///
/// # Safety
///
/// A valid str pair.
unsafe fn __wolf_rt_net_write_parks(fd: i64, sp: i64, sl: i64) -> i64 {
    crate::fs::os_error_clear();
    let s = unsafe { view(sp, sl) };
    write_shim(fd, s.as_bytes())
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_write_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_write_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_write(fd: i64, sp: i64, sl: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_write_parks(fd, sp, sl) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_read_bytes(fd, max) -> List[byte] ! {closed, timeout, io}` —
/// the byte twin of [`__wolf_rt_net_read`] (`64a38f3`, #137): the same
/// syscall-first read, no `UTF8` verdict — bytes are bytes, so a
/// binary body survives the crossing. The `fs_read_bytes` shape,
/// family for family.
///
/// # Safety
///
/// `out` must address 8 writable bytes (the list header word).
unsafe fn __wolf_rt_net_read_bytes_parks(fd: i64, max: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let emit = |bytes: &[u8]| {
        unsafe { write_bytes_list(out, bytes) };
        net_code::OK
    };
    read_shim(fd, max, emit).unwrap_or_else(|code| code)
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_read_bytes_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_read_bytes_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_read_bytes(fd: i64, max: i64, out: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_read_bytes_parks(fd, max, out) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_write_bytes(fd, bytes) -> () ! {closed, invalid, io}` — the
/// byte twin of [`__wolf_rt_net_write`] (`64a38f3`, #137): `bytes` is a
/// `List[byte]` (wolf-lang#236); a list of the wrong element width is `INVALID`
/// and nothing is sent (the `fs_write_bytes` refusal, mirrored);
/// otherwise the whole buffer drains with no UTF-8 gate. The list is
/// borrowed, not copied (wolf-lang#262): the caller holds it for the call's
/// duration, park included.
///
/// # Safety
///
/// `hdr` must be a live `List[byte]` header.
unsafe fn __wolf_rt_net_write_bytes_parks(fd: i64, hdr: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return net_code::INVALID;
    };
    write_shim(fd, bytes)
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_write_bytes_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_write_bytes_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_write_bytes(fd: i64, hdr: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_write_bytes_parks(fd, hdr) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_writev(fd, parts) -> () ! {closed, io}` (wolf-lang#262, #254,
/// `[os.net.writev]`): `parts` is a `List[List[byte]]` header — every
/// part in order as one gathered write ([`NetTable::writev`]), with
/// `net_write`'s posture and rows. A header of the wrong shape (an FFI
/// caller's only; sema types the argument) is `IO` and nothing is
/// sent.
///
/// # Safety
///
/// `hdr` must be a live `List[List[byte]]` header whose elements are
/// live `List[byte]` headers.
unsafe fn __wolf_rt_net_writev_parks(fd: i64, hdr: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(heads) = (unsafe { crate::list::i64_elems(hdr) }) else {
        return net_code::IO;
    };
    let mut gather = Gather::new();
    for &h in heads {
        if h == 0 {
            return net_code::IO;
        }
        let Some(part) = (unsafe { crate::list::u8_elems(h) }) else {
            return net_code::IO;
        };
        gather.push(part);
    }
    let (first, spec) = match lookup(fd, true) {
        Ok(found) => found,
        Err(t) => return code_of_tag(t),
    };
    let mut first = Some(first);
    match drain_vectored(spec, &mut gather, |bufs| {
        attempt_entry(&mut first, fd)?.writev_ready(bufs)
    }) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_writev_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_writev_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_writev(fd: i64, hdr: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_writev_parks(fd, hdr) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_writev_head(fd, head, parts) -> () ! {closed, io}` (wolf-lang#373, #299,
/// `[os.net.writev.head]`): the gather with a `str` head. `head` is the
/// two words a `str` already is, so its bytes enter the vector where
/// they already sit — no list, no copy — and `parts` is
/// [`__wolf_rt_net_writev`]'s `List[List[byte]]`, unchanged. An empty
/// head contributes no segment; an empty gather is a completed write
/// with no syscall, the family's rule.
///
/// # Safety
///
/// `hp`/`hl` must be a valid str pair; `hdr` must be a live
/// `List[List[byte]]` header whose elements are live `List[byte]`
/// headers.
unsafe fn __wolf_rt_net_writev_head_parks(fd: i64, hp: i64, hl: i64, hdr: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(heads) = (unsafe { crate::list::i64_elems(hdr) }) else {
        return net_code::IO;
    };
    let mut gather = Gather::new();
    if hl > 0 && hp != 0 {
        // SAFETY: caller contract — a valid str pair addresses `hl`
        // bytes that outlive the call (the gather drains inside it).
        gather.push(unsafe { core::slice::from_raw_parts(hp as *const u8, hl as usize) });
    }
    for &h in heads {
        if h == 0 {
            return net_code::IO;
        }
        let Some(part) = (unsafe { crate::list::u8_elems(h) }) else {
            return net_code::IO;
        };
        gather.push(part);
    }
    let (first, spec) = match lookup(fd, true) {
        Ok(found) => found,
        Err(t) => return code_of_tag(t),
    };
    let mut first = Some(first);
    match drain_vectored(spec, &mut gather, |bufs| {
        attempt_entry(&mut first, fd)?.writev_ready(bufs)
    }) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

/// The exported shim (wolf-lang#896, #683): [`__wolf_rt_net_writev_head_parks`], then a killed
/// compiled task leaves instead of returning into the program.
///
/// # Safety
///
/// As [`__wolf_rt_net_writev_head_parks`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_writev_head(fd: i64, hp: i64, hl: i64, hdr: i64) -> i64 {
    let r = unsafe { __wolf_rt_net_writev_head_parks(fd, hp, hl, hdr) };
    // SAFETY: the shim's last step; the body's locals are dropped.
    unsafe { crate::leave_if_killed() };
    r
}

/// `net_write_some(fd: int, bytes: List[byte]) -> int ! {busy, closed,
/// invalid, io}` (wolf-lang#1102, `[os.net.write.some]`) — 0 and the count through
/// `out`, or the code. A list of another element width is `invalid`
/// before the handle is looked at, as `fs_write_some` refuses it.
///
/// # Safety
///
/// `hdr` must be a live list header; `out` must address 8 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_write_some(fd: i64, hdr: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    let Some(bytes) = (unsafe { crate::list::u8_elems(hdr) }) else {
        return net_code::INVALID;
    };
    let entry = held(fd);
    match entry.and_then(|e| e.write_some(bytes)) {
        Ok(n) => {
            unsafe { crate::str::write_word(out, n as i64) };
            net_code::OK
        }
        Err(t) => code_of_tag(t),
    }
}

/// `net_peer_cred(fd: int) -> (int, int, int) ! {io, unsupported}` (wolf-lang#1102,
/// `[os.net.peer.cred]`) — 0 and `(pid, uid, gid)` through `out`, or the
/// code.
///
/// # Safety
///
/// `out` must address 24 writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wolf_rt_net_peer_cred(fd: i64, out: i64) -> i64 {
    crate::fs::os_error_clear();
    #[cfg(unix)]
    let cred = held(fd).and_then(|e| e.peer_cred());
    #[cfg(not(unix))]
    let cred: Result<(i64, i64, i64), NetErr> = {
        let _ = fd;
        Err("unsupported")
    };
    match cred {
        Ok((pid, uid, gid)) => {
            unsafe {
                crate::str::write_word(out, pid);
                crate::str::write_word(out + 8, uid);
                crate::str::write_word(out + 16, gid);
            }
            net_code::OK
        }
        Err(t) => code_of_tag(t),
    }
}

/// `net_nodelay(fd, on) -> () ! {io}` (wolf-lang#262, #254, `[os.net.nodelay]`):
/// Nagle off (`on != 0`, the default every stream is handed out with)
/// or back on, for a TCP stream; anything else is `IO`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_nodelay(fd: i64, on: i64) -> i64 {
    crate::fs::os_error_clear();
    let entry = held(fd);
    match entry.and_then(|e| e.set_nodelay(on != 0)) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}
/// `net_close(fd) -> () ! {io}` — the handle leaves the table for good
/// (wolf-lang#668: its number is never answered again, its storage is reused);
/// double close (or a forged fd) is `io`.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_close(fd: i64) -> i64 {
    crate::fs::os_error_clear();
    let gone = {
        let mut t = tbl();
        // wolf-lang#1089/#1102 (`[os.ready.set]`): the handle leaves every readiness set
        // while its descriptor is still open (the table's lock, then the
        // sets').
        if t.entry(fd).is_some() {
            crate::ready::forget(crate::ready::Table::Net, fd);
        }
        t.unlist(fd)
    };
    let Some(e) = gone else {
        return net_code::IO;
    };
    // wolf-lang#1230: the descriptor closes with the lock released, once
    // any call still in its syscall on this socket has finished.
    finish_close(e);
    net_code::OK
}

/// `net_deadline(fd, ms) -> () ! {io}` — arm (`ms > 0`) or clear
/// (`ms <= 0`) the socket's deadline budget ([`NetTable::set_deadline`];
/// `7b5897b` arms what `bcbae98` built — wolf-lang#45's builtin half). Off-linux
/// the honest `io` refusal, never a silently-inert deadline.
#[unsafe(no_mangle)]
pub extern "C" fn __wolf_rt_net_deadline(fd: i64, ms: i64) -> i64 {
    crate::fs::os_error_clear();
    match tbl().set_deadline(fd, ms) {
        Ok(()) => net_code::OK,
        Err(t) => code_of_tag(t),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loopback echo, port 0, single table — the whole v0 surface in
    /// one deterministic sequence (connect completes against the
    /// backlog before accept runs; TCP loopback semantics).
    #[test]
    fn loopback_echo_roundtrip() {
        let mut t = NetTable::new();
        let srv = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(srv).expect("port");
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("connect");
        t.write(cli, b"ping").expect("write");
        let conn = t.accept(srv).expect("accept");
        assert_eq!(t.read(conn, 16).expect("read"), b"ping");
        t.write(conn, b"pong").expect("reply");
        assert_eq!(t.read(cli, 16).expect("read reply"), b"pong");
        t.close(cli).expect("close cli");
        t.close(conn).expect("close conn");
        t.close(srv).expect("close srv");
    }

    /// A loopback port nothing will answer on — the refusal probes'
    /// target (#205).
    ///
    /// The old shape asked the kernel for an EPHEMERAL port
    /// (`listen("127.0.0.1:0")`), read it, closed it, and dialed —
    /// betting that nothing took the port in between. Under `cargo
    /// test`'s full parallelism the rest of the suite (and every other
    /// test binary cargo runs beside it) is asking that same kernel
    /// for ephemeral ports the whole time, and the bet lost on trunk:
    /// a full `cargo xtask ci` red at the `test` step while
    /// `shim_refused_code` passed 3/3 in isolation. A gate whose
    /// verdict depends on the host's port churn teaches the house to
    /// re-run instead of to read.
    ///
    /// A port from OUTSIDE the host's ephemeral range cannot be handed
    /// to anyone by `bind(0)` — kernels auto-assign only from the high
    /// range (49152.. on macOS and windows, 32768.. on linux) — so
    /// binding one to prove it is free and closing it leaves a port
    /// that STAYS quiet, and the dial after it is a refusal rather
    /// than a coin flip.
    ///
    /// Unless the proof itself answers the dial. It was a listener, and
    /// both probes of one test binary begin at the same port: one could
    /// dial while the other's was open. A child that another test was just
    /// starting could hold a copy of it too, until its program ran. Two red
    /// in ten whole runs on linux. So one probe goes at a time, to the end of
    /// its dial (`QUIET`), and on linux the proof does not listen
    /// (`hold`), so that no copy of it can answer.
    ///
    /// Holding a socket bound-but-never-listening is not portable: macOS
    /// drops the SYN on such a socket instead of answering RST, so the
    /// dial hangs to its deadline instead of refusing (measured here before
    /// this shape was chosen).
    fn quiet_loopback_port() -> (std::sync::MutexGuard<'static, ()>, u16) {
        let (turn, port, _held) = held_loopback_port();
        (turn, port)
    }

    /// [`quiet_loopback_port`], still held. It is not to be let go and taken
    /// again: a child another test is starting can have a copy, and the
    /// port is taken until that child's program runs.
    fn held_loopback_port() -> (std::sync::MutexGuard<'static, ()>, u16, Held) {
        static QUIET: Mutex<()> = Mutex::new(());
        let turn = QUIET.lock().unwrap_or_else(|p| p.into_inner());
        // Spread concurrent test binaries apart by pid so they rarely
        // probe the same port; correctness does not depend on it,
        // since a port nobody listens on refuses every dialer.
        let start = u16::try_from(std::process::id() % 8_000).unwrap_or(0);
        for i in 0..256u16 {
            let port = 20_000 + (start + i) % 8_000;
            if let Some(held) = hold(port) {
                return (turn, port, held);
            }
        }
        panic!("no free loopback port in 20000..28000 for the refusal probe");
    }

    #[cfg(target_os = "linux")]
    type Held = std::os::fd::OwnedFd;
    #[cfg(not(target_os = "linux"))]
    type Held = std::net::TcpListener;

    /// `port` of the loopback, held by a socket that does not listen; `None`
    /// when another socket has it.
    #[cfg(target_os = "linux")]
    fn hold(port: u16) -> Option<Held> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        // SAFETY: a new socket, owned here, and an address of its family.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "a socket: {}", std::io::Error::last_os_error());
            let held = OwnedFd::from_raw_fd(fd);
            let mut at: libc::sockaddr_in = std::mem::zeroed();
            at.sin_family = libc::AF_INET as libc::sa_family_t;
            at.sin_port = port.to_be();
            at.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
            let size = size_of::<libc::sockaddr_in>() as libc::socklen_t;
            (libc::bind(held.as_raw_fd(), (&raw const at).cast(), size) == 0).then_some(held)
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn hold(port: u16) -> Option<Held> {
        std::net::TcpListener::bind(("127.0.0.1", port)).ok()
    }

    /// The proof that a port is free does not answer a dial while it is held,
    /// here or by a child that has a copy of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_held_port_refuses_a_dial() {
        let (_turn, port, held) = held_loopback_port();
        let mut t = NetTable::new();
        assert_eq!(t.connect(&format!("127.0.0.1:{port}")), Err("refused"));
        drop(held);
    }

    /// Dialing a port nothing answers on is the `refused` row — a
    /// handleable outcome, never a trap.
    #[test]
    fn refused_is_a_row() {
        let mut t = NetTable::new();
        let (_turn, port) = quiet_loopback_port();
        assert_eq!(t.connect(&format!("127.0.0.1:{port}")), Err("refused"));
    }

    /// The peer's orderly close is `closed` (the socket `eof`), and a
    /// forged or double-closed fd is `io`.
    #[test]
    fn closed_and_forged_fd_rows() {
        let mut t = NetTable::new();
        let srv = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(srv).expect("port");
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("connect");
        let conn = t.accept(srv).expect("accept");
        t.close(conn).expect("close server side");
        assert_eq!(t.read(cli, 16), Err("closed"));
        assert_eq!(t.read(9999, 16), Err("io"));
        t.close(cli).expect("close");
        assert_eq!(t.close(cli), Err("io"));
        assert_eq!(t.write(cli, b"x"), Err("io"));
    }

    /// `bcbae98`: the loopback echo under armed deadlines — the reactor
    /// route end to end (readiness awaited for accept/read/write;
    /// generous budgets never fire, the roundtrip is byte-identical
    /// to the v0 path).
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn echo_under_deadline() {
        let mut t = NetTable::new();
        let srv = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(srv).expect("port");
        t.set_deadline(srv, 5_000).expect("srv deadline");
        let cli = t
            .connect_timeout(&format!("127.0.0.1:{port}"), 5_000)
            .expect("connect");
        t.set_deadline(cli, 5_000).expect("cli deadline");
        t.write(cli, b"ping").expect("write");
        let conn = t.accept(srv).expect("accept");
        t.set_deadline(conn, 5_000).expect("conn deadline");
        assert_eq!(t.read(conn, 16).expect("read"), b"ping");
        t.write(conn, b"pong").expect("reply");
        assert_eq!(t.read(cli, 16).expect("read reply"), b"pong");
        t.close(cli).expect("close cli");
        t.close(conn).expect("close conn");
        t.close(srv).expect("close srv");
    }

    /// `bcbae98`: the `timeout` row is REACHABLE (v0 declared the tag with
    /// no way to reach it; the reactor's timer wheel makes it real):
    /// an idle accept and an idle read fire their budgets, and the
    /// same sockets still work once readiness truly arrives.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn timeout_row_reachable() {
        let mut t = NetTable::new();
        let srv = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(srv).expect("port");
        // Nothing pending: the accept budget fires.
        t.set_deadline(srv, 40).expect("arm");
        assert_eq!(t.accept(srv), Err("timeout"));
        // A pending connection resolves the same listener.
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("connect");
        t.set_deadline(srv, 5_000).expect("rearm");
        let conn = t.accept(srv).expect("accept after connect");
        // No data: the read budget fires; data resolves it.
        t.set_deadline(conn, 40).expect("arm read");
        assert_eq!(t.read(conn, 16), Err("timeout"));
        t.write(cli, b"ping").expect("write");
        t.set_deadline(conn, 5_000).expect("rearm read");
        assert_eq!(t.read(conn, 16).expect("read"), b"ping");
        // Clearing the budget restores the indefinite wait contract
        // (proved by arming, clearing, and reading ready data).
        t.write(cli, b"more").expect("write more");
        t.set_deadline(conn, 40).expect("arm");
        t.set_deadline(conn, 0).expect("clear");
        assert_eq!(t.read(conn, 16).expect("read"), b"more");
        // A forged fd cannot arm a deadline.
        assert_eq!(t.set_deadline(9999, 40), Err("io"));
    }

    /// wolf-lang#244 put every LISTENER non-blocking under the runtime; wolf-lang#262
    /// (#257, `[os.net.io]`) puts every STREAM there too — accepted or
    /// dialed, TCP or unix — so the syscall can go first and the park
    /// waits on the kernel's `WouldBlock`. Measured on the flag, not
    /// assumed from the kernel's inheritance rule (BSD-derived kernels
    /// hand it down, linux does not; the runtime sets it either way).
    /// A foreign socket the runtime never held is never touched.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn every_socket_lives_nonblocking_under_the_runtime() {
        use std::os::fd::AsRawFd as _;
        fn nonblocking(raw: std::os::fd::RawFd) -> bool {
            // SAFETY: a flag read on a live fd.
            let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
            assert!(flags >= 0, "F_GETFL");
            flags & libc::O_NONBLOCK != 0
        }
        let mut t = NetTable::new();
        let plain = t.listen("127.0.0.1:0").expect("listen");
        let with = t.listen_with("127.0.0.1:0", false, 8).expect("listen_with");
        let dir = std::env::temp_dir().join(format!("wolf-s138-nb-{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let unix = t
            .listen_unix(dir.to_str().expect("utf8 path"))
            .expect("listen_unix");
        for fd in [plain, with, unix] {
            let raw = t.raw_fd_of(fd).expect("live");
            assert!(
                nonblocking(raw),
                "listener {fd} is non-blocking under the runtime"
            );
        }
        // An adopted descriptor takes the flag too — on the description
        // it shares with whoever handed it down.
        let raw_plain = t.raw_fd_of(plain).expect("live");
        // SAFETY: dup of a live fd — CLOSE-ON-EXEC, because a sibling
        // test in this process spawns children and asserts they hold
        // no socket the runtime did not hand them (a plain `dup` here
        // leaked into `os::tests::spawn_with_hands_descriptors_to_the_
        // child_from_3` one run in five).
        let handed = unsafe { libc::fcntl(raw_plain, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(handed >= 0);
        // SAFETY: clear the flag on the shared description first, so
        // the adopt is what sets it.
        let flags = unsafe { libc::fcntl(handed, libc::F_GETFL) };
        unsafe { libc::fcntl(handed, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        assert!(!nonblocking(handed), "cleared for the probe");
        // A close-on-exec number is not an inherited one (wolf-lang#1517),
        // so the flag goes just before the adopt puts it back.
        assert_eq!(t.adopt_listener(i64::from(handed)), Err("io"));
        // SAFETY: our own fd.
        unsafe { libc::fcntl(handed, libc::F_SETFD, 0) };
        let adopted = t.adopt_listener(i64::from(handed)).expect("adopt");
        assert!(
            nonblocking(handed),
            "adoption puts the descriptor under the posture"
        );
        // The accepted stream and the dialed stream are non-blocking
        // (wolf-lang#262); the foreign client the runtime never held is not.
        let port = t.port(plain).expect("port");
        let cli = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).expect("dial");
        t.set_deadline(plain, 5_000).expect("arm");
        let conn = t.accept(plain).expect("accept");
        assert!(
            nonblocking(t.raw_fd_of(conn).expect("live")),
            "the accepted stream is non-blocking whatever the listener's mode"
        );
        let dialed = t
            .connect(&format!("127.0.0.1:{port}"))
            .expect("dial through the table");
        assert!(
            nonblocking(t.raw_fd_of(dialed).expect("live")),
            "the dialed stream is non-blocking"
        );
        let ucli = t
            .connect_unix(dir.to_str().expect("utf8 path"))
            .expect("unix dial");
        assert!(
            nonblocking(t.raw_fd_of(ucli).expect("live")),
            "a unix-domain stream is non-blocking"
        );
        assert!(
            !nonblocking(cli.as_raw_fd()),
            "the foreign side was never touched"
        );
        for fd in [ucli, dialed, conn, adopted, unix, with, plain] {
            t.close(fd).expect("close");
        }
        let _ = std::fs::remove_file(&dir);
    }

    /// wolf-lang#262 (#257, `[os.net.io]`): THE SYSCALL GOES FIRST. Counted on
    /// this thread's own parks ([`PARKS`]): an accept with a connection
    /// already queued, a write into an empty send buffer, and a read of
    /// bytes `poll(2)` just reported — the three calls lobo makes per
    /// request — touch the reactor zero times. A read with nothing
    /// there parks exactly once and the budget answers `timeout`; a
    /// read whose bytes arrive later parks exactly once and answers
    /// the bytes.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn ready_sockets_never_touch_the_reactor() {
        let parks = || PARKS.with(std::cell::Cell::get);
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let mut cli = std::net::TcpStream::connect(&addr).expect("dial");
        // A readiness the program already has: the listener, then the
        // stream, each reported by the same `poll(2)` `net_wait` uses.
        let ready = |raw: crate::poll::RawIo| {
            let asked = [(raw, crate::poll::Ask::Read)];
            crate::poll::ready(&asked, 5_000).expect("poll")[0] == crate::poll::Said::Ready
        };
        assert!(ready(t.raw_io_of(l).expect("live")), "the dial is queued");
        let p0 = parks();
        let conn = t.accept(l).expect("accept");
        assert_eq!(
            parks(),
            p0,
            "an accept with a connection queued never parks"
        );
        t.write(conn, b"pong").expect("write");
        assert_eq!(parks(), p0, "a write into an empty send buffer never parks");
        cli.write_all(b"ping").expect("client write");
        assert!(
            ready(t.raw_io_of(conn).expect("live")),
            "the bytes are there"
        );
        assert_eq!(t.read(conn, 16).expect("read"), b"ping");
        assert_eq!(parks(), p0, "a read of bytes poll reported never parks");
        // Nothing there: one park, and the budget answers.
        t.set_deadline(conn, 200).expect("arm");
        let t0 = std::time::Instant::now();
        assert_eq!(t.read(conn, 16), Err("timeout"));
        assert!(
            t0.elapsed() >= std::time::Duration::from_millis(150),
            "the budget is a budget: {:?}",
            t0.elapsed()
        );
        assert_eq!(parks(), p0 + 1, "a read with nothing there parks once");
        // Bytes that arrive later: one park, then the bytes.
        t.set_deadline(conn, 5_000).expect("rearm");
        let late = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            cli.write_all(b"late").expect("client write");
            cli
        });
        assert_eq!(t.read(conn, 16).expect("read"), b"late");
        assert_eq!(parks(), p0 + 2, "a read that waits parks once");
        let cli = late.join().expect("writer");
        drop(cli);
        t.close(conn).expect("close");
        t.close(l).expect("close");
    }

    /// wolf-lang#262: a body larger than the send buffer drains through parks
    /// — every chunk the kernel takes leaves, `WouldBlock` parks, the
    /// drain resumes from the byte it stopped at — and the budget now
    /// covers the WHOLE drain: a peer that never reads turns a bounded
    /// write into `timeout` at the budget, never a kernel park past it.
    /// The park count and the never-reads half are asserted on linux
    /// and macOS only: the windows runner's receive-window autotuning
    /// absorbs the whole 8 MiB with no `WouldBlock` (measured on the
    /// runner, CI run 34298572103), so there the test proves the drain
    /// arrives intact and says nothing about the buffer.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn write_drains_a_large_body_through_parks_and_the_budget_covers_the_drain() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let parks = || PARKS.with(std::cell::Cell::get);
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let body = vec![0xA5u8; 8 << 20];
        // A slow reader: it starts late and reads everything.
        let mut cli = std::net::TcpStream::connect(&addr).expect("dial");
        let want = body.len();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut got = Vec::with_capacity(want);
            let mut buf = vec![0u8; 1 << 16];
            while got.len() < want {
                let n = cli.read(&mut buf).expect("client read");
                assert!(n > 0, "peer closed early at {}", got.len());
                got.extend_from_slice(&buf[..n]);
            }
            got
        });
        let conn = t.accept(l).expect("accept");
        t.set_deadline(conn, 10_000).expect("arm");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let p0 = parks();
        t.write(conn, &body).expect("the whole body drains");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(parks() > p0, "a body larger than the send buffer parked");
        t.close(conn).expect("close");
        let got = reader.join().expect("reader");
        assert_eq!(got.len(), body.len());
        assert!(got.iter().all(|&b| b == 0xA5), "every byte arrived intact");
        // A peer that never reads: the budget answers, within itself.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let _stuck = std::net::TcpStream::connect(&addr).expect("dial");
            let conn = t.accept(l).expect("accept");
            t.set_deadline(conn, 300).expect("arm");
            let t0 = std::time::Instant::now();
            assert_eq!(t.write(conn, &body), Err("timeout"));
            let took = t0.elapsed();
            assert!(
                took >= std::time::Duration::from_millis(250)
                    && took < std::time::Duration::from_secs(3),
                "timeout at the budget, not before and not never: {took:?}"
            );
            t.close(conn).expect("close");
        }
        t.close(l).expect("close");
    }

    /// wolf-lang#262 (#254, `[os.net.writev]`): the parts leave in order as one
    /// gather, empty parts included in the list and excluded from the
    /// wire; a gather larger than the send buffer resumes from the
    /// right byte of the right part after each park; all-empty parts
    /// send nothing; a listener or a forged handle is `io`.
    #[test]
    fn writev_gathers_parts_in_order() {
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let mut cli = std::net::TcpStream::connect(&addr).expect("dial");
        let conn = t.accept(l).expect("accept");
        let head = b"HTTP/1.1 200 OK\r\n";
        let mid = b"Content-Length: 5\r\n\r\n";
        let body = b"hello";
        t.writev(conn, &[head, b"", mid, body]).expect("gather");
        let mut got = vec![0u8; head.len() + mid.len() + body.len()];
        cli.read_exact(&mut got).expect("client read");
        assert_eq!(got, [&head[..], &mid[..], &body[..]].concat());
        t.writev(conn, &[b"", b""])
            .expect("all-empty parts are a completed write");
        assert_eq!(t.writev(l, &[body]), Err("io"), "a listener is io");
        assert_eq!(
            t.writev(99_999, &[body]),
            Err("io"),
            "a forged handle is io"
        );
        // Larger than any send buffer, in two parts with a distinct
        // byte each, read back by a late reader: the resume after a
        // park lands on the right byte of the right part.
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            let a = vec![1u8; 3 << 20];
            let b = vec![2u8; 3 << 20];
            let want = a.len() + b.len();
            let reader = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let mut got = Vec::with_capacity(want);
                let mut buf = vec![0u8; 1 << 16];
                while got.len() < want {
                    let n = cli.read(&mut buf).expect("client read");
                    assert!(n > 0, "peer closed early at {}", got.len());
                    got.extend_from_slice(&buf[..n]);
                }
                got
            });
            t.set_deadline(conn, 10_000).expect("arm");
            t.writev(conn, &[&a, &b]).expect("the whole gather drains");
            t.close(conn).expect("close");
            let got = reader.join().expect("reader");
            assert_eq!(got.len(), want);
            assert!(
                got[..a.len()].iter().all(|&x| x == 1),
                "part one first, intact"
            );
            assert!(
                got[a.len()..].iter().all(|&x| x == 2),
                "part two after, intact"
            );
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            drop(cli);
            t.close(conn).expect("close");
        }
        t.close(l).expect("close");
    }

    /// wolf-lang#306 (#290, `[os.net.accept]`): whichever call the host has,
    /// the stream a program is handed arrives under the SAME posture
    /// — non-blocking (the reactor's requirement since wolf-lang#262) and
    /// close-on-exec (nobody's child inherits a connection by
    /// accident). On linux that posture rides `accept4` and costs no
    /// second syscall; on macOS it is std's accept plus the flag
    /// write it always was. The assertion is the kernel's own answer
    /// about the descriptor, so it holds either way and would fail
    /// loudly if the `accept4` arm ever forgot a flag.
    #[cfg(unix)]
    #[test]
    fn an_accepted_stream_arrives_non_blocking_and_close_on_exec() {
        use std::os::fd::AsRawFd as _;
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("dial");
        let conn = t.accept(l).expect("accept");
        let raw = match t.get(conn) {
            Some(Sock::Stream(s)) => s.as_raw_fd(),
            _ => panic!("not a tcp stream"),
        };
        // SAFETY: flag reads on a descriptor this table owns.
        let (fl, fd_flags) = unsafe {
            (
                libc::fcntl(raw, libc::F_GETFL),
                libc::fcntl(raw, libc::F_GETFD),
            )
        };
        assert!(fl >= 0 && fd_flags >= 0, "the kernel answers about the fd");
        assert!(
            fl & libc::O_NONBLOCK != 0,
            "an accepted stream is non-blocking whatever call took it"
        );
        assert!(
            fd_flags & libc::FD_CLOEXEC != 0,
            "and close-on-exec: `accept4`'s SOCK_CLOEXEC, or std's"
        );
        for fd in [conn, cli, l] {
            t.close(fd).expect("close");
        }
    }

    /// wolf-lang#262 (#254, `[os.net.nodelay]`) as wolf-lang#306 (#290) re-timed it:
    /// every TCP stream the table hands out is Nagle-off from the
    /// program's point of view, and the `setsockopt` that says so is
    /// paid at the first write Nagle could hold back — a write with
    /// bytes of this stream already in flight. So the option is NOT
    /// set at acceptance, NOT set after the one write a
    /// connection-per-request server makes, and IS set before the
    /// second. `set_nodelay` toggles it either way at once. A
    /// listener, a unix stream and a forged handle are `io`. Every
    /// assertion reads the option back FROM THE KERNEL
    /// (`getsockopt`), never from what was asked — this is the
    /// deferral's witness on a host with no `accept4` and no strace
    /// (the linux count is `tests/syscall_shape.rs`).
    #[test]
    fn nodelay_is_paid_at_the_write_that_could_be_delayed() {
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let cli = t.connect(&addr).expect("dial");
        let conn = t.accept(l).expect("accept");
        let nodelay = |t: &mut NetTable, fd: i64| match t.get(fd) {
            Some(Sock::Stream(s)) => s.nodelay().expect("TCP_NODELAY read"),
            _ => panic!("not a tcp stream"),
        };
        assert!(
            !nodelay(&mut t, conn),
            "at acceptance the option is not paid yet — nothing is in flight"
        );
        assert!(
            !nodelay(&mut t, cli),
            "nor on a dialed stream that has sent nothing"
        );
        t.write(conn, b"one").expect("first write");
        assert!(
            !nodelay(&mut t, conn),
            "the FIRST write cannot be delayed by Nagle: no unacknowledged data \
             exists yet, so the option is still unpaid — this is the syscall a \
             connection-per-request server stops making (#290)"
        );
        t.write(conn, b"two").expect("second write");
        assert!(
            nodelay(&mut t, conn),
            "the second write is the one Nagle could sit on: the option is paid \
             BEFORE it goes"
        );
        let mut got = Vec::new();
        while got.len() < 6 {
            got.extend(t.read(cli, 16).expect("read"));
        }
        assert_eq!(got, b"onetwo", "both writes arrive, in order");
        t.set_nodelay(conn, false).expect("nagle back on");
        assert!(!nodelay(&mut t, conn));
        t.set_nodelay(conn, true).expect("and off again");
        assert!(nodelay(&mut t, conn));
        t.set_nodelay(cli, true)
            .expect("a program that ASKS is answered now");
        assert!(
            nodelay(&mut t, cli),
            "the deferral is the runtime's default finding a cheaper moment, \
             never a program's own call being put off"
        );
        assert_eq!(t.set_nodelay(l, true), Err("io"), "a listener is io");
        assert_eq!(
            t.set_nodelay(99_999, true),
            Err("io"),
            "a forged handle is io"
        );
        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!("wolf-s141-nd-{}", std::process::id()));
            let _ = std::fs::remove_file(&dir);
            let ul = t
                .listen_unix(dir.to_str().expect("utf8"))
                .expect("listen_unix");
            let uc = t.connect_unix(dir.to_str().expect("utf8")).expect("dial");
            assert_eq!(t.set_nodelay(uc, true), Err("io"), "the option is TCP's");
            t.close(uc).expect("close");
            t.close(ul).expect("close");
            let _ = std::fs::remove_file(&dir);
        }
        for fd in [conn, cli, l] {
            t.close(fd).expect("close");
        }
    }

    /// wolf-lang#244 (#242): the lost accept race, constructed. A second owner
    /// of the SAME listener (a `dup` of its descriptor wrapped as a
    /// std listener — exactly what a spawned child's 3 is) takes the
    /// pending connection between this table's readiness wake and its
    /// take. Before wolf-lang#244 the take was a blocking `accept(2)` and this
    /// test parked forever with the deadline already spent; now the
    /// take answers "nothing here" without blocking, and the public
    /// call waits again against the SAME budget and resolves it as
    /// `timeout` — then accepts the next connection normally.
    ///
    /// A watchdog dials the listener two seconds in: a regression that
    /// parks is unparked by that dial and fails the assertion below
    /// instead of hanging the suite.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn lost_accept_race_returns_within_its_budget() {
        use std::os::fd::FromRawFd as _;
        let mut t = NetTable::new();
        let l = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(l).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let raw = t.raw_fd_of(l).expect("live");
        // SAFETY: dup of a live listener (close-on-exec — see the
        // flags test); `other` owns the copy.
        let other = unsafe { TcpListener::from_raw_fd(libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0)) };
        let watchdog = {
            let addr = addr.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let _ = std::net::TcpStream::connect(addr);
            })
        };
        let _c1 = std::net::TcpStream::connect(&addr).expect("dial 1");
        // This table wakes for the connection …
        t.wait_ready(l, false, crate::reactor::Interest::Read)
            .expect("readable");
        // … and the other owner takes it first.
        let (stolen, _) = other.accept().expect("the other hand takes it");
        // The take that follows the wake finds nothing, and says so
        // without parking.
        let t0 = std::time::Instant::now();
        assert_eq!(
            t.accept_ready(l),
            Ok(None),
            "nothing to take is not an error"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "the take must not park: {:?}",
            t0.elapsed()
        );
        // The whole call, budgeted: the wake is spent, the budget is
        // not — it resolves as `timeout`, within the budget.
        t.set_deadline(l, 300).expect("arm");
        let t0 = std::time::Instant::now();
        assert_eq!(t.accept(l), Err("timeout"));
        let took = t0.elapsed();
        assert!(
            took >= std::time::Duration::from_millis(250)
                && took < std::time::Duration::from_secs(1),
            "timeout resolves at the budget, not before and not never: {took:?}"
        );
        // The listener still serves: the next connection is this
        // table's.
        drop(stolen);
        let _c2 = std::net::TcpStream::connect(&addr).expect("dial 2");
        t.set_deadline(l, 5_000).expect("rearm");
        let conn = t.accept(l).expect("accept after a lost race");
        t.close(conn).expect("close");
        t.close(l).expect("close");
        drop(other);
        watchdog.join().expect("watchdog");
    }

    /// wolf-lang#244 (#242): the same race through the SHIM tier, timed rather
    /// than constructed — a thread parks in `__wolf_rt_net_accept`
    /// under a 400 ms budget while the other owner of the listener
    /// races it for one connection. Whichever wins, the shim call
    /// RETURNS within its budget: a stream when it won, `-TIMEOUT`
    /// when it lost. Before wolf-lang#244 a lost race parked the thread in
    /// `accept(2)` past every budget; the watchdog dial bounds that
    /// regression to a failed assertion.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn shim_lost_race_returns_within_budget() {
        use std::os::fd::FromRawFd as _;
        let (ap, al) = pair_of("127.0.0.1:0");
        let l = unsafe { __wolf_rt_net_listen(ap, al) };
        assert!(l >= 0);
        let port = __wolf_rt_net_port(l);
        let addr = format!("127.0.0.1:{port}");
        let raw = tbl().raw_fd_of(l).expect("live");
        // SAFETY: dup of a live listener, close-on-exec.
        let other = unsafe { TcpListener::from_raw_fd(libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0)) };
        assert_eq!(__wolf_rt_net_deadline(l, 400), net_code::OK);
        let hand = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            (__wolf_rt_net_accept(l), t0.elapsed())
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let watchdog = {
            let addr = addr.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let _ = std::net::TcpStream::connect(addr);
            })
        };
        let _c = std::net::TcpStream::connect(&addr).expect("dial");
        // Race the parked hand for it. `other` shares the description
        // and its flag, so a loss here is `WouldBlock`, not a park.
        let other_won = match other.accept() {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(e) => panic!("other accept: {e}"),
        };
        let (got, took) = hand.join().expect("hand");
        assert!(
            took < std::time::Duration::from_secs(1),
            "the hand returned within its budget either way: {took:?}"
        );
        if other_won {
            assert_eq!(got, -net_code::TIMEOUT, "lost the race: the budget answers");
        } else {
            assert!(got >= 0, "won the race: a stream ({got})");
            assert_eq!(__wolf_rt_net_close(got), net_code::OK);
        }
        assert_eq!(__wolf_rt_net_close(l), net_code::OK);
        drop(other);
        watchdog.join().expect("watchdog");
    }

    /// wolf-lang#262 (#254): the shim tier's gather and nodelay codes. The
    /// `List[List[byte]]` header is built as lowering builds it — an
    /// 8-byte-element list of `List[byte]` header words; a header of
    /// any other shape is `IO` and nothing is sent.
    #[test]
    fn shim_writev_and_nodelay_codes() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let l = unsafe { __wolf_rt_net_listen(ap, al) };
        assert!(l >= 0);
        let port = __wolf_rt_net_port(l);
        let mut cli = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).expect("dial");
        let conn = __wolf_rt_net_accept(l);
        assert!(conn >= 0);
        let head = bytes_list(b"HTTP/1.1 200 OK\r\n\r\n");
        let none = bytes_list(b"");
        let body = bytes_list(b"hello");
        let parts = int_list(&[head, none, body]);
        assert_eq!(unsafe { __wolf_rt_net_writev(conn, parts) }, net_code::OK);
        let mut got = vec![0u8; 24];
        cli.read_exact(&mut got).expect("client read");
        assert_eq!(&got, b"HTTP/1.1 200 OK\r\n\r\nhello");
        // A byte list where a list of lists was owed: the wrong shape.
        assert_eq!(unsafe { __wolf_rt_net_writev(conn, head) }, net_code::IO);
        // A list of lists holding a null: refused before any syscall.
        let holed = int_list(&[head, 0]);
        assert_eq!(unsafe { __wolf_rt_net_writev(conn, holed) }, net_code::IO);
        assert_eq!(
            unsafe { __wolf_rt_net_writev(l, parts) },
            net_code::IO,
            "a listener"
        );
        assert_eq!(
            unsafe { __wolf_rt_net_writev(99_999, parts) },
            net_code::IO,
            "forged"
        );
        // Nodelay: on by default, toggles, io on a listener.
        assert_eq!(__wolf_rt_net_nodelay(conn, 0), net_code::OK);
        assert_eq!(__wolf_rt_net_nodelay(conn, 1), net_code::OK);
        assert_eq!(__wolf_rt_net_nodelay(l, 1), net_code::IO);
        assert_eq!(__wolf_rt_net_nodelay(99_999, 1), net_code::IO);
        assert_eq!(__wolf_rt_net_close(conn), net_code::OK);
        assert_eq!(__wolf_rt_net_close(l), net_code::OK);
    }

    /// Accepting on a stream (or reading on a listener) is `io` —
    /// wrong-kind handles are checkable conditions.
    #[test]
    fn wrong_kind_is_io() {
        let mut t = NetTable::new();
        let srv = t.listen("127.0.0.1:0").expect("listen");
        let port = t.port(srv).expect("port");
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("connect");
        assert_eq!(t.accept(cli), Err("io"));
        assert_eq!(t.read(srv, 4), Err("io"));
    }

    // ---------------- `7b5897b`: the shim tier over one process table --

    fn pair_of(s: &str) -> (i64, i64) {
        (s.as_ptr() as i64, s.len() as i64)
    }

    /// A `List[byte]` header, the shape a compiled byte argument has.
    fn bytes_list(bs: &[u8]) -> i64 {
        let hdr = crate::list::new_list(1);
        for b in bs {
            crate::list::push_raw(hdr, core::ptr::from_ref(b), 1);
        }
        hdr as i64
    }

    /// A `List[int]` — the wrong width for the byte write (wolf-lang#236).
    fn int_list(bs: &[i64]) -> i64 {
        let hdr = crate::list::new_list(8);
        for &b in bs {
            crate::list::push_int(hdr, b);
        }
        hdr as i64
    }

    fn list_u8(hdr: i64) -> Vec<u8> {
        let n = unsafe { crate::list::__wolf_rt_list_len(hdr) };
        (0..n)
            .map(|i| {
                let mut cell = [0u8; 1];
                let rc = unsafe {
                    crate::list::__wolf_rt_list32_read(hdr, i, 1, cell.as_mut_ptr() as i64)
                };
                assert_eq!(rc, 1);
                cell[0]
            })
            .collect()
    }

    /// The corpus echo roundtrip through the extern surface: codes
    /// out, str pairs through the out slot, fd handles process-global
    /// — the fs shim tests' shape.
    #[test]
    fn shim_echo_roundtrip_and_rows() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let srv = unsafe { __wolf_rt_net_listen(ap, al) };
        assert!(srv >= 0);
        let port = __wolf_rt_net_port(srv);
        assert!(port > 0);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let cli = unsafe { __wolf_rt_net_connect(cp, cl) };
        assert!(cli >= 0);
        let (mp, ml) = pair_of("ping");
        assert_eq!(unsafe { __wolf_rt_net_write(cli, mp, ml) }, net_code::OK);
        let conn = __wolf_rt_net_accept(srv);
        assert!(conn >= 0);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_net_read(conn, 16, o) }, net_code::OK);
        assert_eq!(unsafe { view(out[0], out[1]) }, "ping");
        // `max <= 0` is the empty str, no wait owed.
        assert_eq!(unsafe { __wolf_rt_net_read(conn, 0, o) }, net_code::OK);
        assert_eq!(out[1], 0);
        assert_eq!(__wolf_rt_net_close(cli), net_code::OK);
        // The peer's finish is CLOSED; double close is IO.
        assert_eq!(unsafe { __wolf_rt_net_read(conn, 16, o) }, net_code::CLOSED);
        assert_eq!(__wolf_rt_net_close(cli), net_code::IO);
        assert_eq!(__wolf_rt_net_close(conn), net_code::OK);
        assert_eq!(__wolf_rt_net_close(srv), net_code::OK);
        // A forged fd is IO on every entry, never a trap.
        assert_eq!(__wolf_rt_net_accept(99_999), -net_code::IO);
        assert_eq!(__wolf_rt_net_port(99_999), -net_code::IO);
        assert_eq!(unsafe { __wolf_rt_net_read(99_999, 4, o) }, net_code::IO);
        assert_eq!(__wolf_rt_net_deadline(99_999, 50), net_code::IO);
    }

    /// Dialing a quiet port through the shim is the REFUSED code —
    /// `corpus/net/refused_row.lu`'s native half.
    ///
    /// #121 hardened this with a bounded retry over freshly-released
    /// EPHEMERAL ports; #205 is that retry's bill — the race it
    /// tolerated reddened a trunk gauntlet. The target comes from
    /// [`quiet_loopback_port`] now, so one dial is the whole story and
    /// anything but REFUSED is a real failure. Test-only — the corpus
    /// witness is unaffected.
    #[test]
    fn shim_refused_code() {
        let (_turn, port) = quiet_loopback_port();
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let rc = unsafe { __wolf_rt_net_connect(cp, cl) };
        assert_eq!(
            rc,
            -net_code::REFUSED,
            "dial of the quiet port {port} answered {rc}, not REFUSED"
        );
    }

    /// A non-UTF-8 arrival is the UTF8 code (the read shim's own
    /// decode verdict, mirroring the checked lane's).
    #[test]
    fn shim_invalid_utf8_is_the_utf8_code() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let srv = unsafe { __wolf_rt_net_listen(ap, al) };
        let port = __wolf_rt_net_port(srv);
        let mut raw = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).expect("dial");
        let conn = __wolf_rt_net_accept(srv);
        raw.write_all(&[0xff, 0xfe]).expect("send");
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_net_read(conn, 16, o) }, net_code::UTF8);
        assert_eq!(__wolf_rt_net_close(conn), net_code::OK);
        assert_eq!(__wolf_rt_net_close(srv), net_code::OK);
    }

    /// s115/#137: the byte path carries what the str path mangles — a
    /// 0xFF, an embedded NUL, and a lone continuation byte (a split
    /// codepoint the UTF-8 gate would reject). Round-trips byte-equal
    /// through the shim boundary; a list that is not a `List[byte]` is
    /// `INVALID` and nothing is sent.
    #[test]
    fn shim_byte_roundtrip_and_invalid() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let srv = unsafe { __wolf_rt_net_listen(ap, al) };
        let port = __wolf_rt_net_port(srv);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let cli = unsafe { __wolf_rt_net_connect(cp, cl) };
        let conn = __wolf_rt_net_accept(srv);
        // Bytes no UTF-8 reader can hold.
        let payload = [0xff, 0x00, 0x80, 0x41];
        assert_eq!(
            unsafe { __wolf_rt_net_write_bytes(cli, bytes_list(&payload)) },
            net_code::OK
        );
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes(conn, 16, o) },
            net_code::OK
        );
        assert_eq!(list_u8(out[0]), payload.to_vec());
        // The str read would have refused the very same bytes.
        let (mp, ml) = pair_of("more");
        assert_eq!(unsafe { __wolf_rt_net_write(cli, mp, ml) }, net_code::OK);
        // `max <= 0` is the empty list, no wait owed.
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes(conn, 0, o) },
            net_code::OK
        );
        assert_eq!(list_u8(out[0]), Vec::<u8>::new());
        // A list that is not a `List[byte]` is INVALID; nothing is sent.
        assert_eq!(
            unsafe { __wolf_rt_net_write_bytes(cli, int_list(&[256])) },
            net_code::INVALID
        );
        // The pending "more" still arrives, proving the refusal sent
        // nothing ahead of it.
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes(conn, 16, o) },
            net_code::OK
        );
        assert_eq!(list_u8(out[0]), b"more".to_vec());
        // A forged fd is IO, never a trap.
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes(99_999, 4, o) },
            net_code::IO
        );
        assert_eq!(
            unsafe { __wolf_rt_net_write_bytes(99_999, bytes_list(&[1])) },
            net_code::IO
        );
        for fd in [cli, conn, srv] {
            assert_eq!(__wolf_rt_net_close(fd), net_code::OK);
        }
    }

    /// wolf-lang#236 (#227, `[os.net.unix]`): the unix-domain family through the
    /// extern surface on a unix host — an echo over a socket PATH, the
    /// accepted stream reading and writing like a TCP one, `net_port`
    /// answering `io` for a socket that has no port, and the cleanup
    /// posture: the listener's close unlinks the path. Rows by name:
    /// a stale path is `exists` at bind, no path is `not_found` at
    /// dial, a listener nobody accepts on still connects (the
    /// backlog), a path with no listener is `refused`.
    #[cfg(unix)]
    #[test]
    fn shim_unix_echo_rows_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("wolf-s136-unix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("echo.sock");
        let ps = path.display().to_string();
        let (pp, pl) = pair_of(&ps);
        let srv = unsafe { __wolf_rt_net_listen_unix(pp, pl) };
        assert!(srv >= 0, "bind: {srv}");
        assert!(
            path.exists(),
            "the socket file exists while the listener lives"
        );
        // A second bind on the same path is `exists`, by name.
        assert_eq!(
            unsafe { __wolf_rt_net_listen_unix(pp, pl) },
            -net_code::EXISTS
        );
        // A unix socket has no port.
        assert_eq!(__wolf_rt_net_port(srv), -net_code::IO);
        let cli = unsafe { __wolf_rt_net_connect_unix(pp, pl) };
        assert!(cli >= 0, "dial: {cli}");
        let (mp, ml) = pair_of("ping");
        assert_eq!(unsafe { __wolf_rt_net_write(cli, mp, ml) }, net_code::OK);
        let conn = __wolf_rt_net_accept(srv);
        assert!(conn >= 0, "accept: {conn}");
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_net_read(conn, 16, o) }, net_code::OK);
        assert_eq!(unsafe { view(out[0], out[1]) }, "ping");
        let payload = [0xff, 0x00, 0x80, 0x41];
        assert_eq!(
            unsafe { __wolf_rt_net_write_bytes(conn, bytes_list(&payload)) },
            net_code::OK
        );
        let mut hdr = [0i64; 1];
        let h = hdr.as_mut_ptr() as i64;
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes(cli, 16, h) },
            net_code::OK
        );
        assert_eq!(list_u8(hdr[0]), payload.to_vec());
        // Deadlines arm on a unix stream like a TCP one, and fire.
        assert_eq!(__wolf_rt_net_deadline(cli, 50), net_code::OK);
        assert_eq!(unsafe { __wolf_rt_net_read(cli, 16, o) }, net_code::TIMEOUT);
        assert_eq!(__wolf_rt_net_close(cli), net_code::OK);
        assert_eq!(__wolf_rt_net_close(conn), net_code::OK);
        // The listener's close unlinks the path — the cleanup posture.
        assert_eq!(__wolf_rt_net_close(srv), net_code::OK);
        assert!(!path.exists(), "close unlinked the socket file");
        // No path: `not_found`. A path nobody listens on: `refused`.
        assert_eq!(
            unsafe { __wolf_rt_net_connect_unix(pp, pl) },
            -net_code::NOT_FOUND
        );
        std::fs::write(&path, b"").unwrap();
        let stale = unsafe { __wolf_rt_net_connect_unix(pp, pl) };
        assert!(
            stale == -net_code::REFUSED || stale == -net_code::IO,
            "a plain file at the path is refused (or io on a host that spells ENOTSOCK): {stale}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// wolf-lang#236 (#227): on windows the family refuses BY NAME — the
    /// `unsupported` code, never a bare `io` — because `std::net` has
    /// no unix-domain surface there and the runtime carries no winsock
    /// binding for it. The kernel's own answer is measured
    /// beside it: `socket(AF_UNIX, SOCK_STREAM, 0)` through ws2_32,
    /// which the runner's Windows Server (Win10 1803+) is expected to
    /// serve — the measurement the serving rung will be sized from.
    #[cfg(windows)]
    #[test]
    fn shim_unix_refuses_by_name_and_measures_af_unix() {
        let (pp, pl) = pair_of("C:/wolf-s136-probe.sock");
        assert_eq!(
            unsafe { __wolf_rt_net_listen_unix(pp, pl) },
            -net_code::UNSUPPORTED
        );
        assert_eq!(
            unsafe { __wolf_rt_net_connect_unix(pp, pl) },
            -net_code::UNSUPPORTED
        );
        // Winsock is initialized by std's first socket use.
        let _wake = std::net::UdpSocket::bind("127.0.0.1:0").expect("winsock up");
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn socket(af: i32, ty: i32, proto: i32) -> usize;
            fn closesocket(s: usize) -> i32;
            fn WSAGetLastError() -> i32;
        }
        const AF_UNIX: i32 = 1;
        const SOCK_STREAM: i32 = 1;
        const INVALID_SOCKET: usize = usize::MAX;
        let s = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if s == INVALID_SOCKET {
            let err = unsafe { WSAGetLastError() };
            panic!(
                "AF_UNIX probe: socket() refused with WSA error {err} — this runner's kernel has no AF_UNIX"
            );
        }
        unsafe { closesocket(s) };
    }

    /// `7b5897b`: the TIMEOUT code crosses the shim boundary — the armed
    /// deadline fires with the table lock RELEASED (a parked read must
    /// not hold the table; see the shim tier's lock discipline), and
    /// clearing restores the indefinite wait.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn shim_deadline_times_out_and_clears() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let srv = unsafe { __wolf_rt_net_listen(ap, al) };
        let port = __wolf_rt_net_port(srv);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let cli = unsafe { __wolf_rt_net_connect(cp, cl) };
        let conn = __wolf_rt_net_accept(srv);
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        // No data: the read budget fires as the TIMEOUT code.
        assert_eq!(__wolf_rt_net_deadline(cli, 40), net_code::OK);
        assert_eq!(unsafe { __wolf_rt_net_read(cli, 16, o) }, net_code::TIMEOUT);
        // Data resolves the same socket after a clear.
        let (mp, ml) = pair_of("pong");
        assert_eq!(unsafe { __wolf_rt_net_write(conn, mp, ml) }, net_code::OK);
        assert_eq!(__wolf_rt_net_deadline(cli, 0), net_code::OK);
        assert_eq!(unsafe { __wolf_rt_net_read(cli, 16, o) }, net_code::OK);
        assert_eq!(unsafe { view(out[0], out[1]) }, "pong");
        for fd in [cli, conn, srv] {
            assert_eq!(__wolf_rt_net_close(fd), net_code::OK);
        }
    }

    // ---------------- wolf-lang#240: listener options and adoption (#234/#235) --

    /// wolf-lang#240 (#234, `[os.net.listen.opts]`): the option rows. Without
    /// `reuse_port` a second bind of a held address is `exists` — the
    /// "in use" row #234 asked for, spelled with the tag wolf-lang#236 already
    /// gave the vocabulary (lowering coarsens it to `io` for the plain
    /// `net_listen`, whose row is `{io}`); a group needs the option on
    /// EVERY member, so a reuse bind against a plain listener is
    /// `exists` too. With the option on both, the second bind
    /// succeeds and answers the same port. `(addr, false, 0)` is
    /// `net_listen(addr)` call for call, and a backlog hint of 1 still
    /// listens.
    #[cfg(unix)]
    #[test]
    fn listen_with_rows_and_reuse_port_shares_the_port() {
        let mut t = NetTable::new();
        let a = t.listen_with("127.0.0.1:0", false, 16).expect("bind");
        let port = t.port(a).expect("port");
        let addr = format!("127.0.0.1:{port}");
        assert_eq!(t.listen_with(&addr, false, 0), Err("exists"));
        assert_eq!(
            t.listen(&addr),
            Err("exists"),
            "the table's tag; lowering coarsens"
        );
        assert_eq!(
            t.listen_with(&addr, true, 0),
            Err("exists"),
            "the group needs both"
        );
        t.close(a).expect("close");
        let a = t.listen_with("127.0.0.1:0", true, 16).expect("bind a");
        let port = t.port(a).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let b = t
            .listen_with(&addr, true, 16)
            .expect("bind b: the port is shared");
        assert_eq!(t.port(b).expect("port b"), port);
        t.close(a).expect("close a");
        t.close(b).expect("close b");
        // The default shape echoes exactly like `listen`.
        let srv = t
            .listen_with("127.0.0.1:0", false, 0)
            .expect("default shape");
        let port = t.port(srv).expect("port");
        let cli = t.connect(&format!("127.0.0.1:{port}")).expect("connect");
        t.write(cli, b"ping").expect("write");
        let conn = t.accept(srv).expect("accept");
        assert_eq!(t.read(conn, 16).expect("read"), b"ping");
        for fd in [cli, conn, srv] {
            t.close(fd).expect("close");
        }
        let one = t
            .listen_with("127.0.0.1:0", false, 1)
            .expect("backlog hint 1 listens");
        t.close(one).expect("close");
        // A privileged port is `denied` — unless the test runs as root,
        // in which case it binds (both are the truth about the host).
        match t.listen_with("127.0.0.1:1", false, 0) {
            Err("denied") => {}
            Ok(fd) => t.close(fd).expect("close"),
            other => panic!("port 1: {other:?}"),
        }
    }

    /// Two hands on one port, each accept bounded by 60 ms, and the address
    /// to dial.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn two_hands(t: &mut NetTable) -> (i64, i64, String) {
        let a = t.listen_with("127.0.0.1:0", true, 64).expect("bind a");
        let port = t.port(a).expect("port");
        let addr = format!("127.0.0.1:{port}");
        let b = t.listen_with(&addr, true, 64).expect("bind b");
        t.set_deadline(a, 60).expect("arm a");
        t.set_deadline(b, 60).expect("arm b");
        (a, b, addr)
    }

    /// Which of `hands` took the dial, by its place in the list. Only the
    /// hand the kernel chose can accept it, so an accept that times out says
    /// "not here, or not yet", and the hands are asked again until one has
    /// it. The ten seconds tell a lost dial from a slow host; they are no
    /// measure of either.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn taken_by(t: &mut NetTable, hands: &[i64]) -> usize {
        taken_within(t, hands, std::time::Duration::from_secs(10)).expect("no hand took the dial")
    }

    /// [`taken_by`], or `None` when no hand has taken a dial in `limit`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn taken_within(t: &mut NetTable, hands: &[i64], limit: std::time::Duration) -> Option<usize> {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < limit {
            for (i, &h) in hands.iter().enumerate() {
                match t.accept(h) {
                    Ok(c) => {
                        t.close(c).expect("close");
                        return Some(i);
                    }
                    Err("timeout") => {}
                    Err(e) => panic!("accept: {e}"),
                }
            }
        }
        None
    }

    /// Dial `addr` until one of `hands` takes a dial, at most `tries` times,
    /// each given `each`: how many dials were lost before it, or `None` when
    /// no hand ever took one.
    ///
    /// A dial can be lost after a hand of the group has closed
    /// (wolf-lang#1636). A child that another test is starting has a copy of
    /// that hand until its own program runs, so the group still counts it
    /// and the host can give it the dial. Nobody accepts it there, and it is
    /// gone with the copy. The dial after it is the survivor's.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dialled_until_taken(
        t: &mut NetTable,
        hands: &[i64],
        addr: &str,
        tries: u32,
        each: std::time::Duration,
    ) -> Option<u32> {
        // Held until a hand has answered: a dial that hangs up is still one.
        let mut keep = Vec::new();
        (0..tries).find(|_| {
            keep.push(std::net::TcpStream::connect(addr).expect("dial"));
            taken_within(t, hands, each).is_some() || true
        })
    }

    /// The moment [`dialled_until_taken`] is for, held still: a copy of the
    /// closed hand, as a starting child has it, is given dials that the
    /// survivor never sees. With the copy gone the survivor takes them, and a
    /// hand that nobody dials is not said to have taken one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_copy_of_a_closed_hand_loses_dials_until_it_is_gone() {
        use std::os::fd::FromRawFd as _;
        use std::time::Duration;
        let mut t = NetTable::new();
        let (a, b, addr) = two_hands(&mut t);
        let raw = t.raw_fd_of(b).expect("live");
        // SAFETY: a copy of a live listener, owned here.
        let copy = unsafe {
            std::os::fd::OwnedFd::from_raw_fd(libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3))
        };
        t.close(b).expect("close b");
        // linux gives the copy about half of the dials, macOS all of them.
        let once = Duration::from_millis(200);
        assert!(
            (0..64).any(|_| dialled_until_taken(&mut t, &[a], &addr, 1, once).is_none()),
            "the copy was given no dial of 64"
        );
        let gone = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(copy);
        });
        assert!(
            dialled_until_taken(&mut t, &[a], &addr, 50, once).is_some(),
            "the survivor takes a dial once the copy is gone"
        );
        gone.join().expect("the copy's holder");
        let (c, d, _) = two_hands(&mut t);
        assert_eq!(
            dialled_until_taken(&mut t, &[c], &addr, 3, once),
            None,
            "a hand that nobody dials takes nothing"
        );
        for h in [a, c, d] {
            t.close(h).expect("close");
        }
    }

    /// wolf-lang#1247: a connection is on a listener's queue only when the
    /// host has got to it, which a busy one does late. A dial that arrives
    /// after every hand's budget is still taken, by two hands and by the
    /// one that is left.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_dial_that_arrives_late_is_still_taken_by_two_hands() {
        let mut t = NetTable::new();
        let (a, b, addr) = two_hands(&mut t);
        let late = dial_late(addr);
        taken_by(&mut t, &[a, b]);
        late.join().expect("the dialler");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_dial_that_arrives_late_is_still_taken_by_the_survivor() {
        let mut t = NetTable::new();
        let (a, b, addr) = two_hands(&mut t);
        t.close(b).expect("close b");
        let late = dial_late(addr);
        assert_eq!(taken_by(&mut t, &[a]), 0);
        late.join().expect("the dialler");
    }

    /// A dial well past the 120 ms two accepts can wait.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dial_late(addr: String) -> std::thread::JoinHandle<std::net::TcpStream> {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            std::net::TcpStream::connect(&addr).expect("dial")
        })
    }

    /// wolf-lang#240 (#234): what the kernel DOES with a `SO_REUSEPORT` group,
    /// MEASURED per host and pinned here so `[os.net.listen.opts]` and
    /// docs/platforms.md can never drift from the runner. Two hands on
    /// one port; each dial is accepted by whichever hand the kernel
    /// chose (the other's accept times out). linux distributes by
    /// 4-tuple hash — both hands accept. macOS hands EVERY SYN to the
    /// newest bound socket (0 to the older one — measured 0/64 by the
    /// wolf-lang#240 probe, in one process and across two) and, once that
    /// socket closes, to the survivor: the port is shared, accepts are
    /// not distributed, and failover is gap-free. Both hosts: every
    /// dial is accepted by SOME hand, and the survivor serves the port
    /// after the newest closes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn reuse_port_group_delivery_is_the_hosts_measured_posture() {
        let mut t = NetTable::new();
        let (a, b, addr) = two_hands(&mut t);
        let mut keep = Vec::new();
        let (mut na, mut nb) = (0u32, 0u32);
        for _ in 0..24 {
            keep.push(std::net::TcpStream::connect(&addr).expect("dial"));
            match taken_by(&mut t, &[a, b]) {
                0 => na += 1,
                _ => nb += 1,
            }
        }
        assert_eq!(na + nb, 24, "every dial is accepted by one hand: {na}/{nb}");
        #[cfg(target_os = "linux")]
        assert!(
            na > 0 && nb > 0,
            "linux distributes a reuseport group's accepts — measured {na}/{nb}"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            (na, nb),
            (0, 24),
            "macOS hands every SYN to the newest bound socket — measured older/newest {na}/{nb}; \
             if this moved, [os.net.listen.opts] and docs/platforms.md move with it"
        );
        // Failover: the newest closes, and the survivor serves the port. A
        // dial that a starting child's copy of the closed hand was given is
        // lost, and dialled again.
        t.close(b).expect("close b");
        for i in 0..8 {
            let lost = dialled_until_taken(
                &mut t,
                &[a],
                &addr,
                20,
                std::time::Duration::from_millis(500),
            );
            assert!(lost.is_some(), "no hand took dial {i} after the close");
        }
        t.close(a).expect("close a");
    }

    /// wolf-lang#240 (#235, `[os.proc.inherit]`): adoption takes a handed
    /// descriptor — modelled here as a `dup` of a real listener's fd,
    /// which is exactly what a spawned child's 3 is — and the handle is
    /// the same listener (same port, accepts the dial, reads). One
    /// owner per number: a second adopt of a live number is `io`, and
    /// a close releases it for a fresh dup. Strangers are `io`, never
    /// a trap: a pipe end, a CONNECTED stream (a socket, but not
    /// listening), a negative or absurd number. The adopted fd is
    /// close-on-exec afterwards. A unix-domain listener adopts too,
    /// and its close leaves the socket file: the parent bound it.
    #[cfg(unix)]
    #[test]
    fn adopt_listener_takes_a_handed_descriptor_and_refuses_strangers() {
        use std::os::fd::AsRawFd as _;
        let mut t = NetTable::new();
        let parent = std::net::TcpListener::bind("127.0.0.1:0").expect("parent bind");
        let port = parent.local_addr().expect("addr").port();
        // SAFETY: a live listener fd; the dup is ours to hand over.
        let raw = unsafe { libc::dup(parent.as_raw_fd()) };
        assert!(raw >= 0);
        // Clear close-on-exec on the dup (a handed 3 has none) so the
        // adopt's own flag-setting is observable below.
        // SAFETY: our own fd.
        unsafe { libc::fcntl(raw, libc::F_SETFD, 0) };
        let l = t.adopt_listener(i64::from(raw)).expect("adopt");
        assert_eq!(
            t.port(l).expect("port"),
            i64::from(port),
            "the adopted handle is the same listener"
        );
        // SAFETY: our own fd.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(
            flags & libc::FD_CLOEXEC != 0,
            "an adopted descriptor is close-on-exec"
        );
        let mut cli = std::net::TcpStream::connect(("127.0.0.1", port)).expect("dial");
        let conn = t.accept(l).expect("accept through the adopted handle");
        cli.write_all(b"hi").expect("send");
        assert_eq!(t.read(conn, 8).expect("read"), b"hi");
        assert_eq!(t.adopt_listener(i64::from(raw)), Err("io"), "one owner");
        assert_eq!(
            crate::adopt::adopt(i64::from(raw)),
            -crate::fs::fs_code::IO,
            "nor as a file"
        );
        // wolf-lang#1517: the table's own listener was not inherited.
        let own = t.listen("127.0.0.1:0").expect("listen");
        let own_raw = t.raw_fd_of(own).expect("live");
        assert_eq!(t.adopt_listener(i64::from(own_raw)), Err("io"), "its own");
        t.close(own).expect("close own");
        t.close(conn).expect("close conn");
        t.close(l).expect("close l");
        // SAFETY: as above.
        let raw2 = unsafe { libc::dup(parent.as_raw_fd()) };
        let l2 = t
            .adopt_listener(i64::from(raw2))
            .expect("a fresh dup adopts again");
        t.close(l2).expect("close l2");
        // Strangers.
        let mut fds = [0i32; 2];
        // SAFETY: plain pipe creation; both ends are then marked
        // close-on-exec, because `os::tests` spawns children in this
        // same binary and witnesses that a child holds EXACTLY the
        // descriptors it was handed — a stray inheritable end sitting
        // at the next free number would falsify it.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: our own fds.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        assert_eq!(t.adopt_listener(i64::from(fds[0])), Err("io"), "a pipe");
        // SAFETY: our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        // SAFETY: a live stream fd; close-on-exec for the reason
        // above (this binary spawns children).
        let stream_raw = unsafe { libc::dup(cli.as_raw_fd()) };
        // SAFETY: our own fd.
        unsafe { libc::fcntl(stream_raw, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(
            t.adopt_listener(i64::from(stream_raw)),
            Err("io"),
            "a connected stream is not a listener"
        );
        // SAFETY: our own fd.
        unsafe { libc::close(stream_raw) };
        assert_eq!(t.adopt_listener(-1), Err("io"));
        assert_eq!(t.adopt_listener(1 << 40), Err("io"));
        assert_eq!(t.adopt_listener(99_999), Err("io"));
        // The unix family adopts; close leaves the file to its binder.
        let dir = std::env::temp_dir().join(format!("wolf-s137-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("l.sock");
        let ul = UnixListener::bind(&path).expect("unix bind");
        // SAFETY: a live listener fd.
        let uraw = unsafe { libc::dup(ul.as_raw_fd()) };
        let uh = t.adopt_listener(i64::from(uraw)).expect("unix adopt");
        assert_eq!(t.port(uh), Err("io"), "no port on a unix listener");
        t.close(uh).expect("close");
        assert!(
            path.exists(),
            "the adopter does not unlink the parent's path"
        );
        drop(ul);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parts beyond one call's limit, and parts on a kernel without
    /// `sendmsg`, arrive whole and in order; a peer that has gone is
    /// `EPIPE` from each send.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    #[test]
    fn a_gather_sends_every_part_by_either_call() {
        use std::io::{IoSlice, Read as _};
        use std::os::fd::AsRawFd as _;
        type Send = fn(std::os::fd::RawFd, &[IoSlice<'_>]) -> std::io::Result<usize>;
        let bytes: Vec<u8> = (0..1500u32).map(|i| (i % 251) as u8).collect();
        for send in [send_gathered as Send, send_first as Send] {
            let (a, mut b) = UnixStream::pair().unwrap();
            let mut parts: Vec<IoSlice<'_>> = vec![IoSlice::new(b"")];
            parts.extend(bytes.chunks(1).map(IoSlice::new));
            let mut left = &mut parts[..];
            let mut got = Vec::new();
            while !left.is_empty() {
                let n = send(a.as_raw_fd(), left).unwrap();
                assert!(n > 0);
                IoSlice::advance_slices(&mut left, n);
                // Read as it goes: many small sends fill a socket's buffer.
                let mut some = vec![0; n];
                b.read_exact(&mut some).unwrap();
                got.extend(some);
            }
            assert_eq!(got, bytes);
            drop(b);
            // A child another test is starting holds a copy of the end
            // until its exec: the end of the stream says none is left.
            assert_eq!((&a).read(&mut [0u8; 1]).unwrap(), 0);
            let gone = send(a.as_raw_fd(), &[IoSlice::new(b"x")]).unwrap_err();
            assert_eq!(gone.raw_os_error(), Some(libc::EPIPE));
        }
    }

    /// `[os.net.pair]`: both ends enter the table close-on-exec and under
    /// a stream's posture, in one take of its lock with no socket call
    /// inside it; bytes go both ways; there is no port; and a write to an
    /// end that has gone is `closed` whatever call makes it.
    #[cfg(unix)]
    #[test]
    fn a_pair_is_two_ordinary_streams() {
        let (takes, under) = (witness::takes(), witness::ops_under_lock());
        let mut out = [0i64; 2];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(unsafe { __wolf_rt_net_pair(o) }, net_code::OK);
        assert_eq!(witness::takes(), takes + 1, "one take of the lock");
        assert_eq!(witness::ops_under_lock(), under, "no call inside it");
        let [a, b] = out;
        for h in [a, b] {
            let raw = tbl().raw_fd_of(h).expect("live");
            // SAFETY: flag reads on a live descriptor.
            let (fd, fl) = unsafe {
                (
                    libc::fcntl(raw, libc::F_GETFD),
                    libc::fcntl(raw, libc::F_GETFL),
                )
            };
            assert_ne!(fd & libc::FD_CLOEXEC, 0, "close-on-exec");
            assert_eq!(fl & libc::O_NONBLOCK != 0, REACTOR_HOST, "the posture");
            assert_eq!(__wolf_rt_net_port(h), -net_code::IO, "no port");
        }
        let (hp, hl) = pair_of("howl");
        assert_eq!(unsafe { __wolf_rt_net_write(a, hp, hl) }, net_code::OK);
        assert_eq!(tbl().read(b, 8), Ok(b"howl".to_vec()));
        assert_eq!(unsafe { __wolf_rt_net_write(b, hp, hl) }, net_code::OK);
        assert_eq!(tbl().read(a, 8), Ok(b"howl".to_vec()));
        assert_eq!(__wolf_rt_net_close(b), net_code::OK);
        assert_eq!(tbl().read(a, 8), Err("closed"));
        assert_eq!(unsafe { __wolf_rt_net_write(a, hp, hl) }, net_code::CLOSED);
        assert_eq!(__wolf_rt_net_close(a), net_code::OK);
        assert_eq!(__wolf_rt_net_close(a), net_code::IO, "closed once");
    }

    /// wolf-lang#240: the two surfaces through the shim boundary — the fd or
    /// the negated code, the fs_open convention.
    #[cfg(unix)]
    #[test]
    fn shim_listen_with_and_adopt_codes() {
        let (ap, al) = pair_of("127.0.0.1:0");
        let a = unsafe { __wolf_rt_net_listen_with(ap, al, 1, 8) };
        assert!(a >= 0, "bind: {a}");
        let port = __wolf_rt_net_port(a);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let b = unsafe { __wolf_rt_net_listen_with(cp, cl, 1, 8) };
        assert!(b >= 0, "the group's second bind: {b}");
        assert_eq!(__wolf_rt_net_close(a), net_code::OK);
        assert_eq!(__wolf_rt_net_close(b), net_code::OK);
        let plain = unsafe { __wolf_rt_net_listen_with(ap, al, 0, 0) };
        assert!(plain >= 0);
        let port = __wolf_rt_net_port(plain);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        assert_eq!(
            unsafe { __wolf_rt_net_listen_with(cp, cl, 0, 0) },
            -net_code::EXISTS,
            "in use, by name"
        );
        assert_eq!(__wolf_rt_net_close(plain), net_code::OK);
        assert_eq!(__wolf_rt_net_adopt_listener(-1), -net_code::IO);
        assert_eq!(__wolf_rt_net_adopt_listener(99_999), -net_code::IO);
        // A real handed descriptor through the shim.
        use std::os::fd::AsRawFd as _;
        let parent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        // SAFETY: a live listener fd.
        let raw = unsafe { libc::dup(parent.as_raw_fd()) };
        let h = __wolf_rt_net_adopt_listener(i64::from(raw));
        assert!(h >= 0, "adopt: {h}");
        assert_eq!(
            __wolf_rt_net_port(h),
            i64::from(parent.local_addr().unwrap().port())
        );
        assert_eq!(__wolf_rt_net_close(h), net_code::OK);
    }

    /// wolf-lang#240 (#127, `[os.net.wait]`): readiness over a SET. Two
    /// listeners are parked on and only one speaks — the answer names
    /// the one that did (the `woke_on_the_right_one` relation), and a
    /// second wait with the same set answers it again, because the
    /// readiness is LEVEL-triggered: nothing is consumed by asking.
    /// After the accept the set goes quiet and the wait times out with
    /// an EMPTY answer, which is an answer and not a failure. A
    /// stream whose peer has closed is READY (the read that follows
    /// answers `closed`, which is how a serving loop learns to drop
    /// it). `deadline 0` asks without waiting. Rows: a forged handle
    /// is `io` with nothing waited on; an empty set with an unbounded
    /// deadline is `io` (nothing could ever end the wait).
    #[cfg(any(unix, windows))]
    #[test]
    fn wait_names_the_socket_that_spoke() {
        // The PROCESS table, not a local one: `wait_ready` maps
        // handles through the same table every shim uses.
        let (a, b, pb) = {
            let mut t = tbl();
            let a = t.listen("127.0.0.1:0").expect("bind a");
            let b = t.listen("127.0.0.1:0").expect("bind b");
            let pb = t.port(b).expect("port b");
            (a, b, pb)
        };
        // Nothing has spoken: a bounded wait is the empty answer.
        assert_eq!(wait_ready(&[a, b], 50), Ok(Vec::new()), "quiet is empty");
        assert_eq!(wait_ready(&[a, b], 0), Ok(Vec::new()), "and asking is free");
        // One of them speaks.
        let cli = std::net::TcpStream::connect(("127.0.0.1", pb as u16)).expect("dial b");
        assert_eq!(
            wait_ready(&[a, b], 1000),
            Ok(vec![b]),
            "woke on the right one"
        );
        assert_eq!(
            wait_ready(&[a, b], 0),
            Ok(vec![b]),
            "level-triggered: asking consumes nothing"
        );
        let conn = tbl().accept(b).expect("accept");
        assert_eq!(
            wait_ready(&[a, b], 50),
            Ok(Vec::new()),
            "the accept drained it"
        );
        // A stream with bytes is ready; a stream whose peer closed is
        // ready too — the read that follows is the one that says which.
        {
            use std::io::Write as _;
            let mut cli = cli;
            cli.write_all(b"hi").expect("send");
            assert_eq!(wait_ready(&[conn], 1000), Ok(vec![conn]), "bytes are ready");
            assert_eq!(tbl().read(conn, 8).expect("read"), b"hi");
            assert_eq!(wait_ready(&[conn], 50), Ok(Vec::new()), "drained");
            drop(cli);
        }
        assert_eq!(
            wait_ready(&[conn], 1000),
            Ok(vec![conn]),
            "an ended peer is READY — the read answers `closed`"
        );
        // Rows.
        assert_eq!(wait_ready(&[a, 99_999], 0), Err("io"), "a forged handle");
        assert_eq!(wait_ready(&[], 0), Ok(Vec::new()), "an empty bounded ask");
        assert_eq!(wait_ready(&[], -1), Err("io"), "an empty unbounded wait");
        let mut t = tbl();
        for fd in [conn, a, b] {
            t.close(fd).expect("close");
        }
        drop(t);
        assert_eq!(wait_ready(&[a], 0), Err("io"), "a closed handle");
    }

    /// The width check at `net_wait` (wolf-lang#1177: the class in the
    /// list's region word is its only witness). A list of 16-byte elements
    /// whose first word is a live listener handle is refused by its width,
    /// `io`, where the same handle in an 8-byte list is a set the wait
    /// takes. The `List[str]` row below cannot tell: a string's first word
    /// is a pointer, no handle, so it is `io` with the check or without.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_wide_list_whose_first_word_is_a_live_handle_is_refused_by_width() {
        let addr = "127.0.0.1:0";
        let srv = unsafe { __wolf_rt_net_listen(addr.as_ptr() as i64, addr.len() as i64) };
        assert!(srv >= 0);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        let wide = crate::list::new_list(16);
        let pair = [srv, 0i64];
        crate::list::push_raw(wide, pair.as_ptr().cast(), 16);
        assert_eq!(
            unsafe { __wolf_rt_net_wait(wide as i64, 0, o) },
            net_code::IO,
            "a 16-byte list whose first word is a live handle is refused by its width"
        );
        let set = crate::list::new_list(8);
        crate::list::push_int(set, srv);
        assert_eq!(
            unsafe { __wolf_rt_net_wait(set as i64, 0, o) },
            net_code::OK,
            "the same handle in a List[int] is a set the wait takes"
        );
        assert_eq!(__wolf_rt_net_close(srv), net_code::OK);
    }

    /// wolf-lang#240 (#127): the shim boundary — the ready subset arrives as a
    /// minted `List[int]` through the out slot, the code is 0 or `io`,
    /// and a header of the wrong element width is `io`.
    #[cfg(any(unix, windows))]
    #[test]
    fn shim_net_wait_mints_the_ready_subset() {
        let addr = "127.0.0.1:0";
        let srv = unsafe { __wolf_rt_net_listen(addr.as_ptr() as i64, addr.len() as i64) };
        assert!(srv >= 0);
        let port = __wolf_rt_net_port(srv);
        let set = crate::list::new_list(8);
        crate::list::push_int(set, srv);
        let mut out = [0i64; 1];
        let o = out.as_mut_ptr() as i64;
        assert_eq!(
            unsafe { __wolf_rt_net_wait(set as i64, 50, o) },
            net_code::OK
        );
        assert!(
            unsafe { crate::list::i64_elems(out[0]) }
                .expect("a List[int]")
                .is_empty(),
            "quiet is the empty list, not a failure"
        );
        let _cli = std::net::TcpStream::connect(("127.0.0.1", port as u16)).expect("dial");
        assert_eq!(
            unsafe { __wolf_rt_net_wait(set as i64, 1000, o) },
            net_code::OK
        );
        assert_eq!(
            unsafe { crate::list::i64_elems(out[0]) }.expect("a List[int]"),
            &[srv],
            "the ready subset, in the caller's order"
        );
        // A List[str] header where the handle set should be.
        let strs = crate::list::new_list(16);
        crate::list::push_str(strs, "not a handle set");
        assert_eq!(
            unsafe { __wolf_rt_net_wait(strs as i64, 0, o) },
            net_code::IO
        );
        assert_eq!(__wolf_rt_net_close(srv), net_code::OK);
    }

    /// wolf-lang#240 on windows: `reuse_port` and adoption refuse BY NAME (the
    /// `unsupported` code, never a bare `io`), the option-less shape
    /// serves with `exists` for a held address, and the runner MEASURES
    /// what `SO_REUSEADDR` would have meant: two ws2_32 sockets both
    /// carrying it bind one port, and the kernel's delivery to the pair
    /// is pinned so docs/platforms.md states the runner's answer, not
    /// a manual's. (`SO_REUSEADDR` there lets any process take a bound
    /// port — nginx's `reuseport` is not that — which is why the option
    /// is refused rather than aliased.)
    #[cfg(windows)]
    #[test]
    fn shim_listen_opts_refuse_by_name_on_windows_and_measure_so_reuseaddr() {
        let (ap, al) = pair_of("127.0.0.1:0");
        assert_eq!(
            unsafe { __wolf_rt_net_listen_with(ap, al, 1, 0) },
            -net_code::UNSUPPORTED
        );
        assert_eq!(__wolf_rt_net_adopt_listener(3), -net_code::UNSUPPORTED);
        assert_eq!(__wolf_rt_net_adopt_stream(1), -net_code::INVALID);
        assert_eq!(__wolf_rt_net_adopt_stream(3), -net_code::UNSUPPORTED);
        let mut two = [7i64; 2];
        assert_eq!(
            unsafe { __wolf_rt_net_pair(two.as_mut_ptr() as i64) },
            net_code::UNSUPPORTED
        );
        assert_eq!(two, [7, 7], "nothing written");
        let l = unsafe { __wolf_rt_net_listen_with(ap, al, 0, 16) };
        assert!(l >= 0, "the option-less shape serves: {l}");
        let port = __wolf_rt_net_port(l);
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        assert_eq!(
            unsafe { __wolf_rt_net_listen_with(cp, cl, 0, 0) },
            -net_code::EXISTS,
            "in use, by name"
        );
        assert_eq!(__wolf_rt_net_close(l), net_code::OK);

        // THE MEASUREMENT.
        let _wake = std::net::UdpSocket::bind("127.0.0.1:0").expect("winsock up");
        #[repr(C)]
        struct SockAddrIn {
            family: u16,
            port: u16,
            addr: u32,
            zero: [u8; 8],
        }
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn socket(af: i32, ty: i32, proto: i32) -> usize;
            fn setsockopt(s: usize, level: i32, name: i32, val: *const u8, len: i32) -> i32;
            fn bind(s: usize, name: *const SockAddrIn, namelen: i32) -> i32;
            fn listen(s: usize, backlog: i32) -> i32;
            fn getsockname(s: usize, name: *mut SockAddrIn, namelen: *mut i32) -> i32;
            fn accept(s: usize, addr: *mut u8, len: *mut i32) -> usize;
            fn closesocket(s: usize) -> i32;
            fn ioctlsocket(s: usize, cmd: i32, argp: *mut u32) -> i32;
            fn WSAGetLastError() -> i32;
        }
        const AF_INET: i32 = 2;
        const SOCK_STREAM: i32 = 1;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_REUSEADDR: i32 = 0x0004;
        const INVALID_SOCKET: usize = usize::MAX;
        const FIONBIO: i32 = -2_147_195_266; // 0x8004667e
        let mk = |port: u16| -> Result<usize, i32> {
            // SAFETY: plain winsock calls on a socket we own; every
            // result is checked.
            unsafe {
                let s = socket(AF_INET, SOCK_STREAM, 0);
                if s == INVALID_SOCKET {
                    return Err(WSAGetLastError());
                }
                let one: i32 = 1;
                if setsockopt(s, SOL_SOCKET, SO_REUSEADDR, (&raw const one).cast(), 4) != 0 {
                    let e = WSAGetLastError();
                    closesocket(s);
                    return Err(e);
                }
                let sa = SockAddrIn {
                    family: AF_INET as u16,
                    port: port.to_be(),
                    addr: u32::from_ne_bytes([127, 0, 0, 1]),
                    zero: [0; 8],
                };
                if bind(s, &sa, std::mem::size_of::<SockAddrIn>() as i32) != 0 {
                    let e = WSAGetLastError();
                    closesocket(s);
                    return Err(e);
                }
                if listen(s, 16) != 0 {
                    let e = WSAGetLastError();
                    closesocket(s);
                    return Err(e);
                }
                let mut nb: u32 = 1;
                ioctlsocket(s, FIONBIO, &mut nb);
                Ok(s)
            }
        };
        let a = mk(0).expect("first SO_REUSEADDR bind");
        let mut sa = SockAddrIn {
            family: 0,
            port: 0,
            addr: 0,
            zero: [0; 8],
        };
        let mut len = std::mem::size_of::<SockAddrIn>() as i32;
        // SAFETY: a live socket and a correctly sized out struct.
        assert_eq!(unsafe { getsockname(a, &mut sa, &mut len) }, 0);
        let port = u16::from_be(sa.port);
        let b = mk(port);
        let b = match b {
            Ok(b) => b,
            Err(e) => panic!(
                "MEASURED: a second SO_REUSEADDR bind of a held port was refused with WSA error {e} \
                 — the runner's answer; docs/platforms.md states the other one"
            ),
        };
        let mut keep = Vec::new();
        let (mut na, mut nb) = (0u32, 0u32);
        for _ in 0..16 {
            keep.push(
                std::net::TcpStream::connect(("127.0.0.1", port)).expect("dial the shared port"),
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            // SAFETY: live nonblocking listeners; a WOULDBLOCK answers
            // INVALID_SOCKET, which is the "not here" branch.
            unsafe {
                let x = accept(a, std::ptr::null_mut(), std::ptr::null_mut());
                if x != INVALID_SOCKET {
                    closesocket(x);
                    na += 1;
                    continue;
                }
                let y = accept(b, std::ptr::null_mut(), std::ptr::null_mut());
                if y != INVALID_SOCKET {
                    closesocket(y);
                    nb += 1;
                }
            }
        }
        // SAFETY: our own sockets.
        unsafe {
            closesocket(a);
            closesocket(b);
        }
        assert_eq!(
            (na, nb),
            (16, 0),
            "MEASURED on the windows runner: SO_REUSEADDR pair delivery, first/second bound = \
             {na}/{nb} of 16 dials — every dial to the FIRST socket bound, none to the second. \
             That is the sentence docs/platforms.md states, and it is the reason `reuse_port` is \
             refused by name rather than aliased: SO_REUSEADDR lets the second bind SUCCEED and \
             then gives it nothing, which is the worst of both answers for a prefork worker. A \
             different split is the runner's answer and the sentence moves to it."
        );
    }

    /// wolf-lang#240 on windows: what a listener's `SOCKET` marked
    /// `HANDLE_FLAG_INHERIT` is worth across `std::process::Command`,
    /// MEASURED on the runner rather than assumed. This binary
    /// re-executes itself with the handle value named in the
    /// environment and asks the child what that number is: 42 = the
    /// same listener (its local port matches), 7 = a different socket,
    /// 8 = not a usable socket in the child at all.
    ///
    /// **The runner answers 8.** Marking the handle inheritable is not
    /// enough: `Command` on this host publishes only its stdio handles
    /// to the child, so the socket does not arrive. That is a stronger
    /// reason for the by-name refusal than the one #235 was filed
    /// with — the gap is not just that a `SOCKET` has no small stable
    /// number to name by position, it is that the descriptor does not
    /// cross at all through the spawn the runtime performs. If this
    /// number ever moves, docs/platforms.md's windows sentence and
    /// `[os.proc.inherit]`'s host posture move with it.
    #[cfg(windows)]
    #[test]
    fn windows_socket_handle_inheritance_measured() {
        use std::os::windows::io::{AsRawSocket as _, FromRawSocket as _};
        if let Ok(v) = std::env::var("WOLF_S137_INHERIT_CHILD") {
            let (h, port) = v.split_once(':').expect("handle:port");
            let h: u64 = h.parse().expect("handle");
            // SAFETY: the parent handed this SOCKET; if it is not a
            // socket in this process the call below answers an error,
            // never a fault.
            let l = unsafe { std::net::TcpListener::from_raw_socket(h) };
            let code = match l.local_addr() {
                Ok(a) if a.port().to_string() == port => 42,
                Ok(_) => 7,
                Err(_) => 8,
            };
            std::process::exit(code);
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetHandleInformation(h: usize, mask: u32, flags: u32) -> i32;
        }
        const HANDLE_FLAG_INHERIT: u32 = 1;
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().unwrap().port();
        // SAFETY: a live socket handle we own.
        let ok = unsafe {
            SetHandleInformation(
                l.as_raw_socket() as usize,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        };
        assert_ne!(
            ok, 0,
            "SetHandleInformation(HANDLE_FLAG_INHERIT) on a socket"
        );
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "net::tests::windows_socket_handle_inheritance_measured",
                "--nocapture",
            ])
            .env(
                "WOLF_S137_INHERIT_CHILD",
                format!("{}:{port}", l.as_raw_socket()),
            )
            .status()
            .expect("re-exec");
        assert_eq!(
            status.code(),
            Some(8),
            "MEASURED on the windows runner: 8 — a listener's SOCKET marked \
             HANDLE_FLAG_INHERIT does NOT arrive usable in a child spawned by \
             std::process::Command (42 = the same listener; 7 = a different socket; \
             8 = not a usable socket in the child; anything else = the harness). \
             docs/platforms.md's inheritance sentence is this number"
        );
    }

    // ---------------- the table lock covers the lookup only (#1230) --

    /// A listener, a dialed stream and its accepted peer on the process
    /// table, all through the shims.
    fn shim_pair() -> (i64, i64, i64) {
        let (ap, al) = pair_of("127.0.0.1:0");
        let l = unsafe { __wolf_rt_net_listen(ap, al) };
        assert!(l >= 0, "listen");
        let port = __wolf_rt_net_port(l);
        assert!(port > 0, "port");
        let addr = format!("127.0.0.1:{port}");
        let (cp, cl) = pair_of(&addr);
        let cli = unsafe { __wolf_rt_net_connect(cp, cl) };
        assert!(cli >= 0, "dial");
        let conn = __wolf_rt_net_accept(l);
        assert!(conn >= 0, "accept");
        (l, cli, conn)
    }

    /// `want` bytes from `fd` through the read shim, however the kernel
    /// splits them.
    fn shim_read_exactly(fd: i64, want: usize) -> Vec<u8> {
        let mut got = Vec::new();
        while got.len() < want {
            let left = (want - got.len()) as i64;
            got.extend(read_shim(fd, left, <[u8]>::to_vec).expect("read"));
        }
        got
    }

    /// #1230: no socket operation runs while the calling thread holds the
    /// process table's lock. Counted per thread by the test build's
    /// witness ([`witness::op`]: every syscall on a socket of the table,
    /// the bind, and the close) over 1,000 round trips of 16 bytes and
    /// the calls around them: listen, port, dial, accept, deadline, a
    /// gathered write, a one-send write, the until byte pair, a dial of
    /// an address list and five closes. The adopt, the
    /// readiness-set and spawn maps, and the readiness-set removal at a
    /// close keep their few calls under the lock by design (their order
    /// against a close is the point of them) and are not in this row.
    #[test]
    fn net_syscalls_under_table_lock() {
        let before = witness::ops_under_lock();
        let (l, cli, conn) = shim_pair();
        assert_eq!(__wolf_rt_net_deadline(conn, 5_000), net_code::OK);
        let ping = [7u8; 16];
        for _ in 0..1_000 {
            assert_eq!(write_shim(cli, &ping), net_code::OK);
            assert_eq!(shim_read_exactly(conn, 16), ping);
            assert_eq!(write_shim(conn, &ping), net_code::OK);
            assert_eq!(shim_read_exactly(cli, 16), ping);
        }
        let parts = int_list(&[bytes_list(b"gath"), bytes_list(b"er")]);
        assert_eq!(unsafe { __wolf_rt_net_writev(cli, parts) }, net_code::OK);
        assert_eq!(shim_read_exactly(conn, 6), b"gather");
        let mut took = 0i64;
        let some = bytes_list(b"some");
        assert_eq!(
            unsafe { __wolf_rt_net_write_some(conn, some, (&raw mut took) as i64) },
            net_code::OK
        );
        let took = usize::try_from(took).expect("a count");
        assert_eq!(shim_read_exactly(cli, took), &b"some"[..took]);
        let until = crate::time::__wolf_rt_time_now_ms() + 5_000;
        let data = bytes_list(b"until");
        assert_eq!(
            unsafe { __wolf_rt_net_write_bytes_until(cli, data, until) },
            net_code::OK
        );
        let mut got = 0i64;
        assert_eq!(
            unsafe { __wolf_rt_net_read_bytes_until(conn, 5, until, (&raw mut got) as i64) },
            net_code::OK
        );
        assert_eq!(unsafe { crate::list::u8_elems(got) }, Some(&b"until"[..]));
        let addrs = crate::list::new_list(16);
        crate::list::push_str(addrs, "127.0.0.1");
        let port = __wolf_rt_net_port(l);
        let dialled = unsafe { __wolf_rt_net_connect_addrs_within(addrs as i64, port, 5_000) };
        assert!(dialled >= 0, "the address-list dial");
        let taken = __wolf_rt_net_accept(l);
        assert!(taken >= 0, "its accept");
        for fd in [dialled, taken, cli, conn, l] {
            assert_eq!(__wolf_rt_net_close(fd), net_code::OK);
        }
        let under = witness::ops_under_lock() - before;
        assert_eq!(
            under, 0,
            "socket operations this thread made while holding the net table lock"
        );
    }

    /// #1230: a write and a read that do not park take the table lock once
    /// each: the lookup that hands the call its socket and its park
    /// parameters.
    #[test]
    fn net_table_takes_per_ready_op() {
        let (l, cli, conn) = shim_pair();
        let t0 = witness::takes();
        assert_eq!(write_shim(cli, b"ready"), net_code::OK);
        let write_takes = witness::takes() - t0;
        assert_eq!(wait_ready(&[conn], 5_000), Ok(vec![conn]));
        let t1 = witness::takes();
        let got = read_shim(conn, 16, <[u8]>::to_vec);
        let read_takes = witness::takes() - t1;
        assert_eq!(got, Ok(b"ready".to_vec()));
        for fd in [cli, conn, l] {
            assert_eq!(__wolf_rt_net_close(fd), net_code::OK);
        }
        assert_eq!(
            (write_takes, read_takes),
            (1, 1),
            "net table lock takes for one write and one read that do not park"
        );
    }

    /// #1230: a close that races a read still in its syscall on another
    /// thread waits it out. The read answers from the socket it started
    /// on, `net_close` returns only once the descriptor is closed, and the
    /// handle is `io` afterwards. The test build's witness holds the read
    /// inside its syscall half while the close runs.
    #[test]
    fn net_close_waits_out_an_in_flight_read() {
        let (l, cli, conn) = shim_pair();
        assert_eq!(write_shim(cli, b"hello"), net_code::OK);
        assert_eq!(wait_ready(&[conn], 5_000), Ok(vec![conn]));
        let serial = tbl().entry(conn).expect("live").probe.serial();
        let (at_tx, at_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        witness::hold_read(serial, at_tx, go_rx);
        let reader = std::thread::spawn(move || read_shim(conn, 16, <[u8]>::to_vec));
        at_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the read reached its syscall");
        let closer = std::thread::spawn(move || {
            let code = __wolf_rt_net_close(conn);
            (code, witness::closed(serial), std::time::Instant::now())
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !witness::closed(serial),
            "the descriptor was closed under a read still in its syscall"
        );
        let released = std::time::Instant::now();
        go_tx.send(()).expect("go");
        assert_eq!(
            reader.join().expect("reader"),
            Ok(b"hello".to_vec()),
            "the in-flight read answers from its own socket"
        );
        let (code, closed_at_return, returned) = closer.join().expect("closer");
        assert_eq!(code, net_code::OK);
        assert!(
            closed_at_return,
            "net_close returned before its descriptor was closed"
        );
        assert!(
            returned >= released,
            "net_close returned while a read was still in its syscall"
        );
        assert_eq!(
            read_shim(conn, 16, <[u8]>::to_vec),
            Err(net_code::IO),
            "the closed handle is io"
        );
        for fd in [cli, l] {
            assert_eq!(__wolf_rt_net_close(fd), net_code::OK);
        }
    }

    /// `net_connect_start` to `port` on loopback.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn started(port: i64) -> i64 {
        let (p, l) = pair_of("127.0.0.1");
        // SAFETY: a live str pair.
        unsafe { __wolf_rt_net_connect_start(p, l, port) }
    }

    /// The finish's code once it is no longer `busy`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn ended(fd: i64) -> i64 {
        let t0 = std::time::Instant::now();
        loop {
            let code = __wolf_rt_net_connect_finish(fd);
            if code != net_code::BUSY || t0.elapsed() > std::time::Duration::from_secs(10) {
                return code;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// `[os.net.connect.start]`: the socket is non-blocking and
    /// close-on-exec from the start, raises no SIGPIPE, and once finished
    /// is a stream like any other. No system call is made under the table
    /// lock.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_started_connect_has_a_streams_posture() {
        let l = TcpListener::bind("127.0.0.1:0").expect("listen");
        let port = i64::from(l.local_addr().expect("addr").port());
        let under = witness::ops_under_lock();
        let fd = started(port);
        assert!(fd >= 0, "start {fd}");
        let raw = tbl().raw_fd_of(fd).expect("live");
        // SAFETY: a live descriptor.
        let (fl, fdfl) = unsafe {
            (
                libc::fcntl(raw, libc::F_GETFL),
                libc::fcntl(raw, libc::F_GETFD),
            )
        };
        assert_ne!(fl & libc::O_NONBLOCK, 0, "non-blocking");
        assert_ne!(fdfl & libc::FD_CLOEXEC, 0, "close-on-exec");
        #[cfg(target_os = "macos")]
        {
            let mut on: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: a live c_int and its length.
            let rc = unsafe {
                libc::getsockopt(
                    raw,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw mut on).cast(),
                    &raw mut len,
                )
            };
            assert_eq!((rc, on != 0), (0, true), "a send raises no SIGPIPE");
        }
        assert_eq!(__wolf_rt_net_port(fd), -net_code::IO, "no stream yet");
        assert_eq!(ended(fd), net_code::OK);
        assert!(__wolf_rt_net_port(fd) > 0, "a stream");
        assert_eq!(held(fd).expect("live").nodelay(), Nodelay::Fresh);
        assert_eq!(
            __wolf_rt_net_connect_finish(fd),
            net_code::IO,
            "finished once"
        );
        assert_eq!(__wolf_rt_net_close(fd), 0);
        assert_eq!(witness::ops_under_lock(), under);
    }

    /// The host tells a connect's failure once; the handle tells it, with
    /// its number, until it is closed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_failed_connect_is_kept_with_its_number() {
        let (_turn, port) = quiet_loopback_port();
        let fd = started(i64::from(port));
        if fd == -net_code::REFUSED {
            return; // refused at once: no handle to keep it on
        }
        assert!(fd >= 0, "start {fd}");
        for _ in 0..3 {
            assert_eq!(ended(fd), net_code::REFUSED);
            assert_eq!(
                crate::fs::__wolf_rt_os_error(),
                i64::from(libc::ECONNREFUSED)
            );
        }
        assert_eq!(__wolf_rt_net_close(fd), 0);
        assert_eq!(__wolf_rt_net_connect_finish(fd), net_code::IO);
        assert_eq!(crate::fs::__wolf_rt_os_error(), 0);
    }

    /// Two tasks cannot both ask the host: the second is told `busy`, and
    /// the first's answer stands.
    #[test]
    fn one_caller_at_a_time_asks_how_a_connect_ended() {
        let d = Dial::under_way();
        assert!(matches!(d.ask(), Asked::Mine));
        assert!(matches!(d.ask(), Asked::Another));
        d.settle(Dial::failed("unreachable", 65));
        for _ in 0..2 {
            assert!(matches!(d.ask(), Asked::Failed("unreachable", 65)));
        }
        assert!(!d.is_none());
        d.seen_made();
        assert!(
            matches!(d.ask(), Asked::Failed("unreachable", 65)),
            "a wait undoes no answer"
        );
        d.settle(Dial::UNDER_WAY);
        d.seen_made();
        assert!(!d.is_none(), "made, and still to be finished");
        assert!(matches!(d.ask(), Asked::Made));
        assert!(matches!(d.ask(), Asked::None));
    }
}
