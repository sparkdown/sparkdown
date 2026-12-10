# Terminals and tmux sessions

## Sub-features
- The terminal drawer (Ctrl+`), splits (Ctrl+Shift+D / E), close pane (Ctrl+Shift+W).
- tmux-backed sessions named `sd-<hash of folder or window>-bash-N` on a per-user server under `$TMUX_TMPDIR`. Sessions outlive window close and quit, and come back when the folder (or the next no-folder window) opens.
- No-folder windows: sessions keyed to the window; a closed no-folder window hands its shell to the open no-folder window focused last, otherwise it stays as `sd-none-bash-1`.
- A window that takes a folder closes its no-folder terminals (asking when a program runs).
- Idle cleanup, once per launch at 120 s: detached `sd-*` sessions with only shells, older than 14 days or beyond the 40 most recent.

## How to get to it (user POV)
Open any folder or the welcome screen, press Ctrl+` (or the terminal button in the toolbar). Close windows with the title-bar ×; open new ones with Ctrl+Shift+N.

## Driving it with tauri-driver
- `A.open_terminal()`, `A.term_send("echo X\n")` (types into the focused pane's `.xterm-helper-textarea`), `A.panes()` (name, cwd, chip, focused).
- The terminal draws with WebGL on a canvas: read text with `A.capture(session)` (tmux capture-pane), not from the DOM.
- Sessions: `A.lsessions()` → {name: attached}, `A.pane_commands()` → [[session, command]].
- Close the current window: `A.click_css("#btn-window-close")`.

## Gotchas
- Ctrl+` toggles the drawer; `open_terminal` only presses it when no pane shows.
- A no-folder window's session hash comes from its window label, so a fresh window gets a fresh hash.
- j21 creates its 46 sessions before launch on the profile's own tmux socket; the app's cleanup only runs 120 s after start, so the journey waits 135 s.
