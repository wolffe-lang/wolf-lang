//! The io reactor (`bcbae98`; kqueue port `7a77edd`; WSAPoll port wolf-lang#218) — one
//! lazy readiness set (epoll on linux, kqueue on macOS, a polled
//! socket list on windows) plus a timer wheel,
//! composing the task layer (s32 park/blocking-compensation, `b918bad` kill
//! teardown) with the net syscall floor (net.rs, the `dae8ea0` v0 tier).
//!
//! # The model (X6, at this campaign's depth)
//!
//! A task that must wait for io SUBMITS a wait — an fd interest, a
//! deadline, or both — and parks in a runtime-owned blocking point
//! until the reactor delivers the completion. The reactor is one
//! readiness set, made by [`start`] or, failing that, by the FIRST
//! submission, and one thread, made by the FIRST submission (a program
//! that performs no io carries no reactor thread, no epoll fd, no timer
//! state — the no_io test family holds it), multiplexing every pending
//! wait through one `epoll_wait`. Since wolf-lang#760 (wolf-lang#750,
//! `[os.net.reactor]`) a compiled program that names a parking net call
//! makes the set before `main` (`__wolf_rt_reactor_start`, from the
//! entry shim), so no park ever asks the host for a descriptor; since
//! wolf-lang#1396 the thread waits for the first park, so a program that
//! never parks is never two threads on its account. A refusal at either
//! point is an answer, never an assert: before `main` the program does
//! not start, at a park the call is `io`. v0's posture — each net
//! call kernel-blocked inside its own syscall, invisible to
//! cancellation and deadlines — becomes: the SYSCALL never blocks
//! (readiness is awaited first), the wait is a futex park the task
//! layer understands (compensation applies, kill teardown reaches it,
//! deadlines compose), and the kernel-side wait is centralized in the
//! reactor regardless of how many tasks are parked.
//!
//! Tasks still hold their threads while parked (no green
//! threads; blocking compensation keeps the pool's parallelism
//! whole). What the reactor changes is WHERE the wait happens and
//! what can end it: delivery, deadline, or teardown.
//!
//! # Timers (the `timer.fire` wheel)
//!
//! Deadlines ride a binary heap keyed by monotonic `Instant`; the
//! earliest pending deadline bounds `epoll_wait`'s sleep. A fired
//! deadline resolves its wait as [`IoWait::TimedOut`] and emits the
//! `timer.fire` seam kind — activated by `f0da6e6`'s timeout arms, and per
//! `[sched.stable]` this wheel inherits the name (same kind, second
//! producer). This is what makes the net tier's `timeout` row
//! REACHABLE: net.rs arms per-socket deadlines through [`wait_fd`]'s
//! net flavor.
//!
//! # Schedule points (spec/07, X12)
//!
//! Completion delivery is a decision: WHICH pending completion is
//! delivered next, and when. It routes through the one seam as the
//! `io.arrive` kind, appended to `[sched.point.set]` by this sprint
//! per `[sched.stable]`'s append rule (the net module's reserved
//! completion-arrival note, activated). `9c337ba`'s `--chaos`
//! delay/reorder injection and the simulated reactor plug in at this
//! seam; nothing in the runtime's io path resolves a wait without
//! passing through it.
//!
//! # The io effect-token story (runtime depth: zero)
//!
//! WIR threads io operations on an effect token; like region tokens
//! it is ERASED at codegen — ordering is carried by the calls the
//! code already issued. The reactor adds no runtime token state and
//! no reordering: a completion only resolves a wait the program
//! submitted, and delivery happens-before the waiter's return (the
//! completion edge, the io analogue of `[conc.mm.hb.chan]`). The
//! token story stays purely static.
//!
//! # Lanes, precisely
//!
//! The NATIVE runtime (this crate, linked into compiled programs)
//! routes net waits through this module — linux, macOS, and windows,
//! the task layer's gate (s28/s59/s60b). The CHECKED lane
//! (`wolf_mem::ubcheck`'s net tier) keeps its v0 blocking-syscall
//! path: the checked machine is single-stepping a program under a
//! deterministic budget and owes no scheduling; its io story joins
//! the simulated reactor in `9c337ba`, against this module's seam. Other
//! hosts keep v0 blocking net. Every port widens against this
//! interface, readiness adapted underneath — never the other way
//! around: kqueue crossed exactly that way at `7a77edd`, `WSAPoll` at wolf-lang#218,
//! and IOCP (completion-based, the async-fs and many-socket
//! rung) will too.
//!
//! # Cancellation
//!
//! [`wait_fd`] and [`sleep_until`] are cancellation points
//! (`[conc.cancel.points]`): a cancelled scope surfaces
//! [`IoWait::Cancelled`] as a value, and a KILLED proc's task
//! terminates at the wait by kill teardown (`[conc.proc.kill]`, no
//! further user code) — a Rust task by the unwind, a compiled one (wolf-lang#896,
//! wolf-lang#683) by the leave at the calling shim's exit
//! (`task::leave`), which until wolf-lang#896 answered the program the row. The net flavor is kill-only: the net row
//! vocabulary `{refused, timeout, closed, io}` has no cancellation
//! row — surfacing one is the native lowering's row-ABI work, still
//! an honest refusal there — so a merely-cancelled net wait keeps
//! waiting (v0's kernel-blocked posture, inherited), while kill
//! teardown now reaches it (strictly more responsive than v0).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::task::{SchedEvent, blocking, current_scope, kill_teardown_check, sched_point};

/// The raw io handle a wait is keyed on: a file descriptor on unix,
/// a `SOCKET` on windows (where descriptors and sockets are different
/// kinds of thing — the reactor only ever polls sockets there).
#[cfg(unix)]
pub type RawFd = std::os::fd::RawFd;
#[cfg(windows)]
pub type RawFd = std::os::windows::io::RawSocket;

/// The platform poller behind the reactor: one kernel readiness set,
/// one wake channel, one blocking wait. Everything above this seam —
/// the waiter table, the timer wheel, cancellation, the `io.arrive`
/// schedule point — is shared verbatim across platforms; this is the
/// WHOLE per-OS surface (the `bcbae98` module doc's promised kqueue seam,
/// cashed at `7a77edd`; the windows rung at wolf-lang#218).
///
/// - **linux**: epoll (oneshot interests) + an eventfd wake token.
/// - **macOS**: kqueue (`EV_ONESHOT` interests keyed on (fd, filter))
///   + an `EVFILT_USER` wake event (`EV_CLEAR` self-resets, so there
///     is nothing to drain).
/// - **windows**: `WSAPoll` over the armed list (rebuilt per wait —
///   there is no kernel set) + a self-connected loopback UDP socket as
///   the wake token. The measured v1 (the wolf-lang#218 decision, stated in
///   docs/platforms.md): the corpus's deadline and readiness rows are
///   a handful of sockets per program, where an O(n) rebuild per wake
///   is noise; IOCP — completion-based, the only route to async file
///   io and the many-socket scale story — is later work, behind this same
///   seam.
#[cfg(target_os = "linux")]
mod sys {
    use super::{Interest, RawFd};
    use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

    /// Reserved epoll user-data for the wake eventfd.
    const WAKE_TOKEN: u64 = u64::MAX;

    /// wolf-lang#803 (`[os.proc.fork]`): atomics, because a forked child closes the
    /// pair it inherited — an epoll set is shared across a fork, and the
    /// parent's registrations are in it — and makes its own.
    pub struct Poller {
        epfd: AtomicI32,
        wakefd: AtomicI32,
    }

    impl Poller {
        /// The set and its wake descriptor, or the host's refusal (wolf-lang#760,
        /// wolf-lang#750: a process at its descriptor limit is answered,
        /// never aborted). Nothing is left open on a refusal.
        pub fn new() -> std::io::Result<Poller> {
            // SAFETY: plain fd creation; result checked below.
            let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if epfd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // wolf-lang#779 (wolf-lang#778): the set is made before `main`, so it
            // must not sit on a standard descriptor the program was
            // started without (each descriptor moved off 0-2).
            let epfd = crate::stdfd::off_std(epfd)?;
            // SAFETY: plain fd creation; result checked below.
            let wakefd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            let wakefd = if wakefd < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                crate::stdfd::off_std(wakefd)
            };
            let wakefd = match wakefd {
                Ok(fd) => fd,
                Err(e) => {
                    // SAFETY: our own fresh descriptor, closed once.
                    unsafe { libc::close(epfd) };
                    return Err(e);
                }
            };
            let mut ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: WAKE_TOKEN,
            };
            // SAFETY: valid epfd/wakefd and a live event struct.
            let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wakefd, &mut ev) };
            if rc != 0 {
                let e = std::io::Error::last_os_error();
                // SAFETY: our own fresh descriptors, each closed once.
                unsafe {
                    libc::close(wakefd);
                    libc::close(epfd);
                }
                return Err(e);
            }
            Ok(Poller {
                epfd: AtomicI32::new(epfd),
                wakefd: AtomicI32::new(wakefd),
            })
        }

        /// wolf-lang#803: in a forked child, before anything else is opened — close
        /// this process's copies of the parent's set (its registrations are
        /// the parent's) and wake descriptor.
        pub fn close_inherited(&self) {
            for fd in [self.epfd.swap(-1, SeqCst), self.wakefd.swap(-1, SeqCst)] {
                if fd >= 0 {
                    // SAFETY: this process's copy; the parent's stays open.
                    unsafe { libc::close(fd) };
                }
            }
        }

        /// wolf-lang#803: the child's own set and wake descriptor, at its first wait.
        pub fn remake(&self) -> std::io::Result<()> {
            let fresh = Poller::new()?;
            self.epfd.store(fresh.epfd.load(SeqCst), SeqCst);
            self.wakefd.store(fresh.wakefd.load(SeqCst), SeqCst);
            Ok(())
        }

        /// wolf-lang#1248: the set's own descriptor, for a unit row's own
        /// kernel wait on a private poller (never the reactor thread's).
        #[cfg(test)]
        pub fn set_fd(&self) -> RawFd {
            self.epfd.load(SeqCst)
        }

        /// Arm an fd interest (oneshot) under `token`. `false` when
        /// the fd cannot be registered (forged/foreign).
        pub fn arm(&self, fd: RawFd, interest: Interest, token: u64) -> bool {
            let want = match interest {
                Interest::Read => libc::EPOLLIN,
                Interest::Write => libc::EPOLLOUT,
            };
            let mut ev = libc::epoll_event {
                events: (want | libc::EPOLLRDHUP | libc::EPOLLONESHOT) as u32,
                u64: token,
            };
            // SAFETY: valid epfd and a live event struct; fd is the
            // caller's open descriptor.
            let epfd = self.epfd.load(SeqCst);
            let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) };
            if rc == 0 {
                return true;
            }
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
                // A previous oneshot on this fd is still in the set
                // (resolution raced the DEL): re-arm in place. One
                // pending wait per fd at a time is the v1 contract.
                // SAFETY: as above.
                let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_MOD, fd, &mut ev) };
                return rc == 0;
            }
            false
        }

        /// Remove `fd` from the set (resolution cleanup; a raced or
        /// already-gone fd is fine — the set self-heals under oneshot).
        pub fn del(&self, fd: RawFd) {
            // SAFETY: valid epfd; DEL takes no event struct.
            unsafe {
                libc::epoll_ctl(
                    self.epfd.load(SeqCst),
                    libc::EPOLL_CTL_DEL,
                    fd,
                    std::ptr::null_mut(),
                )
            };
        }

        /// Kick the poller out of its wait.
        pub fn wake(&self) {
            let one: u64 = 1;
            // SAFETY: valid eventfd; 8-byte write is the contract.
            unsafe { libc::write(self.wakefd.load(SeqCst), (&raw const one).cast(), 8) };
        }

        /// Block up to `timeout_ms` (-1 = until an event); hand every
        /// delivered completion token to `deliver`.
        pub fn wait(&self, timeout_ms: i32, mut deliver: impl FnMut(u64)) {
            // SAFETY: zeroed epoll_event array is a valid buffer.
            let mut events: [libc::epoll_event; 64] = unsafe { std::mem::zeroed() };
            // SAFETY: valid epfd and a live, correctly-sized buffer.
            super::enter_kernel_wait();
            let n = unsafe {
                libc::epoll_wait(self.epfd.load(SeqCst), events.as_mut_ptr(), 64, timeout_ms)
            };
            super::leave_kernel_wait();
            #[cfg(test)]
            super::hook::at_work();
            if n < 0 {
                return; // EINTR: the caller loops.
            }
            for ev in &events[..n as usize] {
                if ev.u64 == WAKE_TOKEN {
                    // Drain the level-triggered eventfd.
                    let mut buf: u64 = 0;
                    // SAFETY: valid nonblocking eventfd; 8-byte read
                    // is the contract, EAGAIN ends the drain.
                    unsafe { libc::read(self.wakefd.load(SeqCst), (&raw mut buf).cast(), 8) };
                    continue;
                }
                deliver(ev.u64);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::{Interest, RawFd};
    use std::sync::atomic::{AtomicI32, Ordering::SeqCst};

    /// The `EVFILT_USER` wake event's ident (arbitrary; the user
    /// filter namespaces idents separately from fds).
    const WAKE_IDENT: usize = 0;

    /// wolf-lang#803 (`[os.proc.fork]`): an atomic, because a forked child makes its
    /// own queue — kqueue(2): a queue is not inherited by a child of
    /// `fork`.
    pub struct Poller {
        kq: AtomicI32,
    }

    impl Poller {
        /// The queue and its wake event, or the host's refusal (wolf-lang#760,
        /// wolf-lang#750). Nothing is left open on a refusal.
        pub fn new() -> std::io::Result<Poller> {
            // SAFETY: plain kqueue creation; result checked below.
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // wolf-lang#779 (wolf-lang#778): off a closed 0-2, as linux's set.
            let kq = crate::stdfd::off_std(kq)?;
            // The wake channel: an EV_CLEAR user event — triggering it
            // wakes the wait, retrieval auto-resets it (no drain).
            let ev = libc::kevent {
                ident: WAKE_IDENT,
                filter: libc::EVFILT_USER,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: valid kq and a live changelist of one.
            let rc = unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if rc != 0 {
                let e = std::io::Error::last_os_error();
                // SAFETY: our own fresh descriptor, closed once.
                unsafe { libc::close(kq) };
                return Err(e);
            }
            Ok(Poller {
                kq: AtomicI32::new(kq),
            })
        }

        /// wolf-lang#803: in a forked child, before anything else is opened — the
        /// parent's queue is not this process's (its number is closed here
        /// whatever the host left at it).
        pub fn close_inherited(&self) {
            let old = self.kq.swap(-1, SeqCst);
            if old >= 0 {
                // SAFETY: this process's number for the parent's queue.
                unsafe { libc::close(old) };
            }
        }

        /// wolf-lang#803: the child's own queue and wake event, at its first wait.
        pub fn remake(&self) -> std::io::Result<()> {
            let fresh = Poller::new()?;
            self.kq.store(fresh.kq.load(SeqCst), SeqCst);
            Ok(())
        }

        /// wolf-lang#1248: the queue's own descriptor, for a unit row's own
        /// kernel wait on a private poller (never the reactor thread's).
        #[cfg(test)]
        pub fn set_fd(&self) -> RawFd {
            self.kq.load(SeqCst)
        }

        /// Arm an fd interest (oneshot) under `token`. kqueue keys
        /// events on (ident, filter), and `EV_ADD` on an existing pair
        /// updates it in place — the epoll EEXIST re-arm dance does
        /// not arise. `EV_RECEIPT` returns the change's own result so
        /// a forged/foreign fd answers `false` here instead of
        /// surfacing later.
        pub fn arm(&self, fd: RawFd, interest: Interest, token: u64) -> bool {
            let filter = match interest {
                Interest::Read => libc::EVFILT_READ,
                Interest::Write => libc::EVFILT_WRITE,
            };
            let ev = libc::kevent {
                ident: fd as usize,
                filter,
                flags: libc::EV_ADD | libc::EV_ONESHOT | libc::EV_RECEIPT,
                fflags: 0,
                data: 0,
                udata: token as usize as *mut libc::c_void,
            };
            let mut out: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: valid kq, one-entry changelist, one-entry
            // receipt buffer.
            let rc = unsafe {
                libc::kevent(self.kq.load(SeqCst), &ev, 1, &mut out, 1, std::ptr::null())
            };
            rc == 1 && (out.flags & libc::EV_ERROR) != 0 && out.data == 0
        }

        /// Remove `fd`'s interests (both filters; ENOENT for the one
        /// not armed — or already delivered under EV_ONESHOT — is the
        /// self-healing no-op, exactly epoll's raced-DEL posture).
        pub fn del(&self, fd: RawFd) {
            for filter in [libc::EVFILT_READ, libc::EVFILT_WRITE] {
                let ev = libc::kevent {
                    ident: fd as usize,
                    filter,
                    flags: libc::EV_DELETE,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                // SAFETY: valid kq and a live changelist of one.
                unsafe {
                    libc::kevent(
                        self.kq.load(SeqCst),
                        &ev,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
            }
        }

        /// Kick the poller out of its wait (NOTE_TRIGGER on the user
        /// event).
        pub fn wake(&self) {
            let ev = libc::kevent {
                ident: WAKE_IDENT,
                filter: libc::EVFILT_USER,
                flags: 0,
                fflags: libc::NOTE_TRIGGER,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: valid kq and a live changelist of one.
            unsafe {
                libc::kevent(
                    self.kq.load(SeqCst),
                    &ev,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
        }

        /// Block up to `timeout_ms` (-1 = until an event); hand every
        /// delivered completion token to `deliver`.
        pub fn wait(&self, timeout_ms: i32, mut deliver: impl FnMut(u64)) {
            // SAFETY: zeroed kevent array is a valid receive buffer.
            let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
            let ts;
            let tsp = if timeout_ms < 0 {
                std::ptr::null()
            } else {
                ts = libc::timespec {
                    tv_sec: (timeout_ms / 1000) as libc::time_t,
                    tv_nsec: i64::from(timeout_ms % 1000) * 1_000_000,
                };
                &ts as *const libc::timespec
            };
            // SAFETY: valid kq and a live, correctly-sized buffer.
            super::enter_kernel_wait();
            let n = unsafe {
                libc::kevent(
                    self.kq.load(SeqCst),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    64,
                    tsp,
                )
            };
            super::leave_kernel_wait();
            #[cfg(test)]
            super::hook::at_work();
            if n < 0 {
                return; // EINTR: the caller loops.
            }
            for ev in &events[..n as usize] {
                if ev.filter == libc::EVFILT_USER {
                    continue; // the wake event; EV_CLEAR already reset it
                }
                deliver(ev.udata as usize as u64);
            }
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::{Interest, RawFd};
    use std::net::UdpSocket;
    use std::os::windows::io::AsRawSocket as _;
    use std::sync::Mutex;

    /// `WSAPOLLFD`.
    #[repr(C)]
    struct PollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }

    const POLLRDNORM: i16 = 0x0100;
    const POLLWRNORM: i16 = 0x0010;

    // Declared directly (no `windows-sys` in the runtime);
    // ws2_32 is on every wolf link line.
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
    }

    struct Armed {
        fd: RawFd,
        interest: Interest,
        token: u64,
    }

    pub struct Poller {
        /// The wake channel: a loopback UDP socket connected to
        /// itself — one datagram kicks `WSAPoll`, and the drain is a
        /// nonblocking `recv` loop.
        wake: UdpSocket,
        /// The armed interests — the "readiness set", ours to keep
        /// because `WSAPoll` has none.
        armed: Mutex<Vec<Armed>>,
    }

    impl Poller {
        /// The wake socket, or the host's refusal (wolf-lang#760,
        /// wolf-lang#750); a refused step drops what was made.
        pub fn new() -> std::io::Result<Poller> {
            let wake = UdpSocket::bind("127.0.0.1:0")?;
            let me = wake.local_addr()?;
            wake.connect(me)?;
            wake.set_nonblocking(true)?;
            Ok(Poller {
                wake,
                armed: Mutex::new(Vec::new()),
            })
        }

        /// Arm a socket interest (oneshot: delivery removes it) under
        /// `token`. One pending wait per socket at a time is the v1
        /// contract — a re-arm replaces in place, the epoll EEXIST
        /// dance's twin. Never `false`: a handle that is not a socket
        /// answers `POLLNVAL` at the wait, which delivers it so the
        /// caller's own syscall surfaces the real row.
        ///
        /// The set is ours, not the kernel's, so arming must KICK the
        /// poller: a reactor thread already asleep in `WSAPoll` over
        /// the previous array would never see the new socket (the
        /// wolf-lang#218 round-1 hang — `net/byte_roundtrip.lu`'s first accept
        /// parked forever). epoll/kqueue see a registration through
        /// the kernel set; here the wake datagram is the registration
        /// edge. The datagram outlives the race with a poller between
        /// its snapshot and its wait (it stays queued on the socket).
        pub fn arm(&self, fd: RawFd, interest: Interest, token: u64) -> bool {
            {
                let mut a = self.armed.lock().unwrap();
                a.retain(|e| e.fd != fd);
                a.push(Armed {
                    fd,
                    interest,
                    token,
                });
            }
            self.wake();
            true
        }

        /// Remove `fd`'s interest (resolution cleanup; an already-
        /// delivered or never-armed fd is the self-healing no-op).
        pub fn del(&self, fd: RawFd) {
            self.armed.lock().unwrap().retain(|e| e.fd != fd);
        }

        /// Kick the poller out of its wait.
        pub fn wake(&self) {
            let _ = self.wake.send(&[1u8]);
        }

        /// Block up to `timeout_ms` (-1 = until an event); hand every
        /// delivered completion token to `deliver`.
        pub fn wait(&self, timeout_ms: i32, mut deliver: impl FnMut(u64)) {
            let mut fds = vec![PollFd {
                fd: self.wake.as_raw_socket() as usize,
                events: POLLRDNORM,
                revents: 0,
            }];
            let tokens: Vec<u64> = {
                let a = self.armed.lock().unwrap();
                for e in a.iter() {
                    fds.push(PollFd {
                        fd: e.fd as usize,
                        events: match e.interest {
                            Interest::Read => POLLRDNORM,
                            Interest::Write => POLLWRNORM,
                        },
                        revents: 0,
                    });
                }
                a.iter().map(|e| e.token).collect()
            };
            // SAFETY: a live, correctly-sized WSAPOLLFD array.
            let n = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) };
            if n < 0 {
                // SOCKET_ERROR: something armed is not a socket the
                // poll can take at all. Deliver everything armed so
                // each caller's own syscall surfaces its real row (a
                // bad handle is a row, never a hang) — and never spin
                // on the same set.
                let all: Vec<u64> = self
                    .armed
                    .lock()
                    .unwrap()
                    .drain(..)
                    .map(|e| e.token)
                    .collect();
                for t in all {
                    deliver(t);
                }
                return;
            }
            if fds[0].revents != 0 {
                // Drain the wake datagrams.
                let mut buf = [0u8; 16];
                while self.wake.recv(&mut buf).is_ok() {}
            }
            for (pf, token) in fds[1..].iter().zip(tokens) {
                if pf.revents != 0 {
                    // Ready, hung up, errored, or not a socket — every
                    // one of them means "the syscall will not block".
                    self.armed.lock().unwrap().retain(|e| e.token != token);
                    deliver(token);
                }
            }
        }
    }
}

/// What a submitted wait is interested in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interest {
    /// Readable (data, a pending connection, EOF, or an error).
    Read,
    /// Writable (send space, or a connect's resolution).
    Write,
}

/// How a submitted wait resolved. Exactly once, always one of these
/// — no completion is ever dropped on the floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoWait {
    /// The fd interest is ready; the following syscall will not
    /// block (it surfaces data, EOF, or the real error itself).
    Ready,
    /// The deadline fired first (`timer.fire`).
    TimedOut,
    /// Cancellation surfaced at the blocking point
    /// (`[conc.cancel.points]`; on a killed proc's unwindable frame
    /// the task terminates instead — callers never see this then).
    Cancelled,
    /// The reactor could not be made: the host refused a descriptor for
    /// the readiness set, or the reactor's thread (wolf-lang#760,
    /// wolf-lang#750). Carries the host's number (0 when it gave none).
    /// Nothing waited; the next wait asks again. A compiled program
    /// that names a parking call makes the set before `main`
    /// ([`start`]), so it meets the descriptor case only through a
    /// caller of this module that did not; the thread is made at the
    /// first wait (wolf-lang#1396), so a host that refuses it answers
    /// that wait here.
    Unavailable(i32),
}

/// One parked waiter's completion cell.
struct WaitCell {
    st: Mutex<Option<IoWait>>,
    cv: Condvar,
}

impl WaitCell {
    fn new() -> WaitCell {
        WaitCell {
            st: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    /// Resolve the wait (first writer wins; exactly-once).
    fn complete(&self, out: IoWait) {
        let mut g = self.st.lock().unwrap();
        if g.is_none() {
            *g = Some(out);
            self.cv.notify_all();
        }
    }
}

impl crate::task::Wake for WaitCell {
    fn wake(&self) {
        let _g = self.st.lock().unwrap();
        self.cv.notify_all();
    }
}

/// One pending wait in the reactor's table.
struct Waiter {
    cell: Arc<WaitCell>,
    /// The registered fd, if this wait has an fd interest — removed
    /// from the readiness set by whoever resolves the wait, while the
    /// wait still owns that number's registration ([`State::owners`]).
    fd: Option<RawFd>,
}

struct State {
    /// Pending waits by submission token. Removing a token from this
    /// map is CLAIMING the wait: exactly one resolver wins.
    waiters: HashMap<u64, Waiter>,
    /// Deadlines (earliest first). Entries whose token is no longer
    /// pending are stale and skipped lazily.
    timers: BinaryHeap<Reverse<(Instant, u64)>>,
    /// wolf-lang#1248: the wait each armed descriptor NUMBER's registration
    /// belongs to — the last wait that armed it. A registration is keyed on
    /// the number, and a close drops it with no event, so after a close the
    /// number can be another file's and armed again by another wait while
    /// the first is still pending (its deadline, a cancellation, or a
    /// readiness delivered just before the close resolves it later). Only
    /// the owner's resolution removes the registration; any other would
    /// remove the newer wait's, which would then never hear its readiness.
    owners: HashMap<RawFd, u64>,
}

struct Reactor {
    sys: sys::Poller,
    next_token: AtomicU64,
    state: Mutex<State>,
}

static REACTOR: OnceLock<Reactor> = OnceLock::new();
/// The reactor thread is running (set once, after a spawn the host
/// accepted; wolf-lang#803: cleared in a forked child, which makes its own).
static RUNNING: AtomicBool = AtomicBool::new(false);
/// wolf-lang#803 (`[os.proc.fork]`): the reactor thread's life as the
/// fork reads it — the hub's drain thread's states: not made; starting;
/// at its loop, working; in its kernel wait, holding nothing; claimed
/// there by a fork — and its handle for the fork's unpark.
static THREAD_STATE: AtomicU8 = AtomicU8::new(THREAD_NONE);
const THREAD_NONE: u8 = 0;
const THREAD_STARTING: u8 = 1;
const THREAD_LOOPING: u8 = 2;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const THREAD_WAITING: u8 = 3;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const THREAD_HELD: u8 = 4;
static THREAD: Mutex<Option<std::thread::Thread>> = Mutex::new(None);
/// wolf-lang#803: a forked child closed the set it inherited; its first wait makes
/// its own ([`reactor`]).
#[cfg(any(target_os = "linux", target_os = "macos"))]
static REMAKE: AtomicBool = AtomicBool::new(false);

/// wolf-lang#803: the reactor thread into its kernel wait (the poller's
/// `epoll_wait` or `kevent`), where a fork may claim it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn enter_kernel_wait() {
    THREAD_STATE.store(THREAD_WAITING, SeqCst);
}

/// wolf-lang#803: back from the kernel's wait — on, unless a fork claimed the
/// thread there; then parked, holding nothing, until the fork releases it.
/// wolf-lang#1053 (wolf-lang#1022): the claim's own answer decides, never a second
/// look — the hub's drain thread's rule (`signal.rs`, `back_from_poll`).
/// Until wolf-lang#1053 a release landing between a failed claim and the second look
/// sent the thread to work with the state still saying "in its wait", and
/// the next fork's hold would claim it there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn leave_kernel_wait() {
    loop {
        match THREAD_STATE.compare_exchange(THREAD_WAITING, THREAD_LOOPING, SeqCst, SeqCst) {
            Ok(_) => return,
            // A fork holds the thread: park, then claim again (a release
            // before the park leaves its unpark, so the park returns at once).
            Err(THREAD_HELD) => {
                #[cfg(test)]
                hook::after_failed_claim();
                std::thread::park();
            }
            // No fork's state: only this thread moves it otherwise.
            Err(_) => return,
        }
    }
}

/// wolf-lang#1053 (wolf-lang#1022): the unit rows' stops in the reactor thread's
/// hold protocol, compiled into no runtime a program links — the twin of
/// the hub's `sys::hook`. Armed, the thread's next failed claim (a fork
/// held it as it came back from its kernel wait) stops in the gap, and its
/// next way to work (past the hold) stops there, recording the state a
/// fork reads; each waits for the row's go, once.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) mod hook {
    use super::{THREAD_HELD, THREAD_LOOPING, THREAD_STATE, THREAD_WAITING};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};

    pub const HELD: u8 = THREAD_HELD;
    pub const LOOPING: u8 = THREAD_LOOPING;
    pub const WAITING: u8 = THREAD_WAITING;
    pub static GAP_ARMED: AtomicBool = AtomicBool::new(false);
    pub static IN_GAP: AtomicBool = AtomicBool::new(false);
    pub static GAP_GO: AtomicBool = AtomicBool::new(false);
    pub static WORK_ARMED: AtomicBool = AtomicBool::new(false);
    pub static AT_WORK: AtomicBool = AtomicBool::new(false);
    pub static WORK_GO: AtomicBool = AtomicBool::new(false);
    pub static WORK_STATE: AtomicU8 = AtomicU8::new(0);

    fn until(go: &AtomicBool) {
        while !go.load(SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    pub fn thread_state() -> u8 {
        THREAD_STATE.load(SeqCst)
    }

    pub(super) fn after_failed_claim() {
        if GAP_ARMED.swap(false, SeqCst) {
            IN_GAP.store(true, SeqCst);
            until(&GAP_GO);
        }
    }

    pub(super) fn at_work() {
        if WORK_ARMED.swap(false, SeqCst) {
            WORK_STATE.store(THREAD_STATE.load(SeqCst), SeqCst);
            AT_WORK.store(true, SeqCst);
            until(&WORK_GO);
        }
    }
}
/// Serializes the making: two first waits make one set and one thread.
static MAKING: Mutex<()> = Mutex::new(());

/// True once the reactor is up — its set made and its thread running —
/// the no_io test family's probe (stays false for a program that
/// performs no io).
pub fn initialized() -> bool {
    RUNNING.load(SeqCst)
}

/// True once the readiness set is made — by [`start`] or a wait — and,
/// in a forked child, made again (wolf-lang#1396: the set can stand
/// without its thread, which the first wait makes).
pub fn set_made() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if REMAKE.load(SeqCst) {
        return false;
    }
    REACTOR.get().is_some()
}

/// The readiness set — the platform poller (epoll or kqueue) with its
/// wake channel — made if it is not, or made again in a forked child;
/// `MAKING` held by the caller. Never asserts (wolf-lang#760,
/// wolf-lang#750): the host's refusal is the answer.
fn make_set() -> std::io::Result<&'static Reactor> {
    match REACTOR.get() {
        Some(r) => {
            // wolf-lang#803 (`[os.proc.fork]`): a forked child's own set, at its
            // first wait.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if REMAKE.load(SeqCst) {
                r.sys.remake()?;
                REMAKE.store(false, SeqCst);
            }
            Ok(r)
        }
        None => {
            let sys = sys::Poller::new()?;
            Ok(REACTOR.get_or_init(move || Reactor::new(sys)))
        }
    }
}

/// The reactor for a wait: its set ([`make_set`]) and its one thread, each
/// made if it is not yet — or the host's refusal. Never asserts
/// (wolf-lang#760, wolf-lang#750: until then a refused `epoll_create1`
/// was a panic in a function that cannot unwind, so a process at its
/// descriptor limit ended at its first park). The thread is made here, at
/// the first wait, and nowhere else (wolf-lang#1396: until then [`start`]
/// made it before `main` with the set, so every program that named a
/// parking call was two threads from its first instruction): a refused
/// thread is that wait's `Unavailable`, the set kept, and the next wait
/// asks again. A refusal leaves nothing half-made that a later call
/// cannot finish.
fn reactor() -> std::io::Result<&'static Reactor> {
    if RUNNING.load(SeqCst)
        && let Some(r) = REACTOR.get()
    {
        return Ok(r);
    }
    let _making = MAKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let r = make_set()?;
    if !RUNNING.load(SeqCst) {
        THREAD_STATE.store(THREAD_STARTING, SeqCst);
        if let Err(e) = std::thread::Builder::new()
            .name("wolf-reactor".into())
            .spawn(move || {
                crate::task::enter_runtime_thread();
                #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                crate::helper_rows::plant("wolf-reactor");
                reactor_main(r)
            })
        {
            THREAD_STATE.store(THREAD_NONE, SeqCst);
            return Err(e);
        }
        RUNNING.store(true, SeqCst);
    }
    Ok(r)
}

// ---- the fork (wolf-lang#803, `[os.proc.fork]`) ------------------------

/// wolf-lang#803: claim the reactor thread for a fork where it holds nothing — in
/// its kernel wait — waiting out a start or a moment of work (each bounded:
/// no wait is pending, since no task is live) first; nothing where there is
/// no thread. The thread is not woken.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fork_hold() {
    let mut round = 0;
    loop {
        match THREAD_STATE.load(SeqCst) {
            THREAD_STARTING | THREAD_LOOPING => crate::task::backoff(&mut round),
            THREAD_WAITING => {
                if THREAD_STATE
                    .compare_exchange(THREAD_WAITING, THREAD_HELD, SeqCst, SeqCst)
                    .is_ok()
                {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// wolf-lang#803: the parent's side after the fork — the claim ends, and a thread
/// that came back from its wait meanwhile is unparked.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fork_release() {
    if THREAD_STATE
        .compare_exchange(THREAD_HELD, THREAD_WAITING, SeqCst, SeqCst)
        .is_ok()
        && let Some(t) = THREAD.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
    {
        t.unpark();
    }
}

/// wolf-lang#803: the child's readiness set — the inherited descriptors closed
/// (linux shares an epoll set across a fork and its registrations are the
/// parent's; macOS hands a child no kqueue at all), with signals still
/// blocked, before anything else is opened. No wait is pending (no task was
/// live), so the table is empty. The child's own set and thread are made at
/// its first wait ([`reactor`]); a host refusal there is the wait's `io`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fork_child() {
    let Some(r) = REACTOR.get() else {
        return;
    };
    RUNNING.store(false, SeqCst);
    THREAD_STATE.store(THREAD_NONE, SeqCst);
    *THREAD.lock().unwrap_or_else(|p| p.into_inner()) = None;
    {
        let mut st = r.state.lock().unwrap_or_else(|p| p.into_inner());
        st.waiters.clear();
        st.timers.clear();
        st.owners.clear();
    }
    r.sys.close_inherited();
    REMAKE.store(true, SeqCst);
}

/// Make the readiness set now rather than at the first wait
/// (wolf-lang#760, wolf-lang#750, `[os.net.reactor]`): the host's
/// refusal, if any, is the caller's to report. The set only: the
/// reactor's thread is made by the first wait (wolf-lang#1396), so a
/// program that never parks never has it. Idempotent.
pub fn start() -> std::io::Result<()> {
    let _making = MAKING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    make_set().map(|_| ())
}

impl Reactor {
    /// A reactor over `sys` with no wait pending.
    fn new(sys: sys::Poller) -> Reactor {
        Reactor {
            sys,
            next_token: AtomicU64::new(0),
            state: Mutex::new(State {
                waiters: HashMap::new(),
                timers: BinaryHeap::new(),
                owners: HashMap::new(),
            }),
        }
    }

    /// Enter one wait under `token`: its waiter, its deadline, and its fd
    /// interest armed. Waiter first, THEN arm: a completion arriving
    /// before the waiter is visible would be dropped (lost wakeup); the
    /// reactor thread's delivery waits on the lock until both are made.
    /// wolf-lang#1248: armed under the state lock, with the number's
    /// ownership, as [`Reactor::claim`] removes under it, so no resolution
    /// lands between this wait's arming and its ownership. `false` when
    /// the fd cannot be registered (forged/foreign): the wait is withdrawn
    /// again, and the caller resolves it as Ready so the following syscall
    /// surfaces the real error row itself.
    fn enter(
        &self,
        token: u64,
        cell: Arc<WaitCell>,
        fd: Option<(RawFd, Interest)>,
        deadline: Option<Instant>,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        st.waiters.insert(
            token,
            Waiter {
                cell,
                fd: fd.map(|(f, _)| f),
            },
        );
        if let Some(d) = deadline {
            st.timers.push(Reverse((d, token)));
        }
        let Some((raw, interest)) = fd else {
            return true;
        };
        if self.arm(raw, interest, token) {
            st.owners.insert(raw, token);
            true
        } else {
            st.waiters.remove(&token);
            false
        }
    }

    /// CLAIM `token`'s wait — the one step every resolver takes
    /// (readiness, a due timer, a cancellation): the waiter leaves the
    /// table, so exactly one resolver wins, and its fd interest leaves the
    /// readiness set while the number's registration is still its own
    /// (wolf-lang#1248, [`State::owners`]): a newer wait's registration of
    /// a reused number is left alone. The check and the removal are one
    /// step under the state lock, as the arming is in [`Reactor::enter`].
    /// `None` when another resolver claimed it first.
    fn claim(&self, token: u64) -> Option<Arc<WaitCell>> {
        let mut st = self.state.lock().unwrap();
        let w = st.waiters.remove(&token)?;
        if let Some(fd) = w.fd
            && st.owners.get(&fd) == Some(&token)
        {
            st.owners.remove(&fd);
            self.del(fd);
        }
        Some(w.cell)
    }

    /// Arm an fd interest (oneshot) under `token`. `false` when the
    /// fd cannot be registered (forged/foreign) — the caller resolves
    /// the wait as Ready so the following syscall surfaces the real
    /// error row itself. The registration mechanics are the platform
    /// poller's ([`sys::Poller::arm`]).
    fn arm(&self, fd: RawFd, interest: Interest, token: u64) -> bool {
        self.sys.arm(fd, interest, token)
    }

    /// Remove `fd` from the readiness set (resolution cleanup; a
    /// raced or already-gone fd is fine — the set is self-healing
    /// under oneshot).
    fn del(&self, fd: RawFd) {
        self.sys.del(fd);
    }

    /// Kick the reactor thread out of its kernel wait (a new earliest
    /// deadline needs a shorter sleep).
    fn wake(&self) {
        self.sys.wake();
    }

    /// Milliseconds until the earliest LIVE deadline (stale timer
    /// entries pruned), or -1 for "sleep until an event".
    fn next_timeout_ms(&self) -> i32 {
        let mut st = self.state.lock().unwrap();
        while let Some(&Reverse((d, t))) = st.timers.peek() {
            if st.waiters.contains_key(&t) {
                let ms = d.saturating_duration_since(Instant::now()).as_millis();
                // Round up: never spin hot beneath a deadline.
                return i32::try_from(ms.saturating_add(1)).unwrap_or(i32::MAX);
            }
            st.timers.pop();
        }
        -1
    }

    /// Fire every due timer: claim the wait, emit `timer.fire`,
    /// resolve as TimedOut.
    fn fire_due_timers(&self) {
        loop {
            let token = {
                let mut st = self.state.lock().unwrap();
                let due = matches!(st.timers.peek(), Some(&Reverse((d, _))) if d <= Instant::now());
                if !due {
                    return;
                }
                let Reverse((_, token)) = st.timers.pop().expect("peeked above");
                token
            };
            if let Some(cell) = self.claim(token) {
                sched_point(SchedEvent::TimerFire);
                cell.complete(IoWait::TimedOut);
            }
        }
    }
}

/// The reactor thread: one kernel-wait loop (`epoll_wait` /
/// `kevent`, behind [`sys::Poller::wait`]) delivering completions and
/// firing timers. Lives for the process once io has happened (idle
/// cost: one thread asleep in the kernel, zero when no io ever
/// happens — the lazy contract).
fn reactor_main(r: &'static Reactor) {
    *THREAD.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::thread::current());
    THREAD_STATE.store(THREAD_LOOPING, SeqCst);
    loop {
        let timeout = r.next_timeout_ms();
        r.sys.wait(timeout, |token| {
            // Claim the wait; a missing token is a stale oneshot
            // whose waiter already resolved (cancel/timeout race) —
            // dropped, correctly.
            if let Some(cell) = r.claim(token) {
                // The completion-arrival decision (spec/07
                // `io.arrive`): delivery order and timing route
                // through the one seam.
                sched_point(SchedEvent::IoArrive { token });
                cell.complete(IoWait::Ready);
            }
        });
        r.fire_due_timers();
    }
}

/// Park until the cell resolves; observe cancellation/kill while
/// parked. The completion's notify ends the wait, and so does a
/// cancellation anywhere in the process, through the parked registry
/// (wolf-lang#716, wolf-lang#713: until then every parked wait woke each 5 ms to
/// poll, ~200 wakeups a second per parked task). A wait with no scope
/// cannot be cancelled and registers nothing; the det domain keeps the
/// 5 ms poll its scheduler is driven by.
fn wait_on(cell: &Arc<WaitCell>, token: u64, r: &'static Reactor, cancellable: bool) -> IoWait {
    let scope = current_scope();
    let poll = crate::task::det_in_domain();
    let _parked = (scope.is_some() && !poll).then(|| crate::task::park_on(&**cell));
    loop {
        {
            let mut g = cell.st.lock().unwrap();
            loop {
                if let Some(out) = *g {
                    return out;
                }
                let stop = scope
                    .as_ref()
                    .is_some_and(|s| (cancellable && s.is_cancelled()) || s.is_killed());
                if stop {
                    break;
                }
                g = if poll {
                    cell.cv.wait_timeout(g, Duration::from_millis(5)).unwrap().0
                } else {
                    cell.cv.wait(g).unwrap()
                };
            }
        }
        // Cancellation (or kill) requested: try to CLAIM the wait.
        // Losing the claim means delivery is in flight — loop; the
        // cell resolves shortly (exactly-once either way).
        if r.claim(token).is_some() {
            sched_point(SchedEvent::CancelCheck {
                scope: scope.as_ref().map_or(0, |s| s.id()),
                cancelled: true,
            });
            cell.complete(IoWait::Cancelled);
        }
    }
}

/// Submit one wait: an fd interest, a deadline, or both.
fn submit(fd: Option<(RawFd, Interest)>, deadline: Option<Instant>, cancellable: bool) -> IoWait {
    debug_assert!(
        fd.is_some() || deadline.is_some(),
        "a wait needs an fd interest or a deadline"
    );
    let r = match reactor() {
        Ok(r) => r,
        Err(e) => return IoWait::Unavailable(e.raw_os_error().unwrap_or(0)),
    };
    let token = r.next_token.fetch_add(1, SeqCst);
    let cell = Arc::new(WaitCell::new());
    if !r.enter(token, cell.clone(), fd, deadline) {
        // Unregistrable fd: resolve as Ready so the caller's syscall
        // surfaces the real error itself (a bad handle is a row,
        // never a hang).
        cell.complete(IoWait::Ready);
    }
    if deadline.is_some() {
        // A new deadline may be earlier than the reactor's current
        // sleep bound.
        r.wake();
    }
    let out = blocking(|| wait_on(&cell, token, r, cancellable));
    if out == IoWait::Cancelled
        && let Some(s) = current_scope()
    {
        // A killed proc's task terminates here ([conc.proc.kill]);
        // merely-cancelled (cancellable) waits return the value.
        kill_teardown_check(&s);
    }
    out
}

/// Wait until `fd` is ready for `interest`, the deadline fires, or
/// cancellation surfaces. A cancellation point and a schedule point.
pub fn wait_fd(fd: RawFd, interest: Interest, deadline: Option<Instant>) -> IoWait {
    submit(Some((fd, interest)), deadline, true)
}

/// The net tier's flavor (kill-only; see the module doc's
/// cancellation section): plain cancellation keeps waiting — the row
/// vocabulary has no cancellation row yet — while kill teardown
/// terminates the task at the wait. [`IoWait::Cancelled`] escapes
/// only on a non-unwindable (C/main) frame of a killed proc.
pub(crate) fn wait_fd_net(fd: RawFd, interest: Interest, deadline: Option<Instant>) -> IoWait {
    submit(Some((fd, interest)), deadline, false)
}

/// Park until `deadline` (the timer wheel alone): [`IoWait::TimedOut`]
/// when it fires — `timer.fire` — or [`IoWait::Cancelled`]. A
/// cancellation point.
pub fn sleep_until(deadline: Instant) -> IoWait {
    submit(None, Some(deadline), true)
}

// ---- reactor litmuses ----------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{ExitReason, scope, test_hook};
    use std::sync::atomic::AtomicUsize;

    /// Serialize hook-observing tests and collect every seam event;
    /// the hook clears when the guard drops.
    struct HookGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            test_hook::set_test_hook(None);
        }
    }

    fn hook_serial() -> (HookGuard, Arc<Mutex<Vec<SchedEvent>>>) {
        let serial = test_hook::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let events: Arc<Mutex<Vec<SchedEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        test_hook::set_test_hook(Some(Box::new(move |ev| {
            sink.lock().unwrap().push(*ev);
        })));
        (HookGuard(serial), events)
    }

    /// A pipe pair for readiness tests (raw, closed on drop).
    #[cfg(unix)]
    struct Pipe {
        r: RawFd,
        w: RawFd,
    }

    /// The windows twin: a TCP loopback pair — the reactor polls
    /// sockets there, so the readiness tests feed one. `r` is the
    /// accepted end's raw socket; the streams close on drop.
    #[cfg(windows)]
    struct Pipe {
        r: RawFd,
        w: std::net::TcpStream,
        _accepted: std::net::TcpStream,
    }

    #[cfg(windows)]
    impl Pipe {
        fn new() -> Pipe {
            use std::os::windows::io::AsRawSocket as _;
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let w = std::net::TcpStream::connect(l.local_addr().unwrap()).expect("connect");
            let (accepted, _) = l.accept().expect("accept");
            Pipe {
                r: accepted.as_raw_socket(),
                w,
                _accepted: accepted,
            }
        }

        fn feed(&self, byte: u8) {
            use std::io::Write as _;
            (&self.w).write_all(&[byte]).expect("feed");
        }
    }

    #[cfg(unix)]
    impl Pipe {
        fn new() -> Pipe {
            let mut fds = [0i32; 2];
            // SAFETY: plain pipe creation; checked below. Linux gets
            // the atomic-CLOEXEC pipe2; macOS has no pipe2, so it is
            // `pipe` + two `fcntl(F_SETFD, FD_CLOEXEC)`, signal.rs's
            // precedent. wolf-lang#240: a test pipe DOES outlive an exec now —
            // `os::tests` spawns children and witnesses that a child
            // holds exactly the descriptors it was handed
            // (`[os.proc.inherit]`), which a non-CLOEXEC pipe read end
            // sitting at the next free number would falsify. Every
            // descriptor this binary opens keeps the runtime's own
            // posture.
            #[cfg(target_os = "linux")]
            let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
            #[cfg(not(target_os = "linux"))]
            let rc = unsafe {
                let rc = libc::pipe(fds.as_mut_ptr());
                if rc == 0 {
                    libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                    libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
                }
                rc
            };
            assert_eq!(rc, 0, "pipe failed");
            Pipe {
                r: fds[0],
                w: fds[1],
            }
        }

        fn feed(&self, byte: u8) {
            // SAFETY: valid write end; 1-byte write.
            let n = unsafe { libc::write(self.w, (&raw const byte).cast(), 1) };
            assert_eq!(n, 1);
        }
    }

    #[cfg(unix)]
    impl Drop for Pipe {
        fn drop(&mut self) {
            // SAFETY: our own fds, closed once.
            unsafe {
                libc::close(self.r);
                libc::close(self.w);
            }
        }
    }

    /// Readiness completes a parked wait, and the completion arrival
    /// is the `io.arrive` seam kind (spec/07's appended point).
    #[test]
    fn readiness_completes_wait_and_emits_io_arrive() {
        let (_serial, events) = hook_serial();
        let p = Pipe::new();
        let done = Arc::new(AtomicUsize::new(0));
        let d2 = done.clone();
        let rfd = p.r;
        let r = scope("io-ready", |s| {
            s.spawn("waiter", move |_| {
                assert_eq!(wait_fd(rfd, Interest::Read, None), IoWait::Ready);
                d2.fetch_add(1, SeqCst);
                ExitReason::Normal
            });
            std::thread::sleep(Duration::from_millis(30));
            p.feed(7);
        });
        assert!(r.is_ok());
        assert_eq!(done.load(SeqCst), 1);
        let seen = events.lock().unwrap();
        assert!(
            seen.iter()
                .any(|e| matches!(e, SchedEvent::IoArrive { .. })),
            "no io.arrive event: {seen:?}"
        );
    }

    /// A deadline on a never-ready fd fires `timer.fire` and resolves
    /// TimedOut; the fd stays usable for a fresh wait afterwards
    /// (oneshot cleanup is real).
    #[test]
    fn deadline_fires_on_never_ready_fd() {
        let (_serial, events) = hook_serial();
        let p = Pipe::new();
        let t0 = Instant::now();
        assert_eq!(
            wait_fd(p.r, Interest::Read, Some(t0 + Duration::from_millis(40))),
            IoWait::TimedOut
        );
        assert!(t0.elapsed() >= Duration::from_millis(40));
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, SchedEvent::TimerFire)),
            "no timer.fire event"
        );
        // Re-wait after data: Ready (the epoll entry was cleaned up).
        p.feed(1);
        assert_eq!(
            wait_fd(
                p.r,
                Interest::Read,
                Some(Instant::now() + Duration::from_secs(5))
            ),
            IoWait::Ready
        );
    }

    /// Timer ordering: completions deliver in deadline order (the
    /// wheel is a real ordered wheel, not a poll race) — stable under
    /// any schedule seed, since timer order is clock-driven, never
    /// PRNG-driven (the spec/07 stability posture where sched-ev/1
    /// reaches today).
    #[test]
    fn timers_fire_in_deadline_order() {
        let woke: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let (w1, w2) = (woke.clone(), woke.clone());
        let r = scope("timer-order", |s| {
            // Spawned longest-first so schedule order and deadline
            // order disagree.
            s.spawn("long", move |_| {
                assert_eq!(
                    sleep_until(Instant::now() + Duration::from_millis(120)),
                    IoWait::TimedOut
                );
                w1.lock().unwrap().push("long");
                ExitReason::Normal
            });
            s.spawn("short", move |_| {
                assert_eq!(
                    sleep_until(Instant::now() + Duration::from_millis(30)),
                    IoWait::TimedOut
                );
                w2.lock().unwrap().push("short");
                ExitReason::Normal
            });
        });
        assert!(r.is_ok());
        assert_eq!(*woke.lock().unwrap(), vec!["short", "long"]);
    }

    /// One reactor thread serves many parked waiters (completion
    /// ROUTING, the X6 shape: pending completions are cheap; tasks
    /// exist because we spawned them, not because the reactor needs
    /// them).
    #[test]
    fn many_waiters_one_reactor() {
        const N: usize = 8;
        let pipes: Vec<Pipe> = (0..N).map(|_| Pipe::new()).collect();
        let done = Arc::new(AtomicUsize::new(0));
        let r = scope("fan-in", |s| {
            for (i, p) in pipes.iter().enumerate() {
                let rfd = p.r;
                let done = done.clone();
                s.spawn(&format!("w{i}"), move |_| {
                    assert_eq!(wait_fd(rfd, Interest::Read, None), IoWait::Ready);
                    done.fetch_add(1, SeqCst);
                    ExitReason::Normal
                });
            }
            std::thread::sleep(Duration::from_millis(30));
            for p in &pipes {
                p.feed(1);
            }
        });
        assert!(r.is_ok());
        assert_eq!(done.load(SeqCst), N);
    }

    /// An io wait is a cancellation point (`[conc.cancel.points]`):
    /// a failing sibling cancels the scope and the parked sleep
    /// surfaces Cancelled as a value, long before its deadline.
    #[test]
    fn cancellation_surfaces_at_parked_io_wait() {
        let t0 = Instant::now();
        let r = scope("io-cancel", |s| {
            s.spawn("sleeper", |_| {
                match sleep_until(Instant::now() + Duration::from_secs(30)) {
                    IoWait::Cancelled => ExitReason::Cancelled,
                    other => panic!("expected cancellation, got {other:?}"),
                }
            });
            std::thread::sleep(Duration::from_millis(20));
            s.spawn("failer", |_| ExitReason::Error { tag: 7 });
        });
        assert_eq!(r, Err(ExitReason::Error { tag: 7 }));
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "sleep ran to deadline"
        );
    }

    // ---- wolf-lang#1248: a resolution and a reused descriptor number ----
    //
    // A wait's registration is keyed on its descriptor NUMBER. When the
    // handle is closed while the wait is pending, the close drops the
    // registration with no event, and the number is free: the next socket or
    // file takes it, and a wait on that one arms the number again. The old
    // wait still resolves later (its deadline, a cancellation, or a
    // readiness delivered just before the close), and its resolution must
    // not remove the NEWER registration, or the newer wait is never told its
    // descriptor is ready. The first three rows drive a private reactor (no
    // thread: the row fires its timers, claims its waits and reads its
    // kernel set itself), so the order is the row's; the last two run the
    // same sequence on the process's reactor and its thread, bounded.

    /// A private reactor over a set of its own.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn private() -> Reactor {
        Reactor::new(sys::Poller::new().expect("a readiness set"))
    }

    /// A fresh pipe whose read end is ALSO at `n` (`dup2`, which first
    /// closes the file `n` named: its registration goes with it, and no
    /// event says so) — the number reused, as the lowest free number is
    /// after a close, but deterministically.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn reuse(n: RawFd) -> Pipe {
        let fresh = Pipe::new();
        // SAFETY: both descriptors are this row's own.
        assert_eq!(unsafe { libc::dup2(fresh.r, n) }, n, "dup2");
        fresh
    }

    /// The tokens the private set delivers within `ms` — the row's own
    /// kernel wait, so the reactor thread's state is never touched.
    #[cfg(target_os = "linux")]
    fn delivered(r: &Reactor, ms: i32) -> Vec<u64> {
        // SAFETY: a zeroed epoll_event array is a valid buffer.
        let mut events: [libc::epoll_event; 8] = unsafe { std::mem::zeroed() };
        // SAFETY: the private set's descriptor and a live buffer of 8.
        let n = unsafe { libc::epoll_wait(r.sys.set_fd(), events.as_mut_ptr(), 8, ms) };
        assert!(n >= 0, "epoll_wait: {}", std::io::Error::last_os_error());
        events[..n as usize]
            .iter()
            .map(|e| e.u64)
            .filter(|&t| t != u64::MAX)
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn delivered(r: &Reactor, ms: i32) -> Vec<u64> {
        // SAFETY: a zeroed kevent array is a valid receive buffer.
        let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
        let ts = libc::timespec {
            tv_sec: (ms / 1000) as libc::time_t,
            tv_nsec: i64::from(ms % 1000) * 1_000_000,
        };
        // SAFETY: the private queue's descriptor and a live buffer of 8.
        let n = unsafe {
            libc::kevent(
                r.sys.set_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                8,
                &ts,
            )
        };
        assert!(n >= 0, "kevent: {}", std::io::Error::last_os_error());
        events[..n as usize]
            .iter()
            .filter(|e| e.filter != libc::EVFILT_USER)
            .map(|e| e.udata as usize as u64)
            .collect()
    }

    /// The old wait (token 1) armed on `n` and the number reused; the new
    /// wait (token 2) armed on it again with a 60 s deadline. Answers the
    /// old cell, the new cell and the fresh pipe (`old` keeps `n` open).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn armed_twice(
        r: &Reactor,
        n: RawFd,
        old_deadline: Option<Instant>,
    ) -> (Arc<WaitCell>, Arc<WaitCell>, Pipe) {
        let first = Arc::new(WaitCell::new());
        assert!(r.enter(1, first.clone(), Some((n, Interest::Read)), old_deadline));
        let fresh = reuse(n);
        let second = Arc::new(WaitCell::new());
        let later = Instant::now() + Duration::from_secs(60);
        assert!(r.enter(2, second.clone(), Some((n, Interest::Read)), Some(later)));
        (first, second, fresh)
    }

    /// wolf-lang#1248: the old wait's deadline fires after its number was
    /// armed again; the new wait's readiness is still delivered.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_due_timer_leaves_the_registration_of_a_reused_number() {
        let _serial = test_hook::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let r = private();
        let old = Pipe::new();
        let (first, second, fresh) = armed_twice(&r, old.r, Some(Instant::now()));
        r.fire_due_timers();
        assert_eq!(*first.st.lock().unwrap(), Some(IoWait::TimedOut));
        assert_eq!(*second.st.lock().unwrap(), None);
        fresh.feed(1);
        assert_eq!(
            delivered(&r, 2000),
            vec![2],
            "the new wait's readiness, after the old wait's deadline resolved it"
        );
        drop((fresh, old));
    }

    /// wolf-lang#1248: the old wait is claimed by a cancellation (the step
    /// `wait_on` takes) after its number was armed again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_cancelled_wait_leaves_the_registration_of_a_reused_number() {
        let r = private();
        let old = Pipe::new();
        let far = Instant::now() + Duration::from_secs(60);
        let (_first, _second, fresh) = armed_twice(&r, old.r, Some(far));
        assert!(r.claim(1).is_some(), "the cancellation claims the old wait");
        fresh.feed(1);
        assert_eq!(
            delivered(&r, 2000),
            vec![2],
            "the new wait's readiness, after a cancellation claimed the old wait"
        );
        drop((fresh, old));
    }

    /// wolf-lang#1248: the old wait's readiness was delivered, and its
    /// claim (the reactor thread's next step) comes after the number was
    /// closed and armed again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_late_readiness_claim_leaves_the_registration_of_a_reused_number() {
        let r = private();
        let old = Pipe::new();
        let first = Arc::new(WaitCell::new());
        assert!(r.enter(1, first, Some((old.r, Interest::Read)), None));
        old.feed(1);
        assert_eq!(delivered(&r, 2000), vec![1], "the old wait's readiness");
        let fresh = reuse(old.r);
        let second = Arc::new(WaitCell::new());
        assert!(r.enter(2, second, Some((old.r, Interest::Read)), None));
        assert!(r.claim(1).is_some(), "the delivery claims the old wait");
        fresh.feed(1);
        assert_eq!(
            delivered(&r, 2000),
            vec![2],
            "the new wait's readiness, after the old wait's late claim"
        );
        drop((fresh, old));
    }

    /// wolf-lang#1248 on the process's reactor: a park whose handle was
    /// closed under it times out after another park has taken its number;
    /// the other park still wakes on its readiness, not its 10 s deadline.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_timed_out_park_leaves_the_park_of_a_reused_number() {
        let old = Pipe::new();
        let n = old.r;
        let first = std::thread::spawn(move || {
            wait_fd(
                n,
                Interest::Read,
                Some(Instant::now() + Duration::from_millis(800)),
            )
        });
        std::thread::sleep(Duration::from_millis(100));
        let fresh = reuse(n);
        let second = std::thread::spawn(move || {
            let t0 = Instant::now();
            let out = wait_fd(n, Interest::Read, Some(t0 + Duration::from_secs(10)));
            (out, t0.elapsed())
        });
        assert_eq!(first.join().expect("the first park"), IoWait::TimedOut);
        fresh.feed(1);
        let (out, took) = second.join().expect("the second park");
        assert_eq!(
            out,
            IoWait::Ready,
            "the second park after {took:?}: woken by its readiness, not its 10 s deadline"
        );
        drop((fresh, old));
    }

    /// wolf-lang#1248 on the process's reactor: the same through a
    /// cancellation — a failing sibling cancels the scope of a park whose
    /// number another park (outside the scope) has taken.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_cancelled_park_leaves_the_park_of_a_reused_number() {
        type Second = std::thread::JoinHandle<(IoWait, Duration)>;
        let old = Pipe::new();
        let n = old.r;
        let mut taken: Option<(Pipe, Second)> = None;
        let r = scope("reuse-cancel", |s| {
            s.spawn("first", move |_| {
                match wait_fd(
                    n,
                    Interest::Read,
                    Some(Instant::now() + Duration::from_secs(30)),
                ) {
                    IoWait::Cancelled => ExitReason::Cancelled,
                    other => panic!("expected cancellation, got {other:?}"),
                }
            });
            std::thread::sleep(Duration::from_millis(100));
            let fresh = reuse(n);
            let second = std::thread::spawn(move || {
                let t0 = Instant::now();
                let out = wait_fd(n, Interest::Read, Some(t0 + Duration::from_secs(10)));
                (out, t0.elapsed())
            });
            taken = Some((fresh, second));
            std::thread::sleep(Duration::from_millis(100));
            s.spawn("failer", |_| ExitReason::Error { tag: 7 });
        });
        assert_eq!(r, Err(ExitReason::Error { tag: 7 }));
        let (fresh, second) = taken.expect("the second park started");
        fresh.feed(1);
        let (out, took) = second.join().expect("the second park");
        assert_eq!(
            out,
            IoWait::Ready,
            "the second park after {took:?}: woken by its readiness, not its 10 s deadline"
        );
        drop((fresh, old));
    }

    /// Wait (bounded, 10 s) until `done`; false at the bound.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn s284_until(done: impl Fn() -> bool) -> bool {
        let cap = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() > cap {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// wolf-lang#1053 (wolf-lang#1022): the reactor thread's twin of the hub's
    /// claim-gap row (`signal::tests::s284_…`). A fork holds the reactor
    /// thread in its kernel wait, the poller's wake brings it back into the
    /// hold, and the release lands in the gap between its failed claim and
    /// its next step. Until wolf-lang#1053 that step was a second look, which read
    /// the release's WAITING, so the thread went to work (the waiter table
    /// and the timers under the reactor's lock) with the state saying "in
    /// its kernel wait", and the next fork's hold would claim it there. On
    /// its way to work its state must read LOOPING, and a second hold must
    /// wait until it is back in its wait. The reactor is process-global, so
    /// the scenario runs alone in a child of this test binary
    /// (`WOLF_S284_CHILD` names it), killed by its pid at a 30 s cap.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn s284_a_release_in_the_claims_gap_never_lets_a_fork_claim_a_working_reactor_thread() {
        const NAME: &str =
            "s284_a_release_in_the_claims_gap_never_lets_a_fork_claim_a_working_reactor_thread";
        if std::env::var("WOLF_S284_CHILD").as_deref() == Ok(NAME) {
            let r = reactor().expect("the reactor");
            assert!(
                s284_until(|| hook::thread_state() == hook::WAITING),
                "the reactor thread in its kernel wait (state {})",
                hook::thread_state()
            );
            hook::GAP_ARMED.store(true, SeqCst);
            hook::WORK_ARMED.store(true, SeqCst);
            fork_hold();
            assert_eq!(
                hook::thread_state(),
                hook::HELD,
                "the fork holds the thread"
            );
            r.sys.wake();
            assert!(
                s284_until(|| hook::IN_GAP.load(SeqCst)),
                "the reactor thread came back from its wait and found the hold (state {})",
                hook::thread_state()
            );
            fork_release();
            hook::GAP_GO.store(true, SeqCst);
            assert!(
                s284_until(|| hook::AT_WORK.load(SeqCst)),
                "the reactor thread went on after the release (state {})",
                hook::thread_state()
            );
            let seen = hook::WORK_STATE.load(SeqCst);
            let (tx, rx) = std::sync::mpsc::channel();
            let holder = std::thread::spawn(move || {
                fork_hold();
                let _ = tx.send(hook::thread_state());
            });
            let claimed_at_work = rx.recv_timeout(Duration::from_millis(300));
            hook::WORK_GO.store(true, SeqCst);
            let claimed_in_wait = match claimed_at_work {
                Ok(_) => None,
                Err(_) => rx.recv_timeout(Duration::from_secs(10)).ok(),
            };
            holder.join().expect("the holder");
            fork_release();
            assert!(
                claimed_at_work.is_err() && seen == hook::LOOPING,
                "a fork's hold claimed the reactor thread at work, its state reading {seen} \
                 (2 = at work, 3 = in its wait) after a release in the gap of its failed \
                 claim (wolf-lang#1022)"
            );
            assert_eq!(
                claimed_in_wait,
                Some(hook::HELD),
                "the second hold claimed the thread once it was back in its wait"
            );
            return;
        }
        let _serial = test_hook::SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                &format!("reactor::tests::{NAME}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("WOLF_S284_CHILD", NAME)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("re-exec");
        let cap = Instant::now() + Duration::from_secs(30);
        let code = loop {
            if let Some(st) = child.try_wait().expect("the child's status") {
                break st.code();
            }
            if Instant::now() > cap {
                // The child this row started, by its pid.
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let out = child.wait_with_output().expect("the child's output");
        assert_eq!(
            code,
            Some(0),
            "{NAME}, in a child of the test binary (None: killed at the 30 s cap):\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
