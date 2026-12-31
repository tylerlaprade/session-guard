use crate::TerminalKind;
use crate::commands;
use crate::paths;
use crate::process;
use anyhow::{Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const DAEMON_LOOKS: u32 = 200;
const DAEMON_LOOK_INTERVAL: Duration = Duration::from_millis(50);

pub fn run(terminal: Option<TerminalKind>) -> Result<()> {
    let terminal = terminal
        .or_else(|| commands::daemon::configured_terminal().ok())
        .or_else(|| {
            TerminalKind::from_environment(
                std::env::var("TERM").ok().as_deref(),
                std::env::var("TERM_PROGRAM").ok().as_deref(),
            )
        })
        .context(
            "could not tell which terminal you use; name it, as in: session-guard install --terminal ghostty",
        )?;
    run_with_readers(terminal, &running_readers()?)
}

pub(crate) fn run_with_readers(terminal: TerminalKind, readers: &[(i32, String)]) -> Result<()> {
    ensure_terminal_available(terminal)?;
    let plist = paths::launch_agent_plist()?;
    let contents = launch_agent_plist(&std::env::current_exe()?, &paths::daemon_log()?);
    let unchanged = fs::read(&plist).is_ok_and(|bytes| bytes == contents.as_bytes());
    let keep_reader = unchanged
        && readers.len() == 1
        && commands::daemon::configured_terminal().ok() == Some(terminal)
        && launch_agent_loaded()?
        && commands::daemon::reader_is_ready(&[])?;
    if !keep_reader {
        stop_previous_daemon(readers)?;
        let config_dir = paths::config_dir()?;
        fs::create_dir_all(&config_dir)
            .with_context(|| format!("failed to create {}", config_dir.display()))?;
        fs::write(paths::terminal_file()?, format!("{}\n", terminal.as_str()))
            .context("failed to write terminal choice")?;
        sessions_store_init()?;
        if !unchanged {
            write_launch_agent(&plist, &contents)?;
        }
        load_launch_agent(&plist)?;
        wait_for_current_daemon(readers)?;
    }
    let hook_report = commands::install_hooks::install_all()?;

    println!("session-guard installed");
    println!("Terminal: {terminal}");
    for line in hook_report {
        println!("{line}");
    }
    if terminal == TerminalKind::Alacritty {
        println!("Alacritty has no tab control API; restores will open new windows.");
    }
    println!("LaunchAgent: {}", paths::launch_agent_plist()?.display());
    println!("Daemon log: {}", paths::daemon_log()?.display());
    Ok(())
}

fn sessions_store_init() -> Result<()> {
    crate::sessions::ensure_store(&paths::sessions_file()?)
}

fn ensure_terminal_available(terminal: TerminalKind) -> Result<()> {
    let available = match terminal {
        TerminalKind::Ghostty => app_exists("Ghostty"),
        TerminalKind::Iterm2 => app_exists("iTerm") || app_exists("iTerm2"),
        TerminalKind::Terminal => app_exists("Terminal"),
        TerminalKind::Kitty => process::command_exists("kitty"),
        TerminalKind::Wezterm => process::command_exists("wezterm"),
        TerminalKind::Alacritty => process::command_exists("alacritty"),
        TerminalKind::Rex => crate::adapters::rex::executable().is_ok(),
    };

    if !available {
        anyhow::bail!("{terminal} is not installed or is not available in PATH");
    }

    Ok(())
}

fn app_exists(name: &str) -> bool {
    Command::new("open")
        .args(["-Ra", name])
        .status()
        .is_ok_and(|status| status.success())
}

fn write_launch_agent(plist: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    fs::write(plist, contents).with_context(|| format!("failed to write {}", plist.display()))?;
    fs::set_permissions(plist, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("failed to set permissions on {}", plist.display()))?;
    Ok(())
}

fn launch_agent_plist(executable: &Path, log_path: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.tylerlaprade.session-guard</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{}</string>
  <key>StandardErrorPath</key>
  <string>{}</string>
</dict>
</plist>
"#,
        xml_escape(&executable.display().to_string()),
        xml_escape(&log_path.display().to_string()),
        xml_escape(&log_path.display().to_string()),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn load_launch_agent(plist: &Path) -> Result<()> {
    let status = Command::new("launchctl")
        .arg("load")
        .arg(plist)
        .status()
        .context("failed to run launchctl load")?;

    if !status.success() {
        anyhow::bail!("launchctl load failed with status {status}");
    }

    Ok(())
}

pub(crate) fn running_readers() -> Result<Vec<(i32, String)>> {
    let current = std::env::current_exe()?;
    let home = paths::home_dir()?;
    let mut readers = Vec::new();
    for candidate in process::list_processes()? {
        if !candidate.command.contains("session-guard")
            && !current
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| candidate.command.contains(name))
        {
            continue;
        }
        let Some(arguments) = process::process_arguments(candidate.pid) else {
            continue;
        };
        let executable = arguments
            .first()
            .and_then(|value| Path::new(value).file_name());
        if arguments.get(1).map(String::as_str) != Some("daemon")
            || !(executable == current.file_name()
                || executable.is_some_and(|name| name == "session-guard"))
        {
            continue;
        }
        let [owner_home] = process::process_environment_variables(candidate.pid, ["HOME"]);
        if owner_home.as_deref().map(Path::new) != Some(home.as_path()) {
            continue;
        }
        readers.push((
            candidate.pid,
            process::process_start_identity(candidate.pid)?,
        ));
    }
    Ok(readers)
}

pub(crate) fn launch_agent_loaded() -> Result<bool> {
    let job = format!("gui/{}/com.tylerlaprade.session-guard", unsafe {
        libc::geteuid()
    });
    Ok(Command::new("launchctl")
        .args(["print", &job])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to inspect the installed session-guard LaunchAgent")?
        .success())
}

fn stop_previous_daemon(readers: &[(i32, String)]) -> Result<()> {
    if launch_agent_loaded()? {
        let status = Command::new("launchctl")
            .arg("unload")
            .arg(paths::launch_agent_plist()?)
            .status()?;
        if !status.success() {
            anyhow::bail!("could not unload the previous daemon; hooks were not changed");
        }
    }
    for (pid, started) in readers {
        match process::process_identity_status(*pid, started) {
            process::ProcessIdentityStatus::Gone => {}
            process::ProcessIdentityStatus::Unknown => {
                anyhow::bail!("could not verify previous daemon {pid}; hooks were not changed")
            }
            process::ProcessIdentityStatus::Alive => {
                if unsafe { libc::kill(*pid, libc::SIGTERM) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error.into());
                    }
                }
            }
        }
    }
    for _ in 0..DAEMON_LOOKS {
        if readers.iter().all(|(pid, started)| {
            process::process_identity_status(*pid, started) == process::ProcessIdentityStatus::Gone
        }) {
            return Ok(());
        }
        thread::sleep(DAEMON_LOOK_INTERVAL);
    }
    anyhow::bail!("previous daemon has not stopped; hooks were not changed")
}

fn wait_for_current_daemon(previous: &[(i32, String)]) -> Result<()> {
    for _ in 0..DAEMON_LOOKS {
        if commands::daemon::reader_is_ready(previous)? {
            return Ok(());
        }
        thread::sleep(DAEMON_LOOK_INTERVAL);
    }
    anyhow::bail!("the new daemon did not start; new hooks were not published")
}
