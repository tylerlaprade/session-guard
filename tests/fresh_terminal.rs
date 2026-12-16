mod common;

use fs2::FileExt;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const STARTUP: &str = r"if [[ $ZSH_EVAL_CONTEXT == file && -o login && -o interactive &&
      -z $ZSH_EXECUTION_STRING && $TERM_PROGRAM == ghostty ]] &&
    (( ${+_ghostty_state} && _ghostty_state == 0 )); then
    session-guard shell-start
fi";

fn stand_in_ghostty_path() -> std::path::PathBuf {
    common::example("ghostty")
}

struct Terminal {
    home: tempfile::TempDir,
    master: Option<File>,
    child: Option<Child>,
    output: String,
    helpers: Vec<Child>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let foreground = self
                .master
                .as_ref()
                .map_or(-1, |master| unsafe { libc::tcgetpgrp(master.as_raw_fd()) });
            unsafe {
                if foreground > 0 {
                    libc::kill(-foreground, libc::SIGKILL);
                }
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
        }
        drop(self.master.take());
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
        for helper in &mut self.helpers {
            let _ = helper.kill();
            let _ = helper.wait();
        }
    }
}

impl Terminal {
    fn prepare() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let config = root.join(".config/session-guard");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(root.join("Library/LaunchAgents")).unwrap();
        fs::write(
            root.join("Library/LaunchAgents/com.tylerlaprade.session-guard.plist"),
            "installed",
        )
        .unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(config.join("terminal"), "ghostty\n").unwrap();
        fs::write(
            config.join("active-sessions.json"),
            json!([{
                "session_id":"first-session", "tool":"claude", "directory":root,
                "registered_at":"2020-01-01T00:00:00Z", "session_name":null,
                "state":"recoverable", "restore_pending":true,
                "shell_pid":2_147_483_647, "shell_pid_started_at":"Wed Jan 1 00:00:00 2020",
                "tab_position":[1,1]
            },{
                "session_id":"second-session", "tool":"codex", "directory":root,
                "registered_at":"2020-01-01T00:00:00Z", "session_name":null,
                "state":"recoverable", "restore_pending":true,
                "shell_pid":2_147_483_647, "shell_pid_started_at":"Wed Jan 1 00:00:00 2020",
                "tab_position":[1,2]
            }])
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("bin/osascript"), "#!/bin/sh\nprintf true\n").unwrap();
        fs::set_permissions(
            root.join("bin/osascript"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_session-guard"),
            root.join("bin/session-guard"),
        )
        .unwrap();
        fs::write(root.join(".zshrc"), format!("typeset -gi _ghostty_state=0\nclaude() {{ print -r -- \"RESUMED:$*\"; read -r answer; return 17; }}\n{STARTUP}\nPROMPT='FRESH_PROMPT> '\n")).unwrap();
        let mut terminal = Self {
            home,
            master: None,
            child: None,
            output: String::new(),
            helpers: Vec::new(),
        };
        let input = std::ffi::CString::new(
            terminal
                .home
                .path()
                .join("daemon")
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(input.as_ptr(), 0o600) }, 0);
        let daemon = Command::new("/bin/cat")
            .arg0("session-guard")
            .arg("daemon")
            .current_dir(terminal.home.path())
            .spawn()
            .unwrap();
        fs::write(config.join("daemon.pid"), format!("{}\n", daemon.id())).unwrap();
        terminal.helpers.push(daemon);
        terminal
    }

    fn open_tab(&mut self, queued: &[u8]) {
        self.open_shell(queued, Some(&["/bin/zsh -dil"]));
    }

    fn open_shell(&mut self, queued: &[u8], stand_in_ghostty: Option<&[&str]>) {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        for descriptor in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let fd = master.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            -1
        );
        master.write_all(queued).unwrap();
        let mut command = if let Some(terminals) = stand_in_ghostty {
            let mut ghostty = Command::new(stand_in_ghostty_path());
            ghostty.args(terminals);
            ghostty
        } else {
            let mut shell = Command::new("/bin/zsh");
            shell.arg("-dil");
            shell
        };
        command
            .env("HOME", self.home.path())
            .env("ZDOTDIR", self.home.path())
            .env("SHELL", "/bin/zsh")
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env("TERM_PROGRAM", "ghostty")
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.home.path().join("bin").display()
                ),
            )
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        self.child = Some(command.spawn().unwrap());
        self.master = Some(master);
    }

    fn offer_file(&self) -> std::path::PathBuf {
        self.home
            .path()
            .join(".config/session-guard/fresh-tab.json")
    }

    fn answer_offer(&self, answer: &Value) {
        let offer_file = self.offer_file();
        let lock_file = offer_file.with_extension("lock");
        Self::wait_for(
            "the tab's offer",
            || {
                let lock = match File::open(&lock_file) {
                    Ok(lock) => lock,
                    Err(error) if error.kind() == ErrorKind::NotFound => return false,
                    Err(error) => panic!("failed to open the tab offer lock: {error}"),
                };
                match lock.try_lock_exclusive() {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => return false,
                    Err(error) => panic!("failed to lock the tab offer: {error}"),
                }
                let contents = match fs::read(&offer_file) {
                    Ok(contents) => contents,
                    Err(error) if error.kind() == ErrorKind::NotFound => return false,
                    Err(error) => panic!("failed to read the tab offer: {error}"),
                };
                let mut offer: Value = serde_json::from_slice(&contents).unwrap();
                offer["answer"] = answer.clone();
                fs::write(&offer_file, offer.to_string()).unwrap();
                true
            },
            Duration::from_secs(5),
        );
    }

    fn wait_for(what: &str, done: impl Fn() -> bool, within: Duration) {
        let deadline = Instant::now() + within;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn until(&mut self, text: &str) {
        // A shared CI runner can take several seconds to start a login zsh.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.output.contains(text) {
            let mut buffer = [0; 4096];
            if let Ok(count) = self.master.as_mut().unwrap().read(&mut buffer) {
                self.output
                    .push_str(&String::from_utf8_lossy(&buffer[..count]));
            }
            assert!(
                Instant::now() < deadline,
                "expected {text:?}: {}",
                self.output
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn records(&self) -> Value {
        serde_json::from_slice(
            &fs::read(
                self.home
                    .path()
                    .join(".config/session-guard/active-sessions.json"),
            )
            .unwrap(),
        )
        .unwrap()
    }
}

#[test]
fn helpers_do_not_inherit_another_terminals_pty() {
    let mut terminal = Terminal::prepare();
    terminal.open_shell(b"", None);
    terminal.until("FRESH_PROMPT>");
    let descriptor = terminal.master.as_ref().unwrap().as_raw_fd().to_string();
    let status = Command::new("/bin/sh")
        .args(["-c", "test -t \"$1\"", "pty-check", &descriptor])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn a_filled_offer_runs_the_restore_in_the_fresh_tab() {
    let mut terminal = Terminal::prepare();
    terminal.open_tab(b"");
    terminal.answer_offer(&json!({"Launch": {
        "directory": terminal.home.path(),
        "command": "claude --resume first-session",
    }}));
    terminal.until("RESUMED:--resume first-session");
    assert!(!terminal.output.contains("FRESH_PROMPT>"));
    assert!(!terminal.offer_file().exists());
    terminal
        .master
        .as_mut()
        .unwrap()
        .write_all(b"done\n")
        .unwrap();
    terminal.until("FRESH_PROMPT>");
}

#[test]
fn queued_input_keeps_the_tab_for_the_shell_even_without_a_newline() {
    let mut terminal = Terminal::prepare();
    terminal.open_tab(b"print -r -- USER_INPUT_PRESERVED");
    terminal.until("FRESH_PROMPT>");
    assert!(!terminal.output.contains("RESUMED:"));
    assert!(!terminal.offer_file().exists());
    terminal.output.clear();
    terminal.master.as_mut().unwrap().write_all(b"\n").unwrap();
    terminal.until("\r\nUSER_INPUT_PRESERVED\r\n");
}

#[test]
fn a_declined_offer_gives_the_shell_its_prompt() {
    let mut terminal = Terminal::prepare();
    terminal.open_tab(b"");
    terminal.answer_offer(&json!("Decline"));
    terminal.until("FRESH_PROMPT>");
    assert!(!terminal.output.contains("RESUMED:"));
    assert!(!terminal.offer_file().exists());
    assert_eq!(terminal.records()[0]["state"], "recoverable");
}

#[test]
fn a_shell_outside_ghostty_makes_no_offer() {
    let mut terminal = Terminal::prepare();
    terminal.open_shell(b"", None);
    terminal.until("FRESH_PROMPT>");
    assert!(!terminal.output.contains("RESUMED:"));
    assert!(!terminal.offer_file().exists());
}

#[test]
fn a_second_terminal_in_the_same_ghostty_makes_no_offer() {
    let mut terminal = Terminal::prepare();
    terminal.open_shell(b"", Some(&["/bin/sleep 60", "/bin/zsh -dil"]));
    terminal.until("FRESH_PROMPT>");
    assert!(!terminal.output.contains("RESUMED:"));
    assert!(!terminal.offer_file().exists());
}
