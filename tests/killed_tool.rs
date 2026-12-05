mod common;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const SESSION: &str = "5b0c6b1e-0d7a-4c43-9d2e-6f1d2a3b4c5d";

struct Stopped(std::process::Child);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, log: &dyn Fn() -> String, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {}",
            log()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_kill_9_macos_did_not_log_as_a_memory_kill_ends_the_session_like_an_exit() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".config/session-guard");
    let bin = root.join("bin");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(config.join("terminal"), "ghostty\n").unwrap();
    // The daemon follows Screen Time's lockouts through `log stream`; none is
    // reported here. Its memory-kill check runs /usr/bin/log by full path.
    fs::write(
        bin.join("log"),
        "#!/bin/sh\n[ \"$1\" = stream ] && exec sleep 60\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(bin.join("log"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut tool = Command::new(common::example("alacritty")).spawn().unwrap();
    let registered = Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .args([
            "register",
            "--tool",
            "claude",
            "--session-id",
            SESSION,
            "--pid",
        ])
        .arg(tool.id().to_string())
        .arg("--directory")
        .arg(root)
        .env("HOME", root)
        .status()
        .unwrap();
    assert!(registered.success());
    let _daemon = Stopped(
        Command::new(env!("CARGO_BIN_EXE_session-guard"))
            .arg("daemon")
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("CLAUDE_CONFIG_DIR", root.join(".claude"))
            .env("CODEX_HOME", root.join(".codex"))
            .env_remove("REX_SERVER")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env(
                "SESSION_GUARD_SCREEN_NOTICES",
                format!(
                    "test.session-guard.{}",
                    root.file_name().unwrap().to_string_lossy()
                ),
            )
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let daemon_log = || fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
    wait_for("the daemon to watch the tool", &daemon_log, || {
        daemon_log().contains("watching 1 live tools for a kill")
    });

    tool.kill().unwrap();
    tool.wait().unwrap();
    wait_for("the kill to be judged", &daemon_log, || {
        daemon_log().contains("and not by macOS for memory: ended like an exit")
    });

    let records: Value =
        serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap()).unwrap();
    let record = records
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["session_id"] == SESSION);
    assert!(
        record.is_none_or(|record| record["state"] == "ending"),
        "{records}"
    );
    assert!(!daemon_log().contains("typed back into its tab"));
}
