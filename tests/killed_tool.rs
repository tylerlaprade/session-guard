mod common;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const FORGOTTEN: &str = "5b0c6b1e-0d7a-4c43-9d2e-6f1d2a3b4c5d";
const CRASHED: &str = "8e2f4a10-3c6d-4b7e-a1f2-0d9c8b7a6e5f";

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

fn register(root: &std::path::Path, session: &str, pid: u32) {
    let registered = Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .args([
            "register",
            "--tool",
            "claude",
            "--session-id",
            session,
            "--pid",
        ])
        .arg(pid.to_string())
        .arg("--directory")
        .arg(root)
        .env("HOME", root)
        .status()
        .unwrap();
    assert!(registered.success());
}

#[test]
fn a_kill_9_reads_as_a_crash_unless_the_session_was_forgotten_first() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".config/session-guard");
    let bin = root.join("bin");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(config.join("terminal"), "ghostty\n").unwrap();
    // The daemon follows Screen Time's lockouts through `log stream`; none is
    // reported here.
    fs::write(
        bin.join("log"),
        "#!/bin/sh\n[ \"$1\" = stream ] && exec sleep 60\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(bin.join("log"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(bin.join("osascript"), "#!/bin/sh\necho false\n").unwrap();
    fs::set_permissions(bin.join("osascript"), fs::Permissions::from_mode(0o755)).unwrap();
    let tool = || {
        Command::new(common::example("alacritty"))
            .env_remove("REX_BLOCK")
            .env_remove("REX_SESSION")
            .env_remove("REX_SERVER")
            .spawn()
            .unwrap()
    };
    let mut forgotten = tool();
    let mut crashed = tool();
    register(root, FORGOTTEN, forgotten.id());
    register(root, CRASHED, crashed.id());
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
    wait_for("the daemon to watch both tools", &daemon_log, || {
        daemon_log().contains("watching 2 live tools for a kill")
    });

    let forget = Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .arg("forget")
        .arg(forgotten.id().to_string())
        .env("HOME", root)
        .output()
        .unwrap();
    assert!(
        forget.status.success(),
        "{}",
        String::from_utf8_lossy(&forget.stderr)
    );
    forgotten.kill().unwrap();
    forgotten.wait().unwrap();
    crashed.kill().unwrap();
    crashed.wait().unwrap();
    // The watch handles exits in the order they come, so once the second kill
    // is judged, the first has been too.
    wait_for("the unmarked kill to be judged", &daemon_log, || {
        daemon_log().contains(&format!("claude {CRASHED} killed by signal 9"))
    });

    assert!(
        daemon_log().contains(&format!(
            "pid={} signal=9 kernel reason=unclassified (exit detail 0x00000000)",
            crashed.id()
        )),
        "{}",
        daemon_log()
    );
    assert!(!daemon_log().contains(FORGOTTEN), "{}", daemon_log());
    let records: Value =
        serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap()).unwrap();
    let ids: Vec<&str> = records
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [CRASHED], "{records}");
}
