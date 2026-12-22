use super::{Selection, TerminalAdapter, launch_until_running, run_checked};
use crate::TerminalKind;
use crate::process;
use anyhow::Result;
use std::path::Path;
use std::process::Command;

pub struct Wezterm;

impl TerminalAdapter for Wezterm {
    fn open_tab(
        &self,
        directory: &Path,
        command: &str,
        _selection: Selection,
        _beside: Option<&super::TerminalTab>,
    ) -> Result<Option<String>> {
        let mut process = Command::new("wezterm");
        process.args(["cli", "spawn", "--cwd"]);
        process.arg(directory);
        process.args(["--", "sh", "-lc", command]);
        run_checked(process, "opening WezTerm tab").map(|()| None)
    }

    fn is_running(&self) -> bool {
        process::cli_process_is_running(&TerminalKind::Wezterm.process_name())
            || process::cli_process_is_running("wezterm")
    }

    fn launch(&self) -> Result<()> {
        launch_until_running("wezterm", || self.is_running())
    }
}
