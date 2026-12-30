# Changelog

All notable user-visible changes to SparkDown. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). Numbers in parentheses are pull
requests.

Each version opens with **Highlights**: three to five bullets in plain
language, then an optional **Before you update:** line for anything users
must do first. The GitHub release, the notes in the app's update prompt and
the What's new page on sparkdown.dev are made from that section by
`scripts/release-notes.py`. Dates are the release date in America/Chicago
(Central Time).

## [0.4.10] — 2026-12-29

### Highlights

- **Windows terminals:** Quit and Close Folder no longer treat an idle terminal as still running a program.
- **Git and remote files:** Git actions stop waiting when repository settings can't be read, and remote saves use a new temporary file each time.
- **Large folders and update notes:** ignore rules and update note headings are read with less work, keeping the app responsive.
- **Agents:** a window that switches between this computer and a remote host clears the previous editor contents before sharing the new ones.

### Changed

- **Git ignore rules:** SparkDown reads `.gitignore` only when it is a regular file of at most 1 MiB, and skips a rule longer than 4096 characters. Matching stops after a set amount of work for each path, and that path then shows as not ignored.
- **Git commands from a repository:** when a repository sets `gc.recentObjectsHook`, SparkDown asks before Pull or Push, as it does for other repository commands, and background fetch does not start automatic repository maintenance.
- **First connection to a remote host:** the dialog shows one host key, preferring ed25519, and that is the key SparkDown remembers.
- **Dependencies:** updated the editor, Markdown and build packages, and the packages the desktop app uses on Linux, macOS and Windows.

### Fixed

- **Quit and Close Folder on Windows:** an idle terminal could bring up a prompt that named a system process (for example after a process id was reused). SparkDown now counts only processes that were started by that shell, by comparing creation times from the system process list (without opening each process) (#321).
- **Remote saves:** each save writes to a new temporary file, including when the save falls back to the host's temporary folder. These files are readable only by the owner, and an existing file that is saved keeps its permissions.
- **Git settings that don't answer:** reading repository settings before a background fetch or a Git action now stops after 20 seconds instead of waiting indefinitely.
- **Git filters and diff settings:** status checks and the checks before Commit, Discard and Pull now handle filter and diff settings consistently, including with Git versions before 2.31 and in remote folders. Those checks don't run your own filter and diff programs; the actions you confirm still do. A remote repository whose filter or diff name can't be read stops the Git action and reports an error.
- **Copies of conflicted links:** when you resolve a conflict on a symbolic link, the copy keeps the link itself, in a temporary folder only you can read.
- **Agents after switching to a remote host:** the editor contents from the previous local folder are cleared before the remote connection starts. An agent connected to one window lists only that window, and the remote agent connection receives its window token through the environment.
- **Update notes:** long lines in update notes are read in a single pass, so the update check no longer stops responding while reading them.
- **Slow ignore rules:** patterns with brackets are compiled once, so building the file list and watching a folder take less time when a folder has many or long rules.
- **Agent context cleanup:** cleanup removes editor context only from a folder that belongs to you and isn't a link (#286, #290, #296). On Windows, a folder still being removed is tried again, and all the folders share one time limit, so starting, quitting or closing a window doesn't stall.
- **Starting agent tools:** a program or shell that was just written and is still busy is started again for up to about a second, instead of failing with "Text file busy" (#285).

## [0.4.9] — 2026-12-08

### Highlights

- **Update prompt:** when an update is ready, What's new shows its highlights and a link to the full release notes, so you can decide before you install it. **Check for Updates…** always asks again, so a newer version or new notes show without a restart.
- **Agents on remote hosts:** once you install SparkDown's tools for an agent on a host, its chip starts the agent without asking again, also after you reopen the window or restart SparkDown. When the install fails, SparkDown says why.
- **Local and remote folders in one window:** when a window switches from a local folder to a remote one, or back, its old terminals close instead of staying behind. A remote window you had open reconnects to its folder when you start SparkDown again, and a local folder you pick from **Open recent** in a remote window opens on this computer.
- **Files in new nested folders** show up in the explorer, for example after `mkdir -p notes/2026/december` in a terminal, both when you open the folder and while it's open.
- **Up-to-date parts:** newer versions of the editor, the Markdown, Mermaid and HTML libraries behind the preview, and the file-watching library.

### Added

- **Update prompt:** the update chip in the status bar has a **What's new** button. It opens a short, scrollable list of the new version's highlights, a **Full release notes** link that opens that version's GitHub release in your browser, and the same choices as the chip (Install & Restart, or Download, and Later). **Check for Updates…** opens it right away when it finds an update. The notes are shown as plain text. The link opens the page in your browser, also from the keyboard (Enter or Space).
- **Release notes:** every version in this changelog opens with Highlights, and the GitHub release, the update prompt and the What's new page on sparkdown.dev are made from them.

### Fixed

- **Agents on remote hosts:** **Install** in the "Give … SparkDown's tools?" prompt, and in Settings → Agents, ran on this computer instead of the host when the remote folder was open in any window but the first one. The prompt then came back on every chip click. It now installs on the host. When the agent reports success but its config file on the host still doesn't list SparkDown, the prompt shows a message that names the file and the host.
- **Explorer:** files inside a folder created together with its parent (`mkdir -p docs/new`) could stay hidden, and later changes in that folder were missed. They now show up, both when a folder is first opened and while it's open.
- **Settings → Agents:** **Remove** for an agent also runs on the host when the remote folder is open in another window.
- **Terminals:** when a window opened a remote folder after a local one, or a local folder after a remote one, the old folder's terminals stayed open next to the new ones. They now close, together with this window's tmux sessions (other windows' sessions and your own tmux server are left alone). When one is still running, SparkDown asks first, and Cancel keeps the folder and its terminals.
- **Open recent in a remote window:** picking a folder on this computer from **Open recent** (in the command palette or on the welcome screen), or with **Open Folder…**, opened that path on the host and listed it as a remote folder in the recent list. It now opens on this computer: in a new window, or in this window after it disconnects. Remote folders in the list still reconnect to their host.
- **Disconnect:** when a program was running in the window's terminals, the prompt said that opening the other folder would stop it. It now says that disconnecting does, and the terminal panel that was open comes back right away, on this computer, instead of staying hidden until you open a folder.
- **Terminals in windows with no folder:** two windows with no folder open showed the same terminals, and typing in one showed in the other. Each window now has its own. When you close one, its terminals keep running, and the window with no folder you used last takes them over right away (or the next one you open, when none is open).
- **Remote windows after a restart:** a window that had a remote folder open came back on the welcome screen, and after you reconnected a terminal from this computer (`bash ~`) could stay in it. The window now reconnects to its folder at launch, and its terminals open on the host. The connect also waits for you while the key passphrase dialog is open; it used to give up after 30 seconds ("timed out after 30s"). If the reconnect fails, the window stays on the welcome screen without opening a terminal on this computer.
- **Agent chips that did nothing on the first click:** in a window that had just reopened a folder with terminals still running on the host, the first click on an agent chip could be lost, with no question and no new pane. The chips sit in the header of the focused terminal, and the reopened window focused its first terminal instead of the one that had focus when it closed (often the agent's), so the chips had moved, and a click where they used to be only moved them back. The window now focuses the same terminal as before, so the chips are where you left them. The chip is also kept when the headers redraw, a click that started on a chip counts even if the button was replaced before it came up, and a start that kept seeing the machine change now goes ahead on its last round instead of ending with nothing.
- **Quit that did nothing:** after **Quit** on the "Couldn't check these terminals for running programs" question, a step of the exit that failed or never finished (saving the settings, clearing the editor context for the agents) cancelled the quit without a word, and the window stayed open. Those steps are now skipped after a few seconds or on an error, and the app quits.
- **Terminals when a window with no folder opens a folder:** the window's own terminal stayed open next to the folder's terminals. It now closes, after asking when a program is running in it, and the folder's terminal opens in its place. **Cancel** leaves the window as it was and the folder does not open.
- **Agent chips right after a switch or reopen:** the first click could start the agent without the "install SparkDown's tools" question, or do nothing, when the window had just moved between this computer and a host. The click now waits for the window's state and starts over if the machine changed while it checked, and a slow scan for installed agents of the machine the window left no longer replaces the new list.
- **Key passphrase answered late:** if the passphrase dialog stayed open for a couple of minutes, the host closed the waiting connection and the connect ended with "Host … is unreachable. Connection closed by …". SparkDown now connects once more with the passphrase you typed, without asking again.
- **Open Remote Folder:** from a window that already shows a folder, a path starting with `/` opened a new window even though **Open in new window** was off, and the window's terminals stayed where they were. The window now switches to the host itself, asking first about its terminals and unsaved tabs, like a path starting with `~`. Tick **Open in new window** to get a new window. A folder that another window already has open still brings that window forward.
- **Terminals after a switch:** a terminal that reattached to its tmux session, for example after a connect that did not work out, or when another window's terminals joined this one, could stay blank until you restarted SparkDown. Each reattached terminal now draws its session again once it is in place.
- **Update chip:** the chip's text ("update via your package manager") was cut off in narrower windows, and in a narrow window its buttons could run over the word count. It now reads "Update … available", with the full text in its tooltip. In a narrow window only that text shortens and its buttons keep their size.
- **Run command and On-save hook:** a script you had just saved could fail to start with "Text file busy" when SparkDown was starting another program at that moment. The run now waits a moment for the file and starts.
- **Status bar in a narrow window:** Ln/Col and Wrap could be cut off at the window edge. They now stay visible down to the smallest window size; the file path shortens first, then the word, reading time, character and line counts drop off one at a time, and then the update chip's text shortens down to "Update…".
- **Check for Updates…** showed the update it had found earlier, with its old notes, until you restarted SparkDown. Each check now asks the server again.
- **Closing windows (Windows and Linux):** closing every window at once, for example with the taskbar's "Close all windows", left SparkDown running in the background with no window. It now quits. Each window still asks about its unsaved changes and running terminals first. On macOS SparkDown stays in the Dock as before.
- **Preview:** a Mermaid diagram label with an HTML id that SparkDown also uses, such as `<span id='status-bar'>`, was cut off. It now shows in full.

### Changed

- **Old terminal sessions:** the tmux sessions of folders you closed stay until you open the folder again, as before. When SparkDown starts, it now also stops the ones that only sit at a shell prompt, that no window shows and that nothing has touched for 14 days, and, beyond 40 of those, the ones used longest ago. A session that runs a program in any of its windows or panes is never stopped.
- **File watching** uses notify 9.
- **Libraries:** CodeMirror 6.44 (editor), marked 18.4, Mermaid 12.4.1, DOMPurify 3.5.1 and Vite 8.4.1. In the app's Rust side, interprocess 2.4.11 and sha2 0.11.3. The test suite uses serial_test 4, the release workflows use newer GitHub Actions, and the update server's tooling uses wrangler 4.171.1.

## [0.4.8] — 2026-12-07

### Highlights

- **Remote folders over SSH** work better on hosts whose shell is fish, csh or tcsh, and in folders with unusual names.
- **Terminals and agents:** tmux sessions keep running after you close a window, and an agent that can't start now says so.
- **Git Changes view:** diffs refresh after Commit, Pull and Push, partial clones are handled, and a repo with its own network settings asks before Pull or Push.
- **Preview, saving and updates** handle links, Mermaid diagrams and HTML styles more carefully, and update checks always offer the newest release.

**Before you update:** if you open remote folders through a ProxyJump or ProxyCommand, add your key to ssh-agent first. SparkDown no longer asks for the passphrase on those hosts.

### Changed

- **Remote folders (SSH):** a folder on a host reached through a ProxyJump or ProxyCommand no longer asks for your key's passphrase in SparkDown; add that key to ssh-agent instead. Direct connections still ask as before.
- **Remote folders:** a file opened from a document link, terminal output or an agent is looked up on the host through its symbolic links. A link in the folder that leads outside it is refused with "not inside this window's folder", as in local folders. Files you pick yourself open as before.
- **Git:** when a repository's own config sets `http.proxy`, `http.sslVerify`, `http.sslCAInfo`, `http.sslCAPath`, `http.curloptResolve`, `http.cookieFile` or `http.extraHeader` (also per URL), or `remote.<name>.proxy`, the background fetch skips that repository, and Pull and Push list the settings as the repository's own network settings and ask before running. The same settings in your global Git config change nothing.
- **Saving** through a symbolic link whose target doesn't exist fails with a message instead of creating the missing file. Links to existing files save as before, and the link is kept.
- **Claude Code on Windows:** its session config file is kept in a per-launch folder under the temp folder that only your account can open, and the folder is removed on quit.
- **Agents on Windows:** the file that tells external agents how to reach SparkDown is written as a new file only your account can open. An agent started from a SparkDown terminal connects only when SparkDown runs under your account, and otherwise starts without SparkDown's tools.
- **Saving** through a symbolic link in a shared folder such as `/tmp` (sticky and writable by everyone) works only when the link is yours or the folder owner's, as Linux does for other programs. Otherwise the save fails with a message.

### Fixed

- **Remote folders** on a host whose login shell is fish, csh or tcsh: names with quotes or backslashes now work the same as with sh or bash, including when a terminal opens.
- **Quick Open and the file watcher** no longer slow down on a `.gitignore` line with many `**` parts.
- **Folder names with a backslash** on Linux, macOS and remote hosts (for example `it's a \ dir`) are shown in full in the window title, the sidebar, the welcome page and Recent Folders, instead of only the part after the backslash.
- **Links to files outside the folder:** clicking one (in Preview, terminal output, or from an agent) now shows a message saying the file is not inside this window's folder, instead of doing nothing.
- **Preview links** to a file that doesn't exist now say it was not found, instead of doing nothing.
- **Terminals:** a terminal that reattaches to its tmux session while the panel is still being laid out no longer starts at a tiny size, which could make the shell clear the screen and the history.
- **Remote folders** on a host whose login shell is fish: agent chips appear for agent CLIs installed there, and new terminal tabs are named after the host's login shell instead of the local one.
- **Recent Folders:** a folder opened in one window is no longer dropped from the list when another window saves its session.
- **Terminals:** closing a window or a terminal no longer sometimes ends the shell of a tmux session that should keep running. The closed terminal could pass Enter and Ctrl-D on to that shell, which then exited.
- **Remote folders** on a host whose login shell is fish: an agent chip now starts the agent. Before, its pane closed right away without a message.
- **Agent chips:** when the agent fails to start (for example, it isn't installed where the terminal runs), its pane stays open with a message, instead of closing or showing a shell prompt as if the agent had run. After the agent ends normally, the pane still has a shell.
- **Remote folders:** a remote folder opened in a new window stays open after the window finishes loading, instead of the window falling back to the welcome page with the host still connected.
- **Terminals:** a terminal opened before a folder and reattached later is titled with its shell name again instead of "-1".
- **Changes:** staging or unstaging a single hunk passes it straight to Git instead of writing a patch file in the temp folder.
- **Changes:** after Commit, Pull or Push, an open diff is drawn again, so a committed hunk no longer stays under Staged until the file is reopened.
- **Changes:** a Git config include that never finishes reading no longer stalls the Changes view: the Git call stops after 20 seconds with an error. A filter or diff driver name that is not UTF-8 is reported as an error instead of being missed.
- **Agents (MCP):** a request line longer than 8 MiB ends that agent connection with an error instead of using more and more memory.
- **Updates:** a check no longer records the version that the update server announces as already seen. Only the running version and a downloaded update whose signature checked out count, so a later release is always offered.
- **Agents on remote hosts (MCP):** the agent bridge's Python no longer loads a `json.py`, `socket.py` or similar file from the folder the agent runs in instead of Python's own module.
- **Preview:** class names in a document's HTML no longer pick up SparkDown's own styles (for example its full-window layers); only the classes the preview uses for code, diagrams and wiki links are kept. Clicking a link styled as a missing wiki link creates a note only for a markdown file name.
- **Preview:** ids inside Mermaid diagrams no longer clash with SparkDown's own elements (for example the terminal panel or the status bar), and diagrams draw as before.
- **Changes:** in a partial clone, the Discard preview and the other Git queries before an action no longer fetch missing objects, so the repository's own `core.sshCommand` does not run before you confirm.
- **Remote folders:** on a host whose `readlink` has no `-f`, an image preview through a link to a file outside the folder is refused, as for files.

## [0.4.7] — 2026-11-26

### Highlights

- **Replace across files:** Search in files can now replace text in many files at once. A preview shows each change before and after, you can leave out files or single matches, and Undo replace puts the whole batch back.
- **Wiki links:** `[[Note]]` links between notes, which open the note or create it if it doesn't exist yet, and a list of the notes that link to the one you have open.
- **Writing and reading:** paste or drop images into a document, export it to PDF, and use Focus mode to hide everything but the document.
- **Changes view:** switch between inline and side-by-side diffs, stage or unstage one hunk at a time, and accept ours or theirs for conflicted files.
- **Your own commands:** add custom commands to the command palette and run commands when you save, both set up in your own SparkDown config.

### Added

- Paste or drop an image into a markdown document: it is saved next to the file under a new name and linked as `![](name.png)`.
- **Search in files** can replace across files: open the replace field with the ⇄ button, then Preview lists every match as before → after. Untick files or single matches to leave them out, then Replace. Files that changed on disk since the preview, files open with unsaved changes (also when only the unsaved text has a match), and files that are not UTF-8 text are left alone and listed in the preview. **Undo replace** puts the whole batch back. In regex mode the replacement can use capture groups: `$1`, `${name}`, `$0` for the whole match, and `$$` for a literal `$`; without regex it is plain text. Not available for remote folders.
- **Wiki links**: `[[Note]]`, `[[folder/Note]]` and `[[Note|label]]` render as links in Preview and open the note; a link to a note that doesn't exist yet is shown dashed and creates it (next to the current file) when clicked. Markdown files that link to the open note are listed under the preview (Linked from …). Quick Open stays the note switcher.
- **Preview** scroll sync follows source lines in both directions: every rendered block (paragraphs, list items, tables, code, diagrams, images) lines up with the text it came from, and clicking text in the preview puts the editor cursor on that block's line. Links, text selection and double-click still work as before.
- **Export PDF** (File menu and command palette) prints the rendered Markdown document, with Mermaid diagrams, highlighted code and local images, through the system print dialog; choose its PDF destination to save the file. The PDF is always light (Mermaid diagrams too) with white margins, whatever the app theme. On Linux the print dialog suggests the document's name with `.pdf`, next to the document.
- **Focus mode** (View → Focus Mode, `⌘⇧↩` / `Ctrl+Shift+Enter`) hides the sidebar, tabs, status bar and terminal so only the document is left; `Esc` or the same key brings back the layout exactly as it was. With the editor alone and wrapping on, the text sits in a centered column of about 80 characters; with Split, the editor and preview keep their proportions. A failed on-save hook doesn't end focus mode: the title bar names it until you click it, which opens the Output tab. The status bar also shows an estimated reading time next to the word count (200 words per minute).
- **Changes:** the file diff can switch between the inline view and a side-by-side view. The choice is remembered.
- **Changes:** conflicted files are listed in their own group, with Accept ours and Accept theirs (a confirmation first, and a copy kept in the Trash).
- **Changes:** stage or unstage an individual hunk, and commit only what is staged when the index is not empty.
- **Custom commands** appear in the command palette from your SparkDown user config (Settings → Custom commands, or the `user-run.json` file in the app config directory), never from the opened folder. Each command is a program and its arguments (no shell), run with the local folder as the working directory. Output appears in the new Output tab of the bottom pane. A bad entry is skipped and listed, and the palette still opens. Commands are unavailable in a remote (SSH) folder, or when no folder is open. Settings saves each change as you make it.
- **On-save hooks** in the same user config (Settings → On save) run a command when you save a file in a local folder. The file path is the last argument, and an optional glob list chooses which files. Each hook is off until you turn it on. A hook that fails never fails the save. Hooks do not run in a remote (SSH) folder, or for files an agent writes on its own; they do run when you save after reviewing an agent edit.
- **Next / previous tab** also with `Ctrl+Tab` / `Ctrl+Shift+Tab` and `Ctrl+PageDown` / `Ctrl+PageUp` (Control on macOS too; Window menu: Next Tab, Previous Tab). `⌘⌥→` / `⌘⌥←` (`Ctrl+Alt+→` / `←`) still work, and a focused terminal keeps the new keys.

### Changed

- **Startup** with many restored tabs is faster: every tab appears right away, but only the active tab's file is read before the window shows. The other tabs read their files in the background after the window shows, or as soon as you click one, keeping their order and unsaved-changes behavior.
- **Quick open** leaves out files that a `.gitignore` covers (nested `.gitignore` files too) and shows the top-level files right away while it lists the rest. The file watcher also skips folders a `.gitignore` covers, and an open ignored file still reloads when it changes on disk.
- **Terminals** that are out of view (another tab, a collapsed panel or a minimized window) hold their output for up to a quarter second and write it in larger pieces, which cuts the work done for busy background terminals, most of all where the terminal draws without the GPU. Showing a terminal writes everything it received, in order.

### Fixed

- **Editor and preview split:** after dragging the divider, switching to the Edit view left the editor at the dragged width with an empty area beside it. The editor shown alone now fills the window, and the split keeps its proportions when the window or sidebar changes width.
- **Terminals:** with split terminals, a pane that didn't have keyboard focus could come back blank after hiding and showing the terminal panel or switching bottom tabs, until you clicked it, and every pane went blank after Export PDF. Every pane now draws again when it comes back into view, after printing, and when the window gains or loses focus or is shown again.
- **Terminals:** clicking a blank part of a terminal pane (the space around the text, or its header) marked that pane as focused while keystrokes still went elsewhere. A click anywhere in a pane now gives that pane's terminal the keyboard.
- **Unsaved changes prompt:** Save (on quit, when closing a window or tab, or when connecting to a remote host) now saves the file. Before, it acted like Don't Save. In the "changed on disk" prompt, Reload now reloads the file instead of acting like Cancel.
- **Files with Windows line endings (CRLF):** an open tab of such a file with no edits counted as edited. When the file changed on disk the tab kept the old text instead of reloading, and the dirty dot stayed after undoing an edit. Such tabs now reload like any other, and Replace in files no longer skips them as open with unsaved changes.
- **Startup:** starting SparkDown with the folder that was open last time (`sparkdown <folder>`) restores that folder's tabs again.
- **Startup:** each folder keeps its own tabs, active tab and window size. Starting SparkDown with another folder (`sparkdown <folder>`) no longer replaces the saved tabs of the folder that was open before, so starting it with that folder again brings them back. The 20 most recently used folders are kept, and a folder that no longer exists is dropped. With several windows, a folder argument opens in the window that already has that folder.
- **Startup:** the tab that was active when you quit is active again after a restart. Before, the last tab was.
- **Quit:** the session is written before the windows close, and starting SparkDown while the previous one is still closing now waits for it to finish and then opens with that session.
- **Startup:** a window whose folder no longer exists (renamed, moved or deleted) is not reopened, and that folder is removed from the recent folders. No message is shown.
- **Quit:** starting SparkDown right after Ctrl+Q, even a few milliseconds later or from another D-Bus session where the running instance can't be reached, opens with the tabs and active tab of that quit. Before, the new instance could read the previous session and later write it back over the one the quit saved.
- **Recent folders:** opening a folder from Recent folders or Open Folder in a window with no tabs (for example a new window from Ctrl+Shift+N) restores that folder's saved tabs and active tab, as starting SparkDown with that folder does.
- **Windows:** a new window, or one with no saved size, fits inside the screen's work area and opens fully on screen. Before, on a small screen it could open larger than the screen and partly off screen.
- **Agent tools under WSL (Windows):** a `wsl` shell in a SparkDown terminal keeps the terminal's agent-tool routing (`WSLENV`), and `$SPARKDOWN_MCP_SHIM` names SparkDown's program for registering it in Linux agents. See docs/windows.md.

## [0.4.6] — 2026-11-23

### Highlights

- **Search in files** uses a smaller regex engine, so the Linux download is about 1 MB smaller. In regex mode, `\p{…}` classes are no longer supported.
- **Updates** never offer a version older than one SparkDown has already seen, and a check that fails is retried at the next launch.
- **Git:** Commit and Discard also ask before running commands from a repository's own settings, and one Run anyway covers Pull, Push, Commit and Discard.
- **Downloads:** every release lists checksums for all its files, and the Linux install script checks the download before installing it.
- **Terminal notifications** no longer bring the window to the front.

### Changed

- **Search in files** uses a smaller regex engine, which makes the Linux download about 1 MB smaller. Case-insensitive search still matches accented letters (`são` finds `SÃO` and `São`, but not `sao`), and `\w`, `\d`, `\s` still cover non-ASCII text. A `\b` at the very start or end of a pattern, next to a letter, also knows accented letters (`\bção` does not match inside `ação`). In regex mode, `\p{…}` classes are no longer supported (the search shows "Unicode classes like \p{..} aren't supported"), and a `\b` or `\B` anywhere else in a pattern treats only ASCII letters as word characters.
- **Update checks** remember the highest version SparkDown has seen and don't offer an older one. A check that fails is retried at the next launch instead of a day later.
- **Git**: Pull and Push also ask before running merge drivers, `core.editor` / `sequence.editor` and similar commands set in the repository's own Git settings. Commit and Discard now ask the same question (Cancel is the default) when the repository's own settings define filter, diff or other commands; once you choose Run anyway, filters such as Git LFS run normally. One remembered Run anyway covers all four actions until those settings change.
- **Terminal notifications** no longer bring the window to the front.
- **Linux install script** checks the bundle against a minisign signature, `--sha256` / `SPARKDOWN_SHA256`, or a `.sha256` / `SHA256SUMS` file when one is available, and stops on a mismatch. Set `SPARKDOWN_REQUIRE_VERIFY=1` to stop when there is nothing to check against.
- **Releases** publish a `SHA256SUMS` file that lists every release download.
- **SSH passphrase prompts** are answered only for the key files ssh uses for that host (including ProxyJump hosts). For any other key, the connect error names the key and suggests running the command in the terminal instead.
- **Windows**: the agent context folder and MCP work folders are readable only by your user account; SparkDown refuses existing ones owned by another account, and the error names the folder and the owner it expected.
- The agent token key is regenerated once on the first launch after updating.

### Fixed

- File names with bidi or invisible characters show those characters as markers in the explorer, Quick Open, diff headers and the Commit file list.
- Reading-mode diffs no longer hide changed lines when a comment contains a brace.
- Discard and untracked-file diffs skip FIFOs and device files instead of waiting on them.
- Remote file reads for agent tools stay inside the window's folder, and Preview resolves `..` in absolute link paths before checking the folder.
- Remote host keys are matched using `HostKeyAlias` as ssh does.
- Turning off context sharing also clears the remote copies of open buffers (only for hosts no other window is using).
- An askpass prompt that starts with `--` is handled as a prompt.
- `worker/query-counts.ts` builds valid Analytics Engine SQL.

## [0.4.5] — 2026-11-21

### Highlights

- **Send Feedback…** in the Help menu opens a feedback form on GitHub, filled in with your app version and OS.
- **Regex search in files:** a `.*` toggle in the Search sidebar.
- **Terminal notifications** when an agent CLI waits for your input and the window is not focused.
- **Faster terminals and preview:** terminals draw with the GPU when they can, code highlighting loads only the languages a document uses, and the window no longer flashes blank at launch.
- **Update checks** go through sparkdown.dev with GitHub as a fallback, and can be turned off in Settings.

### New

- **Send Feedback…** in the Help menu opens a GitHub issue form (Feedback / idea) in your browser, prefilled with the app version and OS. (#229)
- **GitHub issue templates:** Feedback / idea and Bug report forms replace the old markdown templates. (#229)
- **Send feedback** link on the sparkdown.dev website footer. (#229)
- **Regex search in files**: a regex toggle (.*) in the Search sidebar. Local folders use Rust regex syntax (including `\d`, `\w`, and `(?i)`). Remote (SSH) folders use POSIX Extended Regular Expression (ERE) via `grep -E`. For patterns that work in both, use ERE syntax. Invalid patterns show an error. (#234)
- **Terminal notifications**: when a terminal emits OSC 9 or OSC 777 notify (agent CLIs waiting for input), SparkDown shows an OS notification, but only when the window is not focused. Bell (BEL) notifications are a separate setting, off by default. One notification per pane every 10 seconds; configured in Settings → Terminal. (#236)

### Improved

- **Terminal rendering** uses the WebGL renderer when the system GPU supports WebGL2, and falls back to the DOM renderer if WebGL is unavailable or the context is lost. Large terminal output is drawn more efficiently. (#232)
- **Terminal output streaming** sends PTY bytes as binary over a dedicated channel per terminal with flow control, so large output is not held in an unbounded buffer. (#232)
- **Preview** code highlighting loads language modules on demand. The highlight.js core chunk is 8.0 KB gzipped (was 21.8 KB with all languages bundled). Documents with code blocks load only the languages they use. (#235)
- **Window startup** shows the window after the frontend has painted, so launch no longer flashes a blank frame. If the frontend never signals, the window still appears after a short wait. (#238)

### Changed

- Update checks now go through sparkdown.dev, with a fallback to GitHub, and can be turned off in Settings.
- **Git**: Pull and Push now ask before running commands set in a repository's own Git settings, instead of refusing.
- **macOS**: the bundled `sparkdown` command and Install Command in PATH now use `Contents/Resources/resources/bin/sparkdown`, where the app bundle actually keeps the script.

### Fixed

- A window is shown only if it is still hidden, and focus is recorded when it is shown, so a later timeout does not raise a window over one that already has focus.

## [0.4.4] — 2026-11-20

### Highlights

- **Diff view** shows invisible and direction-changing characters, and keeps file names with line breaks or tabs as they are.
- **Terminal:** file paths in the output open with Ctrl+click (Cmd+click on macOS), like web links.
- **Preview and agents** open linked files only inside the open folder. Files you open yourself work as before.
- **Remote (SSH):** new hosts always show the fingerprint prompt, and SparkDown's own background connections no longer forward your SSH agent or X11.
- **Settings:** one preference SparkDown can't read falls back to its default instead of resetting all of them.

### Improved

- **Diff view** shows direction and invisible characters in the discard dialog, in hunk headers and in git messages. Lines that start with `-- ` or `++ ` are no longer dropped, and the Reading view no longer folds code that follows an import on the same line, or a changed indent, as formatting only.
- **Changes** and Discard keep file names that contain line breaks or tabs exactly as they are.
- **Git** skips the background fetch for repositories set up to fetch through a command or a file, and ftp is no longer used for it. Status, diff, commit and discard stop with a message when a repository's config puts its work tree outside the folder that holds the checkout.
- **Agents**: the window list follows the editor context setting like every other tool, a connection that is not tied to a window gets the same routing message for every tool, and the shared editor context covers only the tabs of the machine the window is connected to.
- **Preview** treats the same path on another machine as a different document, and a file opened straight from your home folder no longer lets every image below it load.
- **Remote (SSH)**: failed remote commands show their output as plain output. Preview images must be inside the open folder, and the folders SparkDown uses on the host must be plain folders owned by your account.
- **macOS**: the `sparkdown` command opens the app it came with instead of any app named SparkDown.
- **Updates**: a downloaded update stays in place until you install it, and is checked once more right before it is installed.
- SparkDown's own preferences, session, review state and log files are readable only by you. Files you save keep your usual permissions.
- **Updates** download only from a release URL of the exact expected shape on github.com, and the app downloads the URL exactly as it was checked.
- **Agents on Windows**: an external agent connection that does not present the current launch's key with its first message is closed, and every message it sent after that is refused.
- **Remote (SSH)**: a terminal's agent tokens are kept in owner-only files in SparkDown's checked cache folder on the host, and the ssh and tmux command lines carry only the file paths.
- **Diff view** marks more invisible characters as `<U+XXXX>`, including the Arabic letter mark, line and paragraph separators, variation selectors, tag characters and other control characters. Tabs and line breaks are shown as before.

### Changed

- **Terminal**: file paths in terminal output open with Ctrl+click (Cmd+click on macOS), like web links. Only files inside the open folder are shown as links.
- **Remote (SSH)**: new hosts always show the fingerprint prompt, whatever `StrictHostKeyChecking` says in `~/.ssh/config`.
- **Remote (SSH)**: SparkDown's own background ssh connections no longer forward your SSH agent or X11, even if `~/.ssh/config` asks for it. The terminal keeps using your own ssh config.
- **Diff view** (Reading mode): a changed leading indent now stays visible instead of being folded as formatting, marked "whitespace only".
- **Preview**: a clicked link opens a file only when it is inside the open folder; with no folder open, only inside the previewed file's folder. Files that agents ask to open, and paths clicked in the terminal, must also be inside the open folder. Files you open yourself (Open dialog, explorer, Quick open, session restore) are not affected, and Ctrl+click (Cmd+click on macOS) on terminal paths inside the folder works as before.
- **Preview**: for a file opened from outside the open folder (or with no folder open), images load only from that file's own folder, not from folders below it. Images inside the open folder load as before.
- **Explorer**: deleting a symbolic link moves the link to the Trash (or deletes it on a remote folder) and leaves the file or folder it points to alone. The confirmation names what the link points to, and links show their target on hover.
- **Git**: Pull and Push stop with a message, instead of running, when the repository's own `.git/config` sets keys that run commands or choose how git connects (such as `core.fsmonitor`, `core.sshCommand`, `credential.helper`, `url.*.insteadOf`, `include.path`, or a remote, push or branch URL using `ext::`, `fd::` or `file://`). These are the settings that already turn off the background fetch; the same settings in your global git config are not affected.
- **Settings**: one preference SparkDown cannot read (for example a theme from a newer version) now falls back to its default on its own instead of resetting every preference. If the preferences file cannot be read as a whole, the other settings are kept, "Share editor context with agents" stays off until you turn it on again, and a copy of the file is saved next to it as `config.json.corrupt-<time>`.
- **Agents**: switching off "Share editor context with agents" now takes effect for every window at once: agents get the "switched off" answer right away, and the unsaved-text copies of every window are removed, not only those of the window where you changed the setting. These copies are also removed when their window closes, when SparkDown quits, and at the next launch if SparkDown was stopped before it could remove them.
- **Remote**: a program that connects to SparkDown's key passphrase helper and then stops talking no longer delays the next passphrase request.

### Fixed

- **Git** status and diff no longer run commands set in a repository's local config.
- Build no longer warns about mixed static/dynamic imports of `@tauri-apps/api/webviewWindow`.
- **Commit** of a renamed file no longer fails or stops the app when other changed files have names with accented or other non-ASCII characters.
- **Remote (SSH)**: saving a file creates its temporary copy as a new file and never writes through a link that is already at that name.
- **Remote (SSH)**: Quick open and Find in folder read file names as whole records, so a name with a line break no longer shows up as a different file; such names are left out of the list.
- **Homebrew**: the cask's `sparkdown` command now points at where the app bundle actually keeps the launcher (`Contents/Resources/resources/bin/sparkdown`); an older cask entry is moved to it on the next release.

## [0.4.3] — 2026-11-13

### Highlights

- **Diff view** handles invisible and bidirectional characters better.
- **Search** is faster, including fuzzy file matching in large folders.
- **Preview** stays in sync as you type: diagrams, code blocks and reference-style links update with the text.
- **Git** diffs stop after 20 seconds and work the same locally and over SSH.
- **Terminal:** a multi-line paste goes in as text instead of running line by line.

### Improved

- **Diff view** handles invisible and bidirectional characters better.
- **Search** is faster and more reliable, including preview search and fuzzy file matching in large folders.
- **Preview** stays in sync with the document: diagrams, code blocks, and reference-style links update when the text changes, and images load from the open folder.
- **Git** diffs time out after 20 seconds and skip special file types, with the same behaviour locally and over SSH. Viewing changes no longer runs hooks from the repository or triggers extra fetches in a partial clone. Settings from included config and worktrees are picked up correctly, including names with unusual characters.
- Changes to **editor context** and **background fetch** in Settings apply in every window right away.

### Fixed

- Pasting in the terminal is treated as text when the shell supports it, so a multi-line paste is not run as separate commands.
- Saving a file writes the new contents completely before replacing the old one. Opening unusual or very large files is handled more reliably.
- Creating and deleting files on a remote host stays inside the open folder. Remote connections check all of your known_hosts files when confirming the host, and the SSH key passphrase prompt is tied to that connection.
- JavaScript in an HTML preview stays with that document. Starting Claude from the terminal handles unusual paths correctly.
- The `sparkdown` command only talks to a window running as you, and waits for a clear reply. Agent tools talk only to the window they belong to; on Windows, external agents connect to the right running app, and SparkDown will not replace a path another process is already using.
- SparkDown finds installed agents from your PATH without depending on the current folder, and will not run an agent from a relative path. Background fetch is skipped when a repository's git config customizes how fetch runs.
- Update checks use a fresh folder for each run, and only install the official build that matches the release.
- **Saving while you type** writes the text the editor holds when the write starts, and a save you made yourself no longer makes the next Save ask whether to overwrite. The explorer no longer flashes the row of a file you just saved.
- The **status bar** shows the cursor position of the file you open or switch to, and of a new file.
- A **folder in the explorer** stays open when you click it twice quickly or the list refreshes while it loads, and one failed refresh no longer closes the folders you have open.
- **Terminal:** keys typed right after opening it go to the terminal, in order, instead of the editor or getting lost while the shell starts.

### Changed

- **Agent tools on Linux** without `XDG_RUNTIME_DIR` now use `~/.cache/sparkdown` instead of `/tmp/sparkdown`. macOS is unchanged (still the per-user `$TMPDIR/sparkdown`), and Linux with `XDG_RUNTIME_DIR` set is unchanged. Terminals started before the upgrade need to be restarted to reconnect.
- **Agent tools on a remote (SSH) host** need Python 3 on that host. Terminals that were already open need to be reopened after this upgrade.

## [0.4.2] — 2026-11-09

### Highlights

- **Terminal:** a Find bar (Cmd+F on macOS, Ctrl+Shift+F on Windows and Linux), clickable links in the output, and a scrollback length you can set.
- **`sparkdown` command** on macOS, Linux and Windows to open files and folders from your shell. The app can add it to your PATH.
- **Git:** Pull merges a branch that has diverged, a background fetch keeps your branch status current, and Discard moves new files to the Trash instead of deleting them.

### Notes

Terminal, Git and command-line improvements on top of 0.4.1. Not in this
release: the Hyprland work (#186), the WSL agent tools (#187) and the
terminal performance work (#219); they wait for testing on real machines.

