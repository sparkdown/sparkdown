# Remote folders over ssh

## Sub-features
- Open Remote Folder (Ctrl+Shift+O): host from ~/.ssh/config or typed `user@host[:port]`, folder path, "Open in new window".
- A `~` path switches the current window; an absolute path opens a new window when this one shows a folder (and the new-window box requires an absolute path).
- Switching local↔remote and Disconnect (status-bar `ssh <host>` chip → Disconnect) ask before stopping terminals with a program running (GTK prompt "Terminals": Close Terminals / Cancel).
- Unlock SSH key dialog for passphrase keys; restore reconnects saved remote windows at launch; a late passphrase reconnects once.

## How to get to it (user POV)
File → Open Remote Folder…, the welcome screen's Open Remote Folder…, or Ctrl+Shift+O. Disconnect from the `ssh <host>` chip at the left of the status bar.

## Driving it with tauri-driver
- `A.open_remote("sd-direct", path, new_window)`; `journeys.connect(A, ...)` also answers the passphrase dialog and fails on a "Remote Folder" error prompt.
- `ctx.agent_load()` / `ctx.agent_clear()` fill or empty the run's ssh-agent; `A.unlock()` types the passphrase.
- Host side: `ctx.rsessions()` (the host's tmux under remote-home/tmux-direct), `ctx.sshd_log()`.
- Prompts: `A.native("Terminals", "Return"|"Escape")`; their text via `A.spied()`.

## Gotchas
- ssh's ControlPath lives under the profile HOME; a long VERIFY_RUN makes it exceed the 108-byte socket limit ("too long for Unix domain socket"). Keep VERIFY_RUN short.
- The host is this machine with HOME=VERIFY_RUN/remote-home, so remote paths are real local paths.
- sd-fish exists only when VERIFY_FISH is set; j26 falls back to sd-direct.
