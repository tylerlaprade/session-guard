mod waiting;

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Fixture {
    home: tempfile::TempDir,
    daemon: Option<Child>,
    tools: Vec<Child>,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", home.path().join("osascript")).unwrap();
        Self {
            home,
            daemon: None,
            tools: Vec::new(),
        }
    }

    fn config(&self) -> PathBuf {
        self.home.path().join(".config/session-guard")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_session-guard"));
        command
            .env("HOME", self.home.path())
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env("CODEX_HOME", self.home.path().join(".codex"))
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.home.path().display()
                ),
            )
            .env_remove("REX_BLOCK")
            .env_remove("REX_SESSION")
            .env_remove("REX_SERVER")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn records(&self) -> Vec<Value> {
        serde_json::from_slice(&fs::read(self.config().join("active-sessions.json")).unwrap())
            .unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.config().join("daemon.log")).unwrap_or_default()
    }

    fn wait_for(&self, what: &str, mut ready: impl FnMut() -> bool) {
        waiting::until(what, Duration::from_secs(20), || {
            ready().then_some(()).ok_or_else(|| self.log())
        });
    }

    fn start_daemon(&mut self) {
        self.daemon = Some(self.command().arg("daemon").spawn().unwrap());
    }

    fn stop_daemon(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    fn register_tool(&mut self, tool: &str, id: &str) -> usize {
        let child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(
            self.command()
                .args([
                    "register",
                    "--tool",
                    tool,
                    "--session-id",
                    id,
                    "--pid",
                    &child.id().to_string(),
                    "--shell-pid",
                    &std::process::id().to_string(),
                    "--directory"
                ])
                .arg(self.home.path())
                .status()
                .unwrap()
                .success()
        );
        self.tools.push(child);
        self.tools.len() - 1
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop_daemon();
        for child in &mut self.tools {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn clean_quits_stay_retired_after_reboot_while_witnessed_crashes_remain_recoverable() {
    for tool in ["muse", "antigravity"] {
        let mut fixture = Fixture::new();
        let clean = fixture.register_tool(tool, "clean-quit");
        fixture.start_daemon();
        fixture.wait_for("clean-exit watch", || {
            fixture
                .log()
                .contains(&format!("watching tool exit: {tool} clean-quit"))
        });
        drop(fixture.tools[clean].stdin.take());
        assert!(fixture.tools[clean].wait().unwrap().success());
        fixture.wait_for("retirement", || fixture.records().is_empty());
        fixture.stop_daemon();
        let crashed = fixture.register_tool(tool, "witnessed-crash");
        let prior_watches = fixture
            .log()
            .matches("watching 1 live tools for a kill")
            .count();
        let prior_restores = fixture.log().matches("Restored 0 sessions").count();
        fs::write(
            fixture.config().join("daemon-heartbeat"),
            serde_json::json!({"timestamp": jiff::Timestamp::now(), "boot_id": "previous-boot"})
                .to_string(),
        )
        .unwrap();
        fixture.start_daemon();
        fixture.wait_for("reboot startup", || {
            fixture.log().matches("Restored 0 sessions").count() == prior_restores + 1
        });
        assert_eq!(fixture.records().len(), 1);
        assert_eq!(fixture.records()[0]["session_id"], "witnessed-crash");
        fixture.wait_for("crash watch", || {
            fixture
                .log()
                .contains(&format!("watching tool exit: {tool} witnessed-crash"))
        });
        fixture.wait_for("kernel crash watch", || {
            fixture
                .log()
                .matches("watching 1 live tools for a kill")
                .count()
                == prior_watches + 1
        });
        fixture.tools[crashed].kill().unwrap();
        fixture.tools[crashed].wait().unwrap();
        fixture.wait_for("crash observation", || {
            fixture
                .records()
                .iter()
                .any(|record| record["crashed_by"] == 9)
        });
        let records = fixture.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["session_id"], "witnessed-crash");
        assert_eq!(records[0]["state"], "recoverable");
        assert_eq!(records[0]["restore_pending"], true);
    }
}
