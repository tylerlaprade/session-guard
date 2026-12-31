use crate::Tool;
use crate::process;
use anyhow::{Context, Result};
use fs2::FileExt;
use jiff::{SignedDuration as Duration, Timestamp};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_RECOVERABLE_DAYS: i64 = 7;

fn recovery_deadline(timestamp: Timestamp) -> Option<Timestamp> {
    match timestamp.checked_add(Duration::from_hours(DEFAULT_RECOVERABLE_DAYS * 24)) {
        Ok(deadline) => Some(deadline),
        Err(error) => {
            eprintln!("cannot determine the recovery expiry; keeping the session: {error}");
            None
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Active,
    Ending,
    Recoverable,
}

fn default_state() -> SessionState {
    SessionState::Active
}

fn now() -> Timestamp {
    Timestamp::now()
}

// A restored session's launcher runs the build that launched it, for as long
// as the session lives, and rewrites the whole store when the session ends, so
// every stored record carries the fields that build does not know.
pub type UnknownFields = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub tool: Tool,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub shell_pid: Option<i32>,
    // `ps lstart` of each PID at registration. A bare PID is ambiguous: once
    // recycled — or when one long-lived codex process hosts many threads — a
    // dead session reads as alive forever. Pairing the PID with its start time
    // pins it to the exact process the hook saw.
    #[serde(default)]
    pub pid_started_at: Option<String>,
    #[serde(default)]
    pub shell_pid_started_at: Option<String>,
    // Codex's shared backend emits hooks for the TUI recorded in pid.
    #[serde(default)]
    pub server_pid: Option<i32>,
    #[serde(default)]
    pub server_pid_started_at: Option<String>,
    pub directory: PathBuf,
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
    pub session_name: Option<String>,
    #[serde(deserialize_with = "crate::timestamps::stored")]
    pub registered_at: Timestamp,
    #[serde(default = "now")]
    #[serde(deserialize_with = "crate::timestamps::stored")]
    pub last_seen_at: Timestamp,
    #[serde(default = "default_state")]
    pub state: SessionState,
    #[serde(default)]
    #[serde(deserialize_with = "crate::timestamps::stored_optional")]
    pub dead_at: Option<Timestamp>,
    #[serde(default)]
    #[serde(deserialize_with = "crate::timestamps::stored_optional")]
    pub recoverable_until: Option<Timestamp>,
    // When a hook-driven SessionEnd arrived. The daemon settles the record
    // once the aftermath is visible (daemon::settle_endings): retired when the
    // terminal that owned the tab outlived it, recoverable when the terminal
    // went down with it.
    #[serde(default)]
    #[serde(deserialize_with = "crate::timestamps::stored_optional")]
    pub ending_at: Option<Timestamp>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub restore_pending: bool,
    // A restore pass chose this session but held it because Screen Time had
    // the terminal locked out; later passes open it once the lockout lifts.
    #[serde(default)]
    pub held_for_lockout: bool,
    // Running in the background until the terminal can take a tab; the daemon
    // opens one once the lockout lifts. The background session's own
    // registration replaces the record, so `register` carries this over.
    #[serde(default)]
    pub attach_after_lockout: bool,
    // The attach was handed off by a spawn rather than a restore, so its tab
    // keeps the selection.
    #[serde(default)]
    pub attach_keeps_selection: bool,
    // A tab was asked for and may yet open: its script failed or timed out,
    // and Ghostty can still add a tab it was asked for after the script gave up.
    #[serde(default)]
    pub attach_tab_pending: bool,
    // The `attach-tab` process showing this background session in a tab.
    #[serde(default)]
    pub attach_tab_pid: Option<i32>,
    #[serde(default)]
    pub attach_tab_started_at: Option<String>,
    #[serde(default)]
    pub activity: Option<crate::continuation::Activity>,
    #[serde(default)]
    pub background_tasks: Option<Vec<crate::continuation::BackgroundTask>>,
    // The exact argv to replay, for a session that is its process (an editor)
    // rather than a resumable id.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    // (window, tab) in the terminal's own order when last observed, so tabs
    // reopen in the order they had.
    #[serde(default)]
    pub tab_position: Option<(u32, u32)>,
    // Whether its tab was the selected one in the terminal's front window when
    // last observed, so a restore opens it first.
    #[serde(default)]
    pub tab_in_view: bool,
    // The tab as the terminal holding it names it, when that terminal names
    // its tabs. The session belongs to that terminal rather than the
    // configured one, and a restore can find the tab if the terminal brought it
    // back.
    #[serde(default)]
    pub terminal_tab: Option<crate::adapters::TerminalTab>,
    // The folder the tool was last started or resumed in. Later hooks report
    // the folder it has changed into since, and a session resumed somewhere
    // new no longer matches where its transcript began.
    #[serde(default)]
    pub launched_in: Option<PathBuf>,
    // A reboot took the session's tab down, so a tab the terminal did not bring
    // back was not closed by anyone.
    #[serde(default)]
    pub tab_ended_by_reboot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crashed_by: Option<i32>,
    #[serde(default)]
    pub restore_prompt_taken: bool,
    #[serde(flatten)]
    pub unknown_fields: UnknownFields,
}

impl SessionRecord {
    #[expect(
        clippy::too_many_arguments,
        reason = "record construction mirrors the hook payload fields"
    )]
    pub fn new(
        tool: Tool,
        session_id: String,
        pid: Option<i32>,
        shell_pid: Option<i32>,
        directory: PathBuf,
        transcript_path: Option<PathBuf>,
        session_name: Option<String>,
        source: Option<String>,
    ) -> Self {
        let now = Timestamp::now();
        Self {
            session_id,
            tool,
            pid,
            shell_pid,
            pid_started_at: pid.and_then(|pid| process::process_start_identity(pid).ok()),
            shell_pid_started_at: shell_pid
                .and_then(|pid| process::process_start_identity(pid).ok()),
            server_pid: None,
            server_pid_started_at: None,
            directory,
            transcript_path,
            session_name,
            registered_at: now,
            last_seen_at: now,
            state: SessionState::Active,
            dead_at: None,
            recoverable_until: None,
            ending_at: None,
            source,
            restore_pending: false,
            held_for_lockout: false,
            attach_after_lockout: false,
            attach_keeps_selection: false,
            attach_tab_pending: false,
            attach_tab_pid: None,
            attach_tab_started_at: None,
            activity: None,
            background_tasks: None,
            command: None,
            tab_position: None,
            tab_in_view: false,
            terminal_tab: pid.and_then(crate::adapters::terminal_tab),
            launched_in: None,
            tab_ended_by_reboot: false,
            crashed_by: None,
            restore_prompt_taken: false,
            unknown_fields: UnknownFields::new(),
        }
    }

    pub fn from_transcript(
        tool: Tool,
        session_id: String,
        directory: PathBuf,
        transcript_path: PathBuf,
        timestamp: Timestamp,
    ) -> Self {
        Self {
            session_id,
            tool,
            pid: None,
            shell_pid: None,
            pid_started_at: None,
            shell_pid_started_at: None,
            server_pid: None,
            server_pid_started_at: None,
            directory,
            transcript_path: Some(transcript_path),
            session_name: None,
            registered_at: timestamp,
            last_seen_at: timestamp,
            state: SessionState::Recoverable,
            dead_at: Some(timestamp),
            recoverable_until: recovery_deadline(timestamp),
            ending_at: None,
            source: Some("transcript-fallback".to_string()),
            restore_pending: false,
            held_for_lockout: false,
            attach_after_lockout: false,
            attach_keeps_selection: false,
            attach_tab_pending: false,
            attach_tab_pid: None,
            attach_tab_started_at: None,
            activity: None,
            background_tasks: None,
            command: None,
            tab_position: None,
            tab_in_view: false,
            terminal_tab: None,
            launched_in: None,
            tab_ended_by_reboot: false,
            crashed_by: None,
            restore_prompt_taken: false,
            unknown_fields: UnknownFields::new(),
        }
    }

    /// Whether a tab is showing this background session now.
    pub fn has_attach_tab(&self) -> bool {
        match (self.attach_tab_pid, self.attach_tab_started_at.as_deref()) {
            (Some(pid), Some(started)) => {
                process::process_identity_status(pid, started)
                    == process::ProcessIdentityStatus::Alive
            }
            _ => false,
        }
    }

    pub fn mark_ending(&mut self) {
        // Codex can unload a thread after its terminal record was released.
        if self.state == SessionState::Recoverable && !self.restore_pending {
            return;
        }
        self.state = SessionState::Ending;
        self.ending_at.get_or_insert(Timestamp::now());
    }

    pub fn mark_recoverable(&mut self) {
        if self.state != SessionState::Recoverable {
            self.restore_pending = true;
            if self.crashed_by.is_none() {
                self.restore_prompt_taken = false;
            }
        }
        let dead_at = self.ending_at.unwrap_or_else(Timestamp::now);
        self.state = SessionState::Recoverable;
        self.dead_at.get_or_insert(dead_at);
        if self.recoverable_until.is_none() {
            self.recoverable_until = recovery_deadline(dead_at);
        }
    }

    pub fn mark_active(&mut self) {
        self.restore_pending = false;
        self.held_for_lockout = false;
        self.state = SessionState::Active;
        self.dead_at = None;
        self.recoverable_until = None;
        self.ending_at = None;
        self.crashed_by = None;
        self.restore_prompt_taken = false;
        self.last_seen_at = Timestamp::now();
        if self.source.as_deref() == Some("restored") {
            self.source = None;
        }
    }

    pub fn recoverable_expired(&self) -> bool {
        !self.restore_pending
            && self
                .recoverable_until
                .is_some_and(|until| until < Timestamp::now())
    }
}

pub fn ensure_store(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    if !path.exists() {
        let lock = store_lock(path)?;
        lock.lock_exclusive()?;
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
        {
            Ok(mut file) => file.write_all(b"[]\n")?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("failed to create {}", path.display()));
            }
        }
    }

    Ok(())
}

pub fn read_sessions(path: &Path) -> Result<Vec<SessionRecord>> {
    ensure_store(path)?;
    let lock = store_lock(path)?;
    lock.lock_shared()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    lock.run(|| read_from_file(&mut File::open(path)?))
}

pub fn with_sessions_mut<T>(
    path: &Path,
    update: impl FnOnce(&mut Vec<SessionRecord>) -> Result<T>,
) -> Result<T> {
    ensure_store(path)?;
    let lock = store_lock(path)?;
    lock.lock_exclusive()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    lock.run(|| {
        let mut sessions = read_from_file(&mut File::open(path)?)?;
        let original = serde_json::to_vec(&sessions)?;
        let result = update(&mut sessions);

        if result.is_ok() && serde_json::to_vec(&sessions)? != original {
            write_store(path, &sessions)?;
        }

        result
    })
}

struct StoreLock {
    file: File,
    owner_pid: u32,
    release_attempted: bool,
}

impl StoreLock {
    fn release(&mut self) -> std::io::Result<()> {
        if std::mem::replace(&mut self.release_attempted, true) {
            return Ok(());
        }
        // flock duplicates share their state, but a child does not own its parent's critical section.
        if std::process::id() != self.owner_pid {
            return Ok(());
        }
        fs2::FileExt::unlock(&self.file)
    }

    fn run<T>(mut self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let result = operation();
        finish_store_operation(result, self.release())
    }
}

fn finish_store_operation<T>(result: Result<T>, unlock: std::io::Result<()>) -> Result<T> {
    match (result, unlock) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error).context("failed to release session registry lock"),
        (Err(error), Err(unlock)) => {
            Err(error).context(format!("failed to release session registry lock: {unlock}"))
        }
    }
}

impl std::ops::Deref for StoreLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.file
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            let _ = writeln!(
                std::io::stderr().lock(),
                "failed to release session registry lock: {error}"
            );
        }
    }
}

fn store_lock(path: &Path) -> Result<StoreLock> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))
        .map(|file| StoreLock {
            file,
            owner_pid: std::process::id(),
            release_attempted: false,
        })
        .context("failed to open session registry lock")
}

fn read_from_file(file: &mut File) -> Result<Vec<SessionRecord>> {
    file.seek(SeekFrom::Start(0))?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;

    if contents.trim().is_empty() {
        return Ok(Vec::new());
    }

    serde_json::from_str(&contents).context("failed to parse active sessions")
}

fn write_store(path: &Path, sessions: &[SessionRecord]) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        serde_json::to_writer_pretty(&mut file, sessions)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
pub fn register(path: &Path, record: SessionRecord) -> Result<()> {
    register_event(path, record, None)
}

fn moved_by_claudes_cd(previous: &SessionRecord, record: &SessionRecord) -> Option<PathBuf> {
    let project = |record: &SessionRecord| {
        let transcript = record.transcript_path.as_deref()?;
        Some(transcript.parent()?.file_name()?.to_str()?.to_owned())
    };
    let named_for_directory: String = record
        .directory
        .to_str()?
        .chars()
        .map(|letter| {
            if letter.is_ascii_alphanumeric() {
                letter
            } else {
                '-'
            }
        })
        .collect();
    let now = project(record)?;
    (now == named_for_directory && now != project(previous)?).then(|| record.directory.clone())
}

pub(crate) fn register_event(
    path: &Path,
    mut record: SessionRecord,
    hook_event: Option<&str>,
) -> Result<()> {
    with_sessions_mut(path, |sessions| {
        // Grok emits Stop after SessionEnd during a normal quit.
        if matches!(hook_event, Some("Stop" | "stop")) {
            let Some(previous) = sessions
                .iter()
                .find(|previous| previous.session_id == record.session_id)
            else {
                return Ok(());
            };
            if previous.tool != record.tool
                || previous.pid.is_none()
                || previous.pid != record.pid
                || previous.pid_started_at.as_deref().is_none_or(str::is_empty)
                || previous.pid_started_at != record.pid_started_at
                || previous.state != SessionState::Active
            {
                return Ok(());
            }
        }
        if let Some(previous) = sessions.iter().find(|previous| {
            previous.session_id == record.session_id
                && previous.pid == record.pid
                && previous.pid_started_at == record.pid_started_at
                && record.source.is_none()
        }) {
            record.activity.clone_from(&previous.activity);
        }
        if record.background_tasks.is_none()
            && let Some(previous) = sessions.iter().find(|previous| {
                previous.session_id == record.session_id
                    && previous.pid == record.pid
                    && previous.pid_started_at.is_some()
                    && previous.pid_started_at == record.pid_started_at
            })
        {
            record
                .background_tasks
                .clone_from(&previous.background_tasks);
        }
        if let Some(previous) = sessions
            .iter()
            .find(|previous| previous.session_id == record.session_id)
        {
            if record.tab_position.is_none() {
                record.tab_position = previous.tab_position;
                record.tab_in_view = previous.tab_in_view;
            }
            if record.launched_in.is_none() {
                record.launched_in =
                    moved_by_claudes_cd(previous, &record).or_else(|| previous.launched_in.clone());
            }
            record.attach_after_lockout = previous.attach_after_lockout;
            record.attach_keeps_selection = previous.attach_keeps_selection;
            record.attach_tab_pending = previous.attach_tab_pending;
            record.attach_tab_pid = previous.attach_tab_pid;
            record
                .attach_tab_started_at
                .clone_from(&previous.attach_tab_started_at);
        }
        if !record.attach_after_lockout
            && record.tool.spec().background.is_some()
            && claim_pending_attach(path, &record.session_id)?
        {
            record.attach_after_lockout = true;
            record.attach_keeps_selection = true;
        }
        sessions.retain(|session| session.session_id != record.session_id);
        sessions.push(record);
        Ok(())
    })
}

/// What `attach_after_lockout` did with a background session.
#[derive(Debug, PartialEq, Eq)]
pub enum Attach {
    Marked,
    /// The session has not registered yet; its registration takes the mark.
    Pending,
}

/// Marks the background session whose id starts with `id` for a tab once the
/// terminal can take one. A session started a moment ago may not have
/// registered yet, so the mark waits for its registration instead.
pub fn attach_after_lockout(path: &Path, id: &str) -> Result<Attach> {
    with_sessions_mut(path, |sessions| {
        let mut matches = sessions
            .iter_mut()
            .filter(|session| session.session_id.starts_with(id));
        let Some(session) = matches.next() else {
            let pending_path = pending_attaches_path(path);
            let mut pending = read_pending_attaches(&pending_path)?;
            if !pending.iter().any(|waiting| waiting == id) {
                pending.push(id.to_string());
            }
            write_pending_attaches(&pending_path, &pending)?;
            return Ok(Attach::Pending);
        };
        if matches.next().is_some() {
            anyhow::bail!("'{id}' matches more than one session");
        }
        session
            .tool
            .spec()
            .background
            .as_ref()
            .with_context(|| format!("{} has no background mode", session.tool))?;
        session.attach_after_lockout = true;
        session.attach_keeps_selection = true;
        Ok(Attach::Marked)
    })
}

// Kept beside the registry and changed only under its lock, so a session
// registering cannot slip between the check and the mark.
fn pending_attaches_path(path: &Path) -> PathBuf {
    path.with_file_name("attach-after-lockout.json")
}

fn read_pending_attaches(path: &Path) -> Result<Vec<String>> {
    match fs::read(path) {
        Ok(contents) => serde_json::from_slice(&contents)
            .with_context(|| format!("failed to parse {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn write_pending_attaches(path: &Path, pending: &[String]) -> Result<()> {
    if pending.is_empty() {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("failed to remove {}", path.display()))
            }
            Ok(()) | Err(_) => Ok(()),
        };
    }
    crate::lockout::write_json(path, &pending)
}

fn claim_pending_attach(path: &Path, session_id: &str) -> Result<bool> {
    let pending_path = pending_attaches_path(path);
    let mut pending = read_pending_attaches(&pending_path)?;
    let before = pending.len();
    pending.retain(|waiting| !session_id.starts_with(waiting.as_str()));
    if pending.len() == before {
        return Ok(false);
    }
    write_pending_attaches(&pending_path, &pending)?;
    Ok(true)
}

pub fn repair_if_corrupt(path: &Path) -> Result<Option<PathBuf>> {
    ensure_store(path)?;

    let lock = store_lock(path)?;
    lock.lock_exclusive()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    lock.run(|| {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;

        if contents.trim().is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<Vec<SessionRecord>>(&contents) {
            Ok(_) => return Ok(None),
            Err(error) => match error.classify() {
                serde_json::error::Category::Data | serde_json::error::Category::Io => {
                    return Err(error).with_context(|| {
                        format!(
                            "session registry is unsupported; preserved {}",
                            path.display()
                        )
                    });
                }
                serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {}
            },
        }

        let backup = path.with_extension(format!("json.corrupt-{}", Timestamp::now().as_second()));
        fs::rename(path, &backup).with_context(|| {
            format!(
                "failed to preserve corrupt session file as {}",
                backup.display()
            )
        })?;
        write_store(path, &[])?;
        Ok(Some(backup))
    })
}

pub fn deregister(path: &Path, session_id: &str) -> Result<()> {
    with_sessions_mut(path, |sessions| {
        sessions.retain(|session| session.session_id != session_id);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrepresentable_recovery_expiry_keeps_the_retained_instant_and_session() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let mut record = SessionRecord::from_transcript(
            crate::tool("codex"),
            "timestamp-boundary".into(),
            PathBuf::from("/work"),
            PathBuf::from("/work/transcript"),
            Timestamp::MAX,
        );
        assert_eq!(record.recoverable_until, None);
        assert!(!record.recoverable_expired());
        record.state = SessionState::Ending;
        record.ending_at = Some(Timestamp::MAX);
        fs::write(&path, serde_json::to_vec(&[record]).unwrap()).unwrap();
        with_sessions_mut(&path, |records| {
            records[0].mark_recoverable();
            Ok(())
        })
        .unwrap();
        let mut retained = read_sessions(&path).unwrap().remove(0);
        assert_eq!(retained.registered_at, Timestamp::MAX);
        assert_eq!(retained.dead_at, Some(Timestamp::MAX));
        assert_eq!(retained.recoverable_until, None);
        assert!(!retained.recoverable_expired());
        let known_deadline = Timestamp::now();
        retained.recoverable_until = Some(known_deadline);
        retained.mark_recoverable();
        assert_eq!(retained.recoverable_until, Some(known_deadline));
    }

    #[test]
    fn registry_unlock_failures_are_reported_without_hiding_the_operation_error() {
        let failed_unlock = || std::io::Error::other("controlled unlock failure");
        let error = finish_store_operation(Ok(7), Err(failed_unlock())).unwrap_err();
        assert!(format!("{error:#}").contains("controlled unlock failure"));
        let error = finish_store_operation::<()>(
            Err(anyhow::anyhow!("controlled operation failure")),
            Err(failed_unlock()),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("controlled unlock failure"));
        assert!(message.contains("controlled operation failure"));
        assert_eq!(finish_store_operation(Ok(7), Ok(())).unwrap(), 7);
    }

    #[test]
    fn registry_scope_releases_during_unwind_without_waiting_for_a_duplicate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let lock = store_lock(&path).unwrap();
        lock.lock_exclusive().unwrap();
        let inherited = lock.try_clone().unwrap();
        let result =
            std::panic::catch_unwind(|| lock.run::<()>(|| panic!("controlled operation unwind")));
        assert!(result.is_err());
        let observer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        observer.try_lock_exclusive().unwrap();
        fs2::FileExt::unlock(&observer).unwrap();
        drop(inherited);
    }

    #[test]
    fn forked_registry_guard_cannot_unlock_its_parents_active_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        let lock = store_lock(&path).unwrap();
        lock.lock_exclusive().unwrap();
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            drop(lock);
            unsafe { libc::_exit(0) };
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
        let observer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        assert_eq!(
            observer.try_lock_exclusive().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(lock);
        observer.try_lock_exclusive().unwrap();
        fs2::FileExt::unlock(&observer).unwrap();
    }

    #[test]
    fn registry_lock_scope_releases_inherited_descriptors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sessions.json");
        for shared in [false, true] {
            let lock = store_lock(&path).unwrap();
            if shared {
                lock.lock_shared().unwrap();
            } else {
                lock.lock_exclusive().unwrap();
            }
            let inherited = lock.try_clone().unwrap();
            let observer = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path.with_extension("lock"))
                .unwrap();
            assert_eq!(
                observer.try_lock_exclusive().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            drop(lock);
            observer
                .try_lock_exclusive()
                .expect("the registry scope ended but an inherited descriptor retained its lock");
            fs2::FileExt::unlock(&observer).unwrap();
            drop(inherited);
        }
    }

    #[test]
    fn retained_timestamp_loads_never_repair_old_valid_state_into_an_empty_registry() {
        for wire in [
            "2026-12-10T12:34:56.123456Z",
            "2026-12-10T12:34:56UTC",
            "2016-12-31T23:59:60Z",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("active-sessions.json");
            let raw = serde_json::to_vec(&serde_json::json!([{
                "session_id":"retained","tool":"codex","directory":"/work",
                "session_name":null,"registered_at":wire
            }]))
            .unwrap();
            fs::write(&path, &raw).unwrap();
            assert!(!matches!(repair_if_corrupt(&path), Ok(Some(_))));
            if let Ok(records) = read_sessions(&path) {
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].session_id, "retained");
            }
            assert_eq!(fs::read(&path).unwrap(), raw);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn retained_timestamp_data_errors_block_registry_mutation_without_quarantine() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-sessions.json");
        let raw = br#"[{"session_id":"retained","tool":"codex","directory":"/work","session_name":null,"registered_at":"unsupported-time"}]"#;
        fs::write(&path, raw).unwrap();
        assert!(repair_if_corrupt(&path).is_err());
        assert!(read_sessions(&path).is_err());
        let mut mutated = false;
        assert!(
            with_sessions_mut(&path, |records| {
                mutated = true;
                records.clear();
                Ok(())
            })
            .is_err()
        );
        assert!(!mutated);
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn syntactically_corrupt_registry_keeps_the_existing_quarantine_behavior() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-sessions.json");
        let raw = b"[{\"session_id\":\"interrupted";
        fs::write(&path, raw).unwrap();
        let backup = repair_if_corrupt(&path).unwrap().unwrap();
        assert_eq!(fs::read(backup).unwrap(), raw);
        assert_eq!(read_sessions(&path).unwrap(), Vec::new());
    }

    #[test]
    fn stored_timestamp_grammar_preserves_rfc3339_instants_and_rejects_annotations() {
        let parse = |wire: &str| {
            serde_json::from_value::<SessionRecord>(serde_json::json!({
                "session_id":"timestamp-contract","tool":"codex","directory":"/work",
                "session_name":null,"registered_at":wire
            }))
        };
        for (wire, canonical) in [
            ("2026-12-10T12:34:56Z", "2026-12-10T12:34:56Z"),
            ("2026-12-10t12:34:56z", "2026-12-10T12:34:56Z"),
            ("2026-12-10 12:34:56Z", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56.1Z", "2026-12-10T12:34:56.100Z"),
            ("2026-12-10T12:34:56.123Z", "2026-12-10T12:34:56.123Z"),
            ("2026-12-10T12:34:56.1234Z", "2026-12-10T12:34:56.123400Z"),
            ("2026-12-10T12:34:56.123456Z", "2026-12-10T12:34:56.123456Z"),
            (
                "2026-12-10T12:34:56.1234567Z",
                "2026-12-10T12:34:56.123456700Z",
            ),
            (
                "2026-12-10T12:34:56.123456789Z",
                "2026-12-10T12:34:56.123456789Z",
            ),
            ("2026-12-10T07:34:56-05:00", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56+00:00", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56+0000", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56UTC", "2026-12-10T12:34:56Z"),
            ("2026-12-10T12:34:56Z ", "2026-12-10T12:34:56Z"),
            ("2026-1-2T3:4:5Z", "2026-01-02T03:04:05Z"),
        ] {
            let record = parse(wire).unwrap();
            let expected = parse(canonical).unwrap().registered_at;
            assert_eq!(record.registered_at, expected);
            let stored = serde_json::to_value(&record).unwrap();
            let restored: SessionRecord = serde_json::from_value(stored).unwrap();
            assert_eq!(restored.registered_at, expected);
        }
        for wire in [
            "2026-12-10",
            "2026-12-10T12:34:56",
            "2026-12-10T12:34Z",
            "2026-12-10T12:34:56+00",
            "2026-12-10T12:34:56Z[UTC]",
        ] {
            assert!(
                parse(wire).is_err(),
                "accepted broader timestamp grammar: {wire}"
            );
        }
    }

    #[test]
    fn stored_timestamp_nulls_and_unknown_fields_keep_their_existing_shape() {
        let value = serde_json::json!({
            "session_id":"timestamp-contract","tool":"codex","directory":"/work",
            "session_name":null,"registered_at":"2026-12-10T12:34:56Z",
            "last_seen_at":"2026-12-10T12:34:56.123Z",
            "dead_at":null,"recoverable_until":null,"ending_at":null,
            "future_timestamp":"2026-12-10T12:34:56.123456789Z"
        });
        let record: SessionRecord = serde_json::from_value(value.clone()).unwrap();
        let stored = serde_json::to_value(record).unwrap();
        for field in [
            "registered_at",
            "last_seen_at",
            "dead_at",
            "recoverable_until",
            "ending_at",
            "future_timestamp",
        ] {
            assert_eq!(stored[field], value[field], "changed stored field {field}");
        }
        let mut invalid = value;
        invalid["registered_at"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<SessionRecord>(invalid).is_err());
    }

    #[test]
    fn retained_leap_second_is_never_silently_changed_to_another_second() {
        let value = serde_json::json!({
            "session_id":"timestamp-contract","tool":"codex","directory":"/work",
            "session_name":null,"registered_at":"2016-12-31T23:59:60Z"
        });
        if let Ok(record) = serde_json::from_value::<SessionRecord>(value) {
            assert_eq!(
                serde_json::to_value(record).unwrap()["registered_at"],
                "2016-12-31T23:59:60Z"
            );
        }
    }

    #[test]
    fn late_stop_never_reactivates_an_ended_or_recovering_owner() {
        for tool in crate::Tool::all() {
            for event in ["Stop", "stop"] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("sessions.json");
                let mut record = SessionRecord::new(
                    tool,
                    "session".into(),
                    Some(123),
                    Some(456),
                    PathBuf::from("/work"),
                    None,
                    None,
                    None,
                );
                record.pid_started_at = Some("old-birth".into());
                for state in [SessionState::Ending, SessionState::Recoverable] {
                    let mut previous = record.clone();
                    previous.mark_ending();
                    if state == SessionState::Recoverable {
                        previous.crashed_by = Some(9);
                        previous.mark_recoverable();
                    }
                    register(&path, previous.clone()).unwrap();
                    register_event(&path, record.clone(), Some(event)).unwrap();
                    assert_eq!(read_sessions(&path).unwrap(), [previous]);
                }
            }
        }
    }

    #[test]
    fn a_late_stop_cannot_replace_a_new_owner_or_unknown_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut old = SessionRecord::new(
            crate::tool("grok"),
            "session".into(),
            Some(123),
            Some(456),
            PathBuf::from("/work"),
            None,
            None,
            None,
        );
        old.pid_started_at = Some("old-birth".into());
        let mut replacement = old.clone();
        replacement.pid = Some(124);
        replacement.pid_started_at = Some("new-birth".into());
        register_event(&path, replacement.clone(), Some("SessionStart")).unwrap();
        register_event(&path, old.clone(), Some("Stop")).unwrap();
        assert_eq!(read_sessions(&path).unwrap(), [replacement]);
        old.pid_started_at = None;
        register(&path, old.clone()).unwrap();
        let mut unknown = old.clone();
        unknown.transcript_path = Some(PathBuf::from("/work/late.jsonl"));
        register_event(&path, unknown, Some("Stop")).unwrap();
        assert_eq!(read_sessions(&path).unwrap(), [old.clone()]);
        let mut foreign = old.clone();
        foreign.tool = crate::tool("claude");
        foreign.pid_started_at = Some("other-tool-birth".into());
        register(&path, foreign.clone()).unwrap();
        register_event(&path, old, Some("Stop")).unwrap();
        assert_eq!(read_sessions(&path).unwrap(), [foreign]);
    }

    #[test]
    fn a_real_start_or_operator_registration_can_reopen_an_ended_session() {
        for event in [None, Some("SessionStart")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.json");
            let mut ended = SessionRecord::new(
                crate::tool("grok"),
                "session".into(),
                Some(123),
                Some(456),
                PathBuf::from("/work"),
                None,
                None,
                None,
            );
            ended.pid_started_at = Some("old-birth".into());
            ended.mark_ending();
            register(&path, ended.clone()).unwrap();
            let mut resumed = ended;
            resumed.pid = Some(124);
            resumed.pid_started_at = Some("new-birth".into());
            resumed.mark_active();
            register_event(&path, resumed.clone(), event).unwrap();
            assert_eq!(read_sessions(&path).unwrap(), [resumed]);
        }
    }

    #[test]
    fn stop_only_refreshes_an_active_owner_while_start_admits_a_missing_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut record = SessionRecord::new(
            crate::tool("grok"),
            "session".into(),
            Some(123),
            Some(456),
            PathBuf::from("/work"),
            None,
            None,
            None,
        );
        record.pid_started_at = Some("birth".into());
        record.shell_pid_started_at = Some("shell-birth".into());
        register_event(&path, record.clone(), Some("Stop")).unwrap();
        assert_eq!(read_sessions(&path).unwrap(), []);
        register_event(&path, record.clone(), Some("SessionStart")).unwrap();
        record.transcript_path = Some(PathBuf::from("/work/updates.jsonl"));
        register_event(&path, record.clone(), Some("Stop")).unwrap();
        assert_eq!(read_sessions(&path).unwrap(), [record]);
    }

    #[test]
    fn late_stop_cannot_recreate_a_retired_session_or_an_unknown_missing_owner() {
        for tool in crate::Tool::all() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.json");
            let last = dir.path().join("last-sessions.json");
            let mut record = SessionRecord::new(
                tool,
                "ended".into(),
                Some(123),
                Some(456),
                PathBuf::from("/work"),
                None,
                None,
                None,
            );
            record.pid_started_at = Some("birth".into());
            record.shell_pid_started_at = Some("shell-birth".into());
            register_event(&path, record.clone(), Some("SessionStart")).unwrap();
            crate::commands::deregister::end_owned_record(&path, &last, &record, true).unwrap();
            register_event(&path, record.clone(), Some("Stop")).unwrap();
            assert_eq!(read_sessions(&path).unwrap(), []);
            let mut unknown = record.clone();
            unknown.session_id = "unknown".into();
            unknown.shell_pid_started_at = None;
            register_event(&path, unknown, Some("Stop")).unwrap();
            assert_eq!(read_sessions(&path).unwrap(), []);
            register_event(&path, record.clone(), Some("SessionStart")).unwrap();
            register_event(&path, record.clone(), Some("Stop")).unwrap();
            assert_eq!(read_sessions(&path).unwrap(), [record]);
        }
    }

    #[test]
    fn fields_from_a_newer_build_survive_an_older_build_rewriting_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        fs::write(
            &path,
            serde_json::json!([{
                "session_id": "abc", "tool": "claude", "directory": "/tmp",
                "session_name": null, "registered_at": "2020-01-01T00:00:00Z",
                "future_field": {"kept": true},
                "activity": {"state": "idle", "turn_id": "", "owner_pid": 1,
                    "owner_started_at": "", "pending_tools": [], "needs_attention": false,
                    "future_activity_field": 1},
                "background_tasks": [{"id": "b1", "type": "shell", "description": "d",
                    "future_task_field": "x"}]
            }])
            .to_string(),
        )
        .unwrap();

        with_sessions_mut(&path, |sessions| {
            sessions[0].mark_recoverable();
            Ok(())
        })
        .unwrap();

        let stored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored[0]["state"], "recoverable");
        assert_eq!(stored[0]["future_field"], serde_json::json!({"kept": true}));
        assert_eq!(stored[0]["activity"]["future_activity_field"], 1);
        assert_eq!(stored[0]["background_tasks"][0]["future_task_field"], "x");
    }

    #[test]
    fn a_later_registration_keeps_the_folder_the_session_was_started_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        let at = |directory: &str| {
            SessionRecord::new(
                crate::tool("claude"),
                "abc".to_string(),
                None,
                None,
                PathBuf::from(directory),
                None,
                None,
                None,
            )
        };
        register(
            &path,
            SessionRecord {
                launched_in: Some(PathBuf::from("/code/app")),
                ..at("/code/app")
            },
        )
        .unwrap();
        register(&path, at("/code/app/deeper")).unwrap();
        let stored = read_sessions(&path).unwrap();
        assert_eq!(stored[0].directory, PathBuf::from("/code/app/deeper"));
        assert_eq!(stored[0].launched_in, Some(PathBuf::from("/code/app")));
    }

    #[test]
    fn a_session_moved_by_claudes_cd_restores_in_its_new_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        let at = |directory: &str, project: &str| {
            SessionRecord::new(
                crate::tool("claude"),
                "abc".to_string(),
                None,
                None,
                PathBuf::from(directory),
                Some(PathBuf::from(format!(
                    "/home/.claude/projects/{project}/abc.jsonl"
                ))),
                None,
                None,
            )
        };
        let launched_in = || read_sessions(&path).unwrap()[0].launched_in.clone();
        register(
            &path,
            SessionRecord {
                launched_in: Some(PathBuf::from("/code/lead")),
                ..at("/code/lead", "-code")
            },
        )
        .unwrap();
        register(&path, at("/code", "-code")).unwrap();
        assert_eq!(launched_in(), Some(PathBuf::from("/code/lead")));
        register(&path, at("/code/go2rust/a.b", "-code-go2rust-a-b")).unwrap();
        assert_eq!(launched_in(), Some(PathBuf::from("/code/go2rust/a.b")));
        register(&path, at("/code/go2rust", "-code-go2rust-a-b")).unwrap();
        assert_eq!(launched_in(), Some(PathBuf::from("/code/go2rust/a.b")));
    }

    #[test]
    fn confirmed_interruptions_do_not_expire_or_depend_on_activity_time() {
        let mut record = SessionRecord::new(
            crate::tool("codex"),
            "idle".to_string(),
            None,
            None,
            PathBuf::from("/tmp"),
            None,
            None,
            None,
        );
        record.last_seen_at = Timestamp::now() - Duration::from_hours(72);
        record.mark_recoverable();
        assert!(record.restore_pending);
        record.recoverable_until = Some(Timestamp::now() - Duration::from_hours(24));
        assert!(!record.recoverable_expired());
        record.mark_active();
        assert!(!record.restore_pending);
        assert!(record.dead_at.is_none());
    }

    #[test]
    fn registry_updates_replace_complete_snapshots_and_preserve_concurrent_records() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active-sessions.json");
        ensure_store(&path).unwrap();
        let mut before = File::open(&path).unwrap();
        std::thread::scope(|scope| {
            for index in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    register(
                        path,
                        SessionRecord::new(
                            crate::tool("codex"),
                            format!("session-{index}"),
                            None,
                            None,
                            PathBuf::from("/tmp"),
                            None,
                            None,
                            None,
                        ),
                    )
                    .unwrap();
                });
            }
        });
        let mut original = String::new();
        before.read_to_string(&mut original).unwrap();
        assert_eq!(original, "[]\n");
        assert_eq!(read_sessions(&path).unwrap().len(), 8);
    }

    fn background_session(tool: &str, session_id: &str) -> SessionRecord {
        SessionRecord::new(
            crate::tool(tool),
            session_id.to_string(),
            Some(1),
            Some(10),
            PathBuf::from("/tmp/one"),
            None,
            None,
            Some("startup".to_string()),
        )
    }

    #[test]
    fn a_session_handed_off_before_it_registers_is_marked_when_it_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        let session = "6d27e092-0000-4000-8000-000000000000";
        assert_eq!(
            attach_after_lockout(&path, &session[..8]).unwrap(),
            Attach::Pending
        );
        register(
            &path,
            background_session("claude", "7e000000-0000-4000-8000-000000000000"),
        )
        .unwrap();
        register(&path, background_session("claude", session)).unwrap();
        let sessions = read_sessions(&path).unwrap();
        assert!(!sessions[0].attach_after_lockout);
        assert!(sessions[1].attach_after_lockout);
        assert!(sessions[1].attach_keeps_selection);
        assert!(!pending_attaches_path(&path).exists());

        register(&path, background_session("claude", session)).unwrap();
        assert!(read_sessions(&path).unwrap()[1].attach_after_lockout);
        assert!(read_sessions(&path).unwrap()[1].attach_keeps_selection);
    }

    #[test]
    fn a_registered_session_is_marked_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        let session = "6d27e092-0000-4000-8000-000000000000";
        register(&path, background_session("claude", session)).unwrap();
        assert_eq!(
            attach_after_lockout(&path, &session[..8]).unwrap(),
            Attach::Marked
        );
        assert!(read_sessions(&path).unwrap()[0].attach_after_lockout);
        assert!(read_sessions(&path).unwrap()[0].attach_keeps_selection);
        assert!(!pending_attaches_path(&path).exists());
    }

    #[test]
    fn a_pending_hand_off_waits_for_a_tool_with_a_background_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");
        let session = "6d27e092-0000-4000-8000-000000000000";
        attach_after_lockout(&path, &session[..8]).unwrap();
        register(&path, background_session("codex", session)).unwrap();
        assert!(!read_sessions(&path).unwrap()[0].attach_after_lockout);
        assert!(pending_attaches_path(&path).exists());
    }

    #[test]
    fn register_replaces_existing_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active-sessions.json");

        register(
            &path,
            SessionRecord::new(
                crate::tool("claude"),
                "abc".to_string(),
                Some(1),
                Some(10),
                PathBuf::from("/tmp/one"),
                None,
                None,
                Some("startup".to_string()),
            ),
        )
        .unwrap();
        register(
            &path,
            SessionRecord::new(
                crate::tool("claude"),
                "abc".to_string(),
                Some(2),
                Some(20),
                PathBuf::from("/tmp/two"),
                Some(PathBuf::from("/tmp/two.jsonl")),
                Some("name".to_string()),
                Some("resume".to_string()),
            ),
        )
        .unwrap();

        let sessions = read_sessions(&path).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].pid, Some(2));
        assert_eq!(sessions[0].shell_pid, Some(20));
        assert_eq!(sessions[0].directory, PathBuf::from("/tmp/two"));
        assert_eq!(sessions[0].state, SessionState::Active);
    }

    #[test]
    fn old_schema_deserializes_as_active() {
        let json = r#"[
          {
            "session_id": "abc",
            "tool": "claude",
            "pid": 42,
            "directory": "/tmp/project",
            "session_name": null,
            "registered_at": "2026-05-17T10:30:00Z"
          }
        ]"#;

        let sessions: Vec<SessionRecord> = serde_json::from_str(json).unwrap();
        assert_eq!(sessions[0].pid, Some(42));
        assert_eq!(sessions[0].state, SessionState::Active);
        assert!(sessions[0].transcript_path.is_none());
    }

    #[test]
    fn mark_active_clears_restored_cooldown_source() {
        let mut session = SessionRecord::new(
            crate::tool("claude"),
            "abc".to_string(),
            Some(1),
            Some(2),
            PathBuf::from("/tmp/p"),
            None,
            None,
            Some("restored".to_string()),
        );
        session.mark_recoverable();
        assert_eq!(session.state, SessionState::Recoverable);
        session.mark_active();
        assert_eq!(session.state, SessionState::Active);
        assert!(session.source.is_none());
        assert!(session.dead_at.is_none());
    }

    #[test]
    fn ending_session_dies_at_its_session_end_not_at_settlement() {
        let mut session = SessionRecord::new(
            crate::tool("claude"),
            "abc".to_string(),
            Some(1),
            Some(2),
            PathBuf::from("/tmp/p"),
            None,
            None,
            None,
        );
        session.mark_ending();
        assert_eq!(session.state, SessionState::Ending);
        let ending_at = session.ending_at.unwrap();

        session.mark_recoverable();
        assert_eq!(session.dead_at, Some(ending_at));
        assert_eq!(
            session.recoverable_until,
            Some(ending_at + Duration::from_hours(DEFAULT_RECOVERABLE_DAYS * 24))
        );

        session.mark_active();
        assert!(session.ending_at.is_none());
    }
}
