//! A plain terminal, for what sand prints and asks without a native surface.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::{io, ptr, thread};

use super::{Env, until};

pub const DOWN: &str = "\x1b[B";
pub const ENTER: &str = "\r";
pub const ESCAPE: &str = "\x1b";

/// Starts `command` in a terminal of its own; the file is the test's side of it.
pub fn spawn(mut command: Command) -> (Child, File) {
    let (terminal, theirs) = open();
    let stdio = || Stdio::from(theirs.try_clone().unwrap());
    command.stdin(stdio()).stdout(stdio()).stderr(stdio());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            // The terminal becomes the program's own, as in a pane.
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (command.spawn().unwrap(), terminal)
}

/// A new terminal: the side the test holds, and the program's.
fn open() -> (File, OwnedFd) {
    let (mut ours, mut theirs) = (0, 0);
    let size = libc::winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: both descriptors are written before it returns 0, and the unused
    // arguments may be null. macOS declares the pointers mutable.
    let opened = unsafe {
        libc::openpty(&mut ours, &mut theirs, ptr::null_mut(), ptr::null_mut(), &raw const size as *mut libc::winsize)
    };
    assert_eq!(opened, 0, "{}", io::Error::last_os_error());
    for fd in [ours, theirs] {
        // SAFETY: a descriptor just opened; no other process is to inherit it.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: both were just opened, and nothing else owns them.
    unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

/// `sand` in a plain terminal.
pub struct Terminal {
    child: Child,
    terminal: File,
    printed: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    /// Starts `sand <args>` in the project.
    pub fn start(env: &Env, args: &[&str]) -> Self {
        let (child, terminal) = spawn(env.command(args));
        let printed = Arc::new(Mutex::new(Vec::new()));
        let (mut copy, into) = (terminal.try_clone().unwrap(), Arc::clone(&printed));
        thread::spawn(move || {
            let mut chunk = [0; 4096];
            // Linux answers a closed terminal with an error, macOS with nothing read.
            while let Ok(n @ 1..) = copy.read(&mut chunk) {
                into.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        Self { child, terminal, printed }
    }

    /// Everything printed so far, control sequences included.
    pub fn printed(&self) -> String {
        String::from_utf8_lossy(&self.printed.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }

    /// Waits until `text` was printed.
    pub fn see(&self, text: &str) {
        until(&format!("{text:?}"), || self.printed().contains(text).then_some(()));
    }

    /// Types `keys`.
    pub fn press(&self, keys: &str) {
        (&self.terminal).write_all(keys.as_bytes()).unwrap();
    }

    /// Waits for sand to end.
    pub fn wait(&mut self) -> ExitStatus {
        until("sand to end", || self.child.try_wait().unwrap())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprintln!("--- printed\n{}", self.printed());
        }
    }
}
