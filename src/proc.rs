//! Handles on shell processes that stay bound to one process even if its PID
//! is later reused.

#[cfg(target_os = "linux")]
use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::Signal;
#[allow(unused_imports)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub struct Watched {
    pub pid: i32,
    handle: Handle,
}

#[cfg(target_os = "linux")]
enum Handle {
    PidFd(OwnedFd),
    /// Kernels before 5.3: remember the process start time.
    StartTime(String),
}

#[cfg(target_os = "linux")]
fn start_time(pid: i32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces, so count fields after the last ')'.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let state = fields.next()?;
    if state == "Z" {
        return None;
    }
    fields.nth(18).map(str::to_string)
}

#[cfg(target_os = "linux")]
impl Watched {
    pub fn open(pid: i32) -> Option<Self> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let handle = if fd >= 0 {
            Handle::PidFd(unsafe { OwnedFd::from_raw_fd(fd as i32) })
        } else if Errno::last() == Errno::ENOSYS {
            Handle::StartTime(start_time(pid)?)
        } else {
            return None;
        };
        Some(Self { pid, handle })
    }

    pub fn alive(&self) -> bool {
        match &self.handle {
            Handle::PidFd(fd) => {
                let mut p = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // A pidfd becomes readable when its process exits.
                unsafe { libc::poll(&mut p, 1, 0) != 1 }
            }
            Handle::StartTime(t) => start_time(self.pid).as_ref() == Some(t),
        }
    }

    pub fn signal(&self, signal: Signal) {
        match &self.handle {
            Handle::PidFd(fd) => unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    signal as i32,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            },
            Handle::StartTime(_) if self.alive() => unsafe {
                libc::kill(self.pid, signal as i32);
            },
            Handle::StartTime(_) => {}
        }
    }
}

#[cfg(target_os = "macos")]
struct Handle {
    kq: OwnedFd,
    /// The exit event is reported only once, so remember it.
    exited: std::cell::Cell<bool>,
}

#[cfg(target_os = "macos")]
impl Watched {
    pub fn open(pid: i32) -> Option<Self> {
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return None;
        }
        let kq = unsafe { OwnedFd::from_raw_fd(kq) };
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = pid as libc::uintptr_t;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD;
        change.fflags = libc::NOTE_EXIT;
        let rc = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        (rc == 0).then(|| Self {
            pid,
            handle: Handle {
                kq,
                exited: Default::default(),
            },
        })
    }

    pub fn alive(&self) -> bool {
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if self.handle.exited.get() {
            return false;
        }
        let events = unsafe {
            libc::kevent(
                self.handle.kq.as_raw_fd(),
                std::ptr::null(),
                0,
                &mut event,
                1,
                &zero,
            )
        };
        self.handle.exited.set(events > 0);
        events <= 0
    }

    pub fn signal(&self, signal: Signal) {
        // macOS cannot signal through a handle: check for exit first.
        if self.alive() {
            unsafe {
                libc::kill(self.pid, signal as i32);
            }
        }
    }
}
