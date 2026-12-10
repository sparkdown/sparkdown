# Update chip, What's new, Check for Updates

## Sub-features
- Startup check (once per 24 h per profile) and palette **Check for Updates…** (always asks the server).
- Status-bar chip: "Update <v> available", tooltip with the install hint, buttons What's new and Dismiss.
- What's new dialog: highlights from the manifest notes, one **Full release notes** link (opens the system browser via xdg-open), keyboard focus ring.

## How to get to it (user POV)
Run a build older than the published manifest; the chip appears a few seconds after launch. Or Ctrl+Shift+P → Check for Updates.

## Driving it with tauri-driver
- The bed's stand-in serves VERIFY_RUN/upd/latest.json; `ctx.manifest("9.9.10", notes)` rewrites it; `ctx.update_requests()` lists requests.
- `A.palette("Check for Updates")`, `.update-notes-title`, `.update-notes-body`, `.update-notes-link`.
- Browser opens are recorded by the xdg-open stub: `ctx.xdg_open_calls()`.

## Gotchas
- The stand-in uses version 9.9.9 so the current build always sees an update; no "built as an older version" binary is needed.
- Xvfb draws no focus-ring pixels; check `:focus-visible` and the computed outline.
