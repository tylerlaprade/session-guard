use crate::common::example;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};

pub fn own_terminal(home: &Path) -> PathBuf {
    let folder = home.file_name().unwrap().to_string_lossy();
    let name = format!("sg-term-{}", folder.trim_start_matches('.')).to_lowercase();
    fs::write(
        home.join(".config/session-guard/terminal-process"),
        format!("{name}\n"),
    )
    .unwrap();
    let stand_in = home.join(name);
    fs::copy(example("alacritty"), &stand_in).unwrap();
    stand_in
}

pub fn start(stand_in: &Path) -> Child {
    Command::new(stand_in).spawn().unwrap()
}

pub fn session_id() -> String {
    static USED: AtomicU32 = AtomicU32::new(0);
    let used = USED.fetch_add(1, Ordering::Relaxed);
    let process = std::process::id();
    format!("{:08x}-865f-4829-af1b-7a248d2c2bee", (process << 12) | used)
}
