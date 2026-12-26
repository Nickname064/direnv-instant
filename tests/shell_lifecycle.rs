//! The build lives exactly as long as some registered shell does.

mod common;
use common::*;
use std::ffi::OsString;
use std::fs;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::Duration;

fn shell() -> Child {
    Command::new("sleep").arg("60").spawn().unwrap()
}

/// Kill a fake shell without reaping it until the end, as a closed pane would.
fn close(c: &mut Child) {
    c.kill().unwrap();
    c.wait().unwrap();
}

fn alive(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .is_ok_and(|s| !s.rsplit_once(')').unwrap().1.trim().starts_with('Z'))
}

#[test]
#[cfg(target_os = "linux")]
fn build_stops_only_after_last_shell_closes() {
    // The build ignores SIGTERM, so this also covers the SIGKILL fallback.
    let sb = Sandbox::with_envrc(|dir| {
        format!(
            "trap '' TERM HUP\nsleep 30 &\necho $! > {}/pid\nwait\n",
            dir.display()
        )
    })
    .unwrap();
    let (mut a, mut b) = (shell(), shell());
    for s in [&a, &b] {
        let mut env = sb.base_env();
        env.insert("DIRENV_INSTANT_SHELL".into(), OsString::from("nu"));
        env.insert("DIRENV_INSTANT_SHELL_PID".into(), s.id().to_string().into());
        assert!(sb.run(&["start"], &env).unwrap().status.success());
    }
    sleep(Duration::from_secs(1));
    let pid = fs::read_to_string(sb.dir.join("pid")).unwrap();

    close(&mut a);
    sleep(Duration::from_secs(2));
    assert!(alive(&pid), "build died while a shell was still open");

    close(&mut b);
    sleep(Duration::from_secs(5));
    assert!(!alive(&pid), "build survived its last shell");
}

#[test]
#[cfg(target_os = "linux")]
fn ctrl_c_also_kills_jobs_that_ignore_sigint() {
    // `&` jobs in scripts ignore SIGINT, and these ignore SIGHUP as well. One
    // keeps the terminal open, the other redirects away from it.
    let sb = Sandbox::with_envrc(|dir| {
        let d = dir.display();
        format!(
            "trap '' HUP\nsleep 30 &\necho $! > {d}/held\nsleep 30 >/dev/null 2>&1 &\necho $! > {d}/detached\nsleep 30\n"
        )
    })
    .unwrap();
    let mut s = shell();
    let mut env = sb.base_env();
    env.insert("DIRENV_INSTANT_SHELL".into(), OsString::from("nu"));
    env.insert("DIRENV_INSTANT_SHELL_PID".into(), s.id().to_string().into());
    assert!(sb.run(&["start"], &env).unwrap().status.success());
    sleep(Duration::from_secs(1));
    let held = fs::read_to_string(sb.dir.join("held")).unwrap();
    let detached = fs::read_to_string(sb.dir.join("detached")).unwrap();

    // What the terminal does on Ctrl-C: SIGINT to the whole foreground group.
    let stat = fs::read_to_string(format!("/proc/{}/stat", held.trim())).unwrap();
    let fields = stat.rsplit_once(')').unwrap().1;
    let pgrp = fields.split_whitespace().nth(2).unwrap();
    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pgrp.parse().unwrap()),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    sleep(Duration::from_secs(4));

    let status = sb.run(&["status"], &env).unwrap();
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    close(&mut s);
    assert!(!alive(&held), "job holding the terminal survived: {status}");
    assert!(!alive(&detached), "redirected job survived: {status}");
    assert!(status.contains(r#""state":"cancelled""#), "{status}");
}

#[test]
#[cfg(target_os = "linux")]
fn cancelled_load_restarts_when_a_shell_comes_back() {
    let sb =
        Sandbox::with_envrc(|dir| format!("echo $$ > {}/pid\nsleep 30\n", dir.display())).unwrap();
    let mut s = shell();
    let mut env = sb.base_env();
    env.insert("DIRENV_INSTANT_SHELL".into(), OsString::from("nu"));
    env.insert("DIRENV_INSTANT_SHELL_PID".into(), s.id().to_string().into());
    let start = |env: &_| {
        assert!(sb.run(&["start"], env).unwrap().status.success());
        sleep(Duration::from_secs(1));
    };
    let state =
        |env: &_| String::from_utf8_lossy(&sb.run(&["status"], env).unwrap().stdout).into_owned();
    start(&env);
    let pid = fs::read_to_string(sb.dir.join("pid")).unwrap();
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim())).unwrap();
    let pgrp = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(2)
        .unwrap();
    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pgrp.parse().unwrap()),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    sleep(Duration::from_secs(3));

    // Still in the directory: stays cancelled.
    let mut inside = env.clone();
    inside.insert("__DIRENV_INSTANT_CURRENT_DIR".into(), sb.dir.clone().into());
    start(&inside);
    let stayed = state(&env);
    // Coming from elsewhere: starts again.
    start(&env);
    let returned = state(&env);
    close(&mut s);
    assert!(stayed.contains(r#""state":"cancelled""#), "{stayed}");
    assert!(returned.contains(r#""state":"loading""#), "{returned}");
}
