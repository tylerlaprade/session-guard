use super::{Selection, TerminalAdapter, launch_until_running, run_checked};
use crate::TerminalKind;
use crate::process;
use anyhow::Result;
use std::path::Path;
use std::process::Command;

pub struct Alacritty;

impl TerminalAdapter for Alacritty {
    fn open_tab(
        &self,
        directory: &Path,
        command: &str,
        _selection: Selection,
        _beside: Option<&super::TerminalTab>,
    ) -> Result<Option<String>> {
        let mut process = Command::new("alacritty");
        process.arg("--working-directory");
        process.arg(directory);
        process.args(["-e", "sh", "-lc", command]);
        run_checked(process, "opening Alacritty window").map(|()| None)
    }

    fn is_running(&self) -> bool {
        process::cli_process_is_running(&TerminalKind::Alacritty.process_name())
    }

    fn launch(&self) -> Result<()> {
        launch_until_running("alacritty", || self.is_running())
    }
}
