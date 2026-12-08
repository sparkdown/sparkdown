import type { TerminalManager } from '../terminal';
import { api } from '../api';
import { LAYOUT } from '../constants';
import { attachResizeDrag } from '../resize-drag';
import { TypeAhead } from '../type-ahead';
import { terminalPathTarget } from '../terminal-links';
import { applyWorkspaceLayout, workspaceLayoutFromConfig } from '../workspace-layout';
import type { AppContext } from './context';
import type { TerminalLayout } from '../types/TerminalLayout';

/** What the cockpit needs from its siblings. */
export interface CockpitDeps {
  /** First terminal reveal arms the agent context bridge. */
  armAgentContext(): void;
  closePristineUntitled(): void;
  /** Drawer height to persist when the CSS variable is unset. */
  readonly defaultTerminalHeight: number;
}

/**
 * Agent cockpit: the embedded terminal drawer (lazy TerminalManager, height
 * handle, show/hide) and the terminals-only layout where the terminal fills
 * the center column.
 */
export class CockpitController {
  // Embedded terminal, lazy-loaded on first reveal.
  private terminals: TerminalManager | null = null;
  /** Single-flights the async terminal-open sequence (import + manager
   *  creation + restoreOrCreate). Without it, three quick ⌃` presses could
   *  each pass the null check across the dynamic-import await and build two
   *  TerminalManagers (and two shells). */
  private terminalOpenInFlight: Promise<void> | null = null;
  /** Takes the keys typed while the first shell is still starting. */
  private typeAhead = new TypeAhead(() => document.getElementById('terminal-panel'));
  private terminalVisible = false;
  /** Terminals Only: terminal fills the center column; editor/preview hidden. */
  private terminalsOnly = false;
  /** Which bottom-pane tab shows. */
  private bottomTab: BottomTab = 'terminals';
  /** Set while a local ↔ remote switch has hidden the drawer: reopen it
   *  (and Terminals Only) once the new folder is open, or on cancel. */
  private switchReopen: { terminalsOnly: boolean } | null = null;
  /** The old machine's sessions being stopped; a reopen waits for it, so
   *  the new grid can't reattach a session that is about to go. */
  private switchStop: Promise<unknown> = Promise.resolve();

  constructor(
    private readonly ctx: AppContext,
    private readonly deps: CockpitDeps,
  ) {}

  /** Restore the drawer / terminals-only layout persisted last session. */
  async restore(): Promise<void> {
    // Restore the cockpit's terminal drawer if it was open last session.
    // terminals_only implies a visible terminal filling the center column.
    if (this.ctx.config.terminal_visible || this.ctx.config.terminals_only) {
      document.documentElement.style.setProperty(
        '--terminal-height',
        `${this.ctx.config.terminal_height}px`,
      );
      await this.toggleTerminal();
    }
    if (this.ctx.config.terminals_only) {
      this.terminalsOnly = true;
      this.applyTerminalsOnlyLayout();
    }
  }

  isVisible(): boolean {
    return this.terminalVisible;
  }

  isTerminalsOnly(): boolean {
    return this.terminalsOnly;
  }

  /** Root new shells at `dir` (null: no folder, e.g. after a disconnect).
   *  A folder opened after a local ↔ remote switch brings the drawer back. */
  setCwd(dir: string | null): void {
    this.terminals?.setCwd(dir);
    if (dir && this.switchReopen) this.reopenAfterSwitch();
  }

  /** Whether the window has any terminal pane. */
  hasTerminals(): boolean {
    return this.terminals?.hasPanes() ?? false;
  }

  /** This window's terminals' tmux sessions. */
  terminalSessions(): string[] {
    return this.terminals?.sessionNames() ?? [];
  }

  /**
   * Local ↔ remote switch, before the backend switches machine: drop every
   * terminal pane of this window (their ptys close; tmux sessions are left
   * for the caller to stop where they live) and hide the drawer until the
   * new folder is open. Returns the panes' tmux sessions.
   */
  detachForOriginSwitch(): string[] {
    const sessions = this.terminals?.detachAll() ?? [];
    if (this.terminalVisible) {
      this.switchReopen = { terminalsOnly: this.terminalsOnly };
      if (this.terminalsOnly) {
        this.terminalsOnly = false;
        this.applyTerminalsOnlyLayout();
      }
      this.setDrawerVisible(false);
      this.typeAhead.discard();
    }
    return sessions;
  }

  /** Closing this window: one with no folder hands its tmux sessions on. */
  releaseSessions(): Promise<void> {
    return this.terminals?.releaseSessions() ?? Promise.resolve();
  }

  /** Another window with no folder was closed and left its sessions for
   *  this one: they join this window's terminals. */
  adoptReleasedSessions(): Promise<void> {
    return this.terminals?.adoptReleasedSessions() ?? Promise.resolve();
  }

  /** The old machine's sessions are being stopped (see switchStop). */
  stoppingSessions(stop: Promise<unknown>): void {
    this.switchStop = stop.catch(() => undefined);
  }

  /** The switch failed or was cancelled after detachForOriginSwitch: the
   *  drawer comes back on this machine (tmux sessions not stopped yet are
   *  reattached). */
  cancelOriginSwitch(): void {
    this.reopenAfterSwitch();
  }

  /** The switch is done and no folder opens after it (a plain disconnect):
   *  the drawer comes back now, with no folder. */
  reopenAfterOriginSwitch(): void {
    this.reopenAfterSwitch();
  }

  private reopenAfterSwitch(): void {
    const reopen = this.switchReopen;
    if (!reopen) return;
    this.switchReopen = null;
    void this.switchStop.then(async () => {
      if (!this.terminalVisible) await this.toggleTerminal();
      if (reopen.terminalsOnly && !this.terminalsOnly) await this.toggleTerminalsOnly();
    });
  }

  applyTheme(): void {
    this.terminals?.applyTheme();
  }

  /** Push tmux / agent-args / scrollback settings to a live manager. */
  applySettings(): void {
    this.terminals?.setUseTmux(this.ctx.config.use_tmux);
    this.terminals?.setScrollback(this.ctx.config.terminal_scrollback);
    this.terminals?.setAgentArgs(this.ctx.config.agent_args ?? {});
    this.terminals?.setConfig(this.ctx.config);
  }

  /** Update terminal manager's window focus state (for notification gating). */
  setTerminalWindowFocused(focused: boolean): void {
    this.terminals?.setWindowFocused(focused);
  }

  /** Drag-to-resize the terminal drawer height (gutter hit-target + selection lock). */
  initTerminalResize(): void {
    const handle = document.getElementById('terminal-resize-handle');
    const panel = document.getElementById('terminal-panel');
    if (!handle || !panel) return;
    let startY = 0;
    let startH = 0;
    attachResizeDrag(handle, {
      cursor: 'row-resize',
      onStart: (e) => {
        startY = e.clientY;
        startH = panel.getBoundingClientRect().height;
      },
      onMove: (e) => {
        const dy = startY - e.clientY;
        const max = window.innerHeight - LAYOUT.TERMINAL_TOP_RESERVE_PX;
        const h = Math.max(LAYOUT.TERMINAL_MIN_PX, Math.min(startH + dy, max));
        document.documentElement.style.setProperty('--terminal-height', `${h}px`);
        this.terminals?.refitAll();
      },
      onEnd: () => this.ctx.saveConfigSoon(),
    });
  }

  private setDrawerVisible(on: boolean): void {
    this.terminalVisible = on;
    document.getElementById('terminal-panel')?.classList.toggle('hidden', !on);
    // Resize gutter stays hidden in terminals-only (CSS); otherwise follows visibility.
    document.getElementById('terminal-resize-handle')?.classList.toggle('hidden', !on || this.terminalsOnly);
    document.getElementById('btn-terminal')?.classList.toggle('off', !on);
    this.ctx.saveConfigSoon(); // remember drawer state across sessions
  }

  /** Wire the bottom pane's Terminals / Git / Output tab strip. */
  initBottomTabs(): void {
    const button = (tab: BottomTab) => document.getElementById(BOTTOM_TAB_BUTTON[tab]);
    button('terminals')?.addEventListener('click', () => {
      this.selectBottomTab('terminals');
      void this.openTerminals().then(() => this.terminals?.focusActive());
    });
    button('git')?.addEventListener('click', () => this.selectBottomTab('git'));
    button('output')?.addEventListener('click', () => this.selectBottomTab('output'));
    document.getElementById('bottom-tabs')?.addEventListener('keydown', (e) => {
      if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
      e.preventDefault();
      const i = BOTTOM_TABS.indexOf(this.bottomTab);
      const delta = e.key === 'ArrowRight' ? 1 : -1;
      const next = BOTTOM_TABS[(i + delta + BOTTOM_TABS.length) % BOTTOM_TABS.length]!;
      const el = button(next);
      el?.click();
      el?.focus();
    });
  }

  getBottomTab(): BottomTab {
    return this.bottomTab;
  }

  private selectBottomTab(tab: BottomTab): void {
    this.bottomTab = tab;
    for (const t of BOTTOM_TABS) {
      document.getElementById(BOTTOM_TAB_PANEL[t])?.classList.toggle('hidden', t !== tab);
      const b = document.getElementById(BOTTOM_TAB_BUTTON[t]);
      const on = t === tab;
      b?.setAttribute('aria-selected', String(on));
      b?.setAttribute('tabindex', on ? '0' : '-1');
      b?.classList.toggle('active', on);
    }
    if (tab === 'terminals') this.terminals?.refitAll();
  }

  /**
   * Show the Git output tab (a click on the status-bar git message). Opens
   * the drawer if needed without starting a shell, and leaves keyboard focus
   * where it was: the log is shown, never focused.
   */
  showGitOutput(): void {
    if (this.terminalsOnly) {
      this.terminalsOnly = false;
      this.applyTerminalsOnlyLayout();
    }
    if (!this.terminalVisible) this.setDrawerVisible(true);
    this.selectBottomTab('git');
  }

  /**
   * Show the Output tab (a custom command the user just ran). Opens the
   * drawer if needed without starting a shell, and leaves keyboard focus
   * where it was.
   */
  showOutput(): void {
    if (this.terminalsOnly) {
      this.terminalsOnly = false;
      this.applyTerminalsOnlyLayout();
    }
    if (!this.terminalVisible) this.setDrawerVisible(true);
    this.selectBottomTab('output');
  }

  /** Show/hide the terminal drawer, lazy-creating the manager on first reveal. */
  async toggleTerminal(): Promise<void> {
    const panel = document.getElementById('terminal-panel');
    const handle = document.getElementById('terminal-resize-handle');
    if (!panel || !handle) return;

    // Hiding the drawer while in terminals-only would leave an empty center
    // column — leave that mode first so editor+preview come back.
    if (this.terminalVisible && this.terminalsOnly) {
      this.terminalsOnly = false;
      this.applyTerminalsOnlyLayout();
    }

    this.setDrawerVisible(!this.terminalVisible);
    if (!this.terminalVisible) {
      this.typeAhead.discard();
      return;
    }
    // ⌃` (or the toolbar) always reveals the terminals, never the Git log.
    this.selectBottomTab('terminals');

    // First reveal arms the agent context bridge (see agent-context.ts)
    // and publishes right away so an agent started now sees current state.
    this.deps.armAgentContext();

    // No terminal yet: keys typed from now on wait here, not in the editor,
    // until the new shell can take them.
    if (!this.terminals?.hasPanes()) this.typeAhead.start();
    try {
      await this.openTerminals();
    } finally {
      this.typeAhead.discard();
    }
  }

  /**
   * Create the terminal manager (once) and restore or open a terminal, guarded
   * by a single shared promise so overlapping reveals can't build a second
   * manager or a duplicate shell (see terminalOpenInFlight).
   */
  private openTerminals(): Promise<void> {
    if (this.terminalOpenInFlight) return this.terminalOpenInFlight;
    this.terminalOpenInFlight = (async () => {
      try {
        if (!this.terminals) {
          const { TerminalManager } = await import('../terminal');
          // A concurrent open may have created it during the import await.
          if (!this.terminals) {
            const mgr = new TerminalManager(
              document.getElementById('terminal-host')!,
              (path) => void this.openPathFromTerminal(path),
            );
            // Split layout per workspace, persisted in AppConfig and
            // restored (tmux reattach) by restoreOrCreate.
            mgr.setOnTerminalsOnly(() => void this.toggleTerminalsOnly());
            mgr.setEarlyInput(() => this.typeAhead.take());
            mgr.setLayoutStore({
              load: (key) => this.ctx.config.terminal_layouts?.[key],
              save: (key, layout) => this.saveLayout(key, layout),
            });
            // "Don't ask again" in the MCP install prompt, per agent.
            mgr.setMcpPromptStore({
              isDismissed: (bin) =>
                (this.ctx.config.mcp_install_prompt_dismissed ?? []).includes(bin),
              dismiss: (bin) => {
                const list = this.ctx.config.mcp_install_prompt_dismissed ?? [];
                if (list.includes(bin)) return;
                this.ctx.config.mcp_install_prompt_dismissed = [...list, bin];
                this.ctx.saveConfigSoon();
              },
            });
            // Last terminal closed (shell exited or tab ×) → hide the empty
            // drawer. Reopening with ⌃` starts a fresh shell.
            mgr.setOnEmpty(() => {
              if (this.terminalVisible) void this.toggleTerminal();
            });
            this.terminals = mgr;
          }
        }
        // Root new shells at the open folder so agent and panes share a cwd.
        this.terminals.setCwd(this.ctx.fileTree.getRoot() ?? this.ctx.baseDir);
        this.terminals.setUseTmux(this.ctx.config.use_tmux);
        this.terminals.setScrollback(this.ctx.config.terminal_scrollback);
        this.terminals.setAgentArgs(this.ctx.config.agent_args ?? {});
        this.terminals.setConfig(this.ctx.config);
        // Reattach tmux sessions that survived a previous run (so a running
        // agent is right where the user left it); otherwise open one fresh
        // terminal. Always keeps at least one terminal when the drawer is open
        // — this is also what makes a closed/exited shell recoverable.
        await this.terminals.restoreOrCreate();
      } finally {
        this.terminalOpenInFlight = null;
      }
    })();
    return this.terminalOpenInFlight;
  }

  /**
   * Terminals-only layout: hide editor+preview and let the terminal
   * panel fill the center column. Sidebar stays. Toggle again to restore the
   * normal editor+preview (+ terminal drawer) layout.
   */
  async toggleTerminalsOnly(): Promise<void> {
    this.terminalsOnly = !this.terminalsOnly;
    this.applyTerminalsOnlyLayout();

    if (this.terminalsOnly) {
      // Mode requires a live terminal filling the column.
      if (!this.terminalVisible) {
        await this.toggleTerminal();
      } else {
        document.getElementById('terminal-resize-handle')?.classList.add('hidden');
        this.terminals?.refitAll();
      }
    } else if (this.terminalVisible) {
      // Restored: terminal stays as the normal bottom drawer.
      document.getElementById('terminal-resize-handle')?.classList.remove('hidden');
      this.terminals?.refitAll();
    }

    this.ctx.saveConfigSoon();
  }

  /** Sync the terminals-only CSS class and toolbar affordance. */
  private applyTerminalsOnlyLayout(): void {
    applyWorkspaceLayout(
      document,
      workspaceLayoutFromConfig(this.terminalsOnly),
    );
    const btn = document.getElementById('btn-terminals-only');
    btn?.classList.toggle('off', !this.terminalsOnly);
    btn?.setAttribute('aria-pressed', String(this.terminalsOnly));
  }

  /** Store (or, when the grid emptied, drop) one workspace's layout. */
  private saveLayout(key: string, layout: TerminalLayout | null): void {
    const all = { ...(this.ctx.config.terminal_layouts ?? {}) };
    const before = JSON.stringify(all[key] ?? null);
    if (layout) all[key] = layout;
    else delete all[key];
    if (JSON.stringify(layout) === before) return;
    this.ctx.config.terminal_layouts = all;
    this.ctx.saveConfigSoon();
  }

  /** Split the focused terminal pane (menu / command palette). Opens the
   *  drawer first when it is hidden; at the pane limit this does nothing. */
  async splitTerminal(dir: 'right' | 'down'): Promise<void> {
    if (!this.terminalVisible) {
      await this.toggleTerminal();
      return;
    }
    await this.terminals?.splitFocused(dir === 'right' ? 'row' : 'column');
  }

  /** Close the focused terminal pane (⌘W with a terminal focused, menu). */
  closeTerminalPane(): void {
    this.terminals?.closeFocused();
  }

  /** Move focus to the next (1) / previous (-1) terminal pane. */
  focusTerminalPane(delta: 1 | -1): void {
    if (this.terminalVisible) this.terminals?.focusNeighbor(delta);
  }

  /** Open the focused terminal pane's find bar; false when none is open. */
  openTerminalFind(): boolean {
    return this.terminalVisible && (this.terminals?.openFind() ?? false);
  }

  /** Whether keyboard focus is in a terminal pane (routes ⌘W to the pane). */
  hasTerminalFocus(): boolean {
    return this.terminalVisible && (this.terminals?.hasFocus() ?? false);
  }

  /** Current terminal drawer height in px (falls back to the config default). */
  currentTerminalHeight(): number {
    const raw = getComputedStyle(document.documentElement)
      .getPropertyValue('--terminal-height')
      .trim();
    const n = parseInt(raw, 10);
    return Number.isFinite(n) && n > 0 ? n : this.deps.defaultTerminalHeight;
  }

  /**
   * Open a path clicked in the terminal. Agent output usually prints paths
   * relative to the working directory, so resolve against the folder root.
   * Paths outside the folder are ignored, as are paths that don't resolve to
   * a readable file — a false-positive match on
   * ordinary output shouldn't pop errors.
   */
  private async openPathFromTerminal(path: string): Promise<void> {
    const root = this.ctx.fileTree.getRoot() ?? this.ctx.baseDir;
    // Only files inside the open folder: see terminalPathTarget.
    const target = terminalPathTarget(path, root);
    if (!target) return;
    try {
      const content = await api.readFile(target, true);
      this.deps.closePristineUntitled();
      this.ctx.tabs.openTab(target, content);
    } catch {
      // not a readable file: ignore
    }
  }
}

export type BottomTab = 'terminals' | 'git' | 'output';

const BOTTOM_TABS: BottomTab[] = ['terminals', 'git', 'output'];

const BOTTOM_TAB_BUTTON: Record<BottomTab, string> = {
  terminals: 'bottom-tab-terminals',
  git: 'bottom-tab-git',
  output: 'bottom-tab-output',
};

const BOTTOM_TAB_PANEL: Record<BottomTab, string> = {
  terminals: 'terminal-host',
  git: 'git-output',
  output: 'run-output',
};
