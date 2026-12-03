//! A stand-in for the `alacritty` command in the lockout tests. With no
//! arguments it launches the terminal, which takes a moment to start, and
//! `alacritty --working-directory DIR -e PROGRAM ARGS...` opens a window
//! running the program. While `late-open` exists, the next window's open
//! reports failure and its program starts once the shell line in `late-open`
//! returns, as a Ghostty script that timed out while Ghostty still added its
//! tab.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn main() {
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is not set"));
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.is_empty() {
        launch(&home);
    }
    let [_, directory, _, program, program_arguments @ ..] = arguments.as_slice() else {
        panic!("not a window to open: {arguments:?}");
    };
    append(&home.join("windows"), "opened");
    let late = home.join("late-open");
    let opens_after = fs::read_to_string(&late).ok();
    let mut window = match &opens_after {
        Some(wait) => {
            fs::remove_file(&late).unwrap();
            let mut late_window = Command::new("sh");
            late_window.args([
                "-c",
                &format!(r#"{}; : > "$HOME/late-started"; "$@""#, wait.trim()),
                "sh",
                program,
            ]);
            late_window
        }
        None => Command::new(program),
    };
    window
        .args(program_arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The window outlives this command in a session of its own, as a
    // terminal's window does, so nothing here waits for it.
    let window_pid = match unsafe { libc::fork() } {
        -1 => panic!("failed to open a window: {}", io::Error::last_os_error()),
        0 => {
            unsafe { libc::setsid() };
            panic!("failed to open a window: {}", window.exec());
        }
        window_pid => window_pid,
    };
    if opens_after.is_some() {
        append(&home.join("background.pids"), &window_pid.to_string());
        std::process::exit(1);
    }
    fs::write(home.join("launcher.pid"), window_pid.to_string()).unwrap();
}

fn launch(home: &Path) -> ! {
    let pid = std::process::id().to_string();
    append(&home.join("launches"), &pid);
    fs::write(home.join("terminal.pid"), &pid).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let terminal = std::env::var_os("STAND_IN").expect("STAND_IN is not set");
    let error = Command::new(terminal).exec();
    panic!("failed to start the stand-in terminal: {error}");
}

fn append(file: &Path, line: &str) {
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap(),
        "{line}"
    )
    .unwrap();
}
