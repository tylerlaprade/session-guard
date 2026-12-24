mod common;
mod stand_in;

use jiff::{SignedDuration as Age, Timestamp};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
    pass
elif "is running" in script:
    print("true")
elif "working directory of focused terminal" in script:
    print("/tmp")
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
        "#!/bin/sh\n[ \"$1\" = stream ] && exec sleep 60\nexit 0\n",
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
    let mut deadline = Instant::now() + Duration::from_secs(30);
    let mut first_owner = None;
    loop {
        let log = fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
        if log.matches("Restored ").count() > usize::from(first_owner.is_some()) {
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
                    deadline = Instant::now() + Duration::from_secs(30);
                    continue;
                }
                assert_ne!(Some(owner), first_owner);
            }
            return (log, records);
        }
        assert!(Instant::now() < deadline, "startup did not finish: {log}");
        thread::sleep(Duration::from_millis(50));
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

/// A tool parked in a tab until the test ends.
struct Parked(Child);

impl Drop for Parked {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
    let deadline = Instant::now() + Duration::from_secs(30);
    let log = loop {
        let log = fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
        if log.contains(&format!("failed to restore {never_came_up}")) {
            break log;
        }
        assert!(Instant::now() < deadline, "startup did not finish: {log}");
        thread::sleep(Duration::from_millis(50));
    };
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
elif args[:2] == ["block", "call"] and args[-1] == "process":
    print(json.dumps({"foreground": {"argv0": "-zsh"}}))
elif args[:2] == ["send", "-b"]:
    block, typed = args[2], args[3].lstrip("\x15")
    with (home / "told").open("a") as told:
        told.write(f"typed {block}\n")
    with (home / "typed").open("a") as output:
        output.write(typed)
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
    let deadline = Instant::now() + Duration::from_secs(40);
    let log = loop {
        let log = fs::read_to_string(config.join("daemon.log")).unwrap_or_default();
        if log.contains(&format!("failed to restore {never_came_up}")) {
            break log;
        }
        assert!(Instant::now() < deadline, "startup did not finish: {log}");
        thread::sleep(Duration::from_millis(50));
    };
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
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {}\n{}",
                daemon_log(),
                typed()
            );
            thread::sleep(Duration::from_millis(20));
        }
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
    let registered = Command::new(env!("CARGO_BIN_EXE_session-guard"))
        .args(["register", "--tool", "claude", "--session-id", session])
        .arg("--pid")
        .arg(tab.tool.to_string())
        .arg("--shell-pid")
        .arg(tab.shell.id().to_string())
        .arg("--directory")
        .arg(root)
        .env("HOME", root)
        .status()
        .unwrap();
    assert!(registered.success());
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
        let deadline = Instant::now() + Duration::from_secs(35);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {}",
                diagnostic()
            );
            thread::sleep(Duration::from_millis(50));
        }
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
