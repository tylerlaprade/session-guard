# session-guard

session-guard reopens your coding agents after your Mac or your terminal crashes or restarts. Each session comes back in a terminal, in the folder where you started it, with its conversation intact. Some agents can also pick up work that was cut off.

It works with Claude Code, Codex, Grok, OpenCode, Muse Code and Antigravity. It also reopens Vim, Neovim and Helix. It only runs on macOS.

## Install

You need a current version of [Rust](https://rustup.rs).

```sh
cargo install --git https://github.com/tylerlaprade/session-guard
session-guard install --terminal ghostty
```

Install it from GitHub as shown, because the `session-guard` on crates.io is a different project.

Replace `ghostty` with your terminal's name from this table. You can also use `kitty`, `wezterm` or `alacritty`, but they have [problems](docs/terminals.md#kitty-wezterm-and-alacritty) that can keep sessions from reopening.

| Terminal | Name | Where sessions reopen |
| --- | --- | --- |
| Ghostty | `ghostty` | Tabs |
| [Rex](https://www.superlogical.com/rex) | `rex` | The tabs they were in |
| iTerm2 | `iterm2` | Tabs |
| Apple's Terminal | `terminal` | New windows |

The second command adds hooks to every supported agent it finds on your `PATH`, and starts a small background program that runs whenever you're logged in. Three things to do afterward:

- Restart any agent that was already open. It may not load the hooks until you do.
- Open Codex, if you use it, and approve the new hooks when it asks. They don't run until you do.
- If macOS asks whether session-guard can control your terminal, allow it. It can't open tabs otherwise.

If you install another agent later, run the second command again.

## Try it

Start an agent, send it a message, and check that session-guard sees it:

```sh
session-guard status
```

The session should be listed as `active`. Now quit your whole terminal app with the agent still running, and open it again. After a few seconds, the session comes back. Right after you install, it can take a minute or two.

In Rex, quitting the app doesn't stop your sessions, so there's nothing to reopen. Run `kill -9 <pid>` instead, with the agent's PID from `status`, and the agent resumes in the same tab.

## What it does

| What happened | What session-guard does |
| --- | --- |
| Your Mac crashed or restarted | Opens your terminal when you log in, and reopens the sessions it was tracking |
| Your terminal crashed or quit | Reopens its sessions the next time the terminal opens. After a crash, it restarts Ghostty or Rex for you. |
| The agent crashed or macOS killed it to free memory, but its tab is still open | Resumes the agent in the same tab, in Ghostty and Rex |
| You quit the agent or closed its tab | Nothing. The session stays closed. |

Claude Code, Grok and older versions of Codex can [continue on their own](docs/sessions.md#continuing-interrupted-work) if they were working when they went down, so an agent may be running again before you're back at your desk. Everything else just reopens.

## Commands

| Command | What it does |
| --- | --- |
| `session-guard status` | Lists the sessions it's tracking |
| `session-guard restore` | Reopens the sessions that are waiting to come back |
| `session-guard restore --all` | Also reopens the sessions `status` marks as `recoverable` |
| `session-guard forget <pid>` | Stops tracking a session, so you can `kill -9` it without it coming back |

**Check `status` before you use `restore --all`.** When session-guard has no sessions saved, as on a new install, `--all` can open nearly every agent conversation you've had in a terminal in the past seven days.

## Good to know

- An editor reopens with the files you launched it with. Unsaved changes and files you opened later are lost.
- A Codex session usually isn't tracked until you send it a message.
- A session whose folder is gone reopens in [another folder it used](docs/sessions.md#which-folder-it-reopens-in), or is dropped if there isn't one.
- Claude Code sessions come back on the newest version of the model they were using, so an older Opus comes back as the latest Opus.
- If your screen is locked or Screen Time is blocking your terminal, sessions wait to reopen until that ends. Claude Code may resume in the background before then. Rex isn't affected.

If a session doesn't come back and `status` marks it as `pending`, run `session-guard restore`. The reason is usually in `~/.config/session-guard/daemon.log`, and there's [more to try](docs/sessions.md#when-a-session-doesnt-come-back).

## Update or uninstall

To update, run both install commands again, with your terminal's name in the second one.

To uninstall:

```sh
session-guard uninstall
cargo uninstall session-guard
```

This removes the hooks and the background program but keeps the list of saved sessions. Use `session-guard uninstall --purge` to delete that too.

## More

- [Sessions](docs/sessions.md): what gets tracked for each agent, and how interrupted work continues
- [Terminals](docs/terminals.md): what to expect from each one, how to avoid an empty first tab in Ghostty, and commands for scripts that open tabs
- [How it works](docs/how-it-works.md): the hooks, the background program and the files it keeps
- [Adding an agent](docs/adding-an-agent.md) and [temporary Cargo targets](docs/cargo-targets.md)

## License

[GPL-3.0-only](LICENSE)
