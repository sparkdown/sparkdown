import { Channel, invoke } from "@tauri-apps/api/core";
import { isUnderRoot } from "./utils";
import type { AppConfig } from "./types/AppConfig";
import { ptyBytes, type PtyOutput } from "./terminal-output";

export type { AppConfig };

/** One custom palette command from the user-level run file. */
export interface UserCommand {
  name: string;
  argv: string[];
  timeout_ms?: number | null;
}

/** One on-save hook from the user-level run file. Off until enabled. */
export interface SaveHook {
  name: string;
  argv: string[];
  globs: string[];
  enabled: boolean;
  timeout_ms?: number | null;
}

/** Contents of the user-level run file as written back on save. */
export interface UserRunFile {
  commands: UserCommand[];
  save_hooks: SaveHook[];
}

/** Loaded user-level run file, plus notes about skipped entries. */
export interface UserRunView {
  commands: UserCommand[];
  save_hooks: SaveHook[];
  problems: string[];
  /** Set when the file as a whole could not be read (for example, it is
   *  not valid JSON). Settings shows it and does not write the file. */
  file_error?: string | null;
  path: string;
  /** Settings lists that could not be saved as they are (for example, two
   *  entries with the same name). Kept in memory so Settings shows them as
   *  drafts instead of dropping them; set by the frontend only. */
  drafts?: { commands?: UserCommand[]; save_hooks?: SaveHook[] };
}

/** Result of running one user-level program. */
export interface RunOutcome {
  name: string;
  argv: string[];
  cwd: string;
  exit_code: number | null;
  timed_out: boolean;
  output: string;
  error?: string | null;
}

/** An agent's SparkDown MCP entry (#32). `stale`: the configured program
 *  is gone ('missing') or another SparkDown copy ('other'). */
export interface AgentMcpStatus {
  installed: boolean;
  command: string | null;
  stale: "missing" | "other" | null;
}

/** Canonical folder identity (windows.rs FolderId). */
export type WindowFolder =
  | { kind: "local"; path: string }
  | {
      kind: "remote";
      user: string;
      hostname: string;
      port: number;
      path: string;
    };

export type FolderRoute =
  | { action: "here" }
  | { action: "focused"; label: string }
  | { action: "new"; label: string };

export interface FileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  /** True if this entry is a symbolic link. Delete acts on the link itself,
   *  not on what it points to. */
  is_symlink?: boolean;
  /** Resolved target of the symlink, for display only (the Delete
   *  confirmation names it). */
  symlink_target?: string;
}

/** Absolute path currently watched, so watchStart can no-op for nested roots. */
let watchRoot: string | null = null;

/** What a quit would cost across windows (#65/#68). */
export interface QuitStatus {
  /** `unchecked`: this terminal's job check failed or timed out (#99). */
  busy: {
    window: string;
    command: string;
    keeps_running?: boolean;
    unchecked?: string;
  }[];
  /** Windows with unsaved changes. */
  unsaved: string[];
}

export const api = {
  /** Signal that the window has painted and can be shown (#214). */
  windowReady: () => invoke<void>("window_ready"),
  /** Multi-window registry (#61): this window's folder and unsaved state. */
  windowSetFolder: (folder: WindowFolder | null, display: string | null) =>
    invoke<void>("window_set_folder", { folder, display }),
  windowSetDirty: (dirty: boolean) =>
    invoke<void>("window_set_dirty", { dirty }),
  /** A local folder's saved tabs (session.rs folder sessions), or null. */
  folderSession: (dir: string) =>
    invoke<{ open_files: string[]; active_file: string | null } | null>("folder_session", { dir }),
  /** Open Folder routing (#62): where `dir` opens. `here` = this window
   *  opens it. A bare path is a folder on this computer unless `onHost`
   *  (a path on this window's remote session); `ssh://host/path` is remote. */
  /** Like routeFolder, for a folder that opens in this window itself: only
   *  an already-open folder answers "focused"; never a new window. */
  routeFolderInPlace: (dir: string) =>
    invoke<{ action: "here" } | { action: "focused"; label: string }>("route_folder_in_place", { dir }),
  routeFolder: (dir: string, newWindow = false, onHost = false) =>
    invoke<FolderRoute>("route_folder", { dir, newWindow, onHost }),
  /** #66: for each recent spec, the number of the window that has it open. */
  windowNumbersFor: (specs: string[]) =>
    invoke<Array<number | null>>("window_numbers_for", { specs }),
  /** The folder this (new) window was created to open, once. */
  windowTakeOpen: () => invoke<string | null>("window_take_open"),
  /** Record this window's remote folder after a connect; the label of the
   *  window that already has it (now focused), or null. */
  /** Window lifecycle (#65). */
  windowNew: () => invoke<void>("window_new"),
  /** #127: what Close Folder would stop in this window (quit-status shape). */
  windowCloseStatus: () => invoke<QuitStatus>("window_close_status"),
  /** #127: tear down this window's folder (terminals, tmux, MCP, restore). */
  windowCloseFolder: () => invoke<string[]>("window_close_folder"),
  windowClose: () => invoke<void>("window_close"),
  windowTakeMenu: () => invoke<string | null>("window_take_menu"),
  /** Running non-tmux terminals in every window (what a quit stops). */
  quitStatus: () => invoke<QuitStatus>("quit_status"),
  /** Every other window resolves unsaved tabs and saves; false = cancelled. */
  quitPrepareOthers: () => invoke<boolean>("quit_prepare_others"),
  /** #88: take the app's one quit flow for this window; false = one is
   *  already running (a second ⌘Q, or the same one via another path). */
  quitBegin: () => invoke<boolean>("quit_begin"),
  /** #88: this window's quit flow was cancelled or failed. */
  quitEnd: () => invoke<void>("quit_end"),
  quitPrepareReply: (id: number, ok: boolean) =>
    invoke<void>("quit_prepare_reply", { id, ok }),
  windowSetRemoteFolder: () =>
    invoke<string | null>("window_set_remote_folder"),
  /**
   * Read a text file. With `folderOnly`, the backend refuses a path outside
   * this window's folder (a window without a folder refuses every path).
   * Used for paths that come from a document link, terminal output or an
   * agent; paths the user picks (dialogs, the explorer, session restore)
   * leave it off.
   */
  readFile: (path: string, folderOnly = false) =>
    invoke<string>("read_file", { path, folderOnly }),
  writeFile: (path: string, content: string) =>
    invoke<void>("write_file", { path, content }),
  isDirectory: (path: string) => invoke<boolean>("is_directory", { path }),
  /** Store base64 image data beside the markdown document `docPath`, named
   *  after `name`; returns the new file's name. Never replaces a file. */
  saveImage: (docPath: string, name: string, data: string) =>
    invoke<string>("save_image", { docPath, name, data }),
  /** What the system clipboard holds for a paste whose event carried no
   *  data: its text when it offers any, else its image as base64 (PNG, JPEG,
   *  GIF or WebP), else null. Linux only (WebKitGTK gives an image paste no
   *  data); elsewhere always null. */
  readClipboardPaste: () =>
    invoke<{ kind: "image" | "text"; data: string } | null>("read_clipboard_paste"),
  /** Copy the image file `source` beside `docPath` (or keep it when it is
   *  already there); returns the file name to link. */
  importImage: (docPath: string, source: string) =>
    invoke<string>("import_image", { docPath, source }),
  /** Append a crash-log entry; the backend picks the platform log dir. */
  appendCrashLog: (entry: string) =>
    invoke<void>("append_crash_log", { entry }),
  copyText: (text: string) => invoke<void>("copy_text", { text }),
  /** Open the platform print dialog for this window (Export PDF).
   *  `pdfPath` is the file the dialog suggests: an absolute path, or a bare
   *  name the core puts in the user's Documents (or home) folder. */
  printWebview: (pdfPath: string) => invoke<void>("print_webview", { pdfPath }),
  /** #130: the system clipboard via the core (WebKitGTK can't read it). */
  readClipboardText: () => invoke<string>("read_clipboard_text"),
  copyFile: (path: string) => invoke<void>("copy_file", { path }),
  deletePath: (path: string) => invoke<"trashed" | "deleted">("delete_path", { path }),
  /** Explorer New File / New Folder; never replaces. Returns the new path. */
  createEntry: (parent: string, name: string, isDir: boolean) =>
    invoke<string>("create_entry", { parent, name, isDir }),
  /** Show a local item selected in Finder / File Explorer / file manager. */
  revealPath: (path: string) => invoke<void>("reveal_path", { path }),
  listDirectory: (path: string, includeHidden = false) =>
    invoke<FileEntry[]>("list_directory", { path, includeHidden }),
  /** Every file under `root` (root-relative, `/`-separated) for Quick open.
   *  Local walk or one remote `find`; capped and cached in the backend. */
  listWorkspaceFiles: (root: string, includeHidden = false) =>
    invoke<{ files: string[]; truncated: boolean }>("list_workspace_files", {
      root,
      includeHidden,
    }),
  /** Like listWorkspaceFiles, and `onBatch` gets new paths (unsorted) while
   *  a local walk runs: the first folder level right away, then more. A
   *  cached or remote listing sends no batches. Resolves to the full list. */
  listWorkspaceFilesStream: (
    root: string,
    includeHidden: boolean,
    onBatch: (files: string[]) => void,
  ) =>
    invoke<{ files: string[]; truncated: boolean }>("list_workspace_files_stream", {
      root,
      includeHidden,
      onBatch: new Channel<string[]>(onBatch),
    }),
  loadConfig: () => invoke<AppConfig>("load_config"),
  saveConfig: (config: AppConfig) => invoke<void>("save_config", { config }),
  rememberRecentFolder: (entry: string, drop: string[]) =>
    invoke<string[]>("remember_recent_folder", { entry, drop }),
  loadUserRun: () => invoke<UserRunView>("load_user_run"),
  saveUserRun: (file: UserRunFile) => invoke<UserRunView>("save_user_run", { file }),
  userRunPath: () => invoke<string>("user_run_path"),
  runUserCommand: (name: string) => invoke<RunOutcome>("run_user_command", { name }),
  runSaveHooks: (savedPath: string) => invoke<RunOutcome[]>("run_save_hooks", { savedPath }),
  getPendingFiles: () => invoke<string[]>("get_pending_files"),
  quit: () => invoke<void>("quit"),
  setHtmlPreview: (html: string) => invoke<void>("set_html_preview", { html }),
  setHtmlJsChecked: (checked: boolean) =>
    invoke<void>("set_html_js_checked", { checked }),
  /** Native app menu under the brand icon; x/y are window-logical CSS px. */
  showAppMenu: (x: number, y: number) =>
    invoke<void>("show_app_menu", { x, y }),
  /** Open an http(s)/mailto URL in the system default handler (browser). */
  openExternal: (url: string) => invoke<void>("open_external", { url }),
  /** Get app version and OS for Send Feedback URL prefilling. */
  getAppInfo: () => invoke<[string, string]>("get_app_info"),
  /** Grant the asset protocol each local preview image (one flag per path).
   *  `baseDir` is the previewed document's directory. */
  allowPreviewAssets: (paths: string[], baseDir: string | null) =>
    invoke<boolean[]>("allow_preview_assets", { paths, baseDir }),
  /** Raw bytes of an image on the SSH host `host` (must be the active one). */
  remoteReadImage: (host: string, path: string) =>
    invoke<ArrayBuffer>("remote_read_image", { host, path }),

  // Agent cockpit: embedded terminals + file watching.
  // Each terminal is keyed by a frontend-generated id so several can run at once.
  /** Returns "tmux" (persistent session) or "shell" (plain fallback).
   *  `onOutput` receives this pane's pty output in order, over a Channel owned
   *  by this call (no other pane or window can receive it). Ack the bytes with
   *  `terminalAck` once xterm has parsed them (flow control). */
  terminalStart: (
    id: string,
    cwd: string | null,
    cols: number,
    rows: number,
    session: string | null,
    launch: string | null = null,
    onOutput: (bytes: Uint8Array) => void = () => {},
  ) => {
    const output = new Channel<PtyOutput>((msg) => onOutput(ptyBytes(msg)));
    return invoke<string>("terminal_start", { id, cwd, cols, rows, session, launch, output });
  },
  /** xterm has parsed `bytes` more bytes of terminal `id`'s output. */
  terminalAck: (id: string, bytes: number) =>
    invoke<void>("terminal_ack", { id, bytes }),
  tmuxSessions: (prefix: string) =>
    invoke<string[]>("tmux_sessions", { prefix }),
  /** Type text into a tmux session (no Enter) via tmux's own input cycle, so
   *  it can't race tmux's startup redraw and appear duplicated. */
  tmuxSendKeys: (session: string, text: string) =>
    invoke<void>("tmux_send_keys", { session, text }),
  /** One mouse-wheel step on a tmux pane: >0 up, <0 down (tmux history /
   *  the screen app), 0 leaves copy mode. Never types at a shell prompt. */
  tmuxWheel: (session: string, lines: number) =>
    invoke<void>("tmux_wheel", { session, lines }),
  /** Have tmux draw an existing session again on its attached clients. */
  tmuxRedrawSession: (session: string) =>
    invoke<void>("tmux_redraw_session", { session }),
  tmuxKillSession: (session: string) =>
    invoke<void>("tmux_kill_session", { session }),
  /** The local tmux sessions this window started, stopped on this machine
   *  (a window that just switched to a remote folder). */
  tmuxRemoteBusy: (sessions: string[]) => invoke<string[]>("tmux_remote_busy", { sessions }),
  tmuxKillLocalWindowSessions: () =>
    invoke<string[]>("tmux_kill_local_window_sessions"),
  /** Rename this computer's tmux sessions `from…` to `to…` (windows with no
   *  folder hand theirs on). Returns the new names. */
  tmuxMoveSessions: (from: string, to: string) =>
    invoke<string[]>("tmux_move_sessions", { from, to }),
  /** This window left sessions under the shared no-folder prefix: tell the
   *  open no-folder window focused last (if any) to take them. */
  tmuxSessionsHandedOn: () => invoke<boolean>("tmux_sessions_handed_on"),
  terminalWrite: (id: string, data: string) =>
    invoke<void>("terminal_write", { id, data }),
  terminalResize: (id: string, cols: number, rows: number) =>
    invoke<void>("terminal_resize", { id, cols, rows }),
  terminalClose: (id: string) => invoke<void>("terminal_close", { id }),
  terminalNotify: (paneId: string, title: string, message: string) =>
    invoke<void>("terminal_notify", { paneId, title, message }),
  /** tmux sessions this window started, from the core (#108). */
  tmuxWindowSessions: () => invoke<string[]>("tmux_window_sessions"),
  /** #43: what runs in the pane besides its idle shell (null = idle / unknown). */
  terminalBusy: (id: string) => invoke<string | null>("terminal_busy", { id }),
  shellName: () => invoke<string>("shell_name"),
  /** Which shell syntax a chip's launch line needs right now. */
  launchShell: () => invoke<LaunchShell>("terminal_launch_shell"),
  // Pin the inotify/FSEvents root: tab-switch into a subdir must not
  // restart the watcher (that burst flashes the active file on Linux).
  watchStart: async (root: string) => {
    if (watchRoot && (watchRoot === root || isUnderRoot(root, watchRoot)))
      return;
    await invoke<void>("watch_start", { root });
    watchRoot = root;
  },
  watchStop: async () => {
    watchRoot = null;
    await invoke<void>("watch_stop");
  },
  gitStatus: (root: string) => invoke<GitStatus>("git_status", { root }),
  /** Text search under `root` (literal or regex; local walk or remote grep). */
  searchInFiles: (
    root: string,
    query: string,
    caseSensitive = false,
    includeHidden = false,
    useRegex = false,
  ) =>
    invoke<SearchResults>("search_in_files", {
      root,
      query,
      caseSensitive,
      includeHidden,
      useRegex,
    }),
  /** Every hit of `query` under `root`, per file, for the replace preview
   *  (local folders only). */
  /** `unsaved`: tabs open with unsaved changes; they come back as skipped. */
  replacePreview: (
    root: string,
    query: string,
    includeHidden = false,
    useRegex = false,
    unsaved: UnsavedBuffer[] = [],
  ) =>
    invoke<ReplacePreview>("replace_preview", {
      root,
      query,
      caseSensitive: false,
      includeHidden,
      useRegex,
      unsaved,
    }),
  /** Replace the previewed hits in `edits` with `replacement` (capture
   *  groups in regex mode, see replace-plan.ts parseReplacement; plain text
   *  otherwise). Query and options must be the preview's. */
  replaceApply: (
    root: string,
    query: string,
    replacement: string,
    edits: ReplaceFileEdit[],
    includeHidden = false,
    useRegex = false,
  ) =>
    invoke<ReplaceApplyResult>("replace_apply", {
      root,
      query,
      replacement,
      edits,
      caseSensitive: false,
      includeHidden,
      useRegex,
    }),
  /** Put back the files of the last replace (`batchId` from its result). */
  replaceUndo: (batchId: number) => invoke<ReplaceFileOutcome[]>("replace_undo", { batchId }),
  /** Branch + ahead/behind its upstream (status bar). */
  gitBranchStatus: (root: string) =>
    invoke<GitBranchStatus>("git_branch_status", { root }),
  /** #122: commit `paths` (repo-relative; null = every change). Rejects
   *  with a `GitActionError`. */
  gitCommit: (root: string, message: string, paths: string[] | null, confirmed = false) =>
    invoke<GitActionResult>("git_commit", { root, message, paths, confirmed }),
  /** #122: pull the current branch from its upstream (user's own git). */
  gitPull: (root: string, confirmed = false) =>
    invoke<GitActionResult>("git_pull", { root, confirmed }),
  /** #122: push the current branch to its upstream; never forced. */
  gitPush: (root: string, confirmed = false) =>
    invoke<GitActionResult>("git_push", { root, confirmed }),
  /** #175: quiet background fetch of the upstream remote (local repos
   *  only; never prompts). "busy": this window already has one running.
   *  "skipped": the repo config has keys that can execute commands. */
  gitFetch: (root: string) => invoke<"fetched" | "busy" | "skipped">("git_fetch", { root }),
  /** #172: what Discard would do to each path (fresh status). */
  gitDiscardPreview: (root: string, paths: string[]) =>
    invoke<DiscardItem[]>("git_discard_preview", { root, paths }),
  /** #172: discard the changes of `paths` (revert to HEAD; files with no
   *  committed version go to the OS trash). Rejects with a GitActionError. */
  gitDiscard: (root: string, items: DiscardRequest[], confirmed = false) =>
    invoke<DiscardResult>("git_discard", { root, items, confirmed }),
  /** Accept ours or theirs for one unmerged file and mark it resolved. */
  gitAcceptConflict: (root: string, path: string, side: 'ours' | 'theirs', confirmed = false) =>
    invoke<AcceptConflictResult>("git_accept_conflict", { root, path, side, confirmed }),
  gitDiffFile: (root: string, path: string, untracked: boolean) =>
    invoke<string>("git_diff_file", { root, path, untracked }),
  gitFileLayers: (
    root: string,
    path: string,
    untracked: boolean,
    old_path?: string | null,
  ) =>
    invoke<FileLayers>("git_file_layers", {
      root,
      path,
      untracked,
      oldPath: old_path ?? null,
    }),
  gitStageHunk: (
    root: string,
    path: string,
    untracked: boolean,
    old_path: string | null | undefined,
    side: StageSide,
    hunk_header: string | null,
    fingerprint: string,
  ) =>
    invoke<void>("git_stage_hunk", {
      root,
      path,
      untracked,
      oldPath: old_path ?? null,
      side,
      hunkHeader: hunk_header,
      fingerprint,
    }),
  /** Per changed file: +adds / −dels and a fingerprint of the change
   *  (review.rs). Paths are repo-relative to `root` (the repo top level). */
  gitChangeStats: (
    root: string,
    changes: Pick<GitChange, "path" | "status">[],
  ) =>
    invoke<ChangeStat[]>("git_change_stats", {
      root,
      changes: changes.map((c) => ({ path: c.path, status: c.status })),
    }),
  /** Reviewed marks (path → fingerprint) of one workspace ("origin\nroot"). */
  reviewStateLoad: (workspace: string) =>
    invoke<Record<string, string>>("review_state_load", { workspace }),
  reviewStateSave: (workspace: string, entries: Record<string, string>) =>
    invoke<void>("review_state_save", { workspace, entries }),
  // Agent context bridge: publish editor state for agents to read; detect
  // installed agent CLIs for the terminal's launch buttons.
  agentContextUpdate: (
    root: string,
    contextJson: string,
    buffers: ShadowBuffer[],
  ) => invoke<string>("agent_context_update", { root, contextJson, buffers }),
  agentContextClear: (root: string) =>
    invoke<void>("agent_context_clear", { root }),
  detectAgents: () => invoke<AgentCli[]>("detect_agents"),
  // In-app MCP server (agent context v2): push editor state; answer edit /
  // open round trips; get the endpoint URL agents are pointed at.
  mcpPublish: (snapshot: McpSnapshot) =>
    invoke<void>("mcp_publish", { snapshot }),
  mcpReply: (reply: { id: number; ok: boolean; message: string }) =>
    invoke<void>("mcp_reply", { reply }),
  /** How an agent should start our stdio MCP server (this binary), or null
   *  when the server is not running. */
  mcpShimCommand: () => invoke<ShimCommand | null>("mcp_shim_command"),
  /** Whether the in-app MCP server is serving (status bar "Agent tools"). */
  mcpServerRunning: () => invoke<boolean>("mcp_server_running"),
  /** Register / remove SparkDown in an agent's own MCP config, via its CLI. */
  mcpInstallAgent: (bin: string) =>
    invoke<string>("mcp_install_agent", { bin }),
  mcpUninstallAgent: (bin: string) =>
    invoke<string>("mcp_uninstall_agent", { bin }),
  mcpAgentInstalled: (bin: string) =>
    invoke<boolean>("mcp_agent_installed", { bin }),
  /** #32: installed, and whether the entry points at a missing / other SparkDown. */
  mcpAgentStatus: (bin: string) =>
    invoke<AgentMcpStatus>("mcp_agent_status", { bin }),
  // Remote sessions v1 (#36): SSH config hosts + one workspace at a time.
  sshConfigHosts: () => invoke<SshHost[]>("ssh_config_hosts"),
  // First connect to an unknown host (#24): scan its keys for the user to
  // confirm, then append exactly the scanned lines to known_hosts.
  remoteHostkeyScan: (host: string) =>
    invoke<HostKeyScan>("remote_hostkey_scan", { host }),
  remoteHostkeyTrust: (scanId: string) =>
    invoke<void>("remote_hostkey_trust", { scanId }),
  remoteHostkeyForget: (scanId: string) =>
    invoke<void>("remote_hostkey_forget", { scanId }),
  // Both stop the backend watcher (watch_stop in remote/mod.rs), so drop the
  // watchStart pin too — else reopening the same root never restarts it.
  /** #27: the in-app key passphrase prompt's answer (null = cancelled). */
  askpassAnswer: (id: number, passphrase: string | null) =>
    invoke<void>("askpass_answer", { id, passphrase }),
  remoteConnect: (host: string, path: string) =>
    invoke<RemoteSession>("remote_connect", { host, path }).finally(() => {
      watchRoot = null;
    }),
  remoteDisconnect: () =>
    invoke<void>("remote_disconnect").finally(() => {
      watchRoot = null;
    }),
  remoteSession: () => invoke<RemoteSession | null>("remote_session"),
  /** `mkdir -p` on the remote host (absolute path; the backend validates it). */
  remoteCreateDir: (path: string) =>
    invoke<void>("remote_create_dir", { path }),
};

/** One open tab as seen by the MCP server. `content` is the live editor
 *  text (unsaved included). */
interface McpTab {
  path: string | null;
  title: string;
  dirty: boolean;
  content: string | null;
}

/** Editor state pushed to the in-app MCP server (mcp.rs). */
/** remote_hostkey_scan result (remote/hostkey.rs). */
export interface HostKeyScan {
  scan_id: string;
  /** `host` or `[host]:port`, as written to known_hosts. */
  known_hosts_name: string;
  keys: { key_type: string; fingerprint: string }[];
  known_hosts_file: string;
  hashed: boolean;
}

export interface McpSnapshot {
  workspace_root: string | null;
  active_path: string | null;
  active_title: string | null;
  cursor_line: number | null;
  selection: string | null;
  tabs: McpTab[];
  enabled: boolean;
  updated_at: string;
}

/** Live mirror of one unsaved editor buffer, for the agent context dir. */
export interface ShadowBuffer {
  name: string;
  content: string;
}

/** The command an agent runs to start SparkDown's stdio MCP server. */
export interface ShimCommand {
  program: string;
  args: string[];
  /** Local Windows only: a Claude Code `--mcp-config` file with the same
   *  server (a path is safe to pass in PowerShell; inline JSON is not). */
  configFile?: string;
}

/** Shell syntax an agent chip's launch line must use (see
 *  `terminal_launch_shell`): PowerShell for a local terminal on Windows,
 *  POSIX for macOS / Linux and for any remote SSH host. */
export type LaunchShell = "posix" | "powershell";

/** A known agent CLI and whether it was found on PATH. */
export interface AgentCli {
  id: string;
  label: string;
  bin: string;
  found: boolean;
}

/** A changed path in the git working tree (Changes view). */
export interface GitChange {
  path: string;
  status: "modified" | "added" | "deleted" | "renamed" | "untracked" | "conflicted";
  /** Unmerged case, only when status is "conflicted". */
  conflict?: string;
  staged: boolean;
  /** Worktree differs from the index, or the path is untracked. Omitted in
   *  older payloads: treat as the inverse of `staged`. */
  unstaged?: boolean;
  /** Previous path of a rename or copy, when git reported one. */
  old_path?: string | null;
  /** A folder, not a file: an untracked nested git repo (`?? proj/`).
   *  Shown as a folder row, never opened as a tab (#47). */
  is_dir?: boolean;
}

/** Staged (index vs HEAD) and unstaged (worktree vs index) diffs for one path. */
export interface FileLayers {
  path: string;
  staged: string;
  unstaged: string;
  staged_fp: string;
  unstaged_fp: string;
  binary_staged: boolean;
  binary_unstaged: boolean;
}

export type StageSide = "staged" | "unstaged";

/** Mirror of `GitErrorKind` in src-tauri/src/git_write.rs. */
type GitErrorKind =
  | "empty_message"
  | "nothing_to_commit"
  | "not_a_repo"
  | "detached"
  | "no_upstream"
  | "auth"
  | "network"
  | "conflict"
  | "merge_conflict"
  | "rebase_conflict"
  | "local_changes"
  | "diverged"
  | "rejected"
  | "identity"
  | "signing"
  | "hook"
  | "unsupported"
  | "timeout"
  | "repo_config"
  | "other";

/** A failed commit / pull / push (git_write.rs `GitActionError`). */
export interface GitActionError {
  kind: GitErrorKind;
  message: string;
  detail: string;
  /** Repo-relative files the error is about (conflicted files, #174). */
  files?: string[];
}

export interface RepoCommandKey {
  key: string;
  value: string;
  /** A network setting (proxy, certificates, request headers), not a command. */
  network: boolean;
}

export interface RepoCommandConfirm {
  keys: RepoCommandKey[];
  fingerprint: string;
}

export interface GitActionResult {
  /** git's first output line. */
  summary: string;
  /** git's full output (stdout then stderr), for the Git output tab. */
  output: string;
  /** Pull / push: commits that moved; null when unknown or for commit. */
  commits: number | null;
  /** Pull / push: the upstream, such as `origin/main`. */
  target: string | null;
  /** When set, the action has not run: the frontend should ask first. */
  needs_confirmation?: RepoCommandConfirm;
}

/** One row of the Discard confirmation (git_write.rs `DiscardItem`). */
export interface DiscardItem {
  path: string;
  action: "revert" | "delete";
  detail: string;
  /** A staged rename's source, restored together with `path`. */
  source?: string;
  staged: boolean;
  partially_staged: boolean;
  untracked: boolean;
  /** Opaque token for exactly what was previewed (status, index, bytes on
   *  disk). Sent back unchanged; the core refuses a row that differs. */
  fingerprint: string;
}

/** One confirmed row sent back to git_discard (git_write.rs
 *  `DiscardRequest`): a path whose fresh plan differs is refused. */
export type DiscardRequest = Pick<DiscardItem, "path" | "action" | "source" | "fingerprint">;

/** git_write.rs `DiscardResult`. */
export interface DiscardResult {
  discarded: string[];
  /** Among `discarded`: moved to the OS trash. */
  trashed: string[];
  failed: { path: string; message: string }[];
  output: string;
  /** When set, nothing ran: the frontend should ask first (see GitActionResult). */
  needs_confirmation?: RepoCommandConfirm;
}

/** Mirror of `GitBranchStatus` in src-tauri/src/git.rs. */
export interface GitBranchStatus {
  /** Branch name; a short commit id when detached; null outside a repo or
   *  before the first commit. */
  branch: string | null;
  detached: boolean;
  has_upstream: boolean;
  ahead: number;
  behind: number;
}

/** Line counts + change fingerprint for one changed path (review.rs). */
export interface ChangeStat {
  path: string;
  /** null when unknown or binary. */
  adds: number | null;
  dels: number | null;
  binary: boolean;
  fingerprint: string;
}

export interface GitStatus {
  is_repo: boolean;
  branch: string | null;
  /** Absolute path of the repo's top-level directory. Change paths are
   *  relative to this (not to the queried root, which may be a subdir). */
  top_level: string | null;
  changes: GitChange[];
  /** When unmerged paths are present: "merge", "rebase", or "other". */
  conflict_op?: string | null;
}

/** Outcome of Accept ours / Accept theirs for one unmerged file. */
export interface AcceptConflictResult {
  path: string;
  side: string;
  operation: string;
  deleted: boolean;
  trashed: boolean;
  needs_confirmation?: RepoCommandConfirm;
  output: string;
}

/** One matching line from `search_in_files` (search.rs). Columns and the
 *  match range are counted in characters; `line` / `column` are 1-based. */
export interface SearchMatch {
  path: string;
  line: number;
  column: number;
  preview: string;
  match_start: number;
  match_end: number;
}

export interface SearchResults {
  matches: SearchMatch[];
  /** The backend stopped at a limit (results or files scanned). */
  truncated: boolean;
}

/** One hit in the replace preview (search/replace.rs). `start` / `end`
 *  are byte offsets in the file; the preview range is in characters. */
export interface ReplaceHit {
  start: number;
  end: number;
  line: number;
  column: number;
  preview: string;
  match_start: number;
  match_end: number;
  /** Regex mode: each capture group's text (0 = the hit, null = the group
   *  took no part). Empty for a literal query. */
  groups: (string | null)[];
}

export interface ReplacePreview {
  files: { path: string; fingerprint: string; hits: ReplaceHit[] }[];
  /** Files with hits that replace leaves alone (not UTF-8, or open with
   *  unsaved changes). */
  skipped: { path: string; reason: string }[];
  truncated: boolean;
  /** Regex mode: the query's capture groups, and each named one's number. */
  group_count: number;
  group_names: [string, number][];
}

/** A tab open with unsaved changes, for the replace preview. */
export interface UnsavedBuffer {
  path: string;
  text: string;
}

export interface ReplaceFileEdit {
  path: string;
  fingerprint: string;
  ranges: [number, number][];
}

export interface ReplaceFileOutcome {
  path: string;
  /** done: written (or put back, for undo); changed: the file changed on
   *  disk meanwhile and was left alone; failed: not written. */
  status: 'done' | 'changed' | 'failed';
  count: number;
  message: string | null;
}

export interface ReplaceApplyResult {
  batch_id: number | null;
  files: ReplaceFileOutcome[];
}

/** One filesystem change from the watcher (`watcher://changes` event).
 *  The debouncer reports coarse "something changed at this path"; the
 *  frontend re-reads and diffs content to decide how to react. */
export interface FsChange {
  path: string;
  kind: string;
  /** A content write to a `.gitignore`d file: only open tabs react. */
  ignored?: boolean;
}

/** A concrete Host alias from ~/.ssh/config (wildcards omitted). */
export interface SshHost {
  alias: string;
  hostname: string | null;
  user: string | null;
  port: number | null;
  identity_file: string | null;
  password_only: boolean;
}

/** The single active remote workspace (v1). */
export interface RemoteSession {
  host: string;
  path: string;
  /** Remote $HOME (physical path); the agent context bridge lives under it. */
  home: string;
}
