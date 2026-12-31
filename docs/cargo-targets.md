# Temporary Cargo targets

`session-guard cargo-target` gives one agent session its own Cargo target folder, and deletes the folder after the session ends:

```sh
session-guard cargo-target -- cargo test -p my-crate
```

Use your project's normal target folder for most builds. A separate one compiles everything again and takes more disk space.

Run the command from inside an agent session whose ID is a UUID, as in Claude Code and Codex. If session-guard can't tell which session it belongs to, it stops without running your command.

The folders are in `~/Library/Caches/session-guard/cargo-targets/`. The daemon checks once an hour for folders whose session has ended, and it never deletes a Cargo target anywhere else.

`session-guard uninstall` deletes these folders too. It refuses to run while a `cargo-target` command is still going.
