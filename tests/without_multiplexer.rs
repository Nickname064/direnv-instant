//! Without a multiplexer, or with `DIRENV_NO_MULTIPLEXER`, `start` returns at
//! once and the daemon loads in the background.

mod common;
use common::*;
use std::ffi::OsString;
use std::thread::sleep;
use std::time::{Duration, Instant};

fn assert_background(extra: &[(&str, &str)]) {
    let sb = Sandbox::new("sleep 3\n").unwrap();
    let mut env = sb.base_env();
    for (k, v) in extra {
        env.insert((*k).into(), OsString::from(v));
    }

    // Stands in for the shell, which the daemon signals when done.
    let mut shell = std::process::Command::new("sh")
        .args(["-c", "trap '' USR1; exec sleep 60"])
        .spawn()
        .unwrap();
    env.insert(
        "DIRENV_INSTANT_SHELL_PID".into(),
        shell.id().to_string().into(),
    );
    sleep(Duration::from_millis(200));

    let t0 = Instant::now();
    let out = sb.run(&["start"], &env).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2), "start blocked");
    assert!(String::from_utf8_lossy(&out.stdout).contains("__DIRENV_INSTANT_ENV_FILE"));

    sleep(Duration::from_millis(200));
    let status = sb.run(&["status"], &env).unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("loading"));
    shell.kill().unwrap();
    shell.wait().unwrap();
}

#[test]
fn no_multiplexer_loads_in_the_background() {
    assert_background(&[]);
}

#[test]
fn opting_out_ignores_a_detected_multiplexer() {
    assert_background(&[("TMUX", "unused"), ("DIRENV_NO_MULTIPLEXER", "1")]);
}
