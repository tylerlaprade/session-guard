mod common;
mod parked;
mod stand_in;
mod waiting;

use fs2::FileExt;
use jiff::{SignedDuration as Age, Timestamp};
use parked::Parked;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

struct Daemon {
    child: Child,
    /// Each tab's process group, one to a line.
    launcher_pid: std::path::PathBuf,
    // The daemon finds a terminal it scripts by its process name, and opens no
    // tab for a terminal that is not running. Rex's server answers for Rex.
    terminal: Option<Child>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(terminal) = &mut self.terminal {
            let _ = terminal.kill();
            let _ = terminal.wait();
        }
        let launched = fs::read_to_string(&self.launcher_pid).unwrap_or_default();
        for pid in launched.lines().filter_map(|line| line.parse::<i32>().ok()) {
            if pid > 1 {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// The macOS commands the daemon calls, answered as a Mac running only the
/// stand-in terminal would. Each line a restore types into a tab is run and
/// kept in `typed`.
fn fake_mac_tools(bin: &std::path::Path) {
    let script = bin.join("osascript");
    fs::write(&script, r#"#!/usr/bin/env python3
import os, pathlib, subprocess, sys
script = sys.argv[sys.argv.index("-e") + 1]
if "display notification" in " ".join(sys.argv):
    pathlib.Path(os.environ["HOME"], "notice").write_text(sys.argv[-1])
elif "is running" in script:
    print("true")
elif "working directory of focused terminal" in script:
    print("/tmp")
elif "targetTab" in script:
    tty = pathlib.Path(os.environ["HOME"], "test-tab.tty")
    if sys.argv[-1] == "test-tab" and tty.exists():
        print(tty.read_text())
elif "targetTty" in script:
    tty, typed = sys.argv[-2:]
    home = pathlib.Path(os.environ["HOME"])
    if tty == (home / "test-tab.tty").read_text():
        with (home / "typed").open("a") as kept:
            kept.write(typed + "\n")
        with (home / "test-tab.in").open("w") as tab:
            tab.write("\x15" + typed + "\n")
        print("ran")
elif "initialInput" in script and pathlib.Path(os.environ["HOME"], "test-tab.in").exists():
    typed = sys.argv[sys.argv.index("-e") + 3]
    with pathlib.Path(os.environ["HOME"], "typed").open("a") as kept:
        kept.write(typed)
    with pathlib.Path(os.environ["HOME"], "test-tab.in").open("w") as tab:
        tab.write(typed)
    print("test-window\ttest-tab")
elif "initialInput" in script:
    directory, typed = sys.argv[sys.argv.index("-e") + 2:][:2]
    with pathlib.Path(os.environ["HOME"], "typed").open("a") as kept:
        kept.write(typed)
    child = subprocess.Popen(["/bin/sh", "-c", typed], cwd=directory,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)
    with pathlib.Path(os.environ["HOME"], "launcher.pid").open("a") as launched:
        launched.write(f"{child.pid}\n")
    print("test-window\ttest-tab")
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    // The real log would read this Mac's own terminal, and its stored log
    // takes minutes to scan; no lockout is ever reported here.
    let log = bin.join("log");
    fs::write(
        &log,
        "#!/bin/sh\n[ \"$1\" = stream ] && exec sleep 600\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o755)).unwrap();
}

fn spawn_daemon(home: &std::path::Path, bin: &std::path::Path, session: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .arg("daemon")
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("SHELL", "/bin/sh")
        .env_remove("REX_SERVER")
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK")
        .env("TEST_BINARY", env!("CARGO_BIN_EXE_session-guard"))
        .env("TEST_SESSION", session)
        .env(
            "SESSION_GUARD_SCREEN_NOTICES",
            format!(
                "test.session-guard.{}",
                home.file_name().unwrap().to_string_lossy()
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
        .unwrap()
}

#[derive(Clone, Copy)]
enum Transcript {
    Unreported,
    NeverWritten,
    Written,
}

fn run_startup(
    boot_id: &str,
    tool: &str,
    spare: bool,
    pending: bool,
    transcript: Transcript,
) -> (String, Value) {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    let config = home.join(".config/session-guard");
    let bin = home.join("bin");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&bin).unwrap();
    // The tool a restore types into the tab: a process named like it, parked.
    fs::copy(common::example("alacritty"), bin.join(tool)).unwrap();
    let now = Timestamp::now();
    let idle_since = now - Age::from_hours(72);
    let session = stand_in::session_id();
    let session = session.as_str();
    let transcript_path = home
        .join(".claude/projects/project")
        .join(format!("{session}.jsonl"));
    match transcript {
        Transcript::Unreported | Transcript::NeverWritten => {}
        Transcript::Written => {
            let launched_in = home.join("launch");
            fs::create_dir(&launched_in).unwrap();
            fs::create_dir_all(transcript_path.parent().unwrap()).unwrap();
            fs::write(
                &transcript_path,
                format!(
                    "{}\n{}\n{}\n",
                    json!({"type": "summary"}),
                    json!({"type": "user", "cwd": launched_in, "timestamp": idle_since}),
                    json!({"type": "user", "cwd": home, "timestamp": idle_since})
                ),
            )
            .unwrap();
        }
    }
    let reported_transcript = match transcript {
        Transcript::Unreported => Value::Null,
        Transcript::NeverWritten | Transcript::Written => json!(transcript_path),
    };
    fs::write(config.join("terminal"), "ghostty\n").unwrap();
    fs::write(
        config.join("active-sessions.json"),
        json!([{
            "session_id": session, "tool": tool, "pid": 2_147_483_647,
            "shell_pid": 2_147_483_646, "directory": home, "session_name": null,
            "registered_at": idle_since, "last_seen_at": idle_since, "state": "recoverable",
            "dead_at": idle_since, "restore_pending": pending,
            "transcript_path": reported_transcript
        }])
        .to_string(),
    )
    .unwrap();
    fs::write(
        config.join("daemon-heartbeat"),
        json!({"timestamp": now, "boot_id": boot_id}).to_string(),
    )
    .unwrap();
    if spare {
        fs::create_dir_all(home.join(".claude/daemon")).unwrap();
        fs::write(
            home.join(".claude/daemon/roster.json"),
            json!({"workers": {"spare": {
                "sessionId": session, "dispatch": {"source": "spare"}
            }}})
            .to_string(),
        )
        .unwrap();
    }
    fake_mac_tools(&bin);
    let spawn = || spawn_daemon(home, &bin, session);
    let terminal = stand_in::start(&stand_in::own_terminal(home));
    let mut daemon = Daemon {
        child: spawn(),
        launcher_pid: home.join("launcher.pid"),
        terminal: Some(terminal),
    };
    let mut first_owner = None;
    loop {
        let log = waiting::until("the startup to finish", Duration::from_secs(30), || {
            let log = read(&config.join("daemon.log"));
            if log.matches("Restored ").count() > usize::from(first_owner.is_some()) {
                Ok(log)
            } else {
                Err(log)
            }
        });
        let records: Value =
            serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap())
                .unwrap();
        if !spare
            && pending
            && boot_id == "previous-boot"
            && !matches!(transcript, Transcript::NeverWritten)
        {
            let record = &records[0];
            assert_eq!(record["state"], "active");
            assert_eq!(record["restore_pending"], false);
            assert_ne!(record["pid"], 2_147_483_647);
            assert_ne!(record["shell_pid"], 2_147_483_646);
            assert_ne!(record["pid_started_at"].as_str().unwrap(), "");
            assert_eq!(record["dead_at"], Value::Null);
            let owner = record["shell_pid"].as_i64().unwrap() as i32;
            if first_owner.is_none() {
                daemon.child.kill().unwrap();
                daemon.child.wait().unwrap();
                unsafe {
                    libc::kill(-owner, libc::SIGKILL);
                }
                fs::write(
                    config.join("daemon-heartbeat"),
                    json!({"timestamp": now, "boot_id": "another-boot"}).to_string(),
                )
                .unwrap();
                first_owner = Some(owner);
                daemon.child = spawn();
                continue;
            }
            assert_ne!(Some(owner), first_owner);
        }
        return (log, records);
    }
}

#[test]
fn three_day_idle_sessions_restore_without_provider_hooks() {
    thread::scope(|tools| {
        for tool in ["codex", "claude", "grok", "opencode"] {
            tools.spawn(move || {
                assert!(
                    run_startup("previous-boot", tool, false, true, Transcript::Unreported)
                        .0
                        .contains("Restored 1 sessions")
                );
            });
        }
    });
}

#[test]
fn reboot_excludes_native_spares_and_keeps_legacy_records() {
    let (log, records) = run_startup(
        "previous-boot",
        "claude",
        true,
        true,
        Transcript::Unreported,
    );
    assert!(log.contains("Restored 0 sessions"));
    assert!(log.contains("skipped unused spare"));
    assert_eq!(records.as_array().unwrap().len(), 1);
    let (log, records) = run_startup(
        "previous-boot",
        "codex",
        false,
        false,
        Transcript::Unreported,
    );
    assert!(log.contains("Restored 0 sessions"));
    assert_eq!(records.as_array().unwrap().len(), 1);
}

#[test]
fn reboot_prunes_sessions_that_never_started_a_conversation() {
    let (log, records) = run_startup(
        "previous-boot",
        "claude",
        false,
        true,
        Transcript::NeverWritten,
    );
    assert!(log.contains("Restored 0 sessions"));
    assert!(log.contains("Pruned 1 that never started a conversation."));
    assert_eq!(records, json!([]));
    let (log, records) = run_startup("previous-boot", "claude", false, true, Transcript::Written);
    assert!(log.contains("Restored 1 sessions"));
    assert!(
        records[0]["directory"]
            .as_str()
            .unwrap()
            .ends_with("/launch")
    );
}

#[test]
fn restarting_only_the_daemon_does_not_reopen_observed_deaths() {
    #[cfg(target_os = "macos")]
    let current_boot = {
        let output = Command::new("sysctl")
            .args(["-n", "kern.bootsessionuuid"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    #[cfg(not(target_os = "macos"))]
    let current_boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    assert!(
        run_startup(
            current_boot.trim(),
            "codex",
            false,
            true,
            Transcript::Unreported
        )
        .0
        .contains("Restored 0 sessions")
    );
}

#[test]
fn a_session_already_running_is_owned_and_a_restore_that_never_came_up_is_reported() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    let config = home.join(".config/session-guard");
    let bin = home.join("bin");
    let parked = home.join("parked");
    for folder in [&config, &bin, &parked] {
        fs::create_dir_all(folder).unwrap();
    }
    fake_mac_tools(&bin);
    // Off the daemon's PATH, so a resume the daemon types starts no tool.
    fs::copy(common::example("alacritty"), parked.join("codex")).unwrap();
    let running = stand_in::session_id();
    let running = running.as_str();
    let never_came_up = stand_in::session_id();
    let never_came_up = never_came_up.as_str();
    let codex = Parked(
        Command::new(parked.join("codex"))
            .args(["resume", running])
            .spawn()
            .unwrap(),
    );
    let idle_since = Timestamp::now() - Age::from_hours(72);
    let record = |session: &str| {
        json!({
            "session_id": session, "tool": "codex", "pid": 2_147_483_647,
            "shell_pid": 2_147_483_646, "directory": home, "session_name": null,
            "registered_at": idle_since, "last_seen_at": idle_since, "state": "recoverable",
            "dead_at": idle_since, "restore_pending": true
        })
    };
    fs::write(config.join("terminal"), "ghostty\n").unwrap();
    fs::write(
        config.join("active-sessions.json"),
        json!([record(running), record(never_came_up)]).to_string(),
    )
    .unwrap();
    fs::write(
        config.join("daemon-heartbeat"),
        json!({"timestamp": Timestamp::now(), "boot_id": "previous-boot"}).to_string(),
    )
    .unwrap();
    let terminal = stand_in::start(&stand_in::own_terminal(home));
    let _daemon = Daemon {
        child: spawn_daemon(home, &bin, never_came_up),
        launcher_pid: home.join("launcher.pid"),
        terminal: Some(terminal),
    };
    let log = waiting::until("the startup to finish", Duration::from_secs(30), || {
        let log = read(&config.join("daemon.log"));
        if log.contains(&format!("failed to restore {never_came_up}")) {
            Ok(log)
        } else {
            Err(log)
        }
    });
    assert!(read(&home.join("notice")).contains("Could not resume a session"));
    assert!(
        log.contains(&format!(
            "already running, so owned rather than reopened: codex {running}"
        )),
        "{log}"
    );
    assert!(
        log.contains("Restored 0 sessions") && log.contains("Failed to restore 1 sessions."),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "failed to restore {never_came_up} in {}: restored tab did not register a live owner",
            home.display()
        )),
        "{log}"
    );
    assert_eq!(
        fs::read_to_string(home.join("typed")).unwrap(),
        format!(
            "cd '{}' && codex resume '{never_came_up}'\n",
            home.display()
        )
    );
    let records: Value =
        serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap()).unwrap();
    let owned = records
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["session_id"] == running)
        .unwrap();
    assert_eq!(owned["state"], "active");
    assert_eq!(owned["restore_pending"], false);
    assert_eq!(owned["pid"], codex.0.id());
}

/// Rex's command, answering for one Rex session whose tabs are `blocks`, top
/// to bottom, each at its prompt. Each line typed into a tab is run there,
/// where `parked` holds the only tools.
fn fake_rex(bin: &std::path::Path, parked: &std::path::Path, blocks: &[&str]) {
    let rex = bin.join("rex");
    fs::write(
        &rex,
        r#"#!/bin/sh
for last; do :; done
if [ "$last" != program_status ]; then
    exec python3 "$0.py" "$@"
fi
while [ "$1" != -b ]; do shift; done
if [ -e "$HOME/reported/$2" ]; then
    echo "reported $2" >>"$HOME/told"
    echo '{"records": [{"state": "idle", "app": "claude-code", "updated_at": "2026-12-21T16:00:00-05:00", "owner": {"pid": '"$(cat "$HOME/reported/$2")"', "name": "claude"}}]}'
else
    echo "silent $2" >>"$HOME/told"
    echo '{"records": []}'
fi
"#,
    )
    .unwrap();
    fs::write(
        bin.join("rex.py"),
        r#"import json, os, pathlib, subprocess, sys
args = [arg for arg in sys.argv[1:] if arg != "--autostart=false"]
fake = json.loads(pathlib.Path(__file__).with_name("fake-rex.json").read_text())
blocks = [block for block in fake["blocks"] if not pathlib.Path(os.environ["HOME"], block).exists()]
home = pathlib.Path(os.environ["HOME"])
if args[:2] == ["server", "status"]:
    pass
elif args == ["ls", "--json"]:
    print(json.dumps({"sessions": [{"session_id": "session:1"}]}))
elif args[:3] == ["window", "ls", "-s"]:
    if (home / "stopping").exists():
        sys.exit(4)
    print(json.dumps({"active_window_id": None, "windows": [
        {"window_id": f"window:{block}", "focused_block_id": block, "layers": [{"blocks": [{"block_id": block}]}]}
        for block in blocks]}))
elif args[:4] == ["window", "new", "-s", "session:1"]:
    import uuid
    print(json.dumps({"block_ids": [f"block:{uuid.uuid4()}"]}))
elif args[:3] == ["block", "ls", "-s"]:
    print(json.dumps({"blocks": [{"block_id": block} for block in blocks]}))
elif args[:2] == ["block", "call"] and args[-1] == "program_resume_records":
    print(json.dumps({"records": []}))
elif args[:2] == ["block", "call"] and args[-1] == "process" and (home / f"{args[3]}.tty").exists():
    if args[3] not in blocks:
        sys.exit(1)
    tty = (home / f"{args[3]}.tty").read_text().removeprefix("/dev/")
    listed = subprocess.run(["ps", "-t", tty, "-o", "pid=,stat=,comm="], capture_output=True, text=True).stdout
    front = [line.split(None, 2) for line in listed.splitlines() if "+" in line.split()[1]]
    front.sort(key=lambda process: process[2].startswith("-"))
    print(json.dumps({"foreground": {"pid": int(front[0][0]), "argv0": front[0][2]} if front else None}))
elif args[:2] == ["block", "call"] and args[-1] == "process":
    print(json.dumps({"foreground": {"argv0": "-zsh"}}))
elif args[:2] == ["send", "-b"]:
    block, typed = args[2], args[3].lstrip("\x15")
    with (home / "told").open("a") as told:
        told.write(f"typed {block}\n")
    with (home / "typed").open("a") as output:
        output.write(typed)
    if (home / f"{block}.in").exists():
        with (home / f"{block}.in").open("w") as tab:
            tab.write(args[3])
        sys.exit()
    child = subprocess.Popen(["/bin/sh", "-c", typed], cwd=home,
                             env={**os.environ, "REX_BLOCK": block, "PATH": fake["parked"] + ":/usr/bin:/bin"},
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)
    with (home / "launcher.pid").open("a") as launched:
        launched.write(f"{child.pid}\n")
else:
    sys.exit(1)
"#,
    )
    .unwrap();
    fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        bin.join("fake-rex.json"),
        json!({"blocks": blocks, "parked": parked}).to_string(),
    )
    .unwrap();
}

#[test]
fn rex_confirms_each_tool_in_the_tab_it_was_typed_into_however_long_its_wait_came_after() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    let config = home.join(".config/session-guard");
    let bin = home.join("bin");
    let parked = home.join("parked");
    for folder in [&config, &bin, &parked] {
        fs::create_dir_all(folder).unwrap();
    }
    fake_mac_tools(&bin);
    let blocks = ["block:awaited-first", "block:awaited-second"];
    fake_rex(&bin, &parked, &blocks);
    fs::copy(common::example("alacritty"), parked.join("codex")).unwrap();
    let never_came_up = stand_in::session_id();
    let never_came_up = never_came_up.as_str();
    let came_up_at_once = stand_in::session_id();
    let came_up_at_once = came_up_at_once.as_str();
    let idle_since = Timestamp::now() - Age::from_hours(72);
    let record = |session: &str, tool: &str, block: &str| {
        json!({
            "session_id": session, "tool": tool, "pid": 2_147_483_647,
            "shell_pid": 2_147_483_646, "directory": home, "session_name": null,
            "registered_at": idle_since, "last_seen_at": idle_since, "state": "recoverable",
            "dead_at": idle_since, "restore_pending": true,
            "terminal_tab": {"terminal": "rex", "id": block}
        })
    };
    fs::write(config.join("terminal"), "rex\n").unwrap();
    fs::write(
        config.join("active-sessions.json"),
        json!([
            record(never_came_up, "claude", blocks[0]),
            record(came_up_at_once, "codex", blocks[1]),
        ])
        .to_string(),
    )
    .unwrap();
    fs::write(
        config.join("daemon-heartbeat"),
        json!({"timestamp": Timestamp::now(), "boot_id": "previous-boot"}).to_string(),
    )
    .unwrap();
    let _daemon = Daemon {
        child: spawn_daemon(home, &bin, came_up_at_once),
        launcher_pid: home.join("launcher.pid"),
        terminal: None,
    };
    let log = waiting::until("the startup to finish", Duration::from_secs(40), || {
        let log = read(&config.join("daemon.log"));
        if log.contains(&format!("failed to restore {never_came_up}")) {
            Ok(log)
        } else {
            Err(log)
        }
    });
    assert!(
        log.contains(&format!(
            "confirmed restored owner: codex {came_up_at_once}"
        )),
        "{log}"
    );
    assert!(
        log.contains("Restored 1 sessions (0 Claude Code, 1 Codex")
            && log.contains("Failed to restore 1 sessions."),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "failed to restore {never_came_up} in {}: restored tab did not register a live owner",
            home.display()
        )),
        "{log}"
    );
    let records: Value =
        serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap()).unwrap();
    let restored = records
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["session_id"] == came_up_at_once)
        .unwrap();
    assert_eq!(restored["state"], "active");
    assert_eq!(restored["restore_pending"], false);
    assert_eq!(restored["terminal_tab"]["id"], blocks[1]);
}

#[test]
fn rex_types_each_claude_once_the_one_before_has_reported_its_status() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    let config = home.join(".config/session-guard");
    let bin = home.join("bin");
    let parked = home.join("parked");
    let reported = home.join("reported");
    for folder in [&config, &bin, &parked, &reported] {
        fs::create_dir_all(folder).unwrap();
    }
    fake_mac_tools(&bin);
    let blocks = ["block:reports", "block:silent"];
    fake_rex(&bin, &parked, &blocks);
    fs::copy(common::example("alacritty"), parked.join("claude")).unwrap();
    let reports = stand_in::session_id();
    let reports = reports.as_str();
    let silent = stand_in::session_id();
    let silent = silent.as_str();
    let idle_since = Timestamp::now() - Age::from_hours(72);
    let record = |session: &str, block: &str| {
        json!({
            "session_id": session, "tool": "claude", "pid": 2_147_483_647,
            "shell_pid": 2_147_483_646, "directory": home, "session_name": null,
            "registered_at": idle_since, "last_seen_at": idle_since, "state": "recoverable",
            "dead_at": idle_since, "restore_pending": true,
            "terminal_tab": {"terminal": "rex", "id": block}
        })
    };
    fs::write(config.join("terminal"), "rex\n").unwrap();
    fs::write(
        config.join("active-sessions.json"),
        json!([record(reports, blocks[0]), record(silent, blocks[1])]).to_string(),
    )
    .unwrap();
    fs::write(
        config.join("daemon-heartbeat"),
        json!({"timestamp": Timestamp::now(), "boot_id": "previous-boot"}).to_string(),
    )
    .unwrap();
    let _daemon = Daemon {
        child: spawn_daemon(home, &bin, reports),
        launcher_pid: home.join("launcher.pid"),
        terminal: None,
    };
    let typed = || fs::read_to_string(home.join("typed")).unwrap_or_default();
    let daemon_log = || fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
    let owner = |session: &str| {
        let records: Value =
            serde_json::from_slice(&fs::read(config.join("active-sessions.json")).ok()?).ok()?;
        records
            .as_array()?
            .iter()
            .find(|record| record["session_id"] == session && record["state"] == "active")
            .and_then(|record| record["pid"].as_u64())
    };
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        waiting::until(what, Duration::from_secs(30), || {
            done()
                .then_some(())
                .ok_or_else(|| format!("{}\n{}", daemon_log(), typed()))
        });
    };

    let told = || fs::read_to_string(home.join("told")).unwrap_or_default();
    let first = |what: &str, block: &str| {
        told()
            .lines()
            .position(|line| line == format!("{what} {block}"))
    };
    wait_for("the daemon to ask for the first Claude's status", &|| {
        owner(reports).is_some() && first("silent", blocks[0]).is_some()
    });
    fs::write(home.join("report"), owner(reports).unwrap().to_string()).unwrap();
    fs::rename(home.join("report"), reported.join(blocks[0])).unwrap();
    wait_for("the second Claude to be typed", &|| {
        typed().contains(silent)
    });
    assert!(
        first("reported", blocks[0]).is_some_and(|at| Some(at) < first("typed", blocks[1])),
        "{}\n{}",
        told(),
        daemon_log()
    );
    wait_for("the restore to finish", &|| {
        daemon_log().contains("Restored ")
    });
    let log = daemon_log();
    assert!(log.contains("Restored 2 sessions (2 Claude Code"), "{log}");
    assert!(
        log.contains(&format!(
            "went on without a status report from claude {silent}"
        )),
        "{log}"
    );
    assert!(
        !log.contains(&format!("status report from claude {reports}")),
        "{log}"
    );
}

struct Tab {
    shell: Child,
    tool: i32,
}

impl Tab {
    fn open(tool: &std::path::Path, block: &str) -> Self {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;

        let mut shell = Command::new("/bin/sh")
            .args(["-c", r#""$1" --announce & wait $!; read -r line"#, "tab"])
            .arg(tool)
            .env_remove("REX_SERVER")
            .env("REX_BLOCK", block)
            .env("REX_SESSION", "session:1")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child_pid = String::new();
        BufReader::new(shell.stdout.take().unwrap())
            .read_line(&mut child_pid)
            .unwrap();
        Self {
            shell,
            tool: child_pid.trim().parse().unwrap(),
        }
    }

    fn close(&mut self) {
        drop(self.shell.stdin.take());
    }

    fn signal_tool(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.tool, signal) }, 0);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-i32::try_from(self.shell.id()).unwrap(), libc::SIGKILL);
        }
        let _ = self.shell.wait();
    }
}

fn register_in_tab(root: &std::path::Path, session: &str, tab: &Tab) {
    register_tool_in_shell(root, session, tab.tool, tab.shell.id());
}

fn register_tool_in_shell(root: &std::path::Path, session: &str, tool: i32, shell: u32) {
    let registered = Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .args(["register", "--tool", "claude", "--session-id", session])
        .arg("--pid")
        .arg(tool.to_string())
        .arg("--shell-pid")
        .arg(shell.to_string())
        .arg("--directory")
        .arg(root)
        .env("HOME", root)
        .status()
        .unwrap();
    assert!(registered.success());
}

#[test]
fn rex_stops_answering_before_its_process_exits() {
    let session = stand_in::session_id();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".config/session-guard");
    let bin = root.join("bin");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(config.join("terminal"), "rex\n").unwrap();
    fake_mac_tools(&bin);
    fake_rex(&bin, &bin, &["block:original"]);
    let terminal = stand_in::own_terminal(root);
    let server = stand_in::start(&terminal);
    let mut tab = Tab::open(&common::example("alacritty"), "block:original");
    register_in_tab(root, &session, &tab);
    let _daemon = Daemon {
        terminal: Some(server),
        child: spawn_daemon(root, &bin, &session),
        launcher_pid: root.join("launcher.pid"),
    };
    let log = || fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
    wait_until("the daemon to watch the tool", &log, &|| {
        log().contains("watching 1 live tools for a kill")
    });
    fs::write(root.join("stopping"), "").unwrap();
    tab.signal_tool(libc::SIGKILL);
    tab.close();
    wait_until("the daemon to record the kill", &log, &|| {
        log().contains("killed by signal 9")
    });
    assert!(log().contains("could not check the tab"), "{}", log());
    let records: Value =
        serde_json::from_slice(&fs::read(config.join("active-sessions.json")).unwrap()).unwrap();
    assert_eq!(records[0]["restore_pending"], true, "{}", log());
    assert!(records[0]["crashed_by"].is_null());
}

#[test]
fn a_crash_whose_tab_then_closes_reopens_in_a_new_tab_while_a_closed_tab_stays_closed() {
    let crashed_session = stand_in::session_id();
    let crashed_session = crashed_session.as_str();
    let closed_session = stand_in::session_id();
    let closed_session = closed_session.as_str();
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".config/session-guard");
    let bin = root.join("bin");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(config.join("terminal"), "rex\n").unwrap();
    fake_mac_tools(&bin);
    fake_rex(&bin, &bin, &["block:closed", "block:crashed"]);
    fs::write(
        config.join("terminal-process"),
        format!(
            "{}/rex server.\n",
            root.file_name().unwrap().to_string_lossy()
        ),
    )
    .unwrap();
    fs::copy(common::example("alacritty"), bin.join("claude")).unwrap();
    fs::copy(common::example("alacritty"), root.join("Rex Server.test")).unwrap();
    let _terminal = Parked(Command::new(root.join("Rex Server.test")).spawn().unwrap());
    let mut closed = Tab::open(&common::example("alacritty"), "block:closed");
    let mut crashed = Tab::open(&common::example("alacritty"), "block:crashed");
    register_in_tab(root, closed_session, &closed);
    register_in_tab(root, crashed_session, &crashed);
    let _daemon = Daemon {
        child: spawn_daemon(root, &bin, crashed_session),
        launcher_pid: root.join("launcher.pid"),
        terminal: None,
    };
    let wait_for = |what: &str, diagnostic: &dyn Fn() -> String, done: &dyn Fn() -> bool| {
        waiting::until(what, Duration::from_secs(35), || {
            done().then_some(()).ok_or_else(diagnostic)
        });
    };
    let daemon_log = || fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
    wait_for("the daemon to watch both tools", &daemon_log, &|| {
        daemon_log().contains("watching 2 live tools for a kill")
    });

    fs::write(root.join("block:closed"), "").unwrap();
    closed.signal_tool(libc::SIGKILL);
    closed.close();
    crashed.signal_tool(libc::SIGKILL);
    wait_for(
        "the crash to be left for a later pass",
        &daemon_log,
        &|| {
            daemon_log().contains(&format!(
                "claude {crashed_session} killed by signal 9: its shell is not back at its prompt"
            ))
        },
    );
    fs::write(root.join("block:crashed"), "").unwrap();
    crashed.close();
    let log_and_records = || {
        format!(
            "{}\n{}",
            daemon_log(),
            fs::read_to_string(config.join("active-sessions.json")).unwrap_or_default()
        )
    };
    wait_for("the crash to be reopened", &log_and_records, &|| {
        daemon_log().contains("crashed out of its tab: Restored 1 sessions")
    });

    let typed = fs::read_to_string(root.join("typed")).unwrap();
    assert!(typed.contains(crashed_session), "{typed}");
    assert!(!typed.contains(closed_session), "{typed}");
    assert!(daemon_log().contains(&format!(
        "claude {closed_session} killed by signal 9: its tab was already gone"
    )));
    assert!(
        Command::new(env!("CARGO_BIN_EXE_session-guard"))
            .args(["restore", "--all"])
            .env("HOME", root)
            .status()
            .unwrap()
            .success()
    );
    wait_for(
        "explicit recovery of the closed tab",
        &log_and_records,
        &|| daemon_log().contains("manual restore --all: Restored 1 sessions"),
    );
    let typed = fs::read_to_string(root.join("typed")).unwrap();
    assert_eq!(typed.matches(closed_session).count(), 1, "{typed}");
    assert_eq!(typed.matches(crashed_session).count(), 1, "{typed}");
}

struct ShellTab {
    shell: Child,
    keyboard: fs::File,
}

impl ShellTab {
    fn open(home: &std::path::Path, name: &str) -> Self {
        use std::ffi::CString;
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;

        fs::write(
            home.join(".profile"),
            "PATH=\"$HOME/bin:/usr/bin:/bin\"\nPS1='at prompt> '\n",
        )
        .unwrap();
        let (mut master, mut slave) = (-1, -1);
        let mut device = [0_u8; 128];
        assert_eq!(
            unsafe {
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    device.as_mut_ptr().cast(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        for descriptor in [master, slave] {
            assert_eq!(
                unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let keyboard = unsafe { fs::File::from_raw_fd(master) };
        let screen = unsafe { fs::File::from_raw_fd(slave) };
        let mut shell = Command::new("/bin/sh");
        shell
            .arg0("-sh")
            .current_dir(home)
            .env("HOME", home)
            .env("REX_BLOCK", name)
            .env("REX_SESSION", "session:1")
            .env_remove("REX_SERVER")
            .stdin(screen.try_clone().unwrap())
            .stdout(screen.try_clone().unwrap())
            .stderr(screen);
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::c_ulong::from(libc::TIOCSCTTY), 0) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let shell = shell.spawn().unwrap();

        let mut screen = keyboard.try_clone().unwrap();
        let shown = home.join(format!("{name}.screen"));
        let mut kept = fs::File::create(&shown).unwrap();
        thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = screen.read(&mut bytes) {
                kept.write_all(&bytes[..count]).unwrap();
            }
        });
        let typed = home.join(format!("{name}.in"));
        let path = CString::new(typed.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut typed = fs::File::options()
            .read(true)
            .write(true)
            .open(typed)
            .unwrap();
        let mut keys = keyboard.try_clone().unwrap();
        thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = typed.read(&mut bytes) {
                if keys.write_all(&bytes[..count]).is_err() {
                    return;
                }
            }
        });
        let tty = std::ffi::CStr::from_bytes_until_nul(&device).unwrap();
        fs::write(home.join(format!("{name}.tty")), tty.to_bytes()).unwrap();
        let tab = Self { shell, keyboard };
        wait_until("the shell to reach its prompt", &|| read(&shown), &|| {
            read(&shown).contains("at prompt> ")
        });
        tab
    }

    fn signal_shell(&self, signal: i32) {
        assert_eq!(
            unsafe { libc::kill(i32::try_from(self.shell.id()).unwrap(), signal) },
            0
        );
    }

    fn type_keys(&mut self, keys: &str) {
        std::io::Write::write_all(&mut self.keyboard, keys.as_bytes()).unwrap();
    }

    fn children(&self) -> Vec<i32> {
        let listed = Command::new("ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .unwrap();
        String::from_utf8(listed.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let mut ids = line.split_whitespace().map(|id| id.parse::<i32>().unwrap());
                let (pid, parent) = (ids.next()?, ids.next()?);
                (u32::try_from(parent) == Ok(self.shell.id())).then_some(pid)
            })
            .collect()
    }
}

impl Drop for ShellTab {
    fn drop(&mut self) {
        for child in self.children() {
            unsafe {
                libc::kill(-child, libc::SIGKILL);
            }
        }
        let _ = self.shell.kill();
        let _ = self.shell.wait();
    }
}

fn read(path: &std::path::Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned()
}

fn wait_until(what: &str, diagnostic: &dyn Fn() -> String, done: &dyn Fn() -> bool) {
    waiting::until(what, Duration::from_secs(90), || {
        done().then_some(()).ok_or_else(diagnostic)
    });
}

struct Restoring {
    folder: tempfile::TempDir,
}

impl Restoring {
    fn into(terminal: &str, claude: &str) -> Self {
        let restoring = Self {
            folder: tempfile::tempdir().unwrap(),
        };
        let home = restoring.home();
        for folder in [
            ".config/session-guard",
            "bin",
            "elsewhere",
            "running",
            "tried",
        ] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        fake_mac_tools(&home.join("bin"));
        fs::write(
            home.join(".config/session-guard/terminal"),
            format!("{terminal}\n"),
        )
        .unwrap();
        fs::copy(common::example("alacritty"), home.join("running/claude")).unwrap();
        fs::copy(common::example("alacritty"), home.join("elsewhere/codex")).unwrap();
        let script = home.join("bin/claude");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nrun() {{ echo \"$*\" >>\"$HOME/started\"; exec \"$HOME/running/claude\" \"$@\"; }}\n{claude}\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        restoring
    }

    fn home(&self) -> &std::path::Path {
        self.folder.path()
    }

    fn after_a_reboot(&self, sessions: &[(&str, &str, Option<&str>)]) {
        let idle_since = Timestamp::now() - Age::from_hours(72);
        let records: Vec<Value> = sessions
            .iter()
            .map(|(session, tool, block)| {
                json!({
                    "session_id": session, "tool": tool, "pid": 2_147_483_647,
                    "shell_pid": 2_147_483_646, "directory": self.home(), "session_name": null,
                    "registered_at": idle_since, "last_seen_at": idle_since,
                    "state": "recoverable", "dead_at": idle_since, "restore_pending": true,
                    "terminal_tab": block.map(|block| json!({"terminal": "rex", "id": block}))
                })
            })
            .collect();
        let config = self.home().join(".config/session-guard");
        fs::write(
            config.join("active-sessions.json"),
            json!(records).to_string(),
        )
        .unwrap();
        fs::write(
            config.join("daemon-heartbeat"),
            json!({"timestamp": Timestamp::now(), "boot_id": "previous-boot"}).to_string(),
        )
        .unwrap();
    }

    fn daemon(&self, session: &str, terminal: Option<Child>) -> Daemon {
        Daemon {
            child: spawn_daemon(self.home(), &self.home().join("bin"), session),
            launcher_pid: self.home().join("launcher.pid"),
            terminal,
        }
    }

    fn log(&self) -> String {
        read(&self.home().join(".config/session-guard/daemon.log"))
    }

    fn typed(&self) -> Vec<String> {
        read(&self.home().join("typed"))
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn times_started(&self, session: &str) -> usize {
        read(&self.home().join("started")).matches(session).count()
    }

    fn record(&self, session: &str) -> Value {
        let records: Value = serde_json::from_str(&read(
            &self
                .home()
                .join(".config/session-guard/active-sessions.json"),
        ))
        .unwrap();
        records
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["session_id"] == session)
            .unwrap()
            .clone()
    }

    fn wait_for(&self, line: &str) {
        let shown = || format!("{}\n{}", self.log(), self.typed().join("\n"));
        wait_until(line, &shown, &|| self.log().contains(line));
    }

    fn assert_logged_in_order(&self, lines: &[String]) {
        let log = self.log();
        let mut rest = log.as_str();
        for line in lines {
            let Some(at) = rest.find(line.as_str()) else {
                panic!("no {line:?} in its place in:\n{log}");
            };
            rest = &rest[at + line.len()..];
        }
    }
}

const FAILS_ONCE: &str = r#"[ -e "$HOME/tried/$2" ] && run "$@"
: >"$HOME/tried/$2"
exit 127"#;

#[test]
fn rex_types_each_failed_restore_once_more_after_all_the_others() {
    let fails_once = stand_in::session_id();
    let fails_once = fails_once.as_str();
    let fails_twice = stand_in::session_id();
    let fails_twice = fails_twice.as_str();
    let comes_up = stand_in::session_id();
    let comes_up = comes_up.as_str();
    let restoring = Restoring::into(
        "rex",
        &format!("[ \"$2\" = {fails_twice} ] && exit 127\n{FAILS_ONCE}"),
    );
    let home = restoring.home();
    let blocks = ["block:fails-once", "block:fails-twice", "block:comes-up"];
    fake_rex(&home.join("bin"), &home.join("elsewhere"), &blocks);
    restoring.after_a_reboot(&[
        (fails_once, "claude", Some(blocks[0])),
        (fails_twice, "claude", Some(blocks[1])),
        (comes_up, "codex", Some(blocks[2])),
    ]);
    let _tabs = [
        ShellTab::open(home, blocks[0]),
        ShellTab::open(home, blocks[1]),
    ];
    fs::write(home.join(".config/session-guard/log-only"), "").unwrap();
    let _daemon = restoring.daemon(fails_once, None);
    restoring.wait_for("failed to restore ");
    assert!(!home.join("notice").exists());

    restoring.assert_logged_in_order(&[
        format!("the restore typed for claude {fails_once} did not come up: restored tab"),
        format!("the restore typed for claude {fails_twice} did not come up: restored tab"),
        format!("confirmed restored owner: codex {comes_up}"),
        format!("typing the restore for claude {fails_once} again"),
        format!("the second restore typed for claude {fails_once} came up"),
        format!("confirmed restored owner: claude {fails_once}"),
        format!("typing the restore for claude {fails_twice} again"),
        format!("the second restore for claude {fails_twice} did not come up either"),
        "Restored 2 sessions (1 Claude Code, 1 Codex".to_string(),
        format!(
            "failed to restore {fails_twice} in {}: restored tab",
            home.display()
        ),
    ]);
    assert!(
        restoring.log().contains("Failed to restore 1 sessions."),
        "{}",
        restoring.log()
    );
    let typed = restoring.typed();
    assert_eq!(typed.len(), 5, "{typed:?}");
    assert!(typed[3].contains(fails_once), "{typed:?}");
    assert!(typed[4].contains(fails_twice), "{typed:?}");
    assert!(typed[..3].contains(&typed[3]) && typed[..3].contains(&typed[4]));
    assert_eq!(restoring.times_started(fails_once), 1);
    let restored = restoring.record(fails_once);
    assert_eq!(restored["state"], "active");
    assert_eq!(restored["terminal_tab"]["id"], blocks[0]);
    let failed = restoring.record(fails_twice);
    assert_eq!(failed["state"], "recoverable");
    assert_eq!(failed["restore_pending"], true);
    assert_eq!(failed["pid"], 2_147_483_647);
}

#[test]
fn a_tab_opened_one_at_a_time_gets_its_failed_restore_typed_once_more() {
    let session = stand_in::session_id();
    let session = session.as_str();
    let restoring = Restoring::into("ghostty", FAILS_ONCE);
    let home = restoring.home();
    restoring.after_a_reboot(&[(session, "claude", None)]);
    let _tab = ShellTab::open(home, "test-tab");
    let terminal = stand_in::start(&stand_in::own_terminal(home));
    let _daemon = restoring.daemon(session, Some(terminal));
    restoring.wait_for("Restored 1 sessions");
    restoring.assert_logged_in_order(&[
        format!("the restore typed for claude {session} did not come up: restored tab"),
        format!("typing the restore for claude {session} again"),
        format!("confirmed restored owner: claude {session}"),
    ]);
    let typed = restoring.typed();
    assert_eq!(typed.len(), 2, "{typed:?}");
    assert_eq!(typed[0], typed[1]);
    assert_eq!(restoring.times_started(session), 1);
}

#[test]
fn a_fresh_tab_that_took_a_restore_gets_it_typed_once_more_when_it_fails() {
    let session = stand_in::session_id();
    let session = session.as_str();
    let restoring = Restoring::into("ghostty", FAILS_ONCE);
    let home = restoring.home();
    restoring.after_a_reboot(&[(session, "claude", None)]);
    let mut tab = ShellTab::open(home, "test-tab");
    let started = Command::new("ps")
        .args(["-o", "lstart=", "-p", &tab.shell.id().to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .unwrap();
    let started = String::from_utf8(started.stdout).unwrap();
    let started = started.split_whitespace().collect::<Vec<_>>().join(" ");
    let offer = home.join(".config/session-guard/fresh-tab.json");
    fs::write(
        &offer,
        json!({"pid": tab.shell.id(), "started": started, "answer": null}).to_string(),
    )
    .unwrap();
    let terminal = stand_in::start(&stand_in::own_terminal(home));
    let _daemon = restoring.daemon(session, Some(terminal));
    let line = waiting::until("the offer to be filled", Duration::from_secs(90), || {
        let lock = fs::File::create(offer.with_extension("lock")).unwrap();
        lock.lock_exclusive().unwrap();
        let filled: Value = serde_json::from_str(&read(&offer)).unwrap();
        let line = filled["answer"]["Launch"]["command"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| restoring.log())?;
        fs::remove_file(&offer).unwrap();
        Ok(line)
    });
    tab.type_keys(&format!("{line}\n"));
    restoring.wait_for("Restored 1 sessions");
    restoring.assert_logged_in_order(&[
        format!("the restore typed for claude {session} did not come up: restored tab"),
        format!("typing the restore for claude {session} again"),
        format!("confirmed restored owner: claude {session}"),
    ]);
    assert_eq!(restoring.typed(), [line]);
    assert_eq!(restoring.times_started(session), 1);
}

fn types_only_once(
    claude: &str,
    before: impl FnOnce(&mut ShellTab),
    meanwhile: impl FnOnce(&Restoring, &mut ShellTab),
    reason: &str,
) -> (Restoring, String, ShellTab) {
    let session = stand_in::session_id();
    let restoring = Restoring::into("rex", claude);
    let home = restoring.home();
    fake_rex(
        &home.join("bin"),
        &home.join("elsewhere"),
        &["block:awaited"],
    );
    restoring.after_a_reboot(&[(&session, "claude", Some("block:awaited"))]);
    let mut tab = ShellTab::open(home, "block:awaited");
    before(&mut tab);
    let daemon = restoring.daemon(&session, None);
    wait_until("the restore to be typed", &|| restoring.log(), &|| {
        !restoring.typed().is_empty()
    });
    meanwhile(&restoring, &mut tab);
    restoring.wait_for("failed to restore ");
    restoring.assert_logged_in_order(&[
        format!("the restore typed for claude {session} did not come up: restored tab"),
        format!("did not type the restore for claude {session} again: {reason}"),
        "Failed to restore 1 sessions.".to_string(),
        format!("failed to restore {session} in "),
    ]);
    let typed = restoring.typed();
    assert_eq!(typed.len(), 1, "{typed:?}");
    let record = restoring.record(&session);
    assert_eq!(record["state"], "recoverable");
    assert_eq!(record["restore_pending"], true);
    drop(daemon);
    (restoring, session, tab)
}

#[test]
fn a_slow_start_is_not_typed_again() {
    let (restoring, session, _tab) = types_only_once(
        "while [ ! -e \"$HOME/go\" ]; do sleep 0.1; done\nrun \"$@\"",
        |_| (),
        |_, _| (),
        "its tab is closed, busy or cannot be found",
    );
    fs::write(restoring.home().join("go"), "").unwrap();
    wait_until("the slow start", &|| restoring.log(), &|| {
        restoring.times_started(&session) > 0
    });
    assert_eq!(restoring.times_started(&session), 1);
}

#[test]
fn a_shell_that_has_not_read_the_restore_yet_is_not_typed_into_again() {
    let (restoring, session, tab) = types_only_once(
        "run \"$@\"",
        |tab| tab.signal_shell(libc::SIGSTOP),
        |_, _| (),
        "its shell has not read the line",
    );
    tab.signal_shell(libc::SIGCONT);
    wait_until("the shell to read the line", &|| restoring.log(), &|| {
        restoring.times_started(&session) > 0
    });
    assert_eq!(restoring.times_started(&session), 1);
}

#[test]
fn a_tab_someone_has_typed_in_since_is_not_typed_into_again() {
    let mut dots = String::new();
    let (restoring, ..) = types_only_once(
        ": > \"$HOME/failed\"\nexit 127",
        |_| (),
        |restoring, tab| {
            wait_until("the restore to fail", &|| restoring.log(), &|| {
                restoring.home().join("failed").exists()
            });
            tab.type_keys("half a command");
            waiting::until(
                "the restore to be given up on",
                Duration::from_secs(5),
                || {
                    thread::sleep(Duration::from_millis(500));
                    tab.type_keys(".");
                    dots.push('.');
                    let log = restoring.log();
                    if log.contains("did not come up: restored tab") {
                        Ok(())
                    } else {
                        Err(log)
                    }
                },
            );
        },
        "its shell has not read the line, or has read something typed after it",
    );
    let screen = read(&restoring.home().join("block:awaited.screen"));
    assert!(
        screen.ends_with(&format!("half a command{dots}")),
        "{screen}"
    );
}

#[test]
fn a_tab_closed_since_is_not_typed_into_again() {
    types_only_once(
        "exit 127",
        |_| (),
        |restoring, tab| {
            fs::write(restoring.home().join("block:awaited"), "").unwrap();
            tab.signal_shell(libc::SIGKILL);
        },
        "",
    );
}

fn after_a_crash(
    claude: &str,
    killed_before_the_daemon_starts: bool,
    check: impl FnOnce(&Restoring, &str),
) {
    let session = stand_in::session_id();
    let session = session.as_str();
    let restoring = Restoring::into("rex", claude);
    let home = restoring.home();
    fake_rex(
        &home.join("bin"),
        &home.join("elsewhere"),
        &["block:crashed"],
    );
    fs::write(
        home.join(".config/session-guard/terminal-process"),
        format!(
            "{}/rex server.\n",
            home.file_name().unwrap().to_string_lossy()
        ),
    )
    .unwrap();
    fs::copy(common::example("alacritty"), home.join("Rex Server.test")).unwrap();
    let _terminal = Parked(Command::new(home.join("Rex Server.test")).spawn().unwrap());
    let mut tab = ShellTab::open(home, "block:crashed");
    tab.type_keys("running/claude\n");
    wait_until("the tool to run in its tab", &|| restoring.log(), &|| {
        !tab.children().is_empty()
    });
    let tool = tab.children()[0];
    register_tool_in_shell(home, session, tool, tab.shell.id());
    let kill = || assert_eq!(unsafe { libc::kill(tool, libc::SIGKILL) }, 0);
    if killed_before_the_daemon_starts {
        kill();
    }
    let _daemon = restoring.daemon(session, None);
    if !killed_before_the_daemon_starts {
        restoring.wait_for("watching 1 live tools for a kill");
        kill();
    }
    check(&restoring, session);
}

fn a_crashed_tool_is_typed_back_twice(killed_before_the_daemon_starts: bool, result: &str) {
    after_a_crash(
        FAILS_ONCE,
        killed_before_the_daemon_starts,
        |restoring, session| {
            restoring.wait_for(&result.replace("SESSION", session));
            restoring.assert_logged_in_order(&[
                format!("the restore typed for claude {session} did not come up: restored tab"),
                format!("typing the restore for claude {session} again"),
                format!("the second restore typed for claude {session} came up"),
            ]);
            let typed = restoring.typed();
            assert_eq!(typed.len(), 2, "{typed:?}");
            assert_eq!(typed[0], typed[1]);
            assert_eq!(restoring.times_started(session), 1);
            assert!(!restoring.home().join("notice").exists());
        },
    );
}

fn a_crashed_tool_that_never_comes_back_is_announced(killed_before_the_daemon_starts: bool) {
    after_a_crash(
        "exit 127",
        killed_before_the_daemon_starts,
        |restoring, session| {
            let notice = restoring.home().join("notice");
            wait_until("the notification", &|| restoring.log(), &|| {
                notice.exists() && !read(&notice).is_empty()
            });
            assert!(
                read(&notice).starts_with("Could not resume a session: "),
                "{}",
                read(&notice)
            );
            assert_eq!(restoring.typed().len(), 2);
            let record = restoring.record(session);
            assert_eq!(record["state"], "recoverable");
            assert_ne!(record["restore_pending"], true);
        },
    );
}

#[test]
fn a_killed_tool_that_never_comes_back_is_announced() {
    a_crashed_tool_that_never_comes_back_is_announced(false);
}

#[test]
fn a_crash_found_later_that_never_comes_back_is_announced() {
    a_crashed_tool_that_never_comes_back_is_announced(true);
}

#[test]
fn a_killed_tool_whose_restore_fails_is_typed_back_once_more() {
    a_crashed_tool_is_typed_back_twice(
        false,
        "claude SESSION killed by signal 9: typed back into its tab",
    );
}

#[test]
fn a_crash_found_later_whose_restore_fails_is_typed_back_once_more() {
    a_crashed_tool_is_typed_back_twice(true, "restored in the tab it crashed in: claude SESSION");
}
