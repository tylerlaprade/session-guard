# session-guard

`session-guard` tracks active Claude Code, Codex CLI, Grok, OpenCode, Muse Code, and Antigravity
sessions, along with Helix, Vim, and Neovim editors opened at a shell prompt,
and restores them after a macOS crash or reboot.

Licensed under [GPL-3.0-only](LICENSE).

## Install

```sh
cargo install --path .
session-guard install --terminal ghostty
```

Supported terminal values:

| Value | Restore behavior |
| --- | --- |
| `ghostty` | Opens tabs in Ghostty via its native AppleScript scripting dictionary (`new tab with configuration`). No keystroke automation, so no Accessibility permission is needed. Restoration waits for the restored tool to come up, which a tab whose surface never starts cannot do. Failed launches remain pending. One restore pass keeps its tabs in one window, even when another window comes to the front mid-restore. |
| `iterm2` | Opens tabs in the current iTerm2 window. |
| `terminal` | Uses Terminal.app `do script`. |
| `kitty` | Uses `kitty @ launch --type=tab`. |
| `wezterm` | Uses `wezterm cli spawn`. |
| `alacritty` | Alacritty has no tab control API, so restores open new windows. |
| `rex` | Types the restore into the tab Rex brought back after the crash. When that tab is busy, opens a new tab beside it in the Rex session that holds it, with `rex window new`, and when the tab disappears after a reboot or a witnessed tool crash, opens one in the Rex session that held it; a session never seen in a Rex tab gets a Rex session of its own, labeled after the folder, with `rex new`. Needs no window, so a Screen Time lockout or a locked screen does not hold it. `rex` comes from PATH, or else from the app LaunchServices knows by its bundle id, which each session-guard process asks once and again only if that file goes away. |

## Commands

```sh
session-guard status
session-guard restore
session-guard restore --all
session-guard lockout
session-guard lockout --wait
session-guard attach-after-lockout <id>
session-guard daemon
session-guard cargo-target -- cargo test -p my-crate
session-guard uninstall
session-guard uninstall --purge
```

Active state is stored in `~/.config/session-guard/active-sessions.json`.
Cleanly ended sessions are stored by tool and parent shell in
`~/.config/session-guard/last-sessions.json` so tab-local tools can resume the
right session. The selected terminal is stored in
`~/.config/session-guard/terminal`. If you run a build of it under another
process name, put that name in `~/.config/session-guard/terminal-process`.

If a session fails to resume, session-guard names it in a macOS notification
and records the error in `~/.config/session-guard/daemon.log`. To keep only
the log on an unattended Mac, run `touch ~/.config/session-guard/log-only`.
Remove that file to turn notifications back on.

## Recovery Model

Native command hooks provide session identity through JSON
on stdin, and from runner-injected environment variables when those are set.
The installed hook commands store the tool PID, the parent shell PID, and each
PID's process start time (`ps lstart`) when the hook process can derive them.
Codex installs
a `SessionStart` hook, a `Stop` heartbeat, and —
on Codex 0.145+ — a `SessionEnd` hook, which Codex fires only on graceful
shutdown. Grok hooks live in `~/.grok/hooks/` (global) and use a companion
register script because Grok expands `$VAR` in inline hook commands and
rejects unset vars such as `$PPID`. Grok 1.0.13+ injects `GROK_SESSION_ID`
and `GROK_WORKSPACE_ROOT` on every hook; the script passes those as flags so
register does not depend on stdin JSON field names (`cwd` vs `workspaceRoot`).

The tools run hooks with the PATH that launched them, which lacks the login
PATH when a terminal starts a tool directly as its command. Every installed
hook therefore names the binary that installed it. A binary under the home
folder is written relative to `${HOME}`, as in
`${HOME}/.cargo/bin/session-guard`, which every harness expands and which keeps
a settings file shared between machines the same on each; any other binary is
written as its quoted absolute path. The OpenCode plugin holds the absolute
path. An install from a different binary replaces the hooks that name the old
one, including the bare `session-guard` commands of earlier versions. The other
programs the hooks run, `ps` and `tr`, live in `/bin` and `/usr/bin`, which
even that minimal PATH includes. An update rewrites only session-guard's hook
entries and keeps every other key in its place.

A session reopens in the folder it was last started or resumed in, which its
`SessionStart` hook reports. Hooks report the folder a session has since changed
into, but the start folder decides which project instructions the session loads.
A record made before start folders were kept reopens where its transcript
began. A start folder that has since been moved or deleted gives way to the
next of these that still exists, and a session without either reopens in the
last folder its hooks reported. A session already running when start folders
began to be kept gets its start folder from the tool's working folder at the
daemon's once-a-minute check. A session whose folder is gone altogether is
dropped, and the daemon log names it.

[cw](https://github.com/tylerlaprade/cw) gives each agent session its own git
worktree and removes it when the session ends with nothing unlanded, so a
session that died can come back to a folder that is gone. When `cw` is
installed at `~/.cargo/bin/cw`, a restore first runs `cw restore` on each of
those folders in turn, and the session resumes in the first one cw makes again.
A folder cw has no record of is dropped as before. cw can take a while when it
waits for a build to release its folder, so after a minute the daemon stops it
and keeps the session for its next pass, where cw finishes the job.

OpenCode has no shell-command hooks. OpenCode 2 runs sessions on a shared
background server, which cannot tell which tab shows a session, so
session-guard installs a TUI plugin at
`~/.config/opencode/plugins/session-guard/tui.js`; it runs in the tab's own
`opencode` process. The plugin registers the root sessions that TUI shows, its
open session tabs and the current route, against the TUI's process ID,
refreshes a record on `session.idle` like the other tools' Stop heartbeat, and
deregisters a session the TUI stops showing and, in its cleanup when the TUI
exits, every session it holds (via hook stdin, so the teardown gate applies).
Headless modes such as `opencode run` and `serve` start no TUI, so they never
register. An install removes the OpenCode 1 plugin that earlier releases put
at `~/.config/opencode/plugin/session-guard.js`, which OpenCode 2 rejects.
Restores run `opencode --session <id>`; session ids are stable across resume.
OpenCode keeps sessions in sqlite, so the transcript fallback does not cover
it.

Muse Code installs startup and stop registration in its native
`~/.config/muse/settings.json`, preserving its model and other settings.
Its retained log names the canonical session in `stream.id`; individual
event IDs are separate. Antigravity installs its named startup and stop
hooks in `~/.gemini/config/hooks.json`, and uses `conversationId` for identity.
Headless commands and protocol servers do not register as terminal tabs.
Restores run `muse resume <id>` or `agy --conversation <id>`.
Antigravity transcript discovery gets the workspace from exact conversation
IDs in its native `history.jsonl`; trajectories without a known workspace
remain unavailable to transcript-only discovery. Native history order settles
resumes, and conflicting entries for the same history item remain unknown.

These integrations use witnessed process crashes for automatic recovery.
Muse's SessionEnd can mean an idle unload, and Antigravity has no SessionEnd
hook, so neither integration treats a missing end as a crash. Restoring a
terminal reopens its retained conversation. The harness controls replaying
unfinished work; these integrations send no synthetic continuation prompt.

The Codex desktop app, its scheduled automations, `codex exec`, and subagents
run through the same codex core and fire the same hooks, but their threads
live outside any terminal tab. Registration therefore reads the rollout's
`session_meta` for the session's own id and records only threads a terminal
opened: `source == "cli"` from a TUI running its threads in-process, or
`source == "vscode"` with the `codex-tui` originator from a TUI on the shared
app-server. The transcript fallback applies the same rule. A rollout also
embeds its parent chain's metas — a subagent file ends with the root
terminal's `cli` meta — which is why only own-id metas count. Codex asks once
to trust a new or changed hook at the next interactive launch; until
approved, that hook does not run.

Newer Codex TUIs run their threads in a shared app-server daemon, which fires
the hooks for every tab, so a hook's parent is the daemon rather than the tab's
`codex`. When the hook's parent is a Codex app-server, registration asks the
daemon serving `$CODEX_HOME/app-server-control/app-server-control.sock`,
confirmed by the socket's peer process ID, for the thread's `codex_tui` MCP
endpoint. Each TUI gives the threads it opens its own task-tools endpoint on a
loopback port, so the process listening on that port is the tab's `codex`,
and its shell owns the tab. The thread is then judged by that TUI, exactly like
an in-process one; the record also keeps the daemon's identity. Session-guard
connects as the client name Codex exempts from setting the daemon's
originator and User-Agent.

A served thread joins a tab only through a prompt a user typed into it.
Codex fires `UserPromptSubmit` only for typed input, before recording that
input, and session-guard's existing `UserPromptSubmit` hook (`session-guard
activity`) registers the thread for the daemon that started the
hook: the parent of the hook's session leader, since Codex starts every hook
in a new session. The harness is the one whose thread server that is and whose
configured transcript root holds the thread. Registration completes before
the turn's first model request, so it does not depend on reaching `Stop`.
The TUI's background tasks carry its
endpoint too, but the TUI starts their turns with a tool output, which fires
no `UserPromptSubmit`, so they stay unrecorded unless someone types into one.
The daemon must also report a client source for the thread (`cli` or
`vscode`), which no subagent, `codex exec`, or internal thread has, whatever
configuration it inherits. Desktop threads have no `codex_tui` endpoint and
stay unrecorded. Once admitted, a later hook from the same daemon keeps a TUI
that is still running; `SessionStart`, which begins a new runtime for the
thread, and a different daemon ask again for the client without needing
another prompt.

A served TUI thread that nobody has typed into yet is not recorded. Codex
fires no hook for a thread before its first turn, and the daemon exposes
nothing that tells a TUI's main thread from a background task the TUI just
started: both come from the TUI's connection with the same source, originator,
thread source, endpoint, status, and zero turns. A TUI running its threads
in-process fires no hook before the first turn either.

A SessionEnd hook says the session id is finished, not why: tools fire it for
an in-tab end (quit, `/clear`, `/resume` switching away), for a tab closed
with the tool inside (Cmd-W), and while the terminal itself is quitting or
dying — and the tab's shell can be alive or dead at that instant in every one
of those cases. So the hook only marks the record `ending`. About ten seconds
later the daemon settles it by the terminal instance that owned the tab: still
up means the user ended it and the record retires to `last-sessions.json`;
gone (or relaunched after the shell started) means a teardown and the record
becomes recoverable, dated at its SessionEnd, even when the dying tab's shell
or tool is still exiting. Without a configured terminal, a running tool or
shell means the user ended it. Tabless (scan-tracked) sessions
retire on SessionEnd directly, since a graceful end is the only cleanup they
get. A SessionEnd for an already released record leaves it released. Codex's
shared server can unload an old thread after its terminal has closed; that
later end must not turn the old record into a new crash victim. The shared
server also ends every thread it runs when it shuts down or is replaced, while
the TUIs holding them reconnect to the next one, and a replaced server can
still be ending threads after its successor has taken them over. A served
thread's SessionEnd counts only when it comes from the server its record names,
found as the parent of the hook's session leader, and that server still
serves the control socket; any other leaves the record alone. A restored
thread's record names no server until its first typed prompt, so the
SessionEnd the server fires as the restored TUI reattaches, closing the
runtime the dead TUI left loaded, leaves it alone. Codex fires the resumed
thread's `SessionStart` only with that first prompt, which admits the restored
TUI.

A TUI on the shared server fires no SessionEnd when it quits. It only
unsubscribes from its thread, and the server runs the thread's SessionEnd when
it unloads the idle thread, `thread_unload_delay_secs` later (30 minutes by
default). The TUI's exit status tells the two endings apart: `/quit` exits 0,
while a kill, a crash, or a closed tab ends it by a signal. So the daemon
watches each served TUI's process through the kernel's process events
(kqueue, with `NOTE_EXITSTATUS`), and an exit with status 0 ends the record
as a SessionEnd would. A TUI ended by a signal is handled like any death
without a SessionEnd, except that the daemon never types a restore into its
tab.

Two limits remain. The watch is macOS-only: Linux reports a process's exit
status only to its parent. And the daemon starts watching a TUI within about
a second of seeing it register, so a TUI that quits sooner than that, or while
the daemon is restarting, is missed. Its record then behaves as before the
watch: it stays recoverable while the tab's shell lives, closing the tab
releases it, the server's late SessionEnd retires it, and a terminal crash or
reboot in between reopens the thread. The missing SessionEnd is reported
upstream.

The daemon records the operating system's boot identifier in its heartbeat.
A reboot restores confirmed pending interruptions, including sessions whose
death the old daemon already observed. Restarting only the daemon does not
reopen those sessions.

Liveness comes from the recorded process IDs and their start identities, not
conversation activity. A session left idle for three days is still alive.
When a tracked session is interrupted, its record becomes `pending`; there
is no two-minute death cluster, activity-age cutoff, or expiry for a confirmed
pending recovery.

A tab can also die without a SessionEnd reaching session-guard, when a tool is
killed along with its tab or its hook fails. The daemon judges those deaths by the same
aftermath as a SessionEnd once the ten-second grace has passed. When the terminal that owned the tab
stays up and the daemon saw no crash, the record stops waiting for a relaunch.
You can still recover it with `restore --all` until the record expires.

A tool can also die alone, killed for memory or crashed, while its tab stays
open. The daemon watches every live tool's process through the kernel (kqueue's
process exit notice, which reports the exit status of a process it did not
start), so it learns of the death the moment it happens. When the tool was
killed by one of the signals the daemon watches for crashes (KILL,
SEGV, BUS, ABRT, ILL, FPE, TRAP, SYS) and its shell is back at its prompt within
two seconds, the daemon types the session's restore into that shell's own tab,
found by its tty, with the same continuation and lost-message handling as any
restore. If the tab disappears before the daemon can resume the tool, the
daemon remembers the crash and opens a replacement tab. Rex can also send
SIGKILL when closing a pane. If macOS gives no cause for SIGKILL, the daemon
checks whether Rex still shows the pane, or whether the shell is still alive
in another terminal. If the tab is already gone under a running terminal, or
the check fails, `session-guard restore --all` can recover it. Its log records the
tool's PID, signal and any kernel exit detail for memory, code signing or
executable decryption. An unclassified SIGKILL has no sender attached to it.
A closed tab's SIGHUP, and SIGINT and SIGTERM, are stops. To kill a
session on purpose with `kill -9`, such as a runaway one, first run
`session-guard forget <pid>` with its tool's pid. That ends the session as an
exit would, so its kill is not undone. Typing into
a tab needs Ghostty's scripting or Rex's `send`. Under critical memory
pressure, or for a tool whose death the watch missed, the settle pass does the
same once the ten-second grace has passed, for every tool whose clean exit
always ends its record: not a Codex TUI on the shared server, and not an
editor, which has no hooks. A shell the user has already put to other work is
released like a closed tab, and a terminal that fails to answer leaves the
session waiting for the next pass, five seconds later. A tool is watched only
once it has come up, so one that crashes at startup is not typed back in a
loop.

A restore types the tool's own resume command at the tab's shell, run in the
session's folder, as someone resuming it by hand would: `claude --resume <id>`,
`codex resume <id>`, an editor's exact command. Nothing stands between the shell
and the tool, so the user's shell functions apply and a terminal that reruns
programs after it restarts, as Rex does, trusts the restored one like any other.
A restore is confirmed only once the tool is up: its hook registers it, or the
daemon finds the tool's process naming the session and records it as the
owner. Codex fires no hook before a resumed thread's first prompt, so an idle
restored Codex is confirmed by its process alone. The daemon tells the process
it started by the tab it typed the resume into, in a terminal that names its
tabs (Rex, which can type a restore before an earlier one is confirmed),
and in other terminals by the process starting no earlier than the
daemon began waiting on that tab. An open tab alone is insufficient.

Claude Code resumes on the newest model of the family its transcript's last
reply used: `--model opus`, `sonnet`, `haiku` or `fable`. It keeps that reply's
effort with `--effort` only while the alias still resolves to the same model,
as the default target in Claude Code's cached model catalog says
(`provider_alias_targets` in `~/.claude/cache/model-catalog/*-cc.json`). On a
newer model, that model's own default effort applies. A transcript whose last
reply names no known model resumes with neither flag.

A session whose tool is already running is never opened again, in any
terminal. If a tool comes up only after its restore stopped waiting, the
restore is reported as failed, and the next restore finds the tool's process
naming the session and records it as the owner instead of opening another tab.
An editor counts only in its own named tab, since its command line can name
another editor's file.

When a restored tool has not come up after fifteen seconds, the daemon types
the same line into the same tab once more, after every other restore in the pass
has finished. That covers any cause that passes on its own, such as a command
that is missing for a moment while it updates. The daemon types the line again
only when no process runs the session, the session's record has not changed, the
tab's shell is alone at its prompt, and that shell has read the first line and
nothing after it. The time the tab's terminal device was last read shows that
last part: it must fall between the typing and five seconds after it. A slow
start, a tool that ran for longer than that before it failed, and a tab someone
has closed or typed in are therefore left alone. So is a tab the daemon cannot
find again, which is every tab in the terminals other than Rex and Ghostty. A
tool typed back into the tab it crashed in gets the same second try. The daemon
log records the first failure, then the second try and its result, or why there
was none.

Registry updates replace complete, synced snapshots under a stable lock.
Pending records remain on disk throughout a restore. A failed restore retains
its recovery record and reports the failure.

### Reusing Ghostty's first tab

For zsh with Ghostty's native shell integration, put this near the end of
`.zshrc`, before any plugin that must be sourced last:

```zsh
if [[ $ZSH_EVAL_CONTEXT == file && -o login && -o interactive &&
      -z $ZSH_EXECUTION_STRING && $TERM_PROGRAM == ghostty ]] &&
    (( ${+_ghostty_state} && _ghostty_state == 0 )); then
    session-guard shell-start
fi
```

Before its first prompt, the shell offers its tab to the daemon when it is
the sole terminal of the Ghostty that owns it, the daemon is running, and
there is no queued input, including an unfinished line. Ghostty starts every
terminal, tab or split, as its own child process, so the shell asks the kernel
for the children of the Ghostty above it: sole means that Ghostty has exactly
one, on the shell's own line of parents. The check takes no scripting call and
no process listing, so a new tab in a running Ghostty costs little more than
starting the binary. The shell decides nothing about what to restore.
An offer from a new Ghostty instance counts as that instance's relaunch, and
the daemon's ordinary restore pass runs at once. The pass opens its first
session in the offered tab instead of a new one, running the same restore
command, and opens the rest as new tabs. When nothing needs restoring, the
daemon declines within about a second and the shell shows its prompt.

The shell withdraws its offer when input arrives or after fifteen seconds
without an answer, and it rechecks for input before running what the daemon
handed it. Existing prompts, re-sourced configuration, subshells, and multiple
tabs or splits never make an offer. There is no polling of the prompt and no
injected command or keystroke.

When session-guard itself launches Ghostty, it launches it in the background
and disables the default empty window for that launch only. The first restored
session creates the first window, and once the last one has opened, the focus
goes back to the app that had it (see Restarting a crashed terminal).

### Screen Time lockouts

This section covers terminals that add tabs to windows of their own. Rex adds
sessions to its server instead, so it is never held, `session-guard lockout`
answers 0 for it, and the daemon runs no lockout watcher.

When Screen Time locks the terminal out, for Downtime or an app limit, AppKit
covers its native fullscreen windows. A tab opened under that cover crashes the
terminal when the lockout lifts. The daemon therefore opens no tab while the
terminal is locked out: a restore pass that finds it locked out holds its
sessions, still pending, and opens them once the lockout lifts. The hold is
kept on each session's record, so a daemon restarted during the lockout still
opens them.

Reading the policy behind a lockout takes a private entitlement, so the daemon
follows the line AppKit logs in the terminal at each change (`LockoutUI changed
state: engaged` or `disengaged`). It runs one `log stream` for that line while
it runs and keeps the state in `lockout.json`, keyed by the terminal's PID and
start time. The file sits in the daemon's configuration folder, which macOS
never sweeps the way it empties `$TMPDIR`, so a daemon run with another HOME,
as a test's is, keeps state of its own. A daemon that starts while the terminal is
already running reads that terminal's state back from the stored log. After a
clean stop it reads only from where the previous daemon stopped following,
which takes seconds; after a crash, or for a terminal it never saw, it reads
from the terminal's launch, which can take a minute or two. Restores wait until
it knows. A pass that cannot know, because the watcher is not running, holds as
well and says why.

AppKit logs nothing for a terminal that launches unlocked, and logs `engaged`
about a second and a half after launch for one that launches locked out. To
know a launch was not locked out, the daemon also follows Screen Time's lockout
agent. The agent asks for the policy of each app launched in the foreground,
in the order it hears of the launches, and logs any lockout right after the
answer that decided it, on the same thread. It redacts the app's name in those
lines, and nothing in them ties an answer to its launch, so the daemon counts
on that order:

- When session-guard launches the terminal itself, for a restore, a background
  session's tab, or `session-guard lockout --wait`, it first opens a short
  debug-level `log stream`. That stream carries the agent's launch notices,
  which name each app and say whether it runs in the foreground, so the
  daemon knows how many answers come before the terminal's. It also reads the
  last minute of the stored log for requests still unanswered when the stream
  opened, whose answers come first. The stream closes once the agent has
  answered. A terminal that was already starting when the stream opened is
  followed from its check-in instead, as below.
- For a terminal launched any other way, the daemon's own stream sees
  LaunchServices check the terminal in, by PID. The agent's next answer, after
  the ones still due for requests already asked, is the terminal's. Another
  app launching in the same instant can take its place in that order; the
  daemon's own launches are exact.

An answer for more than one app is the one the agent asks for every running
app when its policy changes, at the start and end of Downtime, and decides no
launch. A request that fails decides the launch as unlocked, since nothing
locks an app out after a failed request; a lockout that comes later still
shows in AppKit's own line. If the agent exits while a launch waits for its
answer, the wait ends there.

Until the agent has answered for a launch, the terminal is undecided:
`session-guard lockout` answers 2, `--wait` waits, and restores hold. An answer
followed by no lockout within 250 ms counts as unlocked. Outside Downtime the
answer takes a few milliseconds; the slowest measured on a swapping Mac took
1.3 seconds. A launch session-guard makes also reads the stored log first,
which took 1.5 seconds and takes longer on a swapping Mac. A terminal that is not running counts as undecided too, because a
tab opened as it launches would come before the answer: `session-guard
lockout` answers 2 and says so, and `--wait` launches it and waits.

A Mac that has never set up Screen Time does not run the lockout agent at all,
and nothing there can be locked out, so a launch with no agent running is
decided at once.

A Claude session needs no tab to keep working, so a pass that finds the
terminal locked out resumes it at once with `claude --bg --resume`, sending the
same prompt a tab would, and the daemon opens a tab running `claude attach`
once the lockout lifts. Codex, Grok and OpenCode have no background mode, so
their sessions wait for the lockout to lift. A script that starts a session
with `claude --bg` itself can hand it to the daemon the same way:

```sh
session-guard attach-after-lockout 1499f9ac   # the short id `claude --bg` prints
```

The session registers through its own hooks a moment after `claude --bg`
returns, and later still on a busy Mac. A hand-off that comes first is kept
until the session registers, and the registration takes it.

A background session's tab runs `session-guard attach-tab <id>`, which claims
the tab for the session before running `claude attach`. Ghostty can still add
a tab after the script that asked for it timed out, so a failed or timed-out
open counts as one that may yet succeed: the daemon asks again only once
Ghostty has answered a later script, which it handles in order, and no tab has
claimed the session. A tab that finds the session already claimed closes
itself, so a late tab and its retry never show one session twice.

A restored session's tab takes the selection when it opens, so restores can be
watched. A handed-off session's tab keeps the tab in front selected, as the
spawn would have if it had opened its tab at once. Only Ghostty can keep the
selection, and Rex always keeps it for a tab opened beside a busy one; in the
other terminals the new tab or window takes it.

### Locked screen

A locked screen counts as a lockout. A window that enters native fullscreen
behind the lock screen drops straight back out and leaves AppKit's record of its
tabs inconsistent; tab changes there end in AppKit asserting "expected no items"
once someone unlocks and picks the window from the Dock (Ghostty, 2026-10-28,
after scripts opened windows and tabs behind the lock screen). So while the
screen is locked, the daemon opens no tab and launches no terminal, Claude
sessions resume in the background as they do under Screen Time, and their tabs
open as soon as the screen unlocks. loginwindow keeps the lock state in the
shared state of the notification `com.apple.sessionagent.screenIsLocked` and
posts `com.apple.sessionagent.screenIsUnlocked` on unlock, which is what the
daemon and `--wait` wait on.

Scripts that open or close terminal tabs can ask the same question:

```sh
session-guard lockout         # 0: a tab can open; 1: locked out or the screen is locked; 2: unknown, or the terminal is not running
session-guard lockout --wait  # launches a terminal that is not running and waits: 0 once a tab can open, 2 if it becomes unknown
```

### Continuing interrupted work

A restore continues an interrupted session only when it had confirmed working
status. Idle, stopped, waiting, unknown, and legacy recovery records reopen
without a prompt. Codex and Grok restores append the ordinary prompt
`continue`. A Claude restore instead sets `CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1`
on the resume command it types, which has Claude re-run the turn that was cut
off and record the nudge as its own, not as something the user typed. The
variable is undocumented and internal to Claude Code. Claude re-runs any turn
it finds cut off under it, including one a tab closed with Cmd+W ended, so it
belongs only on a restore after an unplanned death, never in settings. OpenCode
currently reopens without automatic continuation.

Claude's native `sessions/<pid>.json` supplies its status. Claude deletes that
file as it exits, before its SessionEnd hook runs, so the daemon records the
status of each live Claude session every five seconds and the restore reads
that record. The session ID, PID, and process start identity must match the
interrupted owner, the frontend must be an interactive CLI, and the status must
be `busy` without a waiting reason. A missing, unreadable, or unfamiliar native
record reads as idle, so it means no continuation.

A crash between two samples can still leave a message unanswered. Claude saves
a message to its transcript before its turn starts, and on resume it answers a
message that has no reply with a synthetic "No response requested." placeholder,
which the model then reads as its own answer. The restore therefore also
continues a Claude session whose transcript ends in a user record: a message,
task notification, or tool result, with meta and compaction records and that
placeholder skipped. An Esc interrupt or a local command's output ends a turn,
so it means no continuation. The restore reads the transcript backward from its
end, so a long transcript costs only its last records.

A crash can also come after Claude adds a message to its prompt history,
`~/.claude/history.jsonl`, and before it saves the message to the transcript.
The resumed session has then never seen the message. When the session's latest
history entry is newer than the transcript's last record, and the transcript's
last message is not that entry's text (the transcript saves a message within
moments of its entry, then nothing until the reply starts), the restore sends
that message again as its prompt, rebuilt with its pasted text from the entry or
`paste-cache`, and says that a crash cut it off. Images are not kept in the
history, so the resend says they are lost. Slash commands and `!` shell
commands are not sent again. Once the resumed session saves the resent message,
the transcript is newer than the entry, so a later restore does not send it
again.

Codex and Grok use observation-only lifecycle hooks, keyed by turn ID and exact
process owner. A prompt submission starts as unknown because another hook can
reject it. An observed tool start/completion pair confirms work; outstanding
tools remain waiting. Approval and notification events suppress continuation
for the rest of that turn. Stop, failure, and explicit interrupt events settle
it, and late events from another turn cannot revive it. No prompt, response,
tool argument, or notification message text is classified.
Codex also requires a matching native `task_started` event without a later
completion, abort, or error event. These are lifecycle attributes, not message text.
A thread on Codex's shared app-server never gets `continue`: closing its tab
does not stop the turn, and the daemon resumes the turns it was running when
it shuts down itself.

Claude's `Stop` hook lists the tasks still running in the background as a
turn ends: background shells, agents, monitors, and the like. Registration
keeps the latest list for that exact process. When an interrupted session was
not mid-turn but had background tasks running, its restore gets a prompt that
names each task by its description and kind and asks the session to check what
each one finished. It asks for a subagent or workflow to be resumed where it left
off rather than started over, and for anything else to be rerun only if it still
needs to run, mentioning only the kinds the session lost. A session that lost no
background tasks still reopens without a prompt, and one that was mid-turn
still gets `continue`. A turn that ends without `Stop`, such as an interrupted
or failed one, leaves the previous list in place. Only Claude's hooks report
background tasks.

The launcher consumes the old activity and background-task list before
starting the restored process. A failed launch can be retried, but does not
reuse the same continuation decision. New activity requires new native status
or lifecycle evidence.

A restored session's launcher runs the session-guard build that launched it
until the session ends, then rewrites the session store. Every stored record
therefore keeps the fields that build does not know, so an older launcher
cannot erase what a newer build recorded, such as another session's background
tasks.

Codex hooks live in `$CODEX_HOME/hooks.json`, or `~/.codex/hooks.json` by
default. The installer writes the JSON hooks before removing session-guard's
old entries from `config.toml`. Other hooks, settings, comments, and trust
records stay in place. Codex may ask you to trust the moved hooks again.

The daemon updates the hooks already installed each time it starts, so
reinstalling the binary and restarting the daemon brings them up to date;
`session-guard install-hooks` does the same by hand. Already-running tools may
need a new session to load added hooks. Codex asks to trust new hooks; without
that trust, automatic continuation has no hook evidence and remains disabled,
and a thread on Codex's shared app-server is never recorded, since only its
`UserPromptSubmit` hook admits it. Conversation restoration for every other
session still works.

The daemon restores pending sessions when the terminal returns. A relaunch is
a terminal instance the daemon has never seen, so an existing surviving
terminal process or a missed process snapshot does not count. Tabs of the
previous instance can take several seconds to die after it does, so the
returned terminal keeps restoring them as they die, trying each once. Tabs it
opened itself are never treated as victims. The short startup delay is only
for terminal readiness.

### Rex

Rex's server holds its sessions with no window of its own, and the app is only
a client of it, so the server is the terminal: a session's owner is judged by
the server's process, and an app left open after its server dies does not count.
The server keeps running with the app closed, until a reboot or crash takes it
down. A restored session runs at a normal shell, as in Ghostty, so its Rex
session stays open when the tool exits.

When the server starts again after a crash it brings back its saved sessions,
with the same block ids and a fresh shell in each. After a reboot it can bring
back the sessions with no blocks in them. Registration therefore records
`REX_BLOCK` from the tool's environment, and `REX_SESSION`, the Rex session
holding that block. A restore types into that block once its login
shell is in the foreground, so the session returns to its own pane and no empty
copy is left beside it. A block still busy after five seconds gets a new tab
(a Rex window) beside it instead, in the Rex session that holds the block, and
that tab leaves the selection alone, since someone may be using the busy one.
A tool whose environment the kernel hides, as it does for programs Apple
ships, names no block, so it gets a Rex session of its own.

A block the running server no longer has was closed, because the server brings
every block back after a crash, so its session retires instead of reopening.
The daemon opens a replacement tab if a reboot took the block down or if it
saw the tool crash before the block disappeared. It opens that tab in the Rex
session that held the block, or in a new Rex session if the old one is gone.
This settles the one end the server's exit leaves in doubt. The server exits
about ten seconds after its last session and its last client connection close,
just when the daemon settles that session's end, so closing the last session
with no app connected looks like the server going down with it. The daemon
waits for Rex to start again, and Rex's own list then shows whether the block
came back. A server stopped with `--discard` drops its saved blocks too, so its
sessions retire the same way. Only the listing an answering server gives counts
as a block being gone, never a `rex` command that failed.

A session in Rex belongs to Rex whichever terminal is configured, because its
record names the block, so Rex can run beside another terminal. Its end is
judged by Rex's server, a killed tool is typed back into its block, Rex's return
restores it, and so does a reboot, while sessions that name no tab keep the
configured terminal. The daemon also records the block and Rex session of a
session registered before those were recorded, from its tool's environment, at
its once-a-minute check.

A `rex` command can start a missing server, but session-guard never lets one:
the server would take session-guard as the app responsible for it, and macOS
would then ask for privacy permissions in session-guard's name for everything
run in any Rex tab. Every `rex` command session-guard runs passes
`--autostart=false`. When the server is down, the daemon starts the launchd job
the Rex app runs its server as, which brings it back in seconds under Rex's own
name. Before the app has run since login there is no such job, so the daemon
opens the app in the background instead, which starts the server once the app
is up. It does this after a reboot and after a server crash that did not reboot
the Mac (see Restarting a crashed terminal).

Rex's server answers only once it has brought back its saved sessions, so a
restore starts the moment the server answers, with no settling time. Once the
server's process is gone, the daemon looks for its return every second for two
minutes, instead of at its five-second settle pass. Between outages that
costs one kernel call a second, which asks whether the server's process is
still there.

Rex reruns some sessions itself. A program in a block can report the command
that starts it again (Rex's OSC 7577), and once the server is back, Rex runs
that command without asking when one of its trust rules names it, as one does
for `claude --resume <id>` typed at a shell. A block whose chosen resume record
is trusted and names the session is left to Rex, since typing the resume as
well would start the session twice, and the daemon awaits the session's owner
there as for any restore. Rex reruns a plain resume, so a session that was cut
off mid-work comes back idle; it cannot pass the variable that has Claude go on
(see Continuing interrupted work). To have those continue, turn off Rex's own
rerun of Claude in its `init.lua`, and session-guard restores them instead:

```lua
rex.set("resume.trust.claude", false)
```

The tab in view comes back first. It is the selected tab of the Rex session the
app shows in its front window, which the app keeps in its preferences as
`Workspace.lastFocusedSession`, and when the app names a session this server
lacks, no tab is in view. Its resume is typed alone, and the rest follow
once it has started, in the order the sidebar shows them: the Rex sessions
from the top, each one's tabs in theirs. Rex reruns its trusted commands
together on its own, so this order governs only the resumes session-guard
types.

Claude Code asks its terminal once, as it starts, whether it takes status
reports (OSC 7501), and gives up for good when the answer is about two seconds
late. Claude Code sessions started together slow each other down until most of
them miss the answer and never report their status in Rex. So each Claude Code
resume is typed once the one before has started: Rex holds a status record from
that session's own process, or three seconds have passed since its owner was
confirmed, for a Claude Code that never reports, such as one with terminal
titles turned off. Each one finds its tab and waits for its prompt meanwhile,
so only the typing waits its turn. A Claude Code that never comes up holds the
next one until its restore stops waiting for an owner. Other tools ask no such
question, so their resumes are typed together, without waiting for Claude Code
or for each other.

### Restarting a crashed terminal

When Ghostty or Rex's server crashes and sessions wait to return to it, the
daemon starts it again once, and its return restores them as any relaunch
would. The terminal's own exit, which the daemon reads from the kernel, says
whether it crashed:

| Terminal | Crashed | Ended on purpose |
| --- | --- | --- |
| Ghostty | exit 5 (an abort), or SIGSEGV, SIGBUS, SIGILL, SIGTRAP, SIGFPE or SIGSYS | exit 0 (Quit), SIGTERM, SIGHUP, SIGINT, SIGQUIT |
| Rex's server | exit 2 (the Go runtime's crash) | exit 0 (`rex server stop`, a plain `kill`, or the last session closed) |

A `kill -9` is never restarted: the system reclaiming memory ends a process the
same way, and bringing back the sessions that filled it would repeat it. The
daemon waits until memory pressure is no longer critical, the screen is
unlocked, and no launch is still waiting on Screen Time's answer. Ghostty
launches alone, as for any restore, so its tabs wait for Screen Time to answer
for it and hold while it is locked out. A terminal starts again at most once in
a row: one the daemon started that crashes too is left for you to start. The
other terminals' exits have not been measured, so they are never restarted.

session-guard launches Ghostty in the background (`open -g`), so the launch
takes no focus. Ghostty's scripting activates it whenever it adds a tab, so a
restore pass notes the app and Ghostty window in front before its first tab and
gives the focus back to them after its last, as dotfiles' `ghostty-tab` does.
Someone who switched to another app while the tabs opened stays there.

### Tab order

Once a minute the daemon reads Ghostty's tab order through its scripting
dictionary and records each live session's window and tab by its shell's tty,
and whether its tab is the selected one in Ghostty's front window, the tab in
view. A restore opens the tab in view first and the rest in their order, and a
reused first tab takes the tab in view. Tabs from several windows reopen in one
window, in window order. Sessions never seen in a tab follow in their existing
order.

Ghostty puts each tab its scripting adds right after the one added before it,
so the tab in view starts out first. Once the pass has opened its last tab, it
moves the tab in view past the tabs that stood before it, with Ghostty's
`move_tab` action, and selects it, so the tabs end in their old order with the
same one in view.

### Editors

Helix (`hx`), Vim, `vi`, and Neovim run with no hooks, so the daemon's
once-a-minute process scan records them instead. It keeps an editor only when
its parent is a shell and neither it nor any ancestor is a tracked session, so
`git commit` editors, an agent's editor, and an editor that a restore itself
relaunched are skipped. The record holds the editor's exact argument vector
and working directory from the kernel, and a restore replays that command.
This reopens the files the editor was launched with, not buffers opened
afterward, and never unsaved changes. Quitting the editor, or closing its tab
while the terminal stays up, drops the record.

Claude workers explicitly marked `dispatch.source = "spare"` in Claude's
native roster are excluded unless promoted to a native job. Useful detached
workers remain eligible. No conversation-content check is used.

Older recovery records whose original tab ownership is no longer known remain
available through `session-guard restore --all`. They are not guessed to be
open tabs, and their existing seven-day retention policy is unchanged. Normal
`session-guard restore` restores confirmed pending interruptions.

If `active-sessions.json` is missing or had to be moved aside as corrupt,
restore can rebuild recent recoverable entries from transcript/session files:

```text
~/.claude/projects/**/*.jsonl
~/.codex/sessions/**/*.jsonl
~/.grok/sessions/**/summary.json
```

Interactive Codex sessions are restored with `codex resume <session-id>`.
Grok sessions are restored with `grok --resume <session-id>`. Grok subagent
sessions (`session_kind: "subagent"`) and headless runs (`-p`/`--single`,
`--prompt-file`) are never recorded. Claude sessions register only when
`CLAUDE_CODE_ENTRYPOINT` is `cli`, which excludes the desktop app, IDE
extension panes, and SDK/headless runs.

## Adding a harness

Everything session-guard knows about one agent CLI lives in a single `Harness`
entry in `src/harness.rs`. Nothing else in the codebase branches on which
harness it is holding, so supporting another one means adding an entry to
`HARNESSES` and nothing more:

```rust
Harness {
    activity_hooks: &[],
    was_working: None,
    id: "amp",                       // the --tool value, and the on-disk name
    display_name: "Amp",
    binary: "amp",                   // must be in PATH before hooks install
    home: ToolPath { env: Some("AMP_HOME"), default: &[".amp"], suffix: &[] },
    resume: "amp --resume {session_id}",
    discovery: Discovery::Jsonl {
        root: &["sessions"],         // relative to home
        session_id_from_stem: |stem| Some(stem.to_string()),
        accept: None,
    },
    integration: Integration::JsonSettings {
        path: ToolPath { env: Some("AMP_HOME"), default: &[".amp"], suffix: &["settings.json"] },
        events: STANDARD_HOOKS,
        register: AMP_REGISTER,
        deregister: AMP_DEREGISTER,
    },
    session_id_env: Some("AMP_SESSION_ID"),
    identifies_process: None,        // defaults to matching `binary`
    session_id_from_process: None,
    install_note: None,
}
```

Four integration shapes are already implemented: hook arrays in a JSON settings
file, hook tables in a TOML config, a hooks directory holding a script plus a
manifest, and a plugin module dropped into a plugin directory. A harness that
reuses one of those needs no Rust beyond its register and deregister command
strings. Only a genuinely new config format calls for a new `Integration`
variant.

Where a harness needs bespoke parsing — a session id buried in a filename, a
transcript that must be filtered before it counts — the entry carries a
function pointer rather than forcing a match arm somewhere upstream. Codex uses
both: its id is the trailing UUID of the rollout stem, and `accept` rejects
threads that never held a terminal tab. A harness whose threads can run in a
separate server sets `thread_server`, which names the client holding a thread.

If the harness keeps sessions somewhere the crash scan cannot read, use
`Discovery::Opaque`; hooks still track it live, only the transcript fallback
stops applying. The tests in `src/harness.rs` check every entry for a unique
id, a resume template that interpolates `{session_id}`, declared hook events,
and paths that resolve.

## Temporary Cargo targets

Use the repository's normal shared Cargo target for routine builds. When a
build genuinely needs an isolated target, run it through session-guard:

```sh
session-guard cargo-target -- cargo test -p my-crate
```

The wrapper derives the Claude, Codex, or Grok session/thread ID and verifies
the owning tool process by both PID and process start time. It then sets
`CARGO_TARGET_DIR` to a per-session directory under
`~/Library/Caches/session-guard/cargo-targets/`. It fails without running the
command if it cannot prove that ownership.

The daemon reuses the target for that session while its exact owning process
is alive. Once that PID and process-start identity are gone, it removes only
the target bearing session-guard's matching ownership marker; recoverable
session records and transcripts are unaffected. Automatic cleanup never
removes Cargo targets outside session-guard's own cache directory.
