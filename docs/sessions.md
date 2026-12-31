# Sessions

## What gets tracked

session-guard tracks sessions you run in a terminal tab. It ignores desktop apps, IDE panels, subagents and headless runs such as `claude -p` or `codex exec`.

| Agent | How it's resumed | Notes |
| --- | --- | --- |
| Claude Code | `claude --resume <id>` | Background sessions that Remote Control starts are tracked too. |
| Codex | `codex resume <id>` | Needs Codex 0.145 or newer to report when a session ends. See [Codex](#codex) below. |
| Grok | `grok --resume <id>` | Sessions that run through Grok's shared leader aren't tracked. |
| OpenCode | `opencode --session <id>` | Needs OpenCode 2. |
| Muse Code | `muse resume <id>` | |
| Antigravity | `agy --conversation <id>` | |
| Vim, Neovim, Helix | The exact command you ran | Only when you started the editor from a shell prompt. An editor opened by `git commit` or by an agent doesn't count. |

Editors are found by a check that runs once a minute, so one you opened a few seconds before a crash can be missed.

## Which folder it reopens in

A session reopens in the folder where you last started or resumed it, even if the agent has changed folders since, because that folder decides which project instructions the agent loads. If you moved a Claude Code session with `/cd`, it reopens in the folder you moved it to. If that folder is gone, session-guard tries the folder where the conversation began, then the last one the agent reported. If none of them exist, the session is dropped and the log names it.

If you use [cw](https://github.com/tylerlaprade/cw), which gives each session its own git worktree, session-guard asks it to rebuild a missing worktree before giving up. It looks for `cw` at `~/.cargo/bin/cw`.

## Continuing interrupted work

session-guard only tells an agent to continue when it has evidence that the agent was working. A session that was idle, waiting for your approval, or in an unknown state reopens without a prompt. No setting turns this off.

**Claude Code** reruns the turn that was cut off, or answers a message it hadn't started on. session-guard does this by setting `CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1` on the resume command. That variable is undocumented and could stop working in a future version. Don't put it in your own settings, because Claude Code would then also rerun turns you ended by closing a tab.

Two more things happen only with Claude Code:

- If the crash came right after you pressed Return, before Claude Code saved your message, session-guard sends the message again. Images can't be recovered, and the message says so. Slash commands and `!` commands aren't sent again.
- If Claude was idle but had background tasks running, such as shells or subagents, it gets a prompt that lists them and asks it to check what finished.

**Codex and Grok** receive the prompt `continue`, but only if they were cut off between tool calls, with at least one finished in that turn. If the agent was running a command, hadn't used a tool yet, or had asked for your approval during the turn, it reopens without a prompt.

Codex also needs you to have approved its hooks. session-guard never sends `continue` to a Codex session on the [shared server](#codex), because the server runs those turns and closing a tab doesn't stop them. After your Mac crashes, check those sessions yourself.

**OpenCode, Muse Code, Antigravity and editors** always reopen without a prompt.

## Claude Code's model

A Claude Code session resumes on the newest model in the family its last reply came from: Opus, Sonnet, Haiku or Fable. It keeps its effort level only if that's still the same model. Otherwise, it uses the new model's default effort.

## Codex

Newer versions of Codex run every tab's session through one shared server, unless you start Codex with `--no-daemon`. If `codex --help` lists that option, yours is one of them. The shared server has a few effects:

- A session on the shared server isn't tracked until you type a prompt into it. The exception is an idle `codex resume <id>` in Rex, which is picked up within a minute.
- session-guard can only track these sessions if you've approved its Codex hooks.
- If you quit Codex within about a second of the session being tracked, or while session-guard's background program is restarting, it can miss that you quit. The session might then reopen after a crash.

## Killing a session on purpose

`kill -9` looks the same as a crash, so session-guard brings the session back. Run `session-guard forget` with the agent's process ID just before you kill it:

```sh
session-guard forget 12345
kill -9 12345
```

`session-guard status` shows each session's process ID. With a plain `kill`, an agent that tells session-guard when it exits normally counts as quit. Claude Code does. If you're not sure about yours, run `forget` first.

## When a session doesn't come back

If a session doesn't start within 15 seconds in Ghostty or Rex, session-guard types its resume command once more after the other sessions have opened. It skips the second try if you've typed in that tab or closed it.

A session that still fails stays saved, and a notification names it. Run `session-guard restore` to try again. If the agent was killed and its tab stayed open, you may get no notification, and `status` marks the session as `recoverable`. Resume it yourself with the agent's own command, or use `session-guard restore --all`. Then check `~/.config/session-guard/daemon.log`, because the background program does the work and writes the result there. Running `restore` usually doesn't tell the agent to continue, so check whether it was in the middle of something.

If macOS blocked session-guard from controlling Ghostty, iTerm2 or Terminal, it can't open tabs there. Allow it in System Settings, under Privacy & Security > Automation.

`session-guard status` marks a session as one of these:

- `active`: running now
- `ending`: just closed, and session-guard is working out whether you closed it or the terminal went down
- `pending`: will reopen by itself, or when you run `session-guard restore`
- `recoverable`: only reopens with `session-guard restore --all`, and is forgotten after seven days

Pending sessions never expire.

`restore` never opens a second copy of a session whose tab still has a live shell. If an agent died and its tab is still open, close the tab before you run `restore --all`.

To bring back one `recoverable` session without opening the rest, go to its folder and run its resume command from [the table above](#what-gets-tracked). `status` shortens both, but `~/.config/session-guard/active-sessions.json` has the full folder and ID.

When session-guard has nothing saved, as on a new install or after its list was damaged, it fills the list from the past seven days of conversations and marks them `recoverable`. OpenCode's conversations aren't included, because it keeps them in a database.
