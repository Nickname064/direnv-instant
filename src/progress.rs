//! OSC 9;4 progress bar on each attached shell's terminal. The sequence
//! draws outside the text grid, so full-screen programs are not disturbed.

use nix::libc;
use std::env;
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

/// Ghostty drops a bar that has not been refreshed for 15 seconds.
const REFRESH: Duration = Duration::from_secs(5);

/// Other terminals may show OSC 9 as a notification, so only known ones.
fn supported() -> bool {
    if let Ok(v) = env::var("DIRENV_INSTANT_PROGRESS") {
        return v == "1";
    }
    let has = |k: &str, needle: &str| env::var(k).is_ok_and(|v| v.to_lowercase().contains(needle));
    env::var_os("TMUX").is_none()
        && (has("TERM_PROGRAM", "ghostty")
            || has("TERM", "ghostty")
            || has("TERM_PROGRAM", "wezterm")
            || env::var_os("WT_SESSION").is_some())
}

/// Path of the calling shell's terminal, if it can show progress.
pub fn current_tty() -> Option<String> {
    if !supported() {
        return None;
    }
    let mut buf = [0 as libc::c_char; 256];
    [0, 2].into_iter().find_map(|fd| {
        let rc = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };
        let name = || unsafe { CStr::from_ptr(buf.as_ptr()) };
        (rc == 0)
            .then(|| name().to_str().ok().map(str::to_string))
            .flatten()
    })
}

pub struct Bar {
    tty: File,
    sent: Option<Instant>,
}

impl Bar {
    pub fn open(path: &str) -> Option<Self> {
        let tty = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        tty.is_terminal().then_some(Self { tty, sent: None })
    }

    fn write(&mut self, state: u8) {
        // A single short write; a terminal that cannot take it is skipped.
        let _ = self.tty.write(format!("\x1b]9;4;{state}\x07").as_bytes());
    }

    pub fn busy(&mut self) {
        if self.sent.is_none_or(|t| t.elapsed() >= REFRESH) {
            self.write(3);
            self.sent = Some(Instant::now());
        }
    }

    pub fn error(&mut self) {
        self.write(2);
        self.sent = Some(Instant::now());
    }
}

/// Detaching, dying shells and stopped builds all clear the bar this way.
impl Drop for Bar {
    fn drop(&mut self) {
        if self.sent.is_some() {
            self.write(0);
        }
    }
}
