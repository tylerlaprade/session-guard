use crate::Tool;
use crate::harness::ServedThread;
use crate::{paths, process};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const CONTROL_SOCKET: [&str; 2] = ["app-server-control", "app-server-control.sock"];
const TASK_TOOLS_SERVER: &str = "codex_tui";
// Codex exempts this client name from changing its global originator and User-Agent.
const CLIENT_NAME: &str = "codex_app_server_daemon";
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Eq, PartialEq)]
enum Frontend {
    Terminal,
    Server,
    Other,
}

fn frontend(arguments: &[String]) -> Frontend {
    if arguments
        .first()
        .and_then(|name| Path::new(name).file_name())
        .is_none_or(|name| name != "codex")
    {
        return Frontend::Other;
    }
    let mut arguments = arguments.iter().skip(1).peekable();
    while let Some(argument) = arguments.next() {
        let (option, value) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value))
            });
        match option {
            "-i" | "--image" => {
                if value.is_none() {
                    let mut images = 0;
                    while arguments.peek().is_some_and(|name| !name.starts_with('-')) {
                        let _ = arguments.next();
                        images += 1;
                    }
                    if images == 0 {
                        return Frontend::Other;
                    }
                }
            }
            "-c"
            | "--config"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "--env"
            | "-m"
            | "--model"
            | "--local-provider"
            | "-p"
            | "--profile"
            | "-s"
            | "--sandbox"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "-a"
            | "--ask-for-approval" => {
                if value.is_none() && arguments.next().is_none() {
                    return Frontend::Other;
                }
            }
            "--strict-config"
            | "--cloud"
            | "--oss"
            | "--approve-for-me"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--dangerously-bypass-hook-trust"
            | "--worktree"
            | "--search"
            | "--no-alt-screen"
            | "--no-daemon" => {}
            "--" | "agents" | "resume" | "fork" => return Frontend::Terminal,
            "app-server" => return Frontend::Server,
            "exec" | "e" | "review" | "login" | "logout" | "mcp" | "plugin" | "remote-control"
            | "app" | "completion" | "update" | "doctor" | "sandbox" | "debug" | "queue"
            | "archive" | "delete" | "migrate-rollouts" | "migrate-nfs-db" | "unarchive"
            | "exec-server" | "features" | "help" => {
                return Frontend::Other;
            }
            _ if argument.starts_with('-') => {
                if !["-c", "-i", "-m", "-p", "-s", "-C", "-a"]
                    .iter()
                    .any(|prefix| argument.starts_with(prefix) && argument.len() > prefix.len())
                {
                    return Frontend::Other;
                }
            }
            _ => return Frontend::Terminal,
        }
    }
    Frontend::Terminal
}

pub(crate) fn is_server(pid: i32) -> bool {
    process::process_arguments(pid)
        .is_some_and(|arguments| frontend(&arguments) == Frontend::Server)
}

pub(crate) fn accepts_hook(pid: i32) -> bool {
    process::process_arguments(pid).is_some_and(|arguments| {
        matches!(frontend(&arguments), Frontend::Terminal | Frontend::Server)
    })
}

fn is_terminal(pid: i32) -> bool {
    process::process_arguments(pid)
        .is_some_and(|arguments| frontend(&arguments) == Frontend::Terminal)
}

pub(crate) fn serving(tool: Tool) -> Option<i32> {
    process::socket_peer_pid(&control_stream(tool)?)
}

fn control_stream(tool: Tool) -> Option<UnixStream> {
    let mut path = paths::tool_home(tool).ok()?;
    path.extend(CONTROL_SOCKET);
    // Codex links long socket paths into /tmp to fit macOS's 104-byte limit.
    UnixStream::connect(std::fs::canonicalize(path).ok()?).ok()
}

pub(crate) fn client(thread: &ServedThread) -> Result<Option<i32>> {
    Ok(client_details(thread)?.map(|(pid, _)| pid))
}

fn client_details(thread: &ServedThread) -> Result<Option<(i32, Value)>> {
    let mut connection =
        Connection::open(thread.tool).context("Codex control endpoint is unavailable")?;
    if connection.server != thread.server {
        bail!("Codex control endpoint changed before client lookup");
    }

    if let Err(error) = connection.request(
        "initialize",
        &json!({
            "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true}
        }),
    )? {
        bail!("Codex app-server rejected initialize: {error}");
    }
    connection.notify("initialized")?;
    let read = connection.request(
        "thread/read",
        &json!({"threadId": thread.session_id, "includeTurns": false}),
    )?;
    client_evidence(
        thread.session_id,
        read,
        || {
            connection.request(
            "mcpServerStatus/list",
            &json!({"threadId": thread.session_id, "serverName": TASK_TOOLS_SERVER, "detail": "toolsAndAuthOnly"}),
        )
        },
        |port| {
            let pid =
                process::loopback_listener(port, &process::pids_named(thread.tool.spec().binary))
                    .context("Codex frontend listener is missing or ambiguous")?;
            if !is_terminal(pid) {
                bail!("Codex frontend listener is not a current terminal client");
            }
            Ok(pid)
        },
    )
}

pub(crate) fn client_evidence(
    session_id: &str,
    read: Result<Value, Value>,
    statuses: impl FnOnce() -> Result<Result<Value, Value>>,
    listener: impl FnOnce(u16) -> Result<i32>,
) -> Result<Option<(i32, Value)>> {
    let read = read.map_err(|error| anyhow::anyhow!("Codex thread/read rejected: {error}"))?;
    if read.pointer("/thread/id").and_then(Value::as_str) != Some(session_id) {
        bail!("Codex thread/read returned no exact requested identity");
    }
    if !accepts_direct_input(&read)? {
        if read
            .pointer("/thread/canAcceptDirectInput")
            .and_then(Value::as_bool)
            == Some(false)
            || ["parentThreadId", "attachedToThreadId"]
                .iter()
                .any(|field| {
                    read.get("thread")
                        .and_then(|thread| thread.get(field))
                        .is_some_and(|value| !value.is_null())
                })
        {
            return Ok(None);
        }
        bail!("Codex has no current direct-input observation for this frontend");
    }
    let statuses = statuses()?
        .map_err(|error| anyhow::anyhow!("Codex mcpServerStatus/list rejected: {error}"))?;
    let port = task_tools_port(&statuses)?;
    Ok(Some((listener(port)?, read)))
}

fn resumed_id(arguments: &[String]) -> Option<&str> {
    let mut args = arguments.iter().map(String::as_str);
    if Path::new(args.next()?).file_name()? != "codex" {
        return None;
    }
    let mut has_model = false;
    let mut has_profile = false;
    let mut has_remote = false;
    let mut approve_for_me = false;
    let mut resume = false;
    let mut id = None;
    while let Some(arg) = args.next() {
        let (option, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(key, value)| (key, Some(value)));
        let (seen, value) = match option {
            "--model" | "-m" => (&mut has_model, inline),
            "--remote" if !resume => (&mut has_remote, inline),
            "--profile" | "-p" if !resume => (&mut has_profile, inline),
            "--approve-for-me" if !resume && !approve_for_me && inline.is_none() => {
                approve_for_me = true;
                continue;
            }
            "resume" if !resume && inline.is_none() => {
                resume = true;
                continue;
            }
            _ if !arg.starts_with('-') && resume && id.is_none() => {
                id = Some(arg);
                continue;
            }
            _ if arg.starts_with("-m") => (&mut has_model, arg.strip_prefix("-m")),
            _ if !resume && arg.starts_with("-p") => (&mut has_profile, arg.strip_prefix("-p")),
            _ => return None,
        };
        let value = value.or_else(|| args.next())?;
        if *seen || value.is_empty() || value.starts_with('-') {
            return None;
        }
        *seen = true;
    }
    let session_id = id?;
    (session_id.len() == 36
        && session_id.chars().enumerate().all(|(index, value)| {
            if [8, 13, 18, 23].contains(&index) {
                value == '-'
            } else {
                value.is_ascii_hexdigit()
            }
        }))
    .then_some(session_id)
}

fn resumed_paths(
    read: &Value,
    session_id: &str,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    if read.pointer("/thread/id")?.as_str()? != session_id {
        return None;
    }
    let directory = std::path::PathBuf::from(read.pointer("/thread/cwd")?.as_str()?);
    let transcript = std::path::PathBuf::from(read.pointer("/thread/path")?.as_str()?);
    (directory.is_absolute() && transcript.is_absolute()).then_some((directory, transcript))
}

pub(crate) fn resumed_session(
    candidate: &process::ProcInfo,
) -> Option<Result<crate::sessions::SessionRecord, &'static str>> {
    if !candidate.command.contains("codex") || !candidate.command.contains("resume") {
        return None;
    }
    let arguments = process::process_arguments(candidate.pid)?;
    let session_id = resumed_id(&arguments)?;
    Some(verify_resume(candidate.pid, session_id))
}

fn verify_resume(
    pid: i32,
    session_id: &str,
) -> Result<crate::sessions::SessionRecord, &'static str> {
    let started =
        process::process_start_identity(pid).map_err(|_| "client identity unavailable")?;
    let tool = Tool::from_id("codex").ok_or("unknown harness")?;
    let server = serving(tool).ok_or("control endpoint unavailable")?;
    let server_started =
        process::process_start_identity(server).map_err(|_| "server identity unavailable")?;
    let (client, read) = client_details(&ServedThread {
        tool,
        server,
        session_id,
    })
    .map_err(|_| "server could not verify the terminal client")?
    .ok_or("thread does not accept direct input")?;
    if client != pid {
        return Err("another client owns the thread");
    }
    let (directory, transcript) =
        resumed_paths(&read, session_id).ok_or("missing or mismatched thread metadata")?;
    let crate::harness::Discovery::Jsonl {
        session_id_from_path,
        ..
    } = &tool.spec().discovery
    else {
        return Err("unsupported transcript format");
    };
    if !crate::transcripts::holds_transcript(tool, &transcript)
        || !transcript.is_file()
        || session_id_from_path(&transcript).as_deref() != Some(session_id)
    {
        return Err("transcript missing or mismatched");
    }
    if process::process_directory(client).as_ref() != Some(&directory) {
        return Err("working directory mismatch");
    }
    let shell = process::parent_pid(client).ok_or("parent unavailable")?;
    let shell_started =
        process::process_start_identity(shell).map_err(|_| "shell identity unavailable")?;
    if !process::process_arguments(shell)
        .is_some_and(|args| args.first().is_some_and(|name| name.starts_with('-')))
    {
        return Err("login shell not confirmed");
    }
    let tab = crate::adapters::terminal_tab(client).ok_or("terminal tab unavailable")?;
    if !crate::adapters::rex::has_foreground(&tab, client) {
        return Err("foreground client not confirmed");
    }
    let mut record = crate::sessions::SessionRecord::new(
        tool,
        session_id.to_string(),
        Some(client),
        Some(shell),
        directory,
        Some(transcript),
        None,
        Some("scan".to_string()),
    );
    record.server_pid = Some(server);
    record.server_pid_started_at = Some(server_started.clone());
    record.terminal_tab = Some(tab);
    (record.pid_started_at.as_ref() == Some(&started)
        && record.shell_pid_started_at.as_ref() == Some(&shell_started)
        && process::parent_pid(client) == Some(shell)
        && process::process_start_identity(client).ok().as_ref() == Some(&started)
        && process::process_start_identity(server).ok().as_ref() == Some(&server_started)
        && serving(tool) == Some(server))
    .then_some(record)
    .ok_or("owner changed during verification")
}

fn accepts_direct_input(read: &Value) -> Result<bool> {
    if ["parentThreadId", "attachedToThreadId"]
        .iter()
        .any(|field| {
            read.get("thread")
                .and_then(|thread| thread.get(field))
                .is_some_and(|value| !value.is_null())
        })
    {
        return Ok(false);
    }
    match read.pointer("/thread/canAcceptDirectInput") {
        Some(Value::Bool(direct)) => Ok(*direct),
        Some(Value::Null) => Ok(false),
        // Older servers expose birth source but not the live direct-input capability.
        None => Ok(matches!(
            read.pointer("/thread/source").and_then(Value::as_str),
            Some("cli" | "vscode")
        )),
        Some(_) => bail!("Codex returned an invalid direct-input capability"),
    }
}

fn task_tools_port(statuses: &Value) -> Result<u16> {
    let servers = statuses
        .get("data")
        .and_then(Value::as_array)
        .context("Codex returned no readable MCP server inventory")?;
    let mut matching = servers
        .iter()
        .filter(|server| server.get("name").and_then(Value::as_str) == Some(TASK_TOOLS_SERVER));
    let server = matching
        .next()
        .context("Codex returned no TUI server observation")?;
    if matching.next().is_some() {
        bail!("Codex returned ambiguous TUI server observations");
    }
    server
        .get("httpOrigin")
        .and_then(Value::as_str)
        .and_then(|origin| origin.strip_prefix("http://127.0.0.1:"))
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .context("Codex returned no exact local TUI server origin")
}

struct Connection {
    socket: WebSocket<UnixStream>,
    server: i32,
    next_id: u64,
    deadline: Instant,
}

impl Connection {
    fn open(tool: Tool) -> Option<Self> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let stream = control_stream(tool)?;
        let remaining = deadline.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(remaining)).ok()?;
        stream.set_write_timeout(Some(remaining)).ok()?;
        let server = process::socket_peer_pid(&stream)?;
        let (socket, _) = tungstenite::client("ws://localhost/", stream).ok()?;
        Some(Self {
            socket,
            server,
            next_id: 1,
            deadline,
        })
    }

    fn notify(&mut self, method: &str) -> Result<()> {
        self.send(&json!({"method": method}))
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Result<Value, Value>> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        loop {
            self.apply_deadline()?;
            let message = self
                .socket
                .read()
                .with_context(|| format!("Codex app-server did not answer {method}"))?;
            let text = match message {
                Message::Text(text) => text,
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => {
                    bail!("Codex app-server closed before answering {method}");
                }
                Message::Binary(_) | Message::Frame(_) => {
                    bail!("Codex app-server sent a non-text reply to {method}");
                }
            };
            let mut reply: Value = serde_json::from_str(text.as_str())?;
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return Ok(match reply.get_mut("result") {
                Some(result) => Ok(result.take()),
                None => Err(reply["error"].take()),
            });
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        self.apply_deadline()?;
        self.socket
            .send(Message::text(message.to_string()))
            .context("failed to write to the Codex app-server")
    }

    fn apply_deadline(&self) -> Result<()> {
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .context("Codex app-server RPC deadline expired")?;
        self.socket.get_ref().set_read_timeout(Some(remaining))?;
        self.socket.get_ref().set_write_timeout(Some(remaining))?;
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Connection, Frontend, Instant, UnixStream, WebSocket, accepts_direct_input, frontend,
        task_tools_port,
    };
    use serde_json::json;

    #[test]
    fn current_direct_input_does_not_depend_on_the_birth_frontend() {
        for source in [
            json!("cli"),
            json!("vscode"),
            json!("exec"),
            json!("appServer"),
        ] {
            assert!(
                accepts_direct_input(&json!({"thread": {
                    "source": source, "canAcceptDirectInput": true,
                    "parentThreadId": null, "attachedToThreadId": null
                }}))
                .unwrap()
            );
        }
        for field in ["parentThreadId", "attachedToThreadId"] {
            let mut read = json!({"thread": {"canAcceptDirectInput": true}});
            read["thread"][field] = json!("parent");
            assert!(!accepts_direct_input(&read).unwrap());
        }
        assert!(
            !accepts_direct_input(&json!({"thread": {"canAcceptDirectInput": false}})).unwrap()
        );
        assert!(!accepts_direct_input(&json!({"thread": {"canAcceptDirectInput": null}})).unwrap());
        assert!(
            accepts_direct_input(&json!({"thread": {"canAcceptDirectInput": "unknown"}})).is_err()
        );
    }

    #[test]
    fn older_servers_keep_the_existing_conservative_birth_source_gate() {
        for source in [json!("cli"), json!("vscode")] {
            assert!(accepts_direct_input(&json!({"thread": {"source": source}})).unwrap());
        }
        for source in [
            json!({"subAgent": {"thread_spawn": {"parent_thread_id": "root", "depth": 1}}}),
            json!({"subAgent": "review"}),
            json!("exec"),
            json!("appServer"),
            json!({"custom": "automation"}),
            json!("unknown"),
        ] {
            assert!(
                !accepts_direct_input(&json!({"thread": {"source": source}})).unwrap(),
                "{source}"
            );
        }
        assert!(!accepts_direct_input(&json!({})).unwrap());
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn current_native_terminal_commands_include_historical_exec_resumes() {
        for values in [
            vec!["codex"],
            vec!["codex", "explain this file"],
            vec!["codex", "--", "exec"],
            vec!["codex", "-p", "exec", "resume", "native-session"],
            vec!["codex", "--profile", "app-server"],
            vec!["codex", "--model=app-server"],
            vec!["codex", "-ceffort=high", "fork", "native-session"],
            vec!["codex", "--image", "a", "b", "exec"],
            vec!["codex", "--image", "a", "app-server"],
            vec![
                "codex",
                "--sandbox",
                "read-only",
                "resume",
                "native-session",
            ],
        ] {
            assert_eq!(
                frontend(&arguments(&values)),
                Frontend::Terminal,
                "{values:?}"
            );
        }
    }

    #[test]
    fn native_headless_and_unknown_arguments_are_not_terminal_clients() {
        for values in [
            vec!["codex", "exec", "--json"],
            vec!["codex", "--no-daemon", "e", "--ephemeral"],
            vec!["codex", "--image=a", "exec"],
            vec!["codex", "-ia", "exec"],
            vec!["codex", "--image", "a", "--model", "sample", "exec"],
            vec!["codex", "--unknown", "resume", "native-session"],
            vec!["codex", "--model"],
            vec!["codex", "--image"],
            vec!["other", "app-server"],
        ] {
            assert_eq!(frontend(&arguments(&values)), Frontend::Other, "{values:?}");
        }
        for values in [
            vec!["codex", "app-server", "daemon", "run"],
            vec!["codex", "--profile", "app-server", "app-server"],
        ] {
            assert_eq!(
                frontend(&arguments(&values)),
                Frontend::Server,
                "{values:?}"
            );
        }
    }

    #[test]
    fn task_tools_port_reads_the_loopback_origin() {
        let statuses = json!({"data": [
            {"name": "codex_tui", "httpOrigin": "http://127.0.0.1:61224"}
        ]});
        assert_eq!(task_tools_port(&statuses).unwrap(), 61224);
    }

    #[test]
    fn task_tools_port_ignores_other_hosts_and_servers() {
        for statuses in [
            json!({"data": [{"name": "codex_tui", "httpOrigin": "https://example.com:443"}]}),
            json!({"data": [{"name": "codex_tui", "httpOrigin": null}]}),
            json!({"data": [{"name": "other", "httpOrigin": "http://127.0.0.1:61224"}]}),
            json!({"data": []}),
        ] {
            assert!(task_tools_port(&statuses).is_err(), "{statuses}");
        }
    }

    #[test]
    fn an_rpc_deadline_does_not_restart_for_another_request() {
        let (client, server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let mut connection = Connection {
            socket: WebSocket::from_raw_socket(client, tungstenite::protocol::Role::Client, None),
            server: i32::try_from(std::process::id()).unwrap(),
            next_id: 1,
            deadline: Instant::now(),
        };
        assert!(
            connection
                .request("thread/read", &json!({}))
                .unwrap_err()
                .to_string()
                .contains("deadline")
        );
        let mut byte = [0];
        assert_eq!(
            std::io::Read::read(&mut &server, &mut byte)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
#[cfg(test)]
mod recovery_tests {
    use super::*;
    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn recovery_discovery_requires_the_explicit_native_idle_resume_shape() {
        let id = "01234567-89ab-4cde-8fab-0123456789ab";
        for values in [
            vec!["codex", "resume", id],
            vec!["codex", "resume", id, "--model", "example"],
            vec!["codex", "resume", "--model=example", id],
            vec!["codex", "-m", "example", "resume", id],
            vec!["codex", "resume", id, "-m", "example"],
            vec!["codex", "resume", "-mexample", id],
        ] {
            assert_eq!(resumed_id(&arguments(&values)), Some(id), "{values:?}");
        }
        for values in [
            vec!["codex", "exec", "resume", id],
            vec!["codex", "resume", "--last"],
            vec!["codex", "resume", id, "--model"],
            vec!["codex", "resume", id, "--model="],
            vec!["codex", "resume", id, "-m="],
            vec!["codex", "-m", "first", "resume", id, "-m", "second"],
            vec!["codex", "resume", id, "-m", "--last"],
            vec!["codex", "resume", id, "--model", "example", "prompt"],
            vec!["codex", "resume", "--model", id],
            vec!["codex", "resume", id, "--unknown", "example"],
            vec!["codex", "resume", "a title"],
            vec!["codex", "resume", id, "a prompt"],
            vec!["codex", "--unknown", "resume", id],
            vec!["codex", "--model", "resume", id],
            vec!["other", "resume", id],
            vec!["codex", "resume", "01234567-89ab-4cde-8fab-0123456789ag"],
        ] {
            assert_eq!(resumed_id(&arguments(&values)), None, "{values:?}");
        }
    }

    #[test]
    fn recovery_accepts_launch_options_before_an_idle_resume() {
        let id = "01234567-89ab-4cde-8fab-0123456789ab";
        for flags in [
            vec!["--remote", "unix://", "-p", "build", "--approve-for-me"],
            vec!["--profile", "work", "--approve-for-me", "--remote=unix://"],
            vec![
                "--approve-for-me",
                "--remote",
                "unix:///tmp/service",
                "--profile=work",
            ],
            vec!["--remote", "unix://", "--approve-for-me", "-pwork"],
            vec!["--profile=other", "--remote=unix://", "--approve-for-me"],
            vec!["--approve-for-me", "-p", "other", "--remote=unix://"],
            vec!["--approve-for-me"],
            vec!["--profile", "resume"],
            vec!["--remote", "unix://"],
        ] {
            let mut values = vec!["codex"];
            values.extend(flags);
            values.extend(["resume", id, "--model", "example"]);
            assert_eq!(resumed_id(&arguments(&values)), Some(id), "{values:?}");
            values.push("continue");
            assert_eq!(resumed_id(&arguments(&values)), None, "{values:?}");
        }
        for flags in [
            vec!["--remote"],
            vec!["--profile="],
            vec!["--profile", "--approve-for-me"],
            vec!["--approve-for-me=no"],
            vec!["-p", "one", "--profile", "two"],
            vec!["--remote=unix://", "--remote", "unix://"],
        ] {
            let mut values = vec!["codex"];
            values.extend(flags);
            values.extend(["resume", id]);
            assert_eq!(resumed_id(&arguments(&values)), None, "{values:?}");
        }
    }

    #[test]
    fn resumed_metadata_requires_the_exact_native_id_and_local_paths() {
        let native = json!({"thread":{"id":"own","cwd":"/current/workspace","path":"/native/rollout.jsonl"}});
        assert_eq!(
            resumed_paths(&native, "own"),
            Some(("/current/workspace".into(), "/native/rollout.jsonl".into()))
        );
        assert_eq!(resumed_paths(&native, "other"), None);
        for native in [
            json!({"thread":{"id":"own","cwd":"relative","path":"/native/rollout.jsonl"}}),
            json!({"thread":{"id":"own","cwd":"/workspace","path":"relative"}}),
            json!({"thread":{"id":"own","cwd":"/workspace","path":null}}),
            json!({"thread":{"id":"own","path":"/native/rollout.jsonl"}}),
        ] {
            assert_eq!(resumed_paths(&native, "own"), None);
        }
    }

    #[test]
    #[ignore = "requires an idle throwaway Codex resume in an original Rex login shell"]
    fn native_idle_resume_discovery() {
        let pid = std::env::var("SESSION_GUARD_PROBE_PID")
            .unwrap()
            .parse::<i32>()
            .unwrap();
        let id = std::env::var("SESSION_GUARD_PROBE_SESSION").unwrap();
        let candidate = process::ProcInfo {
            pid,
            ppid: process::parent_pid(pid).unwrap(),
            command: process::process_arguments(pid).unwrap().join(" "),
        };
        let record = resumed_session(&candidate)
            .expect("expected explicit resume")
            .expect("native idle resume was not independently verified");
        assert_eq!(record.session_id, id);
        assert_eq!(record.pid, Some(pid));
        println!("{}", serde_json::to_string(&record).unwrap());
        let mut measurements = Vec::new();
        for pair in 0..12 {
            for native in if pair % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let start = std::time::Instant::now();
                let processes = process::list_processes().unwrap();
                let discovered = if native {
                    crate::scan::discover_sessions(&processes, &mut crate::scan::Rejections::new())
                        .unwrap()
                } else {
                    crate::scan::discover_argv_sessions(&processes).unwrap()
                };
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(
                    discovered.iter().any(|record| record.session_id == id),
                    native
                );
                measurements.push(json!({"pair":pair,"native":native,"milliseconds":elapsed}));
            }
        }
        println!(
            "{}",
            json!({"interleavedProcessListAndDiscovery":measurements})
        );
    }
}
