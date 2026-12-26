mod common;
use common::*;
use std::ffi::OsString;
use std::thread::sleep;
use std::time::Duration;

#[test]
fn leaving_for_a_directory_without_envrc_stops_the_build() {
    for shell in ["bash", "nu"] {
        let sb = Sandbox::new("sleep 30\n").unwrap();
        let mut env = sb.base_env();
        env.insert("TMUX".into(), OsString::from("unused"));
        env.insert("DIRENV_INSTANT_SHELL".into(), OsString::from(shell));
        let mut fake = std::process::Command::new("sh")
            .args(["-c", "trap '' USR1; exec sleep 60"])
            .spawn()
            .unwrap();
        env.insert(
            "DIRENV_INSTANT_SHELL_PID".into(),
            fake.id().to_string().into(),
        );
        assert!(sb.run(&["start"], &env).unwrap().status.success());
        sleep(Duration::from_secs(1));
        let status = sb.run(&["status"], &env).unwrap();
        assert!(String::from_utf8_lossy(&status.stdout).contains("loading"));

        // The same shell, now in a directory with no .envrc above it.
        let envrc = std::fs::read(sb.dir.join(".envrc")).unwrap();
        std::fs::remove_file(sb.dir.join(".envrc")).unwrap();
        env.insert("__DIRENV_INSTANT_CURRENT_DIR".into(), sb.dir.clone().into());
        sb.run(&["start"], &env).unwrap();
        sleep(Duration::from_secs(3));
        std::fs::write(sb.dir.join(".envrc"), envrc).unwrap();
        let status = sb.run(&["status"], &env).unwrap();
        let status = String::from_utf8_lossy(&status.stdout).into_owned();
        fake.kill().unwrap();
        fake.wait().unwrap();
        assert!(status.contains("abandoned"), "{shell}: {status}");
    }
}
