# Terminals

Sessions reopen in the terminal you chose when you installed session-guard, even if you started them in a different one. Rex is the [exception](#rex). To switch, run `session-guard install --terminal <name>` again.

Choose the terminal you run your agents in, because session-guard watches that one to tell a crash from a quit. Sessions in any other terminal except Rex, such as the one built into VS Code, might not come back after a crash, or might come back after you quit them.

| Terminal | Where sessions reopen | Resumes a killed agent in its tab | Restarts after a crash |
| --- | --- | --- | --- |
| `ghostty` | Tabs in one window, in their old order | Yes | Yes |
| `rex` | The tab they were in | Yes | Yes |
| `iterm2` | Tabs in the current window | No | No |
| `terminal` | New windows | No | No |
| `kitty` | Tabs | No | No |
| `wezterm` | Tabs | No | No |
| `alacritty` | New windows, because it has no tabs to control | No | No |

Where the last column says No, open the terminal yourself after it crashes and the sessions come back. After your Mac restarts, session-guard opens the terminal for you, apart from the [problems below](#kitty-wezterm-and-alacritty) with the last three.

In Ghostty, iTerm2, Terminal and Rex, the resume command is typed at a normal shell prompt. Your aliases and shell functions apply, and the tab stays open when the agent exits. When session-guard resumes an agent in a tab that's already open, the command replaces anything you had typed at the prompt.

If you use a build of your terminal that runs under a different process name, put that name in `~/.config/session-guard/terminal-process`, so session-guard can tell when it's running.

## kitty, WezTerm and Alacritty

session-guard controls these three through their command-line tools, which causes some problems:

- The background program runs with macOS's short default `PATH` of `/usr/bin:/bin:/usr/sbin:/sbin`. It can't find `kitty`, `wezterm` or `alacritty` in a Homebrew folder. `session-guard install` doesn't warn you, because it checks your shell's `PATH` instead.
- kitty also needs [remote control](https://sw.kovidgoyal.net/kitty/remote-control/) turned on. session-guard runs `kitty @ launch` without a socket address, and kitty's documentation says a command from outside kitty needs one.
- The agent is started by `sh -lc`, not your own shell. Your aliases and `.zshrc` don't apply, and no prompt is left when the agent exits.

## Ghostty

session-guard uses Ghostty's own scripting, so it doesn't need Accessibility permission, but macOS may ask you to let it control Ghostty. The tab you were looking at opens first, and when the restore finishes, focus returns to the app you were using.

After a crash, session-guard restarts Ghostty once if sessions are waiting. It won't restart it if you quit it, if it was ended with `kill -9`, or if the one it restarted crashes too.

### Reuse the empty first tab

When you open Ghostty yourself, it starts with an empty tab, and your sessions open beside it. To have the first session use that tab instead, add this near the end of your `.zshrc`, before any plugin that has to be loaded last:

```zsh
if [[ $ZSH_EVAL_CONTEXT == file && -o login && -o interactive &&
      -z $ZSH_EXECUTION_STRING && $TERM_PROGRAM == ghostty ]] &&
    (( ${+_ghostty_state} && _ghostty_state == 0 )); then
    session-guard shell-start
fi
```

This needs zsh and Ghostty's shell integration. It only affects the first tab of a newly opened Ghostty. If there's nothing to restore, your prompt appears after about a second. If you start typing, the tab is left alone. Remove these lines if you uninstall session-guard.

## Rex

Sessions in Rex are always restored in Rex, whichever terminal you chose, so you can use it alongside another one.

Rex keeps your sessions running on its server, so quitting the Rex app doesn't stop them. If the server crashes and sessions are waiting, session-guard starts it again once. It won't if you stopped the server yourself or it was ended with `kill -9`.

After a crash, Rex brings its own tabs back and session-guard types each resume command into the right one. If that tab is busy, it opens a new one beside it. A tab you closed stays closed. After your Mac restarts, a session whose tab didn't come back gets a new one. Claude Code sessions start one at a time, because Rex can miss their status when many start together.

Rex can also rerun some commands itself, including `claude --resume`. session-guard leaves those to Rex, but Rex can't tell Claude to continue interrupted work. To have session-guard handle them, add this to Rex's `init.lua`:

```lua
rex.set("resume.trust.claude", false)
```

## Screen Time and the lock screen

Opening a tab while your screen is locked, or while Screen Time is blocking the terminal, can crash the terminal later. session-guard waits until both are clear. Claude Code sessions don't have to wait: they resume in the background right away and get a tab afterward. Rex isn't affected by any of this.

Right after you install session-guard, or after its background program crashes, it can take a minute or two to find out whether Screen Time is blocking a terminal that was already open. Sessions wait until it knows.

If you have a script that opens tabs, it can check first:

```sh
session-guard lockout
session-guard lockout --wait
```

| Exit status | Meaning |
| --- | --- |
| 0 | A tab can open now |
| 1 | The screen is locked, or Screen Time is blocking the terminal |
| 2 | It can't tell yet, or the terminal isn't running |

With `--wait`, it opens the terminal if necessary and waits until a tab can open. It still exits with 2 if it can't find out.

If your script starts Claude Code with `claude --bg`, session-guard can give that session a tab when one can open:

```sh
session-guard attach-after-lockout 1499f9ac
```

Use the short ID that `claude --bg` prints.
