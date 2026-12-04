use serde_json::{Value, json};
use std::fs;
use std::process::Command;

const ID: &str = "7a248d2c-865f-4829-af1b-2bee5f0c2b48";

#[test]
fn activity_hooks_and_registration_share_the_same_exact_process_owner() {
    let home = tempfile::tempdir().unwrap();
    let register = || {
        let status = Command::new(env!("CARGO_BIN_EXE_session-guard"))
            .args([
                "register",
                "--tool",
                "codex",
                "--session-id",
                ID,
                "--pid",
                &std::process::id().to_string(),
                "--directory",
            ])
            .arg(home.path())
            .env("HOME", home.path())
            .status()
            .unwrap();
        assert!(status.success());
    };
    register();
    let hook = |event, turn, tool_id| {
        use std::io::Write;
        let mut child = Command::new(env!("CARGO_BIN_EXE_session-guard"))
            .arg("activity")
            .env("HOME", home.path())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(json!({"session_id":ID,"hook_event_name":event,"turn_id":turn,"tool_use_id":tool_id}).to_string().as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        let records: Value = serde_json::from_slice(
            &fs::read(
                home.path()
                    .join(".config/session-guard/active-sessions.json"),
            )
            .unwrap(),
        )
        .unwrap();
        records[0]["activity"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(hook("UserPromptSubmit", "a", ""), "unknown");
    assert_eq!(hook("PreToolUse", "a", "tool-1"), "waiting");
    assert_eq!(hook("PostToolUse", "a", "tool-1"), "working");
    register();
    assert_eq!(hook("Interrupt", "a", ""), "stopped");
    assert_eq!(hook("PostToolUse", "a", "tool-1"), "stopped");
    assert_eq!(hook("UserPromptSubmit", "b", ""), "unknown");
    assert_eq!(hook("Stop", "a", ""), "unknown");
    assert_eq!(hook("PreToolUse", "b", "tool-2"), "waiting");
    assert_eq!(hook("PreToolUse", "b", "tool-3"), "waiting");
    assert_eq!(hook("PostToolUse", "b", "tool-2"), "waiting");
    assert_eq!(hook("PostToolUse", "b", "tool-3"), "working");
    assert_eq!(hook("PermissionRequest", "b", "tool-4"), "waiting");
    assert_eq!(hook("Stop", "b", ""), "idle");
}

#[test]
#[ignore = "only runs as the tool of the registration test below"]
fn stand_in_tool() {
    std::thread::sleep(std::time::Duration::from_secs(30));
}

#[test]
fn registration_without_a_shell_pid_takes_the_owning_shell_from_the_tool_process() {
    let home = tempfile::tempdir().unwrap();
    let register = |tool_pid: u32| {
        let status = Command::new(env!("CARGO_BIN_EXE_session-guard"))
            .args([
                "register",
                "--tool",
                "opencode",
                "--session-id",
                ID,
                "--pid",
            ])
            .arg(tool_pid.to_string())
            .arg("--directory")
            .arg(home.path())
            .env("HOME", home.path())
            .status()
            .unwrap();
        assert!(status.success());
        let records: Value = serde_json::from_slice(
            &fs::read(
                home.path()
                    .join(".config/session-guard/active-sessions.json"),
            )
            .unwrap(),
        )
        .unwrap();
        records[0]["shell_pid"].clone()
    };
    // macOS hides a platform binary's environment from other processes, and a
    // stand-in that starts children leaves them dying after it is reaped, so
    // the tool is this test binary parked in `stand_in_tool`.
    let tool = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "stand_in_tool", "--ignored"])
            .stdout(std::process::Stdio::null());
        command
    };
    let stop = |mut tool: std::process::Child| {
        tool.kill().unwrap();
        tool.wait().unwrap();
    };
    let running = tool().spawn().unwrap();
    assert_eq!(register(running.id()), json!(std::process::id()));
    stop(running);
}
