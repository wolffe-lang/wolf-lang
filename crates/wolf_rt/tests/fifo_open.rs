//! An open that parks on a FIFO while a listened signal arrives.
//!
//! macOS answers `EINTR` to an open that was woken by its partner when a
//! handled signal is also pending, `SA_RESTART` or not. An open asked
//! again then waits for a partner that has already come, written and gone.
//! These rows put the signal and the partner there in that order by
//! stopping the reader while it sleeps, so none waits for a chance.
//!
//! A reader must be a process that can be stopped, so each row runs this
//! binary again as the reader; no libtest (`harness = false`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};
    use wolf_rt::signal::{self, meaning};
    use wolf_rt::{fs, fs_at, fs_change, os};

    /// Long past any answer; reached only by an open that never returns.
    const LIMIT: Duration = Duration::from_secs(20);

    fn words(p: &Path) -> (i64, i64) {
        let b = p.as_os_str().as_bytes();
        (b.as_ptr() as i64, b.len() as i64)
    }

    // ------------------------------------------------------------ the reader

    fn say(line: &str) {
        println!("{line}");
        std::io::stdout().flush().expect("stdout");
    }

    /// The three opens of the runtime that can park.
    fn open(call: &str, path: &Path) -> i64 {
        let (p, n) = words(path);
        // SAFETY: `path` outlives each call; the words are its bytes.
        unsafe {
            match call {
                "open" => fs::__wolf_rt_fs_open(p, n, 0),
                "open_perm" => fs_change::__wolf_rt_fs_open_perm(p, n, 0, 0o600),
                "open_at" => {
                    let (d, dn) = words(path.parent().expect("a parent"));
                    let dir = fs::__wolf_rt_fs_open(d, dn, 0);
                    assert!(dir >= 0, "the directory: {dir}");
                    let name = Path::new(path.file_name().expect("a name"));
                    let (p, n) = words(name);
                    fs_at::__wolf_rt_fs_open_at(dir, p, n, 0, 0o600)
                }
                other => panic!("no such call: {other}"),
            }
        }
    }

    fn mask() -> Vec<libc::c_int> {
        // SAFETY: a read of this thread's own mask.
        unsafe {
            let mut none: libc::sigset_t = std::mem::zeroed();
            let mut now: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::pthread_sigmask(libc::SIG_BLOCK, &none, &mut now);
            (1..32)
                .filter(|&s| libc::sigismember(&now, s) == 1)
                .collect()
        }
    }

    fn block(sig: libc::c_int) {
        // SAFETY: this thread's own mask.
        unsafe {
            let mut s: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut s);
            libc::sigaddset(&mut s, sig);
            libc::pthread_sigmask(libc::SIG_BLOCK, &s, std::ptr::null_mut());
        }
    }

    /// One read of the handle: the partner's one line.
    fn line_of(h: i64) -> String {
        let mut out = [0i64; 2];
        // SAFETY: sixteen writable bytes; on code 0 they name the runtime's
        // own copy of what was read.
        unsafe {
            let code = fs::__wolf_rt_fs_read(h, 64, out.as_mut_ptr() as i64);
            assert_eq!(code, 0, "a read");
            let b = std::slice::from_raw_parts(out[0] as *const u8, out[1] as usize);
            String::from_utf8(b.to_vec()).expect("text")
        }
    }

    fn reader(call: &str, path: &Path) {
        assert_eq!(signal::listen(meaning::CHILD | meaning::TERMINATE), 0);
        match call {
            // A second thread waits for TERMINATE with the signal blocked on
            // itself, so only the runtime's own thread can take it there.
            "handover" => {
                std::thread::spawn(|| {
                    block(libc::SIGTERM);
                    say(&format!("heard={}", signal::wait(meaning::TERMINATE)));
                });
                say("ready");
                let h = open("open", path);
                say(&format!("read={}", line_of(h).trim()));
            }
            // The mask is the caller's again after the open, an inherited
            // block included.
            "mask" => {
                block(libc::SIGTERM);
                block(libc::SIGUSR1);
                let before = mask();
                say("ready");
                let h = open("open", path);
                say(&format!("read={}", line_of(h).trim()));
                say(&format!("mask-kept={}", mask() == before));
            }
            // The reader's own child is the partner, as in a shell: it ends
            // while the open is still returning. Its end is still to be
            // polled, and its signal still to be heard.
            "own_child" => {
                for i in 0..200 {
                    let mut pair = [0i64; 2];
                    // SAFETY: sixteen writable bytes.
                    let code =
                        unsafe { wolf_rt::fork::__wolf_rt_os_fork(pair.as_mut_ptr() as i64) };
                    assert_eq!(code, 0, "fork {i}");
                    if pair[0] == 0 {
                        let done = std::fs::OpenOptions::new()
                            .write(true)
                            .open(path)
                            .and_then(|mut f| f.write_all(b"x\n"));
                        // SAFETY: the forked child's end.
                        unsafe { libc::_exit(if done.is_ok() { 7 } else { 1 }) };
                    }
                    let h = open("open", path);
                    assert!(h >= 0, "open {i}: {h}");
                    assert_eq!(line_of(h), "x\n", "take {i}");
                    fs::__wolf_rt_fs_close(h);
                    let end = Instant::now() + LIMIT;
                    loop {
                        let mut got = [0i64; 2];
                        // SAFETY: sixteen writable bytes.
                        let code = unsafe { os::__wolf_rt_os_wait_poll(got.as_mut_ptr() as i64) };
                        assert_eq!(code, 0, "poll {i}");
                        if got[0] >= 0 {
                            assert_eq!(got, [pair[1], 7], "take {i}: the child's end");
                            break;
                        }
                        assert!(Instant::now() < end, "take {i}: the child's end never came");
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    let end = Instant::now() + LIMIT;
                    while signal::poll(meaning::CHILD) != meaning::CHILD {
                        assert!(Instant::now() < end, "take {i}: CHILD never heard");
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
                say("children=200");
            }
            _ => {
                say("ready");
                let h = open(call, path);
                assert!(h >= 0, "{call}: {h}");
                say(&format!("read={}", line_of(h).trim()));
                say(&format!("child={}", signal::poll(meaning::CHILD)));
            }
        }
    }

    // ------------------------------------------------------------- the rows

    struct Run {
        child: Child,
        lines: Receiver<String>,
        fifo: PathBuf,
    }

    fn start(call: &str) -> Run {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("fifo_open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let fifo = dir.join(call);
        let _ = std::fs::remove_file(&fifo);
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("a path");
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        let mut child = Command::new(std::env::current_exe().expect("this binary"))
            .arg("--reader")
            .arg(call)
            .arg(&fifo)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the reader");
        let out = child.stdout.take().expect("piped");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    return;
                }
            }
        });
        Run { child, lines, fifo }
    }

    impl Run {
        fn send(&self, sig: libc::c_int) {
            let pid = libc::pid_t::try_from(self.child.id()).expect("a pid");
            // SAFETY: this process's own child, not yet waited for.
            assert_eq!(unsafe { libc::kill(pid, sig) }, 0, "kill {sig}");
        }

        fn stop(&self) {
            self.send(libc::SIGSTOP);
            let pid = self.child.id() as libc::pid_t;
            let mut st = 0;
            // SAFETY: as above; a stop is reported, not reaped.
            let r = unsafe { libc::waitpid(pid, &mut st, libc::WUNTRACED) };
            assert!(
                r == pid && libc::WIFSTOPPED(st),
                "the reader stopped: {st:#x}"
            );
        }

        /// The partner, if a reader is there: open, one line, gone.
        fn partner(&self) -> bool {
            let w = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&self.fifo);
            match w {
                Ok(mut f) => {
                    // A reader whose open failed under the partner has left:
                    // the partner came all the same, and its line is lost.
                    if let Err(e) = f.write_all(b"x\n") {
                        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
                    }
                    true
                }
                Err(e) => {
                    assert_eq!(e.raw_os_error(), Some(libc::ENXIO), "{e}");
                    false
                }
            }
        }

        fn line(&mut self, want: &str) -> Result<(), String> {
            match self.lines.recv_timeout(LIMIT) {
                Ok(l) if l == want => Ok(()),
                Ok(l) => Err(format!("`{l}`, want `{want}`")),
                Err(e) => Err(format!("no `{want}` in {LIMIT:?} ({e})")),
            }
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.fifo);
        }
    }

    /// The signal and the partner both there before the sleeping open looks.
    fn both_at_once(call: &str) -> Result<(), String> {
        let mut r = start(call);
        r.line("ready")?;
        let end = Instant::now() + LIMIT;
        loop {
            std::thread::sleep(Duration::from_millis(50));
            // A stop takes a linux reader out of its open, so no partner can
            // meet it while stopped; there the two arrive back to back.
            let stopped = cfg!(target_os = "macos");
            if stopped {
                r.stop();
            }
            r.send(libc::SIGCHLD);
            let met = r.partner();
            if stopped {
                r.send(libc::SIGCONT);
            }
            if met {
                break;
            }
            if Instant::now() > end {
                return Err("the reader never slept in its open".into());
            }
        }
        r.line("read=x")?;
        if call == "mask" {
            r.line("mask-kept=true")
        } else {
            r.line(&format!("child={}", meaning::CHILD))
        }
    }

    /// A signal that comes while the open sleeps is heard then, not when
    /// the open ends.
    fn handover() -> Result<(), String> {
        let mut r = start("handover");
        r.line("ready")?;
        std::thread::sleep(Duration::from_millis(200));
        r.send(libc::SIGTERM);
        r.line(&format!("heard={}", meaning::TERMINATE))?;
        let end = Instant::now() + LIMIT;
        while !r.partner() {
            if Instant::now() > end {
                return Err("the open ended without a partner".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        r.line("read=x")
    }

    pub fn main() {
        let args: Vec<_> = std::env::args_os().collect();
        if args.get(1).is_some_and(|a| a == "--reader") {
            reader(args[2].to_str().expect("a call"), Path::new(&args[3]));
            return;
        }
        let mut red = 0;
        for name in [
            "open",
            "open_perm",
            "open_at",
            "mask",
            "handover",
            "own_child",
        ] {
            let r = match name {
                "handover" => handover(),
                "own_child" => start(name).line("children=200"),
                call => both_at_once(call),
            };
            match r {
                Ok(()) => println!("fifo_open: PASS {name}"),
                Err(why) => {
                    red += 1;
                    println!("fifo_open: FAIL {name}: {why}");
                }
            }
        }
        std::process::exit(i32::from(red > 0));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() {
    imp::main();
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {}
