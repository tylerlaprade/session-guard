use crate::Tool;
use crate::harness::{Discovery, SessionMetadata};
use crate::paths;
use crate::sessions::{DEFAULT_RECOVERABLE_DAYS, SessionRecord};
use anyhow::{Context, Result};
use jiff::{SignedDuration as Duration, Timestamp};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

type AntigravityWorkspaces = HashMap<String, Option<PathBuf>>;

#[derive(PartialEq, Eq)]
struct HistoryIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    modified: SystemTime,
}

struct CachedHistory {
    identity: HistoryIdentity,
    workspaces: Arc<AntigravityWorkspaces>,
}

static ANTIGRAVITY_HISTORY: Mutex<Option<CachedHistory>> = Mutex::new(None);

fn antigravity_history(
    path: &Path,
    cache: &Mutex<Option<CachedHistory>>,
) -> Result<Arc<AntigravityWorkspaces>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Arc::new(HashMap::new()));
        }
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    let identity = HistoryIdentity {
        path: path.to_path_buf(),
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified: metadata.modified()?,
    };
    let mut cache = cache
        .lock()
        .map_err(|_| anyhow::anyhow!("Antigravity history cache lock poisoned"))?;
    if let Some(cached) = cache.as_ref().filter(|cached| cached.identity == identity) {
        return Ok(Arc::clone(&cached.workspaces));
    }
    let mut text = String::new();
    file.take(identity.size).read_to_string(&mut text)?;
    let mut workspaces = HashMap::new();
    let mut timestamps = HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value = serde_json::from_str(line)
            .context("Antigravity native history is incomplete or invalid")?;
        let Some(id) = value
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let workspace = value
            .get("workspace")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let timestamp = value.get("timestamp").and_then(Value::as_i64);
        let conflict = workspaces.get(id).is_some_and(|known| known != &workspace)
            && timestamps.get(id).is_some_and(|known| known == &timestamp);
        workspaces.insert(id.to_string(), if conflict { None } else { workspace });
        timestamps.insert(id.to_string(), timestamp);
    }
    let workspaces = Arc::new(workspaces);
    *cache = Some(CachedHistory {
        identity,
        workspaces: Arc::clone(&workspaces),
    });
    Ok(workspaces)
}

pub(crate) fn read_antigravity_metadata(path: &Path) -> Result<Option<SessionMetadata>> {
    let Some(session_id) = path
        .ancestors()
        .nth(3)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return Ok(None);
    };
    let Some(root) = path.ancestors().nth(5) else {
        return Ok(None);
    };
    let workspaces = antigravity_history(&root.join("history.jsonl"), &ANTIGRAVITY_HISTORY)?;
    let Some(workspace) = workspaces.get(session_id) else {
        return Ok(None);
    };
    let workspace = workspace.as_ref().with_context(|| {
        format!(
            "Antigravity native history has an unknown or conflicting workspace for {session_id}"
        )
    })?;
    Ok(Some((
        session_id.to_string(),
        workspace.clone(),
        file_modified_at(path)?,
    )))
}

pub fn discover_recent_sessions() -> Result<Vec<SessionRecord>> {
    let mut sessions = Vec::new();
    for tool in Tool::all() {
        let root = discovery_root(tool)?;
        match &tool.spec().discovery {
            Discovery::Jsonl {
                session_id_from_path,
                accept,
                ..
            } => discover_jsonl(&root, tool, *session_id_from_path, *accept, &mut sessions),
            Discovery::SummaryDirs { file, read, .. } => {
                discover_summary_dirs(&root, tool, file, *read, &mut sessions);
            }
            Discovery::Opaque => {}
        }
    }
    sessions.retain(|session| !crate::scan::is_unused_spare(session.tool, &session.session_id));
    Ok(sessions)
}

/// Where the harness keeps its sessions, or the harness home when it keeps none.
fn discovery_root(tool: Tool) -> Result<PathBuf> {
    let mut root = paths::tool_home(tool)?;
    match &tool.spec().discovery {
        Discovery::Jsonl { root: suffix, .. } | Discovery::SummaryDirs { root: suffix, .. } => {
            root.extend(*suffix);
        }
        Discovery::Opaque => {}
    }
    Ok(root)
}

/// Whether a transcript path lies under the harness's own transcript root. A
/// tool can name a new transcript before writing it, so only the root is
/// resolved.
pub(crate) fn holds_transcript(tool: Tool, transcript: &Path) -> bool {
    discovery_root(tool).is_ok_and(|root| {
        transcript.starts_with(&root)
            || fs::canonicalize(&root).is_ok_and(|root| transcript.starts_with(root))
    })
}

/// The transcript for one session, for harnesses that keep sessions in files.
pub fn transcript_path(tool: Tool, session_id: &str) -> Result<Option<PathBuf>> {
    let Discovery::Jsonl {
        session_id_from_path,
        ..
    } = &tool.spec().discovery
    else {
        return Ok(None);
    };

    let mut files = Vec::new();
    collect_jsonl_files(&discovery_root(tool)?, &mut files);
    Ok(files
        .into_iter()
        .find(|path| session_id_from_path(path).is_some_and(|id| id == session_id)))
}

/// `<root>/<cwd>/<session>/<file>`: one directory per session, holding a summary.
fn discover_summary_dirs(
    root: &Path,
    tool: Tool,
    file: &str,
    read: fn(&Path) -> Result<Option<SessionMetadata>>,
    sessions: &mut Vec<SessionRecord>,
) {
    if !root.is_dir() {
        return;
    }

    let Ok(cwd_entries) = fs::read_dir(root) else {
        return;
    };
    for cwd_entry in cwd_entries.flatten() {
        let cwd_dir = cwd_entry.path();
        if !cwd_dir.is_dir() {
            continue;
        }

        let Ok(session_entries) = fs::read_dir(&cwd_dir) else {
            continue;
        };
        for session_entry in session_entries.flatten() {
            let session_dir = session_entry.path();
            if !session_dir.is_dir() {
                continue;
            }

            let summary_path = session_dir.join(file);
            if !summary_path.is_file() || !is_recent(&summary_path).unwrap_or(false) {
                continue;
            }

            let Some((session_id, directory, timestamp)) = read(&summary_path).ok().flatten()
            else {
                continue;
            };
            sessions.push(SessionRecord::from_transcript(
                tool,
                session_id,
                directory,
                summary_path,
                timestamp,
            ));
        }
    }
}

pub(crate) fn read_grok_summary(path: &Path) -> Result<Option<SessionMetadata>> {
    let contents = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&contents)?;

    // Grok subagent sessions are children of a primary session, never tabs of
    // their own. (Live subagents never register either: Grok fires separate
    // SubagentStart/SubagentStop events that session-guard does not hook.)
    if matches!(
        value.get("session_kind").and_then(Value::as_str),
        Some("subagent" | "headless")
    ) {
        return Ok(None);
    }

    let session_id = value
        .pointer("/info/id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            path.parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .map(ToOwned::to_owned)
        });
    let directory = value
        .pointer("/info/cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let timestamp = match value.get("updated_at").or_else(|| value.get("created_at")) {
        Some(value) => crate::timestamps::rfc3339(
            value
                .as_str()
                .context("Grok summary timestamp is not a string")?,
        )
        .context("unsupported Grok summary timestamp; preserving its unknown recovery time")?,
        None => file_modified_at(path)?,
    };

    Ok(match (session_id, directory) {
        (Some(session_id), Some(directory)) => Some((session_id, directory, timestamp)),
        _ => None,
    })
}

fn discover_jsonl(
    root: &Path,
    tool: Tool,
    session_id_from_path: fn(&Path) -> Option<String>,
    accept: Option<fn(&Path, &str) -> bool>,
    sessions: &mut Vec<SessionRecord>,
) {
    if !root.is_dir() {
        return;
    }

    let mut files = Vec::new();
    collect_jsonl_files(root, &mut files);
    for path in files {
        if !is_recent(&path).unwrap_or(false) {
            continue;
        }

        if let Some(accept) = accept
            && !session_id_from_path(&path).is_some_and(|session_id| accept(&path, &session_id))
        {
            continue;
        }

        let Some((session_id, directory, timestamp)) = read_metadata(&path, tool).ok().flatten()
        else {
            continue;
        };
        sessions.push(SessionRecord::from_transcript(
            tool, session_id, directory, path, timestamp,
        ));
    }
}

/// The Codex desktop app, its scheduled automations, `codex exec`, and
/// subagents run through the same codex core as the terminal TUI, sharing
/// `~/.codex` and firing the same hooks — but their threads live outside any
/// terminal tab and restore as junk. The rollout's `session_meta` records the
/// owning frontend. A rollout also embeds its ANCESTOR chain's metas — a
/// subagent file ends with the root terminal's "cli" meta — so only metas for
/// the session's own id count, and the latest of those decides. A TUI running
/// its threads in-process records them as `cli`; one running them in the
/// shared app-server records `vscode`, as the desktop app does, under the
/// `codex-tui` originator.
pub fn codex_rollout_has_terminal_frontend(path: &Path, session_id: &str) -> bool {
    codex_own_meta(path, session_id).is_some_and(|meta| codex_meta_has_terminal_frontend(&meta))
}

fn codex_own_meta(path: &Path, session_id: &str) -> Option<Value> {
    let file = File::open(path).ok()?;
    let mut meta = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        if !line.contains("\"session_meta\"") {
            continue;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_meta")
            && value.pointer("/payload/id").and_then(Value::as_str) == Some(session_id)
        {
            meta = Some(value["payload"].take());
        }
    }
    meta
}

/// Subagent threads carry an object source (`{"subagent": ...}`), which is
/// never a terminal frontend.
pub(crate) fn codex_meta_has_terminal_frontend(meta: &Value) -> bool {
    let source = meta.get("source").and_then(Value::as_str);
    source == Some("cli")
        || (source == Some("vscode")
            && meta.get("originator").and_then(Value::as_str) == Some("codex-tui"))
}

fn collect_jsonl_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            files.push(path);
        }
    }
}

fn is_recent(path: &Path) -> Result<bool> {
    let modified = fs::metadata(path)?.modified()?;
    let modified = Timestamp::try_from(modified)?;
    Ok(modified >= Timestamp::now() - Duration::from_hours(DEFAULT_RECOVERABLE_DAYS * 24))
}

pub fn read_metadata(path: &Path, tool: Tool) -> Result<Option<SessionMetadata>> {
    if let Discovery::Jsonl {
        metadata: Some(read),
        ..
    } = &tool.spec().discovery
    {
        return read(path);
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut session_id = match &tool.spec().discovery {
        Discovery::Jsonl {
            session_id_from_path,
            ..
        } => session_id_from_path(path),
        _ => None,
    };
    let mut cwd = None;
    let mut timestamp = file_modified_at(path).ok();

    for line in reader.lines().take(200) {
        let line = line?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if session_id.is_none() {
            session_id = json_string(&value, &["session_id", "sessionId"])
                .or_else(|| value.pointer("/payload/id").and_then(Value::as_str))
                .map(ToOwned::to_owned);
        }
        if cwd.is_none() {
            cwd = json_string(&value, &["cwd"])
                .or_else(|| value.pointer("/payload/cwd").and_then(Value::as_str))
                .map(PathBuf::from);
        }
        if timestamp.is_none() {
            timestamp = json_string(&value, &["timestamp"])
                .or_else(|| value.pointer("/payload/timestamp").and_then(Value::as_str))
                .and_then(parse_timestamp);
        }

        if session_id.is_some() && cwd.is_some() && timestamp.is_some() {
            break;
        }
    }

    Ok(match (session_id, cwd, timestamp) {
        (Some(session_id), Some(cwd), Some(timestamp)) => Some((session_id, cwd, timestamp)),
        _ => None,
    })
}

pub(crate) fn read_muse_metadata(path: &Path) -> Result<Option<SessionMetadata>> {
    let mut session_id = None;
    let mut directory = None;
    for line in BufReader::new(File::open(path)?).lines().take(200) {
        let Ok(value) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        if value.pointer("/stream/kind").and_then(Value::as_str) != Some("session") {
            continue;
        }
        if session_id.is_none() {
            session_id = value
                .pointer("/stream/id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if value.get("payload_type").and_then(Value::as_str) == Some("runtime.session.metadata") {
            directory = value
                .pointer("/payload/record/workspace_root")
                .and_then(Value::as_str)
                .map(PathBuf::from);
        }
        if let (Some(session_id), Some(directory)) = (&session_id, &directory) {
            return Ok(Some((
                session_id.clone(),
                directory.clone(),
                file_modified_at(path)?,
            )));
        }
    }
    Ok(None)
}

pub(crate) fn claude_has_terminal_frontend(path: &Path, session_id: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| line.contains("\"entrypoint\""))
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .any(|entry| {
            entry["entrypoint"] == "cli"
                && entry["isSidechain"] != true
                && entry["sessionId"] == session_id
        })
}

pub(crate) fn muse_has_terminal_frontend(path: &Path, session_id: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    for line in BufReader::new(file).lines().take(200) {
        let Ok(line) = line else { return false };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.pointer("/stream/id").and_then(Value::as_str) == Some(session_id)
            && value.get("payload_type").and_then(Value::as_str)
                == Some("runtime.session.route_facts")
            && value
                .pointer("/payload/record/terminal_title_identity")
                .and_then(Value::as_str)
                .is_some_and(|identity| !identity.is_empty())
        {
            return true;
        }
    }
    false
}

fn json_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| value.get(*key)?.as_str())
}

fn parse_timestamp(value: &str) -> Option<Timestamp> {
    crate::timestamps::rfc3339(value).ok()
}

fn file_modified_at(path: &Path) -> Result<Timestamp> {
    Ok(Timestamp::try_from(fs::metadata(path)?.modified()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    #[test]
    fn grok_summary_discovery_never_substitutes_mtime_for_an_unsupported_present_date() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("workspace/session");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("summary.json");
        for value in [
            "2000-01-01T00:00:00.0000000000Z",
            "2016-12-31T23:59:60Z",
            "+010000-01-01T00:00:00Z",
        ] {
            let raw = serde_json::to_vec(&serde_json::json!({
                "info":{"id":"session","cwd":"/work"},"updated_at":value
            }))
            .unwrap();
            fs::write(&path, &raw).unwrap();
            assert!(read_grok_summary(&path).is_err());
            let mut sessions = Vec::new();
            discover_summary_dirs(
                root.path(),
                crate::tool("grok"),
                "summary.json",
                read_grok_summary,
                &mut sessions,
            );
            assert_eq!(sessions, Vec::new());
            assert_eq!(fs::read(&path).unwrap(), raw);
        }
        fs::write(
            &path,
            br#"{"info":{"id":"session","cwd":"/work"},"updated_at":"2000-01-01T00:00:00.123456Z"}"#,
        )
        .unwrap();
        let expected = crate::timestamps::rfc3339("2000-01-01T00:00:00.123456Z").unwrap();
        assert_eq!(read_grok_summary(&path).unwrap().unwrap().2, expected);
        let mut sessions = Vec::new();
        discover_summary_dirs(
            root.path(),
            crate::tool("grok"),
            "summary.json",
            read_grok_summary,
            &mut sessions,
        );
        assert_eq!(sessions[0].registered_at, expected);
        assert_eq!(sessions[0].dead_at, Some(expected));

        fs::write(&path, br#"{"info":{"id":"session","cwd":"/work"}}"#).unwrap();
        let modified = file_modified_at(&path).unwrap();
        assert_eq!(read_grok_summary(&path).unwrap().unwrap().2, modified);
    }

    #[test]
    fn transcript_timestamp_grammar_keeps_seconds_and_offsets_explicit() {
        for wire in [
            "2026-12-10T12:34:56Z",
            "2026-12-10t12:34:56z",
            "2026-12-10 12:34:56Z",
            "2026-12-10T07:34:56-05:00",
        ] {
            assert_eq!(
                parse_timestamp(wire)
                    .unwrap()
                    .display_with_offset(jiff::tz::Offset::UTC)
                    .to_string(),
                "2026-12-10T12:34:56+00:00"
            );
        }
        for wire in [
            "2026-12-10",
            "2026-12-10T12:34:56",
            "2026-12-10T12:34Z",
            "2026-12-10T12:34:56+00",
            "2026-12-10T12:34:56+0000",
            "2026-12-10T12:34:56UTC",
            "2026-12-10T12:34:56Z ",
            "2026-1-2T3:4:5Z",
            "2026-12-10T12:34:56Z[UTC]",
        ] {
            assert!(
                parse_timestamp(wire).is_none(),
                "accepted broader grammar: {wire}"
            );
        }
    }

    #[test]
    fn antigravity_history_uses_native_order_and_reloads_an_atomic_replacement() {
        let cache = Mutex::new(None);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"conversationId\":\"session\",\"workspace\":\"/work/first\",\"timestamp\":1}\n",
                "{\"conversationId\":\"session\",\"workspace\":\"/work/second\",\"timestamp\":2}\n"
            ),
        )
        .unwrap();
        let first = antigravity_history(&path, &cache).unwrap();
        assert_eq!(
            first.get("session"),
            Some(&Some(PathBuf::from("/work/second")))
        );
        assert!(Arc::ptr_eq(
            &first,
            &antigravity_history(&path, &cache).unwrap()
        ));
        let replacement = directory.path().join("next.jsonl");
        fs::write(
            &replacement,
            "{\"conversationId\":\"session\",\"workspace\":\"/work/third\",\"timestamp\":3}\n",
        )
        .unwrap();
        fs::rename(replacement, &path).unwrap();
        assert_eq!(
            antigravity_history(&path, &cache).unwrap().get("session"),
            Some(&Some(PathBuf::from("/work/third")))
        );
    }

    #[test]
    fn antigravity_unknown_and_conflicting_workspaces_are_not_guessed() {
        let cache = Mutex::new(None);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"conversationId\":\"same-item\",\"workspace\":\"/work/one\",\"timestamp\":1}\n",
                "{\"conversationId\":\"same-item\",\"workspace\":\"/work/two\",\"timestamp\":1}\n",
                "{\"conversationId\":\"unknown\",\"workspace\":\"/work/one\",\"timestamp\":1}\n",
                "{\"conversationId\":\"unknown\",\"workspace\":\"relative\",\"timestamp\":2}\n"
            ),
        )
        .unwrap();
        let history = antigravity_history(&path, &cache).unwrap();
        assert_eq!(history.get("same-item"), Some(&None));
        assert_eq!(history.get("unknown"), Some(&None));
    }

    #[test]
    #[ignore = "requires a local native transcript and independently checked expected metadata"]
    fn native_metadata_matches_an_explicit_local_case() {
        let tool = std::env::var("SESSION_GUARD_PROBE_TOOL").unwrap();
        let path = std::env::var_os("SESSION_GUARD_PROBE_TRANSCRIPT").unwrap();
        let expected_id = std::env::var("SESSION_GUARD_PROBE_ID").unwrap();
        let expected_workspace = std::env::var_os("SESSION_GUARD_PROBE_WORKSPACE").unwrap();
        let (id, workspace, _) = read_metadata(Path::new(&path), crate::tool(&tool))
            .unwrap()
            .unwrap();
        assert_eq!(id, expected_id);
        assert_eq!(workspace, PathBuf::from(expected_workspace));
        println!(
            "Verified native {tool} metadata for {id} in {}",
            workspace.display()
        );
    }

    #[test]
    fn muse_reads_canonical_stream_metadata_and_distinguishes_a_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "11111111-2222-4333-8444-555555555555";
        let metadata = serde_json::json!({"id":"event-id", "stream":{"kind":"session","id":id},
            "payload_type":"runtime.session.metadata", "payload":{"record":{"workspace_root":"/work/project"}}});
        fs::write(&path, format!("{metadata}\n")).unwrap();
        let (session_id, cwd, _) = read_muse_metadata(&path).unwrap().unwrap();
        assert_eq!(session_id, id);
        assert_eq!(cwd, PathBuf::from("/work/project"));
        assert!(!muse_has_terminal_frontend(&path, id));
        let route = serde_json::json!({"stream":{"kind":"session","id":id},
            "payload_type":"runtime.session.route_facts", "payload":{"record":{"terminal_title_identity":"terminal-identity"}}});
        fs::write(&path, format!("{metadata}\n{route}\n")).unwrap();
        assert!(muse_has_terminal_frontend(&path, id));
        assert!(!muse_has_terminal_frontend(&path, "event-id"));
    }

    #[test]
    fn an_exported_muse_terminal_uses_its_directory_and_stream_identity() {
        let id = "01a25bc9-1d68-7a80-be5f-70ca799c1885";
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join(id);
        fs::create_dir(&folder).unwrap();
        let path = folder.join("session.jsonl");
        fs::write(
            &path,
            include_str!("../tests/fixtures/muse-native-terminal.jsonl"),
        )
        .unwrap();
        let tool = crate::tool("muse");
        let (found_id, workspace, _) = read_metadata(&path, tool).unwrap().unwrap();
        assert_eq!(found_id, id);
        assert!(workspace.ends_with("muse-terminal-fixture-h3ixg5__/workspace"));
        let Discovery::Jsonl {
            session_id_from_path,
            ..
        } = tool.spec().discovery
        else {
            panic!("Muse transcript discovery changed")
        };
        assert_eq!(session_id_from_path(&path).as_deref(), Some(id));
        assert!(muse_has_terminal_frontend(&path, id));
    }

    #[test]
    fn parses_codex_metadata_from_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("rollout-2026-04-27T16-36-45-019dd0a8-a320-78b3-a770-fffc78f09c5d.jsonl");
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-04-27T20:36:47.712Z","type":"session_meta","payload":{{"id":"019dd0a8-a320-78b3-a770-fffc78f09c5d","cwd":"/tmp/project"}}}}"#
        )
        .unwrap();

        let (id, cwd, _) = read_metadata(&path, crate::tool("codex")).unwrap().unwrap();
        assert_eq!(id, "019dd0a8-a320-78b3-a770-fffc78f09c5d");
        assert_eq!(cwd, PathBuf::from("/tmp/project"));
    }

    #[test]
    fn codex_rollout_latest_own_session_meta_decides_frontend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");

        // Desktop-only thread: never a tab.
        fs::write(
            &path,
            r#"{"type":"session_meta","payload":{"id":"a","cwd":"/tmp","source":"vscode"}}"#,
        )
        .unwrap();
        assert!(!codex_rollout_has_terminal_frontend(&path, "a"));

        // Re-opened in a terminal afterwards: the appended own-id cli meta wins.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file).unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"a","cwd":"/tmp","source":"cli"}}}}"#
        )
        .unwrap();
        assert!(codex_rollout_has_terminal_frontend(&path, "a"));

        // Picked up by the desktop app afterwards: no longer a tab.
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"a","cwd":"/tmp","source":"vscode"}}}}"#
        )
        .unwrap();
        assert!(!codex_rollout_has_terminal_frontend(&path, "a"));
    }

    #[test]
    fn codex_rollout_from_a_tui_on_the_shared_server_has_a_terminal_frontend() {
        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path().join("tui.jsonl");
        fs::write(
            &tui,
            r#"{"type":"session_meta","payload":{"id":"a","cwd":"/tmp","source":"vscode","originator":"codex-tui"}}"#,
        )
        .unwrap();
        assert!(codex_rollout_has_terminal_frontend(&tui, "a"));

        let desktop = dir.path().join("desktop.jsonl");
        fs::write(
            &desktop,
            r#"{"type":"session_meta","payload":{"id":"a","cwd":"/tmp","source":"vscode","originator":"Codex Desktop"}}"#,
        )
        .unwrap();
        assert!(!codex_rollout_has_terminal_frontend(&desktop, "a"));
    }

    #[test]
    fn a_transcript_not_yet_written_belongs_to_the_harness_whose_root_holds_it() {
        let codex = crate::tool("codex");
        let root = discovery_root(codex).unwrap();
        assert!(holds_transcript(
            codex,
            &root.join("2026/10/02/rollout-not-yet-written.jsonl")
        ));
        assert!(!holds_transcript(
            codex,
            &discovery_root(crate::tool("claude"))
                .unwrap()
                .join("project/session.jsonl")
        ));
        assert!(!holds_transcript(codex, Path::new("/tmp/rollout.jsonl")));
    }

    #[test]
    fn codex_rollout_ancestor_chain_meta_does_not_leak_cli() {
        // A subagent rollout embeds its ancestor chain after its own meta,
        // ending with the root terminal's "cli" meta. The root's meta must not
        // make the subagent's file count as a terminal session.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subagent.jsonl");
        fs::write(
            &path,
            concat!(
                r#"{"type":"session_meta","payload":{"id":"child","cwd":"/tmp","source":{"subagent":"review"}}}"#,
                "\n",
                r#"{"type":"session_meta","payload":{"id":"root","cwd":"/tmp","source":"cli"}}"#,
            ),
        )
        .unwrap();

        assert!(!codex_rollout_has_terminal_frontend(&path, "child"));
    }

    #[test]
    fn codex_rollout_subagent_and_missing_sources_are_not_cli() {
        let dir = tempfile::tempdir().unwrap();

        let subagent = dir.path().join("subagent.jsonl");
        fs::write(
            &subagent,
            r#"{"type":"session_meta","payload":{"id":"a","cwd":"/tmp","source":{"subagent":"review"}}}"#,
        )
        .unwrap();
        assert!(!codex_rollout_has_terminal_frontend(&subagent, "a"));

        let no_meta = dir.path().join("no-meta.jsonl");
        fs::write(&no_meta, r#"{"type":"turn_context","payload":{}}"#).unwrap();
        assert!(!codex_rollout_has_terminal_frontend(&no_meta, "a"));

        assert!(!codex_rollout_has_terminal_frontend(
            &dir.path().join("missing.jsonl"),
            "a"
        ));
    }

    #[test]
    fn a_new_install_offers_only_claude_sessions_opened_in_a_terminal() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("-tmp-project");
        let line = |id: &str, entrypoint: &str, sidechain: bool| {
            serde_json::json!({
                "type": "user", "sessionId": id, "cwd": "/tmp/project",
                "entrypoint": entrypoint, "isSidechain": sidechain,
                "message": {"role": "user", "content": "\"entrypoint\":\"cli\""}
            })
            .to_string()
        };
        let resumed = [
            line("resumed", "sdk-cli", false),
            line("resumed", "cli", false),
        ];
        for (path, contents) in [
            ("typed.jsonl", line("typed", "cli", false)),
            ("resumed.jsonl", resumed.join("\n")),
            ("scripted.jsonl", line("scripted", "sdk-cli", false)),
            ("sdk.jsonl", line("sdk", "sdk-ts", false)),
            ("typed/subagents/agent-a1.jsonl", line("typed", "cli", true)),
        ] {
            let path = project.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        let claude = crate::tool("claude");
        let Discovery::Jsonl {
            session_id_from_path,
            accept,
            ..
        } = &claude.spec().discovery
        else {
            panic!("Claude Code keeps its sessions in jsonl files");
        };
        let mut sessions = Vec::new();
        discover_jsonl(
            root.path(),
            claude,
            *session_id_from_path,
            *accept,
            &mut sessions,
        );

        let mut offered: Vec<_> = sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect();
        offered.sort_unstable();
        assert_eq!(offered, ["resumed", "typed"]);
    }

    #[test]
    fn grok_headless_summary_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("summary.json");
        fs::write(
            &path,
            r#"{
              "info": {"id": "abc", "cwd": "/tmp/project"},
              "session_kind": "headless",
              "updated_at": "2026-07-10T00:02:58.951370Z"
            }"#,
        )
        .unwrap();

        assert!(read_grok_summary(&path).unwrap().is_none());
    }

    #[test]
    fn grok_subagent_summary_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("summary.json");
        fs::write(
            &path,
            r#"{
              "info": {"id": "abc", "cwd": "/tmp/project"},
              "session_kind": "subagent",
              "updated_at": "2026-07-10T00:02:58.951370Z"
            }"#,
        )
        .unwrap();

        assert!(read_grok_summary(&path).unwrap().is_none());
    }

    #[test]
    fn parses_grok_summary_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("019f486e-061f-7343-b53e-f487a0f30e85");
        fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("summary.json");
        fs::write(
            &path,
            r#"{
              "info": {
                "id": "019f486e-061f-7343-b53e-f487a0f30e85",
                "cwd": "/tmp/project"
              },
              "created_at": "2026-07-09T19:49:58.259284Z",
              "updated_at": "2026-07-10T00:02:58.951370Z"
            }"#,
        )
        .unwrap();

        let (id, cwd, timestamp) = read_grok_summary(&path).unwrap().unwrap();
        assert_eq!(id, "019f486e-061f-7343-b53e-f487a0f30e85");
        assert_eq!(cwd, PathBuf::from("/tmp/project"));
        assert_eq!(
            timestamp,
            "2026-07-10T00:02:58.951370Z".parse::<Timestamp>().unwrap()
        );
    }
}
