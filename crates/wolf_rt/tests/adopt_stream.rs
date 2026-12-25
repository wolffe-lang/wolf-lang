//! `[os.proc.adopt.stream]` in the runtime itself: what an adoption
//! changes on the descriptor, one winner when two tasks adopt one number,
//! and a connection that was over before it was adopted.
//!
//! Its own test binary, because it makes descriptors without close-on-exec,
//! as inherited ones are, and the crate's unit tests start children that
//! are checked for holding nothing they were not handed.
#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

use wolf_rt::adopt::__wolf_rt_fs_adopt as fs_adopt;
use wolf_rt::net::{
    __wolf_rt_net_adopt_listener as adopt_listener, __wolf_rt_net_adopt_stream as adopt_stream,
    __wolf_rt_net_close as close, __wolf_rt_net_write as write, net_code,
};

/// A duplicate as a child would hold it: no close-on-exec flag.
fn handed(s: &impl AsRawFd) -> RawFd {
    // SAFETY: a duplicate of a live descriptor.
    let fd = unsafe { libc::dup(s.as_raw_fd()) };
    assert!(fd >= 3);
    fd
}

fn flags(fd: RawFd) -> (bool, bool) {
    // SAFETY: flag reads on a live descriptor.
    let (d, s) = unsafe {
        (
            libc::fcntl(fd, libc::F_GETFD),
            libc::fcntl(fd, libc::F_GETFL),
        )
    };
    assert!(d >= 0 && s >= 0, "{fd} is open");
    (d & libc::FD_CLOEXEC != 0, s & libc::O_NONBLOCK != 0)
}

fn send(h: i64, text: &str) -> i64 {
    // SAFETY: a live str pair.
    unsafe { write(h, text.as_ptr() as i64, text.len() as i64) }
}

/// The adoption marks the descriptor, puts it under the runtime's mode,
/// and is the only one: neither sibling call takes the number after it.
/// The close closes it.
#[test]
fn an_adoption_owns_and_marks() {
    let (a, mut b) = UnixStream::pair().unwrap();
    let fd = handed(&a);
    drop(a);
    assert_eq!(flags(fd), (false, false), "as inherited, and blocking");
    let h = adopt_stream(i64::from(fd));
    assert!(h >= 0, "{h}");
    let reactor = cfg!(any(target_os = "linux", target_os = "macos"));
    assert_eq!(flags(fd), (true, reactor));
    assert_eq!(adopt_stream(i64::from(fd)), -net_code::IO);
    assert_eq!(adopt_listener(i64::from(fd)), -net_code::IO);
    assert!(fs_adopt(i64::from(fd)) < 0);
    assert_eq!(send(h, "howl"), net_code::OK);
    let mut buf = [0u8; 4];
    b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"howl");
    assert_eq!(close(h), net_code::OK);
    assert_eq!(b.read(&mut buf).unwrap(), 0, "closed with its one owner");
    assert_eq!(close(h), net_code::IO);
}

/// Four threads ask for one number at once, by the three calls: one gets
/// it, in every round.
#[test]
fn one_adoption_wins() {
    for round in 0..2000 {
        let (a, _b) = UnixStream::pair().unwrap();
        let fd = i64::from(handed(&a));
        drop(a);
        let gate = std::sync::Barrier::new(4);
        let won: Vec<(usize, i64)> = std::thread::scope(|s| {
            let tasks: Vec<_> = (0..4usize)
                .map(|i| {
                    let gate = &gate;
                    s.spawn(move || {
                        gate.wait();
                        let h = if i == 3 {
                            fs_adopt(fd)
                        } else {
                            adopt_stream(fd)
                        };
                        (i, h)
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(|&(_, h)| h >= 0)
                .collect()
        });
        assert_eq!(won.len(), 1, "round {round}: {won:?}");
        let (i, h) = won[0];
        if i == 3 {
            assert_eq!(wolf_rt::fs::__wolf_rt_fs_close(h), 0);
        } else {
            assert_eq!(close(h), net_code::OK);
        }
    }
}

/// A connection whose other end closed before the adoption: every write is
/// `closed`, with the default action of `SIGPIPE` in force, as a compiled
/// program has it (this test's own runtime ignores the signal, so the
/// default is put back for the writes).
#[test]
fn a_connection_that_was_over_never_raises_the_signal() {
    let (a, mut b) = UnixStream::pair().unwrap();
    b.write_all(b"left").unwrap();
    drop(b);
    let fd = handed(&a);
    drop(a);
    let h = adopt_stream(i64::from(fd));
    assert!(h >= 0, "{h}");
    // SAFETY: a disposition set and put back; a signal that arrived would
    // end this test binary, which is the failure this row shows.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let (one, number, two) = (
        send(h, "x"),
        wolf_rt::fs::__wolf_rt_os_error(),
        send(h, "y"),
    );
    // SAFETY: as above.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    assert_eq!((one, two), (net_code::CLOSED, net_code::CLOSED));
    assert_eq!(number, i64::from(libc::EPIPE));
    assert_eq!(close(h), net_code::OK);
}

/// An adopted TCP stream pays `TCP_NODELAY` before its first write: whoever
/// held it before may have bytes in flight (`[os.net.nodelay]`).
#[test]
fn an_adopted_tcp_stream_pays_nodelay_first() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (_s, _) = l.accept().unwrap();
    let h = adopt_stream(i64::from(handed(&c)));
    assert!(h >= 0, "{h}");
    assert!(!c.nodelay().unwrap(), "not at the adoption");
    assert_eq!(send(h, "x"), net_code::OK);
    assert!(c.nodelay().unwrap(), "before the first write");
    assert_eq!(close(h), net_code::OK);
}
