# Windows, quit and restore

## Sub-features
New window (Ctrl+Shift+N), close (×), Quit (Ctrl+Q, prompts "Quit SparkDown" when terminals run), Unsaved Changes on close, closing every window at once quits on Linux, saved `windows` map restores folders on a no-argument launch.

## How to get to it (user POV)
Title-bar buttons, Ctrl+Q, the window manager's close.

## Driving it with tauri-driver
- `A.s.handles()` per window; `A.use(regex)` switches by title; `A.xwins(regex)` for X ids; `wmctrl -i -c` closes like a WM.
- `A.launch(None)` is a launch with no folder argument; `A.alive()` / `harness.alive(pid)` for exit checks.

## Gotchas
- The quit prompt comes from the core, not the page: the spy can't read it; check title + screenshot + outcome.
- Edit config.json only after the app quit (a running instance rewrites `windows`).
