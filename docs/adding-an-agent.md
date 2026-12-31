# Adding an agent

Each agent is one `Harness` entry in the `HARNESSES` list in [`src/harness.rs`](../src/harness.rs). Copy the entry closest to the agent you're adding and change its values. The comments on the `Harness` struct describe most of the fields.

You need to know:

- the agent's command, and the command that resumes a session by ID
- where it keeps its settings and its conversations
- how it runs hooks when a session starts and ends

## Hooks

`integration` says how session-guard adds its hooks:

| Value | Use it when | Example |
| --- | --- | --- |
| `JsonSettings` | The agent reads hooks from a JSON file | Claude Code, Codex |
| `ScriptDir` | The agent has a hooks folder that holds a script and a manifest | Grok |
| `PluginFile` | The agent loads plugins from a folder | OpenCode |

`ProcessScan` is for programs without hooks. Only editors use it. An agent that keeps hooks in another format needs a new `Integration` variant.

## Finding old conversations

`discovery` tells session-guard where to find recent conversations when it has no sessions saved. Use `Jsonl` for `.jsonl` transcripts, `SummaryDirs` for one folder per session with a JSON summary, or `Opaque` if there are no files to read.

If the agent saves subagents or scripted runs in the same place, leave them out with `accept` for `Jsonl`, or in the function that reads the summary for `SummaryDirs`. Otherwise, a new install offers them as if you had opened them.

If an agent needs special handling, such as pulling the session ID out of a filename, put a function in its entry. Don't add a check for that agent anywhere else in the code.

## Testing

`cargo test` checks that every entry has a unique ID, a resume command that contains `{session_id}`, at least one hook event if it uses hooks, and paths that resolve. One test, `name_list_reads_as_a_sentence`, spells out every agent's name, so add yours there.
