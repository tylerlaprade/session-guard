# How it works

session-guard has two parts. Hooks in each agent record its sessions. A background program, the daemon, watches those sessions and reopens the ones that were cut off.

## Hooks

`session-guard install` adds hooks for each agent it finds on your `PATH`. It leaves your other settings and hooks alone.

| Agent | File |
| --- | --- |
| Claude Code | `~/.claude/settings.json` |
| Codex | `~/.codex/hooks.json` |
| Grok | `~/.grok/hooks/session-guard.json` and `session-guard-register.sh` |
| OpenCode | `~/.config/opencode/plugins/session-guard/tui.js` |
| Muse Code | `~/.config/muse/settings.json` |
| Antigravity | `~/.gemini/config/hooks.json` |

The installer follows `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME` and `OPENCODE_CONFIG_DIR` if you set them, and `XDG_CONFIG_HOME` for Muse Code. The daemon doesn't see variables you set in your shell, so it looks for old conversations in the default folders.

The hooks point at the `session-guard` program that installed them. If you move that program, run `session-guard install --terminal <name>` again.

Editors have no hooks, so the daemon looks for them once a minute.

## The daemon

The daemon is a LaunchAgent at `~/Library/LaunchAgents/com.tylerlaprade.session-guard.plist`. It starts when you log in, and macOS restarts it if it stops. Each time it starts, it updates the hooks that are already installed. If that changes Codex's hooks, Codex asks you to approve them again, and they don't run until you do.

If you build session-guard from a checkout, run `session-guard install --terminal <name>` after each build. Don't restart the daemon with `launchctl kickstart -k`, because macOS can refuse to start the new build.

## How it tells a crash from a normal exit

Most agents report that a session ended both when you quit and when the terminal goes down around them. About ten seconds later, the daemon checks the terminal the session was in:

- If the terminal is still running, you ended the session, and it stays closed.
- If the terminal is gone, the session is marked to come back.

The daemon also watches each agent's process. If the agent is killed by a crash signal or `kill -9` while its tab is open, the daemon resumes it there, in Ghostty and Rex. It waits if the Mac is critically low on memory. For Muse Code, Antigravity and editors, which don't report the end of a session, a normal exit counts as you quitting.

Sessions are matched by process ID and start time together, so a reused process ID isn't mistaken for an old session. How long a session has been idle doesn't matter.

A session only counts as restored once the agent is running again. If that doesn't happen within 15 seconds, session-guard may [try once more](sessions.md#when-a-session-doesnt-come-back). If the agent still isn't running, the session is kept and reported as failed.

## Screen Time

macOS has no public way to ask whether Screen Time is blocking an app, so the daemon follows the messages that macOS writes to its system log. If it can't tell, it waits.

## Files

Everything is in `~/.config/session-guard`:

| File | Contents |
| --- | --- |
| `active-sessions.json` | The sessions being tracked or waiting to come back |
| `last-sessions.json` | The last session that ended normally in each shell |
| `terminal` | The terminal you chose |
| `daemon.log` | What the daemon did and why |
| `log-only` | Create this empty file to turn off notifications about failed sessions, for example on a Mac nobody sits at. The log still records them. |
| `terminal-process` | Your terminal's process name, if it [isn't the usual one](terminals.md) |

If `active-sessions.json` is damaged, session-guard sets it aside as `active-sessions.json.corrupt-<time>` and starts a new one.
