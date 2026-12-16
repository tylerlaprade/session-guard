mod alacritty;
pub(crate) mod ghostty;
mod iterm2;
mod kitty;
pub(crate) mod rex;
mod terminal_app;
mod wezterm;

use crate::TerminalKind;
use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Whether a tab the daemon opens takes the selection in its window. A
/// restored tab does, so it can be watched opening; a spawned session's tab
/// opened after a lockout keeps the tab in front, as it would have opened at
/// once. Only Ghostty can keep it, and Rex always keeps it for a tab opened
/// beside another; in the other terminals the new tab or window always takes
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Take,
    Keep,
}

pub trait TerminalAdapter {
    /// `beside` is the tab the session last ran in, as a terminal that names
    /// its tabs names it, so the new tab can open among that tab's neighbors.
    /// Returns the new tab's name, for a terminal that names its tabs.
    fn open_tab(
        &self,
        directory: &Path,
        command: &str,
        selection: Selection,
        beside: Option<&TerminalTab>,
    ) -> Result<Option<String>>;
    fn is_running(&self) -> bool;
    fn launch(&self) -> Result<()>;
    /// Whether every tab asked for so far has been added or never will be:
    /// a script that gave up waiting can still have its tab added later.
    fn caught_up(&self) -> bool {
        true
    }
    /// Every terminal's place among the tabs, for a terminal whose scripting
    /// exposes its tab order.
    fn tab_positions(&self) -> Result<Vec<TabPlace>> {
        Ok(Vec::new())
    }
    /// The tabs as the terminal shows them now, for a terminal whose tabs
    /// outlive it and that names them.
    fn tabs_on_screen(&self) -> Result<TabsOnScreen> {
        Ok(TabsOnScreen::default())
    }
    /// Whether the terminal starts the session in the tab a `TerminalTab`
    /// names again on its own after it restarts, as Rex does with a command it
    /// trusts.
    fn resumes_itself(&self, _tab: &str, _session_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// Puts the tab on `tty`, which a restore pass opened first because it was
    /// in view, back after the `later` tabs that came before it, and selects
    /// it, for a terminal whose new tabs follow the one opened before them.
    fn return_in_view_tab(&self, _tty: &str, _later: usize) -> Result<()> {
        Ok(())
    }
    /// Runs `command` at the prompt of the tab on `tty`, replacing anything
    /// typed there. False when no tab has that tty, or the terminal's
    /// scripting cannot type into a tab.
    fn run_in_tab(&self, _tty: &str, _command: &str) -> Result<bool> {
        Ok(false)
    }
    /// Runs `command` at the prompt of the tab a `TerminalTab` names, replacing
    /// anything typed there.
    fn run_in_named_tab(&self, _tab: &str, _command: &str) -> Result<NamedTab> {
        Ok(NamedTab::Unavailable)
    }
    /// What has the focus before a restore pass opens its tabs, for a terminal
    /// whose new tabs take it.
    fn focus(&self) -> Option<Focus> {
        None
    }
    /// Gives the focus back once a restore pass has opened its last tab.
    fn return_focus(&self, _focus: &Focus) -> Result<()> {
        Ok(())
    }
}

/// A terminal's tty with its (window, tab) position, and whether its tab is
/// the selected one in the front window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabPlace {
    pub position: (u32, u32),
    pub tty: String,
    pub in_view: bool,
}

/// A terminal's tabs by the ids it names them with: those in the tab in view,
/// and every tab from the top of the sidebar or tab bar down.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TabsOnScreen {
    pub in_view: Vec<String>,
    pub order: Vec<String>,
}

impl TabsOnScreen {
    /// Where a tab comes in a restore: the tab in view first, then the rest
    /// as they are shown, then tabs the terminal does not show.
    #[must_use]
    pub fn restore_rank(&self, tab: Option<&str>) -> (bool, usize) {
        let Some(tab) = tab else {
            return (true, usize::MAX);
        };
        (
            !self.in_view.iter().any(|shown| shown == tab),
            self.order
                .iter()
                .position(|shown| shown == tab)
                .unwrap_or(usize::MAX),
        )
    }

    #[must_use]
    pub fn shows(&self, tab: &str) -> bool {
        self.order.iter().any(|shown| shown == tab)
    }
}

/// The app in front, and the terminal's own window in front of its others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Focus {
    pub app: Option<String>,
    pub window: Option<String>,
}

/// What came of running a command in a tab its terminal names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedTab {
    Ran,
    /// The tab is busy, or the terminal does not name its tabs.
    Unavailable,
    /// The running terminal has no such tab. A terminal that names its tabs
    /// brings each one back after a crash, so this tab was closed.
    Closed,
}

/// The tab holding `pid`, named by the terminal it runs in, for a terminal that
/// names its tabs in their environment.
pub fn terminal_tab(pid: i32) -> Option<TerminalTab> {
    TerminalKind::value_variants().iter().find_map(|&terminal| {
        let tab_variable = terminal.tab_variable()?;
        let [id, holder] = if let Some(holder_variable) = terminal.holder_variable() {
            crate::process::process_environment_variables(pid, [tab_variable, holder_variable])
        } else {
            let [id] = crate::process::process_environment_variables(pid, [tab_variable]);
            [id, None]
        };
        Some(TerminalTab {
            terminal,
            id: id?,
            holder,
        })
    })
}

/// A tab as the terminal holding it names it. A session in such a tab belongs
/// to that terminal, whichever one is configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTab {
    pub terminal: TerminalKind,
    pub id: String,
    /// The group holding the tab when it was named, for a terminal that
    /// groups its tabs, such as the Rex session holding a block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

pub fn adapter_for(kind: TerminalKind) -> Box<dyn TerminalAdapter> {
    match kind {
        TerminalKind::Ghostty => Box::new(ghostty::Ghostty::default()),
        TerminalKind::Iterm2 => Box::new(iterm2::Iterm2),
        TerminalKind::Terminal => Box::new(terminal_app::TerminalApp),
        TerminalKind::Kitty => Box::new(kitty::Kitty),
        TerminalKind::Wezterm => Box::new(wezterm::Wezterm),
        TerminalKind::Alacritty => Box::new(alacritty::Alacritty),
        TerminalKind::Rex => Box::new(rex::Rex),
    }
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    format!("'{}'", value.replace('\'', "'\\''"))
}

// The tab's shell outlives the command, so a tool that dies leaves the tab at
// a prompt where its restore can be typed again.
pub fn shell_line(directory: &Path, command: &str) -> String {
    format!(
        "cd {} && {}",
        shell_quote(&directory.display().to_string()),
        command
    )
}

pub fn run_checked(mut command: Command, description: &str) -> Result<()> {
    run_checked_timeout(&mut command, description, Duration::from_secs(30))
}

/// Launches a terminal by running its binary, and returns once the terminal's
/// process is running, so a restore pass right after it does not launch a
/// second one. Fails if the binary exits first.
pub fn launch_until_running(program: &str, is_running: impl Fn() -> bool) -> Result<()> {
    let mut child = std::process::Command::new(program)
        .spawn()
        .with_context(|| format!("launching {program}"))?;
    while !is_running() {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("{program} exited ({status}) before it was running");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(())
}

/// Run a process with a hard timeout so a stuck AppleScript/osascript cannot
/// wedge the restore path (and the sessions-file lock) indefinitely.
pub fn run_checked_timeout(
    command: &mut Command,
    description: &str,
    timeout: Duration,
) -> Result<()> {
    run_capture_timeout(command, description, timeout).map(|_| ())
}

pub fn run_capture_timeout(
    command: &mut Command,
    description: &str,
    timeout: Duration,
) -> Result<String> {
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn for {description}"))?;
    let output = wait_for_output(&mut child, description, timeout);
    if output.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

fn wait_for_output(child: &mut Child, description: &str, timeout: Duration) -> Result<String> {
    let start = Instant::now();
    let mut pipes = [
        child.stdout.take().map(OwnedFd::from).map(File::from),
        child.stderr.take().map(OwnedFd::from).map(File::from),
    ];
    let mut ready = std::array::from_fn::<_, 2, _>(|index| libc::pollfd {
        fd: pipes[index].as_ref().map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    });
    let mut stdout = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("failed to wait for {description}"))?
            && ready.iter().all(|pipe| pipe.fd < 0)
        {
            if !status.success() {
                anyhow::bail!("{description} failed with status {status}");
            }
            return Ok(String::from_utf8(stdout)
                .unwrap_or_default()
                .trim()
                .to_owned());
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            anyhow::bail!("{description} timed out after {}s", timeout.as_secs());
        }
        let poll_ms = i32::try_from(remaining.as_millis().clamp(1, 50))?;
        if unsafe { libc::poll(ready.as_mut_ptr(), 2, poll_ms) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).with_context(|| format!("failed to poll output for {description}"));
        }
        for ((descriptor, pipe), capture) in ready
            .iter_mut()
            .zip(&mut pipes)
            .zip([Some(&mut stdout), None])
        {
            let Some(pipe) = pipe.as_mut().filter(|_| descriptor.revents != 0) else {
                continue;
            };
            match pipe.read(&mut buffer) {
                Ok(0) => descriptor.fd = -1,
                Ok(read) => {
                    if let Some(capture) = capture {
                        capture.extend_from_slice(&buffer[..read]);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to read output for {description}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_drains_both_pipes_while_the_command_runs() {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf ' '; head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2; printf '\\n'",
            ])
            .stderr(Stdio::piped());
        let output =
            run_capture_timeout(&mut command, "large output", Duration::from_secs(3)).unwrap();
        assert_eq!(output.len(), 1_048_576);
        assert!(output.bytes().all(|byte| byte == 0));
    }

    #[test]
    fn capture_times_out_when_the_command_keeps_running() {
        let mut command = Command::new("/bin/sleep");
        command.arg("5");
        let error =
            run_capture_timeout(&mut command, "running command", Duration::from_millis(100))
                .unwrap_err();
        assert!(error.to_string().starts_with("running command timed out"));
    }

    #[test]
    fn capture_times_out_when_a_descendant_keeps_the_pipes_open() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 1 &"]).stderr(Stdio::piped());
        let error =
            run_capture_timeout(&mut command, "inherited pipes", Duration::from_millis(100))
                .unwrap_err();
        assert!(error.to_string().starts_with("inherited pipes timed out"));
    }

    #[test]
    fn a_restore_ranks_the_tab_in_view_first_then_the_order_shown() {
        let tabs = TabsOnScreen {
            in_view: vec!["b".to_string()],
            order: vec!["a".to_string(), "b".to_string(), "c".to_string()],
        };
        let mut ranked = [Some("c"), None, Some("gone"), Some("a"), Some("b")];
        ranked.sort_by_key(|tab| tabs.restore_rank(*tab));
        assert_eq!(
            ranked,
            [Some("b"), Some("a"), Some("c"), None, Some("gone")]
        );
        assert!(tabs.shows("c"));
        assert!(!tabs.shows("gone"));
    }
}
