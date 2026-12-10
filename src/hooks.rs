use crate::Tool;
use crate::adapters::shell_quote;
use crate::harness::{
    ACTIVITY_COMMAND, HookAction, HookEvent, Integration, SESSION_GUARD, ToolPath,
};
use anyhow::{Context, Result};
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use toml_edit::{DocumentMut, Item, TableLike};

const OLD_CLAUDE_REGISTER: &str = "session-guard register --tool claude --pid \"$PPID\"";
// The pre-entrypoint-gate register command; without it in the removal lists,
// installs would leave both hooks and the ungated one would re-admit desktop
// and SDK sessions.
const OLD_CLAUDE_REGISTER_UNGATED: &str = r#"tool_pid="$PPID"; shell_pid="$(ps -o ppid= -p "$tool_pid" | tr -d ' ')"; if [ -n "$shell_pid" ]; then session-guard register --tool claude --pid "$tool_pid" --shell-pid "$shell_pid"; else session-guard register --tool claude --pid "$tool_pid"; fi"#;
const OLD_CLAUDE_REGISTER_PARENT: &str = r#"[ "$CLAUDE_CODE_ENTRYPOINT" = cli ] || exit 0; tool_pid="$PPID"; shell_pid="$(ps -o ppid= -p "$tool_pid" | tr -d ' ')"; if [ -n "$shell_pid" ]; then session-guard register --tool claude --pid "$tool_pid" --shell-pid "$shell_pid"; else session-guard register --tool claude --pid "$tool_pid"; fi"#;
const OLD_CODEX_REGISTER: &str = "session-guard register --tool codex --pid \"$PPID\"";
const OLD_CODEX_REGISTER_PARENT: &str = r#"tool_pid="$PPID"; shell_pid="$(ps -o ppid= -p "$tool_pid" | tr -d ' ')"; if [ -n "$shell_pid" ]; then session-guard register --tool codex --pid "$tool_pid" --shell-pid "$shell_pid"; else session-guard register --tool codex --pid "$tool_pid"; fi"#;
const OLD_CLAUDE_REGISTER_ENV: &str = "session-guard register --tool claude --session-id \"$CLAUDE_SESSION_ID\" --pid \"$PPID\" --directory \"$PWD\"";
const OLD_CLAUDE_DEREGISTER_ENV: &str =
    "session-guard deregister --session-id \"$CLAUDE_SESSION_ID\"";
const OLD_CODEX_REGISTER_ENV: &str = "session-guard register --tool codex --session-id \"$CODEX_SESSION_ID\" --pid \"$PPID\" --directory \"$PWD\"";
const OLD_CODEX_DEREGISTER_ENV: &str =
    "session-guard deregister --session-id \"$CODEX_SESSION_ID\"";

#[derive(Debug, Default)]
pub struct HookChange {
    pub changed: bool,
}

/// The installed binary, as the hooks name it in place of `SESSION_GUARD`.
struct Binary {
    command: String,
    literal: String,
}

fn plain_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        text.chars()
            .all(|character| character.is_ascii_alphanumeric() || "._/+-".contains(character))
    })
}

impl Binary {
    fn running() -> Result<Self> {
        let path = std::env::current_exe().context("failed to locate the session-guard binary")?;
        Ok(Self::at(&path, &crate::paths::home_dir()?))
    }

    /// A binary under the home folder is named through `${HOME}`, which every
    /// harness expands, so a settings file shared between machines stays the
    /// same on each of them.
    fn at(path: &Path, home: &Path) -> Self {
        let command = match path.strip_prefix(home) {
            Ok(relative) if plain_path(home) && plain_path(relative) => {
                format!("${{HOME}}/{}", relative.display())
            }
            _ => shell_quote(&path.display().to_string()),
        };
        Self {
            command,
            literal: JsonValue::String(path.display().to_string()).to_string(),
        }
    }

    fn command(&self, template: &str) -> String {
        template.replace(SESSION_GUARD, &self.command)
    }

    fn plugin(&self, source: &str) -> String {
        source.replace(&format!("\"{SESSION_GUARD}\""), &self.literal)
    }
}

/// Installs the register/deregister hooks for one harness, in whatever shape
/// that harness accepts. Adding a harness that reuses one of these shapes needs
/// no code here — only a registry entry.
pub fn install(tool: Tool) -> Result<HookChange> {
    let Some(path) = config_path(&tool.spec().integration) else {
        return Ok(HookChange::default());
    };
    install_with(tool, &path.resolve()?, &Binary::running()?)
}

fn config_path(integration: &Integration) -> Option<&ToolPath> {
    match integration {
        Integration::JsonSettings { path, .. }
        | Integration::ScriptDir { path, .. }
        | Integration::PluginFile { path, .. } => Some(path),
        Integration::ProcessScan => None,
    }
}

fn install_with(tool: Tool, path: &Path, binary: &Binary) -> Result<HookChange> {
    let with_activity = |events: &[HookEvent]| -> Vec<HookEvent> {
        events
            .iter()
            .chain(tool.spec().activity_hooks)
            .cloned()
            .collect()
    };
    match &tool.spec().integration {
        Integration::JsonSettings {
            events,
            register,
            deregister,
            retired_toml,
            namespace,
            ..
        } => {
            let mut change = if let Some(namespace) = namespace {
                install_named_json_hooks(
                    path,
                    namespace,
                    &with_activity(events),
                    register,
                    deregister,
                    binary,
                )?
            } else {
                install_json_hooks(path, &with_activity(events), register, deregister, binary)?
            };
            if let Some(retired) = retired_toml {
                change.changed |= remove_toml_hooks(&path.with_file_name(retired))?.changed;
            }
            Ok(change)
        }
        Integration::ScriptDir {
            events,
            script_name,
            script,
            manifest_name,
            deregister,
            ..
        } => install_script_dir(
            path,
            &with_activity(events),
            script_name,
            &binary.command(script),
            manifest_name,
            deregister,
            binary,
        ),
        Integration::PluginFile {
            name,
            source,
            retired,
            ..
        } => {
            let mut change = install_plugin_file(path, name, &binary.plugin(source))?;
            change.changed |= remove_files(path, retired)?.changed;
            Ok(change)
        }
        Integration::ProcessScan => Ok(HookChange { changed: false }),
    }
}

/// Whether session-guard's hooks are already in place for this harness, so a
/// newer build can bring them up to date without adding hooks to a tool the
/// user never installed them for.
pub fn installed(tool: Tool) -> Result<bool> {
    Ok(match &tool.spec().integration {
        Integration::JsonSettings {
            path,
            retired_toml,
            namespace,
            ..
        } => match namespace {
            Some(namespace) => {
                named_json_hook_commands(&read_json_config(&path.resolve()?)?, namespace)
                    .any(is_own_hook)
            }
            None => json_hooks_installed(&path.resolve()?, *retired_toml)?,
        },
        Integration::ScriptDir {
            path,
            manifest_name,
            ..
        } => json_file_has_own_hook(&path.resolve()?.join(manifest_name))?,
        Integration::PluginFile {
            path,
            name,
            retired,
            ..
        } => {
            let dir = path.resolve()?;
            std::iter::once(name)
                .chain(retired.iter())
                .any(|file| dir.join(file).is_file())
        }
        Integration::ProcessScan => false,
    })
}

fn json_hooks_installed(path: &Path, retired_toml: Option<&str>) -> Result<bool> {
    if json_file_has_own_hook(path)? {
        return Ok(true);
    }
    retired_toml.map_or(Ok(false), |retired| {
        toml_file_has_own_hook(&path.with_file_name(retired))
    })
}

fn json_file_has_own_hook(path: &Path) -> Result<bool> {
    Ok(json_hook_commands(&read_json_config(path)?).any(is_own_hook))
}

fn toml_file_has_own_hook(path: &Path) -> Result<bool> {
    Ok(toml_hook_commands(&read_toml_config(path)?).any(is_own_hook))
}

pub fn remove(tool: Tool) -> Result<HookChange> {
    let Some(path) = config_path(&tool.spec().integration) else {
        return Ok(HookChange::default());
    };
    remove_with(tool, &path.resolve()?)
}

fn remove_with(tool: Tool, path: &Path) -> Result<HookChange> {
    match &tool.spec().integration {
        Integration::JsonSettings {
            retired_toml,
            namespace,
            ..
        } => {
            let mut change = if let Some(namespace) = namespace {
                remove_named_json_hooks(path, namespace)?
            } else {
                remove_json_hooks(path)?
            };
            if let Some(retired) = retired_toml {
                change.changed |= remove_toml_hooks(&path.with_file_name(retired))?.changed;
            }
            Ok(change)
        }
        Integration::ScriptDir {
            script_name,
            manifest_name,
            ..
        } => remove_files(path, &[manifest_name, script_name]),
        Integration::PluginFile { name, retired, .. } => remove_files(
            path,
            &std::iter::once(*name)
                .chain(retired.iter().copied())
                .collect::<Vec<_>>(),
        ),
        Integration::ProcessScan => Ok(HookChange { changed: false }),
    }
}

#[cfg(test)]
const TEST_HOME: &str = "/Users/tester";

#[cfg(test)]
fn test_binary() -> Binary {
    Binary::at(
        Path::new("/Users/tester/.cargo/bin/session-guard"),
        Path::new(TEST_HOME),
    )
}

/// Installs into an explicit directory or file instead of the harness's real
/// path, so tests can exercise a harness end to end in a temp dir.
#[cfg(test)]
fn install_at(tool: Tool, path: &Path) -> Result<HookChange> {
    install_with(tool, path, &test_binary())
}

#[cfg(test)]
fn remove_at(tool: Tool, path: &Path) -> Result<HookChange> {
    remove_with(tool, path)
}

/// The command template a hook runs for one lifecycle event.
fn hook_template<'a>(event: &HookEvent, register: &'a str, deregister: &'a str) -> &'a str {
    match event.action {
        HookAction::Register => register,
        HookAction::Deregister => deregister,
        HookAction::Activity => ACTIVITY_COMMAND,
    }
}

fn rendered_hooks<'a>(
    events: &'a [HookEvent],
    register: &str,
    deregister: &str,
    binary: &Binary,
) -> Vec<(&'a HookEvent, String)> {
    events
        .iter()
        .map(|event| {
            (
                event,
                binary.command(hook_template(event, register, deregister)),
            )
        })
        .collect()
}

fn install_json_hooks(
    path: &Path,
    events: &[HookEvent],
    register: &str,
    deregister: &str,
    binary: &Binary,
) -> Result<HookChange> {
    let hooks = rendered_hooks(events, register, deregister, binary);
    let mut root = read_json_config(path)?;
    let mut changed = remove_json_hook_commands(&mut root, |command| {
        is_own_hook(command) && !hooks.iter().any(|(_, current)| current == command)
    });

    for (event, command) in &hooks {
        changed |= ensure_json_hook(&mut root, event.event, event.matcher, command)?;
    }

    if changed {
        write_json_config(path, &root)?;
    }

    Ok(HookChange { changed })
}

fn named_json_hook_commands<'a>(
    root: &'a JsonValue,
    namespace: &str,
) -> impl Iterator<Item = &'a str> {
    root.get(namespace)
        .and_then(JsonValue::as_object)
        .into_iter()
        .flat_map(|events| events.values())
        .filter_map(JsonValue::as_array)
        .flatten()
        .filter_map(|handler| handler.get("command").and_then(JsonValue::as_str))
}

fn install_named_json_hooks(
    path: &Path,
    namespace: &str,
    events: &[HookEvent],
    register: &str,
    deregister: &str,
    binary: &Binary,
) -> Result<HookChange> {
    let mut root = read_json_config(path)?;
    let before = root.clone();
    let hooks = json_object_mut(&mut root, "JSON hook root")?
        .entry(namespace.to_string())
        .or_insert_with(|| json!({}));
    let hooks = json_object_mut(hooks, "named JSON hooks")?;
    let rendered = rendered_hooks(events, register, deregister, binary);
    for value in hooks.values_mut().filter_map(JsonValue::as_array_mut) {
        value.retain(|handler| {
            !handler
                .get("command")
                .and_then(JsonValue::as_str)
                .is_some_and(|command| {
                    is_own_hook(command) && !rendered.iter().any(|(_, current)| current == command)
                })
        });
    }
    for (event, command) in rendered {
        let handlers = hooks
            .entry(event.event.to_string())
            .or_insert_with(|| json!([]));
        let handlers = json_array_mut(handlers, event.event)?;
        if !handlers
            .iter()
            .any(|handler| handler.get("command").and_then(JsonValue::as_str) == Some(&command))
        {
            handlers.push(json!({"type":"command", "command":command}));
        }
    }
    let changed = root != before;
    if changed {
        write_json_config(path, &root)?;
    }
    Ok(HookChange { changed })
}

fn remove_named_json_hooks(path: &Path, namespace: &str) -> Result<HookChange> {
    let mut root = read_json_config(path)?;
    let before = root.clone();
    if let Some(events) = root.get_mut(namespace).and_then(JsonValue::as_object_mut) {
        for handlers in events.values_mut().filter_map(JsonValue::as_array_mut) {
            handlers.retain(|handler| {
                !handler
                    .get("command")
                    .and_then(JsonValue::as_str)
                    .is_some_and(is_own_hook)
            });
        }
        events.retain(|_, value| !value.as_array().is_some_and(Vec::is_empty));
        if events.is_empty() {
            root.as_object_mut()
                .expect("named JSON hook root")
                .remove(namespace);
        }
    }
    let changed = root != before;
    if changed {
        write_json_config(path, &root)?;
    }
    Ok(HookChange { changed })
}

fn remove_json_hooks(path: &Path) -> Result<HookChange> {
    if !path.exists() {
        return Ok(HookChange::default());
    }

    let mut root = read_json_config(path)?;
    let changed = remove_json_hook_commands(&mut root, is_own_hook);

    if changed {
        write_json_config(path, &root)?;
    }

    Ok(HookChange { changed })
}

fn remove_toml_hooks(path: &Path) -> Result<HookChange> {
    if !path.exists() {
        return Ok(HookChange::default());
    }

    let mut root = read_toml_config(path)?;
    let changed = remove_toml_hook_commands(&mut root);

    if changed {
        write_toml_config(path, &root)?;
    }

    Ok(HookChange { changed })
}

fn install_script_dir(
    dir: &Path,
    events: &[HookEvent],
    script_name: &str,
    script: &str,
    manifest_name: &str,
    deregister: &str,
    binary: &Binary,
) -> Result<HookChange> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let script_path = dir.join(script_name);
    let mut changed = write_if_changed(&script_path, script)?;
    if changed || !is_executable(&script_path) {
        let mut perms = fs::metadata(&script_path)
            .with_context(|| format!("failed to stat {}", script_path.display()))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms)
            .with_context(|| format!("failed to chmod {}", script_path.display()))?;
        changed = true;
    }

    let manifest = hooks_manifest_json(&rendered_hooks(events, script_name, deregister, binary));
    changed |= write_if_changed(&dir.join(manifest_name), &manifest)?;

    Ok(HookChange { changed })
}

fn install_plugin_file(dir: &Path, name: &str, source: &str) -> Result<HookChange> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let changed = write_if_changed(&dir.join(name), source)?;
    Ok(HookChange { changed })
}

fn remove_files(dir: &Path, names: &[&str]) -> Result<HookChange> {
    let mut changed = false;
    for name in names {
        let path = dir.join(name);
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            changed = true;
        }
    }
    Ok(HookChange { changed })
}

/// A standalone hooks manifest: `{"hooks": {"<Event>": [{"hooks": [...]}]}}`.
fn hooks_manifest_json(hooks_by_event: &[(&HookEvent, String)]) -> String {
    let mut hooks = serde_json::Map::new();
    for (event, command) in hooks_by_event {
        hooks
            .entry(event.event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("hook event array")
            .push(json!({
                "hooks": [{ "type": "command", "command": command }]
            }));
    }

    let mut contents = serde_json::to_string_pretty(&json!({ "hooks": hooks }))
        .expect("static hooks manifest json");
    contents.push('\n');
    contents
}

fn write_if_changed(path: &Path, contents: &str) -> Result<bool> {
    if path.exists() {
        let existing = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if existing == contents {
            return Ok(false);
        }
    }
    fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

fn read_json_config(path: &Path) -> Result<JsonValue> {
    if !path.exists() {
        return Ok(JsonValue::Object(JsonMap::new()));
    }

    let contents =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    if contents.trim().is_empty() {
        return Ok(JsonValue::Object(JsonMap::new()));
    }

    serde_json::from_str(&contents).with_context(|| format!("failed to parse {}", path.display()))
}

fn write_json_config(path: &Path, root: &JsonValue) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let indent = existing_indent(path);
    let mut contents = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(&indent);
    serde::Serialize::serialize(
        root,
        &mut serde_json::Serializer::with_formatter(&mut contents, formatter),
    )?;
    contents.push(b'\n');
    fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))
}

/// The indentation a settings file already uses, read from its first indented
/// line, so rewriting its hooks leaves the rest as its owner's formatter keeps
/// it. A new file gets two spaces.
fn existing_indent(path: &Path) -> Vec<u8> {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| {
            contents.lines().find_map(|line| {
                let indent: String = line
                    .chars()
                    .take_while(|character| matches!(character, ' ' | '\t'))
                    .collect();
                (!indent.is_empty()).then_some(indent)
            })
        })
        .map_or_else(|| b"  ".to_vec(), String::into_bytes)
}

// The register templates from when a restore ran its tool under
// `session-guard launch`, which named the tab's shell in this variable. They
// name the installed binary, so they are matched as renderings, not exactly.
const LAUNCHER_ERA_CLAUDE_REGISTER: &str = r#"[ "$CLAUDE_CODE_ENTRYPOINT" = cli ] || exit 0; tool_pid="$PPID"; shell_pid="${SESSION_GUARD_SHELL_PID:-}"; [ -n "$shell_pid" ] || shell_pid="$(ps -o ppid= -p "$tool_pid" | tr -d ' ')"; if [ -n "$shell_pid" ]; then @SESSION_GUARD@ register --tool claude --pid "$tool_pid" --shell-pid "$shell_pid"; else @SESSION_GUARD@ register --tool claude --pid "$tool_pid"; fi"#;
const LAUNCHER_ERA_CODEX_REGISTER: &str = r#"tool_pid="$PPID"; shell_pid="${SESSION_GUARD_SHELL_PID:-}"; [ -n "$shell_pid" ] || shell_pid="$(ps -o ppid= -p "$tool_pid" | tr -d ' ')"; if [ -n "$shell_pid" ]; then @SESSION_GUARD@ register --tool codex --pid "$tool_pid" --shell-pid "$shell_pid"; else @SESSION_GUARD@ register --tool codex --pid "$tool_pid"; fi"#;

fn old_hook_commands() -> &'static [&'static str] {
    &[
        OLD_CLAUDE_REGISTER,
        OLD_CLAUDE_REGISTER_UNGATED,
        OLD_CLAUDE_REGISTER_PARENT,
        OLD_CLAUDE_REGISTER_ENV,
        OLD_CLAUDE_DEREGISTER_ENV,
        OLD_CODEX_REGISTER,
        OLD_CODEX_REGISTER_PARENT,
        OLD_CODEX_REGISTER_ENV,
        OLD_CODEX_DEREGISTER_ENV,
    ]
}

/// Every command template session-guard installs. Templates come from the
/// registry, so a new harness is covered the moment it is added.
fn hook_templates() -> impl Iterator<Item = &'static str> {
    Tool::all()
        .flat_map(|tool| match &tool.spec().integration {
            Integration::JsonSettings {
                register,
                deregister,
                ..
            } => vec![*register, *deregister],
            Integration::ScriptDir { deregister, .. } => vec![*deregister],
            Integration::PluginFile { .. } | Integration::ProcessScan => Vec::new(),
        })
        .chain([ACTIVITY_COMMAND])
}

/// Whether session-guard installed this command, current or retired, naming
/// any binary, so a reinstall replaces it and an uninstall leaves nothing.
fn is_own_hook(command: &str) -> bool {
    old_hook_commands().contains(&command)
        || old_hook_commands().iter().any(|retired| {
            is_rendering_of(command, &retired.replace("session-guard", SESSION_GUARD))
        })
        || hook_templates()
            .chain([LAUNCHER_ERA_CLAUDE_REGISTER, LAUNCHER_ERA_CODEX_REGISTER])
            .any(|template| is_rendering_of(command, template))
}

fn binary_word(word: &str) -> bool {
    if word == "session-guard" {
        return true;
    }
    if let Some(relative) = word.strip_prefix("${HOME}/") {
        return !relative.is_empty() && plain_path(Path::new(relative));
    }
    if Path::new(word).is_absolute() && plain_path(Path::new(word)) {
        return true;
    }
    word.strip_prefix('\'')
        .and_then(|quoted| quoted.strip_suffix('\''))
        .is_some_and(|quoted| {
            let path = quoted.replace("'\\''", "'");
            Path::new(&path).is_absolute() && shell_quote(&path) == word
        })
}

fn is_rendering_of(command: &str, template: &str) -> bool {
    let Some((prefix, rest)) = template.split_once(SESSION_GUARD) else {
        return command == template;
    };
    let Some(from_binary) = command.strip_prefix(prefix) else {
        return false;
    };
    let after_binary = rest
        .split_once(SESSION_GUARD)
        .map_or(rest, |(next, _)| next);
    let binary_length = if after_binary.is_empty() {
        Some(from_binary.len())
    } else {
        from_binary.find(after_binary)
    };
    binary_length.is_some_and(|length| {
        length > 0
            && binary_word(&from_binary[..length])
            && command == template.replace(SESSION_GUARD, &from_binary[..length])
    })
}

fn json_hook_commands(root: &JsonValue) -> impl Iterator<Item = &str> {
    root.get("hooks")
        .and_then(JsonValue::as_object)
        .into_iter()
        .flat_map(|hooks| hooks.values())
        .filter_map(JsonValue::as_array)
        .flatten()
        .filter_map(|group| group.get("hooks").and_then(JsonValue::as_array))
        .flatten()
        .filter_map(|hook| hook.get("command").and_then(JsonValue::as_str))
}

fn toml_tables(item: &Item) -> impl Iterator<Item = &dyn TableLike> {
    let tables = item
        .as_array_of_tables()
        .into_iter()
        .flatten()
        .map(|table| table as &dyn TableLike);
    let inline_tables = item
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_inline_table().map(|table| table as &dyn TableLike));
    tables.chain(inline_tables)
}

fn toml_hook_commands(root: &DocumentMut) -> impl Iterator<Item = &str> {
    root.get("hooks")
        .and_then(Item::as_table_like)
        .into_iter()
        .flat_map(|hooks| hooks.iter())
        .flat_map(|(_, event)| toml_tables(event))
        .filter_map(|group| group.get("hooks"))
        .flat_map(toml_tables)
        .filter_map(|hook| hook.get("command").and_then(Item::as_str))
}

fn ensure_json_hook(
    root: &mut JsonValue,
    event: &str,
    matcher: Option<&str>,
    command: &str,
) -> Result<bool> {
    let root = json_object_mut(root, "JSON settings root")?;
    let hooks = root
        .entry("hooks".to_string())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    let hooks = json_object_mut(hooks, "JSON hooks")?;
    let event_hooks = hooks
        .entry(event.to_string())
        .or_insert_with(|| JsonValue::Array(Vec::new()));
    let event_hooks = json_array_mut(event_hooks, event)?;

    if json_event_has_command(event_hooks, command) {
        return Ok(false);
    }

    let mut group = JsonMap::new();
    if let Some(matcher) = matcher {
        group.insert(
            "matcher".to_string(),
            JsonValue::String(matcher.to_string()),
        );
    }
    group.insert(
        "hooks".to_string(),
        JsonValue::Array(vec![json!({
            "type": "command",
            "command": command
        })]),
    );
    event_hooks.push(JsonValue::Object(group));
    Ok(true)
}

fn json_event_has_command(event_hooks: &[JsonValue], command: &str) -> bool {
    event_hooks.iter().any(|group| {
        group
            .get("hooks")
            .and_then(JsonValue::as_array)
            .is_some_and(|hooks| {
                hooks.iter().any(|hook| {
                    hook.get("command")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|existing| existing == command)
                })
            })
    })
}

fn remove_json_hook_commands(root: &mut JsonValue, is_removed: impl Fn(&str) -> bool) -> bool {
    let Some(hooks) = root.get_mut("hooks").and_then(JsonValue::as_object_mut) else {
        return false;
    };

    let mut changed = false;
    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        let Some(event_hooks) = hooks.get_mut(&event).and_then(JsonValue::as_array_mut) else {
            continue;
        };

        for group in event_hooks.iter_mut() {
            let Some(inner_hooks) = group.get_mut("hooks").and_then(JsonValue::as_array_mut) else {
                continue;
            };
            let before = inner_hooks.len();
            inner_hooks.retain(|hook| {
                hook.get("command")
                    .and_then(JsonValue::as_str)
                    .is_none_or(|command| !is_removed(command))
            });
            changed |= inner_hooks.len() != before;
        }

        let before = event_hooks.len();
        event_hooks.retain(|group| {
            group
                .get("hooks")
                .and_then(JsonValue::as_array)
                .is_none_or(|hooks| !hooks.is_empty())
        });
        changed |= event_hooks.len() != before;
    }

    let empty_events: Vec<String> = hooks
        .iter()
        .filter(|(_, value)| value.as_array().is_some_and(std::vec::Vec::is_empty))
        .map(|(event, _)| event.clone())
        .collect();
    for event in empty_events {
        hooks.remove(&event);
        changed = true;
    }

    changed
}

fn json_object_mut<'a>(
    value: &'a mut JsonValue,
    name: &str,
) -> Result<&'a mut JsonMap<String, JsonValue>> {
    value
        .as_object_mut()
        .with_context(|| format!("{name} must be a JSON object"))
}

fn json_array_mut<'a>(value: &'a mut JsonValue, name: &str) -> Result<&'a mut Vec<JsonValue>> {
    value
        .as_array_mut()
        .with_context(|| format!("{name} hooks must be a JSON array"))
}

fn read_toml_config(path: &Path) -> Result<DocumentMut> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let contents =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    contents
        .parse()
        .with_context(|| format!("failed to parse {}", path.display()))
}

fn write_toml_config(path: &Path, root: &DocumentMut) -> Result<()> {
    fs::write(path, root.to_string()).with_context(|| format!("failed to write {}", path.display()))
}

fn retain_toml_tables(item: &mut Item, mut keep: impl FnMut(&mut dyn TableLike) -> bool) -> bool {
    if let Some(tables) = item.as_array_of_tables_mut() {
        let before = tables.len();
        for index in (0..tables.len()).rev() {
            if !keep(tables.get_mut(index).unwrap()) {
                tables.remove(index);
            }
        }
        return tables.len() != before;
    }
    if let Some(values) = item.as_array_mut() {
        let before = values.len();
        for index in (0..values.len()).rev() {
            if let Some(table) = values
                .get_mut(index)
                .and_then(toml_edit::Value::as_inline_table_mut)
                && !keep(table)
            {
                values.remove(index);
            }
        }
        return values.len() != before;
    }
    false
}

fn toml_array_is_empty(item: &Item) -> bool {
    item.as_array_of_tables()
        .is_some_and(toml_edit::ArrayOfTables::is_empty)
        || item.as_array().is_some_and(toml_edit::Array::is_empty)
}

fn remove_toml_hook_commands(root: &mut DocumentMut) -> bool {
    let Some(hooks) = root.get_mut("hooks").and_then(Item::as_table_like_mut) else {
        return false;
    };
    let mut changed = false;
    let mut empty_events = Vec::new();
    for (event, groups) in hooks.iter_mut() {
        let mut handlers_removed = false;
        retain_toml_tables(groups, |group| {
            let Some(handlers) = group.get_mut("hooks") else {
                return true;
            };
            let removed = retain_toml_tables(handlers, |handler| {
                handler
                    .get("command")
                    .and_then(Item::as_str)
                    .is_none_or(|command| !is_own_hook(command))
            });
            handlers_removed |= removed;
            !removed || !toml_array_is_empty(handlers)
        });
        if handlers_removed {
            changed = true;
            if toml_array_is_empty(groups) {
                empty_events.push(event.to_string());
            }
        }
    }
    for event in empty_events {
        hooks.remove(&event);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{
        CLAUDE_DEREGISTER, CLAUDE_REGISTER, CODEX_DEREGISTER, CODEX_REGISTER, GROK_DEREGISTER,
        GROK_HOOKS_FILE_NAME, GROK_REGISTER_SCRIPT_NAME, OPENCODE_PLUGIN_NAME,
    };

    #[test]
    fn claude_hook_install_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        assert!(install_at(crate::tool("claude"), &path).unwrap().changed);
        assert!(!install_at(crate::tool("claude"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert!(json_event_has_command(
            stop,
            &test_binary().command(CLAUDE_REGISTER)
        ));
    }

    #[test]
    fn claude_install_replaces_ungated_register_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            json!({
                "hooks": {
                    "SessionStart": [{
                        "matcher": "startup|resume",
                        "hooks": [{
                            "type": "command",
                            "command": OLD_CLAUDE_REGISTER_UNGATED
                        }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert!(install_at(crate::tool("claude"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(
            start,
            &test_binary().command(CLAUDE_REGISTER)
        ));
        assert!(!json_event_has_command(start, OLD_CLAUDE_REGISTER_UNGATED));
    }

    #[test]
    fn a_refresh_replaces_the_launcher_era_register_hooks_instead_of_adding_beside_them() {
        for (tool, file, retired, current) in [
            (
                "claude",
                "settings.json",
                LAUNCHER_ERA_CLAUDE_REGISTER,
                CLAUDE_REGISTER,
            ),
            (
                "codex",
                "hooks.json",
                LAUNCHER_ERA_CODEX_REGISTER,
                CODEX_REGISTER,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(file);
            let installed = test_binary().command(retired);
            fs::write(
                &path,
                json!({"hooks": {"SessionStart": [{
                    "matcher": "startup|resume",
                    "hooks": [{"type": "command", "command": installed}]
                }]}})
                .to_string(),
            )
            .unwrap();

            assert!(install_at(crate::tool(tool), &path).unwrap().changed);

            let root = read_json_config(&path).unwrap();
            let start = root["hooks"]["SessionStart"].as_array().unwrap();
            assert!(json_event_has_command(
                start,
                &test_binary().command(current)
            ));
            assert!(!json_event_has_command(start, &installed), "{tool}");
            let registers = start
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap())
                .filter(|hook| hook["command"].as_str().unwrap().contains(" register "))
                .count();
            assert_eq!(registers, 1, "{tool}");
        }
    }

    #[test]
    fn a_refresh_retires_rendered_old_hooks_even_beside_current_hooks() {
        for (tool, file, retired, current) in [
            (
                "claude",
                "settings.json",
                OLD_CLAUDE_REGISTER_UNGATED,
                CLAUDE_REGISTER,
            ),
            (
                "claude",
                "settings.json",
                OLD_CLAUDE_REGISTER_PARENT,
                CLAUDE_REGISTER,
            ),
            (
                "codex",
                "hooks.json",
                OLD_CODEX_REGISTER_PARENT,
                CODEX_REGISTER,
            ),
        ] {
            for binary in [
                test_binary(),
                Binary::at(
                    Path::new("/opt/Agent's tools/session-guard"),
                    Path::new(TEST_HOME),
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(file);
                let retired = retired.replace("session-guard", &binary.command);
                let current = test_binary().command(current);
                let unrelated = "echo 'session-guard register --tool codex'";
                fs::write(
                    &path,
                    json!({
                        "model": "user-choice",
                        "hooks": {"SessionStart": [{
                            "matcher": "startup|resume",
                            "hooks": [
                                {"type": "command", "command": retired},
                                {"type": "command", "command": current},
                                {"type": "command", "command": unrelated}
                            ]
                        }]}
                    })
                    .to_string(),
                )
                .unwrap();

                assert!(
                    install_at(crate::tool(tool), &path).unwrap().changed,
                    "{tool}"
                );
                let root = read_json_config(&path).unwrap();
                let start = root["hooks"]["SessionStart"].as_array().unwrap();
                assert!(!json_event_has_command(start, &retired));
                assert!(json_event_has_command(start, &current));
                assert!(json_event_has_command(start, unrelated));
                assert_eq!(root["model"], "user-choice");
                assert_eq!(
                    start
                        .iter()
                        .flat_map(|group| group["hooks"].as_array().unwrap())
                        .filter(|hook| hook["command"] == current)
                        .count(),
                    1
                );
                assert!(!install_at(crate::tool(tool), &path).unwrap().changed);
            }
        }
    }

    #[test]
    fn retired_template_arguments_are_not_treated_as_an_installed_binary() {
        for template in [
            OLD_CLAUDE_REGISTER_PARENT.replace("session-guard", SESSION_GUARD),
            OLD_CODEX_REGISTER_PARENT.replace("session-guard", SESSION_GUARD),
            CODEX_REGISTER.to_owned(),
        ] {
            for word in [
                "echo session-guard",
                "/opt/guard; echo",
                "'relative path/guard'",
            ] {
                assert!(
                    !is_own_hook(&template.replace(SESSION_GUARD, word)),
                    "{word}"
                );
            }
            for word in [
                "${HOME}/.cargo/bin/session-guard",
                "/opt/bin/session-guard",
                "'/opt/Native tools/session-guard'",
            ] {
                assert!(
                    is_own_hook(&template.replace(SESSION_GUARD, word)),
                    "{word}"
                );
            }
        }
    }

    #[test]
    fn a_refresh_keeps_the_settings_files_own_indentation() {
        for indent in ["\t", "    ", "  "] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hooks.json");
            fs::write(&path, format!("{{\n{indent}\"model\": \"x\"\n}}\n")).unwrap();

            assert!(install_at(crate::tool("codex"), &path).unwrap().changed);

            let written = fs::read_to_string(&path).unwrap();
            assert!(
                written.starts_with(&format!("{{\n{indent}\"")),
                "{indent:?}: {written}"
            );
            assert!(
                written.lines().skip(1).all(|line| {
                    let rest = line.trim_start_matches(indent);
                    !rest.starts_with([' ', '\t'])
                }),
                "{indent:?}: {written}"
            );
        }
    }

    #[test]
    fn claude_install_replaces_parent_only_register_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            json!({
                "hooks": {
                    "SessionStart": [{
                        "matcher": "startup|resume",
                        "hooks": [{
                            "type": "command",
                            "command": OLD_CLAUDE_REGISTER_PARENT
                        }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert!(install_at(crate::tool("claude"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(
            start,
            &test_binary().command(CLAUDE_REGISTER)
        ));
        assert!(!json_event_has_command(start, OLD_CLAUDE_REGISTER_PARENT));
    }

    #[test]
    fn claude_install_replaces_old_env_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            json!({
                "hooks": {
                    "SessionStart": [{
                        "hooks": [{
                            "type": "command",
                            "command": OLD_CLAUDE_REGISTER_ENV
                        }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert!(install_at(crate::tool("claude"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(
            start,
            &test_binary().command(CLAUDE_REGISTER)
        ));
        assert!(!json_event_has_command(start, OLD_CLAUDE_REGISTER_ENV));
    }

    #[test]
    fn codex_hook_install_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");

        assert!(install_at(crate::tool("codex"), &path).unwrap().changed);
        assert!(!install_at(crate::tool("codex"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert!(json_event_has_command(
            stop,
            &test_binary().command(ACTIVITY_COMMAND)
        ));
        assert!(json_event_has_command(
            root["hooks"]["Interrupt"].as_array().unwrap(),
            &test_binary().command(ACTIVITY_COMMAND)
        ));
        let end = root["hooks"]["SessionEnd"].as_array().unwrap();
        assert!(json_event_has_command(
            end,
            &test_binary().command(CODEX_DEREGISTER)
        ));
        assert!(!dir.path().join("config.toml").exists());
    }

    #[test]
    fn codex_install_replaces_parent_only_register_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        fs::write(
            &old_path,
            format!(
                r#"[[hooks.SessionStart]]

[[hooks.SessionStart.hooks]]
type = "command"
command = "{}"
"#,
                OLD_CODEX_REGISTER_PARENT
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            ),
        )
        .unwrap();

        assert!(json_hooks_installed(&path, Some("config.toml")).unwrap());
        assert!(install_at(crate::tool("codex"), &path).unwrap().changed);
        assert!(!toml_file_has_own_hook(&old_path).unwrap());
        assert!(!install_at(crate::tool("codex"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(
            start,
            &test_binary().command(CODEX_REGISTER)
        ));
        assert!(!json_event_has_command(start, OLD_CODEX_REGISTER_PARENT));
    }

    #[test]
    fn codex_install_replaces_old_env_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        fs::write(
            &old_path,
            format!(
                r#"[[hooks.SessionStart]]

[[hooks.SessionStart.hooks]]
type = "command"
command = '{OLD_CODEX_REGISTER_ENV}'
"#
            ),
        )
        .unwrap();

        assert!(json_hooks_installed(&path, Some("config.toml")).unwrap());
        assert!(install_at(crate::tool("codex"), &path).unwrap().changed);
        assert!(!toml_file_has_own_hook(&old_path).unwrap());
        assert!(!install_at(crate::tool("codex"), &path).unwrap().changed);

        let root = read_json_config(&path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(
            start,
            &test_binary().command(CODEX_REGISTER)
        ));
        assert!(!json_event_has_command(start, OLD_CODEX_REGISTER_ENV));
    }

    #[test]
    fn codex_migration_preserves_other_hooks_comments_and_trust() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let target = dir.path().join("shared-hooks.json");
        fs::write(&target, r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"git-signing-guard"}]}]}}"#).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let old_path = dir.path().join("config.toml");
        let remaining = r"# Keep this model choice.
model = 'example-model' # and this comment

[hooks.state.'old-source:stop:0:0']
trusted_hash = 'example-hash'

[[hooks.Stop]]
matcher = 'keep-this-matcher'
[[hooks.Stop.hooks]]
type = 'command'
command = 'other-hook' # keep this handler
";
        let legacy = format!(
            "{remaining}\n[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = '{OLD_CODEX_REGISTER_ENV}'\n"
        );
        fs::write(&old_path, legacy).unwrap();

        assert!(install_at(crate::tool("codex"), &path).unwrap().changed);
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&old_path).unwrap(), remaining);
        let root = read_json_config(&path).unwrap();
        let commands: Vec<_> = json_hook_commands(&root).collect();
        assert!(commands.contains(&"git-signing-guard"));
        assert_eq!(commands.len(), 10);
        assert!(!install_at(crate::tool("codex"), &path).unwrap().changed);
    }

    #[test]
    fn codex_migration_handles_inline_hook_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        fs::write(&old_path, format!(r"[hooks]
Stop = [{{ hooks = [{{ type = 'command', command = '{OLD_CODEX_DEREGISTER_ENV}' }}, {{type = 'command', command = 'other-hook'}}] }}]
SessionEnd = [{{ hooks = [{{ type = 'command', command = '{OLD_CODEX_DEREGISTER_ENV}' }}] }}]
")).unwrap();
        assert!(json_hooks_installed(&path, Some("config.toml")).unwrap());
        install_at(crate::tool("codex"), &path).unwrap();
        let remaining = read_toml_config(&old_path).unwrap();
        assert_eq!(
            toml_hook_commands(&remaining).collect::<Vec<_>>(),
            ["other-hook"]
        );
        assert!(remaining["hooks"].get("SessionEnd").is_none());
    }

    #[test]
    fn codex_failed_json_write_keeps_toml_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        let legacy = format!(
            "[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = '{OLD_CODEX_DEREGISTER_ENV}'\n"
        );
        fs::write(&old_path, &legacy).unwrap();
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(install_at(crate::tool("codex"), &path).is_err());
        assert_eq!(fs::read_to_string(&old_path).unwrap(), legacy);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn codex_invalid_json_keeps_toml_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        let legacy = format!(
            "[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = '{OLD_CODEX_DEREGISTER_ENV}'\n"
        );
        fs::write(&old_path, &legacy).unwrap();
        fs::write(&path, "{invalid").unwrap();
        assert!(install_at(crate::tool("codex"), &path).is_err());
        assert_eq!(fs::read_to_string(&old_path).unwrap(), legacy);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{invalid");
    }

    #[test]
    fn codex_uninstall_removes_both_current_and_legacy_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let old_path = dir.path().join("config.toml");
        install_at(crate::tool("codex"), &path).unwrap();
        let legacy = format!(
            "# Preserve this setting.\nmodel = 'example-model'\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = 'command'\ncommand = '{OLD_CODEX_DEREGISTER_ENV}'\n"
        );
        fs::write(&old_path, legacy).unwrap();
        assert!(remove_at(crate::tool("codex"), &path).unwrap().changed);
        assert!(!json_hooks_installed(&path, Some("config.toml")).unwrap());
        assert_eq!(
            fs::read_to_string(&old_path).unwrap(),
            "# Preserve this setting.\nmodel = 'example-model'\n"
        );
        assert!(!remove_at(crate::tool("codex"), &path).unwrap().changed);
    }

    #[test]
    fn grok_hook_install_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_dir = dir.path().join("hooks");

        assert!(install_at(crate::tool("grok"), &hooks_dir).unwrap().changed);
        assert!(!install_at(crate::tool("grok"), &hooks_dir).unwrap().changed);

        let json_path = hooks_dir.join(GROK_HOOKS_FILE_NAME);
        let script_path = hooks_dir.join(GROK_REGISTER_SCRIPT_NAME);
        assert!(json_path.is_file());
        assert!(script_path.is_file());
        assert!(is_executable(&script_path));

        let root = read_json_config(&json_path).unwrap();
        let start = root["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert!(json_event_has_command(start, GROK_REGISTER_SCRIPT_NAME));
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert!(json_event_has_command(stop, GROK_REGISTER_SCRIPT_NAME));
        let end = root["hooks"]["SessionEnd"].as_array().unwrap();
        assert!(json_event_has_command(
            end,
            &test_binary().command(GROK_DEREGISTER)
        ));
        let script = fs::read_to_string(&script_path).unwrap();
        assert!(script.contains("GROK_SESSION_ID"));
        assert!(script.contains("GROK_WORKSPACE_ROOT"));
        assert!(script.contains("/bin/ps"));

        assert!(script.contains("set -- ${HOME}/.cargo/bin/session-guard register"));

        // Grok expands $VAR in the JSON command field and fails the hook when
        // the variable is unset (e.g. $PPID); only HOME is always set.
        let json_text = fs::read_to_string(json_path).unwrap();
        assert!(json_text.contains("${HOME}/.cargo/bin/session-guard deregister"));
        assert!(!json_text.replace("${HOME}", "").contains('$'));
    }

    #[test]
    fn opencode_plugin_install_is_idempotent_and_removable() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins/session-guard");
        let retired = dir.path().join("plugin/session-guard.js");
        fs::create_dir_all(retired.parent().unwrap()).unwrap();
        fs::write(&retired, "export const SessionGuard = async () => ({});\n").unwrap();

        assert!(
            install_at(crate::tool("opencode"), &plugin_dir)
                .unwrap()
                .changed
        );
        assert!(!retired.exists(), "the OpenCode 1 plugin stayed installed");
        assert!(
            !install_at(crate::tool("opencode"), &plugin_dir)
                .unwrap()
                .changed
        );

        let path = plugin_dir.join(OPENCODE_PLUGIN_NAME);
        let contents = fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains(r#"const SESSION_GUARD = "/Users/tester/.cargo/bin/session-guard";"#)
        );
        assert!(!contents.contains(SESSION_GUARD));
        assert!(contents.contains(r#"id: "session-guard""#));
        assert!(contents.contains("export default {"));

        assert!(
            remove_at(crate::tool("opencode"), &plugin_dir)
                .unwrap()
                .changed
        );
        assert!(!path.exists());
        assert!(
            !remove_at(crate::tool("opencode"), &plugin_dir)
                .unwrap()
                .changed
        );
    }

    #[test]
    fn grok_hook_remove_deletes_owned_files() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_dir = dir.path().join("hooks");
        assert!(install_at(crate::tool("grok"), &hooks_dir).unwrap().changed);
        assert!(remove_at(crate::tool("grok"), &hooks_dir).unwrap().changed);
        assert!(!hooks_dir.join(GROK_HOOKS_FILE_NAME).exists());
        assert!(!hooks_dir.join(GROK_REGISTER_SCRIPT_NAME).exists());
        assert!(!remove_at(crate::tool("grok"), &hooks_dir).unwrap().changed);
    }

    #[test]
    fn installs_name_the_binary_and_replace_bare_name_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let bare = |template: &str| template.replace(SESSION_GUARD, "session-guard");
        let unrelated = "/opt/homebrew/bin/claude-title hook";
        fs::write(
            &path,
            json!({"hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": bare(CLAUDE_REGISTER)}]},
                    {"hooks": [{"type": "command", "command": unrelated}]}
                ],
                "SessionEnd": [
                    {"hooks": [{"type": "command", "command": bare(CLAUDE_DEREGISTER)}]}
                ]
            }})
            .to_string(),
        )
        .unwrap();
        assert_eq!(bare(CLAUDE_DEREGISTER), "session-guard deregister");
        assert!(json_file_has_own_hook(&path).unwrap());

        assert!(install_at(crate::tool("claude"), &path).unwrap().changed);
        let root = read_json_config(&path).unwrap();
        let commands: Vec<&str> = json_hook_commands(&root).collect();
        assert!(commands.contains(&unrelated));
        assert!(commands.contains(&"${HOME}/.cargo/bin/session-guard deregister"));
        assert!(
            !commands
                .iter()
                .any(|command| command.contains("'session-guard'"))
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.contains("${HOME}/.cargo/bin/session-guard register"))
                .count(),
            2
        );
        assert!(json_file_has_own_hook(&path).unwrap());

        assert!(remove_json_hooks(&path).unwrap().changed);
        let root = read_json_config(&path).unwrap();
        assert_eq!(json_hook_commands(&root).collect::<Vec<_>>(), [unrelated]);
        assert!(!json_file_has_own_hook(&path).unwrap());
    }

    #[test]
    fn a_moved_binary_replaces_the_previous_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let moved = Binary::at(
            Path::new("/opt/session guard/bin/session-guard"),
            Path::new(TEST_HOME),
        );
        assert_eq!(
            moved.command(CODEX_DEREGISTER),
            "'/opt/session guard/bin/session-guard' deregister"
        );
        install_with(crate::tool("codex"), &path, &moved).unwrap();
        assert!(json_file_has_own_hook(&path).unwrap());
        assert!(install_at(crate::tool("codex"), &path).unwrap().changed);
        let root = read_json_config(&path).unwrap();
        assert!(!json_hook_commands(&root).any(|command| command.contains("/opt/")));
        assert!(!install_at(crate::tool("codex"), &path).unwrap().changed);
    }

    #[test]
    fn only_exact_renderings_of_a_template_are_recognized() {
        let template = "@SESSION_GUARD@ register; @SESSION_GUARD@ deregister";
        assert!(is_rendering_of(&test_binary().command(template), template));
        assert!(is_rendering_of(
            &template.replace(SESSION_GUARD, "/x/sg"),
            template
        ));
        let mixed = template
            .replacen(SESSION_GUARD, "/x/sg", 1)
            .replace(SESSION_GUARD, "/y/sg");
        assert!(!is_rendering_of(&mixed, template));
        assert!(!is_rendering_of(
            &template.replace(SESSION_GUARD, ""),
            template
        ));
        assert!(!is_rendering_of(
            "session-guard deregister --all",
            CLAUDE_DEREGISTER
        ));
        assert!(!is_rendering_of(
            "/opt/homebrew/bin/claude-title hook",
            CLAUDE_DEREGISTER
        ));
    }

    #[test]
    fn hook_updates_keep_the_settings_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"statusLine": {"type": "command"}, "env": {"Z": "1", "A": "2"},
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "y"}]}], "PreToolUse": [{"hooks": [{"type": "command", "command": "x"}]}]}}"#,
        )
        .unwrap();
        install_at(crate::tool("claude"), &path).unwrap();
        let root = read_json_config(&path).unwrap();
        let keys = |value: &JsonValue| {
            value
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&root), ["statusLine", "env", "hooks"]);
        assert_eq!(keys(&root["env"]), ["Z", "A"]);
        assert_eq!(keys(&root["hooks"])[..2], ["Stop", "PreToolUse"]);

        let toml_path = dir.path().join("config.toml");
        fs::write(&toml_path, "model = \"m\"\napproval_policy = \"never\"\n").unwrap();
        let contents = fs::read_to_string(&toml_path).unwrap();
        install_at(crate::tool("codex"), &dir.path().join("hooks.json")).unwrap();
        assert_eq!(fs::read_to_string(&toml_path).unwrap(), contents);
    }

    #[test]
    fn antigravity_named_hooks_preserve_other_names_and_user_handlers() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hooks.json");
        let original = json!({
            "other-hook": {"Stop": [{"command": "echo other"}]},
            "session-guard": {"Stop": [{"command": "echo user"}]}
        });
        fs::write(&path, original.to_string()).unwrap();
        assert!(
            install_at(crate::tool("antigravity"), &path)
                .unwrap()
                .changed
        );
        assert!(
            !install_at(crate::tool("antigravity"), &path)
                .unwrap()
                .changed
        );
        let installed = read_json_config(&path).unwrap();
        assert_eq!(installed["other-hook"], original["other-hook"]);
        assert_eq!(
            installed["session-guard"]["Stop"][0],
            original["session-guard"]["Stop"][0]
        );
        assert!(
            installed["session-guard"]["SessionStart"][0]
                .get("command")
                .is_some()
        );
        assert!(installed["session-guard"].get("SessionEnd").is_none());
        assert!(
            remove_at(crate::tool("antigravity"), &path)
                .unwrap()
                .changed
        );
        assert_eq!(read_json_config(&path).unwrap(), original);
    }

    #[test]
    fn muse_hooks_keep_native_preferences_and_do_not_treat_unload_as_exit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let original =
            json!({"model":"muse-ember-1.1", "model_reasoning_efforts":{"muse-ember-1.1":"max"}});
        fs::write(&path, original.to_string()).unwrap();
        assert!(install_at(crate::tool("muse"), &path).unwrap().changed);
        assert!(!install_at(crate::tool("muse"), &path).unwrap().changed);
        let installed = read_json_config(&path).unwrap();
        assert_eq!(installed["model"], original["model"]);
        assert_eq!(
            installed["model_reasoning_efforts"],
            original["model_reasoning_efforts"]
        );
        assert!(installed["hooks"].get("SessionEnd").is_none());
        assert!(remove_at(crate::tool("muse"), &path).unwrap().changed);
        let removed = read_json_config(&path).unwrap();
        assert_eq!(removed["model"], original["model"]);
        assert_eq!(
            removed["model_reasoning_efforts"],
            original["model_reasoning_efforts"]
        );
        assert_eq!(json_hook_commands(&removed).count(), 0);
    }
}
