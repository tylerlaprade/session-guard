mod adapters;
mod cargo_targets;
mod codex_server;
mod commands;
mod continuation;
mod crash_restart;
mod exit_watch;
mod fresh_tab;
mod harness;
mod hooks;
mod last_sessions;
mod lockout;
#[cfg(test)]
#[path = "../tests/parked/mod.rs"]
mod parked;
mod paths;
mod process;
mod resume_model;
mod scan;
mod screen;
mod sessions;
mod timestamps;
mod transcripts;
#[cfg(test)]
#[path = "../tests/waiting/mod.rs"]
mod waiting;
mod workspaces;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::PathBuf;

/// A supported harness, identified by its registry entry. Every tool-specific
/// fact lives behind `spec()`; nothing outside `harness.rs` branches on which
/// harness this is.
#[derive(Clone, Copy)]
pub struct Tool(&'static harness::Harness);

impl Tool {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.0.id
    }

    #[must_use]
    pub fn spec(self) -> &'static harness::Harness {
        self.0
    }

    pub fn all() -> impl Iterator<Item = Tool> {
        harness::HARNESSES.iter().map(Tool)
    }

    pub fn from_id(id: &str) -> Option<Self> {
        harness::find(id).map(Tool)
    }

    #[must_use]
    pub fn editor() -> Self {
        Tool(&harness::EDITOR)
    }
}

/// Ids are unique across the registry, so they decide identity.
impl PartialEq for Tool {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for Tool {}

impl std::hash::Hash for Tool {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}

impl PartialOrd for Tool {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Tool {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.id.cmp(other.0.id)
    }
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.id)
    }
}

impl std::fmt::Display for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.id)
    }
}

impl Serialize for Tool {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.id)
    }
}

impl<'de> Deserialize<'de> for Tool {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)?;
        Tool::from_id(&id).ok_or_else(|| serde::de::Error::custom(format!("unknown tool '{id}'")))
    }
}

impl ValueEnum for Tool {
    fn value_variants<'a>() -> &'a [Self] {
        static VARIANTS: std::sync::OnceLock<Vec<Tool>> = std::sync::OnceLock::new();
        VARIANTS.get_or_init(|| Tool::all().collect())
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.id))
    }
}

/// Test-only lookup so cases can name a harness without a registry index.
#[cfg(test)]
#[must_use]
pub fn tool(id: &str) -> Tool {
    Tool::from_id(id).expect("known harness")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalKind {
    Ghostty,
    Iterm2,
    Terminal,
    Kitty,
    Wezterm,
    Alacritty,
    Rex,
}

impl TerminalKind {
    #[must_use]
    pub fn from_environment(term: Option<&str>, program: Option<&str>) -> Option<Self> {
        match (term, program) {
            (Some("xterm-ghostty"), _) => Some(Self::Ghostty),
            (Some("xterm-kitty"), _) => Some(Self::Kitty),
            (Some("alacritty" | "alacritty-direct"), _) => Some(Self::Alacritty),
            (_, Some("ghostty")) => Some(Self::Ghostty),
            (_, Some("iTerm.app")) => Some(Self::Iterm2),
            (_, Some("Apple_Terminal")) => Some(Self::Terminal),
            (_, Some("WezTerm")) => Some(Self::Wezterm),
            (_, Some("rex")) => Some(Self::Rex),
            (_, Some(_) | None) => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ghostty => "ghostty",
            Self::Iterm2 => "iterm2",
            Self::Terminal => "terminal",
            Self::Kitty => "kitty",
            Self::Wezterm => "wezterm",
            Self::Alacritty => "alacritty",
            Self::Rex => "rex",
        }
    }

    /// The app's bundle identifier, as Screen Time names it.
    #[must_use]
    pub fn bundle_id(self) -> &'static str {
        match self {
            Self::Ghostty => "com.mitchellh.ghostty",
            Self::Iterm2 => "com.googlecode.iterm2",
            Self::Terminal => "com.apple.Terminal",
            Self::Kitty => "net.kovidgoyal.kitty",
            Self::Wezterm => "com.github.wez.wezterm",
            Self::Alacritty => "org.alacritty",
            Self::Rex => "com.superlogical.rex",
        }
    }

    #[must_use]
    pub fn process_name(self) -> String {
        commands::daemon::configured_terminal()
            .is_ok_and(|configured| configured == self)
            .then(paths::terminal_process_file)
            .and_then(Result::ok)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.usual_process_name().to_string())
    }

    /// Executable name as `ps -o comm=` reports it, lowercased. A name holding
    /// a slash is instead a fragment of the path: the Rex app's executable and
    /// the Rex server's share a file name, and only the server holds the tabs.
    #[must_use]
    pub fn usual_process_name(self) -> &'static str {
        match self {
            Self::Ghostty => "ghostty",
            Self::Iterm2 => "iterm2",
            Self::Terminal => "terminal",
            Self::Kitty => "kitty",
            Self::Wezterm => "wezterm-gui",
            Self::Alacritty => "alacritty",
            Self::Rex => "/rex server.",
        }
    }

    /// The variable a terminal sets in the environment of everything started
    /// in a tab to name that tab, for a terminal that names its tabs.
    #[must_use]
    pub fn tab_variable(self) -> Option<&'static str> {
        match self {
            Self::Rex => Some(adapters::rex::BLOCK_VARIABLE),
            Self::Ghostty
            | Self::Iterm2
            | Self::Terminal
            | Self::Kitty
            | Self::Wezterm
            | Self::Alacritty => None,
        }
    }

    /// The variable naming the group that holds a tab, for a terminal that
    /// groups its tabs, so a tab it does not bring back can reopen in that group.
    #[must_use]
    pub fn holder_variable(self) -> Option<&'static str> {
        match self {
            Self::Rex => Some(adapters::rex::SESSION_VARIABLE),
            Self::Ghostty
            | Self::Iterm2
            | Self::Terminal
            | Self::Kitty
            | Self::Wezterm
            | Self::Alacritty => None,
        }
    }

    /// Whether `exit` was the terminal crashing, which the daemon answers by
    /// starting it again. SIGKILL never counts: it is as often the system
    /// reclaiming memory as anyone's kill -9, and a restart would bring back
    /// what filled it. A terminal whose exits have not been measured never
    /// restarts.
    #[must_use]
    pub fn restarts_after(self, exit: std::process::ExitStatus) -> bool {
        use std::os::unix::process::ExitStatusExt;
        match self {
            // Rex's server exits 0 when stopped or left empty, and the Go
            // runtime exits 2 when it crashes.
            Self::Rex => exit.code() == Some(2),
            // Ghostty exits 0 when it quits and 5 when it aborts. SIGTERM,
            // SIGHUP, SIGINT and SIGQUIT are someone ending it.
            Self::Ghostty => {
                exit.code() == Some(5)
                    || matches!(
                        exit.signal(),
                        Some(
                            libc::SIGSEGV
                                | libc::SIGBUS
                                | libc::SIGILL
                                | libc::SIGTRAP
                                | libc::SIGFPE
                                | libc::SIGSYS
                        )
                    )
            }
            Self::Iterm2 | Self::Terminal | Self::Kitty | Self::Wezterm | Self::Alacritty => false,
        }
    }

    /// Whether a new tab goes into a window of the terminal's own, which Screen
    /// Time and a locked screen make unsafe (see `lockout`). A Rex session lives
    /// in its server, which has no windows.
    #[must_use]
    pub fn adds_tabs_to_windows(self) -> bool {
        match self {
            Self::Ghostty
            | Self::Iterm2
            | Self::Terminal
            | Self::Kitty
            | Self::Wezterm
            | Self::Alacritty => true,
            Self::Rex => false,
        }
    }
}

impl TerminalKind {
    /// Whether the terminal answers only once it has brought its tabs back, so
    /// a restore can start the moment it returns instead of letting it settle.
    /// Rex's server restores its saved sessions before it answers.
    #[must_use]
    pub fn ready_when_it_answers(self) -> bool {
        match self {
            Self::Rex => true,
            Self::Ghostty
            | Self::Iterm2
            | Self::Terminal
            | Self::Kitty
            | Self::Wezterm
            | Self::Alacritty => false,
        }
    }
}

impl std::str::FromStr for TerminalKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ghostty" => Ok(Self::Ghostty),
            "iterm2" | "iterm" => Ok(Self::Iterm2),
            "terminal" | "terminal.app" => Ok(Self::Terminal),
            "kitty" => Ok(Self::Kitty),
            "wezterm" => Ok(Self::Wezterm),
            "alacritty" => Ok(Self::Alacritty),
            "rex" => Ok(Self::Rex),
            other => anyhow::bail!("unsupported terminal '{other}'"),
        }
    }
}

impl std::fmt::Display for TerminalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Parser)]
#[command(name = "session-guard")]
#[command(about = "Restore agent CLI sessions after a macOS crash or reboot")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Daemon,
    /// Run a command with a temporary Cargo target owned by this agent session.
    CargoTarget {
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    Install {
        #[arg(
            long,
            value_enum,
            help = "The terminal to reopen sessions in, when it isn't the one you chose before or the one you're in"
        )]
        terminal: Option<TerminalKind>,
    },
    #[command(hide = true)]
    InstallHooks,
    Uninstall {
        #[arg(long)]
        purge: bool,
    },
    Status,
    #[command(hide = true)]
    Activity,
    #[command(hide = true)]
    ShellStart,
    #[command(hide = true)]
    AttachTab {
        session_id: String,
    },
    #[command(hide = true)]
    LastSession {
        #[arg(long, value_enum)]
        tool: Tool,
        #[arg(long)]
        shell_pid: i32,
    },
    #[command(hide = true)]
    Register {
        #[arg(long, value_enum)]
        tool: Tool,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        pid: Option<i32>,
        #[arg(long)]
        shell_pid: Option<i32>,
        #[arg(long)]
        directory: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
    },
    /// End the session whose tool runs as PID as an exit would, before you
    /// kill it on purpose; otherwise a `kill -9` reads as a crash and the
    /// session is brought back.
    Forget {
        pid: i32,
    },
    #[command(hide = true)]
    Deregister {
        #[arg(long)]
        session_id: Option<String>,
    },
    Restore {
        #[arg(
            long,
            help = "Include legacy recovery records without a confirmed pending interruption"
        )]
        all: bool,
    },
    /// Exit 0 when a tab can be opened now; 1 while Screen Time has the
    /// terminal locked out or the screen is locked; 2 when that cannot be known
    /// yet or the terminal is not running. A tab opened behind either can crash
    /// the terminal later.
    Lockout {
        #[arg(
            long,
            help = "Launch a terminal that is not running, and wait until a tab can be opened"
        )]
        wait: bool,
    },
    /// Give a session started with `claude --bg` a terminal tab once Screen
    /// Time no longer has the terminal locked out and the screen is unlocked.
    AttachAfterLockout {
        #[arg(help = "Session id, or the short id `claude --bg` prints")]
        id: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Daemon => commands::daemon::run(),
        Command::CargoTarget { command } => cargo_targets::run(&command),
        Command::Install { terminal } => commands::install::run(terminal),
        Command::InstallHooks => commands::install_hooks::run(),
        Command::Uninstall { purge } => commands::uninstall::run(purge),
        Command::Status => commands::status::run(),
        Command::Activity => continuation::record_hook(),
        Command::ShellStart => commands::shell_start::run(),
        Command::AttachTab { session_id } => commands::attach_tab::run(&session_id),
        Command::LastSession { tool, shell_pid } => commands::last_session::run(tool, shell_pid),
        Command::Register {
            tool,
            session_id,
            pid,
            shell_pid,
            directory,
            name,
        } => commands::register::run(tool, session_id, pid, shell_pid, directory, name),
        Command::Forget { pid } => commands::deregister::forget(pid),
        Command::Deregister { session_id } => commands::deregister::run(session_id),
        Command::Restore { all } => commands::restore::run(all),
        Command::Lockout { wait } => lockout::run(wait),
        Command::AttachAfterLockout { id } => commands::attach_after_lockout::run(&id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn exited_with(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn the_terminal_is_read_from_the_shell_it_runs_in() {
        for (term, program, terminal) in [
            ("xterm-ghostty", "ghostty", Some(TerminalKind::Ghostty)),
            ("xterm-256color", "ghostty", Some(TerminalKind::Ghostty)),
            ("xterm-256color", "iTerm.app", Some(TerminalKind::Iterm2)),
            (
                "xterm-256color",
                "Apple_Terminal",
                Some(TerminalKind::Terminal),
            ),
            ("xterm-256color", "WezTerm", Some(TerminalKind::Wezterm)),
            ("xterm-256color", "rex", Some(TerminalKind::Rex)),
            ("xterm-kitty", "ghostty", Some(TerminalKind::Kitty)),
            ("alacritty", "Apple_Terminal", Some(TerminalKind::Alacritty)),
            ("tmux-256color", "tmux", None),
            ("xterm-256color", "vscode", None),
        ] {
            assert_eq!(
                TerminalKind::from_environment(Some(term), Some(program)),
                terminal,
                "{term} {program}"
            );
        }
        assert_eq!(TerminalKind::from_environment(None, None), None);
    }

    #[test]
    fn a_crash_is_read_from_each_terminals_measured_exits() {
        let crashes = [
            (TerminalKind::Rex, exited_with(2)),
            (TerminalKind::Ghostty, exited_with(5)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGSEGV)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGBUS)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGILL)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGTRAP)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGFPE)),
        ];
        for (terminal, exit) in crashes {
            assert!(terminal.restarts_after(exit), "{terminal} {exit}");
        }
        let ends = [
            (TerminalKind::Rex, exited_with(0)),
            (TerminalKind::Rex, ExitStatus::from_raw(libc::SIGKILL)),
            (TerminalKind::Ghostty, exited_with(0)),
            (TerminalKind::Ghostty, exited_with(2)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGKILL)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGTERM)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGHUP)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGINT)),
            (TerminalKind::Ghostty, ExitStatus::from_raw(libc::SIGQUIT)),
            (TerminalKind::Iterm2, ExitStatus::from_raw(libc::SIGSEGV)),
        ];
        for (terminal, exit) in ends {
            assert!(!terminal.restarts_after(exit), "{terminal} {exit}");
        }
    }
}
