import { getCurrentWindow } from "@tauri-apps/api/window";
import { ask } from "@tauri-apps/plugin-dialog";
import { api, type QuitStatus } from "../api";
import type { AppContext } from "./context";

/** What the quit flow needs from the App. */
export interface LifecycleDeps {
  /** Prompt for every dirty tab; false = cancelled or a save failed. */
  resolveUnsavedChanges(): Promise<boolean>;
  persistConfig(): Promise<void>;
  clearAgentContext(): Promise<void>;
  /** Unsubscribe all Tauri event listeners. */
  destroy(): void;
  /** This window shows a folder (Close Folder is a no-op otherwise). */
  hasFolder?(): boolean;
  /** Stop every config save from now on (Close Folder, #127). */
  suspendSaves?(): void;
  /** Reload the webview into the empty state. */
  reload?(): void;
  /** Closing this window: a window with no folder hands its tmux sessions
   *  on to the next one. */
  releaseSessions?(): Promise<void>;
}

/** Window close / quit: hide to the dock, or resolve unsaved work and exit. */
export class LifecycleController {
  private quitting = false;
  private quitInFlight = false;
  private closingFolder = false;

  constructor(
    private readonly ctx: AppContext,
    private readonly deps: LifecycleDeps,
  ) {}

  /**
   * Window lifecycle guard. Rust forwards two events:
   *
   * - `close-requested` (red-X): on macOS we hide the window to the dock (Office
   *   model). But a hidden window's later dock-Quit fires an unpreventable
   *   RunEvent::Exit — so we MUST resolve unsaved changes *before* hiding,
   *   ensuring nothing can be lost once the window is in the dock. Rust does
   *   the actual hide() only after we report back that it's safe.
   * - `exit-requested` (Cmd+Q / dock Quit on a visible window): resolve unsaved
   *   changes, then exit.
   */
  registerCloseGuard(): void {
    this.ctx.listenTauri<{ mode?: "hide" | "close" } | null>(
      "close-requested",
      (e) => {
        if (e.payload?.mode === "close") void this.closeThisWindow();
        else void this.handleCloseToTray();
      },
    );
    this.ctx.listenTauri("exit-requested", () => void this.requestQuit());
    // Another window is quitting the app (#65): resolve ours, then answer.
    this.ctx.listenTauri<{ id: number }>(
      "quit-prepare",
      (e) => void this.prepareForOtherQuit(e.payload.id),
    );
  }

  /** Close only this window (others stay open): resolve its unsaved tabs
   *  and its running terminals, save its session, then let the core close it. */
  private async closeThisWindow(): Promise<void> {
    if (this.quitting) return;
    if (!(await this.deps.resolveUnsavedChanges())) return;
    await this.deps.persistConfig();
    this.quitting = true;
    await this.deps.releaseSessions?.().catch(() => undefined);
    this.deps.destroy();
    await this.deps.clearAgentContext();
    await api.windowClose();
  }

  private async prepareForOtherQuit(id: number): Promise<void> {
    let ok = false;
    try {
      ok = await this.deps.resolveUnsavedChanges();
      if (ok) {
        await this.deps.persistConfig();
        await this.deps.clearAgentContext();
      }
    } finally {
      await api.quitPrepareReply(id, ok).catch(() => {});
    }
  }

  /** One confirm for every running terminal a quit would stop, across all
   *  windows, also listing the windows with unsaved changes (#68): one
   *  prompt shows everything the quit touches. True = go ahead (the save
   *  prompts for unsaved files follow). */
  private async confirmBusyTerminals(): Promise<boolean> {
    const status = await quitStatusOrUnchecked(api.quitStatus());
    const text = quitConfirmText(status);
    if (!text) return true;
    try {
      return await ask(text, {
        title: "Quit SparkDown",
        kind: "warning",
        okLabel: "Quit",
        cancelLabel: "Cancel",
      });
    } catch {
      return false;
    }
  }

  /**
   * Red-X (macOS): hide to the dock, no prompt. Unsaved work stays live in the
   * hidden window, and a later Quit is still caught by the native
   * applicationShouldTerminate: hook (macos_quit.rs) which runs the save
   * prompt — so nothing can be lost without asking.
   */
  private async handleCloseToTray(): Promise<void> {
    await this.deps.persistConfig();
    await getCurrentWindow().hide();
  }

  /** Cmd+Q / dock Quit: prompt to save, then exit. A cancel aborts the
   *  quit and keeps every window open.
   *
   *  #88: one flow for the whole app. The core's quit gate admits a single
   *  owner (a second ⌘Q, or the same ⌘Q arriving via both native paths, is
   *  dropped), only the asked window answers `quit-prepare`, and the core
   *  refuses to exit until every window agreed. Any failure counts as
   *  Cancel: when in doubt, keep the work. */
  async requestQuit(): Promise<void> {
    if (this.quitting || this.quitInFlight) return;
    this.quitInFlight = true;
    let exiting = false;
    try {
      if (!(await api.quitBegin().catch(() => false))) return;
      if (!(await this.confirmBusyTerminals())) return;
      if (!(await this.deps.resolveUnsavedChanges())) return; // cancelled / save failed
      // Every other window resolves its own unsaved tabs, in turn (#65).
      if (!(await api.quitPrepareOthers().catch(() => false))) return;
      exiting = true;
      await this.exitNow();
    } catch {
      exiting = false;
    } finally {
      this.quitInFlight = false;
      if (!exiting) {
        this.quitting = false;
        await api.quitEnd().catch(() => {});
      }
    }
  }

  /**
   * File > Close Folder (#127): the same checks as closing the window, with
   * Cancel: running terminals (this window only; tmux ones are stopped, not
   * kept), then each unsaved tab. Then the core tears the folder down
   * (terminals and tmux sessions, MCP route, watcher, remote session,
   * session restore, registry) and this webview reloads into the empty
   * Ctrl/⌘+Shift+N state. A reload on purpose: the core already forgot
   * everything a reload could re-attach (#108), and nothing in this
   * webview's memory survives it. True = the folder was closed.
   */
  async closeFolder(): Promise<boolean> {
    if (this.quitting || this.closingFolder || this.quitInFlight) return false;
    if (this.deps.hasFolder && !this.deps.hasFolder()) return false;
    this.closingFolder = true;
    try {
      const status = await quitStatusOrUnchecked(api.windowCloseStatus());
      const text = closeFolderConfirmText(status);
      if (text) {
        let go = false;
        try {
          go = await ask(text, {
            title: "Close Folder",
            kind: "warning",
            okLabel: "Close Folder",
            cancelLabel: "Cancel",
          });
        } catch {
          go = false;
        }
        if (!go) return false;
      }
      if (!(await this.deps.resolveUnsavedChanges())) return false;
      // Shared preferences (recents, layouts) are kept; the core drops the
      // window's own section right after.
      await this.deps.persistConfig();
      this.quitting = true;
      this.deps.suspendSaves?.();
      this.deps.destroy();
      try {
        await this.deps.clearAgentContext();
        await api.windowCloseFolder();
      } finally {
        // Listeners are gone either way: start this window over.
        this.deps.reload?.();
      }
      return true;
    } catch {
      return false;
    } finally {
      this.closingFolder = false;
    }
  }

  /** Update relaunch (updater.ts): the same unsaved-changes prompt as Quit.
   *  false = cancelled, a save failed, or a quit is already under way. */
  async resolveBeforeRestart(): Promise<boolean> {
    if (this.quitting) return false;
    return this.deps.resolveUnsavedChanges();
  }

  /** Flush config and terminate. Sets `quitting` so the close guard is a no-op. */
  private async exitNow(): Promise<void> {
    await this.prepareExit();
    await api.quit();
  }

  /** Everything exitNow does before the process ends. Also run just before
   *  an update relaunch. */
  async prepareExit(): Promise<void> {
    this.quitting = true;
    // The user already said Quit: from here on nothing may turn it into a
    // silent no-op. Each step is best effort and bounded; the core flushes
    // the session and removes the context dirs at exit anyway.
    try {
      this.deps.destroy();
    } catch {
      // listeners half torn down: the process is ending
    }
    await bestEffort(() => this.deps.persistConfig());
    await bestEffort(() => this.deps.clearAgentContext());
  }
}

/** How long one best-effort step of the exit may take (ms). */
export const EXIT_STEP_TIMEOUT_MS = 3_000;

/** Run an exit step; a failure or a step that never settles is skipped. */
async function bestEffort(step: () => Promise<void>, ms = EXIT_STEP_TIMEOUT_MS): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([
      step(),
      new Promise<void>((resolve) => {
        timer = setTimeout(resolve, ms);
      }),
    ]);
  } catch {
    // skipped: see prepareExit
  } finally {
    clearTimeout(timer);
  }
}

/** The quit confirm's text, or null when no terminal is running (unsaved
 *  files alone get the usual save prompts). */
/** How long the quit waits for the job check before it asks anyway (#99). */
const QUIT_STATUS_TIMEOUT_MS = 10_000;

/** The quit status, or, if the check fails or takes too long, a status that
 *  still makes the quit ask (#99): never read a failed check as "nothing
 *  running". */
export async function quitStatusOrUnchecked(
  p: Promise<QuitStatus>,
  ms = QUIT_STATUS_TIMEOUT_MS,
): Promise<QuitStatus> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error(`no answer within ${Math.round(ms / 1000)} s`)),
      ms,
    );
  });
  try {
    return await Promise.race([p, timeout]);
  } catch (e) {
    const why = e instanceof Error ? e.message : String(e);
    return {
      busy: [{ window: "every window", command: "", unchecked: why }],
      unsaved: [],
    };
  } finally {
    clearTimeout(timer);
  }
}

/** The Close Folder confirm's text, or null when no terminal of this
 *  window is running (unsaved tabs get the usual save prompts). Unlike a
 *  quit, tmux sessions do not keep running: Close Folder stops them. */
export function closeFolderConfirmText(status: QuitStatus): string | null {
  const all = status.busy;
  if (all.length === 0) return null;
  const busy = all.filter((b) => !b.unchecked);
  const unchecked = all.filter((b) => b.unchecked);
  const parts: string[] = [];
  if (busy.length) {
    const lines = busy
      .slice(0, 8)
      .map((b) => `• ${b.command}`)
      .join("\n");
    const more = busy.length > 8 ? `\n…and ${busy.length - 8} more` : "";
    const n =
      busy.length === 1
        ? "A terminal in this folder is"
        : `${busy.length} terminals in this folder are`;
    parts.push(
      `${n} still running:\n\n${lines}${more}\n\nClosing the folder will stop ${busy.length === 1 ? "it" : "them"}, including tmux sessions.`,
    );
  }
  if (unchecked.length) {
    parts.push(
      `Couldn't check this folder's terminals for running programs (${unchecked[0].unchecked}). Closing the folder will stop them.`,
    );
  }
  const question = busy.length
    ? "Close the folder and stop them?"
    : "Close the folder anyway?";
  return `${parts.join("\n\n")}\n\n${question}`;
}

/** A window switching between a local and a remote folder closes its
 *  terminals (tmux sessions too): what to ask first, or null. `kind`
 *  'disconnect': the chip's Disconnect, which opens no other folder. */
export function originSwitchConfirmText(
  status: QuitStatus,
  kind: "open" | "disconnect" = "open",
): string | null {
  const all = status.busy;
  if (all.length === 0) return null;
  const busy = all.filter((b) => !b.unchecked);
  const unchecked = all.filter((b) => b.unchecked);
  const doing = kind === "disconnect" ? "Disconnecting" : "Opening the other folder";
  const parts: string[] = [];
  if (busy.length) {
    const lines = busy
      .slice(0, 8)
      .map((b) => `• ${b.command}`)
      .join("\n");
    const more = busy.length > 8 ? `\n…and ${busy.length - 8} more` : "";
    const n =
      busy.length === 1
        ? "A terminal in this window is"
        : `${busy.length} terminals in this window are`;
    parts.push(
      `${n} still running:\n\n${lines}${more}\n\n${doing} closes this window's terminals and stops ${busy.length === 1 ? "it" : "them"}, including tmux sessions.`,
    );
  }
  if (unchecked.length) {
    parts.push(
      `Couldn't check this window's terminals for running programs (${unchecked[0].unchecked}). ${doing} closes them.`,
    );
  }
  const verb = kind === "disconnect" ? "Disconnect" : "Open it";
  const question = busy.length ? `${verb} and stop them?` : `${verb} anyway?`;
  return `${parts.join("\n\n")}\n\n${question}`;
}

export function quitConfirmText(status: QuitStatus): string | null {
  const { busy: all, unsaved } = status;
  if (all.length === 0) return null;
  const busy = all.filter((b) => !b.unchecked);
  const unchecked = all.filter((b) => b.unchecked);
  const parts: string[] = [];
  if (busy.length) {
    const lines = busy
      .slice(0, 8)
      .map(
        (b) =>
          `• ${b.command} — ${b.window}${b.keeps_running ? " (keeps running in tmux)" : ""}`,
      )
      .join("\n");
    const more = busy.length > 8 ? `\n…and ${busy.length - 8} more` : "";
    const n =
      busy.length === 1 ? "A terminal is" : `${busy.length} terminals are`;
    parts.push(`${n} still running:\n\n${lines}${more}`);
  }
  if (unchecked.length) {
    const lines = unchecked
      .slice(0, 8)
      .map((b) => `• ${b.window} (${b.unchecked})`)
      .join("\n");
    const more =
      unchecked.length > 8 ? `\n…and ${unchecked.length - 8} more` : "";
    parts.push(
      `Couldn't check these terminals for running programs:\n${lines}${more}`,
    );
  }
  if (unsaved.length) {
    parts.push(
      `Unsaved changes (you will be asked to save them):\n${unsaved
        .slice(0, 8)
        .map((w) => `• ${w}`)
        .join("\n")}`,
    );
  }
  const stops = busy.some((b) => !b.keeps_running);
  const question = stops
    ? "Quit SparkDown and stop them?"
    : unchecked.length
      ? "Quit SparkDown anyway?"
      : "Quit SparkDown?";
  return `${parts.join("\n\n")}\n\n${question}`;
}
