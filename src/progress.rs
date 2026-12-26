//! OSC 9;4 progress bar and OSC 777 notifications on each attached shell's terminal. The sequence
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
    let has = |k: &str, needle: &str| env::var(k).is_ok_and(|v| v.to_lowercase().contains(needle));
    env::var_os("TMUX").is_none()
        && (has("TERM_PROGRAM", "ghostty")
            || has("TERM", "ghostty")
            || has("TERM_PROGRAM", "wezterm")
            || env::var_os("WT_SESSION").is_some())
}

/// `1` or `0` forces a feature; otherwise it follows the terminal.
fn enabled(var: &str) -> bool {
    env::var(var).map_or_else(|_| supported(), |v| v == "1")
}

/// The calling shell's terminal and what to send it, as `<bar><notify>:<path>`.
pub fn current_tty() -> Option<String> {
    let bar = enabled("DIRENV_INSTANT_PROGRESS");
    let notify = enabled("DIRENV_INSTANT_NOTIFY");
    if !bar && !notify {
        return None;
    }
    let mut buf = [0 as libc::c_char; 256];
    let path = [0, 2].into_iter().find_map(|fd| {
        let rc = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };
        let name = || unsafe { CStr::from_ptr(buf.as_ptr()) };
        (rc == 0)
            .then(|| name().to_str().ok().map(str::to_string))
            .flatten()
    })?;
    Some(format!("{}{}:{path}", u8::from(bar), u8::from(notify)))
}

pub struct Bar {
    tty: File,
    progress: bool,
    notices: bool,
    sent: Option<Instant>,
}

impl Bar {
    pub fn open(spec: &str) -> Option<Self> {
        let (flags, path) = spec.split_once(':')?;
        let tty = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        tty.is_terminal().then_some(Self {
            tty,
            progress: flags.starts_with('1'),
            notices: flags.ends_with('1'),
            sent: None,
        })
    }

    pub fn shows_progress(&self) -> bool {
        self.progress
    }

    fn write(&mut self, state: u8) {
        // A single short write; a terminal that cannot take it is skipped.
        let _ = self.tty.write(format!("\x1b]9;4;{state}\x07").as_bytes());
    }

    pub fn busy(&mut self) {
        if self.progress && self.sent.is_none_or(|t| t.elapsed() >= REFRESH) {
            self.write(3);
            self.sent = Some(Instant::now());
        }
    }

    /// Desktop notification (OSC 777); control characters and `;` are dropped
    /// so a directory name cannot end or extend the sequence.
    pub fn notify(&mut self, body: &str) {
        if !self.notices {
            return;
        }
        let body: String = body
            .chars()
            .filter(|c| !c.is_control() && *c != ';')
            .collect();
        let _ = self
            .tty
            .write(format!("\x1b]777;notify;direnv;{body}\x07").as_bytes());
    }

    pub fn error(&mut self) {
        if !self.progress {
            return;
        }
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
