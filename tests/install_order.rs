mod waiting;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

struct Fixture {
    directory: tempfile::TempDir,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for name in ["muse", "agy", "rex", "osascript"] {
            let path = bin.join(name);
            fs::write(&path, "#!/bin/sh\nprintf '{}\\n'\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let launchctl = bin.join("launchctl");
        fs::write(
            &launchctl,
            r#"#!/usr/bin/env python3
import os, pathlib, signal, subprocess, sys
root = pathlib.Path(os.environ["HOME"])
operation = sys.argv[1]
if operation == "print":
    sys.exit(0 if (root / "loaded").exists() else 1)
elif operation == "unload":
    if (root / ".config/muse/settings.json").exists():
        print("new writers were published before the previous reader stopped", file=sys.stderr)
        sys.exit(91)
    (root / "unloaded").write_text("verified before writers")
    (root / "loaded").unlink(missing_ok=True)
elif operation == "load":
    if not (root / "unloaded").exists():
        sys.exit(92)
    if (root / "old-heartbeat").exists():
        os.mkfifo(root / "daemon")
        child = subprocess.Popen([os.environ["TEST_BINARY"], "daemon"], executable="/bin/cat", cwd=root,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        (root / ".config/session-guard/daemon.pid").write_text(str(child.pid))
        (root / ".config/session-guard/daemon-heartbeat").write_text((root / "old-heartbeat").read_text())
    else:
        child = subprocess.Popen([os.environ["TEST_BINARY"], "daemon"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    (root / "loaded").write_text(str(child.pid))
else:
    sys.exit(2)
"#,
        )
        .unwrap();
        fs::set_permissions(launchctl, fs::Permissions::from_mode(0o755)).unwrap();
        let state = directory.path().join(".config/session-guard");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("terminal"), "rex\n").unwrap();
        Self { directory, bin }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_session-guard"));
        command
            .env("HOME", self.directory.path())
            .env("CLAUDE_CONFIG_DIR", self.directory.path().join(".claude"))
            .env("CODEX_HOME", self.directory.path().join(".codex"))
            .env("GROK_HOME", self.directory.path().join(".grok"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_SERVER")
            .env("TEST_BINARY", env!("CARGO_BIN_EXE_session-guard"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            )
            .stdin(Stdio::null());
        command
    }

    fn pid_file(&self) -> PathBuf {
        self.directory
            .path()
            .join(".config/session-guard/daemon.pid")
    }

    fn wait_pid(&self, previous: Option<u32>) -> u32 {
        waiting::until("a new daemon's pid", Duration::from_secs(10), || {
            let published = fs::read_to_string(self.pid_file()).unwrap_or_default();
            published
                .trim()
                .parse()
                .ok()
                .filter(|pid| Some(*pid) != previous)
                .ok_or(published)
        })
    }

    fn old_reader(&self) -> Child {
        fs::write(self.directory.path().join("loaded"), "old reader").unwrap();
        let child = self
            .command()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(self.wait_pid(None), child.id());
        let log = self
            .directory
            .path()
            .join(".config/session-guard/daemon.log");
        waiting::until(
            "the previous reader to finish starting",
            Duration::from_secs(10),
            || {
                let log = fs::read_to_string(&log).unwrap_or_default();
                log.contains("live tools for a kill")
                    .then_some(())
                    .ok_or(log)
            },
        );
        child
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(text) = fs::read_to_string(self.pid_file())
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            for _ in 0..250 {
                if unsafe { libc::kill(pid, 0) } != 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn verifies_reader_handoff(arguments: &[&str]) {
    let fixture = Fixture::new();
    let mut previous = fixture.old_reader();
    let previous_pid = previous.id();
    let reaped = thread::spawn(move || previous.wait().unwrap());
    let result = fixture.command().args(arguments).output().unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    reaped.join().unwrap();
    assert_ne!(fixture.wait_pid(Some(previous_pid)), previous_pid);
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(fixture.directory.path().join(".config/muse/settings.json")).unwrap(),
    )
    .unwrap();
    assert!(settings["hooks"]["SessionStart"].is_array());
    assert!(fixture.directory.path().join("unloaded").exists());
}

#[test]
fn installation_replaces_the_reader_before_publishing_new_writers() {
    verifies_reader_handoff(&["install", "--terminal", "rex"]);
}

#[test]
fn standalone_hook_updates_also_replace_the_running_reader_first() {
    verifies_reader_handoff(&["install-hooks"]);
}

#[test]
fn loaded_job_without_a_reader_is_replaced_before_hook_updates() {
    let fixture = Fixture::new();
    fs::write(fixture.directory.path().join("loaded"), "awaiting spawn").unwrap();
    let result = fixture.command().arg("install-hooks").output().unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(fixture.directory.path().join("unloaded").exists());
    assert!(fixture.wait_pid(None) > 0);
}

#[test]
fn hook_updates_leave_an_unloaded_watcher_stopped() {
    let fixture = Fixture::new();
    let result = fixture.command().arg("install-hooks").output().unwrap();
    assert!(result.status.success());
    assert!(!fixture.directory.path().join("loaded").exists());
    assert!(!fixture.pid_file().exists());
    assert!(
        fixture
            .directory
            .path()
            .join(".config/muse/settings.json")
            .exists()
    );
}

#[test]
fn a_same_path_process_with_the_old_heartbeat_cannot_publish_new_hooks() {
    let fixture = Fixture::new();
    let mut previous = fixture.old_reader();
    fs::copy(
        fixture
            .directory
            .path()
            .join(".config/session-guard/daemon-heartbeat"),
        fixture.directory.path().join("old-heartbeat"),
    )
    .unwrap();
    let reaped = thread::spawn(move || previous.wait().unwrap());
    let result = fixture.command().arg("install-hooks").output().unwrap();
    reaped.join().unwrap();
    assert!(!result.status.success());
    let refusal = String::from_utf8_lossy(&result.stderr);
    assert!(refusal.contains("new daemon did not start"), "{refusal}");
    assert!(
        !fixture
            .directory
            .path()
            .join(".config/muse/settings.json")
            .exists()
    );
}

#[test]
fn unchanged_install_keeps_the_loaded_agent_and_plist() {
    let fixture = Fixture::new();
    let root = fixture.directory.path();
    fs::write(root.join("loaded"), "awaiting spawn").unwrap();
    let install = |args: &[&str]| {
        let result = fixture.command().args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    install(&["install-hooks"]);
    let pid = fixture.wait_pid(None);
    let plist = root.join("Library/LaunchAgents/com.tylerlaprade.session-guard.plist");
    let modified = fs::metadata(&plist).unwrap().modified().unwrap();
    fs::remove_file(root.join("unloaded")).unwrap();
    install(&["install", "--terminal", "rex"]);
    install(&["install-hooks"]);
    assert!(!root.join("unloaded").exists());
    assert_eq!(fs::metadata(plist).unwrap().modified().unwrap(), modified);
    assert_eq!(fixture.wait_pid(None), pid);
}

#[test]
fn install_keeps_the_chosen_terminal_and_otherwise_reads_it_from_the_shell() {
    let fixture = Fixture::new();
    let root = fixture.directory.path();
    let chosen = root.join(".config/session-guard/terminal");
    let install = |program: &str| {
        fixture
            .command()
            .arg("install")
            .env("TERM", "xterm-256color")
            .env("TERM_PROGRAM", program)
            .output()
            .unwrap()
    };
    fs::remove_file(&chosen).unwrap();
    fs::write(root.join("unloaded"), "nothing was loaded").unwrap();

    let unknown = install("tmux");
    assert!(!unknown.status.success());
    let refusal = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        refusal.contains("session-guard install --terminal"),
        "{refusal}"
    );
    assert!(!chosen.exists());

    for program in ["rex", "Apple_Terminal"] {
        let result = install(program);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read_to_string(&chosen).unwrap(), "rex\n");
    }
}
