//! The runtime's own threads (`[conc.task.helper]`): signals, sockets, a
//! name lookup, an open, and the threads that tasks run on. Every one is
//! started here. A panic in one ends the program: one whole line on standard
//! error that names the thread and says why, then `SIGABRT` (134).
//!
//! The rule acts in the panic hook, before anything unwinds, so it needs no
//! frame table and no handler on the thread's stack: a static program, a
//! dynamic one and every linker's give the same line and status.
//!
//! A panic in a proc's exit sequence ([`exit_sequence`]) ends it the same
//! way, with a line of its own. One in the program's own part of a task
//! thread, which [`program`] marks, keeps its meaning, as does one on any
//! thread not started here.
//!
//! The checked machine compiles this file a second time (`wolf_mem`), for
//! the two threads it starts beside the checked program's own.

use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::thread::JoinHandle;

/// Whose code a thread runs, and so what a panic in it means.
#[derive(Clone, Copy)]
enum Part {
    /// The program's, or a thread not started here: the hook that stood.
    Program,
    /// The runtime's own, on the thread of this name.
    Helper(&'static str),
    /// A proc's exit sequence.
    ExitSequence,
}

thread_local! {
    static PART: Cell<Part> = const { Cell::new(Part::Program) };
}

/// Puts back what [`PART`] held, however the call is left.
struct Was(Part);

impl Drop for Was {
    fn drop(&mut self) {
        PART.set(self.0);
    }
}

/// Start `thread`, one of the runtime's own, on `body`.
pub(crate) fn spawn(
    thread: &'static str,
    body: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    ready();
    std::thread::Builder::new()
        .name(thread.into())
        .spawn(move || run(thread, body))
}

/// [`spawn`] inside `scope`, on a stack of `stack` bytes, with an answer.
#[cfg(target_os = "macos")]
pub(crate) fn spawn_scoped<'s, R: Send + 's>(
    scope: &'s std::thread::Scope<'s, '_>,
    thread: &'static str,
    stack: usize,
    body: impl FnOnce() -> R + Send + 's,
) -> std::io::Result<std::thread::ScopedJoinHandle<'s, R>> {
    ready();
    std::thread::Builder::new()
        .name(thread.into())
        .stack_size(stack)
        .spawn_scoped(scope, move || run(thread, body))
}

/// The whole of a helper's thread, for one that is made elsewhere (a task
/// thread, on a stack of the runtime's); [`ready`] comes before it.
pub(crate) fn run<R>(thread: &'static str, body: impl FnOnce() -> R) -> R {
    let _was = Was(PART.replace(Part::Helper(thread)));
    ready();
    body()
}

/// The program's own part of a task thread. A host without the task layer
/// has none.
#[allow(dead_code)]
pub(crate) fn program<R>(body: impl FnOnce() -> R) -> R {
    let _was = Was(PART.replace(Part::Program));
    body()
}

/// A proc's exit sequence, on whatever thread ends the proc.
#[allow(dead_code)]
pub(crate) fn exit_sequence<R>(body: impl FnOnce() -> R) -> R {
    let _was = Was(PART.replace(Part::ExitSequence));
    ready();
    body()
}

/// Put the rule before the panic hook that stands, once. Called where a
/// helper is started, so a program that starts none pays nothing; a thread
/// that is itself panicking may not change the hook, and leaves it to
/// [`run`].
pub(crate) fn ready() {
    static ONCE: Once = Once::new();
    if std::thread::panicking() {
        return;
    }
    ONCE.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| match PART.get() {
            Part::Program => before(info),
            part => end_the_program(part, info),
        }));
    });
}

/// The most a line takes: what one write puts in a pipe whole on every host
/// (`_POSIX_PIPE_BUF`).
const LINE: usize = 512;

/// A line built without the heap.
struct Line {
    text: [u8; LINE],
    len: usize,
    /// The text ends here; more is dropped and `cut` says so.
    end: usize,
    cut: bool,
}

impl Line {
    const fn new(end: usize) -> Line {
        Line {
            text: [0; LINE],
            len: 0,
            end,
            cut: false,
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.text[..self.len]
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for c in s.chars() {
            let c = if c.is_control() { ' ' } else { c };
            if self.cut || self.len + c.len_utf8() > self.end {
                self.cut = true;
                break;
            }
            self.len += c.encode_utf8(&mut self.text[self.len..]).len();
        }
        Ok(())
    }
}

/// `wolf-rt: the runtime's own thread T panicked, so the program ends: WHY
/// (FILE:LINE)`, or `wolf-proc: exit sequence panicked: WHY (FILE:LINE)`,
/// WHY cut so that the rest is always there.
fn line_of(part: Part, info: &std::panic::PanicHookInfo<'_>) -> Line {
    let mut place = Line::new(120);
    if let Some(at) = info.location() {
        let _ = write!(place, " ({}:{})", at.file(), at.line());
    }
    let place = std::str::from_utf8(place.bytes()).unwrap_or("");
    let mut line = Line::new(LINE - 1 - "...".len() - place.len());
    let _ = match part {
        Part::Helper(thread) => write!(
            line,
            "wolf-rt: the runtime's own thread {thread} panicked, so the program ends: "
        ),
        _ => write!(line, "wolf-proc: exit sequence panicked: "),
    };
    let _ = line.write_str(info.payload_as_str().unwrap_or("no reason given"));
    let cut = line.cut;
    (line.end, line.cut) = (LINE - 1, false);
    let _ = write!(line, "{}{place}", if cut { "..." } else { "" });
    line.text[line.len] = b'\n';
    line.len += 1;
    line
}

/// Say the line and end. The first thread here does both; any other waits
/// for the end. No lock is taken, nothing is flushed and nothing unwinds.
fn end_the_program(part: Part, info: &std::panic::PanicHookInfo<'_>) -> ! {
    static FIRST: AtomicBool = AtomicBool::new(false);
    if FIRST.swap(false, SeqCst) {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    let line = line_of(part, info);
    host::say(line.bytes());
    std::thread::sleep(std::time::Duration::from_millis(200));
    host::end()
}

#[cfg(unix)]
mod host {
    /// Seconds a standard error that takes nothing may hold the end up.
    const PATIENCE: libc::c_uint = 2;

    /// Write `line` to standard error with one write. `SIGPIPE` is ignored
    /// first, so a pipe without a reader is an error: macOS sends that signal
    /// to the process, where another thread would take it. The rest are kept
    /// off this thread, so a terminal in the foreground of others takes the
    /// line. The alarm alone is let through: it ends the program where the
    /// write would wait.
    pub fn say(line: &[u8]) {
        extern "C" fn waited_enough(_: libc::c_int) {
            end()
        }
        // SAFETY: zeroed sets and action filled in place, this thread's own
        // mask, a handler that calls async-signal-safe functions alone, and
        // a live buffer.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = waited_enough as extern "C" fn(libc::c_int) as usize;
            libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut());
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut set);
            libc::sigdelset(&mut set, libc::SIGALRM);
            libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            libc::alarm(PATIENCE);
            let mut rest = line;
            while !rest.is_empty() {
                let n = libc::write(2, rest.as_ptr().cast(), rest.len());
                if let Ok(n) = usize::try_from(n) {
                    rest = &rest[n.min(rest.len())..];
                    continue;
                }
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => {}
                    // Standard error does not block and is full: until the alarm.
                    Some(libc::EAGAIN) => {
                        let mut p = libc::pollfd {
                            fd: 2,
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        libc::poll(&mut p, 1, 100);
                    }
                    _ => break,
                }
            }
        }
    }

    /// `SIGABRT` at its default action, whatever the program made of it.
    /// abort(3) alone may first run the program's handler, and on macOS
    /// flushes the C streams, which can wait.
    pub fn end() -> ! {
        // SAFETY: async-signal-safe calls on sets of this frame.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigaction(libc::SIGABRT, &sa, std::ptr::null_mut());
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGABRT);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(libc::SIGABRT);
        }
        std::process::abort()
    }
}

#[cfg(not(unix))]
mod host {
    /// Write `line` to standard error with one write, past std's lock, which
    /// another thread may hold. A second thread ends the program where the
    /// write would wait.
    pub fn say(line: &[u8]) {
        let _ = std::thread::Builder::new().spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            end()
        });
        #[cfg(windows)]
        {
            use std::io::Write as _;
            use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
            let handle = std::io::stderr().as_raw_handle();
            if !handle.is_null() {
                // SAFETY: the process's own standard error, never closed here.
                let mut f =
                    std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(handle) });
                let _ = f.write_all(line);
            }
        }
        #[cfg(not(windows))]
        let _ = line;
    }

    pub fn end() -> ! {
        std::process::abort()
    }
}
