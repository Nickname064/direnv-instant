//! Nushell entry point for `start`. The nu hook cannot react to SIGUSR1
//! (no trap primitive) nor `source` dynamic command output (parse-time
//! const path required), so the binary emits a single compact JSON
//! record describing internal var changes and the hook applies it via
//! `load-env` / `hide-env`. Direnv's own export goes to `env_file` as
//! `direnv export json` so the hook can parse it directly.

use crate::daemon::{
    DaemonContext, detach_daemon, direnv_export_command, get_socket_path, register_shell,
    start_daemon,
};
use crate::shell::Shell;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub fn run(parent_pid: i32, find_envrc: impl FnOnce() -> Option<PathBuf>) {
    let direnv = "direnv";
    let mut state: Vec<(&str, Option<String>)> = Vec::new();

    let envrc_dir = match find_envrc() {
        Some(dir) => dir,
        None => {
            if let Ok(current) = env::var("__DIRENV_INSTANT_CURRENT_DIR") {
                detach_daemon(&get_socket_path(&PathBuf::from(current)), parent_pid);
            }
            state.push(("__DIRENV_INSTANT_CURRENT_DIR", None));
            // direnv emits unset directives for previously-set vars; capture
            // those to a per-pid file so the hook can apply them.
            if let Some(p) = capture_direnv_export(direnv, false, None) {
                state.push(("__DIRENV_INSTANT_ENV_FILE", Some(p.display().to_string())));
            }
            emit_record(&state);
            return;
        }
    };

    let previous = env::var("__DIRENV_INSTANT_CURRENT_DIR")
        .ok()
        .map(PathBuf::from);
    let arriving = previous.as_ref() != Some(&envrc_dir);
    if let Some(cd) = previous.filter(|_| arriving) {
        detach_daemon(&get_socket_path(&cd), parent_pid);
    }
    state.push((
        "__DIRENV_INSTANT_CURRENT_DIR",
        Some(envrc_dir.display().to_string()),
    ));

    let ctx = match DaemonContext::new(parent_pid, envrc_dir, Shell::Nushell) {
        Ok(ctx) => ctx,
        Err(e) => {
            eprintln!("direnv-instant: Failed to create runtime dir: {}", e);
            emit_record(&state);
            return;
        }
    };
    state.push((
        "__DIRENV_INSTANT_ENV_FILE",
        Some(ctx.env_file.display().to_string()),
    ));
    state.push((
        "__DIRENV_INSTANT_STDERR_FILE",
        Some(ctx.stderr_file.display().to_string()),
    ));

    if arriving {
        crate::commands::status::forget_cancelled(&ctx.runtime_dir);
    }
    let already_running = register_shell(&ctx.socket_path, parent_pid, Shell::Nushell);
    emit_record(&state);
    if !already_running && !crate::commands::status::is_cancelled(&ctx.runtime_dir) {
        start_daemon(direnv, ctx);
    }
}

fn emit_record(state: &[(&str, Option<String>)]) {
    use std::fmt::Write;

    let mut record = String::from("{");
    for (i, (k, v)) in state.iter().enumerate() {
        if i > 0 {
            record.push(',');
        }
        let _ = match v {
            Some(s) => write!(record, r#""{}":"{}""#, json_escape(k), json_escape(s)),
            None => write!(record, r#""{}":null"#, json_escape(k)),
        };
    }
    record.push('}');
    crate::shell::emit(format_args!("{}", record));
}

/// Run `direnv export json` and write its stdout to *target*, or to a
/// per-pid temp file if None. Returns the file path on success.
fn capture_direnv_export(
    direnv: &str,
    show_errors: bool,
    target: Option<&Path>,
) -> Option<PathBuf> {
    let mut cmd = direnv_export_command(direnv, Shell::Nushell);
    cmd.stderr(if show_errors {
        Stdio::inherit()
    } else {
        Stdio::null()
    });
    let out = cmd.output().ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let path = match target {
        Some(p) => p.to_path_buf(),
        None => std::env::temp_dir().join(format!("direnv-instant-nu-{}.json", std::process::id())),
    };
    std::fs::write(&path, &out.stdout).ok()?;
    Some(path)
}

/// Minimal JSON string escape (no dep on serde_json).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
