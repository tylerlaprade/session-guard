//! The harness registry.
//!
//! Everything session-guard knows about one agent CLI lives in a single
//! `Harness` entry in `HARNESSES`. Adding support for another harness means
//! adding an entry here and nothing else: no other module matches on which
//! tool it is holding. Where a harness needs genuinely bespoke parsing — a
//! session id buried in a filename, a rollout that must be filtered — the
//! entry carries a function pointer instead of forcing a new match arm
//! upstream.

use crate::process::ProcInfo;
use anyhow::Result;
use jiff::Timestamp;
use std::path::{Path, PathBuf};

/// What a discovered session tells us: its id, its working directory, and when
/// it was last active.
pub type SessionMetadata = (String, PathBuf, Timestamp);
pub type ProcessDiscovery =
    fn(&ProcInfo) -> Option<Result<crate::sessions::SessionRecord, &'static str>>;
pub type MetadataReader = fn(&Path) -> Result<Option<SessionMetadata>>;

// The tools run hooks with whatever PATH launched them, which lacks the login
// PATH when a terminal starts the tool directly, so installs replace this
// placeholder with the installed binary (see `hooks::Binary`).
pub(crate) const SESSION_GUARD: &str = "@SESSION_GUARD@";
pub(crate) const ACTIVITY_COMMAND: &str = "@SESSION_GUARD@ activity";

// Every Claude frontend — terminal CLI, the desktop app, IDE extension
// sidebars, SDK/headless runs — shares ~/.claude and fires these same hooks.
// CLAUDE_CODE_ENTRYPOINT (inherited by hook subprocesses) names the frontend;
// only "cli" sessions live in a terminal tab, so only those register. A
// `claude` launched inside a VS Code integrated terminal is still "cli".
// (Headless remote workers never register via hooks anyway; the process scan
// tracks them.)
pub(crate) const CLAUDE_REGISTER: &str = r#"[ "$CLAUDE_CODE_ENTRYPOINT" = cli ] || exit 0; exec @SESSION_GUARD@ register --tool claude --pid "$PPID""#;
pub(crate) const CLAUDE_DEREGISTER: &str = "@SESSION_GUARD@ deregister";
pub(crate) const CODEX_REGISTER: &str =
    r#"exec @SESSION_GUARD@ register --tool codex --pid "$PPID""#;
pub(crate) const CODEX_DEREGISTER: &str = "@SESSION_GUARD@ deregister";
// Grok expands $VAR / ${VAR} in hook `command` strings and fails the hook when
// the var is unset. $PPID is a shell special, not an env var, so inline Claude-
// style commands break. Keep the register logic in a companion script instead.
pub(crate) const GROK_REGISTER_SCRIPT_NAME: &str = "session-guard-register.sh";
pub(crate) const GROK_HOOKS_FILE_NAME: &str = "session-guard.json";
pub(crate) const GROK_REGISTER_SCRIPT: &str = include_str!("grok_register.sh");
pub(crate) const GROK_DEREGISTER: &str = "@SESSION_GUARD@ deregister";
// OpenCode has no shell-command hooks. OpenCode 2 runs sessions on a shared
// background server, so session-guard installs a TUI plugin, which runs in the
// tab's own `opencode` process, discovered as `<config>/plugins/<id>/tui.js`.
pub(crate) const OPENCODE_PLUGIN_NAME: &str = "tui.js";
pub(crate) const OPENCODE_PLUGIN: &str = include_str!("../scripts/opencode_plugin.js");

/// A path the harness owns, resolved as `$ENV/suffix` when `env` is set and
/// non-empty, else `$HOME/default/suffix`.
pub struct ToolPath {
    pub env: Option<&'static str>,
    pub default: &'static [&'static str],
    pub suffix: &'static [&'static str],
}

impl ToolPath {
    pub fn resolve(&self) -> Result<PathBuf> {
        let mut path = match self.env.and_then(std::env::var_os) {
            Some(value) if !value.is_empty() => PathBuf::from(value),
            _ => {
                let mut base = crate::paths::home_dir()?;
                base.extend(self.default);
                base
            }
        };
        path.extend(self.suffix);
        Ok(path)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HookAction {
    Register,
    Deregister,
    Activity,
}

/// One lifecycle hook the harness should fire.
#[derive(Clone)]
pub struct HookEvent {
    pub event: &'static str,
    pub matcher: Option<&'static str>,
    pub action: HookAction,
}

use HookAction::{Deregister, Register};

/// `SessionStart` registers, `Stop` refreshes the active owner, and
/// `SessionEnd` ends its record for the daemon to settle.
pub const STANDARD_HOOKS: &[HookEvent] = &[
    HookEvent {
        event: "SessionStart",
        matcher: Some("startup|resume"),
        action: Register,
    },
    HookEvent {
        event: "Stop",
        matcher: None,
        action: Register,
    },
    HookEvent {
        event: "SessionEnd",
        matcher: None,
        action: Deregister,
    },
];

/// Grok rejects matchers on lifecycle events, so `SessionStart` carries none.
pub const GROK_HOOKS: &[HookEvent] = &[
    HookEvent {
        event: "SessionStart",
        matcher: None,
        action: Register,
    },
    HookEvent {
        event: "Stop",
        matcher: None,
        action: Register,
    },
    HookEvent {
        event: "SessionEnd",
        matcher: None,
        action: Deregister,
    },
];

pub const START_STOP_HOOKS: &[HookEvent] = &[
    HookEvent {
        event: "SessionStart",
        matcher: None,
        action: Register,
    },
    HookEvent {
        event: "Stop",
        matcher: None,
        action: Register,
    },
];

pub const CODEX_ACTIVITY_HOOKS: &[HookEvent] = &[
    HookEvent {
        event: "UserPromptSubmit",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PreToolUse",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PostToolUse",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PermissionRequest",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "Stop",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "Interrupt",
        matcher: None,
        action: HookAction::Activity,
    },
];

pub const GROK_ACTIVITY_HOOKS: &[HookEvent] = &[
    HookEvent {
        event: "UserPromptSubmit",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PreToolUse",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PostToolUse",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "PostToolUseFailure",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "Stop",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "StopFailure",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "StopCancelled",
        matcher: None,
        action: HookAction::Activity,
    },
    HookEvent {
        event: "Notification",
        matcher: None,
        action: HookAction::Activity,
    },
];

/// How session-guard installs its register/deregister hooks into the harness.
pub enum Integration {
    /// Hook arrays inside a JSON settings file.
    JsonSettings {
        path: ToolPath,
        namespace: Option<&'static str>,
        retired_toml: Option<&'static str>,
        events: &'static [HookEvent],
        register: &'static str,
        deregister: &'static str,
    },
    /// A hooks directory holding a companion script and a JSON manifest.
    ScriptDir {
        path: ToolPath,
        events: &'static [HookEvent],
        script_name: &'static str,
        script: &'static str,
        manifest_name: &'static str,
        deregister: &'static str,
    },
    /// A plugin module dropped into a plugin directory.
    PluginFile {
        path: ToolPath,
        name: &'static str,
        source: &'static str,
        /// Files earlier releases installed, relative to `path`; an install
        /// removes them so the tool does not load a stale copy.
        retired: &'static [&'static str],
    },
    /// No hooks: the daemon's process scan records the session.
    ProcessScan,
}

/// How the crash-recovery scan finds sessions the hooks never recorded.
pub enum Discovery {
    /// Recursive `*.jsonl` transcripts under the harness home.
    Jsonl {
        root: &'static [&'static str],
        /// Session id from the native transcript path.
        session_id_from_path: fn(&Path) -> Option<String>,
        metadata: Option<MetadataReader>,
        /// Optional gate: reject transcripts that never held a terminal tab.
        accept: Option<fn(&Path, &str) -> bool>,
    },
    /// `<root>/<cwd>/<session>/<file>` directories holding a JSON summary.
    SummaryDirs {
        root: &'static [&'static str],
        file: &'static str,
        read: fn(&Path) -> Result<Option<SessionMetadata>>,
    },
    /// Sessions leave no per-session file to find (`OpenCode` keeps them in sqlite).
    Opaque,
}

pub struct ThreadServer {
    pub is_server: fn(i32) -> bool,
    pub serving: fn(crate::Tool) -> Option<i32>,
    pub client: fn(&ServedThread) -> Result<Option<i32>>,
}

pub struct ServedThread<'a> {
    pub tool: crate::Tool,
    pub server: i32,
    pub session_id: &'a str,
}

/// A harness that can run a session with no terminal and show it in a tab
/// later.
pub struct Background {
    /// Resumes a session in the background; `{session_id}` is substituted.
    pub resume: &'static str,
    /// What a tab runs to show a background session, from its session id.
    pub attach: fn(&str) -> String,
}

pub struct Harness {
    pub activity_hooks: &'static [HookEvent],
    pub was_working: Option<fn(&crate::sessions::SessionRecord) -> bool>,
    /// Reads a live session's work state for the daemon to record, for a
    /// harness whose state is gone once its process exits.
    pub observe_activity:
        Option<fn(&crate::sessions::SessionRecord) -> Option<crate::continuation::Activity>>,
    /// Rebuilds a message the user sent that never reached the transcript, so
    /// the restore can send it again.
    pub lost_message: Option<fn(&crate::sessions::SessionRecord) -> Option<String>>,
    /// An environment assignment under which the tool re-runs a turn that was
    /// cut off, when it resumes. A restore sets it in place of sending
    /// `continue`, which the transcript would show as the user's own words.
    pub continues_with: Option<&'static str>,
    /// Wire name: the `--tool` value, and how sessions are stored on disk.
    pub id: &'static str,
    /// Name for human-facing output.
    pub display_name: &'static str,
    /// Executable that must exist in PATH before hooks are installed.
    pub binary: &'static str,
    /// The harness config/state root. Sessions running inside it are internal
    /// tool activity, never user project sessions.
    pub home: ToolPath,
    /// Resume template; `{session_id}` is substituted.
    pub resume: &'static str,
    pub discovery: Discovery,
    pub integration: Integration,
    /// Recovers a live session id from a process that never fired a hook.
    pub session_id_from_process: Option<fn(&ProcInfo) -> Option<String>>,
    /// Resolves native process ownership when argv alone cannot identify a recoverable frontend.
    pub discover_process: Option<ProcessDiscovery>,
    pub is_unused_spare: Option<fn(&Path, &str) -> bool>,
    /// Environment variable a live session exports carrying its own id.
    pub session_id_env: Option<&'static str>,
    pub accept_hook_process: Option<fn(i32) -> bool>,
    pub thread_server: Option<ThreadServer>,
    /// Recognizes the harness's own process. Defaults to matching `binary`
    /// against the executable name when the harness needs nothing cleverer.
    pub identifies_process: Option<fn(&ProcInfo) -> bool>,
    /// Printed after a successful hook install, when the harness needs a word.
    pub resume_flags: Option<fn(&crate::sessions::SessionRecord) -> String>,
    pub asks_for_status_once: Option<&'static str>,
    pub install_note: Option<&'static str>,
    /// Restores into the background while the terminal cannot take a tab.
    pub background: Option<Background>,
}

pub static HARNESSES: &[Harness] = &[
    Harness {
        id: "claude",
        activity_hooks: &[],
        was_working: Some(crate::continuation::claude_was_working),
        observe_activity: Some(crate::continuation::claude_activity),
        lost_message: Some(crate::continuation::claude_lost_message),
        // Undocumented and internal to Claude Code, read from its bundle.
        continues_with: Some("CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1"),
        display_name: "Claude Code",
        binary: "claude",
        home: ToolPath {
            env: Some("CLAUDE_CONFIG_DIR"),
            default: &[".claude"],
            suffix: &[],
        },
        resume: "claude --resume {session_id}",
        discovery: Discovery::Jsonl {
            root: &["projects"],
            session_id_from_path: |path| Some(path.file_stem()?.to_str()?.to_string()),
            metadata: None,
            accept: Some(crate::transcripts::claude_has_terminal_frontend),
        },
        integration: Integration::JsonSettings {
            namespace: None,
            retired_toml: None,
            path: ToolPath {
                env: Some("CLAUDE_CONFIG_DIR"),
                default: &[".claude"],
                suffix: &["settings.json"],
            },
            events: STANDARD_HOOKS,
            register: CLAUDE_REGISTER,
            deregister: CLAUDE_DEREGISTER,
        },
        session_id_env: Some("CLAUDE_CODE_SESSION_ID"),
        accept_hook_process: None,
        thread_server: None,
        identifies_process: Some(crate::scan::is_claude_session_process),
        session_id_from_process: Some(crate::scan::claude_session_id_from_process),
        discover_process: None,
        is_unused_spare: Some(crate::scan::claude_is_unused_spare),
        resume_flags: Some(crate::resume_model::claude_flags),
        asks_for_status_once: Some("claude-code"),
        install_note: None,
        background: Some(Background {
            resume: "claude --bg --resume {session_id}",
            attach: claude_attach,
        }),
    },
    Harness {
        id: "codex",
        activity_hooks: CODEX_ACTIVITY_HOOKS,
        was_working: Some(crate::continuation::codex_was_working),
        observe_activity: None,
        lost_message: None,
        continues_with: None,
        display_name: "Codex",
        binary: "codex",
        home: ToolPath {
            env: Some("CODEX_HOME"),
            default: &[".codex"],
            suffix: &[],
        },
        resume: "codex resume {session_id}",
        discovery: Discovery::Jsonl {
            root: &["sessions"],
            // `rollout-<timestamp>-<uuid>.jsonl`: the id is the trailing uuid.
            session_id_from_path: |path| {
                let stem = path.file_stem()?.to_str()?;
                stem.len()
                    .checked_sub(36)
                    .and_then(|start| stem.get(start..))
                    .map(ToOwned::to_owned)
            },
            metadata: None,
            accept: Some(crate::transcripts::codex_rollout_has_terminal_frontend),
        },
        integration: Integration::JsonSettings {
            namespace: None,
            retired_toml: Some("config.toml"),
            path: ToolPath {
                env: Some("CODEX_HOME"),
                default: &[".codex"],
                suffix: &["hooks.json"],
            },
            events: STANDARD_HOOKS,
            register: CODEX_REGISTER,
            deregister: CODEX_DEREGISTER,
        },
        session_id_env: Some("CODEX_THREAD_ID"),
        accept_hook_process: Some(crate::codex_server::accepts_hook),
        thread_server: Some(ThreadServer {
            is_server: crate::codex_server::is_server,
            serving: crate::codex_server::serving,
            client: crate::codex_server::client,
        }),
        identifies_process: None,
        session_id_from_process: None,
        discover_process: Some(crate::codex_server::resumed_session),
        is_unused_spare: None,
        resume_flags: None,
        asks_for_status_once: None,
        install_note: Some(
            "Codex asks once to trust new or changed hooks on the next interactive launch; they do not run until approved.",
        ),
        background: None,
    },
    Harness {
        id: "grok",
        activity_hooks: GROK_ACTIVITY_HOOKS,
        was_working: Some(crate::continuation::activity_was_working),
        observe_activity: None,
        lost_message: None,
        continues_with: None,
        display_name: "Grok",
        binary: "grok",
        home: ToolPath {
            env: Some("GROK_HOME"),
            default: &[".grok"],
            suffix: &[],
        },
        resume: "grok --resume {session_id}",
        discovery: Discovery::SummaryDirs {
            root: &["sessions"],
            file: "summary.json",
            read: crate::transcripts::read_grok_summary,
        },
        integration: Integration::ScriptDir {
            path: ToolPath {
                env: Some("GROK_HOME"),
                default: &[".grok"],
                suffix: &["hooks"],
            },
            events: GROK_HOOKS,
            script_name: GROK_REGISTER_SCRIPT_NAME,
            script: GROK_REGISTER_SCRIPT,
            manifest_name: GROK_HOOKS_FILE_NAME,
            deregister: GROK_DEREGISTER,
        },
        session_id_env: Some("GROK_SESSION_ID"),
        accept_hook_process: Some(grok_accepts_hook),
        thread_server: None,
        identifies_process: Some(grok_process),
        session_id_from_process: None,
        discover_process: None,
        is_unused_spare: None,
        resume_flags: None,
        asks_for_status_once: None,
        install_note: Some(
            "Grok's shared leader does not expose a verified terminal owner; only direct interactive processes register for terminal recovery.",
        ),
        background: None,
    },
    Harness {
        id: "opencode",
        activity_hooks: &[],
        was_working: None,
        observe_activity: None,
        lost_message: None,
        continues_with: None,
        display_name: "OpenCode",
        binary: "opencode",
        // OpenCode splits config (~/.config/opencode) from state; the state
        // root is where internal activity would run.
        home: ToolPath {
            env: None,
            default: &[".local", "share", "opencode"],
            suffix: &[],
        },
        resume: "opencode --session {session_id}",
        discovery: Discovery::Opaque,
        integration: Integration::PluginFile {
            path: ToolPath {
                env: Some("OPENCODE_CONFIG_DIR"),
                default: &[".config", "opencode"],
                suffix: &["plugins", "session-guard"],
            },
            name: OPENCODE_PLUGIN_NAME,
            source: OPENCODE_PLUGIN,
            retired: &["../../plugin/session-guard.js"],
        },
        session_id_env: None,
        accept_hook_process: None,
        thread_server: None,
        identifies_process: None,
        session_id_from_process: None,
        discover_process: None,
        is_unused_spare: None,
        resume_flags: None,
        asks_for_status_once: None,
        install_note: None,
        background: None,
    },
    Harness {
        id: "muse",
        activity_hooks: &[],
        was_working: None,
        observe_activity: None,
        lost_message: None,
        continues_with: None,
        display_name: "Muse Code",
        binary: "muse",
        home: ToolPath {
            env: Some("XDG_DATA_HOME"),
            default: &[".local", "share"],
            suffix: &["muse"],
        },
        resume: "muse resume {session_id}",
        discovery: Discovery::Jsonl {
            root: &["sessions"],
            session_id_from_path: |path| {
                (path.file_name()?.to_str()? == "session.jsonl")
                    .then(|| path.parent()?.file_name()?.to_str().map(ToOwned::to_owned))?
            },
            metadata: Some(crate::transcripts::read_muse_metadata),
            accept: Some(crate::transcripts::muse_has_terminal_frontend),
        },
        integration: Integration::JsonSettings {
            path: ToolPath {
                env: Some("XDG_CONFIG_HOME"),
                default: &[".config"],
                suffix: &["muse", "settings.json"],
            },
            namespace: None,
            retired_toml: None,
            events: START_STOP_HOOKS,
            register: "@SESSION_GUARD@ register --tool muse --pid \"$PPID\"",
            deregister: "@SESSION_GUARD@ deregister",
        },
        session_id_env: Some("MUSE_SESSION_ID"),
        accept_hook_process: Some(muse_accepts_hook),
        thread_server: None,
        identifies_process: Some(muse_process),
        session_id_from_process: None,
        discover_process: None,
        is_unused_spare: None,
        resume_flags: None,
        asks_for_status_once: None,
        install_note: Some("Muse Code reloads its hooks when a session starts or resumes."),
        background: None,
    },
    Harness {
        id: "antigravity",
        activity_hooks: &[],
        was_working: None,
        observe_activity: None,
        lost_message: None,
        continues_with: None,
        display_name: "Antigravity",
        binary: "agy",
        home: ToolPath {
            env: None,
            default: &[".gemini", "antigravity-cli"],
            suffix: &[],
        },
        resume: "agy --conversation {session_id}",
        discovery: Discovery::Jsonl {
            root: &["brain"],
            session_id_from_path: |path| {
                (path.file_name()?.to_str()? == "transcript.jsonl").then(|| {
                    path.parent()?
                        .parent()?
                        .parent()?
                        .file_name()?
                        .to_str()
                        .map(ToOwned::to_owned)
                })?
            },
            metadata: Some(crate::transcripts::read_antigravity_metadata),
            accept: None,
        },
        integration: Integration::JsonSettings {
            path: ToolPath {
                env: None,
                default: &[".gemini", "config"],
                suffix: &["hooks.json"],
            },
            namespace: Some("session-guard"),
            retired_toml: None,
            events: START_STOP_HOOKS,
            register: "@SESSION_GUARD@ register --tool antigravity --pid \"$PPID\"",
            deregister: "@SESSION_GUARD@ deregister",
        },
        session_id_env: None,
        accept_hook_process: Some(antigravity_accepts_hook),
        thread_server: None,
        identifies_process: Some(antigravity_process),
        session_id_from_process: None,
        discover_process: None,
        is_unused_spare: None,
        resume_flags: None,
        asks_for_status_once: None,
        install_note: None,
        background: None,
    },
];

fn muse_process(process: &ProcInfo) -> bool {
    if !process.command.contains("muse") {
        return false;
    }
    let arguments = crate::process::process_arguments(process.pid);
    let program = arguments
        .as_ref()
        .and_then(|arguments| arguments.first())
        .and_then(|name| Path::new(name).file_name())
        .and_then(|name| name.to_str());
    program.is_some_and(|name| name == "muse" || name.starts_with("muse-bin-"))
}

fn antigravity_process(process: &ProcInfo) -> bool {
    if !process.command.contains("agy") {
        return false;
    }
    let arguments = crate::process::process_arguments(process.pid);
    let program = arguments
        .as_ref()
        .and_then(|arguments| arguments.first())
        .and_then(|name| Path::new(name).file_name())
        .and_then(|name| name.to_str());
    program == Some("agy")
}

fn interactive_arguments(
    arguments: &[String],
    commands: &[&str],
    values: &[&str],
    headless: &[&str],
) -> bool {
    let mut arguments = arguments.iter().skip(1);
    while let Some(argument) = arguments.next() {
        let name = argument
            .split_once('=')
            .map_or(argument.as_str(), |(name, _)| name);
        if headless.contains(&name) {
            return false;
        }
        if argument == "--" {
            return true;
        }
        if argument.starts_with('-') {
            if values.contains(&name) && !argument.contains('=') {
                let _ = arguments.next();
            }
        } else {
            return !commands.contains(&argument.as_str());
        }
    }
    true
}

fn grok_accepts_hook(pid: i32) -> bool {
    grok_launch(pid).is_some_and(|launch| grok_accepts_arguments(&launch.arguments))
}

fn grok_process(process: &ProcInfo) -> bool {
    process.command.contains("grok") && grok_launch(process.pid).is_some()
}

fn grok_launch(pid: i32) -> Option<crate::process::ProcessLaunch> {
    let launch = crate::process::process_launch(pid)?;
    let home = crate::paths::home_dir().ok()?;
    (!launch.arguments.is_empty() && grok_executable(&launch.executable, &home)).then_some(launch)
}

fn grok_executable(path: &Path, home: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name == "grok" {
        return true;
    }
    let Ok(downloads) = home.join(".grok/downloads").canonicalize() else {
        return false;
    };
    name.starts_with("grok-") && path.parent() == Some(downloads.as_path())
}

fn grok_accepts_arguments(arguments: &[String]) -> bool {
    let values = &[
        "--add-dir",
        "--agent",
        "--agents",
        "--allow",
        "--allowedTools",
        "--allowed-tools",
        "--cwd",
        "--debug-file",
        "--deny",
        "--disallowed-tools",
        "--disallowedTools",
        "--json-schema",
        "--leader-socket",
        "--model",
        "-m",
        "--max-turns",
        "--output-format",
        "--permission-mode",
        "--reasoning-effort",
        "--effort",
        "--resume",
        "-r",
        "--rules",
        "--session-id",
        "-s",
        "--sandbox",
        "--system-prompt",
        "--system-prompt-file",
        "--system-prompt-override",
        "--tools",
        "--worktree",
        "-w",
        "--worktree-ref",
        "--ref",
    ];
    let switches = &[
        "--always-approve",
        "--continue",
        "--debug",
        "--disable-web-search",
        "--fork-session",
        "--fullscreen",
        "--include-partial-messages",
        "--memory-flush",
        "--minimal",
        "--no-alt-screen",
        "--no-leader",
        "--no-memory",
        "--no-plan",
        "--no-subagents",
        "--oauth",
        "--restore-code",
        "--verbatim",
    ];
    let commands = &[
        "agent",
        "clone",
        "completions",
        "doctor",
        "du",
        "disk-usage",
        "export",
        "help",
        "inspect",
        "leader",
        "login",
        "logout",
        "mcp",
        "memory",
        "models",
        "plugin",
        "sessions",
        "setup",
        "trace",
        "update",
        "usage",
        "version",
        "v",
        "worker",
        "worktree",
        "wrap",
    ];
    let mut remaining = arguments.iter().skip(1).peekable();
    let mut prompt = false;
    while let Some(argument) = remaining.next() {
        if argument == "--" {
            return true;
        }
        if argument.starts_with("--") {
            let (name, value) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(name, value)| {
                    (name, Some(value))
                });
            if values.contains(&name) {
                if value.is_none() {
                    if matches!(name, "--resume" | "--worktree") {
                        if remaining.peek().is_some_and(|next| !next.starts_with('-')) {
                            let _ = remaining.next();
                        }
                    } else if remaining.next().is_none() {
                        return false;
                    }
                }
            } else if !switches.contains(&name) {
                return false;
            }
        } else if let Some(short) = argument.strip_prefix('-') {
            let mut flags = short.chars().peekable();
            while let Some(flag) = flags.next() {
                match flag {
                    'c' => {}
                    'm' | 's' => {
                        if flags.peek().is_none() && remaining.next().is_none() {
                            return false;
                        }
                        break;
                    }
                    'r' | 'w' => {
                        if flags.peek().is_none()
                            && remaining.peek().is_some_and(|next| !next.starts_with('-'))
                        {
                            let _ = remaining.next();
                        }
                        break;
                    }
                    _ => return false,
                }
            }
        } else {
            if !prompt && commands.contains(&argument.as_str()) {
                return false;
            }
            prompt = true;
        }
    }
    true
}

fn muse_accepts_hook(pid: i32) -> bool {
    crate::process::process_arguments(pid).is_some_and(|arguments| {
        arguments
            .first()
            .and_then(|program| Path::new(program).file_name())
            .and_then(|program| program.to_str())
            .is_some_and(|program| program == "muse" || program.starts_with("muse-bin-"))
            && muse_accepts_arguments(&arguments)
    })
}

fn muse_accepts_arguments(arguments: &[String]) -> bool {
    !arguments.get(1).is_some_and(|argument| {
        matches!(
            argument.as_str(),
            "exec"
                | "serve"
                | "acp"
                | "schema"
                | "sessions"
                | "session-message"
                | "auth"
                | "usage"
                | "login"
                | "logout"
                | "config"
                | "export"
                | "trace"
                | "skills"
                | "plugins"
                | "mcp"
                | "sandbox"
                | "init"
                | "model-profile"
                | "voice"
                | "attach"
        )
    })
}

fn antigravity_accepts_hook(pid: i32) -> bool {
    crate::process::process_arguments(pid).is_some_and(|arguments| {
        arguments
            .first()
            .and_then(|program| Path::new(program).file_name())
            .is_some_and(|program| program == "agy")
            && antigravity_accepts_arguments(&arguments)
    })
}

fn antigravity_accepts_arguments(arguments: &[String]) -> bool {
    interactive_arguments(
        arguments,
        &[
            "acp",
            "models",
            "conversations",
            "usage",
            "update",
            "mcp",
            "plugin",
            "plugins",
            "help",
            "install",
            "remote-control",
            "agents",
            "agent",
            "changelog",
            "mic-serve",
            "server",
            "agentview",
        ],
        &[
            "--model",
            "--effort",
            "--agent",
            "--settings",
            "--add-dir",
            "--project",
            "--conversation",
            "--resume",
            "-r",
            "--mode",
            "--log-file",
            "--prompt-interactive",
            "-i",
            "--output-format",
            "--input-format",
            "--json-schema",
            "--print-timeout",
            "--hub-port",
        ],
        &["--print", "-p", "--prompt", "--hub"],
    )
}

impl Harness {
    /// Whether this process is an instance of the harness.
    pub fn owns_process(&self, process: &ProcInfo) -> bool {
        if let Some(identifies) = self.identifies_process {
            return identifies(process);
        }
        process
            .command
            .split_whitespace()
            .next()
            .and_then(|executable| Path::new(executable).file_name())
            .and_then(|name| name.to_str())
            == Some(self.binary)
    }
}

/// Terminal editors, restored by replaying the command they were launched
/// with. Kept out of `HARNESSES`, which lists agent CLIs: those own the Cargo
/// builds beneath them and take hooks, and an editor does neither.
pub static EDITOR: Harness = Harness {
    id: "editor",
    activity_hooks: &[],
    was_working: None,
    observe_activity: None,
    lost_message: None,
    continues_with: None,
    display_name: "editor",
    binary: "hx",
    home: ToolPath {
        env: None,
        default: &[],
        suffix: &[],
    },
    resume: "{command}",
    discovery: Discovery::Opaque,
    integration: Integration::ProcessScan,
    session_id_env: None,
    accept_hook_process: None,
    thread_server: None,
    identifies_process: Some(crate::scan::is_editor_process),
    session_id_from_process: None,
    discover_process: None,
    is_unused_spare: None,
    resume_flags: None,
    asks_for_status_once: None,
    install_note: None,
    background: None,
};

// `claude --bg` names a session by the first eight characters of its id.
fn claude_attach(session_id: &str) -> String {
    format!(
        "claude attach {}",
        session_id.get(..8).unwrap_or(session_id)
    )
}

pub fn find(id: &str) -> Option<&'static Harness> {
    HARNESSES
        .iter()
        .chain(std::iter::once(&EDITOR))
        .find(|harness| harness.id == id)
}

/// Harness names for help and error text, e.g. "Claude Code, Codex, or Grok".
pub fn name_list() -> String {
    let names: Vec<&str> = HARNESSES
        .iter()
        .map(|harness| harness.display_name)
        .collect();
    match names.split_last() {
        Some((last, [])) => (*last).to_string(),
        Some((last, rest)) => format!("{}, or {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{HARNESSES, Integration, name_list};
    use std::path::Path;

    #[test]
    fn ids_and_binaries_are_unique() {
        let mut ids: Vec<&str> = HARNESSES.iter().map(|harness| harness.id).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "harness ids must be unique");
    }

    #[test]
    fn every_resume_template_names_the_session() {
        for harness in HARNESSES {
            assert!(
                harness.resume.contains("{session_id}"),
                "{} resume template must interpolate {{session_id}}",
                harness.id
            );
        }
    }

    #[test]
    fn every_hook_integration_can_name_its_commands() {
        for harness in HARNESSES {
            let events = match &harness.integration {
                Integration::JsonSettings { events, .. }
                | Integration::ScriptDir { events, .. } => events,
                Integration::PluginFile { .. } | Integration::ProcessScan => continue,
            };
            assert!(
                !events.is_empty(),
                "{} installs hooks but declares no events",
                harness.id
            );
        }
    }

    #[test]
    fn every_path_resolves() {
        for harness in HARNESSES {
            assert!(harness.home.resolve().is_ok(), "{} home", harness.id);
            let path = match &harness.integration {
                Integration::JsonSettings { path, .. }
                | Integration::ScriptDir { path, .. }
                | Integration::PluginFile { path, .. } => path,
                Integration::ProcessScan => continue,
            };
            assert!(path.resolve().is_ok(), "{} integration path", harness.id);
        }
    }

    /// The hook commands are shell held in Rust string literals, so a careless
    /// edit to the Rust around them can leak into the command and ship a
    /// broken hook. Rust syntax inside one is always that mistake.
    #[test]
    fn payloads_contain_no_rust_syntax() {
        let payloads = [
            ("CLAUDE_REGISTER", super::CLAUDE_REGISTER),
            ("CLAUDE_DEREGISTER", super::CLAUDE_DEREGISTER),
            ("CODEX_REGISTER", super::CODEX_REGISTER),
            ("CODEX_DEREGISTER", super::CODEX_DEREGISTER),
            ("GROK_DEREGISTER", super::GROK_DEREGISTER),
        ];
        for (name, payload) in payloads {
            for marker in ["pub(crate)", "&'static str", "-> Result<"] {
                assert!(
                    !payload.contains(marker),
                    "{name} contains Rust syntax {marker:?}"
                );
            }
        }
    }

    #[test]
    fn name_list_reads_as_a_sentence() {
        assert_eq!(
            name_list(),
            "Claude Code, Codex, Grok, OpenCode, Muse Code, or Antigravity"
        );
    }

    #[test]
    fn native_hook_modes_preserve_prompt_and_option_boundaries() {
        let arguments = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>()
        };
        assert!(super::muse_accepts_arguments(&arguments(&[
            "muse",
            "Please explain exec and usage"
        ])));
        for arguments in [
            arguments(&["muse", "--provider", "echo", "exec"]),
            arguments(&["muse", "--provider=echo", "serve"]),
            arguments(&["muse", "--", "exec"]),
            arguments(&["muse", "resume", "session-id"]),
        ] {
            assert!(super::muse_accepts_arguments(&arguments), "{arguments:?}");
        }
        for command in ["exec", "serve", "acp", "sessions", "attach"] {
            assert!(!super::muse_accepts_arguments(&arguments(&[
                "muse",
                command,
                "--provider",
                "echo"
            ])));
        }
        assert!(super::antigravity_accepts_arguments(&arguments(&[
            "agy",
            "--prompt-interactive",
            "usage"
        ])));
        assert!(!super::antigravity_accepts_arguments(&arguments(&[
            "agy",
            "--print=probe"
        ])));
        for rejected in [
            &["agy", "acp"][..],
            &["agy", "server"],
            &["agy", "--add-dir", "/work", "server", "run"],
            &["agy", "agentview"],
            &["agy", "agentview", "--needs-you"],
            &["agy", "--hub"],
            &["agy", "--hub-port", "4400", "--hub"],
        ] {
            assert!(
                !super::antigravity_accepts_arguments(&arguments(rejected)),
                "{rejected:?}"
            );
        }
        assert!(super::antigravity_accepts_arguments(&arguments(&[
            "agy",
            "--server",
            "--hub-port",
            "4400"
        ])));
    }

    #[test]
    fn grok_recovery_accepts_native_tuis_and_not_shared_backends() {
        let arguments = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>()
        };
        for values in [
            vec!["grok"],
            vec!["grok", "--resume", "session-id"],
            vec!["grok", "--no-leader"],
            vec!["grok", "--cwd", "/work", "--session-id", "session-id"],
            vec!["grok", "Explain -p and --single without running them"],
            vec!["grok", "--rules=-p", "explain", "agent"],
            vec!["grok", "--rules=--leader", "explain"],
            vec!["grok", "Explain --leader without enabling it"],
            vec!["grok", "explain", "agent"],
            vec!["grok", "--", "-p"],
            vec!["grok", "--", "--leader"],
        ] {
            assert!(
                super::grok_accepts_arguments(&arguments(&values)),
                "{values:?}"
            );
        }
        for values in [
            vec!["grok", "agent", "leader", "--relay-on-demand"],
            vec!["grok", "--leader"],
            vec!["grok", "explain", "--leader"],
            vec!["grok", "--cwd", "/work", "agent", "leader"],
            vec!["grok", "-p", "probe"],
            vec!["grok", "-pprobe"],
            vec!["grok", "-cp", "probe"],
            vec!["grok", "hello", "-p"],
            vec!["grok", "--resume", "-p", "probe"],
            vec!["grok", "--single=probe"],
            vec!["grok", "--prompt-file", "/work/prompt"],
            vec!["grok", "--prompt-json", "[]"],
            vec!["grok", "--unknown-new-mode"],
        ] {
            assert!(
                !super::grok_accepts_arguments(&arguments(&values)),
                "{values:?}"
            );
        }
    }

    #[test]
    fn grok_uses_owned_native_downloads_instead_of_the_argv_zero_label() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let downloads = home.join(".grok/downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let native = downloads
            .canonicalize()
            .unwrap()
            .join("grok-1.0.106-macos-aarch64");
        assert!(super::grok_executable(&native, &home));
        assert!(super::grok_executable(
            Path::new("/usr/local/bin/grok"),
            &home
        ));
        assert!(!super::grok_executable(
            Path::new("/tmp/grok-1.0.106-macos-aarch64"),
            &home
        ));
        assert!(!super::grok_executable(&downloads.join("not-grok"), &home));
    }
}
