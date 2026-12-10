use crate::Tool;
use crate::harness::ServedThread;
use crate::{paths, process};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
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
    let Some(mut connection) =
        Connection::open(thread.tool).filter(|connection| connection.server == thread.server)
    else {
        return Ok(None);
    };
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
    let Ok(read) = connection.request(
        "thread/read",
        &json!({"threadId": thread.session_id, "includeTurns": false}),
    )?
    else {
        return Ok(None);
    };
    if !accepts_direct_input(&read)? {
        return Ok(None);
    }
    let Ok(statuses) = connection.request(
        "mcpServerStatus/list",
        &json!({"threadId": thread.session_id, "serverName": TASK_TOOLS_SERVER, "detail": "toolsAndAuthOnly"}),
    )?
    else {
        return Ok(None);
    };
    let Some(port) = task_tools_port(&statuses) else {
        return Ok(None);
    };
    Ok(
        process::loopback_listener(port, &process::pids_named(thread.tool.spec().binary))
            .filter(|&pid| is_terminal(pid)),
    )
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

fn task_tools_port(statuses: &Value) -> Option<u16> {
    statuses
        .get("data")?
        .as_array()?
        .iter()
        .find(|status| status.get("name").and_then(Value::as_str) == Some(TASK_TOOLS_SERVER))?
        .get("httpOrigin")?
        .as_str()?
        .strip_prefix("http://127.0.0.1:")?
        .parse()
        .ok()
}

struct Connection {
    socket: WebSocket<UnixStream>,
    server: i32,
    next_id: u64,
}

impl Connection {
    fn open(tool: Tool) -> Option<Self> {
        let stream = control_stream(tool)?;
        stream.set_read_timeout(Some(REPLY_TIMEOUT)).ok()?;
        stream.set_write_timeout(Some(REPLY_TIMEOUT)).ok()?;
        let server = process::socket_peer_pid(&stream)?;
        let (socket, _) = tungstenite::client("ws://localhost/", stream).ok()?;
        Some(Self {
            socket,
            server,
            next_id: 1,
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
        self.socket
            .send(Message::text(message.to_string()))
            .context("failed to write to the Codex app-server")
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
    use super::{Frontend, accepts_direct_input, frontend, task_tools_port};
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
        assert_eq!(task_tools_port(&statuses), Some(61224));
    }

    #[test]
    fn task_tools_port_ignores_other_hosts_and_servers() {
        for statuses in [
            json!({"data": [{"name": "codex_tui", "httpOrigin": "https://example.com:443"}]}),
            json!({"data": [{"name": "codex_tui", "httpOrigin": null}]}),
            json!({"data": [{"name": "other", "httpOrigin": "http://127.0.0.1:61224"}]}),
            json!({"data": []}),
        ] {
            assert_eq!(task_tools_port(&statuses), None, "{statuses}");
        }
    }
}
