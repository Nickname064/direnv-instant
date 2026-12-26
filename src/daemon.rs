use nix::errno::Errno;
use nix::libc;
use nix::pty::{ForkptyResult, Winsize, forkpty};
use nix::sys::select::{FdSet, select};
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use nix::sys::time::{TimeVal, TimeValLike};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{
    ForkResult, Pid, dup2_stderr, dup2_stdin, dup2_stdout, fork, pipe, read, setsid, write,
};
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs::{File, remove_file};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, IoSlice, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, thread};

use crate::mux::mux_delay_ms;
use crate::mux::{self, Multiplexer};
use crate::proc::Watched;
use crate::progress::{Bar, current_tty};
use crate::shell::Shell;

/// Quick reloads finish before this and never show a bar.
const PROGRESS_DELAY: Duration = Duration::from_secs(1);
const ERROR_LINGER: Duration = Duration::from_secs(3);
/// Loads at least this long end with a notification. 0 disables it.
fn notify_after() -> Option<Duration> {
    let secs = env::var("DIRENV_INSTANT_NOTIFY_AFTER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// How long the daemon waits with no live shell before giving up.
const ORPHAN_GRACE: Duration = Duration::from_secs(1);
/// How long `start` waits for the daemon to take hold of the shell's process.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Clients {
    shells: Vec<(Watched, bool, Option<Bar>)>,
    empty_since: Option<Instant>,
    /// Set once the daemon has decided to stop; no more registrations.
    retired: bool,
    /// The user asked for the stop, as opposed to every shell going away.
    cancelled: bool,
}

impl Clients {
    fn register(&mut self, pid: i32, wants_signal: bool, tty: Option<&str>) -> bool {
        if self.retired {
            return false;
        }
        self.shells.retain(|(s, ..)| s.alive());
        if self.shells.iter().any(|(s, ..)| s.pid == pid) {
            return true;
        }
        let Some(shell) = Watched::open(pid) else {
            return false;
        };
        self.shells
            .push((shell, wants_signal, tty.and_then(Bar::open)));
        self.empty_since = None;
        true
    }

    /// Drop dead shells and retire once none has been left for a while.
    fn reap(&mut self, socket_path: &Path) {
        self.shells.retain(|(s, ..)| s.alive());
        if !self.shells.is_empty() {
            self.empty_since = None;
        } else if self.empty_since.get_or_insert_with(Instant::now).elapsed() >= ORPHAN_GRACE {
            self.retire(socket_path);
        }
    }

    /// Remove the socket under the lock, so the next `start` makes a new daemon.
    fn retire(&mut self, socket_path: &Path) {
        if !self.retired {
            self.retired = true;
            let _ = remove_file(socket_path);
        }
    }
}

const PTY_WINSIZE: Winsize = Winsize {
    ws_row: 24,
    ws_col: 80,
    ws_xpixel: 0,
    ws_ypixel: 0,
};

pub fn get_runtime_dir(envrc_dir: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    envrc_dir.hash(&mut hasher);
    let dir_hash = hasher.finish();

    let cache_base = env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            env::var("HOME")
                .map(|h| PathBuf::from(h).join(".cache"))
                .unwrap_or_else(|_| PathBuf::from("/tmp"))
        });

    cache_base
        .join("direnv-instant")
        .join(format!("{:x}", dir_hash))
}

pub fn get_socket_path(envrc_dir: &Path) -> PathBuf {
    get_runtime_dir(envrc_dir).join("daemon.sock")
}

fn create_temp_file(runtime_dir: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    let template = runtime_dir.join(format!("{}.XXXXXX", prefix));
    let mut bytes = template.into_os_string().into_vec();
    bytes.push(0); // null terminator

    let fd = unsafe { libc::mkstemp(bytes.as_mut_ptr().cast()) };
    if fd == -1 {
        return Err(std::io::Error::last_os_error());
    }

    // Close the fd immediately - daemon will reopen and handle cleanup
    unsafe { libc::close(fd) };

    bytes.pop(); // remove null terminator
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

pub struct DaemonContext {
    pub parent_pid: i32,
    pub tty: Option<String>,
    pub envrc_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub env_file: PathBuf,
    pub stderr_file: PathBuf,
    pub temp_file: PathBuf,
    pub temp_stderr: PathBuf,
    pub multiplexer: Option<Multiplexer>,
    pub shell: Shell,
}

impl DaemonContext {
    pub fn new(parent_pid: i32, envrc_dir: PathBuf, shell: Shell) -> std::io::Result<Self> {
        let runtime_dir = get_runtime_dir(&envrc_dir);

        // Create runtime directory if it doesn't exist (needed for mkstemp)
        std::fs::create_dir_all(&runtime_dir)?;
        // Ensure owner-only permissions even if directory already exists
        std::fs::set_permissions(&runtime_dir, PermissionsExt::from_mode(0o700))?;

        Ok(Self {
            parent_pid,
            tty: None,
            socket_path: runtime_dir.join("daemon.sock"),
            env_file: runtime_dir.join("env"),
            stderr_file: runtime_dir.join("env.stderr"),
            // Filled in by create_temp_files() in the daemon process, so
            // per-prompt "already running" starts don't leak temp files.
            temp_file: PathBuf::new(),
            temp_stderr: PathBuf::new(),
            runtime_dir,
            envrc_dir,
            multiplexer: Multiplexer::detect(),
            shell,
        })
    }

    fn create_temp_files(&mut self) -> std::io::Result<()> {
        self.temp_file = create_temp_file(&self.runtime_dir, "env")?;
        self.temp_stderr = create_temp_file(&self.runtime_dir, "env_stderr")?;
        Ok(())
    }
}

fn write_state(ctx: &DaemonContext, state: &str, log: &Path) {
    let tmp = ctx.runtime_dir.join("state.tmp");
    let body = format!("{}\n{}\n{}\n", std::process::id(), state, log.display());
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, ctx.runtime_dir.join("state"));
    }
}

struct Cleanup<'a>(&'a DaemonContext);
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let ctx = self.0;
        // Clean up temp files if they weren't renamed
        let _ = remove_file(&ctx.temp_file);
        let _ = remove_file(&ctx.temp_stderr);
    }
}

fn send_daemon_message(socket_path: &Path, message: &str) -> std::io::Result<()> {
    UnixStream::connect(socket_path).and_then(|mut stream| stream.write_all(message.as_bytes()))
}

/// Register a shell with a running daemon. False if there is none to join.
pub fn register_shell(socket_path: &Path, shell_pid: i32, shell: Shell) -> bool {
    let wants_signal = u8::from(shell != Shell::Nushell);
    let ask = || -> std::io::Result<bool> {
        let mut stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.write_all(
            format!(
                "REGISTER {shell_pid} {wants_signal} {}\n",
                current_tty().unwrap_or_default()
            )
            .as_bytes(),
        )?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply)?;
        Ok(reply == "OK\n")
    };
    ask().unwrap_or(false)
}

/// Force the daemon to stop, regardless of which shells are registered.
pub fn stop_daemon(socket_path: &Path) {
    let _ = send_daemon_message(socket_path, "STOP\n");
}

/// Detach one shell from the daemon. The daemon only stops once no
/// registered shells remain, so one shell exiting doesn't kill an
/// evaluation other shells still wait on (issue #130).
pub fn detach_daemon(socket_path: &Path, shell_pid: i32) {
    let _ = send_daemon_message(socket_path, &format!("STOP {shell_pid}\n"));
}

pub fn start_daemon(direnv_cmd: &str, mut ctx: DaemonContext) {
    // Check if daemon already running
    if ctx.socket_path.exists() {
        if UnixStream::connect(&ctx.socket_path).is_ok() {
            return; // Already running
        }
        let _ = remove_file(&ctx.socket_path); // Stale socket
    }

    // Look this up before stdio is redirected away from the terminal.
    ctx.tty = current_tty();

    let Ok((ready_rx, ready_tx)) = pipe() else {
        eprintln!("direnv-instant: Failed to create pipe");
        return;
    };

    match unsafe { fork() } {
        Ok(ForkResult::Parent { child }) => {
            drop(ready_tx);
            let _ = waitpid(child, None);
            // The shell is blocked on us, so its PID is still its own.
            let mut fds = FdSet::new();
            fds.insert(ready_rx.as_fd());
            let mut timeout = TimeVal::milliseconds(HANDSHAKE_TIMEOUT.as_millis() as i64);
            let _ = select(None, Some(&mut fds), None, None, Some(&mut timeout));
        }
        Ok(ForkResult::Child) => {
            drop(ready_rx);
            setsid().expect("Failed to setsid");
            // Double fork to fully daemonize
            match unsafe { fork() } {
                Ok(ForkResult::Parent { .. }) => std::process::exit(0),
                Ok(ForkResult::Child) => {
                    // Redirect stdin, stdout, stderr to detach from parent
                    let devnull = File::open("/dev/null").expect("Failed to open /dev/null");
                    dup2_stdin(&devnull).expect("Failed to redirect stdin");

                    // For debugging, allow redirecting to a log file instead of /dev/null
                    if let Ok(debug_log) = env::var("DIRENV_INSTANT_DEBUG_LOG") {
                        if let Ok(logfile) = File::create(&debug_log) {
                            dup2_stdout(&logfile).ok();
                            dup2_stderr(&logfile).ok();
                        }
                    } else {
                        dup2_stdout(&devnull).expect("Failed to redirect stdout");
                        dup2_stderr(&devnull).expect("Failed to redirect stderr");
                    }

                    run_direnv(direnv_cmd, &mut ctx, ready_tx);
                }
                Err(e) => {
                    eprintln!("direnv-instant: Second fork failed: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("direnv-instant: First fork failed: {}", e);
            std::process::exit(1);
        }
    }
}

pub fn direnv_export_command(direnv_cmd: &str, shell: Shell) -> Command {
    let mut cmd = Command::new(direnv_cmd);
    cmd.args(["export", shell.direnv_export_arg()]);
    cmd
}

fn handle_socket_commands(
    listener: UnixListener,
    socket_path: PathBuf,
    clients: Arc<Mutex<Clients>>,
    pty_master: Arc<Mutex<Option<OwnedFd>>>,
) {
    // One thread per connection: an attached viewer holds its connection open.
    for stream in listener.incoming().flatten() {
        let (socket_path, clients, pty_master) =
            (socket_path.clone(), clients.clone(), pty_master.clone());
        thread::spawn(move || handle_connection(stream, &socket_path, &clients, &pty_master));
    }
}

fn handle_connection(
    mut stream: UnixStream,
    socket_path: &Path,
    clients: &Mutex<Clients>,
    pty_master: &Mutex<Option<OwnedFd>>,
) {
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_ok() {
        if let Some(rest) = line.strip_prefix("REGISTER ") {
            let mut args = rest.split_whitespace();
            let pid = args.next().and_then(|p| p.parse::<i32>().ok());
            let wants_signal = args.next() == Some("1");
            let tty = args.next();
            let ok = pid.is_some_and(|pid| {
                let mut c = clients.lock().expect("Failed to lock");
                c.register(pid, wants_signal, tty)
            });
            let _ = stream.write_all(if ok { b"OK\n" } else { b"ERR\n" });
        } else if let Some(stripped) = line.strip_prefix("STOP ") {
            // Pid-scoped stop: ignore pids we never registered, shut
            // down when the last registered shell detaches.
            if let Ok(pid) = stripped.trim().parse::<i32>() {
                let mut c = clients.lock().expect("Failed to lock");
                if let Some(i) = c.shells.iter().position(|(s, ..)| s.pid == pid) {
                    c.shells.remove(i);
                    if c.shells.is_empty() {
                        c.retire(socket_path);
                    }
                }
            }
        } else if line.starts_with("STOP") {
            let mut c = clients.lock().expect("Failed to lock");
            c.cancelled = true;
            c.retire(socket_path);
        } else if line.starts_with("WATCH") {
            // Send PTY master fd to watch command via SCM_RIGHTS
            if let Some(ref owned_fd) = *pty_master.lock().expect("Failed to lock") {
                let iov = [IoSlice::new(b"OK\n")];
                let fds = [owned_fd.as_raw_fd()];
                let cmsg = ControlMessage::ScmRights(&fds);
                if let Err(e) =
                    sendmsg::<()>(stream.as_raw_fd(), &iov, &[cmsg], MsgFlags::empty(), None)
                {
                    eprintln!(
                        "direnv-instant: Failed to send PTY fd to WATCH client: {}",
                        e
                    );
                }
            } else {
                // PTY master not available, send error response
                eprintln!("direnv-instant: WATCH requested but PTY master not available");
                let iov = [IoSlice::new(b"ERR\n")];
                if let Err(e) =
                    sendmsg::<()>(stream.as_raw_fd(), &iov, &[], MsgFlags::empty(), None)
                {
                    eprintln!(
                        "direnv-instant: Failed to send error response to WATCH client: {}",
                        e
                    );
                }
            }
        }
    }
}

fn run_direnv(direnv_cmd: &str, ctx: &mut DaemonContext, ready: OwnedFd) {
    if let Err(e) = ctx.create_temp_files() {
        eprintln!("direnv-instant: Failed to create temp files: {}", e);
        std::process::exit(1);
    }
    let _cleanup = Cleanup(ctx);

    let listener = UnixListener::bind(&ctx.socket_path).expect("Failed to bind socket");
    let clients = Arc::new(Mutex::new(Clients::default()));
    clients.lock().expect("Failed to lock").register(
        ctx.parent_pid,
        ctx.shell != Shell::Nushell,
        ctx.tty.as_deref(),
    );
    write_state(ctx, "loading", &ctx.temp_stderr);
    let _ = write(&ready, b"1");
    drop(ready);
    let pty_master: Arc<Mutex<Option<OwnedFd>>> = Arc::new(Mutex::new(None));

    let (clients_clone, pty_clone) = (clients.clone(), pty_master.clone());
    let socket_path = ctx.socket_path.clone();
    thread::spawn(move || handle_socket_commands(listener, socket_path, clients_clone, pty_clone));

    match unsafe { forkpty(Some(&PTY_WINSIZE), None) } {
        Ok(ForkptyResult::Parent { child, master }) => {
            parent_process(child, master, clients, ctx, pty_master)
        }
        Ok(ForkptyResult::Child) => child_process(direnv_cmd, &ctx.temp_file, ctx.shell),
        Err(e) => {
            eprintln!("direnv-instant: forkpty failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn child_process(direnv_cmd: &str, temp_file: &Path, shell: Shell) -> ! {
    let mut command = direnv_export_command(direnv_cmd, shell);

    // Set up stdout redirection - if this fails, write error to stderr (PTY)
    let stdout_file = match File::create(temp_file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("direnv-instant: Failed to create output file: {}", e);
            std::process::exit(1);
        }
    };

    command.stdout(Stdio::from(stdout_file));
    // Let stderr go through PTY (so direnv thinks it's a terminal)

    // Execute direnv - if this fails, write error to stderr (PTY)
    let status = match command.status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("direnv-instant: Failed to execute {}: {}", direnv_cmd, e);
            std::process::exit(1);
        }
    };

    std::process::exit(status.code().unwrap_or(1));
}

fn copy_pty_to_logfile(
    master: &OwnedFd,
    log_file: &mut File,
    clients: &Mutex<Clients>,
    ctx: &DaemonContext,
    child: Pid,
    status: &mut Option<WaitStatus>,
) -> bool {
    let mux_delay_ms = mux::mux_delay_ms();

    let mut buf = [0u8; 8192];
    let mut total_bytes = 0;
    let mut mux_spawned = false;
    let start = Instant::now();

    loop {
        {
            let mut c = clients.lock().expect("Failed to lock");
            c.reap(&ctx.socket_path);
            if c.retired {
                return false;
            }
            if start.elapsed() >= PROGRESS_DELAY {
                for bar in c.shells.iter_mut().filter_map(|s| s.2.as_mut()) {
                    bar.busy();
                }
            }
        }

        // Jobs that ignore SIGINT can hold the PTY open after Ctrl-C, so
        // don't rely on EOF to notice that the build was interrupted.
        if status.is_none() {
            *status = waitpid(child, Some(WaitPidFlag::WNOHANG))
                .ok()
                .filter(|s| *s != WaitStatus::StillAlive);
        }
        if was_interrupted(*status) {
            return true;
        }

        let mut fds = FdSet::new();
        fds.insert(master.as_fd());
        let mut timeout = TimeVal::milliseconds(100);

        match select(None, Some(&mut fds), None, None, Some(&mut timeout)) {
            Ok(_) if fds.contains(master.as_fd()) => match read(master, &mut buf) {
                Ok(0) | Err(Errno::EIO) => return true,
                Ok(n) => {
                    total_bytes += n;
                    let _ = log_file.write_all(&buf[..n]);
                    let _ = log_file.flush();
                }
                Err(e) => {
                    eprintln!("direnv-instant: PTY read error: {}", e);
                    return true;
                }
            },
            Err(e) => {
                eprintln!("direnv-instant: PTY select error: {}", e);
                return true;
            }
            _ => {
                // Timeout elapsed, check if we should spawn the multiplexer
                let elapsed_ms = start.elapsed().as_millis() as u64;
                if !mux_spawned
                    && elapsed_ms >= mux_delay_ms
                    && total_bytes > 0
                    && let Some(multiplexer) = ctx.multiplexer
                {
                    if let Err(e) = multiplexer.spawn(ctx) {
                        eprintln!(
                            "direnv-instant: Failed to spawn {:?} watch pane: {}",
                            multiplexer, e
                        );
                    }
                    mux_spawned = true;
                }
                continue;
            }
        }
    }
}

fn finish_progress(clients: &Mutex<Clients>, failed: bool, notice: Option<&str>) {
    let mut shells = std::mem::take(&mut clients.lock().expect("Failed to lock").shells);
    if let Some(text) = notice {
        for bar in shells.iter_mut().filter_map(|s| s.2.as_mut()) {
            bar.notify(text);
        }
    }
    if failed {
        for bar in shells.iter_mut().filter_map(|s| s.2.as_mut()) {
            bar.error();
        }
        if shells
            .iter()
            .any(|s| s.2.as_ref().is_some_and(Bar::shows_progress))
        {
            thread::sleep(ERROR_LINGER);
        }
    }
}

fn was_interrupted(status: Option<WaitStatus>) -> bool {
    matches!(status, Some(WaitStatus::Signaled(_, Signal::SIGINT, _)))
}

/// The PTY child leads its own session, so its group holds the whole build.
fn kill_build(child: Pid) {
    let _ = killpg(child, Signal::SIGTERM);
    for _ in 0..20 {
        let _ = waitpid(child, Some(WaitPidFlag::WNOHANG));
        if killpg(child, None).is_err() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = killpg(child, Signal::SIGKILL);
    let _ = waitpid(child, None);
}

fn parent_process(
    child: Pid,
    master: OwnedFd,
    clients: Arc<Mutex<Clients>>,
    ctx: &DaemonContext,
    pty_master: Arc<Mutex<Option<OwnedFd>>>,
) {
    let started = Instant::now();
    // Store PTY master fd for WATCH command (duplicate it to keep it alive)
    *pty_master.lock().expect("Failed to lock") = master.try_clone().ok();

    // Create temp stderr file for writing direnv PTY output
    let mut log_file = match File::create(&ctx.temp_stderr) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("direnv-instant: Failed to create stderr log file: {}", e);
            let _ = kill(child, Signal::SIGTERM);
            std::process::exit(1);
        }
    };

    let (completed, early_status) = {
        let mut status = None;
        let done = copy_pty_to_logfile(&master, &mut log_file, &clients, ctx, child, &mut status);
        (done, status)
    };
    if !completed {
        clients.lock().expect("Failed to lock").shells.clear();
        kill_build(child);
        let _ = std::fs::copy(&ctx.temp_stderr, ctx.runtime_dir.join("build.log"));
        // Abandoned builds restart on the next visit; cancelled ones do not.
        let cancelled = clients.lock().expect("Failed to lock").cancelled;
        // A newer daemon may own the state file by now.
        if !ctx.socket_path.exists() {
            let state = if cancelled { "cancelled" } else { "abandoned" };
            write_state(ctx, state, Path::new(""));
        }
        return;
    }

    let status = early_status.or_else(|| waitpid(child, None).ok());
    let success = matches!(status, Some(WaitStatus::Exited(_, 0)));
    let interrupted = was_interrupted(status);
    if interrupted {
        kill_build(child);
    }

    // Check if stderr file has actual content (not just empty file we created)
    let has_stderr = ctx
        .temp_stderr
        .metadata()
        .map(|m| m.len() > 0)
        .unwrap_or(false);

    if has_stderr {
        let _ = std::fs::rename(&ctx.temp_stderr, &ctx.stderr_file);
    }
    // Otherwise Cleanup Drop will remove it

    // Only rename env file on success and if it has content
    let has_env = success
        && ctx
            .temp_file
            .metadata()
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    if has_env {
        let _ = std::fs::rename(&ctx.temp_file, &ctx.env_file);
    }
    // Otherwise Cleanup Drop will remove it

    let state = match (interrupted, success, has_env) {
        (true, _, _) => "cancelled",
        (_, false, _) => "failed",
        (_, true, true) => "loaded",
        (_, true, false) => "unchanged",
    };
    let log: &Path = if has_stderr {
        &ctx.stderr_file
    } else {
        Path::new("")
    };
    write_state(ctx, state, log);
    // `ready` marks the last good load, so refreshes stay quiet.
    let ready = ctx.runtime_dir.join("ready");
    let slow = started.elapsed() >= Duration::from_millis(mux_delay_ms());
    if has_stderr && (!success || slow || !ready.exists()) {
        let _ = std::fs::copy(&ctx.stderr_file, ctx.runtime_dir.join("build.log"));
    }
    if success {
        let _ = std::fs::write(&ready, "");
    } else {
        let _ = remove_file(&ready);
    }

    // Retire first, so nobody joins a daemon that is about to exit.
    clients
        .lock()
        .expect("Failed to lock")
        .retire(&ctx.socket_path);

    // Notify shells if we have anything to show
    if has_stderr || has_env {
        let c = clients.lock().expect("Failed to lock");
        for (shell, wants_signal, _) in &c.shells {
            if *wants_signal {
                shell.signal(Signal::SIGUSR1);
            }
        }
    }

    let took = started.elapsed();
    let notice = notify_after().filter(|after| took >= *after).and_then(|_| {
        let dir = ctx.envrc_dir.file_name()?.to_string_lossy().into_owned();
        let what = match state {
            "failed" => "failed",
            "cancelled" => return None,
            _ => "ready",
        };
        Some(format!("{dir} {what} after {}s", took.as_secs()))
    });
    finish_progress(&clients, state == "failed", notice.as_deref());
}
