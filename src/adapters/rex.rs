use super::{
    NamedTab, OpenedTab, Selection, TabsOnScreen, TerminalAdapter, TerminalTab, run_capture_timeout,
};
use crate::{TerminalKind, process};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Names the block, Rex's terminal pane, in the environment of everything
/// started in it. A block keeps its id when Rex brings it back after a crash.
pub const BLOCK_VARIABLE: &str = "REX_BLOCK";

/// Names the Rex session holding a block, in the environment of everything
/// started in it. A session keeps its id when Rex brings it back after a
/// reboot, though not its blocks.
pub const SESSION_VARIABLE: &str = "REX_SESSION";

// The first command after a reboot starts the server, which brings back every
// saved session before it answers.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const FIND_APP_TIMEOUT: Duration = Duration::from_secs(5);
const PROMPT_WAIT: Duration = Duration::from_secs(5);
const PROMPT_POLL: Duration = Duration::from_millis(200);
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);
const ERASE_LINE: char = '\u{15}';

pub struct Rex;

static FOUND_IN_APP: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The `rex` command: on PATH inside Rex's own terminals, and otherwise only
/// inside the app, which `LaunchServices` finds under whatever name it has.
pub fn executable() -> Result<PathBuf> {
    if process::command_exists("rex") {
        return Ok(PathBuf::from("rex"));
    }
    remembered(&FOUND_IN_APP, find_in_app)
}

/// Asking `LaunchServices` takes an `AppleScript` call, which a swapping Mac can
/// take seconds to answer, so a process asks once and asks again only after
/// the file it was told about is gone. A failed answer is never kept.
fn remembered(
    found: &Mutex<Option<PathBuf>>,
    find: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rex) = found.as_ref().filter(|rex| rex.is_file()) {
        return Ok(rex.clone());
    }
    let rex = find()?;
    *found = Some(rex.clone());
    Ok(rex)
}

fn find_in_app() -> Result<PathBuf> {
    let bundle_id = TerminalKind::Rex.bundle_id();
    let mut osa = Command::new("osascript");
    osa.args(["-e", include_str!("rex_app_path.applescript"), bundle_id]);
    let app = run_capture_timeout(&mut osa, "finding the Rex app", FIND_APP_TIMEOUT)?;
    bundled_executable(Path::new(&app)).with_context(|| {
        format!("Rex is not installed: no `rex` in PATH and no app with bundle id {bundle_id}")
    })
}

fn bundled_executable(app: &Path) -> Option<PathBuf> {
    std::fs::read_dir(app.join("Contents/Helpers"))
        .ok()?
        .flatten()
        .map(|helper| helper.path().join("Contents/MacOS/rex"))
        .find(|candidate| candidate.is_file())
}

// A server a `rex` command starts takes session-guard as the app responsible
// for it, and macOS then asks in session-guard's name for everything run in any
// Rex tab, so no command here starts one; `launch` has the app start it.
fn rex_command(rex: &Path) -> Command {
    let mut command = Command::new(rex);
    command.arg("--autostart=false");
    // Inside a Rex terminal, a block in any other session counts as not found.
    command.env_remove(SESSION_VARIABLE);
    command
}

fn new_session_command(rex: &Path, directory: &Path) -> Command {
    let mut new = rex_command(rex);
    new.arg("new");
    new.args(folder_label(directory));
    new.arg("-c").arg(directory).arg("--json");
    new
}

// The tab beside it is busy, so someone may be using it: the new tab leaves
// the selection where it is.
fn new_tab_command(rex: &Path, session: &str, directory: &Path) -> Command {
    let mut new = rex_command(rex);
    new.args(["window", "new", "-s", session]);
    new.args(folder_label(directory));
    new.arg("-c")
        .arg(directory)
        .args(["--focus=false", "--json"]);
    new
}

// Rex takes a leading dash for a flag, and names a session or tab itself given
// no label.
fn folder_label(directory: &Path) -> Option<String> {
    let name = directory.file_name()?.to_string_lossy();
    let label = name.trim_start_matches('-');
    (!label.is_empty()).then(|| label.to_string())
}

#[derive(Deserialize)]
struct CreatedSession {
    initial_windows: Vec<CreatedWindow>,
}

#[derive(Deserialize)]
struct CreatedWindow {
    block_ids: Vec<String>,
}

fn new_session_block(reply: &str) -> Result<String> {
    let created: CreatedSession =
        serde_json::from_str(reply).context("Rex's new session reply is not readable")?;
    created
        .initial_windows
        .into_iter()
        .flat_map(|window| window.block_ids)
        .next()
        .context("Rex's new session has no terminal")
}

fn new_tab_block(reply: &str) -> Result<String> {
    let created: CreatedWindow =
        serde_json::from_str(reply).context("Rex's new tab reply is not readable")?;
    created
        .block_ids
        .into_iter()
        .next()
        .context("Rex's new tab has no terminal")
}

/// Opens a tab running `command` beside the block `beside` names, in the Rex
/// session holding that block, and returns the tab's block. A block Rex did
/// not bring back reopens in the Rex session that held it if Rex still has
/// that session, and otherwise the tab gets a Rex session of its own.
fn open_in(
    rex: &Path,
    directory: &Path,
    command: &str,
    beside: Option<&TerminalTab>,
) -> Result<String> {
    let block = match beside.map(|tab| home_for(rex, tab)).transpose()?.flatten() {
        Some(session) => new_tab_block(&run_capture_timeout(
            &mut new_tab_command(rex, &session, directory),
            "opening a Rex tab",
            COMMAND_TIMEOUT,
        )?)?,
        None => new_session_block(&run_capture_timeout(
            &mut new_session_command(rex, directory),
            "opening a Rex session",
            COMMAND_TIMEOUT,
        )?)?,
    };
    send(rex, &block, &format!("{command}\n"))?;
    Ok(block)
}

/// A server that has just started answers only once it has brought back its
/// saved sessions, so a restore that begins the moment the server process
/// appears waits for that answer rather than for a fixed settling time.
fn wait_for_server(rex: &Path) -> Result<()> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    while !server_answers(rex) {
        if Instant::now() >= deadline {
            anyhow::bail!("Rex's server did not answer");
        }
        thread::sleep(PROMPT_POLL);
    }
    Ok(())
}

fn server_answers(rex: &Path) -> bool {
    rex_command(rex)
        .args(["server", "status"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

const SERVER_JOB_PREFIX: &str = "com.superlogical.rex.server.";

/// The launchd job the Rex app runs its local server as, when there is exactly
/// one, as `gui/<uid>/<label>`.
fn server_job() -> Result<Option<String>> {
    let mut list = Command::new("launchctl");
    list.arg("list");
    let listed = run_capture_timeout(&mut list, "listing launchd jobs", COMMAND_TIMEOUT)?;
    Ok(only_server_job(&listed).map(|label| {
        let uid = unsafe { libc::getuid() };
        format!("gui/{uid}/{label}")
    }))
}

fn only_server_job(listed: &str) -> Option<&str> {
    let mut jobs = listed
        .lines()
        .filter_map(|line| line.split('\t').nth(2))
        .filter(|label| label.starts_with(SERVER_JOB_PREFIX));
    let job = jobs.next()?;
    jobs.next().is_none().then_some(job)
}

fn send(rex: &Path, block: &str, text: &str) -> Result<()> {
    let mut command = rex_command(rex);
    command.args(["send", "-b", block, text]);
    run_capture_timeout(&mut command, "typing into a Rex terminal", COMMAND_TIMEOUT).map(drop)
}

#[derive(Deserialize)]
struct BlockProcesses {
    foreground: Option<ForegroundProcess>,
}

#[derive(Deserialize)]
struct ForegroundProcess {
    pid: Option<i32>,
    argv0: Option<String>,
}

pub(crate) fn has_foreground(tab: &TerminalTab, pid: i32) -> bool {
    if tab.terminal != TerminalKind::Rex {
        return false;
    }
    let Ok(rex) = executable() else {
        return false;
    };
    let mut command = rex_command(&rex);
    command.args(["block", "call", "-b", &tab.id, "process"]);
    run_capture_timeout(&mut command, "checking Rex's foreground", COMMAND_TIMEOUT)
        .is_ok_and(|reply| foreground_matches(&reply, pid).unwrap_or(false))
}

fn foreground_matches(reply: &str, pid: i32) -> Result<bool> {
    let processes: BlockProcesses = serde_json::from_str(reply)?;
    Ok(processes
        .foreground
        .is_some_and(|foreground| foreground.pid == Some(pid)))
}

/// Rex starts each terminal's shell through `login`, which marks it a login
/// shell with a leading dash, so only that shell itself has one: anything run
/// from its prompt, a nested shell included, does not.
fn at_prompt(reply: &str) -> Result<bool> {
    Ok(login_shell_in_front(reply)?.is_some())
}

fn login_shell_in_front(reply: &str) -> Result<Option<ForegroundProcess>> {
    let processes: BlockProcesses =
        serde_json::from_str(reply).context("Rex's process reply is not readable")?;
    Ok(processes.foreground.filter(|foreground| {
        foreground
            .argv0
            .as_ref()
            .is_some_and(|argv0| argv0.starts_with('-'))
    }))
}

#[derive(Deserialize)]
struct SessionList {
    sessions: Vec<ListedSession>,
}

#[derive(Deserialize)]
struct ListedSession {
    session_id: String,
}

#[derive(Deserialize)]
struct SessionWindows {
    active_window_id: Option<String>,
    windows: Vec<ListedWindow>,
}

#[derive(Deserialize)]
struct ListedWindow {
    window_id: String,
    focused_block_id: Option<String>,
    layers: Vec<ListedLayer>,
}

#[derive(Deserialize)]
struct ListedLayer {
    blocks: Vec<ListedBlock>,
}

#[derive(Deserialize)]
struct FocusedSession {
    #[serde(rename = "sessionID")]
    session_id: String,
}

#[derive(Deserialize)]
struct ResumeRecords {
    records: Vec<ResumeRecord>,
}

#[derive(Deserialize)]
struct ResumeRecord {
    #[serde(default)]
    chosen: bool,
    #[serde(default)]
    trusted: bool,
    #[serde(default)]
    command: Vec<String>,
}

#[derive(Deserialize)]
struct BlockList {
    blocks: Vec<ListedBlock>,
}

#[derive(Deserialize)]
struct ListedBlock {
    block_id: String,
}

/// The Rex sessions the server lists. A server this starts brings back its
/// saved sessions before it answers.
fn listed_sessions(rex: &Path) -> Result<Vec<String>> {
    let mut list = rex_command(rex);
    list.args(["ls", "--json"]);
    let sessions: SessionList = serde_json::from_str(&run_capture_timeout(
        &mut list,
        "listing Rex sessions",
        COMMAND_TIMEOUT,
    )?)
    .context("Rex's session list is not readable")?;
    Ok(sessions
        .sessions
        .into_iter()
        .map(|session| session.session_id)
        .collect())
}

/// The Rex session among `sessions` holding `block`, read from the server's
/// listings so that only an answer, never a failure to get one, says a block
/// is gone.
fn holding(rex: &Path, sessions: &[String], block: &str) -> Result<Option<String>> {
    for session in sessions {
        let mut blocks = rex_command(rex);
        blocks.args(["block", "ls", "-s", session, "--json"]);
        let listed: BlockList = serde_json::from_str(&run_capture_timeout(
            &mut blocks,
            "listing a Rex session's terminals",
            COMMAND_TIMEOUT,
        )?)
        .context("Rex's terminal list is not readable")?;
        if listed.blocks.iter().any(|listed| listed.block_id == block) {
            return Ok(Some(session.clone()));
        }
    }
    Ok(None)
}

fn session_holding(rex: &Path, block: &str) -> Result<Option<String>> {
    holding(rex, &listed_sessions(rex)?, block)
}

/// Where a tab reopens: the Rex session holding its block now, or else the one
/// that held it when it was named, while Rex still has that session.
fn home_for(rex: &Path, tab: &TerminalTab) -> Result<Option<String>> {
    let sessions = listed_sessions(rex)?;
    if let Some(session) = holding(rex, &sessions, &tab.id)? {
        return Ok(Some(session));
    }
    Ok(tab
        .holder
        .clone()
        .filter(|holder| sessions.contains(holder)))
}

/// The Rex session the app shows in its front window. The app keeps it in its
/// preferences, and a session another server holds names no tab here.
fn focused_session() -> Option<String> {
    let mut osa = Command::new("osascript");
    osa.args([
        "-e",
        include_str!("rex_focused_session.applescript"),
        TerminalKind::Rex.bundle_id(),
    ]);
    let reply = run_capture_timeout(
        &mut osa,
        "asking which Rex session is in view",
        FIND_APP_TIMEOUT,
    )
    .ok()?;
    serde_json::from_str::<FocusedSession>(&reply)
        .ok()
        .map(|focused| focused.session_id)
}

fn session_windows(rex: &Path, session: &str) -> Result<SessionWindows> {
    let mut list = rex_command(rex);
    list.args(["window", "ls", "-s", session, "--json"]);
    serde_json::from_str(&run_capture_timeout(
        &mut list,
        "listing a Rex session's tabs",
        COMMAND_TIMEOUT,
    )?)
    .context("Rex's tab list is not readable")
}

pub fn tab_is_placed(tab: &TerminalTab) -> Result<bool> {
    let rex = executable()?;
    let holder = match &tab.holder {
        Some(holder) => holder.clone(),
        None => match session_holding(&rex, &tab.id)? {
            Some(holder) => holder,
            None => return Ok(false),
        },
    };
    let windows = session_windows(&rex, &holder)?;
    Ok(on_screen(&[(holder, windows)], None).shows(&tab.id))
}

/// Every block from the top of the sidebar down: the Rex sessions in their
/// order, each one's tabs in theirs. The tab in view is the selected one in
/// the session the app shows, and its focused block leads.
fn on_screen(sessions: &[(String, SessionWindows)], focused: Option<&str>) -> TabsOnScreen {
    let mut tabs = TabsOnScreen::default();
    for (session, listing) in sessions {
        for window in &listing.windows {
            let mut blocks: Vec<String> = window
                .layers
                .iter()
                .flat_map(|layer| layer.blocks.iter().map(|block| block.block_id.clone()))
                .collect();
            if let Some(focused_block) = &window.focused_block_id
                && let Some(index) = blocks.iter().position(|block| block == focused_block)
            {
                let block = blocks.remove(index);
                blocks.insert(0, block);
            }
            if focused == Some(session.as_str())
                && listing.active_window_id.as_deref() == Some(window.window_id.as_str())
            {
                tabs.in_view.clone_from(&blocks);
            }
            tabs.order.extend(blocks);
        }
    }
    tabs
}

/// Whether Rex reruns `session_id` in a block whose resume records are
/// `reply`: the record a restart uses names the session, and Rex trusts it
/// enough to run it without asking.
fn resumes(reply: &str, session_id: &str) -> Result<bool> {
    let listed: ResumeRecords =
        serde_json::from_str(reply).context("Rex's resume records are not readable")?;
    Ok(listed.records.iter().any(|record| {
        record.chosen && record.trusted && record.command.iter().any(|word| word == session_id)
    }))
}

#[derive(Deserialize)]
struct StatusRecords {
    records: Vec<StatusRecord>,
}

#[derive(Deserialize)]
struct StatusRecord {
    app: Option<String>,
    owner: Option<StatusOwner>,
}

#[derive(Deserialize)]
struct StatusOwner {
    pid: i32,
}

fn has_reported(reply: &str, program: i32, app: &str) -> Result<bool> {
    let listed: StatusRecords =
        serde_json::from_str(reply).context("Rex's status records are not readable")?;
    Ok(listed.records.iter().any(|record| {
        record.app.as_deref() == Some(app)
            && record
                .owner
                .as_ref()
                .is_some_and(|owner| owner.pid == program)
    }))
}

fn wait_for_prompt(rex: &Path, block: &str) -> Result<bool> {
    let deadline = Instant::now() + PROMPT_WAIT;
    loop {
        let Some(at_prompt) = block_at_prompt(rex, block) else {
            return Ok(false);
        };
        if at_prompt? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(PROMPT_POLL);
    }
}

fn block_at_prompt(rex: &Path, block: &str) -> Option<Result<bool>> {
    block_processes(rex, block)
        .ok()
        .map(|reply| at_prompt(&reply))
}

fn block_processes(rex: &Path, block: &str) -> Result<String> {
    let mut call = rex_command(rex);
    call.args(["block", "call", "-b", block, "process"]);
    call.stderr(Stdio::null());
    run_capture_timeout(&mut call, "asking Rex about a terminal", COMMAND_TIMEOUT)
}

impl TerminalAdapter for Rex {
    // A session's shell outlives the tool, as Ghostty's does: the session stays
    // open once the tool exits, and a tool killed in it can be typed back in.
    fn open_tab(
        &self,
        directory: &Path,
        command: &str,
        _selection: Selection,
        beside: Option<&TerminalTab>,
    ) -> Result<Option<String>> {
        let rex = executable()?;
        wait_for_server(&rex)?;
        open_in(&rex, directory, command, beside).map(Some)
    }

    fn is_running(&self) -> bool {
        executable().is_ok_and(|rex| server_answers(&rex))
    }

    // The app runs its server as a launchd job of its own, which launchd can
    // start again at once. Without that job, as before the app's first start
    // since login, the app starts the server, but only once it is up, which
    // can take minutes on a busy Mac. Either way the server brings back its
    // saved sessions before it answers.
    fn launch(&self) -> Result<()> {
        if let Some(job) = server_job()? {
            let mut kickstart = Command::new("launchctl");
            kickstart.arg("kickstart").arg(&job);
            run_capture_timeout(&mut kickstart, "starting Rex's server job", COMMAND_TIMEOUT)?;
        } else {
            let mut open = Command::new("open");
            open.args(["-g", "-b", TerminalKind::Rex.bundle_id()]);
            run_capture_timeout(&mut open, "opening the Rex app", COMMAND_TIMEOUT)?;
        }
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        while !self.is_running() {
            if Instant::now() >= deadline {
                anyhow::bail!("the Rex app did not start its server");
            }
            thread::sleep(PROMPT_POLL);
        }
        Ok(())
    }

    // Asking the app takes an `AppleScript` call, so it runs while the server
    // lists the tabs.
    fn tabs_on_screen(&self) -> Result<TabsOnScreen> {
        let rex = executable()?;
        wait_for_server(&rex)?;
        let (focused, sessions) = thread::scope(|scope| {
            let focused = scope.spawn(focused_session);
            let sessions = listed_sessions(&rex).and_then(|sessions| {
                sessions
                    .into_iter()
                    .map(|session| {
                        let windows = session_windows(&rex, &session)?;
                        Ok((session, windows))
                    })
                    .collect::<Result<Vec<_>>>()
            });
            (focused.join().ok().flatten(), sessions)
        });
        Ok(on_screen(&sessions?, focused.as_deref()))
    }

    // Rex reruns the command a program in the block reported once its server
    // is back, so typing it as well would start the session twice.
    fn resumes_itself(&self, tab: &str, session_id: &str) -> Result<bool> {
        let rex = executable()?;
        let mut call = rex_command(&rex);
        call.args(["block", "call", "-b", tab, "program_resume_records"]);
        resumes(
            &run_capture_timeout(&mut call, "asking Rex what it resumes", COMMAND_TIMEOUT)?,
            session_id,
        )
    }

    // A shell Rex just brought back may still be starting, and what it runs from
    // its startup files looks like work at the prompt, so a busy one gets a moment.
    fn run_in_named_tab(&self, tab: &str, command: &str, ready: &dyn Fn()) -> Result<NamedTab> {
        let rex = executable()?;
        wait_for_server(&rex)?;
        if session_holding(&rex, tab)?.is_none() {
            return Ok(NamedTab::Closed);
        }
        if !wait_for_prompt(&rex, tab)? {
            return Ok(NamedTab::Unavailable);
        }
        ready();
        if !wait_for_prompt(&rex, tab)? {
            return Ok(NamedTab::Unavailable);
        }
        send(&rex, tab, &format!("{ERASE_LINE}{command}\n"))?;
        Ok(NamedTab::Ran)
    }

    fn waiting_shell(&self, tab: &OpenedTab) -> Result<Option<i32>> {
        match tab {
            OpenedTab::Named(block) => Ok(login_shell_in_front(&block_processes(
                &executable()?,
                block,
            )?)?
            .and_then(|shell| shell.pid)),
            OpenedTab::Scripted(_) | OpenedTab::OnTty(_) => Ok(None),
        }
    }

    fn awaits_status_from(&self, tab: &str, program: i32, app: &str) -> Result<bool> {
        let rex = executable()?;
        let mut call = rex_command(&rex);
        call.args(["block", "call", "-b", tab, "program_status"]);
        let reply = run_capture_timeout(&mut call, "reading Rex's status records", STATUS_TIMEOUT)?;
        Ok(!has_reported(&reply, program, app)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_rex_terminal_can_reach_blocks_outside_its_own_session() {
        let command = rex_command(Path::new("rex"));
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "REX_SESSION" && value.is_none())
        );
    }

    #[test]
    fn listings_are_read_from_rexs_replies() {
        let sessions: SessionList =
            serde_json::from_str(r#"{"sessions":[{"session_id":"session:1","label":"work"}]}"#)
                .unwrap();
        assert_eq!(sessions.sessions[0].session_id, "session:1");
        let blocks: BlockList = serde_json::from_str(
            r#"{"blocks":[{"block_id":"block:1","label":"shell","window_id":"window:1"}]}"#,
        )
        .unwrap();
        assert_eq!(blocks.blocks[0].block_id, "block:1");
    }

    #[test]
    fn a_session_is_labeled_after_its_folder() {
        assert_eq!(
            arguments(&new_session_command(
                Path::new("rex"),
                Path::new("/Users/me/My Project")
            )),
            [
                "--autostart=false",
                "new",
                "My Project",
                "-c",
                "/Users/me/My Project",
                "--json"
            ]
        );
    }

    #[test]
    fn a_tab_beside_another_is_labeled_after_its_folder_and_leaves_the_selection() {
        assert_eq!(
            arguments(&new_tab_command(
                Path::new("rex"),
                "session:1",
                Path::new("/Users/me/My Project")
            )),
            [
                "--autostart=false",
                "window",
                "new",
                "-s",
                "session:1",
                "My Project",
                "-c",
                "/Users/me/My Project",
                "--focus=false",
                "--json"
            ]
        );
    }

    #[test]
    fn rex_names_a_session_or_tab_whose_folder_gives_no_usable_label() {
        assert_eq!(folder_label(Path::new("/tmp/--flag")).unwrap(), "flag");
        assert_eq!(folder_label(Path::new("/tmp/--")), None);
        assert_eq!(folder_label(Path::new("/")), None);
        assert_eq!(
            arguments(&new_session_command(Path::new("rex"), Path::new("/"))),
            ["--autostart=false", "new", "-c", "/", "--json"]
        );
        assert_eq!(
            arguments(&new_tab_command(
                Path::new("rex"),
                "session:1",
                Path::new("/")
            )),
            [
                "--autostart=false",
                "window",
                "new",
                "-s",
                "session:1",
                "-c",
                "/",
                "--focus=false",
                "--json"
            ]
        );
    }

    #[test]
    fn the_app_is_searched_for_its_helper_whatever_either_is_called() {
        let app = tempfile::tempdir().unwrap();
        assert_eq!(bundled_executable(app.path()), None);
        let macos = app.path().join("Contents/Helpers/Any.rex/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        assert_eq!(bundled_executable(app.path()), None);
        std::fs::write(macos.join("rex"), "").unwrap();
        assert_eq!(bundled_executable(app.path()), Some(macos.join("rex")));
        assert_eq!(bundled_executable(Path::new("")), None);
    }

    #[test]
    fn the_app_is_asked_for_rex_once_until_the_file_it_named_is_gone() {
        let folder = tempfile::tempdir().unwrap();
        let rex = folder.path().join("rex");
        std::fs::write(&rex, "").unwrap();
        let asked = std::cell::Cell::new(0);
        let find = || {
            asked.set(asked.get() + 1);
            Ok(rex.clone())
        };
        let found = Mutex::new(None);
        assert_eq!(remembered(&found, find).unwrap(), rex);
        assert_eq!(remembered(&found, find).unwrap(), rex);
        assert_eq!(asked.get(), 1);

        std::fs::remove_file(&rex).unwrap();
        assert_eq!(remembered(&found, find).unwrap(), rex);
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn a_failed_search_for_rex_is_asked_again_next_time() {
        let folder = tempfile::tempdir().unwrap();
        let rex = folder.path().join("rex");
        std::fs::write(&rex, "").unwrap();
        let found = Mutex::new(None);
        assert!(remembered(&found, || anyhow::bail!("finding the Rex app timed out")).is_err());
        assert_eq!(remembered(&found, || Ok(rex.clone())).unwrap(), rex);
    }

    #[test]
    fn a_new_sessions_first_terminal_is_read_from_its_reply() {
        let reply = r#"{"session_id":"session:1","initial_windows":[
            {"window_id":"window:1","block_ids":["block:1","block:2"],"revision":1}]}"#;
        assert_eq!(new_session_block(reply).unwrap(), "block:1");
        assert!(new_session_block(r#"{"initial_windows":[]}"#).is_err());
        assert!(new_session_block("not json").is_err());
    }

    #[test]
    fn a_new_tabs_first_terminal_is_read_from_its_reply() {
        let reply = r#"{"window_id":"window:1","block_ids":["block:1","block:2"],"revision":3}"#;
        assert_eq!(new_tab_block(reply).unwrap(), "block:1");
        assert!(new_tab_block(r#"{"window_id":"window:1","block_ids":[],"revision":3}"#).is_err());
        assert!(new_tab_block(r#"{"window_id":null,"block_ids":null,"revision":3}"#).is_err());
        assert!(new_tab_block("not json").is_err());
    }

    // Session N holds block N.
    const REX: &str = r#"#!/bin/sh
if [ "$1" = --autostart=false ]; then shift; else echo "could start a server" >> "$0.log"; fi
printf '%s\n' "$*" >> "$0.log"
case $1 in
  server) ;;
  ls) echo '{"sessions":[{"session_id":"session:1"},{"session_id":"session:2"}]}' ;;
  block) echo "{\"blocks\":[{\"block_id\":\"block:${4#session:}\"}]}" ;;
  window) echo '{"window_id":"window:3","block_ids":["block:3"],"revision":4}' ;;
  new) echo '{"session_id":"session:3","initial_windows":[{"window_id":"window:4","block_ids":["block:4"]}]}' ;;
esac
"#;

    fn rex_calls(open: impl FnOnce(&Path)) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let rex = folder.path().join("rex");
        std::fs::write(&rex, REX).unwrap();
        std::fs::set_permissions(&rex, std::fs::Permissions::from_mode(0o755)).unwrap();
        open(&rex);
        std::fs::read_to_string(folder.path().join("rex.log"))
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn block(id: &str, holder: Option<&str>) -> TerminalTab {
        TerminalTab {
            terminal: TerminalKind::Rex,
            id: id.to_string(),
            holder: holder.map(str::to_string),
        }
    }

    #[test]
    fn a_block_cookie_cannot_replace_the_actual_foreground_pid() {
        assert!(foreground_matches(r#"{"foreground":{"pid":42,"argv0":"codex"}}"#, 42).unwrap());
        for reply in [
            r#"{"foreground":{"pid":43,"argv0":"codex"}}"#,
            r#"{"child":{"pid":42},"foreground":{"pid":43,"argv0":"-zsh"}}"#,
            r#"{"foreground":null}"#,
            "{}",
        ] {
            assert!(!foreground_matches(reply, 42).unwrap());
        }
        assert!(foreground_matches("unreadable", 42).is_err());
    }

    #[test]
    fn the_server_job_is_found_only_when_it_is_the_one() {
        let one = "PID\tStatus\tLabel\n-\t0\tcom.apple.thing\n25354\t0\tcom.superlogical.rex.server.996d\n";
        assert_eq!(
            only_server_job(one),
            Some("com.superlogical.rex.server.996d")
        );
        let two = format!("{one}-\t0\tcom.superlogical.rex.server.aaaa\n");
        assert_eq!(only_server_job(&two), None);
        assert_eq!(
            only_server_job("PID\tStatus\tLabel\n-\t0\tcom.apple.thing\n"),
            None
        );
    }

    #[test]
    fn a_tab_reopens_beside_its_old_one_in_the_rex_session_holding_it() {
        let calls = rex_calls(|rex| {
            open_in(
                rex,
                Path::new("/me/app"),
                "resume",
                Some(&block("block:2", Some("session:1"))),
            )
            .unwrap();
        });
        assert_eq!(
            calls,
            [
                "ls --json",
                "block ls -s session:1 --json",
                "block ls -s session:2 --json",
                "window new -s session:2 app -c /me/app --focus=false --json",
                "send -b block:3 resume",
            ]
        );
    }

    #[test]
    fn a_tab_rex_did_not_bring_back_reopens_in_the_rex_session_that_held_it() {
        let calls = rex_calls(|rex| {
            open_in(
                rex,
                Path::new("/me/app"),
                "resume",
                Some(&block("block:9", Some("session:2"))),
            )
            .unwrap();
        });
        assert_eq!(
            calls,
            [
                "ls --json",
                "block ls -s session:1 --json",
                "block ls -s session:2 --json",
                "window new -s session:2 app -c /me/app --focus=false --json",
                "send -b block:3 resume",
            ]
        );
    }

    #[test]
    fn a_tab_gets_a_rex_session_of_its_own_when_none_holds_its_old_one() {
        let calls = rex_calls(|rex| {
            open_in(
                rex,
                Path::new("/me/app"),
                "resume",
                Some(&block("block:9", Some("session:7"))),
            )
            .unwrap();
        });
        assert_eq!(
            calls,
            [
                "ls --json",
                "block ls -s session:1 --json",
                "block ls -s session:2 --json",
                "new app -c /me/app --json",
                "send -b block:4 resume",
            ]
        );
        let calls = rex_calls(|rex| {
            assert_eq!(
                open_in(rex, Path::new("/me/app"), "resume", None).unwrap(),
                "block:4"
            );
        });
        assert_eq!(
            calls,
            ["new app -c /me/app --json", "send -b block:4 resume"]
        );
    }

    fn windows(reply: &str) -> SessionWindows {
        serde_json::from_str(reply).unwrap()
    }

    // Two Rex sessions as `rex window ls --json` lists them: the first has
    // one tab, the second two, its second tab split with the right block
    // focused.
    fn two_sessions() -> Vec<(String, SessionWindows)> {
        let tab = |window: &str, focused: &str, blocks: &[&str]| {
            let blocks: Vec<String> = blocks
                .iter()
                .map(|block| format!(r#"{{"block_id":"{block}","label":"shell"}}"#))
                .collect();
            format!(
                r#"{{"window_id":"{window}","label":"x","focused_block_id":"{focused}","layers":[{{"layer_id":"l","kind":"tiled","blocks":[{}]}}]}}"#,
                blocks.join(",")
            )
        };
        vec![
            (
                "session:1".to_string(),
                windows(&format!(
                    r#"{{"revision":1,"session_id":"session:1","active_window_id":"window:1","windows":[{}]}}"#,
                    tab("window:1", "block:1", &["block:1"])
                )),
            ),
            (
                "session:2".to_string(),
                windows(&format!(
                    r#"{{"revision":1,"session_id":"session:2","active_window_id":"window:3","windows":[{},{}]}}"#,
                    tab("window:2", "block:2", &["block:2"]),
                    tab("window:3", "block:4", &["block:3", "block:4"])
                )),
            ),
        ]
    }

    #[test]
    fn tabs_come_from_the_top_of_the_sidebar_with_the_one_in_view_marked() {
        let tabs = on_screen(&two_sessions(), Some("session:2"));
        assert_eq!(tabs.in_view, ["block:4", "block:3"]);
        assert_eq!(tabs.order, ["block:1", "block:2", "block:4", "block:3"]);
    }

    #[test]
    fn no_tab_is_in_view_when_the_app_shows_a_session_this_server_lacks() {
        for focused in [None, Some("session:other")] {
            let tabs = on_screen(&two_sessions(), focused);
            assert_eq!(tabs.in_view, Vec::<String>::new());
            assert_eq!(tabs.order.len(), 4);
        }
    }

    #[test]
    fn rex_resumes_a_session_only_by_the_trusted_record_a_restart_uses() {
        let record = |fields: &str| {
            format!(
                r#"{{"records":[{{"owner":{{"pid":1,"name":"2.1"}},"program":"claude","reported_at":"2026-12-03T20:40:58Z",{fields}"command":["claude","--resume","abc"]}}]}}"#
            )
        };
        assert!(
            resumes(
                &record(r#""chosen":true,"trusted":true,"rule":"claude","#),
                "abc"
            )
            .unwrap()
        );
        assert!(!resumes(&record(r#""chosen":true,"trusted":true,"#), "other").unwrap());
        assert!(
            !resumes(
                &record(r#""chosen":true,"untrusted_reason":"wrapped","#),
                "abc"
            )
            .unwrap()
        );
        assert!(!resumes(&record(r#""trusted":true,"#), "abc").unwrap());
        assert!(!resumes(r#"{"records":[]}"#, "abc").unwrap());
        assert!(resumes("not json", "abc").is_err());
    }

    #[test]
    fn only_the_terminals_own_login_shell_counts_as_at_its_prompt() {
        let foreground = |process: &str| format!(r#"{{"foreground":{process},"home":"/h"}}"#);
        let process = |argv0: &str| foreground(&format!(r#"{{"pid":1,"argv0":"{argv0}"}}"#));
        assert!(at_prompt(&process("-zsh")).unwrap());
        assert!(!at_prompt(&process("login")).unwrap());
        assert!(!at_prompt(&process("zsh")).unwrap());
        assert!(!at_prompt(&process("claude")).unwrap());
        assert!(!at_prompt(&foreground(r#"{"pid":1}"#)).unwrap());
        assert!(!at_prompt(&foreground("null")).unwrap());
        assert!(at_prompt("not json").is_err());
    }

    #[test]
    fn the_shell_at_its_prompt_is_named_and_a_running_program_is_not() {
        let shell = |argv0: &str| {
            login_shell_in_front(&format!(
                r#"{{"foreground":{{"pid":7,"argv0":"{argv0}"}}}}"#
            ))
            .unwrap()
            .and_then(|shell| shell.pid)
        };
        assert_eq!(shell("-zsh"), Some(7));
        assert_eq!(shell("claude"), None);
    }

    #[test]
    fn a_program_has_reported_only_by_a_record_of_its_app_that_it_owns() {
        let records = |records: &str| format!(r#"{{"records":[{records}]}}"#);
        let record = |app: &str, owner: &str| {
            format!(
                r#"{{"state":"idle","app":"{app}","effective_app":"{app}","updated_at":"2026-12-21T16:00:00-05:00","owner":{owner}}}"#
            )
        };
        let owned_by = |pid: i32| format!(r#"{{"pid":{pid},"name":"claude"}}"#);
        assert!(
            has_reported(
                &records(&record("claude-code", &owned_by(7))),
                7,
                "claude-code"
            )
            .unwrap()
        );
        assert!(
            !has_reported(
                &records(&record("claude-code", &owned_by(8))),
                7,
                "claude-code"
            )
            .unwrap()
        );
        assert!(!has_reported(&records(&record("codex", &owned_by(7))), 7, "claude-code").unwrap());
        assert!(!has_reported(&records(&record("claude-code", "null")), 7, "claude-code").unwrap());
        assert!(
            !has_reported(
                &records(r#"{"id":"build","state":"working","updated_at":"2026-12-21T16:00:00-05:00","owner":{"pid":7,"name":"claude"}}"#),
                7,
                "claude-code"
            )
            .unwrap()
        );
        assert!(!has_reported(&records(""), 7, "claude-code").unwrap());
        assert!(has_reported("not json", 7, "claude-code").is_err());
    }
}
