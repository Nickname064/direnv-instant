use crate::daemon::{get_runtime_dir, get_socket_path};
use crate::mux::mux_delay_ms;
use crate::nushell::json_escape;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

fn envrc_dir() -> Option<PathBuf> {
    env::current_dir()
        .ok()?
        .ancestors()
        .find(|d| d.join(".envrc").exists())
        .map(Path::to_path_buf)
}

fn read_state(runtime: &Path) -> Option<(String, String, PathBuf)> {
    let body = fs::read_to_string(runtime.join("state")).ok()?;
    let mut lines = body.lines();
    let id = lines.next()?.to_string();
    let state = lines.next()?.to_string();
    Some((id, state, PathBuf::from(lines.next().unwrap_or(""))))
}

/// A cancelled load stays cancelled until .envrc changes or a shell arrives.
pub fn is_cancelled(runtime: &Path) -> bool {
    let Some((_, state, _)) = read_state(runtime) else {
        return false;
    };
    let mtime = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok();
    state == "cancelled"
        && envrc_dir().and_then(|d| mtime(d.join(".envrc"))) <= mtime(runtime.join("state"))
}

/// Arriving in the directory is a request to try again.
pub fn forget_cancelled(runtime: &Path) {
    if read_state(runtime).is_some_and(|(_, state, _)| state == "cancelled") {
        let _ = fs::remove_file(runtime.join("state"));
    }
}

/// The last line of output, without colours: usually what is being built.
fn current_step(log: &str) -> String {
    let mut plain = String::new();
    let mut chars = log.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            plain.push(c);
        } else if chars.next() == Some('[') {
            chars.by_ref().find(|c| ('@'..='~').contains(c));
        }
    }
    plain
        .split(['\n', '\r'])
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.contains("is taking a while"))
        .map(|l| l.chars().take(100).collect())
        .unwrap_or_default()
}

pub fn status() {
    let Some(dir) = envrc_dir() else {
        println!("{{}}");
        return;
    };
    let runtime = get_runtime_dir(&dir);
    let Some((id, mut state, log)) = read_state(&runtime) else {
        println!("{{}}");
        return;
    };
    if state == "loading" && UnixStream::connect(get_socket_path(&dir)).is_err() {
        state = "abandoned".to_string();
    }
    // Slow: no good load since .envrc changed, or running long.
    let age = fs::metadata(runtime.join("state"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    let mtime = |p: PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok();
    let stale = mtime(runtime.join("ready")) < mtime(dir.join(".envrc"));
    let slow = stale || age.is_some_and(|a| a.as_millis() >= u128::from(mux_delay_ms()));
    let text = fs::read(&log).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    let loading = state == "loading";
    let elapsed = age.filter(|_| loading).map_or(0, |a| a.as_secs());
    let step = if loading {
        current_step(&text)
    } else {
        String::new()
    };
    println!(
        r#"{{"id":"{}","state":"{}","slow":{},"elapsed":{},"step":"{}","tail":"{}"}}"#,
        json_escape(&id),
        json_escape(&state),
        slow,
        elapsed,
        json_escape(&step),
        json_escape(&tail)
    );
}

pub fn attach() {
    let Some(dir) = envrc_dir() else {
        eprintln!("direnv-instant: no .envrc here");
        return;
    };
    let socket = get_socket_path(&dir);
    match read_state(&get_runtime_dir(&dir)) {
        Some((_, state, log)) if state == "loading" && UnixStream::connect(&socket).is_ok() => {
            eprintln!("Attached. Ctrl-C cancels, Ctrl-] detaches.");
            super::watch::run(&log, &socket);
        }
        _ => eprintln!("direnv-instant: nothing is loading (see `direnv-instant log`)"),
    }
}

/// Print the output of the running load, else of the last slow or failed one.
pub fn log() {
    let Some(dir) = envrc_dir() else {
        eprintln!("direnv-instant: no .envrc here");
        return;
    };
    let runtime = get_runtime_dir(&dir);
    let running = UnixStream::connect(get_socket_path(&dir)).is_ok();
    let path = match read_state(&runtime) {
        Some((_, _, path)) if running => path,
        _ => runtime.join("build.log"),
    };
    match fs::read(path) {
        Ok(bytes) => {
            let _ = std::io::stdout().write_all(&bytes);
        }
        Err(_) => eprintln!("direnv-instant: no log yet"),
    }
}
