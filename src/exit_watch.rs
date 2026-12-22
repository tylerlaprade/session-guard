use crate::commands::{daemon, deregister};
use crate::paths;
use crate::process::{self, ExitWatch, ProcessIdentityStatus};
use crate::sessions::{self, SessionRecord, SessionState};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Watcher {
    stop: Arc<AtomicBool>,
    follower: JoinHandle<Result<()>>,
}

impl Watcher {
    pub fn start() -> Result<Self> {
        let queue = ExitWatch::new().context("failed to open a kernel queue")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let follower = thread::Builder::new()
            .name("exit-watch".to_string())
            .spawn(move || follow(&queue, &stopping))?;
        Ok(Self { stop, follower })
    }

    pub fn is_running(&self) -> bool {
        !self.follower.is_finished()
    }

    pub fn reap(self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.follower
            .join()
            .map_err(|_| anyhow::anyhow!("exit watcher panicked"))?
    }
}

fn follow(queue: &ExitWatch, stop: &AtomicBool) -> Result<()> {
    let path = paths::sessions_file()?;
    let mut watched: HashMap<i32, String> = HashMap::new();
    let mut read_at = None;
    while !stop.load(Ordering::Relaxed) {
        let modified = std::fs::metadata(&path)
            .and_then(|file| file.modified())
            .ok();
        if modified != read_at {
            read_at = modified;
            for record in sessions::read_sessions(&path)? {
                if watch_tool(queue, &mut watched, &record) {
                    daemon::log_line(&format!(
                        "watching tool exit: {} {} pid={}",
                        record.tool,
                        record.session_id,
                        record.pid.unwrap_or_default()
                    ))?;
                }
            }
        }
        for (pid, exit) in queue.exits(Duration::from_secs(1)) {
            if let Some(started) = watched.remove(&pid)
                && exit.status.success()
            {
                end_quit_records(&path, pid, &started)?;
            }
        }
    }
    Ok(())
}

fn needs_exit_observation(record: &SessionRecord) -> bool {
    record.server_pid.is_some() || !daemon::ends_its_record_on_every_exit(record)
}

fn watch_tool(
    queue: &ExitWatch,
    watched: &mut HashMap<i32, String>,
    record: &SessionRecord,
) -> bool {
    let (Some(pid), Some(started)) = (record.pid, record.pid_started_at.as_deref()) else {
        return false;
    };
    if record.state == SessionState::Active
        && needs_exit_observation(record)
        && !watched.contains_key(&pid)
        && matches!(
            process::process_identity_status(pid, started),
            ProcessIdentityStatus::Alive
        )
        && queue.watch(pid)
    {
        watched.insert(pid, started.to_string());
        return true;
    }
    false
}

fn end_quit_records(path: &Path, pid: i32, started: &str) -> Result<()> {
    let quit: Vec<SessionRecord> = sessions::read_sessions(path)?
        .into_iter()
        .filter(|record| {
            needs_exit_observation(record)
                && record.pid == Some(pid)
                && record.pid_started_at.as_deref() == Some(started)
        })
        .collect();
    if quit.is_empty() {
        return Ok(());
    }
    let processes = process::ProcessSnapshot::capture()?;
    let terminal = daemon::configured_terminal().ok();
    for record in quit {
        let retire = retire_after_clean_exit(&record, &processes, terminal);
        deregister::end_owned_record(path, &paths::last_sessions_file()?, &record, retire)?;
        daemon::log_line(&format!("tool quit: {} {}", record.tool, record.session_id))?;
    }
    Ok(())
}

fn retire_after_clean_exit(
    record: &SessionRecord,
    processes: &process::ProcessSnapshot,
    terminal: Option<crate::TerminalKind>,
) -> bool {
    record.shell_pid.is_none()
        || (record.server_pid.is_none()
            && daemon::ending_verdict(
                record,
                processes,
                daemon::terminal_executable(record, terminal).as_deref(),
            ) == daemon::EndingVerdict::Retire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn served_tui_quits_keep_the_grace_period_when_the_terminal_dies_afterward() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let last = directory.path().join("last.json");
        let mut shell = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let shell_pid = shell.id() as i32;
        let mut record = SessionRecord::new(
            crate::tool("codex"),
            "served-tui".to_string(),
            Some(i32::MAX),
            Some(shell_pid),
            PathBuf::from("/work"),
            None,
            None,
            None,
        );
        record.server_pid = Some(i32::MAX - 1);
        let before = process::ProcessSnapshot::capture().unwrap();
        let retire = retire_after_clean_exit(&record, &before, None);
        sessions::register(&path, record.clone()).unwrap();
        deregister::end_owned_record(&path, &last, &record, retire).unwrap();
        shell.kill().unwrap();
        shell.wait().unwrap();
        let after = process::ProcessSnapshot::capture().unwrap();
        let records = sessions::read_sessions(&path).unwrap();
        assert!(!retire);
        assert_eq!(
            daemon::ending_verdict(&record, &before, None),
            daemon::EndingVerdict::Retire
        );
        assert_eq!(records[0].state, SessionState::Ending);
        assert_eq!(
            daemon::ending_verdict(&records[0], &after, None),
            daemon::EndingVerdict::Recoverable
        );
        assert!(!last.exists());
    }
}
