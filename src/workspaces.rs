//! cw gives each agent session its own git worktree, a workspace beside its
//! repository's main checkout, and removes the workspace when the session ends
//! with nothing unlanded. A session that died can therefore come back to a
//! folder that is gone; cw makes the workspace again where it was, and the
//! session resumes in it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// cw waits for cargo's build lock while it clones a build folder, which can
/// outlast this; stopping it there is safe, and its next run finishes the job.
const REBUILD_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum Rebuild {
    Rebuilt(PathBuf),
    /// No folder was a workspace cw knows, or cw failed to make it; each entry
    /// says why for one folder.
    NotRebuilt(Vec<String>),
    /// cw ran out of time; a later pass tries again.
    Retry,
}

enum Failure {
    TimedOut,
    Refused(String),
}

/// The cw installed for this user, if any.
pub fn cw() -> Option<PathBuf> {
    let cw = crate::paths::home_dir().ok()?.join(".cargo/bin/cw");
    cw.is_file().then_some(cw)
}

/// Asks cw to make the workspace at each folder in turn, stopping at the
/// first it makes.
pub fn rebuild(cw: &Path, folders: &[PathBuf]) -> Rebuild {
    rebuild_within(cw, folders, REBUILD_LIMIT)
}

fn rebuild_within(cw: &Path, folders: &[PathBuf], limit: Duration) -> Rebuild {
    let mut refusals = Vec::new();
    for folder in folders {
        match restore(cw, folder, limit) {
            Ok(()) if folder.is_dir() => return Rebuild::Rebuilt(folder.clone()),
            Ok(()) => refusals.push(format!("{}: cw made no folder", folder.display())),
            Err(Failure::TimedOut) => return Rebuild::Retry,
            Err(Failure::Refused(why)) => refusals.push(format!("{}: {why}", folder.display())),
        }
    }
    Rebuild::NotRebuilt(refusals)
}

fn restore(cw: &Path, folder: &Path, limit: Duration) -> Result<(), Failure> {
    // cw starts git, lsof and direnv. Under launchd's short PATH it would find
    // Apple's older git, and no direnv, which it skips without a word.
    let path = format!(
        "/opt/homebrew/bin:{}",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())
    );
    let child = Command::new(cw)
        .arg("restore")
        .arg(folder)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| Failure::Refused(format!("could not start cw: {error}")))?;
    let output = crate::process::capture_output(child, limit)
        .map_err(|error| Failure::Refused(error.to_string()))?
        .ok_or(Failure::TimedOut)?;
    if !output.status.success() {
        let stderr = String::from_utf8(output.stderr).unwrap_or_default();
        return Err(Failure::Refused(format!(
            "{}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    fn stand_in(dir: &Path, script: &str) -> PathBuf {
        let cw = dir.join("cw");
        std::fs::write(&cw, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&cw, std::fs::Permissions::from_mode(0o755)).unwrap();
        cw
    }

    #[test]
    fn a_workspace_comes_back_at_the_first_folder_cw_knows() {
        let dir = tempfile::tempdir().unwrap();
        let known = dir.path().join("hub-known");
        let unknown = dir.path().join("hub-unknown");
        let cw = stand_in(
            dir.path(),
            &format!(
                r#"[ "$1" = restore ] || exit 2
case "$2" in
  {known}) mkdir -p "$2" ;;
  *) echo "cw has no record of a workspace at $2" >&2; exit 1 ;;
esac"#,
                known = known.display()
            ),
        );
        assert_eq!(
            rebuild_within(&cw, &[unknown.clone(), known.clone()], REBUILD_LIMIT),
            Rebuild::Rebuilt(known)
        );
        let Rebuild::NotRebuilt(refusals) = rebuild_within(&cw, &[unknown], REBUILD_LIMIT) else {
            panic!("an unknown folder is not rebuilt");
        };
        assert!(
            refusals[0].contains("cw has no record of a workspace"),
            "{refusals:?}"
        );
    }

    #[test]
    fn cw_running_out_of_time_is_tried_again_rather_than_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let cw = stand_in(dir.path(), "exec sleep 5");
        let started = Instant::now();
        assert_eq!(
            rebuild_within(&cw, &[dir.path().join("w")], Duration::from_millis(200)),
            Rebuild::Retry
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn cw_can_report_a_refusal_larger_than_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let cw = stand_in(
            dir.path(),
            r"head -c 1048576 /dev/zero | tr '\000' x >&2
printf 'workspace unavailable\n' >&2
exit 1",
        );
        let Rebuild::NotRebuilt(refusals) =
            rebuild_within(&cw, &[dir.path().join("w")], Duration::from_secs(3))
        else {
            panic!("cw did not return its refusal");
        };
        assert!(refusals[0].ends_with(&format!("{}workspace unavailable", "x".repeat(1_048_576))));
    }

    #[test]
    fn cw_that_succeeds_without_making_the_folder_does_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let cw = stand_in(dir.path(), "exit 0");
        assert!(matches!(
            rebuild_within(&cw, &[dir.path().join("w")], REBUILD_LIMIT),
            Rebuild::NotRebuilt(_)
        ));
    }
}
