use super::{Selection, TerminalAdapter, launch_until_running, run_checked};
use crate::TerminalKind;
use crate::process;
use anyhow::Result;
use std::path::Path;
use std::process::Command;

pub struct Kitty;

impl TerminalAdapter for Kitty {
    fn open_tab(
        &self,
        directory: &Path,
        command: &str,
        _selection: Selection,
        _beside: Option<&super::TerminalTab>,
    ) -> Result<Option<String>> {
        let mut process = Command::new("kitty");
        process.args(["@", "launch", "--type=tab", "--cwd"]);
        process.arg(directory);
        process.args(["sh", "-lc", command]);
        run_checked(process, "opening kitty tab").map(|()| None)
    }

    fn is_running(&self) -> bool {
        process::cli_process_is_running(&TerminalKind::Kitty.process_name())
    }

    fn launch(&self) -> Result<()> {
        launch_until_running("kitty", || self.is_running())
    }
}
