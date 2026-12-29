//! Linux rejects an exec while any process holds the file open for writing.
//! Hold a child between fork and exec to keep the copier's descriptor live
//! after the copier itself has closed it. A socket handshake, not a delay,
//! puts the attempted exec inside that window.

use std::io::{self, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread::{self, JoinHandle};

pub struct ForkHold {
    release: UnixStream,
    child: Option<JoinHandle<()>>,
}

impl ForkHold {
    pub fn new() -> Self {
        // The child keeps every descriptor of this process, the runtime's
        // lock file too when another test thread is building the runtime.
        // That lock would outlive its owner, and a held program that asks
        // for it would wait for a release that comes only after it ends.
        // Once the runtime is ready no thread here takes the lock again.
        super::lane_exit::runtime();
        let (mut release, child) = UnixStream::pair().unwrap();
        let parent_fd = release.as_raw_fd();
        let task = thread::spawn(move || {
            let fd = child.as_raw_fd();
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", ":"]);
            // SAFETY: before exec, use only async-signal-safe operations.
            // The child owns this copy of the parent's endpoint and closes
            // it so EOF is possible even if the parent exits.
            unsafe {
                cmd.pre_exec(move || {
                    libc::close(parent_fd);
                    let mut byte = b'f';
                    if libc::write(fd, (&byte as *const u8).cast(), 1) == 1
                        && libc::read(fd, (&mut byte as *mut u8).cast(), 1) == 0
                    {
                        Ok(())
                    } else {
                        Err(io::Error::from_raw_os_error(libc::EIO))
                    }
                });
            }
            assert!(cmd.status().expect("fork-hold child executes").success());
        });
        let mut ready = [0];
        release
            .read_exact(&mut ready)
            .expect("child reached pre-exec");
        assert_eq!(ready, *b"f");
        Self {
            release,
            child: Some(task),
        }
    }
}

impl Drop for ForkHold {
    fn drop(&mut self) {
        let _ = self.release.shutdown(Shutdown::Write);
        let joined = self.child.take().unwrap().join();
        if !thread::panicking() {
            joined.expect("fork-hold child reaped");
        }
    }
}

/// Prove the kernel refuses a writer inherited by the child, then prove
/// the same file executes successfully once that child is released.
pub fn held_writer_control(dir: &Path) {
    let control = dir.join("exec-control");
    super::lane_exit::write_exe(&control, "#!/bin/sh\nexit 0\n", 0o755);
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&control)
        .unwrap();
    let held = ForkHold::new();
    drop(writer);
    assert_eq!(
        Command::new(&control).status().unwrap_err().raw_os_error(),
        Some(libc::ETXTBSY),
        "a child that inherited the only writer must prevent exec"
    );
    drop(held);
    assert!(Command::new(control).status().unwrap().success());
    println!("CONTROL inherited writer refuses exec; released writer allows exec");
}
