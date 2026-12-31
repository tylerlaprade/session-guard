use crate::adapters::{
    NamedTab, OpenedTab, Selection, TabsOnScreen, TerminalAdapter, TerminalTab, adapter_for,
    shell_quote,
};
use crate::cargo_targets;
use crate::harness::{Discovery, Integration};
use crate::last_sessions::{self, LastSessionRecord};
use crate::lockout::{self, Lockout};
use crate::paths;
use crate::process::{self, ProcInfo, ProcessSnapshot};
use crate::scan;
use crate::sessions::{self, SessionRecord, SessionState};
use crate::transcripts;
use crate::{TerminalKind, Tool};
use anyhow::{Context, Result};
use fs2::FileExt;
use signal_hook::consts::signal::{SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
use signal_hook::flag;
use std::collections::{BTreeMap, BTreeSet};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const CARGO_TARGET_CLEANUP_MONITOR_CYCLES: u16 = 60;

#[derive(Debug, Default)]
pub struct RestoreSummary {
    /// Restores per harness, keyed by tool. Harness-agnostic so a new harness
    /// counts itself without a new field.
    pub restored: BTreeMap<Tool, usize>,
    pub pruned_missing_dirs: usize,
    pub pruned_without_conversation: usize,
    pub pruned_duplicates: usize,
    pub fallback_sessions: usize,
    pub retired: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    /// The sessions that failed, as a person would name them.
    pub failed_names: Vec<String>,
    /// Sessions left unopened because the terminal could not take a tab yet.
    pub held: Vec<SessionRecord>,
    pub held_reason: Option<String>,
    /// Sessions resumed in the background instead, to get a tab later.
    pub backgrounded: usize,
    /// The terminal's lockout state when the pass held its sessions.
    pub held_lockout: Option<Lockout>,
    to_type_again: Vec<FailedRestore>,
}

impl RestoreSummary {
    pub fn restored_total(&self) -> usize {
        self.restored.values().sum()
    }

    pub fn record_restore(&mut self, tool: Tool) {
        *self.restored.entry(tool).or_default() += 1;
    }

    pub fn message(&self) -> String {
        use std::fmt::Write as _;
        let mut per_tool: Vec<String> = Tool::all()
            .map(|tool| {
                format!(
                    "{} {}",
                    self.restored.get(&tool).copied().unwrap_or_default(),
                    tool.spec().display_name
                )
            })
            .collect();
        match self.restored.get(&Tool::editor()).copied() {
            Some(1) => per_tool.push("1 editor".to_string()),
            Some(editors) if editors > 1 => per_tool.push(format!("{editors} editors")),
            _ => {}
        }
        let held = format!(
            "Held {} sessions: {}.",
            self.held.len(),
            self.held_reason.as_deref().unwrap_or_default()
        );
        let mut message = if self.restored_total() == 0 && !self.held.is_empty() {
            held.clone()
        } else {
            format!(
                "Restored {} sessions ({}).",
                self.restored_total(),
                per_tool.join(", ")
            )
        };
        let _ = write!(
            message,
            " Pruned {} (directory gone).",
            self.pruned_missing_dirs
        );
        if self.pruned_without_conversation > 0 {
            let _ = write!(
                message,
                " Pruned {} that never started a conversation.",
                self.pruned_without_conversation
            );
        }
        if self.pruned_duplicates > 0 {
            let _ = write!(
                message,
                " Pruned {} duplicate entries.",
                self.pruned_duplicates
            );
        }
        if self.fallback_sessions > 0 {
            let _ = write!(
                message,
                " Added {} transcript fallback sessions.",
                self.fallback_sessions
            );
        }
        if self.retired > 0 {
            let _ = write!(message, " Retired {} ended sessions.", self.retired);
        }
        if self.failed > 0 {
            let _ = write!(message, " Failed to restore {} sessions.", self.failed);
        }
        if self.restored_total() > 0 && !self.held.is_empty() {
            let _ = write!(message, " {held}");
        }
        if self.backgrounded > 0 {
            let _ = write!(
                message,
                " Resumed {} in the background: {}.",
                self.backgrounded,
                self.held_reason.as_deref().unwrap_or_default()
            );
        }
        message
    }
}

#[derive(Debug, Default)]
pub struct MonitorSummary {
    pub marked_recoverable: usize,
    pub pruned_expired: usize,
}

#[derive(Debug, Default)]
pub struct SettleSummary {
    pub retired: usize,
    pub marked_recoverable: usize,
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode<'a> {
    Startup,
    Manual,
    All,
    /// Only the sessions an earlier pass held for a lockout.
    Held,
    /// Only the sessions whose tool the crash watch saw crash.
    Crashed(&'a HashMap<String, i32>),
}

pub fn run() -> Result<()> {
    fs::create_dir_all(paths::config_dir()?)?;
    sessions::ensure_store(&paths::sessions_file()?)?;

    if let Some(pid) = running_daemon_pid()? {
        println!("session-guard daemon already running with pid {pid}");
        return Ok(());
    }

    write_pid_file()?;
    publish_reader_identity(&paths::daemon_heartbeat()?)?;
    log_line("daemon started")?;
    let mut lockout_watcher = start_lockout_watcher();
    let mut exit_watcher = start_exit_watcher();
    let unlocks = watch_unlocks();
    update_installed_hooks()?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let restore_requested = Arc::new(AtomicBool::new(false));
    let restore_all_requested = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&shutdown))?;
    flag::register(SIGINT, Arc::clone(&shutdown))?;
    flag::register(SIGUSR1, Arc::clone(&restore_requested))?;
    flag::register(SIGUSR2, Arc::clone(&restore_all_requested))?;

    let summary = restore_once(RestoreMode::Startup)?;

    announce_failures(&summary);
    log_line(&summary.message())?;
    for error in &summary.errors {
        log_line(error)?;
    }
    let mut held_under = held_lockout(&summary);

    let mut previous_rejections = scan::Rejections::new();
    let added = reconcile_from_scan(&mut previous_rejections)?;
    if added > 0 {
        log_line(&format!("scan added {added} sessions"))?;
    }
    // First observation of this epoch; failures (e.g. disk full) must not
    // stop monitoring, and the registry writes fail loudly on their own.
    let _ = write_daemon_heartbeat();
    run_cargo_target_cleanup()?;

    let mut seconds_until_monitor = 60;
    let mut seconds_until_settle = SESSION_END_SETTLE_INTERVAL_SECS;
    let mut terminal_watches: HashMap<TerminalKind, TerminalWatch> = HashMap::new();
    let terminal_exits = process::ExitWatch::new()
        .map_err(|error| {
            let _ = log_line(&format!("terminal exit watch failed to start: {error:#}"));
        })
        .ok();
    let mut crash_restarts = crate::crash_restart::CrashRestarts::default();
    let mut attempted_crashes = HashMap::new();
    let mut monitor_cycles_until_cleanup = CARGO_TARGET_CLEANUP_MONITOR_CYCLES;
    let mut tool_watch = ToolWatch::new();
    if let (Some(watch), Ok(processes)) = (tool_watch.as_mut(), ProcessSnapshot::capture()) {
        watch.watch_live(&processes)?;
        log_line(&format!(
            "watching {} live tools for a kill",
            watch.watched.len()
        ))?;
    }
    while !shutdown.load(Ordering::Relaxed) {
        let second = Instant::now() + Duration::from_secs(1);
        match tool_watch.as_mut() {
            Some(watch) => {
                while Instant::now() < second {
                    for (pid, started, exit) in watch.exits_before(second) {
                        reopen_killed_tool(pid, started.as_deref(), exit)?;
                    }
                }
            }
            None => thread::sleep(Duration::from_secs(1)),
        }

        if restore_requested.swap(false, Ordering::Relaxed) {
            let summary = restore_once(RestoreMode::Manual)?;
            announce_failures(&summary);
            log_line(&format!("manual restore: {}", summary.message()))?;
            for error in &summary.errors {
                log_line(error)?;
            }
            held_under = held_lockout(&summary).or(held_under);
        }
        if restore_all_requested.swap(false, Ordering::Relaxed) {
            let summary = restore_once(RestoreMode::All)?;
            announce_failures(&summary);
            log_line(&format!("manual restore --all: {}", summary.message()))?;
            for error in &summary.errors {
                log_line(error)?;
            }
            held_under = held_lockout(&summary).or(held_under);
        }
        // A pass held while the state was unknown reruns once the terminal is
        // known to be locked out, so its Claude sessions resume in the
        // background, and again once the lockout lifts.
        if let Some(seen) = &held_under
            && let Ok(terminal) = configured_terminal()
        {
            let now = lockout::lockout(terminal);
            if now == Lockout::Clear
                || now == Lockout::NotRunning
                || (resumes_in_background(&now) && *seen != now)
            {
                let summary = restore_once(RestoreMode::Held)?;
                announce_failures(&summary);
                log_line(&format!("held restore: {}", summary.message()))?;
                for error in &summary.errors {
                    log_line(error)?;
                }
                held_under = held_lockout(&summary);
            }
        }

        // Background sessions get their tabs the moment the screen unlocks,
        // not at the next settle pass.
        if unlocks
            .as_ref()
            .is_some_and(|unlocks| unlocks.take().unwrap_or(false))
            && let Ok(processes) = ProcessSnapshot::capture()
        {
            attach_backgrounded(&processes)?;
        }

        seconds_until_settle -= 1;
        let settle_tick = seconds_until_settle == 0;
        if settle_tick {
            seconds_until_settle = SESSION_END_SETTLE_INTERVAL_SECS;
        }
        let tab_offered = crate::fresh_tab::waiting()?;
        let mut terminal_returning = false;
        for watch in terminal_watches.values_mut() {
            terminal_returning |= watch.returning();
        }
        if (settle_tick || tab_offered || terminal_returning)
            && let Ok(processes) = ProcessSnapshot::capture()
        {
            if settle_tick {
                crate::continuation::observe(&processes)?;
                if let Some(watch) = tool_watch.as_mut() {
                    watch.watch_live(&processes)?;
                }
                for session in reopen_in_living_tabs(&processes)? {
                    log_line(&format!(
                        "restored in the tab it crashed in: {} {}",
                        session.tool, session.session_id
                    ))?;
                }
                let crashes = unattempted_crashes(&mut attempted_crashes, &processes)?;
                if !crashes.is_empty() {
                    let summary = restore_once(RestoreMode::Crashed(&crashes))?;
                    announce_failures(&summary);
                    log_line(&format!("crashed out of its tab: {}", summary.message()))?;
                    for error in &summary.errors {
                        log_line(error)?;
                    }
                    held_under = held_lockout(&summary).or(held_under);
                }
                let released = release_closed_tabs(&processes)?;
                if released > 0 {
                    log_line(&format!(
                        "released {released} sessions that ended under a running terminal"
                    ))?;
                }
                attach_backgrounded(&processes)?;
                let summary = settle_endings()?;
                for error in &summary.unresolved {
                    log_line(error)?;
                }
                if summary.retired > 0 || summary.marked_recoverable > 0 {
                    log_line(&format!(
                        "settled {} ended sessions: {} retired, {} recoverable",
                        summary.retired + summary.marked_recoverable,
                        summary.retired,
                        summary.marked_recoverable
                    ))?;
                }
            }
            if settle_tick && let Some(exits) = &terminal_exits {
                restart_crashed_terminals(&mut crash_restarts, exits, &processes)?;
            }
            if terminal_returned_with_victims(&mut terminal_watches, &processes, tab_offered)? {
                let summary = restore_once(RestoreMode::Manual)?;
                announce_failures(&summary);
                log_line(&format!("terminal returned: {}", summary.message()))?;
                for error in &summary.errors {
                    log_line(error)?;
                }
                held_under = held_lockout(&summary).or(held_under);
            }
            if tab_offered {
                crate::fresh_tab::decline()?;
            }
        }

        seconds_until_monitor -= 1;
        if seconds_until_monitor == 0 {
            let added = reconcile_from_scan(&mut previous_rejections)?;
            if added > 0 {
                log_line(&format!("scan added {added} sessions"))?;
            }

            let summary = monitor_once()?;
            if let Ok(processes) = ProcessSnapshot::capture() {
                record_tab_positions(&processes)?;
            }
            if summary.marked_recoverable > 0 {
                log_line(&format!(
                    "monitor marked {} sessions recoverable",
                    summary.marked_recoverable
                ))?;
            }
            if summary.pruned_expired > 0 {
                log_line(&format!(
                    "monitor pruned {} expired recoverable sessions",
                    summary.pruned_expired
                ))?;
            }

            if lockout_watcher
                .as_ref()
                .is_some_and(|watcher| !watcher.is_running())
            {
                if let Some(Err(error)) = lockout_watcher.take().map(lockout::Watcher::reap) {
                    log_line(&format!("lockout watcher stopped: {error:#}"))?;
                }
                log_line("restarting the lockout watcher")?;
                lockout_watcher = start_lockout_watcher();
            }
            if exit_watcher
                .as_ref()
                .is_some_and(|watcher| !watcher.is_running())
            {
                if let Some(Err(error)) = exit_watcher.take().map(crate::exit_watch::Watcher::reap)
                {
                    log_line(&format!("exit watcher stopped: {error:#}"))?;
                }
                log_line("restarting the exit watcher")?;
                exit_watcher = start_exit_watcher();
            }

            monitor_cycles_until_cleanup -= 1;
            if monitor_cycles_until_cleanup == 0 {
                run_cargo_target_cleanup()?;
                monitor_cycles_until_cleanup = CARGO_TARGET_CLEANUP_MONITOR_CYCLES;
            }
            seconds_until_monitor = 60;
        }
    }

    if let Some(Err(error)) = lockout_watcher.map(lockout::Watcher::stop) {
        log_line(&format!("lockout watcher did not stop cleanly: {error:#}"))?;
    }
    if let Some(Err(error)) = exit_watcher.map(crate::exit_watch::Watcher::reap) {
        log_line(&format!("exit watcher did not stop cleanly: {error:#}"))?;
    }
    log_line("daemon stopped")?;
    remove_pid_file_if_current()?;
    Ok(())
}

fn start_exit_watcher() -> Option<crate::exit_watch::Watcher> {
    crate::exit_watch::Watcher::start()
        .map_err(|error| {
            let _ = log_line(&format!("exit watcher failed to start: {error:#}"));
        })
        .ok()
}

fn watch_unlocks() -> Option<crate::screen::Unlocks> {
    crate::screen::Unlocks::watch()
        .map_err(|error| {
            let _ = log_line(&format!("screen unlock watch failed to start: {error:#}"));
        })
        .ok()
}

/// Only a lockout is worth a detour through the background; a state still
/// being read or unknown is held as it is.
fn resumes_in_background(lockout: &Lockout) -> bool {
    match lockout {
        Lockout::Engaged | Lockout::ScreenLocked => true,
        Lockout::Clear
        | Lockout::NotRunning
        | Lockout::Reading
        | Lockout::Deciding
        | Lockout::Unknown(_) => false,
    }
}

fn held_lockout(summary: &RestoreSummary) -> Option<Lockout> {
    summary
        .held_lockout
        .clone()
        .filter(|_| !summary.held.is_empty())
}

fn start_lockout_watcher() -> Option<lockout::Watcher> {
    let terminal = configured_terminal()
        .ok()
        .filter(|terminal| terminal.adds_tabs_to_windows())?;
    lockout::Watcher::start(terminal)
        .map_err(|error| {
            let _ = log_line(&format!("lockout watcher failed to start: {error:#}"));
        })
        .ok()
}

fn run_cargo_target_cleanup() -> Result<()> {
    match cargo_targets::cleanup_once() {
        Ok(summary) => {
            if summary.owned_targets > 0 {
                log_line(&format!(
                    "cleanup removed {} abandoned session-owned Cargo targets",
                    summary.owned_targets
                ))?;
            }
            for error in summary.errors {
                log_line(&error)?;
            }
        }
        Err(error) => log_line(&format!("Cargo target cleanup failed: {error:#}"))?,
    }
    Ok(())
}

// A newer build brings its own hooks; the daemon starts after every install,
// so it updates the hooks already in place instead of waiting for a manual
// `install-hooks`. A harness whose hooks cannot be updated keeps the old ones.
fn update_installed_hooks() -> Result<()> {
    for tool in Tool::all() {
        match crate::hooks::installed(tool)
            .and_then(|installed| installed.then(|| crate::hooks::install(tool)).transpose())
        {
            Ok(Some(change)) if change.changed => {
                log_line(&format!("updated {} hooks", tool.spec().display_name))?;
            }
            Ok(_) => {}
            Err(error) => log_line(&format!(
                "could not update {} hooks: {error:#}",
                tool.spec().display_name
            ))?,
        }
    }
    Ok(())
}

fn exclude_registered(
    rejected: &mut scan::Rejections,
    sessions: &[SessionRecord],
    snapshot: Option<&ProcessSnapshot>,
) {
    rejected.retain(|pid, _| {
        !sessions.iter().any(|session| {
            session.pid == Some(*pid)
                && session.state == SessionState::Active
                && snapshot.is_none_or(|processes| session_tool_is_alive(session, processes))
        })
    });
}

fn report_rejections(
    previous: &mut scan::Rejections,
    current: scan::Rejections,
    mut report: impl FnMut(&str) -> Result<()>,
) {
    for (pid, reason) in &current {
        if previous.get(pid) != Some(reason) {
            let _ = report(&format!("idle resume skipped pid={pid}: {reason}"));
        }
    }
    *previous = current;
}

fn reconcile_from_scan(previous: &mut scan::Rejections) -> Result<usize> {
    let mut rejected = scan::Rejections::new();
    let path = paths::sessions_file()?;
    let _ = sessions::repair_if_corrupt(&path)?;
    let Ok(processes) = process::list_processes() else {
        return Ok(0);
    };
    let discovery = scan::discover_sessions(&processes, &mut rejected);
    let complete = discovery.is_ok();
    let mut scanned = discovery.unwrap_or_default();
    let snapshot = ProcessSnapshot::capture().ok();
    if let Some(snapshot) = snapshot.as_ref() {
        let tracked: HashSet<i32> = sessions::read_sessions(&path)?
            .iter()
            .filter(|session| session_tool_is_alive(session, snapshot))
            .filter_map(|session| session.pid)
            .collect();
        scanned.extend(scan::discover_editors(&processes, &tracked));
    }

    let added = sessions::with_sessions_mut(&path, |sessions| {
        let mut added = 0;
        for scanned_session in scanned {
            if scanned_session.tool.spec().discover_process.is_some() {
                let reason = match snapshot.as_ref() {
                    None => Some("process snapshot unavailable"),
                    Some(snapshot) if !session_is_alive(&scanned_session, snapshot) => {
                        Some("client or shell no longer live")
                    }
                    Some(snapshot) if !can_adopt_scanned(&scanned_session, sessions, snapshot) => {
                        Some("conflicting or ending registry owner")
                    }
                    Some(_) => None,
                };
                if let Some(reason) = reason {
                    if let Some(pid) = scanned_session.pid {
                        rejected.insert(pid, reason);
                    }
                    continue;
                }
            }
            if let Some(existing) = sessions
                .iter_mut()
                .find(|session| session.session_id == scanned_session.session_id)
            {
                existing.pid = scanned_session.pid;
                existing
                    .pid_started_at
                    .clone_from(&scanned_session.pid_started_at);
                if scanned_session.tool.spec().discover_process.is_some() {
                    existing.shell_pid = scanned_session.shell_pid;
                    existing
                        .shell_pid_started_at
                        .clone_from(&scanned_session.shell_pid_started_at);
                    existing.server_pid = scanned_session.server_pid;
                    existing
                        .server_pid_started_at
                        .clone_from(&scanned_session.server_pid_started_at);
                    existing.terminal_tab = scanned_session.terminal_tab;
                    existing.directory = scanned_session.directory;
                    existing.transcript_path = scanned_session.transcript_path;
                    existing.source = scanned_session.source;
                }
                existing.mark_active();
            } else {
                sessions.push(scanned_session);
                added += 1;
            }
        }
        exclude_registered(&mut rejected, sessions, snapshot.as_ref());
        Ok(added)
    })?;
    if complete {
        report_rejections(previous, rejected, log_line);
    }
    Ok(added)
}

fn can_adopt_scanned(
    candidate: &SessionRecord,
    sessions: &[SessionRecord],
    processes: &ProcessSnapshot,
) -> bool {
    !sessions.iter().any(|known| {
        if known.session_id == candidate.session_id {
            known.tool != candidate.tool
                || (known.state == SessionState::Ending
                    && (known.crashed_by.is_none()
                        || (known.pid == candidate.pid
                            && known.pid_started_at == candidate.pid_started_at)))
                || (session_is_alive(known, processes)
                    && (known.pid != candidate.pid
                        || known.pid_started_at != candidate.pid_started_at))
        } else {
            matches!(known.state, SessionState::Active | SessionState::Ending)
                && known.pid == candidate.pid
                && known.pid_started_at == candidate.pid_started_at
        }
    })
}

const RESTORE_RECEIPT_TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_REPORT_WAIT: Duration = Duration::from_secs(3);
const STATUS_POLL: Duration = Duration::from_millis(100);
const TYPED_LINE_WAIT: Duration = Duration::from_secs(5);
const SHELL_PROMPT_WAIT: Duration = Duration::from_secs(2);
// `claude --bg` starts its background service on first use.
const BACKGROUND_START_TIMEOUT: Duration = Duration::from_secs(60);
// A terminal quitting gracefully closes tabs one by one and can still be
// running when a tab's SessionEnd fires; a crashed one is gone before the hooks
// run and may already be back (2026-09-03: Ghostty died at :51, the hooks
// fired at :52, its relaunch started at :55). The aftermath is judged only
// after this grace, and only a terminal older than the shell counts as its
// owner.
const SESSION_END_GRACE_SECS: i64 = 10;
const SESSION_END_SETTLE_INTERVAL_SECS: u32 = 5;
// AppleScript into a terminal that is still launching fails or opens ghost
// tabs, so a returned terminal is given this long before its tabs come back.
const TERMINAL_RELAUNCH_SETTLE_SECS: i64 = 5;
// A terminal that went down is watched every second for this long, so its tabs
// come back the moment it answers rather than at the next settle pass.
const TERMINAL_RETURN_WATCH: Duration = Duration::from_secs(120);

pub fn restore_once(mode: RestoreMode<'_>) -> Result<RestoreSummary> {
    let restore_lock = crate::commands::restore::lock()?;
    restore_lock.lock_exclusive()?;
    let path = paths::sessions_file()?;
    let _ = sessions::repair_if_corrupt(&path)?;
    let fallback_sessions =
        if !matches!(mode, RestoreMode::Crashed(_)) && sessions::read_sessions(&path)?.is_empty() {
            transcripts::discover_recent_sessions().unwrap_or_default()
        } else {
            Vec::new()
        };
    // The previous epoch's final observation, read before this epoch starts
    // writing its own heartbeats.
    let heartbeat = match mode {
        RestoreMode::Startup => read_daemon_heartbeat()?,
        RestoreMode::Manual | RestoreMode::All | RestoreMode::Held | RestoreMode::Crashed(_) => {
            None
        }
    };
    let rebooted = heartbeat
        .as_ref()
        .is_some_and(|value| value.boot_changed(process::boot_identifier().as_deref()));
    // One ps pass for every liveness check below: per-PID ps calls under the
    // exclusive sessions lock stall hook-driven register/deregister (codex
    // kills its SessionEnd hook after one second).
    let processes = ProcessSnapshot::capture()?;
    let listed = process::list_processes()?;
    let terminal = configured_terminal().ok();
    let selected = |session: &SessionRecord| match mode {
        RestoreMode::Crashed(crashes) => session.pid.is_some_and(|pid| {
            crashes.get(&session.session_id) == Some(&pid)
                && crashed_out_of_its_tab(
                    session,
                    &processes,
                    terminal_executable(session, terminal).as_deref(),
                )
        }),
        RestoreMode::Startup | RestoreMode::All | RestoreMode::Manual | RestoreMode::Held => true,
    };
    let awaiting_workspace = match crate::workspaces::cw() {
        Some(cw) => {
            let mut records = sessions::read_sessions(&path)?;
            records.retain(&selected);
            rebuild_missing_workspaces(&cw, &records, &processes, log_line)?
        }
        None => HashSet::new(),
    };
    let last_sessions_path = paths::last_sessions_file()?;

    // Phase 1: decide who to restore under the sessions lock (no AppleScript).
    let (mut summary, to_open) = sessions::with_sessions_mut(&path, |sessions| {
        let mut summary = RestoreSummary::default();
        if sessions.is_empty() && !fallback_sessions.is_empty() {
            summary.fallback_sessions = fallback_sessions.len();
            sessions.extend(fallback_sessions.clone());
        }

        let (candidates, mut alive_kept): (Vec<_>, Vec<_>) =
            std::mem::take(sessions).into_iter().partition(&selected);
        let unique = deduplicate_sessions(candidates, &mut summary, &processes);
        let mut to_open = Vec::new();

        for mut session in unique {
            let was_recoverable = session.state == SessionState::Recoverable;

            if session.state == SessionState::Ending
                && ending_verdict(
                    &session,
                    &processes,
                    terminal_executable(&session, terminal).as_deref(),
                ) == EndingVerdict::Retire
            {
                remember(&last_sessions_path, &session)?;
                summary.retired += 1;
                continue;
            }

            if session_is_alive(&session, &processes) {
                session.mark_active();
                alive_kept.push(session);
                continue;
            }

            if owned_where_it_runs(&mut session, &listed) {
                log_line(&format!(
                    "already running, so owned rather than reopened: {} {}",
                    session.tool, session.session_id
                ))?;
                alive_kept.push(session);
                continue;
            }

            if scan::is_unused_spare(session.tool, &session.session_id) {
                log_line(&format!(
                    "skipped unused spare: {} {}",
                    session.tool, session.session_id
                ))?;
                alive_kept.push(session);
                continue;
            }

            if let Some(launched_in) = launch_directory(&session) {
                session.directory = launched_in;
            }

            if !session.directory.is_dir() && awaiting_workspace.contains(&session.session_id) {
                alive_kept.push(session);
                continue;
            }

            if !session.directory.is_dir() {
                log_line(&format!(
                    "pruned a session whose folder is gone: {} {} {}",
                    session.tool,
                    session.session_id,
                    session.directory.display()
                ))?;
                summary.pruned_missing_dirs += 1;
                continue;
            }

            if never_started_a_conversation(&session) {
                log_line(&format!(
                    "pruned session that never started a conversation: {} {}",
                    session.tool, session.session_id
                ))?;
                summary.pruned_without_conversation += 1;
                continue;
            }

            session.mark_recoverable();

            if mode == RestoreMode::Held && !session.held_for_lockout {
                alive_kept.push(session);
                continue;
            }

            if mode == RestoreMode::Startup
                && was_recoverable
                && !rebooted
                && !session.held_for_lockout
            {
                alive_kept.push(session);
                continue;
            }

            // Shell still up ⇒ Ghostty/terminal tab still exists. Opening
            // another tab duplicates work that is already on screen.
            if session_shell_is_alive(&session, &processes) {
                alive_kept.push(session);
                continue;
            }

            if mode != RestoreMode::All && !session.restore_pending && !session.held_for_lockout {
                alive_kept.push(session);
                continue;
            }

            if rebooted {
                session.tab_ended_by_reboot = true;
            }
            to_open.push(session);
        }

        to_open.sort_by_key(tab_order);
        *sessions = alive_kept
            .into_iter()
            .chain(to_open.iter().cloned())
            .collect();
        Ok((summary, to_open))
    })?;

    open_restores(to_open, &mut summary)?;
    Ok(summary)
}

// Phase 2 of a restore: open tabs without holding the exclusive sessions lock.
// A tab added while Screen Time has the terminal locked out crashes the
// terminal when the lockout lifts, so each tab waits on that answer.
fn open_restores(to_open: Vec<SessionRecord>, summary: &mut RestoreSummary) -> Result<()> {
    let path = paths::sessions_file()?;
    let mut attempted = Vec::new();
    for (kind, sessions) in by_terminal(to_open, session_terminal)? {
        open_restores_in(kind, sessions, summary, &mut attempted, &path)?;
    }
    type_failed_restores_again(&path, summary)?;
    record_holds(&path, &attempted, &summary.held)
}

/// The sessions in their order, grouped by the terminal each ran in, so a
/// terminal that cannot take a tab yet holds only its own sessions.
fn by_terminal(
    sessions: Vec<SessionRecord>,
    terminal: impl Fn(&SessionRecord) -> Result<TerminalKind>,
) -> Result<Vec<(TerminalKind, Vec<SessionRecord>)>> {
    let mut groups: Vec<(TerminalKind, Vec<SessionRecord>)> = Vec::new();
    for session in sessions {
        let kind = terminal(&session)?;
        match groups.iter_mut().find(|(terminal, _)| *terminal == kind) {
            Some((_, group)) => group.push(session),
            None => groups.push((kind, vec![session])),
        }
    }
    Ok(groups)
}

fn open_restores_in(
    kind: TerminalKind,
    to_open: Vec<SessionRecord>,
    summary: &mut RestoreSummary,
    attempted: &mut Vec<String>,
    path: &std::path::Path,
) -> Result<()> {
    if !kind.adds_tabs_to_windows() {
        return open_restores_at_once(kind, to_open, summary, attempted);
    }
    let adapter = adapter_for(kind);
    let mut focus = FocusReturn::default();
    let mut in_view = InViewTab::default();
    let mut to_open = to_open.into_iter();
    while let Some(session) = to_open.next() {
        let lockout = match lockout::lockout(kind) {
            Lockout::NotRunning => match launch_terminal(kind) {
                Ok(()) => {
                    log_line(&format!("launching {kind} for a restore"))?;
                    Lockout::Deciding
                }
                Err(error) => {
                    for session in std::iter::once(session).chain(to_open) {
                        summary.failed += 1;
                        summary.failed_names.push(display_name(&session));
                        summary.errors.push(format!(
                            "failed to restore {}: could not launch {kind}: {error:#}",
                            session.session_id
                        ));
                    }
                    break;
                }
            },
            known => known,
        };
        let held_reason = match &lockout {
            Lockout::Clear => None,
            Lockout::Engaged => Some(format!("{kind} is locked out by Screen Time")),
            Lockout::ScreenLocked => Some("the screen is locked".to_string()),
            Lockout::NotRunning => Some(format!("{kind} is not running")),
            Lockout::Deciding => Some(format!(
                "Screen Time has not answered for {kind}'s launch yet"
            )),
            Lockout::Reading => Some(format!(
                "the lockout watcher is still reading {kind}'s state from the log"
            )),
            Lockout::Unknown(reason) => Some(format!(
                "cannot tell whether {kind} is locked out: {reason}"
            )),
        };
        if let Some(reason) = held_reason {
            for session in std::iter::once(session).chain(to_open) {
                let Some(background) = session
                    .tool
                    .spec()
                    .background
                    .as_ref()
                    .filter(|_| resumes_in_background(&lockout))
                else {
                    summary.held.push(session);
                    continue;
                };
                match start_in_background(path, &session, background) {
                    Ok(()) => {
                        log_line(&format!(
                            "resumed in the background until the terminal can take a tab: {} {}",
                            session.tool, session.session_id
                        ))?;
                        summary.backgrounded += 1;
                    }
                    Err(error) => {
                        summary.errors.push(format!(
                            "failed to resume {} in the background: {error:#}",
                            session.session_id
                        ));
                        summary.held.push(session);
                    }
                }
            }
            summary.held_reason = Some(reason);
            summary.held_lockout = Some(lockout);
            break;
        }
        attempted.push(session.session_id.clone());

        focus.note(adapter.as_ref());
        let typed = restore_line(path, &session.session_id)
            .and_then(|line| type_restore(adapter.as_ref(), &session, line, &|| ()));
        let (reopened, typed) = match typed {
            Ok(typed) => typed,
            Err(error) => {
                record_owner(summary, &session, Err(error))?;
                continue;
            }
        };
        if reopened == Reopened::TabClosed {
            retire_closed_tab(path, &session)?;
            log_line(&format!(
                "retired a session whose tab was closed in {kind}: {} {}",
                session.tool, session.session_id
            ))?;
            summary.retired += 1;
            continue;
        }
        in_view.opened(&session);
        let owned = wait_for_restore_owner(path, &session.session_id, reopened.tab(&session));
        record_first_try(summary, kind, session, Some(typed), owned.map(drop))?;
    }
    if let Err(error) = in_view.give_back(adapter.as_ref(), path) {
        log_line(&format!(
            "could not return the tab in view to its place: {error:#}"
        ))?;
    }
    if let Err(error) = focus.give_back(adapter.as_ref()) {
        log_line(&format!(
            "could not give the focus back after a restore: {error:#}"
        ))?;
    }
    Ok(())
}

fn open_restores_at_once(
    kind: TerminalKind,
    mut to_open: Vec<SessionRecord>,
    summary: &mut RestoreSummary,
    attempted: &mut Vec<String>,
) -> Result<()> {
    let path = paths::sessions_file()?;
    let adapter = adapter_for(kind);
    if !adapter.is_running()
        && let Err(error) = launch_terminal(kind)
    {
        log_line(&format!("could not start {kind} for a restore: {error:#}"))?;
        summary.held.extend(to_open);
        summary.held_reason = Some(format!("{kind} is not running"));
        return Ok(());
    }
    let on_screen = adapter.tabs_on_screen().unwrap_or_else(|error| {
        let _ = log_line(&format!("could not read {kind}'s tab order: {error:#}"));
        TabsOnScreen::default()
    });
    to_open.sort_by_key(|session| on_screen.restore_rank(named_tab(session)));
    attempted.extend(to_open.iter().map(|session| session.session_id.clone()));
    let (in_view, rest): (Vec<_>, Vec<_>) = to_open
        .into_iter()
        .partition(|session| !on_screen.restore_rank(named_tab(session)).0);
    reopen_together(kind, &on_screen, in_view, summary, &path)?;
    reopen_together(kind, &on_screen, rest, summary, &path)
}

fn named_tab(session: &SessionRecord) -> Option<&str> {
    session.terminal_tab.as_ref().map(|tab| tab.id.as_str())
}

fn reopen_together(
    kind: TerminalKind,
    on_screen: &TabsOnScreen,
    to_open: Vec<SessionRecord>,
    summary: &mut RestoreSummary,
    path: &std::path::Path,
) -> Result<()> {
    let reopened = reopen_in_turn(
        to_open,
        |session, ready| reopen_named(adapter_for(kind).as_ref(), on_screen, session, ready),
        |session, (reopened, _)| confirm_start(adapter_for(kind).as_ref(), path, session, reopened),
    );
    let mut awaiting = Vec::new();
    for (session, reopened, started) in reopened {
        let (reopened, typed) = match reopened {
            Ok(reopened) => reopened,
            Err(error) => {
                record_owner(summary, &session, Err(error))?;
                continue;
            }
        };
        if let Some(owned) = started {
            record_first_try(summary, kind, session, typed, owned)?;
            continue;
        }
        match reopened {
            Reopened::TabClosed => {
                retire_closed_tab(path, &session)?;
                log_line(&format!(
                    "retired a session whose tab was closed in {kind}: {} {}",
                    session.tool, session.session_id
                ))?;
                summary.retired += 1;
            }
            Reopened::ByTerminal => {
                log_line(&format!(
                    "{kind} resumes it in its tab itself: {} {}",
                    session.tool, session.session_id
                ))?;
                awaiting.push((session, reopened, None));
            }
            Reopened::InATab(_) => awaiting.push((session, reopened, typed)),
        }
    }
    for (session, reopened, typed) in awaiting {
        let owned = wait_for_restore_owner(path, &session.session_id, reopened.tab(&session));
        record_first_try(summary, kind, session, typed, owned.map(drop))?;
    }
    Ok(())
}

fn confirm_start(
    adapter: &dyn TerminalAdapter,
    path: &std::path::Path,
    session: &SessionRecord,
    reopened: &Reopened,
) -> Option<Result<()>> {
    let owner = |tab: &str| wait_for_restore_owner(path, &session.session_id, Some(tab));
    let reported = await_start(adapter, session, reopened, owner, STATUS_REPORT_WAIT)?;
    if matches!(reported, Ok(false)) {
        let _ = log_line(&format!(
            "went on without a status report from {} {}",
            session.tool, session.session_id
        ));
    }
    Some(reported.map(drop))
}

#[derive(Debug)]
struct TypedLine {
    line: String,
    tab: Option<OpenedTab>,
    began: SystemTime,
    ended: SystemTime,
}

impl TypedLine {
    fn is_the_last_input(&self, read_at: SystemTime) -> bool {
        read_at >= self.began && read_at <= self.ended + TYPED_LINE_WAIT
    }
}

#[derive(Debug)]
struct FailedRestore {
    terminal: TerminalKind,
    session: SessionRecord,
    typed: TypedLine,
    error: anyhow::Error,
}

fn type_restore(
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    line: String,
    ready: &dyn Fn(),
) -> Result<(Reopened, TypedLine)> {
    let began = std::cell::Cell::new(SystemTime::now());
    let reopened = open_restored_tab(adapter, session, &line, &|| {
        ready();
        began.set(SystemTime::now());
    })?;
    let tab = match &reopened {
        Reopened::InATab(Some(tab)) => Some(OpenedTab::Named(tab.clone())),
        Reopened::InATab(None) => adapter.opened_tab(),
        Reopened::ByTerminal | Reopened::TabClosed => None,
    };
    let typed = TypedLine {
        line,
        tab,
        began: began.get(),
        ended: SystemTime::now(),
    };
    Ok((reopened, typed))
}

fn record_first_try(
    summary: &mut RestoreSummary,
    terminal: TerminalKind,
    session: SessionRecord,
    typed: Option<TypedLine>,
    owned: Result<()>,
) -> Result<()> {
    match (owned, typed) {
        (Err(error), Some(typed)) => {
            log_failed_try(&session, &error)?;
            summary.to_type_again.push(FailedRestore {
                terminal,
                session,
                typed,
                error,
            });
            Ok(())
        }
        (owned @ Err(_), None) | (owned @ Ok(()), _) => record_owner(summary, &session, owned),
    }
}

fn log_failed_try(session: &SessionRecord, error: &anyhow::Error) -> Result<()> {
    log_line(&format!(
        "the restore typed for {} {} did not come up: {error:#}",
        session.tool, session.session_id
    ))
}

fn type_failed_restores_again(path: &std::path::Path, summary: &mut RestoreSummary) -> Result<()> {
    for failed in std::mem::take(&mut summary.to_type_again) {
        let adapter = adapter_for(failed.terminal);
        let tab = failed.typed.tab.as_ref();
        let shell = tab.map_or(Ok(None), |tab| adapter.waiting_shell(tab));
        let named = match tab {
            Some(OpenedTab::Named(id)) => Some(id.clone()),
            Some(OpenedTab::Scripted(_) | OpenedTab::OnTty(_)) | None => None,
        };
        let session = SessionRecord {
            terminal_tab: named.clone().map(|id| TerminalTab {
                terminal: failed.terminal,
                id,
                holder: None,
            }),
            ..failed.session.clone()
        };
        let reopened = Reopened::InATab(named);
        let came_up = type_again(
            path,
            adapter.as_ref(),
            &session,
            shell,
            &failed.typed,
            || {
                confirm_start(adapter.as_ref(), path, &session, &reopened).unwrap_or_else(|| {
                    wait_for_restore_owner(path, &session.session_id, named_tab(&session)).map(drop)
                })
            },
        )?;
        let owned = if came_up { Ok(()) } else { Err(failed.error) };
        record_owner(summary, &failed.session, owned)?;
    }
    Ok(())
}

fn type_again(
    path: &std::path::Path,
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    shell: Result<Option<i32>>,
    typed: &TypedLine,
    came_up: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let named = format!("{} {}", session.tool, session.session_id);
    let tty = match shell.and_then(|shell| untouched_tab(path, session, shell, typed)) {
        Ok(tty) => tty,
        Err(reason) => {
            log_line(&format!(
                "did not type the restore for {named} again: {reason:#}"
            ))?;
            return Ok(false);
        }
    };
    log_line(&format!("typing the restore for {named} again"))?;
    let retyped = retype_in_tab(adapter, session, &tty, &typed.line, || came_up().is_ok());
    let failure = match retyped {
        Retype::Reopened => {
            log_line(&format!("the second restore typed for {named} came up"))?;
            return Ok(true);
        }
        Retype::OwnerPending => "did not come up either".to_string(),
        Retype::Unavailable | Retype::TabClosed => {
            "was not typed: its tab was busy or gone by then".to_string()
        }
        Retype::Retry(error) => format!("could not be typed: {error}"),
    };
    log_line(&format!("the second restore for {named} {failure}"))?;
    Ok(false)
}

fn untouched_tab(
    path: &std::path::Path,
    session: &SessionRecord,
    shell: Option<i32>,
    typed: &TypedLine,
) -> Result<String> {
    let shell = shell.context("its tab is closed, busy or cannot be found")?;
    let record = sessions::read_sessions(path)?
        .into_iter()
        .find(|record| record.session_id == session.session_id)
        .context("its record is gone")?;
    anyhow::ensure!(
        record.pid == session.pid
            && record.pid_started_at == session.pid_started_at
            && (record.state == SessionState::Recoverable || record.crashed_by.is_some()),
        "it has started or ended since"
    );
    anyhow::ensure!(
        running(&record, Found::Anywhere, &process::list_processes()?).is_none(),
        "a process already runs it"
    );
    let processes = ProcessSnapshot::capture()?;
    anyhow::ensure!(processes.waits_at_prompt(shell), "its tab is busy");
    let tty = processes.tty(shell).context("its tab has no terminal")?;
    anyhow::ensure!(
        typed.is_the_last_input(process::last_read(&tty)?),
        "its shell has not read the line, or has read something typed after it"
    );
    Ok(tty)
}

type Reopening<R> = (SessionRecord, Result<R>, Option<Result<()>>);

fn reopen_in_turn<R: Send>(
    to_open: Vec<SessionRecord>,
    reopen: impl Fn(&SessionRecord, &dyn Fn()) -> Result<R> + Sync,
    await_start: impl Fn(&SessionRecord, &R) -> Option<Result<()>> + Sync,
) -> Vec<Reopening<R>> {
    let mut previous = None;
    thread::scope(|scope| {
        let typing: Vec<_> = to_open
            .into_iter()
            .map(|session| {
                let turn = session.tool.spec().asks_for_status_once.map(|_| {
                    let (pass, next) = std::sync::mpsc::channel::<()>();
                    (previous.replace(next), pass)
                });
                let (reopen, await_start) = (&reopen, &await_start);
                scope.spawn(move || {
                    let Some((turn, _pass)) = turn else {
                        let reopened = reopen(&session, &|| ());
                        return (session, reopened, None);
                    };
                    let wait_for_turn = || {
                        if let Some(turn) = &turn {
                            let _ = turn.recv();
                        }
                    };
                    let reopened = reopen(&session, &wait_for_turn);
                    let started = reopened
                        .as_ref()
                        .ok()
                        .and_then(|reopened| await_start(&session, reopened));
                    wait_for_turn();
                    (session, reopened, started)
                })
            })
            .collect();
        typing
            .into_iter()
            .filter_map(|typed| typed.join().ok())
            .collect()
    })
}

fn await_start(
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    reopened: &Reopened,
    owner: impl FnOnce(&str) -> Result<i32>,
    report_wait: Duration,
) -> Option<Result<bool>> {
    let Reopened::InATab(Some(tab)) = reopened else {
        return None;
    };
    let app = session.tool.spec().asks_for_status_once?;
    Some(owner(tab).map(|program| {
        let deadline = Instant::now() + report_wait;
        loop {
            match adapter.awaits_status_from(tab, program, app) {
                Ok(false) => return true,
                Ok(true) if Instant::now() < deadline => thread::sleep(STATUS_POLL),
                Ok(true) | Err(_) => return false,
            }
        }
    }))
}

// A tab the terminal still shows after it restarts may already be resuming its
// session on its own, and typing the resume as well would start it twice.
fn reopen_named(
    adapter: &dyn TerminalAdapter,
    on_screen: &TabsOnScreen,
    session: &SessionRecord,
    ready: &dyn Fn(),
) -> Result<(Reopened, Option<TypedLine>)> {
    if let Some(tab) = named_tab(session)
        && on_screen.shows(tab)
        && adapter.resumes_itself(tab, &session.session_id)?
    {
        return Ok((Reopened::ByTerminal, None));
    }
    let line = restore_line(&paths::sessions_file()?, &session.session_id)?;
    type_restore(adapter, session, line, ready).map(|(reopened, typed)| (reopened, Some(typed)))
}

fn display_name(session: &SessionRecord) -> String {
    session.session_name.clone().unwrap_or_else(|| {
        session.directory.file_name().map_or_else(
            || session.directory.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    })
}

/// A restore that worked shows itself in the tabs it fills, but one that failed
/// leaves a tab that looks lost, so only failures are announced.
fn announce_failures(summary: &RestoreSummary) {
    announce_not_resumed(&summary.failed_names);
}

fn announce_not_resumed(names: &[String]) {
    if names.is_empty() || paths::config_dir().is_ok_and(|dir| dir.join("log-only").is_file()) {
        return;
    }
    let message = format!(
        "Could not resume {}: {}",
        if names.len() == 1 {
            "a session"
        } else {
            "sessions"
        },
        names.join(", ")
    );
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title \"session-guard\"",
            "-e",
            "end run",
            &message,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn record_owner(
    summary: &mut RestoreSummary,
    session: &SessionRecord,
    owned: Result<()>,
) -> Result<()> {
    match owned {
        Ok(()) => {
            log_line(&format!(
                "confirmed restored owner: {} {}",
                session.tool, session.session_id
            ))?;
            summary.record_restore(session.tool);
        }
        Err(error) => {
            summary.failed += 1;
            summary.failed_names.push(display_name(session));
            summary.errors.push(format!(
                "failed to restore {} in {}: {error:#}",
                session.session_id,
                session.directory.display()
            ));
        }
    }
    Ok(())
}

/// The tab that was in view, which a restore pass opens first, and how many of
/// the tabs it opens after it stood before it. Once the pass has opened them,
/// the tab goes back to its place and is selected, as it was.
#[derive(Default)]
enum InViewTab {
    #[default]
    BeforeFirstTab,
    NotFirst,
    Opened {
        session_id: String,
        position: (u32, u32),
        opened_after: usize,
        stood_before: usize,
    },
}

impl InViewTab {
    fn opened(&mut self, session: &SessionRecord) {
        match self {
            Self::BeforeFirstTab => {
                *self = match session.tab_position.filter(|_| session.tab_in_view) {
                    Some(position) => Self::Opened {
                        session_id: session.session_id.clone(),
                        position,
                        opened_after: 0,
                        stood_before: 0,
                    },
                    None => Self::NotFirst,
                };
            }
            Self::NotFirst => {}
            Self::Opened {
                position,
                opened_after,
                stood_before,
                ..
            } => {
                *opened_after += 1;
                if session.tab_position.is_some_and(|tab| tab < *position) {
                    *stood_before += 1;
                }
            }
        }
    }

    fn give_back(self, adapter: &dyn TerminalAdapter, path: &std::path::Path) -> Result<()> {
        let Self::Opened {
            session_id,
            opened_after,
            stood_before,
            ..
        } = self
        else {
            return Ok(());
        };
        if opened_after == 0 {
            return Ok(());
        }
        let processes = ProcessSnapshot::capture()?;
        let tty = sessions::read_sessions(path)?
            .into_iter()
            .find(|session| session.session_id == session_id)
            .and_then(|session| session.shell_pid)
            .and_then(|shell| processes.tty(shell))
            .context("the tab in view has no terminal to find it by")?;
        adapter.return_in_view_tab(&tty, stood_before)
    }
}

/// The focus before a restore pass's first tab, given back after its last.
#[derive(Default)]
enum FocusReturn {
    #[default]
    BeforeFirstTab,
    Noted(Option<crate::adapters::Focus>),
}

impl FocusReturn {
    fn note(&mut self, adapter: &dyn TerminalAdapter) {
        if matches!(self, Self::BeforeFirstTab) {
            *self = Self::Noted(adapter.focus());
        }
    }

    fn give_back(self, adapter: &dyn TerminalAdapter) -> Result<()> {
        match self {
            Self::Noted(Some(focus)) => adapter.return_focus(&focus),
            Self::Noted(None) | Self::BeforeFirstTab => Ok(()),
        }
    }
}

/// The terminal a session ran in: the one that named its tab, or else the
/// configured one.
pub(crate) fn session_terminal(session: &SessionRecord) -> Result<TerminalKind> {
    session
        .terminal_tab
        .as_ref()
        .map_or_else(configured_terminal, |tab| Ok(tab.terminal))
}

fn terminal_of(session: &SessionRecord, configured: Option<TerminalKind>) -> Option<TerminalKind> {
    session
        .terminal_tab
        .as_ref()
        .map(|tab| tab.terminal)
        .or(configured)
}

pub(crate) fn terminal_executable(
    session: &SessionRecord,
    configured: Option<TerminalKind>,
) -> Option<String> {
    terminal_of(session, configured).map(TerminalKind::process_name)
}

// A terminal that brings its own tabs back after a crash has the session's
// waiting, and a new tab would sit beside it.
#[derive(Debug, PartialEq, Eq)]
enum Reopened {
    /// Typed into a tab, named for a terminal that names its tabs.
    InATab(Option<String>),
    /// The terminal starts it in its tab again on its own.
    ByTerminal,
    TabClosed,
}

impl Reopened {
    /// The tab the session's tool starts in, for a terminal that names its
    /// tabs.
    fn tab<'a>(&'a self, session: &'a SessionRecord) -> Option<&'a str> {
        match self {
            Self::InATab(tab) => tab.as_deref(),
            Self::ByTerminal => named_tab(session),
            Self::TabClosed => None,
        }
    }
}

// A reboot takes every tab down, and a terminal that brings its sessions back
// after one can bring them back empty, as Rex does, so a tab missing after a
// reboot may need a replacement, just like a tab lost after a witnessed crash.
fn open_restored_tab(
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    command: &str,
    ready: &dyn Fn(),
) -> Result<Reopened> {
    match run_in_session_tab(adapter, session, command, ready)? {
        NamedTab::Ran => Ok(Reopened::InATab(named_tab(session).map(str::to_string))),
        NamedTab::Closed if !session.tab_ended_by_reboot && session.crashed_by.is_none() => {
            Ok(Reopened::TabClosed)
        }
        NamedTab::Closed | NamedTab::Unavailable => {
            ready();
            adapter
                .open_tab(
                    &session.directory,
                    command,
                    Selection::Take,
                    session.terminal_tab.as_ref(),
                )
                .map(Reopened::InATab)
        }
    }
}

// The record still waits in the registry while its restore runs.
fn retire_closed_tab(path: &std::path::Path, session: &SessionRecord) -> Result<()> {
    let last_sessions_path = paths::last_sessions_file()?;
    sessions::with_sessions_mut(path, |sessions| {
        if let Some(index) = sessions
            .iter()
            .position(|record| record.session_id == session.session_id)
        {
            remember(&last_sessions_path, &sessions.remove(index))?;
        }
        Ok(())
    })
}

fn run_in_session_tab(
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    command: &str,
    ready: &dyn Fn(),
) -> Result<NamedTab> {
    session
        .terminal_tab
        .as_ref()
        .map_or(Ok(NamedTab::Unavailable), |tab| {
            adapter.run_in_named_tab(&tab.id, command, ready)
        })
}

// A terminal launched together with its first tab gives Screen Time no moment
// to lock it out before the tab, so it is launched alone, and tabs wait until
// Screen Time has answered for the launch.
fn launch_terminal(kind: TerminalKind) -> Result<()> {
    if !kind.adds_tabs_to_windows() {
        return adapter_for(kind).launch();
    }
    lockout::launch(kind, move |failure| {
        let _ = log_line(&format!("launching {kind} failed: {failure}"));
    })
    .map(drop)
}

// The session runs at once with no tab; `attach_backgrounded` gives it one when
// the lockout lifts. The prompt is taken, marking it sent as a launch does,
// only once the background session is up, so a failed start keeps it for the
// next restore.
fn start_in_background(
    path: &std::path::Path,
    session: &SessionRecord,
    background: &crate::harness::Background,
) -> Result<()> {
    let prompt = sessions::with_sessions_mut(path, |sessions| {
        let record = sessions
            .iter_mut()
            .find(|record| record.session_id == session.session_id)
            .context("the session left the registry before it could resume")?;
        record.held_for_lockout = false;
        record.attach_after_lockout = true;
        record.attach_keeps_selection = false;
        Ok(crate::continuation::restore_prompt(record))
    })?;
    let mut command = background
        .resume
        .replace("{session_id}", &shell_quote(&session.session_id))
        + &resume_flags(session);
    if let Some(prompt) = &prompt {
        command.push(' ');
        command.push_str(&shell_quote(prompt));
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let mut start = std::process::Command::new(shell);
    start
        .args(["-ic", &command])
        .current_dir(&session.directory);
    let started = crate::adapters::run_capture_timeout(
        &mut start,
        "starting a background session",
        BACKGROUND_START_TIMEOUT,
    )
    .and_then(|_| wait_for_restore_owner(path, &session.session_id, None));
    sessions::with_sessions_mut(path, |sessions| {
        if let Some(record) = sessions
            .iter_mut()
            .find(|record| record.session_id == session.session_id)
        {
            if started.is_ok() {
                crate::continuation::consume_restore_prompt(record);
            } else {
                record.attach_after_lockout = false;
            }
        }
        Ok(())
    })?;
    started.map(drop)
}

/// Opens a tab for each session resumed in the background, once the terminal
/// can take one. A session that ended meanwhile needs none.
fn attach_backgrounded(processes: &ProcessSnapshot) -> Result<()> {
    let Ok(kind) = configured_terminal() else {
        return Ok(());
    };
    let path = paths::sessions_file()?;
    let waiting: Vec<SessionRecord> = sessions::read_sessions(&path)?
        .into_iter()
        .filter(|session| session.attach_after_lockout)
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    match lockout::lockout(kind) {
        Lockout::Clear => {}
        Lockout::NotRunning => {
            launch_terminal(kind)?;
            return log_line(&format!("launching {kind} for background sessions' tabs"));
        }
        Lockout::Engaged
        | Lockout::ScreenLocked
        | Lockout::Deciding
        | Lockout::Reading
        | Lockout::Unknown(_) => {
            return Ok(());
        }
    }
    let restore_lock = crate::commands::restore::lock()?;
    restore_lock.lock_exclusive()?;
    let adapter = adapter_for(kind);
    // Asked at most once a pass, and only while an earlier tab may yet open.
    let mut caught_up = None;
    let mut settled = Vec::new();
    for session in waiting {
        if session.tool.spec().background.is_none() || !session_is_alive(&session, processes) {
            log_line(&format!(
                "background session ended before its tab: {} {}",
                session.tool, session.session_id
            ))?;
            settled.push(session.session_id);
            continue;
        }
        if session.attach_tab_pending && !*caught_up.get_or_insert_with(|| adapter.caught_up()) {
            continue;
        }
        // As the record stands now: a tab that opened late may have claimed
        // the session since the pass began.
        let Some(current) = sessions::read_sessions(&path)?
            .into_iter()
            .find(|current| current.session_id == session.session_id)
            .filter(|current| current.attach_after_lockout)
        else {
            continue;
        };
        if current.has_attach_tab() {
            log_line(&format!(
                "background session already has its tab: {} {}",
                session.tool, session.session_id
            ))?;
            settled.push(session.session_id);
            continue;
        }
        sessions::with_sessions_mut(&path, |sessions| {
            if let Some(record) = sessions
                .iter_mut()
                .find(|record| record.session_id == session.session_id)
            {
                record.attach_tab_pending = true;
            }
            Ok(())
        })?;
        match adapter.open_tab(
            &session.directory,
            &attach_tab_command(&session.session_id)?,
            if session.attach_keeps_selection {
                Selection::Keep
            } else {
                Selection::Take
            },
            None,
        ) {
            Ok(_) => {
                log_line(&format!(
                    "opened a tab for a background session: {} {}",
                    session.tool, session.session_id
                ))?;
                settled.push(session.session_id);
            }
            Err(error) => log_line(&format!(
                "failed to open a tab for background session {}, which may still open: {error:#}",
                session.session_id
            ))?,
        }
    }
    sessions::with_sessions_mut(&path, |sessions| {
        for session in sessions
            .iter_mut()
            .filter(|session| settled.contains(&session.session_id))
        {
            session.attach_after_lockout = false;
            session.attach_keeps_selection = false;
            session.attach_tab_pending = false;
        }
        Ok(())
    })
}

/// The tab claims the session before showing it, and closes itself when
/// another tab already shows it.
fn attach_tab_command(session_id: &str) -> Result<String> {
    Ok(format!(
        "{} attach-tab {} || [ $? -ne {} ] || exit",
        shell_quote(&std::env::current_exe()?.to_string_lossy()),
        shell_quote(session_id),
        crate::commands::attach_tab::ALREADY_SHOWN
    ))
}

/// The line a restore types at the tab's shell: the tool's own resume command,
/// run in the session's folder, as someone resuming it by hand would type it,
/// so nothing stands between the shell and the tool. A session that was cut
/// off mid-work is told to go on; its nudge is taken from the record, so no
/// later restore sends it again.
fn restore_line(path: &std::path::Path, session_id: &str) -> Result<String> {
    sessions::with_sessions_mut(path, |sessions| {
        let record = sessions
            .iter_mut()
            .find(|record| record.session_id == session_id)
            .context("restore record no longer exists")?;
        let nudge = crate::continuation::take_restore_prompt(record);
        Ok(restore_line_for(record, nudge.as_deref()))
    })
}

fn restore_line_for(record: &SessionRecord, nudge: Option<&str>) -> String {
    format!(
        "cd {} && {}",
        shell_quote(&record.directory.display().to_string()),
        restore_command(record, nudge)
    )
}

fn restore_command(record: &SessionRecord, nudge: Option<&str>) -> String {
    let resume = resume_command(record);
    match (nudge, record.tool.spec().continues_with) {
        (None, _) => resume,
        (Some(crate::continuation::CONTINUE), Some(assignment)) => format!("{assignment} {resume}"),
        (Some(nudge), _) => format!("{resume} {}", shell_quote(nudge)),
    }
}

// The hold lives in the registry, so a daemon restarted during a lockout
// still opens what the previous one held. An attempted open ends the hold,
// whatever its outcome.
fn record_holds(
    path: &std::path::Path,
    attempted: &[String],
    held: &[SessionRecord],
) -> Result<()> {
    if attempted.is_empty() && held.is_empty() {
        return Ok(());
    }
    sessions::with_sessions_mut(path, |sessions| {
        for session in sessions.iter_mut() {
            if held
                .iter()
                .any(|held| held.session_id == session.session_id)
            {
                session.held_for_lockout = true;
            } else if attempted.contains(&session.session_id) {
                session.held_for_lockout = false;
            }
        }
        Ok(())
    })
}

// A tool's hook registers it, but a restore does not wait on a hook: Codex
// fires none until its first turn. The tool's own process, started for this
// restore, proves it came back, and becomes the session's owner. An editor has
// no hook at all.
fn wait_for_restore_owner(
    path: &std::path::Path,
    session_id: &str,
    tab: Option<&str>,
) -> Result<i32> {
    wait_for_restore_owner_within(RESTORE_RECEIPT_TIMEOUT, path, session_id, tab)
}

fn wait_for_restore_owner_within(
    bound: std::time::Duration,
    path: &std::path::Path,
    session_id: &str,
    tab: Option<&str>,
) -> Result<i32> {
    // Start times count whole seconds, and the tab was opened before this.
    let typed_at = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(5);
    let found = tab.map_or(Found::Since(typed_at), Found::InTab);
    let deadline = Instant::now() + bound;
    for attempt in 0_u32.. {
        let last_look = Instant::now() >= deadline;
        let processes = ProcessSnapshot::capture()?;
        let sessions = sessions::read_sessions(path)?;
        let Some(session) = sessions
            .iter()
            .find(|session| session.session_id == session_id)
        else {
            anyhow::bail!("restore record no longer exists for {session_id}");
        };
        if let Some(owner) = session.pid.filter(|_| {
            session.state == SessionState::Active && session_is_alive(session, &processes)
        }) {
            return Ok(owner);
        }
        if (attempt % 5 == 4 || last_look)
            && let Some(tool) = process::list_processes()
                .ok()
                .and_then(|listed| running(session, found, &listed))
        {
            return adopt(path, session_id, session.tool, tool).map(|()| tool);
        }
        if last_look {
            anyhow::bail!("restored tab did not register a live owner for {session_id}");
        }
        thread::sleep(Duration::from_millis(100));
    }
    unreachable!("the attempts outlast the deadline")
}

#[derive(Clone, Copy)]
enum Found<'a> {
    InTab(&'a str),
    Since(jiff::Timestamp),
    Anywhere,
}

/// The process running `session`, as `found` places it: the tool's own,
/// naming the session, or the editor's exact command.
fn running(session: &SessionRecord, found: Found, listed: &[ProcInfo]) -> Option<i32> {
    listed
        .iter()
        .filter(|candidate| {
            let argv: Vec<&str> = candidate.command.split_whitespace().collect();
            match &session.command {
                Some(command) => argv.iter().copied().eq(command.iter().map(String::as_str)),
                None => {
                    argv.contains(&session.session_id.as_str())
                        && session.tool.spec().owns_process(candidate)
                        && session
                            .tool
                            .spec()
                            .accept_hook_process
                            .is_none_or(|accept| accept(candidate.pid))
                }
            }
        })
        .find(|candidate| match found {
            Found::InTab(tab) => crate::adapters::terminal_tab(candidate.pid)
                .is_some_and(|runs_in| runs_in.id == tab),
            Found::Since(typed_at) => process::process_start_identity(candidate.pid)
                .ok()
                .as_deref()
                .and_then(process::parse_identity)
                .is_some_and(|started| started >= typed_at),
            Found::Anywhere => true,
        })
        .map(|candidate| candidate.pid)
}

/// A session already running, started by an earlier restore that gave up
/// waiting on it, by its terminal or by hand, is owned by that process rather
/// than opened a second time. An editor's command, unlike a tool's, can name
/// another editor's session, so an editor counts only in its own tab.
fn owned_where_it_runs(session: &mut SessionRecord, listed: &[ProcInfo]) -> bool {
    let found = match (&session.command, named_tab(session)) {
        (None, _) => Found::Anywhere,
        (Some(_), Some(tab)) => Found::InTab(tab),
        (Some(_), None) => return false,
    };
    let Some(process) = running(session, found, listed) else {
        return false;
    };
    own(session, process);
    true
}

fn own(record: &mut SessionRecord, tool: i32) {
    crate::commands::register::set_owner(record, tool, process::parent_pid(tool));
    record.mark_active();
    record.source = Some("restore".to_string());
}

fn adopt(path: &std::path::Path, session_id: &str, expected_tool: Tool, tool: i32) -> Result<()> {
    let started = process::process_start_identity(tool)?;
    let processes = ProcessSnapshot::capture()?;
    sessions::with_sessions_mut(path, |sessions| {
        let index = sessions
            .iter()
            .position(|record| record.session_id == session_id)
            .context("restore record no longer exists")?;
        if sessions[index].tool != expected_tool {
            anyhow::bail!("restore record belongs to a different harness for {session_id}");
        }
        let mut candidate = sessions[index].clone();
        own(&mut candidate, tool);
        if candidate.pid_started_at.as_ref() != Some(&started)
            || !session_is_alive(&candidate, &processes)
            || !can_adopt_scanned(&candidate, sessions, &processes)
        {
            anyhow::bail!("restore owner changed before adoption for {session_id}");
        }
        sessions[index] = candidate;
        Ok(())
    })?;
    log_line(&format!(
        "restore owner found by its process: {session_id} pid={tool}"
    ))
}

/// The signal a tool was killed by, when it is one only memory pressure, a
/// crash or `kill -9` sends. A closed tab's SIGHUP, and SIGINT and SIGTERM,
/// are stops. Someone about to kill a session on purpose runs `session-guard
/// forget` first, so its SIGKILL finds no live record to bring back.
fn killed_by(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().filter(|signal| {
        [
            libc::SIGKILL,
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGABRT,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGTRAP,
            libc::SIGSYS,
        ]
        .contains(signal)
    })
}

/// Every live tool's process, watched through the kernel, so a tool killed in
/// its tab is typed back the moment it dies rather than at a settle pass.
struct ToolWatch {
    exits: process::ExitWatch,
    watched: HashMap<i32, Option<String>>,
}

impl ToolWatch {
    fn new() -> Option<Self> {
        process::ExitWatch::new().ok().map(|exits| Self {
            exits,
            watched: HashMap::new(),
        })
    }

    fn watch_live(&mut self, processes: &ProcessSnapshot) -> Result<()> {
        for session in sessions::read_sessions(&paths::sessions_file()?)? {
            let Some(pid) = session
                .pid
                .filter(|_| session.state == SessionState::Active)
                .filter(|_| session_tool_is_alive(&session, processes))
            else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(place) = self.watched.entry(pid)
                && self.exits.watch(pid)
            {
                place.insert(session.pid_started_at);
            }
        }
        Ok(())
    }

    fn exits_before(
        &mut self,
        deadline: Instant,
    ) -> Vec<(i32, Option<String>, process::ProcessExit)> {
        self.exits
            .exits(deadline.saturating_duration_since(Instant::now()))
            .into_iter()
            .filter_map(|(pid, exit)| Some((pid, self.watched.remove(&pid)?, exit)))
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CrashRecovery {
    Reopen,
    Manual,
    TerminalReturn,
}

fn tab_after_sigkill(session: &SessionRecord, kind: Option<TerminalKind>) -> Result<CrashRecovery> {
    let processes = ProcessSnapshot::capture()?;
    if kind.is_some_and(|kind| {
        !processes.instance_running_since(
            &kind.process_name(),
            session.shell_pid_started_at.as_deref(),
        )
    }) {
        return Ok(CrashRecovery::TerminalReturn);
    }
    // Rex removes a window before ending its programs. A program that ignores
    // SIGHUP can then receive SIGKILL during the deliberate close.
    let still_open = match &session.terminal_tab {
        Some(tab) if tab.terminal == TerminalKind::Rex => {
            match crate::adapters::rex::tab_is_placed(tab) {
                Ok(placed) => placed,
                Err(error) => {
                    log_line(&format!(
                        "could not check the tab of {}: {error:#}",
                        session.session_id
                    ))?;
                    return Ok(CrashRecovery::TerminalReturn);
                }
            }
        }
        _ => session_shell_is_alive(session, &processes),
    };
    Ok(if still_open {
        CrashRecovery::Reopen
    } else {
        CrashRecovery::Manual
    })
}

// The tab's shell takes its terminal back as the tool dies, so it gets a
// moment to reach its prompt. Under critical memory pressure the settle pass
// types the tool back once the pressure eases.
fn reopen_killed_tool(pid: i32, started: Option<&str>, exit: process::ProcessExit) -> Result<()> {
    let Some(signal) = killed_by(exit.status) else {
        return Ok(());
    };
    let path = paths::sessions_file()?;
    let matches_exit = |session: &SessionRecord| {
        session.pid == Some(pid)
            && session.pid_started_at.as_deref() == started
            && (session.state == SessionState::Active
                || (session.state == SessionState::Recoverable && session.restore_pending))
    };
    let Some(session) = sessions::read_sessions(&path)?
        .into_iter()
        .find(&matches_exit)
    else {
        return Ok(());
    };
    log_line(&format!(
        "{} {} pid={pid} signal={signal} kernel reason={} (exit detail {:#010x})",
        session.tool,
        session.session_id,
        exit.kernel_reason(),
        exit.detail
    ))?;
    let kind = terminal_of(&session, configured_terminal().ok());
    let recovery = if signal == libc::SIGKILL && !exit.kernel_caused() {
        tab_after_sigkill(&session, kind)
    } else {
        Ok(CrashRecovery::Reopen)
    };
    let recovery = recovery.unwrap_or_else(|error| {
        let _ = log_line(&format!(
            "could not check the tab of {}: {error:#}",
            session.session_id
        ));
        CrashRecovery::Manual
    });
    let recorded = sessions::with_sessions_mut(&path, |sessions| {
        let Some(record) = sessions
            .iter_mut()
            .find(|record| record.session_id == session.session_id && matches_exit(record))
        else {
            return Ok(false);
        };
        record.mark_recoverable();
        record.crashed_by = match recovery {
            CrashRecovery::TerminalReturn => None,
            CrashRecovery::Reopen | CrashRecovery::Manual => Some(signal),
        };
        record.restore_pending = recovery != CrashRecovery::Manual;
        Ok(true)
    })?;
    if !recorded {
        return Ok(());
    }
    match recovery {
        CrashRecovery::Manual => {
            return log_line(&format!(
                "{} {} killed by signal {signal}: its tab was already gone or could not be verified; recover with session-guard restore --all",
                session.tool, session.session_id
            ));
        }
        CrashRecovery::TerminalReturn => {
            return log_line(&format!(
                "{} {} killed by signal {signal}: waiting for its terminal to return",
                session.tool, session.session_id
            ));
        }
        CrashRecovery::Reopen => {}
    }
    let left_for_later = |reason: &str| {
        log_line(&format!(
            "{} {} killed by signal {signal}: {reason}, so a later pass restores it",
            session.tool, session.session_id
        ))
    };
    let Some(kind) = kind else {
        return left_for_later("its terminal is not known");
    };
    if process::memory_pressure_is_critical() {
        return left_for_later("memory pressure is critical");
    }
    if lockout::lockout(kind) != Lockout::Clear {
        return left_for_later("its terminal cannot take a tab yet");
    }
    let deadline = Instant::now() + SHELL_PROMPT_WAIT;
    let tty = loop {
        let processes = ProcessSnapshot::capture()?;
        let at_prompt = session
            .shell_pid
            .filter(|_| session_shell_is_alive(&session, &processes))
            .filter(|shell| processes.in_foreground(*shell))
            .and_then(|shell| processes.tty(shell));
        if let Some(tty) = at_prompt {
            break tty;
        }
        if Instant::now() >= deadline {
            return left_for_later("its shell is not back at its prompt");
        }
        thread::sleep(Duration::from_millis(100));
    };
    let line = restore_line(&path, &session.session_id)?;
    let adapter = adapter_for(kind);
    let (retyped, typed) = retype_crashed(&path, adapter.as_ref(), &session, &tty, line);
    let retyped = match retyped {
        Retype::OwnerPending
            if retype_crashed_again(&path, adapter.as_ref(), &session, &typed)? =>
        {
            Retype::Reopened
        }
        Retype::Reopened
        | Retype::OwnerPending
        | Retype::Unavailable
        | Retype::TabClosed
        | Retype::Retry(_) => retyped,
    };
    if matches!(
        &retyped,
        Retype::Unavailable | Retype::OwnerPending | Retype::TabClosed
    ) {
        let kept = sessions::with_sessions_mut(&path, |records| {
            let mut kept = false;
            for record in records {
                kept |= keep_unconfirmed_restore(record, &session);
            }
            Ok(kept)
        })?;
        if kept && retyped != Retype::TabClosed {
            announce_not_resumed(&[display_name(&session)]);
        }
    }
    log_line(&format!(
        "{} {} killed by signal {signal}: {}",
        session.tool,
        session.session_id,
        match retyped {
            Retype::Reopened => "typed back into its tab".to_string(),
            Retype::Unavailable =>
                "its tab refused the restore; kept for manual recovery".to_string(),
            Retype::OwnerPending =>
                "the restore was sent but its owner is unconfirmed; kept for manual recovery"
                    .to_string(),
            Retype::TabClosed => "its named tab is gone; kept for manual recovery".to_string(),
            Retype::Retry(error) => format!("typing it back failed: {error}"),
        }
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndingVerdict {
    Retire,
    Recoverable,
}

// A SessionEnd is the tool's word that the session id is done, not whether the
// user ended it or the terminal fell out from under it. The terminal that owned
// the tab tells: still up after the grace means an in-tab end (/exit, /clear,
// /resume switching away) or a tab closed on purpose (Cmd-W), and gone means a
// teardown, even while the dying tab's shell or tool lingers. A terminal that
// started after the shell cannot have owned the tab, so a quick relaunch does
// not count. Without a known terminal only the tab itself can tell, and a dead
// one errs toward keeping: retirement is irreversible and a recoverable record
// expires on its own.
pub(crate) fn ending_verdict(
    session: &SessionRecord,
    processes: &ProcessSnapshot,
    terminal_executable: Option<&str>,
) -> EndingVerdict {
    let ended_by_the_user = match terminal_executable {
        Some(executable) => {
            processes.instance_running_since(executable, session.shell_pid_started_at.as_deref())
        }
        None => {
            session_tool_is_alive(session, processes) || session_shell_is_alive(session, processes)
        }
    };
    if ended_by_the_user {
        EndingVerdict::Retire
    } else {
        EndingVerdict::Recoverable
    }
}

fn ending_settled(session: &SessionRecord, now: jiff::Timestamp) -> bool {
    session.state == SessionState::Ending
        && session
            .ending_at
            .is_some_and(|ending_at| (now - ending_at).as_secs() >= SESSION_END_GRACE_SECS)
}

fn remember(last_sessions_path: &std::path::Path, session: &SessionRecord) -> Result<()> {
    if let Some(record) = LastSessionRecord::from_session(session) {
        last_sessions::remember(last_sessions_path, record)?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct TerminalWatch {
    seen: Option<BTreeSet<jiff::Timestamp>>,
    current: Option<jiff::Timestamp>,
    pending: Option<jiff::Timestamp>,
    returned: Option<ReturnedTerminal>,
    instance_pid: Option<i32>,
    down_since: Option<std::time::Instant>,
}

#[derive(Debug)]
struct ReturnedTerminal {
    started_at: jiff::Timestamp,
    attempted: HashSet<String>,
}

impl TerminalWatch {
    // A relaunch is an instance this daemon has never seen. Comparing start
    // times with the daemon's clock can miss one: a check whose clock is read
    // after a slow registry pass is later than an instance that started just
    // after its snapshot. A survivor, or a snapshot that briefly missed the
    // terminal, has been seen before.
    fn relaunched(
        &mut self,
        instances: &BTreeSet<jiff::Timestamp>,
        now: jiff::Timestamp,
        scriptable: bool,
    ) -> Option<jiff::Timestamp> {
        let current = instances.first().copied();
        let Some(seen) = self.seen.as_mut() else {
            self.seen = Some(instances.clone());
            self.current = current;
            return None;
        };
        let fresh = current.filter(|started| !seen.contains(started));
        seen.extend(instances);
        if self.current != current {
            self.current = current;
            self.pending = fresh;
        }
        let started = self.pending?;
        if !scriptable && (now - started).as_secs() < TERMINAL_RELAUNCH_SETTLE_SECS {
            return None;
        }
        self.pending.take()
    }

    /// Whether the instance last seen has gone, recently enough that its return
    /// is watched for every second rather than at the next settle pass. Asking
    /// the kernel about one pid costs nothing like a process listing, which a
    /// pass takes only while the terminal is down.
    fn returning(&mut self) -> bool {
        let Some(pid) = self.instance_pid else {
            return false;
        };
        if process::pid_is_alive(pid) {
            self.down_since = None;
            return false;
        }
        self.down_since
            .get_or_insert_with(std::time::Instant::now)
            .elapsed()
            < TERMINAL_RETURN_WATCH
    }

    // Tabs of the previous instance can take several seconds to die after it
    // does, so a returned terminal keeps collecting them for as long as it
    // runs, trying each victim once. Tabs it opened itself are never victims.
    fn unattempted_victims(
        &mut self,
        sessions: &[SessionRecord],
        processes: &ProcessSnapshot,
    ) -> bool {
        let Some(returned) = self
            .returned
            .as_mut()
            .filter(|returned| Some(returned.started_at) == self.current)
        else {
            return false;
        };
        let victims: Vec<String> = sessions
            .iter()
            .filter(|session| {
                needs_terminal_restore(session, processes)
                    && session
                        .shell_pid_started_at
                        .as_deref()
                        .and_then(process::parse_identity)
                        .is_none_or(|shell_started| shell_started < returned.started_at)
                    && !returned.attempted.contains(&session.session_id)
            })
            .map(|session| session.session_id.clone())
            .collect();
        let found = !victims.is_empty();
        returned.attempted.extend(victims);
        found
    }
}

// Restore on relaunch only when tabs died with the previous instance; a stale
// pile alone must not reopen just because the terminal was reopened.
// A tab offered by the new instance's shell proves it can already be scripted.
fn terminals_in_use(
    configured: Option<TerminalKind>,
    sessions: &[SessionRecord],
) -> Vec<TerminalKind> {
    let mut terminals: Vec<TerminalKind> = configured.into_iter().collect();
    for terminal in sessions
        .iter()
        .filter_map(|session| session.terminal_tab.as_ref().map(|tab| tab.terminal))
    {
        if !terminals.contains(&terminal) {
            terminals.push(terminal);
        }
    }
    terminals
}

fn can_launch_now(lockout: &Lockout) -> bool {
    match lockout {
        Lockout::Clear | Lockout::NotRunning => true,
        Lockout::Engaged
        | Lockout::ScreenLocked
        | Lockout::Deciding
        | Lockout::Reading
        | Lockout::Unknown(_) => false,
    }
}

/// Starts a crashed terminal again once, when sessions wait to return to it,
/// memory pressure is not critical, and nothing stops a launch: a locked
/// screen, Screen Time, or a launch already waiting on Screen Time's answer.
/// It launches alone, and its return then restores its sessions as any
/// relaunch would, once Screen Time has answered for it.
fn restart_crashed_terminals(
    restarts: &mut crate::crash_restart::CrashRestarts,
    exits: &process::ExitWatch,
    processes: &ProcessSnapshot,
) -> Result<()> {
    use crate::crash_restart::Exit;
    let configured = configured_terminal().ok();
    let sessions = sessions::read_sessions(&paths::sessions_file()?)?;
    for terminal in terminals_in_use(configured, &sessions) {
        if let Some(pid) = processes.instance_pid(&terminal.process_name())
            && restarts.running(terminal, pid)
            && !exits.watch(pid)
        {
            restarts.unwatch(pid);
        }
    }
    for (pid, exit) in exits.exits(Duration::ZERO) {
        let status = exit.status;
        match restarts.exited(pid, status) {
            Some((terminal, Exit::Crashed)) => log_line(&format!(
                "{terminal} crashed ({status}); starting it again for its sessions"
            ))?,
            Some((terminal, Exit::CrashedAfterRestart)) => log_line(&format!(
                "{terminal} crashed again ({status}) after session-guard started it; leaving it for you to start"
            ))?,
            Some((terminal, Exit::Ended)) => {
                log_line(&format!("{terminal} exited ({status})"))?;
            }
            None => {}
        }
    }
    for terminal in restarts.crashed() {
        let waiting = sessions.iter().any(|session| {
            terminal_of(session, configured) == Some(terminal)
                && needs_terminal_restore(session, processes)
        });
        if !waiting {
            restarts.nothing_to_restore(terminal);
            log_line(&format!("{terminal} has no session waiting to return"))?;
            continue;
        }
        if !can_launch_now(&lockout::lockout(terminal)) || process::memory_pressure_is_critical() {
            continue;
        }
        restarts.restarting(terminal);
        match launch_terminal(terminal) {
            Ok(()) => log_line(&format!("starting {terminal} again after its crash"))?,
            Err(error) => log_line(&format!("could not start {terminal} again: {error:#}"))?,
        }
    }
    Ok(())
}

// Each terminal a session ran in is watched for its own return, and its own
// sessions are its victims.
fn terminal_returned_with_victims(
    watches: &mut HashMap<TerminalKind, TerminalWatch>,
    processes: &ProcessSnapshot,
    tab_offered: bool,
) -> Result<bool> {
    let configured = configured_terminal().ok();
    let sessions = sessions::read_sessions(&paths::sessions_file()?)?;
    let terminals = terminals_in_use(configured, &sessions);
    let now = jiff::Timestamp::now();
    let mut found = false;
    for terminal in terminals {
        let watch = watches.entry(terminal).or_default();
        watch.instance_pid = processes.instance_pid(&terminal.process_name());
        if let Some(started_at) = watch.relaunched(
            &processes.instance_starts(&terminal.process_name()),
            now,
            terminal.ready_when_it_answers() || (tab_offered && configured == Some(terminal)),
        ) {
            log_line(&format!(
                "terminal relaunch detected: {terminal}, started at {started_at} UTC"
            ))?;
            watch.returned = Some(ReturnedTerminal {
                started_at,
                attempted: HashSet::new(),
            });
        }
        if watch.returned.is_none() {
            continue;
        }
        let its_sessions: Vec<SessionRecord> = sessions
            .iter()
            .filter(|session| terminal_of(session, configured) == Some(terminal))
            .cloned()
            .collect();
        found |= watch.unattempted_victims(&its_sessions, processes);
    }
    Ok(found)
}

pub(crate) fn needs_terminal_restore(session: &SessionRecord, processes: &ProcessSnapshot) -> bool {
    (session.restore_pending || session.state != SessionState::Recoverable)
        && !session_is_alive(session, processes)
        && !session_shell_is_alive(session, processes)
}

pub fn settle_endings() -> Result<SettleSummary> {
    settle_endings_at(
        &paths::sessions_file()?,
        &paths::last_sessions_file()?,
        mounted_served_end,
    )
}

fn mounted_served_end(record: &SessionRecord) -> Result<bool> {
    let Some(server) = record.tool.spec().thread_server.as_ref() else {
        return Ok(false);
    };
    let Some(pid) = record.pid else {
        return Ok(false);
    };
    if !process::pid_is_alive(pid) {
        return Ok(false);
    }
    let Some(started) = record.pid_started_at.as_deref() else {
        anyhow::bail!("the saved ending owner has no exact process identity");
    };
    if !ending_identity_is_current(process::process_identity_status(pid, started))? {
        return Ok(false);
    }
    let server_pid =
        (server.serving)(record.tool).context("the native serving endpoint is unavailable")?;
    let server_started = process::process_start_identity(server_pid)?;
    let client = (server.client)(&crate::harness::ServedThread {
        tool: record.tool,
        server: server_pid,
        session_id: &record.session_id,
    })?;
    if (server.serving)(record.tool) != Some(server_pid)
        || process::process_start_identity(server_pid).ok().as_ref() != Some(&server_started)
    {
        anyhow::bail!("the native serving endpoint changed during ending reconciliation");
    }
    ending_client_matches(record, client)
}

fn ending_identity_is_current(observation: process::ProcessIdentityStatus) -> Result<bool> {
    match observation {
        process::ProcessIdentityStatus::Alive => Ok(true),
        process::ProcessIdentityStatus::Gone => Ok(false),
        process::ProcessIdentityStatus::Unknown => {
            anyhow::bail!("the saved ending owner's process identity is unavailable")
        }
    }
}

fn ending_client_matches(record: &SessionRecord, client: Option<i32>) -> Result<bool> {
    let Some(client) = client else {
        return Ok(false);
    };
    if record.pid != Some(client) {
        anyhow::bail!("the native current client differs from the saved ending owner");
    }
    if process::process_start_identity(client).ok() != record.pid_started_at {
        anyhow::bail!("the native client changed during ending reconciliation");
    }
    Ok(true)
}

fn settle_endings_at(
    path: &Path,
    last_sessions_path: &Path,
    observe: impl Fn(&SessionRecord) -> Result<bool>,
) -> Result<SettleSummary> {
    let now = jiff::Timestamp::now();
    let _ = sessions::repair_if_corrupt(path)?;
    let candidates: Vec<_> = sessions::read_sessions(path)?
        .into_iter()
        .filter(|record| ending_settled(record, now))
        .collect();
    if candidates.is_empty() {
        return Ok(SettleSummary::default());
    }
    let terminal = configured_terminal().ok();
    let observed: Vec<_> = candidates
        .into_iter()
        .map(|record| {
            let mounted = observe(&record);
            (record, mounted)
        })
        .collect();
    let processes = match ProcessSnapshot::capture() {
        Ok(processes) => processes,
        Err(error) => {
            return Ok(SettleSummary {
                unresolved: vec![format!(
                    "could not refresh processes before ending reconciliation: {error:#}"
                )],
                ..SettleSummary::default()
            });
        }
    };
    sessions::with_sessions_mut(path, |sessions| {
        let mut summary = SettleSummary::default();
        let mut kept = Vec::with_capacity(sessions.len());
        for mut session in sessions.drain(..) {
            if !ending_settled(&session, now) {
                kept.push(session);
                continue;
            }
            let Some((_, mounted)) = observed.iter().find(|(record, _)| record == &session) else {
                kept.push(session);
                continue;
            };
            match mounted {
                Ok(true) => {
                    if session.pid.is_some_and(|pid| {
                        process::process_start_identity(pid).ok() == session.pid_started_at
                    }) {
                        session.mark_active();
                    }
                    kept.push(session);
                    continue;
                }
                Err(error) => {
                    summary.unresolved.push(format!(
                        "could not reconcile ending {}: {error:#}",
                        session.session_id
                    ));
                    kept.push(session);
                    continue;
                }
                Ok(false) => {}
            }
            if retain_witnessed_ending(&mut session, &processes) {
                summary.marked_recoverable += 1;
                kept.push(session);
                continue;
            }
            match ending_verdict(
                &session,
                &processes,
                terminal_executable(&session, terminal).as_deref(),
            ) {
                EndingVerdict::Retire => {
                    remember(last_sessions_path, &session)?;
                    summary.retired += 1;
                }
                EndingVerdict::Recoverable => {
                    session.mark_recoverable();
                    summary.marked_recoverable += 1;
                    kept.push(session);
                }
            }
        }
        *sessions = kept;
        Ok(summary)
    })
}

// A tab can die without a SessionEnd reaching session-guard, which leaves its
// record waiting for the next terminal relaunch. Once the aftermath shows the
// tab closed under a terminal that stayed up, it was not a victim of the
// terminal going down: it stays recoverable but no longer reopens on its own.
fn release_closed_tabs(processes: &ProcessSnapshot) -> Result<usize> {
    let path = paths::sessions_file()?;
    let now = jiff::Timestamp::now();
    let terminal = configured_terminal().ok();
    let releasable = |session: &SessionRecord| {
        closed_under_running_terminal(
            session,
            processes,
            terminal_executable(session, terminal).as_deref(),
            now,
        )
    };
    if !sessions::read_sessions(&path)?.iter().any(releasable) {
        return Ok(0);
    }
    sessions::with_sessions_mut(&path, |sessions| {
        let mut released = 0;
        sessions.retain_mut(|session| {
            if !releasable(session) {
                return true;
            }
            released += 1;
            session.restore_pending = false;
            !matches!(session.tool.spec().integration, Integration::ProcessScan)
        });
        Ok(released)
    })
}

fn unattempted_crashes(
    attempted: &mut HashMap<String, i32>,
    processes: &ProcessSnapshot,
) -> Result<HashMap<String, i32>> {
    let terminal = configured_terminal().ok();
    let mut pending = HashMap::new();
    for session in sessions::read_sessions(&paths::sessions_file()?)? {
        if let Some(pid) = session.pid
            && crashed_out_of_its_tab(
                &session,
                processes,
                terminal_executable(&session, terminal).as_deref(),
            )
        {
            pending.insert(session.session_id, pid);
        }
    }
    attempted.retain(|id, pid| pending.get(id) == Some(pid));
    pending.retain(|id, _| !attempted.contains_key(id));
    if !pending.is_empty() && process::memory_pressure_is_critical() {
        return Ok(HashMap::new());
    }
    attempted.extend(pending.clone());
    Ok(pending)
}

fn reopen_in_living_tabs(processes: &ProcessSnapshot) -> Result<Vec<SessionRecord>> {
    let path = paths::sessions_file()?;
    let now = jiff::Timestamp::now();
    let crashed_in_this_snapshot =
        |session: &SessionRecord| crashed_in_living_tab(session, processes, now);
    let crashed: Vec<SessionRecord> = sessions::read_sessions(&path)?
        .into_iter()
        .filter(crashed_in_this_snapshot)
        .collect();
    if crashed.is_empty() || process::memory_pressure_is_critical() {
        return Ok(Vec::new());
    }
    let configured = configured_terminal().ok();
    let mut adapters: HashMap<TerminalKind, Box<dyn TerminalAdapter>> = HashMap::new();
    let mut takes_tabs: HashMap<TerminalKind, bool> = HashMap::new();
    let mut reopened = Vec::new();
    let mut released = Vec::new();
    let mut failed = HashSet::new();
    let mut did_not_come_up = Vec::new();
    for session in crashed {
        let Some(kind) = terminal_of(&session, configured) else {
            continue;
        };
        if !*takes_tabs
            .entry(kind)
            .or_insert_with(|| lockout::lockout(kind) == Lockout::Clear)
        {
            continue;
        }
        let adapter = adapters.entry(kind).or_insert_with(|| adapter_for(kind));
        let Some(tty) = session
            .shell_pid
            .filter(|shell| processes.in_foreground(*shell))
            .and_then(|shell| processes.tty(shell))
        else {
            if session.crashed_by.is_none()
                || session
                    .shell_pid
                    .is_some_and(|shell| processes.tty_has_foreground_job(shell))
            {
                released.push(session);
            }
            continue;
        };
        let line = match restore_line(&path, &session.session_id) {
            Ok(line) => line,
            Err(error) => {
                log_line(&format!(
                    "could not build the restore for the tab it crashed in: {} {}: {error:#}",
                    session.tool, session.session_id
                ))?;
                continue;
            }
        };
        let (retyped, typed) = retype_crashed(&path, adapter.as_ref(), &session, &tty, line);
        match retyped {
            Retype::Reopened => reopened.push(session),
            Retype::OwnerPending => did_not_come_up.push((kind, session, typed)),
            Retype::Unavailable => {
                failed.insert(session.session_id.clone());
                released.push(session);
            }
            Retype::TabClosed => released.push(session),
            Retype::Retry(error) => log_line(&format!(
                "could not type the restore into the tab it crashed in, trying again: {} {}: {error}",
                session.tool, session.session_id
            ))?,
        }
    }
    for (kind, session, typed) in did_not_come_up {
        if retype_crashed_again(&path, adapter_for(kind).as_ref(), &session, &typed)? {
            reopened.push(session);
        } else {
            failed.insert(session.session_id.clone());
            released.push(session);
        }
    }
    if !released.is_empty() {
        let current = ProcessSnapshot::capture()?;
        let not_resumed = sessions::with_sessions_mut(&path, |sessions| {
            let mut not_resumed = Vec::new();
            for session in sessions.iter_mut() {
                if let Some(previous) = released
                    .iter()
                    .find(|previous| previous.session_id == session.session_id)
                    && crashed_in_living_tab(session, &current, now)
                    && keep_unconfirmed_restore(session, previous)
                    && failed.contains(&session.session_id)
                {
                    not_resumed.push(display_name(session));
                }
            }
            Ok(not_resumed)
        })?;
        announce_not_resumed(&not_resumed);
    }
    Ok(reopened)
}

#[derive(Debug, PartialEq, Eq)]
enum Retype {
    Reopened,
    Unavailable,
    OwnerPending,
    TabClosed,
    /// The terminal failed to answer, as a command that timed out does, so the
    /// session stays pending for the next pass.
    Retry(String),
}

fn keep_unconfirmed_restore(record: &mut SessionRecord, previous: &SessionRecord) -> bool {
    if previous.pid.is_none()
        || previous.pid_started_at.is_none()
        || record.session_id != previous.session_id
        || record.tool != previous.tool
        || record.pid != previous.pid
        || record.pid_started_at != previous.pid_started_at
        || !(record.state == SessionState::Recoverable
            || (record.state == SessionState::Ending && record.crashed_by.is_some()))
    {
        return false;
    }
    record.mark_recoverable();
    record.restore_pending = false;
    true
}

fn retain_witnessed_ending(record: &mut SessionRecord, processes: &ProcessSnapshot) -> bool {
    if record.state != SessionState::Ending
        || record.crashed_by.is_none()
        || record.pid.is_none()
        || record.pid_started_at.is_none()
        || session_tool_is_alive(record, processes)
    {
        return false;
    }
    keep_unconfirmed_restore(record, &record.clone())
}

fn retype_in_tab(
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    tty: &str,
    command: &str,
    came_up: impl FnOnce() -> bool,
) -> Retype {
    let typed = (|| match run_in_session_tab(adapter, session, command, &|| ())? {
        NamedTab::Ran => Ok::<NamedTab, anyhow::Error>(NamedTab::Ran),
        NamedTab::Closed => Ok(NamedTab::Closed),
        NamedTab::Unavailable => Ok(if adapter.run_in_tab(tty, command)? {
            NamedTab::Ran
        } else {
            NamedTab::Unavailable
        }),
    })();
    match typed {
        Ok(NamedTab::Ran) => {
            if came_up() {
                Retype::Reopened
            } else {
                Retype::OwnerPending
            }
        }
        Ok(NamedTab::Closed) => Retype::TabClosed,
        Ok(NamedTab::Unavailable) => Retype::Unavailable,
        Err(error) => Retype::Retry(format!("{error:#}")),
    }
}

fn retype_crashed(
    path: &std::path::Path,
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    tty: &str,
    line: String,
) -> (Retype, TypedLine) {
    let began = SystemTime::now();
    let ended = std::cell::Cell::new(began);
    let retyped = retype_in_tab(adapter, session, tty, &line, || {
        ended.set(SystemTime::now());
        wait_for_restore_owner(path, &session.session_id, named_tab(session))
            .inspect_err(|error| {
                let _ = log_failed_try(session, error);
            })
            .is_ok()
    });
    let typed = TypedLine {
        line,
        tab: None,
        began,
        ended: ended.get(),
    };
    (retyped, typed)
}

fn retype_crashed_again(
    path: &std::path::Path,
    adapter: &dyn TerminalAdapter,
    session: &SessionRecord,
    typed: &TypedLine,
) -> Result<bool> {
    type_again(path, adapter, session, Ok(session.shell_pid), typed, || {
        wait_for_restore_owner(path, &session.session_id, named_tab(session)).map(drop)
    })
}

fn crashed_in_living_tab(
    session: &SessionRecord,
    processes: &ProcessSnapshot,
    now: jiff::Timestamp,
) -> bool {
    session.state == SessionState::Recoverable
        && session.restore_pending
        && session
            .dead_at
            .is_some_and(|dead_at| (now - dead_at).as_secs() >= SESSION_END_GRACE_SECS)
        && (session.crashed_by.is_some() || ends_its_record_on_every_exit(session))
        && session_shell_is_alive(session, processes)
}

// A missing end means a crash only for a tool whose every clean exit ends its
// record. A TUI on a shared thread server quits without a SessionEnd, and an
// editor has no hooks at all.
pub(crate) fn ends_its_record_on_every_exit(session: &SessionRecord) -> bool {
    session.server_pid.is_none()
        && match session.tool.spec().integration {
            Integration::JsonSettings { events, .. } | Integration::ScriptDir { events, .. } => {
                events.iter().any(|event| event.event == "SessionEnd")
            }
            Integration::PluginFile { .. } => true,
            Integration::ProcessScan => false,
        }
}

// The terminal's tab order and the tab in view, recorded on each live session
// so a restore can open the tab in view first and the rest in the order they
// had.
fn record_tab_positions(processes: &ProcessSnapshot) -> Result<()> {
    let Ok(terminal) = configured_terminal() else {
        return Ok(());
    };
    if processes
        .instance_starts(&terminal.process_name())
        .is_empty()
    {
        return Ok(());
    }
    let Ok(positions) = adapter_for(terminal).tab_positions() else {
        return Ok(());
    };
    let by_tty: HashMap<String, ((u32, u32), bool)> = positions
        .into_iter()
        .map(|place| (place.tty, (place.position, place.in_view)))
        .collect();
    let observed = |session: &SessionRecord| {
        (session.state == SessionState::Active && session_is_alive(session, processes))
            .then(|| processes.tty(session.shell_pid?))
            .flatten()
            .and_then(|tty| by_tty.get(&tty).copied())
    };
    let path = paths::sessions_file()?;
    if !sessions::read_sessions(&path)?.iter().any(|session| {
        observed(session).is_some_and(|(position, in_view)| {
            session.tab_position != Some(position) || session.tab_in_view != in_view
        })
    }) {
        return Ok(());
    }
    sessions::with_sessions_mut(&path, |sessions| {
        for session in sessions.iter_mut() {
            if let Some((position, in_view)) = observed(session) {
                session.tab_position = Some(position);
                session.tab_in_view = in_view;
            }
        }
        Ok(())
    })
}

fn closed_under_running_terminal(
    session: &SessionRecord,
    processes: &ProcessSnapshot,
    terminal_executable: Option<&str>,
    now: jiff::Timestamp,
) -> bool {
    session.state == SessionState::Recoverable
        && session.restore_pending
        && session.crashed_by.is_none()
        && session
            .dead_at
            .is_some_and(|dead_at| (now - dead_at).as_secs() >= SESSION_END_GRACE_SECS)
        && ending_verdict(session, processes, terminal_executable) == EndingVerdict::Retire
        && !session_shell_is_alive(session, processes)
}

/// A crash took the tool down, then its tab went too, while the terminal that
/// owned the tab stayed up.
fn crashed_out_of_its_tab(
    session: &SessionRecord,
    processes: &ProcessSnapshot,
    terminal_executable: Option<&str>,
) -> bool {
    session.crashed_by.is_some()
        && session.state != SessionState::Ending
        && (session.terminal_tab.is_some() || session.shell_pid.is_some())
        && !session.held_for_lockout
        && needs_terminal_restore(session, processes)
        && terminal_executable.is_some_and(|executable| {
            processes.instance_running_since(executable, session.shell_pid_started_at.as_deref())
        })
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DaemonHeartbeat {
    #[serde(deserialize_with = "crate::timestamps::stored")]
    timestamp: jiff::Timestamp,
    boot_id: Option<String>,
    #[serde(default)]
    reader: Option<ReaderIdentity>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ReaderIdentity {
    #[serde(default)]
    executable: Option<(u64, u64, i64, i64)>,
    pid: i32,
    started_at: String,
    harnesses: Vec<String>,
}

fn executable_identity() -> Result<(u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    static IDENTITY: std::sync::OnceLock<(u64, u64, i64, i64)> = std::sync::OnceLock::new();
    if let Some(identity) = IDENTITY.get() {
        return Ok(*identity);
    }
    let file = fs::metadata(std::env::current_exe()?)?;
    Ok(*IDENTITY.get_or_init(|| (file.dev(), file.ino(), file.mtime(), file.mtime_nsec())))
}

impl ReaderIdentity {
    fn current() -> Result<Self> {
        let pid = i32::try_from(std::process::id())?;
        Ok(Self {
            pid,
            started_at: process::process_start_identity(pid)?,
            executable: Some(executable_identity()?),
            harnesses: Tool::all().map(|tool| tool.spec().id.to_string()).collect(),
        })
    }

    fn is_ready(&self, pid: Option<i32>, previous: &[(i32, String)]) -> bool {
        let harnesses: Vec<_> = Tool::all().map(|tool| tool.spec().id.to_string()).collect();
        pid == Some(self.pid)
            && !previous.contains(&(self.pid, self.started_at.clone()))
            && self
                .executable
                .is_some_and(|identity| executable_identity().ok() == Some(identity))
            && self.harnesses == harnesses
            && process::process_identity_status(self.pid, &self.started_at)
                == process::ProcessIdentityStatus::Alive
    }
}

impl DaemonHeartbeat {
    fn boot_changed(&self, current: Option<&str>) -> bool {
        matches!((self.boot_id.as_deref(), current), (Some(previous), Some(current)) if previous != current)
    }
}

fn read_daemon_heartbeat() -> Result<Option<DaemonHeartbeat>> {
    read_daemon_heartbeat_at(&paths::daemon_heartbeat()?)
}

fn read_daemon_heartbeat_at(path: &std::path::Path) -> Result<Option<DaemonHeartbeat>> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    if let Ok(heartbeat) = serde_json::from_str(&contents) {
        return Ok(Some(heartbeat));
    }
    let timestamp = crate::timestamps::rfc3339(contents.trim())
        .with_context(|| format!("unsupported daemon heartbeat; preserved {}", path.display()))?;
    Ok(Some(DaemonHeartbeat {
        timestamp,
        boot_id: None,
        reader: None,
    }))
}

fn write_daemon_heartbeat() -> Result<()> {
    lockout::write_json(
        &paths::daemon_heartbeat()?,
        &DaemonHeartbeat {
            timestamp: jiff::Timestamp::now(),
            boot_id: process::boot_identifier(),
            reader: Some(ReaderIdentity::current()?),
        },
    )
    .context("failed to write daemon heartbeat")
}

fn publish_reader_identity(path: &std::path::Path) -> Result<()> {
    let mut heartbeat = read_daemon_heartbeat_at(path)?.unwrap_or_else(|| DaemonHeartbeat {
        timestamp: jiff::Timestamp::now(),
        boot_id: process::boot_identifier(),
        reader: None,
    });
    heartbeat.reader = Some(ReaderIdentity::current()?);
    lockout::write_json(path, &heartbeat).context("failed to publish daemon reader identity")
}

pub(crate) fn reader_is_ready(previous: &[(i32, String)]) -> Result<bool> {
    let Some(reader) = read_daemon_heartbeat()?.and_then(|heartbeat| heartbeat.reader) else {
        return Ok(false);
    };
    Ok(reader.is_ready(running_daemon_pid()?, previous))
}

pub fn monitor_once() -> Result<MonitorSummary> {
    let _ = sessions::repair_if_corrupt(&paths::sessions_file()?)?;
    // Snapshot before taking the lock; a transiently failing ps skips the
    // tick rather than killing the daemon or marking everything dead.
    let Ok(processes) = ProcessSnapshot::capture() else {
        return Ok(MonitorSummary::default());
    };
    let summary = sessions::with_sessions_mut(&paths::sessions_file()?, |sessions| {
        let mut summary = MonitorSummary::default();
        for session in sessions.iter_mut() {
            // Ending records belong to settle_endings; a still-running tool
            // must not revive an id its own SessionEnd already closed.
            if session.state == SessionState::Ending {
                continue;
            }
            if session_is_alive(session, &processes) {
                session.mark_active();
                backfill_registration(session);
                continue;
            }

            // Tool (and possibly shell) are dead. Jetsam and WindowServer
            // crashes kill both PIDs while this daemon often keeps running —
            // never treat that as an intentional close.
            if session.state == SessionState::Active {
                session.mark_recoverable();
                summary.marked_recoverable += 1;
            }
        }

        let before = sessions.len();
        sessions.retain(|session| !session.recoverable_expired());
        summary.pruned_expired = before - sessions.len();
        Ok(summary)
    })?;
    // Only after a real observation pass: a stale heartbeat must mean "the
    // monitor stopped watching here", never "ps kept failing".
    let _ = write_daemon_heartbeat();
    Ok(summary)
}

pub fn running_daemon_pid() -> Result<Option<i32>> {
    let pid_path = paths::daemon_pid()?;
    let contents = match fs::read_to_string(&pid_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", pid_path.display()));
        }
    };
    let Ok(pid) = contents.trim().parse::<i32>() else {
        return Ok(None);
    };

    if !process::pid_is_alive(pid) {
        return Ok(None);
    }

    let arguments = process::process_arguments(pid).unwrap_or_default();
    let executable = arguments
        .first()
        .and_then(|value| Path::new(value).file_name());
    let current = std::env::current_exe()?;
    if arguments.get(1).map(String::as_str) == Some("daemon")
        && (executable == current.file_name()
            || executable.is_some_and(|name| name == "session-guard"))
    {
        Ok(Some(pid))
    } else {
        Ok(None)
    }
}

pub fn log_line(message: &str) -> Result<()> {
    let log_path = paths::daemon_log()?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let timestamp = jiff::Timestamp::now()
        .display_with_offset(jiff::tz::Offset::UTC)
        .to_string();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    writeln!(file, "[{timestamp}] {message}")?;
    Ok(())
}

fn write_pid_file() -> Result<()> {
    fs::write(paths::daemon_pid()?, format!("{}\n", std::process::id()))
        .context("failed to write daemon pid file")
}

fn remove_pid_file_if_current() -> Result<()> {
    let pid_path = paths::daemon_pid()?;
    if !pid_path.exists() {
        return Ok(());
    }

    let contents = fs::read_to_string(&pid_path)?;
    if contents.trim() == std::process::id().to_string() {
        fs::remove_file(pid_path)?;
    }

    Ok(())
}

pub(crate) fn configured_terminal() -> Result<TerminalKind> {
    let path = paths::terminal_file()?;
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    contents.parse()
}

pub(crate) fn session_is_alive(session: &SessionRecord, processes: &ProcessSnapshot) -> bool {
    if !session_tool_is_alive(session, processes) {
        return false;
    }

    // Hook-tracked sessions record a shell PID for the Ghostty/terminal tab.
    // A forked/headless tool can outlive that tab (Claude remote workers under
    // launchd). Requiring the shell prevents "still alive" from blocking
    // restore of a tab the user no longer has.
    if session.shell_pid.is_some() {
        return session_shell_is_alive(session, processes);
    }

    true
}

// When the record carries the process start time, liveness means "that exact
// process": a recycled PID, or another same-named process on it, reads as
// dead. Records that predate identity capture fall back to name matching.
pub(crate) fn session_tool_is_alive(session: &SessionRecord, processes: &ProcessSnapshot) -> bool {
    match (session.pid, session.pid_started_at.as_deref()) {
        (Some(pid), Some(started_at)) => processes.identity_matches(pid, started_at),
        (Some(pid), None) => processes.is_alive(pid) && processes.is_tool(pid, session.tool),
        (None, _) => false,
    }
}

pub(crate) fn session_shell_is_alive(session: &SessionRecord, processes: &ProcessSnapshot) -> bool {
    match (session.shell_pid, session.shell_pid_started_at.as_deref()) {
        (Some(pid), Some(started_at)) => processes.identity_matches(pid, started_at),
        (Some(pid), None) => processes.is_alive(pid),
        (None, _) => false,
    }
}

fn deduplicate_sessions(
    sessions: Vec<SessionRecord>,
    summary: &mut RestoreSummary,
    processes: &ProcessSnapshot,
) -> Vec<SessionRecord> {
    let mut ids = HashSet::new();
    let mut by_id: HashMap<String, SessionRecord> = HashMap::new();

    for session in sessions {
        let duplicate = !ids.insert(session.session_id.clone());
        if duplicate {
            summary.pruned_duplicates += 1;
        }

        by_id
            .entry(session.session_id.clone())
            .and_modify(|existing| {
                if should_replace(existing, &session, processes) {
                    *existing = session.clone();
                }
            })
            .or_insert(session);
    }

    by_id.into_values().collect()
}

fn should_replace(
    existing: &SessionRecord,
    candidate: &SessionRecord,
    processes: &ProcessSnapshot,
) -> bool {
    let existing_alive = session_is_alive(existing, processes);
    let candidate_alive = session_is_alive(candidate, processes);
    if candidate_alive != existing_alive {
        return candidate_alive;
    }

    if candidate.state != existing.state {
        return candidate.state == SessionState::Active;
    }

    candidate.last_seen_at > existing.last_seen_at
}

/// Fills in what a session registered by an older build never recorded: its
/// tab, the group holding that tab, and the folder it was started in, which a
/// tool's own working folder still is.
fn backfill_registration(session: &mut SessionRecord) {
    if session
        .terminal_tab
        .as_ref()
        .is_none_or(|tab| tab.holder.is_none())
        && let Some(tab) = session.pid.and_then(crate::adapters::terminal_tab)
    {
        session.terminal_tab = Some(tab);
    }
    if session.launched_in.is_none() {
        session.launched_in = session.pid.and_then(crate::process::process_directory);
    }
}

/// Hooks report the folder a session has since changed into, but the folder
/// it started in decides which instructions it loads, so a restore reopens it
/// where it was last started or resumed, or for a record that never noted
/// that, where its transcript began. A folder moved or deleted since gives way
/// to the next one that still exists.
fn launch_directory(session: &SessionRecord) -> Option<PathBuf> {
    started_in(session)
        .into_iter()
        .find(|directory| directory.is_dir())
}

fn started_in(session: &SessionRecord) -> Vec<PathBuf> {
    let transcript_start = session.transcript_path.as_ref().and_then(|transcript| {
        transcripts::read_metadata(transcript, session.tool)
            .ok()
            .flatten()
            .map(|(_, cwd, _)| cwd)
    });
    session
        .launched_in
        .clone()
        .into_iter()
        .chain(transcript_start)
        .collect()
}

/// cw removes a session's workspace when it ends with nothing unlanded, so a
/// session that died can come back to a folder that is gone. Before a pass
/// would prune it for that, cw makes the workspace again where it was. This
/// runs outside the sessions lock, because making a worktree takes seconds and
/// hooks wait on that lock. Returns the sessions to keep for a later pass,
/// because cw ran out of time.
fn rebuild_missing_workspaces(
    cw: &Path,
    records: &[SessionRecord],
    processes: &ProcessSnapshot,
    mut log: impl FnMut(&str) -> Result<()>,
) -> Result<HashSet<String>> {
    let mut awaiting = HashSet::new();
    for record in records {
        if record.state == SessionState::Ending
            || session_is_alive(record, processes)
            || scan::is_unused_spare(record.tool, &record.session_id)
        {
            continue;
        }
        let mut folders = started_in(record);
        folders.push(record.directory.clone());
        folders.dedup();
        if folders.iter().any(|folder| folder.is_dir()) {
            continue;
        }
        match crate::workspaces::rebuild(cw, &folders) {
            crate::workspaces::Rebuild::Rebuilt(folder) => log(&format!(
                "made the cw workspace of {} {} again at {}",
                record.tool,
                record.session_id,
                folder.display()
            ))?,
            crate::workspaces::Rebuild::Retry => {
                log(&format!(
                    "cw ran out of time making the workspace of {} {}; trying again next pass",
                    record.tool, record.session_id
                ))?;
                awaiting.insert(record.session_id.clone());
            }
            crate::workspaces::Rebuild::NotRebuilt(refusals) => log(&format!(
                "no cw workspace to make for {} {}: {}",
                record.tool,
                record.session_id,
                refusals.join("; ")
            ))?,
        }
    }
    Ok(awaiting)
}

/// A harness writes its transcript on the first message, and its resume
/// command refuses a session that has none.
fn never_started_a_conversation(session: &SessionRecord) -> bool {
    matches!(session.tool.spec().discovery, Discovery::Jsonl { .. })
        && session
            .transcript_path
            .as_ref()
            .is_some_and(|path| !path.exists())
        && transcripts::transcript_path(session.tool, &session.session_id)
            .is_ok_and(|found| found.is_none())
}

pub(crate) fn resume_command(session: &SessionRecord) -> String {
    let command: Vec<String> = session
        .command
        .iter()
        .flatten()
        .map(|argument| shell_quote(argument))
        .collect();
    session
        .tool
        .spec()
        .resume
        .replace("{session_id}", &shell_quote(&session.session_id))
        .replace("{command}", &command.join(" "))
        + &resume_flags(session)
}

fn resume_flags(session: &SessionRecord) -> String {
    session
        .tool
        .spec()
        .resume_flags
        .map_or_else(String::new, |flags| flags(session))
}

/// The tab that was in view first, then where each session's tab sat among the
/// terminal's tabs; sessions never observed in a tab follow the rest in their
/// existing order.
pub(crate) fn tab_order(session: &SessionRecord) -> (bool, (u32, u32)) {
    (
        !session.tab_in_view,
        session.tab_position.unwrap_or((u32::MAX, u32::MAX)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_return_detects_deaths_before_the_next_monitor_tick() {
        let processes = ProcessSnapshot::capture().unwrap();
        let mut session = sample(crate::tool("codex"), "idle");
        session.pid = None;
        session.shell_pid = None;
        session.last_seen_at = Timestamp::now() - Duration::from_hours(72);
        assert!(needs_terminal_restore(&session, &processes));
        session.mark_recoverable();
        assert!(needs_terminal_restore(&session, &processes));
        session.restore_pending = false;
        assert!(!needs_terminal_restore(&session, &processes));
    }
    use crate::parked::Parked;
    use crate::sessions::SessionRecord;
    use jiff::{SignedDuration as Duration, Timestamp};
    use std::path::PathBuf;

    fn sample(tool: Tool, id: &str) -> SessionRecord {
        SessionRecord::new(
            tool,
            id.to_string(),
            None,
            None,
            PathBuf::from("/tmp/proj"),
            None,
            None,
            None,
        )
    }

    #[test]
    fn native_start_stop_hooks_do_not_claim_clean_exit_coverage() {
        for id in ["muse", "antigravity"] {
            let session = sample(crate::tool(id), "session");
            assert!(!ends_its_record_on_every_exit(&session));
            assert_eq!(crate::continuation::restore_prompt(&session), None);
        }
        assert!(ends_its_record_on_every_exit(&sample(
            crate::tool("claude"),
            "session"
        )));
    }

    #[test]
    fn clean_end_and_late_stop_settle_without_returning_the_session() {
        for stop_after_end in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.json");
            let last = dir.path().join("last-sessions.json");
            let mut record = sample(crate::tool("grok"), "native-idle-probe");
            record.pid = Some(i32::MAX);
            record.pid_started_at = Some("old-birth".into());
            record.shell_pid = Some(i32::try_from(std::process::id()).unwrap());
            record.shell_pid_started_at =
                process::process_start_identity(record.shell_pid.unwrap()).ok();
            sessions::register_event(&path, record.clone(), Some("SessionStart")).unwrap();
            if !stop_after_end {
                sessions::register_event(&path, record.clone(), Some("Stop")).unwrap();
            }
            crate::commands::deregister::end_from_hook(&path, &last, &record).unwrap();
            let ending = sessions::read_sessions(&path).unwrap()[0].clone();
            assert_eq!(ending.state, SessionState::Ending);
            if stop_after_end {
                sessions::register_event(&path, record.clone(), Some("Stop")).unwrap();
                assert_eq!(sessions::read_sessions(&path).unwrap(), [ending]);
            }
            sessions::with_sessions_mut(&path, |records| {
                records[0].ending_at = Some(
                    jiff::Timestamp::now()
                        - jiff::SignedDuration::from_secs(SESSION_END_GRACE_SECS + 1),
                );
                Ok(())
            })
            .unwrap();
            let result = settle_endings_at(&path, &last, |_| Ok(false)).unwrap();
            assert_eq!(result.retired, 1);
            assert_eq!(result.marked_recoverable, 0);
            assert_eq!(sessions::read_sessions(&path).unwrap(), []);
            let ended = last_sessions::find(
                &last,
                record.tool,
                record.shell_pid.unwrap(),
                record.shell_pid_started_at.as_deref().unwrap(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(ended.session_id, record.session_id);
        }
    }

    #[test]
    fn a_claude_resumes_with_the_family_of_its_last_reply() {
        let folder = tempfile::tempdir().unwrap();
        let transcript = folder.path().join("abc.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({"type": "assistant", "effort": "high",
                                   "message": {"model": "claude-opus-4-1"}})
            ),
        )
        .unwrap();
        let mut session = sample(crate::tool("claude"), "abc");
        session.transcript_path = Some(transcript);
        assert_eq!(
            restore_command(&session, Some(crate::continuation::CONTINUE)),
            "CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1 claude --resume 'abc' --model 'opus'"
        );
        assert_eq!(
            restore_command(&session, Some("go on")),
            "claude --resume 'abc' --model 'opus' 'go on'"
        );
    }

    #[test]
    fn an_editor_resumes_by_replaying_its_exact_command() {
        let mut session = sample(Tool::editor(), "hx-1-2");
        session.command = Some(vec!["hx".into(), "my notes.txt".into(), "it's.md".into()]);
        assert_eq!(
            resume_command(&session),
            r"'hx' 'my notes.txt' 'it'\''s.md'"
        );
    }

    fn placed(id: &str, position: Option<(u32, u32)>, in_view: bool) -> SessionRecord {
        let mut session = sample(crate::tool("claude"), id);
        session.tab_position = position;
        session.tab_in_view = in_view;
        session
    }

    #[test]
    fn a_restore_continues_claude_by_its_own_setting_and_other_tools_by_saying_so() {
        use crate::continuation::CONTINUE;
        let claude = sample(crate::tool("claude"), "abc");
        assert_eq!(restore_command(&claude, None), "claude --resume 'abc'");
        assert_eq!(
            restore_command(&claude, Some(CONTINUE)),
            "CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1 claude --resume 'abc'"
        );
        assert_eq!(
            restore_command(&claude, Some("send it again")),
            "claude --resume 'abc' 'send it again'"
        );
        let codex = sample(crate::tool("codex"), "abc");
        assert_eq!(
            restore_command(&codex, Some(CONTINUE)),
            "codex resume 'abc' 'continue'"
        );
    }

    #[test]
    fn a_restored_editor_reopens_in_its_folder_with_its_exact_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("my project");
        let bin = home.path().join("bin");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("hx"), "#!/bin/sh\npwd\nprintf '[%s]\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(bin.join("hx"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut editor = sample(Tool::editor(), "hx-1-2");
        editor.directory.clone_from(&project);
        editor.command = Some(vec!["hx".into(), "my notes.txt".into(), "it's.md".into()]);
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &restore_line_for(&editor, None)])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{}\n[my notes.txt]\n[it's.md]\n", project.display())
        );
    }

    #[test]
    fn a_restore_finds_the_process_it_started_by_its_exact_command() {
        let mut editor = sample(Tool::editor(), "sleep-1");
        let length = unique_sleep_seconds(1);
        let typed_at = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1);
        let started = Parked(
            std::process::Command::new("/bin/sleep")
                .arg(&length)
                .spawn()
                .unwrap(),
        );
        editor.command = Some(vec!["/bin/sleep".into(), length]);
        let listed = process::list_processes().unwrap();
        assert_eq!(
            running(&editor, Found::Since(typed_at), &listed),
            Some(i32::try_from(started.0.id()).unwrap())
        );
        editor.command = Some(vec!["/bin/sleep".into(), "3600".into()]);
        assert_eq!(running(&editor, Found::Since(typed_at), &listed), None);
    }

    fn unique_sleep_seconds(test: u8) -> String {
        format!("3600.{test}{}", std::process::id())
    }

    /// Codex resuming a session, as a process the kernel names `codex`:
    /// `sleep`, so the session's id is how long it runs.
    fn parked_codex(folder: &tempfile::TempDir, session: &str) -> Parked {
        let codex = folder.path().join("codex");
        std::os::unix::fs::symlink("/bin/sleep", &codex).unwrap();
        Parked(
            std::process::Command::new(codex)
                .arg(session)
                .spawn()
                .unwrap(),
        )
    }

    #[test]
    fn a_tool_already_running_is_owned_rather_than_reopened() {
        let folder = tempfile::tempdir().unwrap();
        let mut session = sample(crate::tool("codex"), &unique_sleep_seconds(2));
        session.mark_recoverable();
        let codex = parked_codex(&folder, &session.session_id);
        assert!(owned_where_it_runs(
            &mut session,
            &process::list_processes().unwrap()
        ));
        assert_eq!(session.state, SessionState::Active);
        assert!(!session.restore_pending);
        assert_eq!(session.pid, Some(i32::try_from(codex.0.id()).unwrap()));
        assert_eq!(
            session.shell_pid,
            Some(i32::try_from(std::process::id()).unwrap())
        );
    }

    #[test]
    fn a_process_that_only_names_the_session_leaves_it_to_its_restore() {
        let mut session = sample(crate::tool("codex"), &unique_sleep_seconds(3));
        session.mark_recoverable();
        let _namesake = Parked(
            std::process::Command::new("/bin/sleep")
                .arg(&session.session_id)
                .spawn()
                .unwrap(),
        );
        let mut editor = sample(Tool::editor(), "sleep-2");
        editor.command = Some(vec!["/bin/sleep".into(), session.session_id.clone()]);
        editor.mark_recoverable();
        let listed = process::list_processes().unwrap();
        assert!(!owned_where_it_runs(&mut session, &listed));
        assert!(!owned_where_it_runs(&mut editor, &listed));
        for record in [&session, &editor] {
            assert_eq!(record.state, SessionState::Recoverable);
            assert!(record.restore_pending);
        }
    }

    #[test]
    fn resume_diagnostics_exclude_registered_processes_but_not_reused_pids() {
        let snapshot = ProcessSnapshot::capture().unwrap();
        let pid = i32::try_from(std::process::id()).unwrap();
        let mut record = sample(crate::tool("codex"), "registered");
        record.pid = Some(pid);
        record.pid_started_at = process::process_start_identity(pid).ok();
        let mut rejected = scan::Rejections::from([(pid, "first"), (i32::MAX, "second")]);
        exclude_registered(
            &mut rejected,
            std::slice::from_ref(&record),
            Some(&snapshot),
        );
        assert_eq!(rejected, scan::Rejections::from([(i32::MAX, "second")]));
        record.pid_started_at = Some("an earlier process".into());
        rejected.insert(pid, "first");
        exclude_registered(&mut rejected, &[record], Some(&snapshot));
        assert_eq!(rejected.get(&pid), Some(&"first"));
    }

    #[test]
    fn resume_rejections_report_only_pid_and_changed_reason() {
        let mut previous = scan::Rejections::new();
        let mut lines = Vec::new();
        for reasons in [
            scan::Rejections::from([(42, "first")]),
            scan::Rejections::from([(42, "first")]),
            scan::Rejections::from([(42, "second")]),
            scan::Rejections::new(),
            scan::Rejections::from([(42, "second")]),
        ] {
            report_rejections(&mut previous, reasons, |line| {
                lines.push(line.to_owned());
                Ok(())
            });
        }
        assert_eq!(
            lines,
            [
                "idle resume skipped pid=42: first",
                "idle resume skipped pid=42: second",
                "idle resume skipped pid=42: second"
            ]
        );
    }

    #[test]
    fn native_discovery_never_reassigns_a_live_or_ending_owner() {
        let processes = ProcessSnapshot::capture().unwrap();
        let pid = i32::try_from(std::process::id()).unwrap();
        let mut candidate = sample(crate::tool("codex"), "own");
        candidate.pid = Some(pid);
        candidate.pid_started_at = process::process_start_identity(pid).ok();
        let mut known = candidate.clone();
        assert!(can_adopt_scanned(&candidate, &[known.clone()], &processes));
        known.state = SessionState::Ending;
        assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
        known.state = SessionState::Active;
        known.session_id = "another-selected-session".into();
        assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
        known.state = SessionState::Ending;
        assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
        known.session_id = candidate.session_id.clone();
        known.state = SessionState::Active;
        candidate.pid = Some(i32::MAX);
        candidate.pid_started_at = Some("a different owner".into());
        assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
        known.mark_recoverable();
        known.pid = Some(i32::MAX - 1);
        assert!(can_adopt_scanned(&candidate, &[known], &processes));
    }

    #[test]
    fn restore_adoption_keeps_a_newer_live_owner_and_an_intentional_end() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let mut known = sample(crate::tool("codex"), "own");
        known.pid = Some(i32::try_from(std::process::id()).unwrap());
        known.pid_started_at = process::process_start_identity(known.pid.unwrap()).ok();
        sessions::register(&path, known.clone()).unwrap();
        let incoming = Parked(
            std::process::Command::new("/bin/sleep")
                .arg("3600")
                .spawn()
                .unwrap(),
        );
        assert!(
            adopt(
                &path,
                "own",
                known.tool,
                i32::try_from(incoming.0.id()).unwrap()
            )
            .is_err()
        );
        let unchanged = sessions::read_sessions(&path).unwrap().remove(0);
        assert_eq!(unchanged.pid, known.pid);
        assert_eq!(unchanged.pid_started_at, known.pid_started_at);
        known.state = SessionState::Ending;
        sessions::register(&path, known.clone()).unwrap();
        assert!(adopt(&path, "own", known.tool, known.pid.unwrap()).is_err());
        assert_eq!(
            sessions::read_sessions(&path).unwrap()[0].state,
            SessionState::Ending
        );
    }

    #[test]
    fn native_discovery_refuses_cross_harness_session_and_process_collisions() {
        let processes = ProcessSnapshot::capture().unwrap();
        let pid = i32::try_from(std::process::id()).unwrap();
        let mut candidate = sample(crate::tool("codex"), "shared-raw-id");
        candidate.pid = Some(pid);
        candidate.pid_started_at = process::process_start_identity(pid).ok();
        for tool in [
            crate::tool("claude"),
            crate::tool("grok"),
            crate::tool("muse"),
        ] {
            let mut known = candidate.clone();
            known.tool = tool;
            for state in [
                SessionState::Active,
                SessionState::Ending,
                SessionState::Recoverable,
            ] {
                known.state = state;
                assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
            }
            known.session_id = "different-id".into();
            for state in [SessionState::Active, SessionState::Ending] {
                known.state = state;
                assert!(!can_adopt_scanned(&candidate, &[known.clone()], &processes));
            }
        }
    }

    #[test]
    fn a_restore_cannot_adopt_a_record_rebound_to_another_harness() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let mut foreign = sample(crate::tool("muse"), "same-id");
        foreign.mark_recoverable();
        sessions::register(&path, foreign).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            adopt(
                &path,
                "same-id",
                crate::tool("codex"),
                i32::try_from(std::process::id()).unwrap()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_dead_session_whose_workspace_is_gone_gets_it_back_before_its_restore() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let cw = home.path().join("cw");
        std::fs::write(
            &cw,
            "#!/bin/sh\ncase \"$2\" in *known*) mkdir -p \"$2\" ;; *) exit 1 ;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&cw, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dead = |id: &str, folder: &str| {
            let mut record = sample(crate::tool("claude"), id);
            record.directory = home.path().join(folder);
            record
        };
        let mut living = dead("living", "living-known");
        living.pid = Some(std::process::id().cast_signed());
        living.pid_started_at = crate::process::process_start_identity(living.pid.unwrap()).ok();
        let mut ending = dead("ending", "ending-known");
        ending.state = SessionState::Ending;
        let processes = ProcessSnapshot::capture().unwrap();
        let mut logged = Vec::new();

        let awaiting = rebuild_missing_workspaces(
            &cw,
            &[
                dead("known", "hub-known"),
                dead("stranger", "hub-stranger"),
                living,
                ending,
            ],
            &processes,
            |line| {
                logged.push(line.to_string());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            logged,
            [
                format!(
                    "made the cw workspace of claude known again at {}",
                    home.path().join("hub-known").display()
                ),
                format!(
                    "no cw workspace to make for claude stranger: {}: exit status: 1: ",
                    home.path().join("hub-stranger").display()
                ),
            ]
        );
        assert!(home.path().join("hub-known").is_dir());
        assert!(!home.path().join("hub-stranger").exists());
        assert!(
            !home.path().join("living-known").exists(),
            "a live session is left alone"
        );
        assert!(
            !home.path().join("ending-known").exists(),
            "an ending session is left alone"
        );
        assert!(awaiting.is_empty());
    }

    #[test]
    fn only_a_kill_or_a_crash_counts_as_a_tool_killed_in_its_tab() {
        use std::os::unix::process::ExitStatusExt;
        let signaled = std::process::ExitStatus::from_raw;
        for signal in [libc::SIGKILL, libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT] {
            assert_eq!(killed_by(signaled(signal)), Some(signal));
        }
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            assert_eq!(killed_by(signaled(signal)), None);
        }
        for code in [0, 1, 128 + libc::SIGKILL] {
            assert_eq!(
                killed_by(std::process::ExitStatus::from_raw(code << 8)),
                None
            );
        }
    }

    #[test]
    fn the_tab_in_view_reopens_first_and_the_rest_in_their_recorded_order() {
        let mut sessions: Vec<SessionRecord> = [
            ("unplaced-a", None, false),
            ("second-window", Some((2, 1)), false),
            ("tab-3", Some((1, 3)), false),
            ("in-view", Some((1, 2)), true),
            ("unplaced-b", None, false),
            ("tab-1", Some((1, 1)), false),
        ]
        .into_iter()
        .map(|(id, position, in_view)| placed(id, position, in_view))
        .collect();
        sessions.sort_by_key(tab_order);
        let order: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(
            order,
            [
                "in-view",
                "tab-1",
                "tab-3",
                "second-window",
                "unplaced-a",
                "unplaced-b"
            ]
        );
    }

    /// The tab in view opened first, so it moves right past each tab opened
    /// after it that stood before it, and is selected again.
    #[test]
    fn the_tab_in_view_counts_the_tabs_opened_after_it_that_stood_before_it() {
        let mut in_view = InViewTab::default();
        for session in [
            placed("in-view", Some((1, 3)), true),
            placed("tab-1", Some((1, 1)), false),
            placed("tab-2", Some((1, 2)), false),
            placed("tab-4", Some((1, 4)), false),
            placed("unplaced", None, false),
        ] {
            in_view.opened(&session);
        }
        let InViewTab::Opened {
            session_id,
            opened_after,
            stood_before,
            ..
        } = in_view
        else {
            panic!("the tab in view was opened first");
        };
        assert_eq!(session_id, "in-view");
        assert_eq!(opened_after, 4);
        assert_eq!(stood_before, 2);
    }

    #[test]
    fn a_pass_whose_first_tab_was_not_in_view_moves_no_tab() {
        let mut in_view = InViewTab::default();
        in_view.opened(&placed("tab-1", Some((1, 1)), false));
        in_view.opened(&placed("in-view-but-late", Some((1, 2)), true));
        assert!(matches!(in_view, InViewTab::NotFirst));
    }

    #[test]
    fn a_terminal_is_watched_closely_only_while_its_instance_is_gone() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = i32::try_from(child.id()).unwrap();
        child.wait().unwrap();
        let mut watch = TerminalWatch {
            instance_pid: Some(i32::try_from(std::process::id()).unwrap()),
            ..TerminalWatch::default()
        };
        assert!(!watch.returning());
        watch.instance_pid = Some(gone);
        assert!(watch.returning());
        watch.down_since = std::time::Instant::now().checked_sub(TERMINAL_RETURN_WATCH);
        assert!(!watch.returning());
        watch.instance_pid = None;
        assert!(!watch.returning());
    }

    #[test]
    fn a_restore_reopens_a_session_where_its_transcript_began() {
        let directory = tempfile::tempdir().unwrap();
        let code = directory.path().join("Code");
        let dotfiles = code.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let transcript = directory.path().join("session.jsonl");
        let line = |value: serde_json::Value| format!("{value}\n");
        fs::write(
            &transcript,
            [
                line(serde_json::json!({"type": "summary"})),
                line(serde_json::json!({"cwd": code, "timestamp": "2026-10-18T11:00:00Z"})),
                line(serde_json::json!({"cwd": dotfiles})),
            ]
            .concat(),
        )
        .unwrap();
        let mut session = sample(crate::tool("claude"), "abc");
        session.directory.clone_from(&dotfiles);
        session.transcript_path = Some(transcript);
        assert_eq!(launch_directory(&session), Some(code.clone()));
        fs::remove_dir_all(&code).unwrap();
        assert_eq!(launch_directory(&session), None);
        session.transcript_path = None;
        assert_eq!(launch_directory(&session), None);
    }

    struct TabsStandIn {
        named_tab: NamedTab,
        asked: std::cell::RefCell<Vec<String>>,
    }

    impl Default for TabsStandIn {
        fn default() -> Self {
            Self {
                named_tab: NamedTab::Unavailable,
                asked: std::cell::RefCell::default(),
            }
        }
    }

    impl TerminalAdapter for TabsStandIn {
        fn open_tab(
            &self,
            _: &std::path::Path,
            _: &str,
            _: Selection,
            beside: Option<&crate::adapters::TerminalTab>,
        ) -> Result<Option<String>> {
            self.asked.borrow_mut().push(beside.map_or_else(
                || "new tab".to_string(),
                |tab| format!("new tab beside {}", tab.id),
            ));
            Ok(Some("block:opened".to_string()))
        }
        fn is_running(&self) -> bool {
            true
        }
        fn launch(&self) -> Result<()> {
            Ok(())
        }
        fn run_in_named_tab(&self, tab: &str, _: &str, _: &dyn Fn()) -> Result<NamedTab> {
            self.asked.borrow_mut().push(tab.to_string());
            Ok(self.named_tab)
        }
        fn focus(&self) -> Option<crate::adapters::Focus> {
            self.asked.borrow_mut().push("note focus".to_string());
            Some(crate::adapters::Focus {
                app: Some("com.example.train".to_string()),
                window: None,
            })
        }
        fn return_focus(&self, focus: &crate::adapters::Focus) -> Result<()> {
            self.asked
                .borrow_mut()
                .push(format!("return focus to {}", focus.app.as_deref().unwrap()));
            Ok(())
        }
    }

    struct StatusStandIn {
        answers: fn(usize) -> Result<bool>,
        asked: std::sync::Mutex<Vec<(String, i32, String)>>,
    }

    impl StatusStandIn {
        fn answering(answers: fn(usize) -> Result<bool>) -> Self {
            Self {
                answers,
                asked: std::sync::Mutex::default(),
            }
        }

        fn times_asked(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    impl TerminalAdapter for StatusStandIn {
        fn open_tab(
            &self,
            _: &std::path::Path,
            _: &str,
            _: Selection,
            _: Option<&crate::adapters::TerminalTab>,
        ) -> Result<Option<String>> {
            anyhow::bail!("a status wait opens no tab")
        }
        fn is_running(&self) -> bool {
            true
        }
        fn launch(&self) -> Result<()> {
            Ok(())
        }
        fn awaits_status_from(&self, tab: &str, program: i32, app: &str) -> Result<bool> {
            let mut asked = self.asked.lock().unwrap();
            asked.push((tab.to_string(), program, app.to_string()));
            (self.answers)(asked.len())
        }
    }

    fn most_asks_within(bound: std::time::Duration) -> usize {
        usize::try_from(bound.as_millis() / STATUS_POLL.as_millis()).unwrap() + 2
    }

    fn typed_into_its_tab(session: &SessionRecord) -> Reopened {
        Reopened::InATab(Some(format!("block:{}", session.session_id)))
    }

    #[test]
    fn only_claude_code_asks_its_terminal_once_whether_it_takes_status_reports() {
        for spec in crate::harness::HARNESSES {
            assert_eq!(
                spec.asks_for_status_once,
                (spec.id == "claude").then_some("claude-code"),
                "{}",
                spec.id
            );
        }
    }

    #[test]
    fn a_claude_resume_waits_for_its_owner_then_its_status_report_within_a_bound() {
        let session = sample(crate::tool("claude"), "abc");
        let reopened = typed_into_its_tab(&session);
        let wait = |terminal: &StatusStandIn, bound| {
            let reported = await_start(
                terminal,
                &session,
                &reopened,
                |tab| {
                    assert_eq!(tab, "block:abc");
                    assert_eq!(terminal.times_asked(), 0);
                    Ok(7)
                },
                bound,
            );
            reported.unwrap().unwrap()
        };
        let on_the_third_ask = StatusStandIn::answering(|asked| Ok(asked < 3));
        assert!(wait(&on_the_third_ask, std::time::Duration::from_hours(1)));
        assert_eq!(
            *on_the_third_ask.asked.lock().unwrap(),
            vec![("block:abc".to_string(), 7, "claude-code".to_string()); 3]
        );

        let bound = std::time::Duration::from_millis(300);
        let silent = StatusStandIn::answering(|_| Ok(true));
        let began = Instant::now();
        assert!(!wait(&silent, bound));
        assert!(began.elapsed() >= bound);
        assert!(silent.times_asked() <= most_asks_within(bound));

        let unreadable = StatusStandIn::answering(|_| anyhow::bail!("timed out after 1s"));
        assert!(!wait(&unreadable, std::time::Duration::from_hours(1)));
        assert_eq!(unreadable.times_asked(), 1);
    }

    #[test]
    fn only_a_claude_typed_into_a_tab_with_an_owner_asks_its_terminal_for_a_status() {
        let terminal = StatusStandIn::answering(|_| Ok(false));
        let claude = sample(crate::tool("claude"), "abc");
        let no_owner = await_start(
            &terminal,
            &claude,
            &typed_into_its_tab(&claude),
            |_| anyhow::bail!("restored tab did not register a live owner for abc"),
            std::time::Duration::from_secs(10),
        );
        assert!(no_owner.unwrap().is_err());
        for (session, reopened) in [
            (
                sample(crate::tool("codex"), "abc"),
                typed_into_its_tab(&claude),
            ),
            (claude.clone(), Reopened::ByTerminal),
            (claude.clone(), Reopened::TabClosed),
            (claude.clone(), Reopened::InATab(None)),
        ] {
            assert!(
                await_start(
                    &terminal,
                    &session,
                    &reopened,
                    |_| panic!("{reopened:?} awaited its owner"),
                    std::time::Duration::from_secs(10),
                )
                .is_none()
            );
        }
        assert_eq!(terminal.times_asked(), 0);
    }

    #[test]
    fn each_claude_is_typed_once_the_one_before_has_started_while_the_rest_get_ready() {
        let log = std::sync::Mutex::new(Vec::new());
        let note = |line: String| log.lock().unwrap().push(line);
        let noted = |line: &str| log.lock().unwrap().iter().any(|noted| noted == line);
        let reopened = reopen_in_turn(
            vec![
                sample(crate::tool("claude"), "first"),
                sample(crate::tool("codex"), "codex"),
                sample(crate::tool("claude"), "second"),
                sample(crate::tool("grok"), "grok"),
            ],
            |session, ready| {
                note(format!("ready {}", session.session_id));
                ready();
                note(format!("typed {}", session.session_id));
                Ok(typed_into_its_tab(session))
            },
            |session, _| {
                if session.session_id == "first" {
                    crate::waiting::until(
                        "the rest to get ready",
                        std::time::Duration::from_secs(10),
                        || {
                            ["ready second", "typed codex", "typed grok"]
                                .iter()
                                .all(|line| noted(line))
                                .then_some(())
                                .ok_or_else(|| format!("{:?}", log.lock().unwrap()))
                        },
                    );
                }
                note(format!("started {}", session.session_id));
                Some(Ok(()))
            },
        );
        let log = log.into_inner().unwrap();
        let at = |line: &str| log.iter().position(|noted| noted == line).unwrap();
        assert!(at("typed first") < at("started first"));
        assert!(at("ready second") < at("started first"));
        assert!(at("started first") < at("typed second"));
        assert!(at("typed codex") < at("started first"));
        assert!(at("typed grok") < at("started first"));
        let started: Vec<(&str, bool)> = reopened
            .iter()
            .map(|(session, _, started)| (session.session_id.as_str(), started.is_some()))
            .collect();
        assert_eq!(
            started,
            [
                ("first", true),
                ("codex", false),
                ("second", true),
                ("grok", false)
            ]
        );
    }

    #[test]
    fn a_claude_that_fails_or_never_reports_holds_the_next_only_within_its_bounds() {
        let silent = StatusStandIn::answering(|_| Ok(true));
        let typed = std::sync::Mutex::new(Vec::new());
        let bound = std::time::Duration::from_millis(200);
        let began = Instant::now();
        let reopened = reopen_in_turn(
            vec![
                sample(crate::tool("claude"), "unreachable"),
                sample(crate::tool("claude"), "silent"),
                sample(crate::tool("claude"), "next"),
            ],
            |session, ready| {
                if session.session_id == "unreachable" {
                    anyhow::bail!("typing into a Rex terminal timed out after 30s");
                }
                ready();
                typed
                    .lock()
                    .unwrap()
                    .push((session.session_id.clone(), began.elapsed()));
                Ok(typed_into_its_tab(session))
            },
            |session, reopened| {
                await_start(&silent, session, reopened, |_| Ok(7), bound)
                    .map(|started| started.map(drop))
            },
        );
        let typed = typed.into_inner().unwrap();
        assert_eq!(typed[0].0, "silent");
        assert_eq!(typed[1].0, "next");
        assert!(typed[1].1.checked_sub(typed[0].1).unwrap() >= bound);
        assert!(silent.times_asked() <= 2 * most_asks_within(bound));
        assert!(reopened[0].1.is_err() && reopened[0].2.is_none());
        assert!(
            reopened[1..]
                .iter()
                .all(|(_, _, started)| matches!(started, Some(Ok(()))))
        );
    }

    #[test]
    fn only_a_shell_that_read_the_restore_and_nothing_later_is_typed_into_again() {
        let began = SystemTime::now();
        let ended = began + std::time::Duration::from_secs(1);
        let typed = TypedLine {
            line: "resume".to_string(),
            tab: None,
            began,
            ended,
        };
        for (read_at, untouched) in [
            (
                began
                    .checked_sub(std::time::Duration::from_millis(1))
                    .unwrap(),
                false,
            ),
            (began, true),
            (ended + TYPED_LINE_WAIT, true),
            (
                ended + TYPED_LINE_WAIT + std::time::Duration::from_millis(1),
                false,
            ),
        ] {
            assert_eq!(typed.is_the_last_input(read_at), untouched);
        }
    }

    struct UnansweringTerminal;

    impl TerminalAdapter for UnansweringTerminal {
        fn open_tab(
            &self,
            _: &std::path::Path,
            _: &str,
            _: Selection,
            _: Option<&crate::adapters::TerminalTab>,
        ) -> Result<Option<String>> {
            anyhow::bail!("opening a tab timed out")
        }
        fn is_running(&self) -> bool {
            true
        }
        fn launch(&self) -> Result<()> {
            Ok(())
        }
        fn run_in_named_tab(&self, _: &str, _: &str, _: &dyn Fn()) -> Result<NamedTab> {
            anyhow::bail!("finding the Rex app timed out after 5s")
        }
    }

    #[test]
    fn a_retype_the_terminal_failed_to_answer_waits_for_the_next_pass() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        assert_eq!(
            retype_in_tab(&UnansweringTerminal, &session, "ttys001", "resume", || true),
            Retype::Retry("finding the Rex app timed out after 5s".to_string())
        );
    }

    #[test]
    fn a_retype_distinguishes_a_refusal_closed_tab_and_pending_owner() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        let ran = TabsStandIn {
            named_tab: NamedTab::Ran,
            ..TabsStandIn::default()
        };
        assert_eq!(
            retype_in_tab(&ran, &session, "ttys001", "resume", || true),
            Retype::Reopened
        );
        assert_eq!(
            retype_in_tab(&ran, &session, "ttys001", "resume", || false),
            Retype::OwnerPending
        );
        for (named_tab, expected) in [
            (NamedTab::Unavailable, Retype::Unavailable),
            (NamedTab::Closed, Retype::TabClosed),
        ] {
            let terminal = TabsStandIn {
                named_tab,
                ..TabsStandIn::default()
            };
            assert_eq!(
                retype_in_tab(&terminal, &session, "ttys001", "resume", || true),
                expected
            );
        }
    }

    #[test]
    fn an_unconfirmed_witnessed_restore_keeps_a_manual_recovery_record() {
        let mut previous = sample(crate::tool("codex"), "probe");
        previous.pid = Some(4001);
        previous.pid_started_at = Some("Thu Dec 10 09:00:00 2026".to_string());
        previous.mark_recoverable();
        previous.crashed_by = Some(libc::SIGKILL);
        for unloading_first in [false, true] {
            let mut record = previous.clone();
            let _ = crate::continuation::take_restore_prompt(&mut record);
            assert!(record.restore_prompt_taken);
            if unloading_first {
                record.mark_ending();
                assert_eq!(record.state, SessionState::Ending);
            }
            assert!(keep_unconfirmed_restore(&mut record, &previous));
            assert_eq!(record.state, SessionState::Recoverable);
            assert!(!record.restore_pending);
            assert_eq!(record.crashed_by, Some(libc::SIGKILL));
            assert!(record.restore_prompt_taken);
            assert_eq!(record.dead_at, previous.dead_at);
            record.mark_ending();
            assert_eq!(record.state, SessionState::Recoverable);
            assert!(!ending_settled(
                &record,
                jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24)
            ));
        }
    }

    #[test]
    fn an_old_refusal_cannot_change_a_newer_live_owner_or_clean_end() {
        let mut previous = sample(crate::tool("codex"), "probe");
        previous.pid = Some(4001);
        previous.pid_started_at = Some("Thu Dec 10 09:00:00 2026".to_string());
        previous.mark_recoverable();
        previous.crashed_by = Some(libc::SIGKILL);
        let mut new_owner = previous.clone();
        new_owner.pid = Some(4002);
        new_owner.pid_started_at = Some("Thu Dec 10 09:01:00 2026".to_string());
        new_owner.mark_active();
        let untouched = new_owner.clone();
        assert!(!keep_unconfirmed_restore(&mut new_owner, &previous));
        assert_eq!(new_owner, untouched);
        let mut clean_end = previous.clone();
        clean_end.mark_active();
        clean_end.mark_ending();
        let untouched = clean_end.clone();
        assert!(!keep_unconfirmed_restore(&mut clean_end, &previous));
        assert_eq!(clean_end, untouched);
    }

    #[test]
    fn a_restore_consumes_its_prompt_before_the_replacement_is_owned_without_ending_the_old_record()
    {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let mut interrupted = sample(crate::tool("codex"), &unique_sleep_seconds(4));
        interrupted.pid = Some(i32::MAX);
        interrupted.pid_started_at = Some("Wed Jan 1 00:00:00 2020".into());
        interrupted.mark_recoverable();
        interrupted.crashed_by = Some(libc::SIGKILL);
        sessions::register(&path, interrupted.clone()).unwrap();
        let line = restore_line(&path, &interrupted.session_id).unwrap();
        assert!(line.contains("codex resume"));
        let taken = sessions::read_sessions(&path).unwrap().remove(0);
        assert_eq!(taken.state, SessionState::Recoverable);
        assert_eq!(taken.pid, interrupted.pid);
        assert_eq!(taken.pid_started_at, interrupted.pid_started_at);
        assert_eq!(taken.crashed_by, Some(libc::SIGKILL));
        assert!(taken.restore_prompt_taken);
        crate::commands::deregister::end_owned_record(
            &path,
            &folder.path().join("last.json"),
            &taken,
            false,
        )
        .unwrap();
        let replacement = parked_codex(&folder, &interrupted.session_id);
        wait_for_restore_owner(&path, &interrupted.session_id, None).unwrap();
        let owned = sessions::read_sessions(&path).unwrap().remove(0);
        assert_eq!(owned.state, SessionState::Active);
        assert_eq!(owned.pid, Some(i32::try_from(replacement.0.id()).unwrap()));
        assert_eq!(owned.crashed_by, None);
        assert!(!owned.restore_prompt_taken);
        assert!(!folder.path().join("last.json").exists());
    }

    #[test]
    fn a_wait_that_is_over_still_looks_for_the_restored_process_before_giving_up() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let mut interrupted = sample(crate::tool("codex"), &unique_sleep_seconds(5));
        interrupted.mark_recoverable();
        sessions::register(&path, interrupted.clone()).unwrap();
        let wait = || {
            wait_for_restore_owner_within(
                std::time::Duration::ZERO,
                &path,
                &interrupted.session_id,
                None,
            )
        };
        assert!(wait().is_err());
        let replacement = parked_codex(&folder, &interrupted.session_id);
        assert_eq!(wait().unwrap(), i32::try_from(replacement.0.id()).unwrap());
    }

    #[test]
    fn only_a_witnessed_dead_ending_is_kept_for_manual_recovery() {
        let processes = ProcessSnapshot::capture().unwrap();
        let mut ending = sample(crate::tool("codex"), "ended");
        ending.pid = Some(i32::MAX);
        ending.pid_started_at = Some("Wed Jan 1 00:00:00 2020".into());
        ending.mark_recoverable();
        ending.crashed_by = Some(libc::SIGKILL);
        let _ = crate::continuation::take_restore_prompt(&mut ending);
        ending.mark_ending();
        let witnessed = ending.clone();
        assert!(retain_witnessed_ending(&mut ending, &processes));
        assert_eq!(ending.state, SessionState::Recoverable);
        assert!(!ending.restore_pending);
        assert!(ending.restore_prompt_taken);
        assert_eq!(ending.pid_started_at, witnessed.pid_started_at);
        let mut clean = witnessed.clone();
        clean.crashed_by = None;
        assert!(!retain_witnessed_ending(&mut clean, &processes));
        assert_eq!(clean.state, SessionState::Ending);
        let mut live = witnessed;
        live.pid = Some(i32::try_from(std::process::id()).unwrap());
        live.pid_started_at = process::process_start_identity(live.pid.unwrap()).ok();
        assert!(!retain_witnessed_ending(&mut live, &processes));
        assert_eq!(live.state, SessionState::Ending);
    }

    #[test]
    fn ending_reconciliation_preserves_unknowns_and_rejects_obsolete_observations() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let last = folder.path().join("last.json");
        let mut ending = sample(crate::tool("codex"), "ending");
        ending.pid = Some(i32::try_from(std::process::id()).unwrap());
        ending.pid_started_at = process::process_start_identity(ending.pid.unwrap()).ok();
        ending.mark_ending();
        ending.ending_at = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(20));
        sessions::register(&path, ending.clone()).unwrap();
        let original = std::fs::read(&path).unwrap();
        let summary =
            settle_endings_at(&path, &last, |_| anyhow::bail!("native lookup unavailable"))
                .unwrap();
        assert_eq!(summary.unresolved.len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(!last.exists());
        settle_endings_at(&path, &last, |_| Ok(true)).unwrap();
        assert_eq!(
            sessions::read_sessions(&path).unwrap()[0].state,
            SessionState::Active
        );
        sessions::register(&path, ending.clone()).unwrap();
        settle_endings_at(&path, &last, |_| {
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path.with_extension("lock"))?;
            lock.try_lock_exclusive()
                .expect("native observation ran under the registry lock");
            fs2::FileExt::unlock(&lock)?;
            let mut newer = ending.clone();
            newer.tool = crate::tool("muse");
            newer.source = Some("new-owner".into());
            sessions::register(&path, newer)?;
            Ok(true)
        })
        .unwrap();
        let newer = sessions::read_sessions(&path).unwrap().remove(0);
        assert_eq!(newer.tool, crate::tool("muse"));
        assert_eq!(newer.state, SessionState::Ending);
        assert_eq!(newer.source.as_deref(), Some("new-owner"));
        assert!(!last.exists());
    }

    #[test]
    fn native_provider_rejections_and_ambiguity_cannot_retire_a_live_ending() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let last = folder.path().join("last.json");
        let mut ending = sample(crate::tool("codex"), "ending");
        ending.pid = Some(i32::try_from(std::process::id()).unwrap());
        ending.pid_started_at = process::process_start_identity(ending.pid.unwrap()).ok();
        ending.mark_ending();
        ending.ending_at = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(20));
        let direct = serde_json::json!({"thread":{"id":"ending","canAcceptDirectInput":true}});
        let connected = serde_json::json!({"data":[{"name":"codex_tui","httpOrigin":"http://127.0.0.1:61224"}]});
        let rejection = serde_json::json!({"code":-32603,"message":"native observation temporarily unavailable"});
        for (read, statuses, listener) in [
            (Err(rejection.clone()), Ok(connected.clone()), Some(1)),
            (Ok(direct.clone()), Err(rejection), Some(1)),
            (
                Ok(direct.clone()),
                Ok(serde_json::json!({"data":[]})),
                Some(1),
            ),
            (
                Ok(direct.clone()),
                Ok(serde_json::json!({"data":[
                    {"name":"codex_tui","httpOrigin":"http://127.0.0.1:61224"},
                    {"name":"codex_tui","httpOrigin":"http://127.0.0.1:61225"}
                ]})),
                Some(1),
            ),
            (Ok(direct.clone()), Ok(connected.clone()), None),
            (Ok(direct.clone()), Ok(connected), Some(i32::MAX)),
            (
                Ok(serde_json::json!({"thread":{"id":"another","canAcceptDirectInput":true}})),
                Ok(serde_json::json!({"data":[]})),
                Some(1),
            ),
            (
                Ok(serde_json::json!({"thread":{"id":"ending","source":"exec"}})),
                Ok(serde_json::json!({"data":[]})),
                Some(1),
            ),
        ] {
            sessions::register(&path, ending.clone()).unwrap();
            let before = std::fs::read(&path).unwrap();
            let summary = settle_endings_at(&path, &last, |record| {
                crate::codex_server::client_evidence(
                    &record.session_id,
                    read.clone(),
                    || Ok(statuses.clone()),
                    |_| listener.context("native listener missing or ambiguous"),
                )
                .and_then(|client| ending_client_matches(record, client.map(|(pid, _)| pid)))
            })
            .unwrap();
            assert_eq!(summary.retired, 0);
            assert_eq!(summary.unresolved.len(), 1);
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(!last.exists());
        }
        let summary = settle_endings_at(&path, &last, |record| {
            crate::codex_server::client_evidence(
                &record.session_id,
                Ok(direct.clone()),
                || Ok(Ok(serde_json::json!({"data":[{"name":"codex_tui","httpOrigin":"http://127.0.0.1:61224"}]}))),
                |_| Ok(record.pid.unwrap()),
            ).and_then(|client| ending_client_matches(record, client.map(|(pid, _)| pid)))
        }).unwrap();
        assert_eq!(summary.retired, 0);
        assert_eq!(
            sessions::read_sessions(&path).unwrap()[0].state,
            SessionState::Active
        );
        assert!(!last.exists());
        sessions::register(&path, ending.clone()).unwrap();
        let summary = settle_endings_at(&path, &last, |record| {
            crate::codex_server::client_evidence(
                &record.session_id,
                Ok(serde_json::json!({"thread":{"id":"ending","canAcceptDirectInput":false}})),
                || panic!("a proven non-direct thread must not request MCP status"),
                |_| panic!("a proven non-direct thread must not inspect a listener"),
            )
            .and_then(|client| ending_client_matches(record, client.map(|(pid, _)| pid)))
        })
        .unwrap();
        assert_eq!(summary.retired, 1);
        assert_eq!(
            sessions::read_sessions(&path).unwrap(),
            Vec::<SessionRecord>::new()
        );
    }

    #[test]
    fn a_live_identity_read_error_is_unknown_through_the_ending_consumer() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let last = folder.path().join("last.json");
        let mut ending = sample(crate::tool("codex"), "identity-read-error");
        ending.pid = Some(i32::try_from(std::process::id()).unwrap());
        ending.pid_started_at = process::process_start_identity(ending.pid.unwrap()).ok();
        ending.mark_ending();
        ending.ending_at = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(20));
        sessions::register(&path, ending).unwrap();
        let before = std::fs::read(&path).unwrap();
        let summary = settle_endings_at(&path, &last, |record| {
            let observation = process::observed_identity(
                record.pid_started_at.as_deref().unwrap(),
                Err(anyhow::anyhow!("live process identity read failed")),
            );
            ending_identity_is_current(observation)
        })
        .unwrap();
        assert_eq!(summary.unresolved.len(), 1);
        assert_eq!(summary.retired, 0);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!last.exists());
        assert!(
            !ending_identity_is_current(process::observed_identity("old", Ok("new".into())))
                .unwrap()
        );
        assert!(
            ending_identity_is_current(process::observed_identity("same", Ok("same".into())))
                .unwrap()
        );
    }

    #[test]
    #[ignore = "requires an existing throwaway Codex TUI for read-only helper timing"]
    fn native_ending_reconciliation_timing() {
        let pid = std::env::var("SESSION_GUARD_PROBE_PID")
            .unwrap()
            .parse::<i32>()
            .unwrap();
        let id = std::env::var("SESSION_GUARD_PROBE_SESSION").unwrap();
        let live_path = paths::sessions_file().unwrap();
        let original = sessions::read_sessions(&live_path).unwrap();
        let mut fixture = original
            .iter()
            .find(|record| record.session_id == id && record.pid == Some(pid))
            .unwrap()
            .clone();
        fixture.mark_ending();
        fixture.ending_at = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(20));
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sessions.json");
        let last = folder.path().join("last.json");
        let mut measurements = Vec::new();
        for pair in 0..12 {
            for native in if pair % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                sessions::register(&path, fixture.clone()).unwrap();
                let started = Instant::now();
                let summary = if native {
                    settle_endings_at(&path, &last, mounted_served_end).unwrap()
                } else {
                    settle_endings_at(&path, &last, |_| Ok(false)).unwrap()
                };
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(summary.unresolved, Vec::<String>::new());
                if native {
                    let record = sessions::read_sessions(&path).unwrap().remove(0);
                    assert_eq!(record.state, SessionState::Active);
                    assert_eq!(record.pid_started_at, fixture.pid_started_at);
                } else {
                    assert_eq!(summary.retired, 1);
                }
                measurements
                    .push(serde_json::json!({"pair":pair,"native":native,"milliseconds":elapsed}));
            }
        }
        let current = sessions::read_sessions(&live_path).unwrap();
        for before in &original {
            let after = current
                .iter()
                .find(|record| record.session_id == before.session_id)
                .unwrap();
            assert_eq!(
                (
                    after.tool,
                    after.pid,
                    &after.pid_started_at,
                    after.shell_pid,
                    &after.shell_pid_started_at,
                    &after.directory,
                    &after.transcript_path,
                    &after.terminal_tab
                ),
                (
                    before.tool,
                    before.pid,
                    &before.pid_started_at,
                    before.shell_pid,
                    &before.shell_pid_started_at,
                    &before.directory,
                    &before.transcript_path,
                    &before.terminal_tab
                )
            );
        }
        println!(
            "{}",
            serde_json::json!({"fixtureOnlyNativeEndingTiming":measurements,"actualEvent":false,"liveRegistryIdentitiesUnchanged":original.len()})
        );
    }

    fn rex_tab() -> crate::adapters::TerminalTab {
        crate::adapters::TerminalTab {
            terminal: TerminalKind::Rex,
            id: "block:1".to_string(),
            holder: None,
        }
    }

    #[test]
    fn a_crashed_terminal_launches_only_when_nothing_holds_a_launch() {
        assert!(can_launch_now(&Lockout::NotRunning));
        assert!(can_launch_now(&Lockout::Clear));
        for held in [
            Lockout::Engaged,
            Lockout::ScreenLocked,
            Lockout::Deciding,
            Lockout::Reading,
            Lockout::Unknown("no watcher".to_string()),
        ] {
            assert!(!can_launch_now(&held), "{held:?}");
        }
    }

    #[test]
    fn a_session_belongs_to_the_terminal_that_named_its_tab() {
        let mut session = sample(crate::tool("claude"), "abc");
        assert_eq!(
            terminal_of(&session, Some(TerminalKind::Ghostty)),
            Some(TerminalKind::Ghostty)
        );
        assert_eq!(terminal_of(&session, None), None);
        session.terminal_tab = Some(rex_tab());
        assert_eq!(
            terminal_of(&session, Some(TerminalKind::Ghostty)),
            Some(TerminalKind::Rex)
        );
        assert_eq!(
            terminal_executable(&session, Some(TerminalKind::Ghostty)),
            Some(TerminalKind::Rex.process_name())
        );
    }

    #[test]
    fn restores_group_by_terminal_and_keep_their_order() {
        let session = |id: &str, tab: bool| {
            let mut session = sample(crate::tool("claude"), id);
            session.terminal_tab = tab.then(rex_tab);
            session
        };
        let groups = by_terminal(
            vec![
                session("a", false),
                session("b", true),
                session("c", false),
                session("d", true),
            ],
            |session| Ok(terminal_of(session, Some(TerminalKind::Ghostty)).unwrap()),
        )
        .unwrap();
        let ids: Vec<(TerminalKind, Vec<&str>)> = groups
            .iter()
            .map(|(kind, group)| (*kind, group.iter().map(|s| s.session_id.as_str()).collect()))
            .collect();
        assert_eq!(
            ids,
            [
                (TerminalKind::Ghostty, vec!["a", "c"]),
                (TerminalKind::Rex, vec!["b", "d"]),
            ]
        );
    }

    #[test]
    fn a_recorded_tab_names_its_terminal() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        let stored = serde_json::to_value(&session).unwrap();
        assert_eq!(
            stored["terminal_tab"],
            serde_json::json!({"terminal": "rex", "id": "block:1"})
        );
        let read: SessionRecord = serde_json::from_value(stored).unwrap();
        assert_eq!(read.terminal_tab, Some(rex_tab()));
    }

    #[test]
    fn a_restore_goes_into_the_tab_the_terminal_brought_back() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        let terminal = TabsStandIn {
            named_tab: NamedTab::Ran,
            ..TabsStandIn::default()
        };
        assert_eq!(
            open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap(),
            Reopened::InATab(Some("block:1".to_string()))
        );
        assert_eq!(*terminal.asked.borrow(), ["block:1"]);
    }

    #[test]
    fn a_restore_pass_returns_the_focus_it_found_once_after_its_last_tab() {
        let terminal = TabsStandIn::default();
        let session = sample(crate::tool("claude"), "abc");
        let mut focus = FocusReturn::default();
        for _ in 0..2 {
            focus.note(&terminal);
            open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap();
        }
        focus.give_back(&terminal).unwrap();
        assert_eq!(
            *terminal.asked.borrow(),
            [
                "note focus",
                "new tab",
                "new tab",
                "return focus to com.example.train"
            ]
        );
    }

    #[test]
    fn a_restore_pass_that_opened_nothing_leaves_the_focus_alone() {
        let terminal = TabsStandIn::default();
        FocusReturn::default().give_back(&terminal).unwrap();
        assert!(terminal.asked.borrow().is_empty());
    }

    #[test]
    fn a_restore_whose_tab_was_closed_opens_nothing() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        let terminal = TabsStandIn {
            named_tab: NamedTab::Closed,
            ..TabsStandIn::default()
        };
        assert_eq!(
            open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap(),
            Reopened::TabClosed
        );
        assert_eq!(*terminal.asked.borrow(), ["block:1"]);
    }

    #[test]
    fn a_running_session_from_an_older_build_gains_its_start_folder() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.pid = Some(i32::try_from(std::process::id()).unwrap());
        backfill_registration(&mut session);
        assert_eq!(session.launched_in, std::env::current_dir().ok());

        session.launched_in = Some(PathBuf::from("/kept"));
        backfill_registration(&mut session);
        assert_eq!(session.launched_in, Some(PathBuf::from("/kept")));
    }

    #[test]
    fn a_tab_missing_after_a_reboot_reopens_beside_where_it_was() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        session.tab_ended_by_reboot = true;
        let terminal = TabsStandIn {
            named_tab: NamedTab::Closed,
            ..TabsStandIn::default()
        };
        assert_eq!(
            open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap(),
            Reopened::InATab(Some("block:opened".to_string()))
        );
        assert_eq!(
            *terminal.asked.borrow(),
            ["block:1", "new tab beside block:1"]
        );
    }

    #[test]
    fn a_restore_reopens_where_the_session_was_last_started_while_that_folder_exists() {
        let folders = tempfile::tempdir().unwrap();
        let resumed_in = folders.path().join("agents").join("app");
        std::fs::create_dir_all(&resumed_in).unwrap();
        let mut session = sample(crate::tool("claude"), "abc");
        session.launched_in = Some(resumed_in.clone());
        assert_eq!(launch_directory(&session), Some(resumed_in));

        session.launched_in = Some(folders.path().join("moved-away"));
        assert_eq!(launch_directory(&session), None);
    }

    #[test]
    fn a_restore_opens_a_new_tab_beside_its_own_when_busy_or_alone_when_never_named() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        let terminal = TabsStandIn::default();
        open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap();
        assert_eq!(
            *terminal.asked.borrow(),
            ["block:1", "new tab beside block:1"]
        );

        session.terminal_tab = None;
        let terminal = TabsStandIn::default();
        open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap();
        assert_eq!(*terminal.asked.borrow(), ["new tab"]);
    }

    #[test]
    fn resume_commands_match_each_tool() {
        assert_eq!(
            resume_command(&sample(crate::tool("claude"), "abc")),
            "claude --resume 'abc'"
        );
        assert_eq!(
            resume_command(&sample(crate::tool("codex"), "def")),
            "codex resume 'def'"
        );
        assert_eq!(
            resume_command(&sample(crate::tool("grok"), "ghi")),
            "grok --resume 'ghi'"
        );
        assert_eq!(
            resume_command(&sample(crate::tool("opencode"), "ses_abc")),
            "opencode --session 'ses_abc'"
        );
    }

    #[test]
    fn tool_liveness_requires_matching_start_identity() {
        let pid = std::process::id() as i32;
        let processes = ProcessSnapshot::capture().unwrap();
        let mut session = sample(crate::tool("claude"), "abc");
        session.pid = Some(pid);

        // Same PID number, different process start time: a recycled PID.
        session.pid_started_at = Some("Wed Jan 1 00:00:00 2020".to_string());
        assert!(!session_tool_is_alive(&session, &processes));
        assert!(!session_is_alive(&session, &processes));

        session.pid_started_at = process::process_start_identity(pid).ok();
        assert!(session.pid_started_at.is_some());
        assert!(session_tool_is_alive(&session, &processes));
    }

    #[test]
    fn shell_liveness_requires_matching_start_identity() {
        let pid = std::process::id() as i32;
        let processes = ProcessSnapshot::capture().unwrap();
        let mut session = sample(crate::tool("claude"), "abc");
        session.shell_pid = Some(pid);

        session.shell_pid_started_at = Some("Wed Jan 1 00:00:00 2020".to_string());
        assert!(!session_shell_is_alive(&session, &processes));

        session.shell_pid_started_at = process::process_start_identity(pid).ok();
        assert!(session_shell_is_alive(&session, &processes));
    }

    #[test]
    fn a_reboot_is_distinct_from_a_daemon_restart() {
        let heartbeat = DaemonHeartbeat {
            timestamp: Timestamp::now(),
            boot_id: Some("previous-boot".to_string()),
            reader: None,
        };
        assert!(heartbeat.boot_changed(Some("new-boot")));
        assert!(!heartbeat.boot_changed(Some("previous-boot")));
        assert!(!heartbeat.boot_changed(None));
        let legacy = DaemonHeartbeat {
            timestamp: Timestamp::now(),
            boot_id: None,
            reader: None,
        };
        assert!(!legacy.boot_changed(Some("new-boot")));
    }

    #[test]
    fn retained_timestamp_heartbeat_reads_preserve_raw_state_and_distinguish_missing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon-heartbeat");
        assert!(read_daemon_heartbeat_at(&path).unwrap().is_none());
        for raw in [
            "2026-12-10T12:34:56.123456Z",
            "2016-12-31T23:59:60Z",
            r#"{"timestamp":"2026-12-10T12:34:56.123456Z","boot_id":"old-boot","reader":null}"#,
            r#"{"timestamp":"2016-12-31T23:59:60Z","boot_id":"old-boot","reader":null}"#,
        ] {
            fs::write(&path, raw).unwrap();
            let loaded = read_daemon_heartbeat_at(&path);
            assert!(!matches!(loaded, Ok(None)));
            if let Ok(Some(heartbeat)) = loaded {
                let expected = if raw.starts_with('{') {
                    serde_json::from_str::<serde_json::Value>(raw).unwrap()["timestamp"].clone()
                } else {
                    serde_json::json!(raw)
                };
                assert_eq!(
                    serde_json::to_value(heartbeat).unwrap()["timestamp"],
                    expected
                );
            }
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        }
        for raw in [
            "unsupported-time",
            r#"{"timestamp":"unsupported-time","boot_id":"old-boot","reader":null}"#,
            r#"{"timestamp":"2026-12-10T12:34:56Z","reader":{"pid":"wrong-type"}}"#,
        ] {
            fs::write(&path, raw).unwrap();
            assert!(read_daemon_heartbeat_at(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(read_daemon_heartbeat_at(&path).is_err());
    }

    #[test]
    fn reader_identity_publication_preserves_an_unsupported_retained_heartbeat() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon-heartbeat");
        let raw = br#"{"timestamp":"unsupported-time","boot_id":"old-boot","reader":null}"#;
        fs::write(&path, raw).unwrap();
        assert!(publish_reader_identity(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        let valid =
            r#"{"timestamp":"2026-12-10T12:34:56.123456789Z","boot_id":"old-boot","reader":null}"#;
        fs::write(&path, valid).unwrap();
        let before = read_daemon_heartbeat_at(&path).unwrap().unwrap();
        publish_reader_identity(&path).unwrap();
        let after = read_daemon_heartbeat_at(&path).unwrap().unwrap();
        assert_eq!(after.timestamp, before.timestamp);
        assert_eq!(after.boot_id, before.boot_id);
        assert_eq!(
            after.reader.unwrap().pid,
            i32::try_from(std::process::id()).unwrap()
        );
    }

    #[test]
    fn a_new_heartbeat_replaces_the_old_file_rather_than_emptying_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon-heartbeat");
        let valid = r#"{"timestamp":"2026-12-10T12:34:56Z","boot_id":"old-boot","reader":null}"#;
        fs::write(&path, valid).unwrap();
        let being_read = fs::File::open(&path).unwrap();
        publish_reader_identity(&path).unwrap();
        assert_eq!(std::io::read_to_string(being_read).unwrap(), valid);
        assert!(
            read_daemon_heartbeat_at(&path)
                .unwrap()
                .unwrap()
                .reader
                .is_some()
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn reader_readiness_rejects_the_previous_process_and_unsupported_or_stale_identity() {
        let mut reader = ReaderIdentity::current().unwrap();
        assert!(reader.is_ready(Some(reader.pid), &[]));
        assert!(!reader.is_ready(Some(reader.pid), &[(reader.pid, reader.started_at.clone())]));
        assert!(!reader.is_ready(None, &[]));
        let executable = reader.executable.take();
        assert!(!reader.is_ready(Some(reader.pid), &[]));
        reader.executable = Some((0, 0, 0, 0));
        assert!(!reader.is_ready(Some(reader.pid), &[]));
        reader.executable = executable;
        reader.harnesses.pop();
        assert!(!reader.is_ready(Some(reader.pid), &[]));
        reader.harnesses = Tool::all().map(|tool| tool.spec().id.to_string()).collect();
        reader.started_at = "Wed Jan 1 00:00:00 2020".to_string();
        assert!(!reader.is_ready(Some(reader.pid), &[]));
        let old: DaemonHeartbeat = serde_json::from_value(serde_json::json!({
            "timestamp": Timestamp::now(), "boot_id": "current-boot"
        }))
        .unwrap();
        assert!(old.reader.is_none());
    }

    fn own_executable() -> String {
        std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase()
    }

    fn ended_session(shell_pid: i32, shell_started_at: &str) -> SessionRecord {
        let mut session = sample(crate::tool("claude"), "abc");
        session.pid = Some(i32::MAX);
        session.pid_started_at = Some("Wed Jan 1 00:00:00 2020".to_string());
        session.shell_pid = Some(shell_pid);
        session.shell_pid_started_at = Some(shell_started_at.to_string());
        session.mark_ending();
        session
    }

    #[test]
    fn ending_verdict_retires_an_in_tab_end() {
        let pid = std::process::id() as i32;
        let processes = ProcessSnapshot::capture().unwrap();
        let session = ended_session(pid, &process::process_start_identity(pid).unwrap());
        assert_eq!(
            ending_verdict(&session, &processes, None),
            EndingVerdict::Retire
        );
    }

    #[test]
    fn ending_verdict_retires_a_tab_closed_under_a_living_terminal() {
        // The test binary stands in for the terminal: it predates a shell
        // "started" in 2100, so it owned that tab and is still up.
        let processes = ProcessSnapshot::capture().unwrap();
        let session = ended_session(i32::MAX, "Fri Jan 1 00:00:00 2100");
        assert_eq!(
            ending_verdict(&session, &processes, Some(&own_executable())),
            EndingVerdict::Retire
        );
    }

    #[test]
    fn ending_verdict_keeps_a_tab_whose_terminal_went_down() {
        let processes = ProcessSnapshot::capture().unwrap();
        let session = ended_session(i32::MAX, "Fri Jan 1 00:00:00 2100");
        assert_eq!(
            ending_verdict(&session, &processes, Some("no-such-terminal-xyz")),
            EndingVerdict::Recoverable
        );
        assert_eq!(
            ending_verdict(&session, &processes, None),
            EndingVerdict::Recoverable
        );
    }

    #[test]
    fn ending_verdict_ignores_a_terminal_relaunched_after_the_shell() {
        // Ghostty quit at 11:20:51 and was back by 11:21:14; the new instance
        // started after every dead shell and must not claim their tabs.
        let processes = ProcessSnapshot::capture().unwrap();
        let session = ended_session(i32::MAX, "Wed Jan 1 00:00:00 2020");
        assert_eq!(
            ending_verdict(&session, &processes, Some(&own_executable())),
            EndingVerdict::Recoverable
        );
    }

    #[test]
    fn a_tab_closed_under_a_running_terminal_stops_waiting_for_a_relaunch() {
        let processes = ProcessSnapshot::capture().unwrap();
        let terminal = own_executable();
        let mut session = ended_session(i32::MAX, "Fri Jan 1 00:00:00 2100");
        session.mark_recoverable();
        let died = session.dead_at.unwrap();
        let settled = died + jiff::SignedDuration::from_secs(SESSION_END_GRACE_SECS);
        assert!(!closed_under_running_terminal(
            &session,
            &processes,
            Some(&terminal),
            died
        ));
        assert!(closed_under_running_terminal(
            &session,
            &processes,
            Some(&terminal),
            settled
        ));
        assert!(!closed_under_running_terminal(
            &session,
            &processes,
            Some("no-such-terminal-xyz"),
            settled
        ));
        let mut relaunched = ended_session(i32::MAX, "Wed Jan 1 00:00:00 2020");
        relaunched.mark_recoverable();
        assert!(!closed_under_running_terminal(
            &relaunched,
            &processes,
            Some(&terminal),
            settled
        ));
        let pid = std::process::id() as i32;
        let mut crashed = ended_session(pid, &process::process_start_identity(pid).unwrap());
        crashed.mark_recoverable();
        assert!(!closed_under_running_terminal(
            &crashed,
            &processes,
            Some(&terminal),
            settled
        ));
    }

    #[test]
    fn a_tab_that_went_after_its_tool_crashed_is_reopened_rather_than_released() {
        let processes = ProcessSnapshot::capture().unwrap();
        let terminal = own_executable();
        let mut closed = ended_session(i32::MAX, "Fri Jan 1 00:00:00 2100");
        closed.mark_recoverable();
        let settled =
            closed.dead_at.unwrap() + jiff::SignedDuration::from_secs(SESSION_END_GRACE_SECS);
        assert!(closed_under_running_terminal(
            &closed,
            &processes,
            Some(&terminal),
            settled
        ));
        assert!(!crashed_out_of_its_tab(
            &closed,
            &processes,
            Some(&terminal)
        ));

        let mut crashed = closed.clone();
        crashed.crashed_by = Some(libc::SIGKILL);
        assert!(!closed_under_running_terminal(
            &crashed,
            &processes,
            Some(&terminal),
            settled
        ));
        assert!(crashed_out_of_its_tab(
            &crashed,
            &processes,
            Some(&terminal)
        ));
        assert!(!crashed_out_of_its_tab(
            &crashed,
            &processes,
            Some("no-such-terminal-xyz")
        ));
        crashed.held_for_lockout = true;
        assert!(!crashed_out_of_its_tab(
            &crashed,
            &processes,
            Some(&terminal)
        ));
    }

    #[test]
    fn a_tab_missing_after_its_tool_crashed_reopens_beside_where_it_was() {
        let mut session = sample(crate::tool("claude"), "abc");
        session.terminal_tab = Some(rex_tab());
        session.crashed_by = Some(libc::SIGKILL);
        let terminal = TabsStandIn {
            named_tab: NamedTab::Closed,
            ..TabsStandIn::default()
        };
        assert_eq!(
            open_restored_tab(&terminal, &session, "resume", &|| ()).unwrap(),
            Reopened::InATab(Some("block:opened".to_string()))
        );
    }

    #[test]
    fn only_a_tool_that_always_ends_its_record_counts_as_crashed_in_its_tab() {
        let processes = ProcessSnapshot::capture().unwrap();
        let pid = std::process::id() as i32;
        let shell_started = process::process_start_identity(pid).unwrap();
        let crashed = |tool: Tool| {
            let mut session = ended_session(pid, &shell_started);
            session.tool = tool;
            session.mark_recoverable();
            session
        };
        let settled = |session: &SessionRecord| {
            session.dead_at.unwrap() + jiff::SignedDuration::from_secs(SESSION_END_GRACE_SECS)
        };
        let claude = crashed(crate::tool("claude"));
        assert!(crashed_in_living_tab(&claude, &processes, settled(&claude)));
        assert!(!crashed_in_living_tab(
            &claude,
            &processes,
            claude.dead_at.unwrap()
        ));
        let mut served = crashed(crate::tool("codex"));
        served.server_pid = Some(pid);
        assert!(!crashed_in_living_tab(
            &served,
            &processes,
            settled(&served)
        ));
        let editor = crashed(Tool::editor());
        assert!(!crashed_in_living_tab(
            &editor,
            &processes,
            settled(&editor)
        ));
        served.crashed_by = Some(libc::SIGKILL);
        assert!(crashed_in_living_tab(&served, &processes, settled(&served)));
        let mut closed = crashed(crate::tool("claude"));
        closed.shell_pid = Some(i32::MAX);
        assert!(!crashed_in_living_tab(
            &closed,
            &processes,
            settled(&closed)
        ));
    }

    #[test]
    fn ending_settles_only_after_the_grace_period() {
        let mut session = sample(crate::tool("claude"), "abc");
        assert!(!ending_settled(&session, Timestamp::now()));
        session.mark_ending();
        let ending_at = session.ending_at.unwrap();
        assert!(!ending_settled(
            &session,
            ending_at + Duration::from_secs(SESSION_END_GRACE_SECS - 1)
        ));
        assert!(ending_settled(
            &session,
            ending_at + Duration::from_secs(SESSION_END_GRACE_SECS)
        ));
    }

    fn instances(starts: &[jiff::Timestamp]) -> BTreeSet<jiff::Timestamp> {
        starts.iter().copied().collect()
    }

    #[test]
    fn rex_restart_while_a_client_survives() {
        let snapshot = |pid, second| {
            ProcessSnapshot::from_listing(
                &format!(
                    "1 Wed Jul 2 09:00:00 2025 S ?? /Rex.app/Contents/MacOS/Rex\n\
                          2 Wed Jul 2 09:00:02 2025 S ?? /old/Rex Server.app/Contents/MacOS/rex\n\
                          {pid} Wed Jul 2 09:00:0{second} 2025 S ?? /v{pid}/Rex Server.app/Contents/MacOS/rex"
                ),
                |id| {
                    Some(
                        if id == 2 {
                            ["rex", "forward", "new"]
                        } else {
                            ["rex", "server", "run"]
                        }
                        .map(String::from)
                        .to_vec(),
                    )
                },
            )
        };
        let rex = TerminalKind::Rex.usual_process_name();
        let mut watch = TerminalWatch::default();
        let before = snapshot(3, 1);
        let after = snapshot(4, 4);
        let now = "2025-07-02T09:00:04Z".parse().unwrap();
        assert_eq!(
            watch.relaunched(&before.instance_starts(rex), now, true),
            None
        );
        assert_eq!(
            watch.relaunched(&after.instance_starts(rex), now, true),
            Some(now)
        );
        assert_eq!(after.instance_pid(rex), Some(4));
        assert!(!after.instance_running_since(rex, Some("Wed Jul 2 09:00:03 2025")));
        assert_eq!(
            watch.relaunched(&after.instance_starts(rex), now, true),
            None
        );
    }

    #[test]
    fn terminal_watch_does_not_treat_an_existing_survivor_as_a_relaunch() {
        let now = Timestamp::now();
        let old = now - Duration::from_hours(2);
        let survivor = now - Duration::from_hours(1);
        let mut watch = TerminalWatch::default();
        assert_eq!(
            watch.relaunched(&instances(&[old, survivor]), now, false),
            None
        );
        assert_eq!(
            watch.relaunched(&instances(&[survivor]), now + Duration::from_secs(5), false),
            None
        );
    }

    #[test]
    fn terminal_watch_does_not_treat_a_missing_snapshot_as_a_relaunch() {
        let now = Timestamp::now();
        let old = now - Duration::from_hours(2);
        let mut watch = TerminalWatch::default();
        assert_eq!(watch.relaunched(&instances(&[old]), now, false), None);
        assert_eq!(
            watch.relaunched(&instances(&[]), now + Duration::from_secs(5), false),
            None
        );
        assert_eq!(
            watch.relaunched(&instances(&[old]), now + Duration::from_secs(10), false),
            None
        );
    }

    #[test]
    fn terminal_watch_reports_a_relaunch_once_the_new_instance_can_be_scripted() {
        let now = Timestamp::now();
        let old = now - Duration::from_hours(2);
        let fresh = now + Duration::from_secs(1);
        let mut watch = TerminalWatch::default();

        assert_eq!(watch.relaunched(&instances(&[old]), now, false), None);
        assert_eq!(watch.relaunched(&instances(&[old]), now, false), None);
        assert_eq!(watch.relaunched(&instances(&[fresh]), fresh, false), None);
        let settled_at = fresh + Duration::from_secs(TERMINAL_RELAUNCH_SETTLE_SECS);
        assert_eq!(
            watch.relaunched(&instances(&[fresh]), settled_at, false),
            Some(fresh)
        );
        assert_eq!(
            watch.relaunched(&instances(&[fresh]), settled_at, false),
            None
        );
    }

    #[test]
    fn terminal_watch_treats_none_then_some_as_a_relaunch() {
        let now = Timestamp::now();
        let back = now + Duration::from_secs(1);
        let mut watch = TerminalWatch::default();

        assert_eq!(
            watch.relaunched(&instances(&[back - Duration::from_hours(1)]), now, false),
            None
        );
        assert_eq!(watch.relaunched(&instances(&[]), now, false), None);
        assert_eq!(watch.relaunched(&instances(&[]), now, false), None);
        assert_eq!(
            watch.relaunched(&instances(&[back]), back + Duration::from_secs(5), false),
            Some(back)
        );
    }

    #[test]
    fn terminal_watch_ignores_a_daemon_that_starts_with_no_terminal() {
        let now = Timestamp::now();
        let mut watch = TerminalWatch::default();
        assert_eq!(watch.relaunched(&instances(&[]), now, false), None);
        assert_eq!(
            watch.relaunched(&instances(&[now]), now + Duration::from_secs(5), false),
            Some(now)
        );
    }

    #[test]
    fn terminal_watch_reports_a_relaunch_it_last_checked_for_after_the_launch() {
        // 2026-09-25: Ghostty came back at :48.0, and the previous check read
        // the clock at :49 after a slow registry pass on a snapshot from :47.
        let launched = Timestamp::now();
        let old = launched - Duration::from_hours(2);
        let mut watch = TerminalWatch::default();
        assert_eq!(
            watch.relaunched(
                &instances(&[old]),
                launched - Duration::from_secs(10),
                false
            ),
            None
        );
        assert_eq!(
            watch.relaunched(&instances(&[]), launched + Duration::from_secs(1), false),
            None
        );
        assert_eq!(
            watch.relaunched(
                &instances(&[launched]),
                launched + Duration::from_secs(6),
                false
            ),
            Some(launched)
        );
    }

    #[test]
    fn a_tab_offered_by_a_new_instance_brings_its_relaunch_forward() {
        let now = Timestamp::now();
        let old = now - Duration::from_hours(2);
        let launched = now - Duration::from_secs(1);
        let mut watch = TerminalWatch::default();
        assert_eq!(watch.relaunched(&instances(&[old]), old, true), None);
        assert_eq!(
            watch.relaunched(&instances(&[launched]), now, true),
            Some(launched)
        );
        assert_eq!(watch.relaunched(&instances(&[launched]), now, true), None);
    }

    fn identity(time: jiff::Timestamp) -> String {
        time.strftime("%a %b %d %H:%M:%S %Y").to_string()
    }

    #[test]
    fn a_returned_terminal_restores_previous_tabs_that_die_after_it_returns() {
        let processes = ProcessSnapshot::capture().unwrap();
        let owner = i32::try_from(std::process::id()).unwrap();
        let old_tab_started = process::process_start_identity(owner).unwrap();
        let returned_at =
            process::parse_identity(&old_tab_started).unwrap() + Duration::from_secs(1);
        let mut watch = TerminalWatch {
            current: Some(returned_at),
            returned: Some(ReturnedTerminal {
                started_at: returned_at,
                attempted: HashSet::new(),
            }),
            ..TerminalWatch::default()
        };
        let mut victim = ended_session(owner, &old_tab_started);
        assert!(!watch.unattempted_victims(std::slice::from_ref(&victim), &processes));
        victim.shell_pid = Some(i32::MAX);
        let mut opened_by_the_new_instance =
            ended_session(i32::MAX, &identity(returned_at + Duration::from_secs(30)));
        opened_by_the_new_instance.session_id = "new-tab".to_string();
        opened_by_the_new_instance.mark_recoverable();
        assert!(!watch.unattempted_victims(
            std::slice::from_ref(&opened_by_the_new_instance),
            &processes
        ));
        assert!(
            watch.unattempted_victims(&[victim.clone(), opened_by_the_new_instance], &processes)
        );
        assert!(!watch.unattempted_victims(&[victim], &processes));
    }

    #[test]
    fn ending_verdict_keeps_a_tab_whose_shell_outlives_its_crashed_terminal() {
        let pid = std::process::id() as i32;
        let processes = ProcessSnapshot::capture().unwrap();
        let session = ended_session(pid, &process::process_start_identity(pid).unwrap());
        assert_eq!(
            ending_verdict(&session, &processes, Some("no-such-terminal-xyz")),
            EndingVerdict::Recoverable
        );
    }

    #[test]
    fn restore_summary_names_editors_only_when_it_restored_some() {
        let mut summary = RestoreSummary::default();
        assert!(!summary.message().contains("editor"));
        summary.record_restore(Tool::editor());
        assert!(summary.message().contains(", 1 editor)"));
        summary.record_restore(Tool::editor());
        assert!(summary.message().contains(", 2 editors)"));
    }

    #[test]
    fn restore_summary_message_lists_counts() {
        let mut restored = BTreeMap::new();
        restored.insert(crate::tool("claude"), 2);
        restored.insert(crate::tool("codex"), 1);
        restored.insert(crate::tool("grok"), 1);
        restored.insert(crate::tool("opencode"), 1);
        let summary = RestoreSummary {
            restored,
            pruned_missing_dirs: 0,
            pruned_without_conversation: 1,
            pruned_duplicates: 1,
            fallback_sessions: 0,
            retired: 2,
            failed: 0,
            errors: vec![],
            failed_names: vec![],
            held: vec![],
            held_reason: None,
            backgrounded: 0,
            held_lockout: None,
            to_type_again: vec![],
        };
        let message = summary.message();
        assert!(message.contains("Restored 5 sessions"));
        assert!(message.contains("1 OpenCode"));
        assert!(message.contains("Pruned 1 duplicate"));
        assert!(message.contains("Pruned 1 that never started a conversation."));
        assert!(message.contains("Retired 2 ended sessions"));
    }

    #[test]
    fn a_pass_says_what_it_resumed_in_the_background() {
        let summary = RestoreSummary {
            backgrounded: 2,
            held_reason: Some("ghostty is locked out by Screen Time".into()),
            ..RestoreSummary::default()
        };
        assert!(
            summary
                .message()
                .ends_with("Resumed 2 in the background: ghostty is locked out by Screen Time.")
        );
    }

    #[test]
    fn a_background_session_is_attached_by_its_short_id() {
        let background = crate::tool("claude").spec().background.as_ref().unwrap();
        assert_eq!(
            (background.attach)("5f0c2b48-865f-4829-af1b-7a248d2c2bee"),
            "claude attach 5f0c2b48"
        );
        assert!(crate::tool("codex").spec().background.is_none());
    }

    #[test]
    fn a_held_pass_does_not_read_as_a_restore() {
        let held = sample(crate::tool("claude"), "held-session");
        let summary = RestoreSummary {
            held: vec![held.clone()],
            held_reason: Some("ghostty is locked out by Screen Time".into()),
            ..RestoreSummary::default()
        };
        let message = summary.message();
        assert!(message.starts_with("Held 1 sessions: ghostty is locked out by Screen Time."));
        assert!(!message.contains("Restored"));

        let mut partly = RestoreSummary {
            held: vec![held],
            held_reason: Some("ghostty is locked out by Screen Time".into()),
            ..RestoreSummary::default()
        };
        partly.record_restore(crate::tool("claude"));
        let message = partly.message();
        assert!(message.starts_with("Restored 1 sessions"));
        assert!(message.ends_with("Held 1 sessions: ghostty is locked out by Screen Time."));
    }
}
