---
name: verify-sparkdown
description: Drive the real SparkDown desktop app (Tauri 2 markdown editor) on Linux with tauri-driver/WebKitWebDriver under a private Xvfb display, a private test sshd and a local update-server stand-in, and replay the PM-owned regression journeys (RECHECK items 1-26) with screenshots and logs as evidence. Reach for it before shipping a build, after any change to terminals, remote folders, windows, the update chip/dialog, the status bar or the agent chips, and whenever a fix claims a past regression is gone. macOS and look-only checks go through the desktop route described here.
---

# verify-sparkdown

The release gate runs this after the unit tests. It replaces the hand-run UI pass once its run is green. Each journey starts the shipped binary with an empty profile and drives it the way a user does: keys, clicks, native prompts. It checks what the user would see, plus the side effects behind it (tmux sessions, the host's files, the config, the update requests, xdg-open calls).

**Ownership.** The scenario set in "scenarios/" belongs to the PM (Sparky). Fix commits must not change it, and a PR that does fails CI. The gate also pins its hash (see scenarios/README.md). The journeys in "scripts/journeys.py" are the harness code: you may repair a journey that breaks on a harness problem. Never weaken a journey to make it pass. If a journey fails because the app does, that is a finding: report it.

## Layout

| Path | What |
|---|---|
| scenarios/journeys.json | The PM's scenario list: id, RECHECK item, title, expected outcomes. **Do not edit in a fix PR.** |
| scenarios/fixtures/ | Fixture files the journeys copy into profiles (mermaid-ids.md). |
| scripts/harness.py | The test bed: up, doctor, down, env. |
| scripts/vs.py | The driving library: App, Ctx, waits, windows, native prompts, terminals, remote. |
| scripts/journeys.py | One function per scenario (j01 to j26). |
| scripts/verify.py | Runner: reads the scenarios and writes results.json, summary.md and per-journey evidence. |
| features/ | Feature map: what each feature is, how a user reaches it, how to drive it, gotchas. |

## Launch

**One-command setup on a fresh box:**

    cd .cursor/skills/verify-sparkdown/scripts
    python3 bootstrap.py           # fetch what is missing, record it, check everything

It needs no root. It downloads openssh-server, fish, at-spi2-core, gir1.2-atspi-2.0, gir1.2-freedesktop and two libraries with "apt-get download" (private apt state), unpacks them under $VERIFY_TOOLS (default ~/.cache/verify-sparkdown), gets node 22.22.2 if none is around, wraps fish so it finds its asset files, and writes env.json and env.sh there. harness.py and verify.py read env.json for every VERIFY_* variable that is unset or points at a path that is gone. "python3 bootstrap.py --check" only reports. It does not install Xvfb, xdotool, wmctrl, tmux, a window manager, WebKitWebDriver or tauri-driver; it lists them when they are missing.

Needs Xvfb, xdotool, wmctrl, a window manager (openbox or xfwm4), dbus-daemon, tmux, ssh/ssh-keygen/ssh-agent, an sshd binary, openssl, curl, python3 with Pillow, tauri-driver and WebKitWebDriver (Debian/Ubuntu: webkit2gtk-driver). All paths come from env:

| Variable | Meaning | Default |
|---|---|---|
| VERIFY_DISPLAY | X display the bed owns. It must be free. | :77 |
| VERIFY_RUN | Scratch dir. Keep it short, because ssh control sockets live under it. | /tmp/vsd-<display> |
| VERIFY_WEBKIT_DRIVER / VERIFY_TAURI_DRIVER | Driver binaries | from PATH |
| VERIFY_SSHD (+ VERIFY_SSHD_LIBS) | sshd for the test host (+ its LD_LIBRARY_PATH) | sshd on PATH |
| VERIFY_FISH | fish binary for the second host (sd-fish) | optional |
| VERIFY_NODE22 | node 22.22.2 dir (npm 10) for j12 | required by j12 |
| VERIFY_ATSPI_ROOT | Root of unpacked at-spi2-core, gir1.2-atspi-2.0 and gir1.2-freedesktop (when they are not installed system-wide) | system paths |
| CARGO_TARGET_DIR | Where j17's cargo test builds; reuse a warm target dir to keep it short | the repo's |

bootstrap.py records them (see above). Source the build env first (on the maintainer box /workspace/build-env/env.sh with CARGO_BIN_DIR=$HOME/.cargo/bin), because WebKitWebDriver needs its libraries on LD_LIBRARY_PATH.

    cd .cursor/skills/verify-sparkdown/scripts
    python3 harness.py up          # display + WM + bus + test sshd + agent + update stand-in; ends with doctor
    python3 verify.py --bin <path/to/sparkdown> --evidence <durable dir> [--only j24,j01]

The binary is a release build: "frontend/node_modules/.bin/tauri build --no-bundle" or the gate's deb build. No test-only feature is needed on Linux.

What "up" makes (everything under VERIFY_RUN, nothing in your HOME):

- A **private Xvfb** on VERIFY_DISPLAY at 1920x1080, with its own window manager, its own session bus and its own accessibility bus (at-spi2-registryd), so GTK prompts can be read and pressed by button name.
- A **test host**: a user-mode sshd on 127.0.0.1 with two aliases. sd-direct runs bash. sd-fish runs a fish login, when VERIFY_FISH is set.
  - The host's HOME is VERIFY_RUN/remote-home, with its own tmux sockets (remote-home/tmux-direct, tmux-fish).
  - The client key has a random passphrase (ssh/passphrase, mode 600).
  - The run's ssh-agent starts empty.
  - LoginGraceTime is 20 s, so the late-passphrase journey takes seconds.
- **Stubs on PATH:**
  - xdg-open only logs its arguments to xdg-open.log and opens nothing.
  - grok handles "mcp add" and "mcp remove" by editing ~/.grok/config.toml the way the real CLI does. Any other call idles like an agent.
  - ssh points at the run's ssh config.
- An **update stand-in**: an HTTPS server with a run-local CA. The app's updater runs curl, and the run's CURL_HOME/.curlrc sends sparkdown.dev:443 to the stand-in. It serves latest.json (version 9.9.9 by default) and logs each request to upd/requests.log.

**Each journey gets a fresh, empty profile** under VERIFY_RUN/p/<id>/h: its own HOME, XDG dirs and TMUX_TMPDIR, and no config.json. The app creates its config on first start. Ready means the page answers and #app is loaded, not just that the process is up (App.launch waits for that).

## Doctor

    python3 harness.py doctor

It is read-only. It checks:

- every recorded helper pid is alive;
- the X display answers;
- the test sshd answers on sd-direct (a "Permission denied (publickey)" with an empty agent counts as up);
- curl through the run's CURL_HOME gets the manifest from the stand-in.

App and driver pids show as up or gone, for information. Run it first whenever anything looks off. A journey failing with "harness error" after a NOT READY doctor is a bed problem, not an app finding.

## Drive

Each journey uses vs.App:

    A = App(ctx, "j24").launch(None)          # None = no folder argument; or a folder path
    A.open_terminal(); A.term_send("sleep 600\n")
    A.open_remote("sd-direct", "/abs/path", new_window=True)   # Ctrl+Shift+O dialog; a new window needs an absolute path
    A.unlock()                                 # types the run's passphrase into "Unlock SSH key"
    A.answer("Terminals", "Cancel", "Escape")  # GTK prompt: returns its text, presses the named button (AT-SPI; the key is the fallback)
    A.click_at(x, y)                           # a pointer click at viewport coordinates (WebDriver)
    A.xclick(x, y, button=2)                   # a real X click (XTEST); use it for middle and right clicks
    A.shot("name")                             # full-display PNG (shows GTK prompts too)

**Stable handles:**

- **Window and status bar:** #btn-window-close, #status-update .status-update-label / .status-update-btn, #status-remote (then .sd-ctxmenu-item "Disconnect"), and #status-cursor, #status-wrap, #status-path, #status-branch, #status-agent.
- **Terminals:** #terminal-host .terminal-pane, .terminal-pane-name, .terminal-agent-btn[data-bin=grok] (the chips sit only in the focused pane's header).
- **Prompts and dialogs:** .mcp-prompt (Install / Not now), .update-notes, .update-notes-link, .askpass-dialog, and .remote-dialog with select[aria-label="SSH host"] and input[aria-label="Remote folder path"].
- **Welcome and files:** .welcome-recent-item, #file-tree.
- **Palette:** Ctrl+Shift+P, then .pal-input and .pal-item.

Window titles are "<folder> — SparkDown", "<folder> (sd-direct) — SparkDown", or "SparkDown" with no folder.

Native prompts (Quit SparkDown, Terminals, Unsaved Changes, Remote Folder, Close Folder) are GTK windows. A.answer() finds one by title (xdotool), reads its text and buttons over the bed's accessibility bus (e2e/linux/atspi_dialogs.py) and presses a button by name. Without the accessibility bus it falls back to the key (Return = default, Escape = Cancel) and the journey checks only the outcome. The page's own dialog calls can't be observed from JavaScript (Tauri's IPC globals are read-only), so the prompt text always comes from the screen.

**Side effects to check:**

- local tmux: A.lsessions(), A.capture(name), A.pane_commands();
- the host's tmux: ctx.rsessions();
- the host's grok config: VERIFY_RUN/remote-home/.grok/config.toml;
- the app config: A.config();
- update requests: ctx.update_requests();
- browser opens: ctx.xdg_open_calls();
- sshd's auth log: ctx.sshd_log().

## Evidence

verify.py writes into --evidence:

- results.json and summary.md: one row per scenario, with status, time and detail; the binary's sha256, the commit tested ("commit", also "repo_head") and the scenarios hash. Statuses are PASS, FAIL, PARTIAL, DESKTOP or PENDING; a DESKTOP row's "evidence" is a path or list of paths relative to the evidence dir, each existing and non-empty.
- <journey>/: journey.log, numbered screenshots of each step, and the JSON/text the journey checked (tmux listings, prompt text, status-bar geometry, saved layouts, worker and cargo logs).

The standards:

- **The real user path:** keys, clicks and the app's own dialogs. Don't use internal setters or test-only endpoints.
- **Capture the action and the result:** a screenshot before and after the step that matters.
- **Check side effects alongside what is visible.**
- **Stand-ins sit only at existing boundaries:** the update server behind curl, xdg-open, and the grok CLI.
- **Keep the evidence durable:** a path outside VERIFY_RUN and outside build, dist, out and target.

Statuses:

- **PASS**: verified. The only status that counts as green on its own.
- **FAIL**: the app or a precondition failed, and the detail says which.
- **PARTIAL**: verified in part. It counts as a failure, so a journey that cannot check everything must find a way to, or go to the desktop route.
- **DESKTOP**: checked on the desktop route. It counts only when the row lists evidence files (screenshots or logs placed under <evidence>/<id>/desktop/, or attached by the journey) that exist and are not empty; otherwise it is a failure.

Every row in results.json has "ok" (true for PASS, or DESKTOP with its evidence files) and the file has "ok" and "failed" at the top. verify.py takes its exit code from that file: 1 when anything is not ok, and also when a scenario has no journey.

## Cleanup

    python3 harness.py down

It stops, by recorded pid, every process the bed and the journeys started: drivers, apps, sshd, agent, stand-in, window manager, bus and Xvfb. It ends the tmux servers whose sockets are under VERIFY_RUN, then removes VERIFY_RUN. It never kills by process name, and it never touches other displays, tmux servers or agents. The evidence dir is outside VERIFY_RUN and survives. Each journey also ends its own app, driver and profile tmux server in a finally block, so a failed journey leaves nothing running.

## Desktop route (macOS and look-only checks)

tauri-driver has no macOS backend, and these journeys need a real desktop there. The CI e2e macOS job (e2e/macos/run.py, System Events) covers the multi-window must-pass, not these journeys. For a macOS pass, use a computer-use agent on a Mac:

1. Install the release DMG, or build with "tauri build --bundles app". Quit any SparkDown that is running.
2. Start from an empty profile: move ~/Library/Application Support/com.sparkdown.editor aside, and put it back after the pass.
3. For each scenario in scenarios/journeys.json, do the steps in its "expect" list by hand. Take a screenshot before and after the step that matters. The host for remote journeys is any ssh host with tmux. The update journeys need an older build, or a manifest stand-in reached through the same curl override.
4. Record each result as PASS or FAIL in the same summary.md table shape, and put the screenshots in <evidence>/<id>/desktop/ so a DESKTOP row has files to point at.

Look-only checks, such as how GTK prompts are themed and focus rings drawn by a real compositor, also take the desktop route. j15's ring is checked on Xvfb, by computed style and by pixels.

## Known edges of the bed

- **Focus rings (j15):** Tab is sent as a real X key (A.xkey), the dialog is opened from the palette, and the ring is checked twice: :focus-visible with a 2 px solid outline, and the pixels around the link (before/after crops from the X screen). WebKit's :focus-visible follows how focus last moved: after a mouse click anywhere in the page, the modal's scripted Tab focus no longer matches it, so a dialog opened with the chip button (a click) shows no ring on Tab. j15 opens the dialog by keyboard for that reason and does the mouse step last; the click-then-Tab case is worth a look on a real desktop.
- **Clicks:** a WebDriver middle or right click fires a click event in WebKitGTK; a real one does not. Use A.xclick for any non-left button.
- **Terminals are a WebGL canvas:** read their text with tmux capture-pane; check drawing with a crop of the X screen (A.crop_dark), because a WebDriver element screenshot of the canvas is black.
- **Helper windows:** GTK keeps unmapped windows with the same title; A.xid() picks the visible, largest one.
- **Races:** item 20's blank pane and item 23's race never reproduced on Xvfb. Those journeys prove the visible outcome and say so.
- **NOFOLDER and saved windows:** a running instance rewrites the saved windows map, so a window closed with wmctrl stays in the map until the app quits. Journeys quit with Ctrl+Q before reading or editing config.json (item 25).
- **Remote windows load in two steps:** the ssh chip shows before the folder; connect() waits for the folder title before the journey opens a terminal.
- **Profiles are rebuilt:** each journey deletes its profile when it starts and ends the ssh control masters (ControlPersist) its app left behind. A master left under an old profile would answer the first connect without asking for the passphrase.
- **Shared bed:** one bed per display. Run journeys one at a time per bed, because they share the test host's tmux.

## Maintenance

Use /maintain-verification-skill to keep features/ and the journeys honest as the app changes. For scenario changes, ask the PM (see scenarios/README.md).
