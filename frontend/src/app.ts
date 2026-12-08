import { listen, emitToSelf } from './window-events';
import { ask, message } from '@tauri-apps/plugin-dialog';
import { deleteEntry } from './explorer-delete';
import { EditorManager } from './editor';
import { Toolbar } from './toolbar';
import { Titlebar } from './titlebar';
import { StatusBar } from './statusbar';
import { ThemeManager } from './theme';
import { TabManager, LOCAL_ORIGIN, type Tab } from './tabs';
import { FileTree } from './file-tree';
import { ActivityBar, parseSidebarView } from './activity-bar';
import { SearchView } from './search-view';
import { TOC } from './toc';
import { ShortcutManager, applyShortcutLabels } from './shortcuts';
import { EventBus } from './events';
import { SettingsDialog } from './settings-dialog';
import { UpdateManager } from './updater';
import type { OriginSwitchKind, RemoteHandler } from './remote';
import { isMarkdownFile, isPreviewable, debounce, createRafBatch, onlyNamesFolder, sameText } from './utils';
import { effectiveView } from './view-mode';
import { TIMING, LAYOUT } from './constants';
import { initResizeHandle, initSidebarResize, initToolbarDrag } from './app/layout';
import type { AppContext } from './app/context';
import { PaneController } from './app/panes';
import { HtmlScriptsController } from './app/html-scripts';
import { DiffController } from './app/diff';
import { ViewModeController } from './app/view-mode';
import { DocumentController, type OpenFileOptions } from './app/documents';
import {
  LifecycleController,
  originSwitchConfirmText,
  quitStatusOrUnchecked,
} from './app/lifecycle';
import { WorkspaceController } from './app/workspace';
import { WelcomeController } from './app/welcome';
import { AgentContextBridge } from './app/agent-context';
import { CockpitController } from './app/cockpit';
import { registerMenuListeners, registerActionListeners, type ActionTargets } from './app/actions';
import { registerBuiltinCommands, type ViewMode } from './app/builtin-commands';
import { Palette } from './palette';
import { WikiLinks } from './app/wiki-links';
import { commands } from './commands';
import { RecentFolderCommands } from './app/recent-folders';
import { onWindowFocus, onWindowFocusChange } from './window-events';
import { api, type AppConfig, type FsChange } from './api';
import { ACTIONS, EVENTS } from './event-names';
import { initPerfTrace, span } from './perf-trace';
import { GitFeedback } from './git-output';
import { ImageInserter, isImagePath } from './image-insert';
import { UserRunOutputLog } from './user-run-output';
import { UserRunController } from './user-run';
import type { SaveHook, UserCommand } from './api';
import { TERMINAL_SCROLLBACK_DEFAULT } from './terminal-scrollback';
import { changesFileList } from './file-list-changes';
import { FocusMode } from './focus-mode';
import { HookNotice } from './hook-notice';

const DEFAULT_CONFIG: AppConfig = {
  theme: 'system',
  last_open_files: [],
  terminal_notify: true,
  terminal_notify_bell: false,
  recent_folders: [],
  terminal_visible: false,
  terminal_height: 200,
  terminals_only: false,
  sidebar_width: LAYOUT.SIDEBAR_DEFAULT_PX,
  sidebar_visible: true,
  sidebar_view: 'files',
  preview_visible: true,
  default_view_mode: null,
  word_wrap: true,
  show_hidden_files: false,
  enable_diagrams: true,
  use_tmux: true,
  terminal_scrollback: TERMINAL_SCROLLBACK_DEFAULT,
  agent_context_enabled: true,
  agent_args: {},
  check_updates_automatically: true,
  last_update_check_ms: 0,
  highest_update_version_seen: '',
  terminal_layouts: {},
  mcp_install_prompt_dismissed: [],
  mcp_external_agents: false,
  git_background_fetch: true,
  git_run_anyway: {},
  diff_layout: 'inline',
};

/**
 * The application shell: owns the long-lived UI services (bus, editor, tabs,
 * explorer, status bar, …) and the loaded config, builds the controllers in
 * app/*.ts, and wires bus events between them. Feature logic lives in the
 * controllers; the public methods here are the API main.ts, remote.ts and
 * the integration tests use.
 */
export class App {
  private bus = new EventBus();
  private editor!: EditorManager;
  private toolbar!: Toolbar;
  private titlebar!: Titlebar;
  private statusbar!: StatusBar;
  private theme!: ThemeManager;
  private tabs!: TabManager;
  private fileTree!: FileTree;
  private toc!: TOC;
  private shortcuts!: ShortcutManager;
  private config!: AppConfig;
  private ctx!: AppContext;
  // Controllers (app/*.ts), built in init() once the services exist.
  private panes!: PaneController;
  private htmlScripts!: HtmlScriptsController;
  private documents!: DocumentController;
  private lifecycle!: LifecycleController;
  private agent!: AgentContextBridge;
  private cockpit!: CockpitController;
  private gitFeedback!: GitFeedback;
  private userRun!: UserRunController;
  private diff!: DiffController;
  private viewMode!: ViewModeController;
  private workspace!: WorkspaceController;
  /** Images pasted or dropped into the markdown editor. */
  private images = new ImageInserter({
    activeTarget: () => {
      const tab = this.tabs.activeTab();
      if (!tab || !this.editor.isInputEnabled()) return null;
      return { tabId: tab.id, path: tab.path, origin: tab.origin };
    },
    insert: (tabId, text, at) => {
      if (this.tabs.activeTab()?.id !== tabId || !this.editor.isInputEnabled()) return false;
      if (at === null) this.editor.replaceSelection(text);
      else this.editor.insertAt(text, at);
      return true;
    },
    notify: async (text, title) => {
      await message(text, { title, kind: 'warning' });
    },
  });
  private welcome!: WelcomeController;
  private activityBar!: ActivityBar;
  private searchView!: SearchView;
  private updates!: UpdateManager;
  private palette!: Palette;
  private wiki!: WikiLinks;
  private focusMode!: FocusMode;
  /** Remote sessions' folder-open router (remote.ts); null = local only. */
  private remoteHandler: RemoteHandler | null = null;
  private settingsDialog = new SettingsDialog();
  /** init() finished building the UI (gates RemoteHandler.attach). */
  private ready = false;
  /** Paths forwarded by a second launch before init() finished (#51). */
  private forwardedPaths: string[] = [];
  private unlisteners: Array<() => void> = [];
  private configSaveFailures = 0;
  private savesSuspended = false;
  private raf = createRafBatch();
  private debouncedSaveConfig = debounce(() => this.persistConfig(), TIMING.CONFIG_SAVE_MS);
  private debouncedTocUpdate = debounce((c: string) => this.toc.update(c), TIMING.TOC_UPDATE_MS);

  async init(): Promise<void> {
    await initPerfTrace();
    // Fire both startup IPC calls immediately; config gates UI construction
    // but pending "Open With" files aren't needed until the very end.
    // #51: paths from a second `sparkdown <path>` launch. Listen BEFORE
    // taking the startup queue: the backend switches from queueing to this
    // event at that moment, so nothing falls between the two.
    const unlistenOpenPaths = await listen<{ paths: string[] }>('open-paths', (e) => {
      const paths = e.payload?.paths ?? [];
      if (paths.length === 0) return;
      if (this.ready) void this.openForwardedPaths(paths);
      else this.forwardedPaths.push(...paths);
    }).catch(() => null);
    if (unlistenOpenPaths) this.unlisteners.push(unlistenOpenPaths);
    const pendingFilesPromise = api.getPendingFiles().catch(() => [] as string[]);
    try {
      this.config = await api.loadConfig();
    } catch {
      this.config = { ...DEFAULT_CONFIG };
    }

    this.theme = new ThemeManager(this.bus, this.config.theme);
    this.editor = new EditorManager(this.bus, this.config.word_wrap);
    this.toolbar = new Toolbar(this.bus);
    this.titlebar = new Titlebar();
    this.statusbar = new StatusBar(this.bus);
    this.tabs = new TabManager(this.bus);
    this.fileTree = new FileTree(
      this.bus,
      this.config.sidebar_visible,
      this.config.sidebar_width,
      this.config.show_hidden_files,
    );
    this.toc = new TOC(this.bus);
    this.shortcuts = new ShortcutManager(this.bus);
    this.focusMode = new FocusMode({
      bus: this.bus,
      focusContent: () => {
        if (this.viewMode.current() === 'preview') (document.activeElement as HTMLElement | null)?.blur();
        else this.panes.focusEditor();
      },
    });
    this.ctx = this.createContext();
    this.htmlScripts = new HtmlScriptsController(this.tabs, () => this.panes.preview);
    this.panes = new PaneController(this.ctx, {
      scriptsAllowedForActive: () => this.htmlScripts.allowedForActive(),
      applyScriptsPolicy: () => this.htmlScripts.applyPolicy(),
      openFile: (path, options) => void this.openFile(path, options),
      openDiffFind: () => this.diff.openFind(),
      resolveWikiLink: (target) => this.wiki.resolve(target),
      createWikiNote: (path) => void this.wiki.createAndOpen(path),
      workspaceRootChanged: () => this.wiki?.noteChanged(),
    });
    this.wiki = this.createWikiLinks();
    this.documents = new DocumentController(this.ctx, {
      renderPreview: (content) => this.panes.renderPreview(content),
      loadPreview: () => this.panes.loadPreview(),
      afterWrite: (path) => this.userRun?.afterSave(path),
    });
    this.lifecycle = new LifecycleController(this.ctx, {
      resolveUnsavedChanges: () => this.documents.resolveUnsavedChanges(),
      persistConfig: () => this.persistConfig(),
      clearAgentContext: () => this.agent.clear(),
      destroy: () => this.destroy(),
      hasFolder: () => this.ctx.workspaceRoot !== null,
      suspendSaves: () => {
        this.savesSuspended = true;
      },
      reload: () => window.location.reload(),
      releaseSessions: () => this.cockpit.releaseSessions(),
    });
    this.agent = new AgentContextBridge(this.ctx, {
      openFile: (path, options) => this.openFile(path, options),
    });
    this.cockpit = new CockpitController(this.ctx, {
      armAgentContext: () => this.agent.arm(),
      closePristineUntitled: () => this.documents.closePristineUntitled(),
      defaultTerminalHeight: DEFAULT_CONFIG.terminal_height,
    });
    this.gitFeedback = new GitFeedback(
      { status: document.getElementById('status-git'), output: document.getElementById('git-output') },
      () => this.cockpit.showGitOutput(),
    );
    // The Output tab lives in the drawer, which focus mode hides; show it
    // the way other drawer and sidebar reveals do, by leaving focus mode.
    const showOutput = () => {
      this.focusMode.exit();
      this.cockpit.showOutput();
    };
    this.userRun = new UserRunController({
      registry: commands,
      root: () => this.ctx.workspaceRoot ?? this.fileTree.getRoot(),
      origin: () => this.tabs.getOrigin(),
      openFile: (path) => this.openFile(path),
      showOutput,
      inFocusMode: () => this.focusMode.isActive(),
      notice: new HookNotice(document.getElementById('hook-notice'), showOutput),
      output: new UserRunOutputLog(document.getElementById('run-output')),
    });
    this.diff = new DiffController(this.ctx, {
      gitReporter: this.gitFeedback,
      applyTabSwitch: (tab) => this.applyTabSwitch(tab),
      onChangeCount: (count) => this.activityBar.setChangeCount(count),
      onGitStatus: () => this.viewMode.refreshControl(),
      showDiffView: () => this.viewMode.setViewMode('diff'),
      openAt: (path, line, column) => this.openAt(path, line, column),
    });
    this.viewMode = new ViewModeController(this.ctx, {
      panes: this.panes,
      diff: this.diff,
    });
    this.searchView = new SearchView({
      openAt: (path, line, column) => void this.openAt(path, line, column),
      includeHidden: () => this.fileTree.isShowHidden(),
      isRemote: () => this.tabs.getOrigin() !== LOCAL_ORIGIN,
      hasUnsavedChanges: (path) => {
        const tab = this.tabs.findByPath(path);
        if (!tab) return false;
        // The active tab's live text (getContent applies pending input first).
        const text = tab.id === this.tabs.activeTab()?.id ? this.editor.getContent() : tab.content;
        return tab.modified || !sameText(text, tab.savedContent);
      },
      unsavedFiles: () => {
        const activeId = this.tabs.activeTab()?.id;
        const out: { path: string; text: string }[] = [];
        for (const tab of this.tabs.getAllTabs()) {
          if (!tab.path || tab.unloaded) continue;
          const text = tab.id === activeId ? this.editor.getContent() : tab.content;
          if (tab.modified || !sameText(text, tab.savedContent)) out.push({ path: tab.path, text });
        }
        return out;
      },
      filesWritten: (paths) => this.workspace.syncFilesWithDisk(paths),
    });
    this.activityBar = new ActivityBar(
      {
        bus: this.bus,
        sidebar: this.fileTree,
        onViewChange: (view) => this.diff.setChangesMode(view === 'changes'),
        focusView: (view) => {
          if (view === 'search') this.searchView.focus();
        },
        // Only Search has a control to focus; for the other views a repeat
        // shortcut closes the sidebar, like a click.
        hasFocus: (view) => (view === 'search' ? this.searchView.hasFocus() : true),
        saveConfigSoon: () => this.debouncedSaveConfig(),
        revealChrome: () => this.focusMode.exit(),
        listenTauri: this.ctx.listenTauri,
      },
      parseSidebarView(this.config.sidebar_view),
    );
    this.workspace = new WorkspaceController(this.ctx, {
      documents: this.documents,
      panes: this.panes,
      diff: this.diff,
      cockpit: this.cockpit,
      search: this.searchView,
      syncEmptyState: () => this.welcome.sync(),
      openFolder: (dir, opts) => this.openFolder(dir, opts),
      takeImageDrop: (paths, x, y) => this.takeImageDrop(paths, x, y),
    });
    this.welcome = new WelcomeController(this.ctx, {
      openFolderDialog: () => this.openFolderDialog(),
      openFileDialog: () => this.openFileDialog(),
      quickOpen: () => this.bus.emit(ACTIONS.QUICK_OPEN),
      newFile: () => this.newFile(),
      openFolder: (dir, opts) => this.openFolder(dir, opts),
      hideDiffPane: () => this.diff.hideDiffPane(),
      refreshViewControl: () => this.viewMode.refreshControl(),
    });

    this.palette = this.createPalette();

    this.editor.init(document.getElementById('editor-container')!);
    this.editor.setPasteHandler((e) => {
      if (!this.images.handlePaste(e.clipboardData)) return false;
      e.preventDefault();
      return true;
    });
    this.documents.initUntitledOnEditorFocus();
    this.toolbar.init();
    this.titlebar.init();
    this.statusbar.init();
    this.tabs.init(document.getElementById('tab-bar')!);
    this.tabs.setPendingInputFlush(() => this.editor.flushPendingInput());
    this.fileTree.init(
      document.getElementById('file-tree')!,
      document.getElementById('sidebar')!
    );
    this.fileTree.configureActions({
      isRemote: () => this.tabs.getOrigin() !== LOCAL_ORIGIN,
      showError: (text) => void message(text, { title: 'Explorer', kind: 'error' }),
    });
    this.toc.init(document.getElementById('app')!);
    this.shortcuts.init();
    this.focusMode.init();
    // Static HTML tooltips and hints (index.html) in this platform's keys.
    applyShortcutLabels();

    this.viewMode.init();
    this.statusbar.updateWrap(this.config.word_wrap);
    void this.refreshAgentTools();

    initResizeHandle();
    initSidebarResize(this.fileTree, () => this.debouncedSaveConfig());
    initToolbarDrag(this.titlebar);
    this.htmlScripts.init();
    registerMenuListeners(this.actionTargets());
    this.registerBusListeners();
    this.registerCommands();
    void this.userRun.load();
    // Coming back from another app (often: editing user-run.json there)
    // re-reads the file, so the palette and the Output tab are current.
    window.addEventListener('focus', () => void this.userRun.load());
    this.lifecycle.registerCloseGuard();
    // A window with no folder was closed and left its terminals for this one.
    this.ctx.listenTauri('terminal-adopt-sessions', () => void this.cockpit.adoptReleasedSessions());
    this.initUpdates();
    this.workspace.registerFileDrop();
    this.panes.initPaneFocusTracking();
    this.workspace.registerWatcher();
    this.agent.registerMcpListeners();
    this.cockpit.initTerminalResize();
    this.cockpit.initBottomTabs();
    this.diff.init();
    this.searchView.init();
    this.activityBar.init();

    const pendingFiles = await pendingFilesPromise;

    this.welcome.init();

    // CLI / "Open With" paths can be files or folders. Folders become the
    // sidebar root (same as a dropped directory); files open as tabs.
    // Session restore is files-only, so it stays on restoreTabs.
    // A menu action queued for this new window (macOS with no window open).
    const queuedMenu = await api.windowTakeMenu().catch(() => null);
    if (queuedMenu) {
      void emitToSelf(`menu:${queuedMenu}`);
    }
    // A window opened by Open Folder routing (#62) opens its folder.
    const routed = await api.windowTakeOpen().catch(() => null);
    if (routed) {
      this.welcome.hide();
      await this.openFolder(routed);
    }
    // Session restore (#63): this window's folder, then its open files.
    const folder = routed ? null : this.config.window_folder;
    // A remote window reconnects after it shows (the connect may ask for a
    // key passphrase); its terminals open once it is connected, on the host.
    const remoteFolder = routed || folder ? null : (this.config.window_remote_folder ?? null);
    const folderOpened = !!folder && (await api.isDirectory(folder).catch(() => false));
    if (folderOpened) {
      await this.workspace.openFolder(folder);
    }
    // `sparkdown <dir>` naming the folder this window had open last time (the
    // command that started that session) is a relaunch: the folder is open
    // already, and its tabs come back as on a launch without arguments.
    const relaunch = !!folder && folderOpened && onlyNamesFolder(pendingFiles, folder);
    if (pendingFiles.length > 0 && !relaunch) {
      await this.workspace.openDroppedPaths(pendingFiles);
    } else if (this.config.last_open_files.length > 0) {
      await this.documents.restoreTabs(this.config.last_open_files, this.config.last_active_file);
    } else if (!folder && !routed) {
      // Nothing to restore → the welcome screen (an invitation to act),
      // rather than a blank Untitled buffer.
      this.welcome.show();
    }

    if (!remoteFolder) await this.cockpit.restore();

    // #214: Signal that the window is ready to show, right after DOM build.
    // WebKitGTK doesn't run rAF for hidden windows, so signal immediately.
    void api.windowReady().catch(() => {});
    // The other restored tabs read their files after the window shows.
    void this.documents.loadRestoredTabs();

    this.ready = true;
    this.remoteHandler?.attach();
    if (remoteFolder) {
      void (async () => {
        // Terminals come back only once the window is on its host: when the
        // reconnect fails (the window stays on the welcome screen) a
        // restore here would start a local shell in a remote window.
        let connected = false;
        try {
          await this.openFolder(remoteFolder);
          connected = (await api.remoteSession().catch(() => null)) !== null;
        } finally {
          if (connected) await this.cockpit.restore();
          // The core still lists the window under its remote folder (title,
          // "open in window …" on the welcome screen) until told otherwise.
          else if (this.ctx.workspaceRoot === null)
            await api.windowSetFolder(null, null).catch(() => undefined);
        }
      })();
    }
    if (this.forwardedPaths.length > 0) {
      void this.openForwardedPaths(this.forwardedPaths.splice(0));
    }
  }

  /** A second launch's files and folders (#51): opened like CLI paths. */
  private async openForwardedPaths(paths: string[]): Promise<void> {
    await this.workspace.openDroppedPaths(paths);
  }

  /** The shared state controllers see (see app/context.ts). Services are
   *  constructed by now; baseDir / workspaceRoot live on the context. */
  private createContext(): AppContext {
    return {
      bus: this.bus,
      editor: this.editor,
      tabs: this.tabs,
      fileTree: this.fileTree,
      statusbar: this.statusbar,
      toolbar: this.toolbar,
      toc: this.toc,
      config: this.config,
      baseDir: null,
      workspaceRoot: null,
      saveConfigSoon: () => this.debouncedSaveConfig(),
      publishContextSoon: () => this.agent.publishSoon(),
      listenTauri: (event, handler) => {
        void listen(event, handler).then((u) => this.unlisteners.push(u));
      },
    };
  }

  /** What menu items and shortcuts reach (see app/actions.ts). */
  private actionTargets(): ActionTargets {
    return {
      bus: this.bus,
      editor: this.editor,
      tabs: this.tabs,
      fileTree: this.fileTree,
      theme: this.theme,
      panes: this.panes,
      viewMode: this.viewMode,
      cockpit: this.cockpit,
      htmlScripts: this.htmlScripts,
      lifecycle: this.lifecycle,
      palette: this.palette,
      focusMode: this.focusMode,
      newFile: () => this.newFile(),
      openFile: (path) => this.openFile(path),
      openFileDialog: () => this.openFileDialog(),
      openFolderDialog: () => this.openFolderDialog(),
      save: () => this.save(),
      saveAs: () => this.saveAs(),
      exportHtml: () => this.exportHtml(),
      exportPdf: () => this.exportPdf(),
      openSettings: () => this.openSettings(),
      openAgentSettings: () => this.openSettings('agents'),
      openRemoteDialog: () => this.remoteHandler?.openRemoteDialog?.(),
      checkForUpdates: () => void this.updates.check(true),
      listenTauri: this.ctx.listenTauri,
    };
  }

  private registerBusListeners(): void {
    this.bus.on(EVENTS.CONTENT_CHANGED, (data) => {
      let tab = this.tabs.activeTab();
      // A folder can show the editor before any tab exists. Materialize the
      // buffer only once the user actually types into that editor.
      if (!tab) {
        this.tabs.openTab(null, data.content);
        tab = this.tabs.activeTab();
        if (tab) {
          tab.savedContent = '';
          this.tabs.updateContent(data.content);
          this.tabs.refreshModified();
        }
      }
      const path = tab?.path ?? null;
      if (isPreviewable(path)) void this.panes.renderPreview(data.content);
      this.tabs.updateContent(data.content);
      // Compare against the saved baseline so undoing back to it clears the
      // dirty flag (instead of latching modified once and never clearing).
      this.tabs.refreshModified();
      const isModified = this.tabs.activeTab()?.modified ?? false;
      // Batch lightweight UI updates into a single animation frame
      this.raf.schedule('modified', () => this.statusbar.updateModified(isModified));
      this.raf.schedule('counts', () => {
        this.statusbar.updateCounts(
          this.editor.getWordCount(),
          this.editor.getLineCount(),
          this.editor.getCharCount(),
          this.editor.getSelectedCharCount(),
        );
      });
      if (isMarkdownFile(path)) {
        this.debouncedTocUpdate(data.content);
      }
      this.agent.publishSoon();
    });

    this.panes.registerScrollSync();

    this.bus.on(EVENTS.TAB_SWITCHED, (data) => {
      if (data.tab) this.applyTabSwitch(data.tab);
      this.syncTreeOpenFiles();
      if (data.tab) this.palette.noteOpened(data.tab.path, data.tab.origin);
    });
    this.bus.on(EVENTS.TAB_CLOSED, () => this.syncTreeOpenFiles());

    // Cursor / selection moves feed the MCP snapshot (get_selection, cursor
    // line). Debounced, so this is cheap even while typing.
    this.bus.on(EVENTS.CURSOR_CHANGED, () => this.agent.publishSoon());

    this.bus.on(EVENTS.TAB_SAVE_STATE, (data) => {
      // Capture content first to avoid race between saveStateFor and getContent
      const content = this.editor.getContent();
      this.tabs.setContentFor(data.tabId, content);
      this.editor.saveStateFor(data.tabId);
    });

    this.bus.on(EVENTS.TAB_CLOSED, (data) => {
      this.editor.forgetState(data.tabId);
    });

    this.bus.on(EVENTS.CONFIRM_CLOSE_TAB, (data) => void this.documents.confirmCloseTab(data.tabId));

    this.bus.on(EVENTS.ALL_TABS_CLOSED, () => {
      // Last tab closed → return to the welcome screen, not quit. The window
      // is a workspace (folder + terminal may still be in use); quitting is
      // Cmd+Q. This is the cockpit model: closing files ≠ closing the app.
      this.welcome.show();
    });

    this.bus.on(EVENTS.TAB_SAVED, (data) => {
      this.diff.onTabSaved(data.tab);
      this.syncTreeOpenFiles();
      this.statusbar.updateModified(false);
      this.statusbar.setActiveFile(data.tab.path, data.tab.title);
      this.debouncedSaveConfig();
      this.agent.publishSoon();
    });

    this.bus.on(EVENTS.FILE_TREE_OPEN, (data) => {
      this.openFile(data.path);
    });

    // #121: explorer Delete — confirm, trash, then close clean tabs of it.
    this.bus.on(EVENTS.FILE_TREE_DELETE, (data) => {
      void (async () => {
        const remote = (await api.remoteSession().catch(() => null)) != null;
        await deleteEntry(data, remote, {
          ask: (text, opts) => ask(text, opts),
          deletePath: (p) => api.deletePath(p),
          tabs: () => this.tabs.tabsOfOrigin(),
          closeTab: (id) => this.tabs.closeTab(id),
          markGone: (id) => this.tabs.setDiskConflict(id, true),
          refresh: () => this.fileTree.refresh(),
          showError: (text) => void message(text, { title: 'Delete', kind: 'error' }),
        });
      })();
    });

    this.bus.on(EVENTS.TOC_GOTO_LINE, (data) => {
      this.editor.gotoLine(data.line);
    });

    this.bus.on(EVENTS.TOC_SCROLL_PREVIEW, (data) => {
      this.panes.preview?.scrollToId(data.id);
    });

    this.bus.on(EVENTS.INSERT_AT_CURSOR, (data) => {
      this.editor.insertAtCursor(data.text);
    });

    registerActionListeners(this.actionTargets());

    this.bus.on(EVENTS.THEME_CHANGED, (data) => {
      this.cockpit.applyTheme();
      this.debouncedSaveConfig();
      this.panes.rerenderForTheme(data.theme);
    });

    this.bus.on(EVENTS.SIDEBAR_TOGGLED, () => this.debouncedSaveConfig());
    this.bus.on(EVENTS.WORD_WRAP_CHANGED, () => this.debouncedSaveConfig());
  }

  /** The explorer marks files open in tabs (this machine's tabs only). */
  private syncTreeOpenFiles(): void {
    const origin = this.tabs.getOrigin();
    this.fileTree.setOpenPaths(
      this.tabs
        .getAllTabs()
        .filter((t) => t.path && t.origin === origin)
        .map((t) => t.path!),
    );
  }

  /** Open `path` with the cursor at `line` / `column` (Search in files). A
   *  tab showing its diff switches back to the editor so the line shows. */
  private async openAt(path: string, line: number, column: number): Promise<void> {
    await this.openFile(path);
    const tab = this.tabs.activeTab();
    if (!tab || tab.path !== path) return;
    if (effectiveView(tab.viewMode, tab.path) === 'diff') {
      // The view control coerces back to the default (edit/split/preview).
      this.viewMode.setViewMode(this.viewMode.getDefaultMode());
    }
    this.editor.gotoLine(line, column);
  }

  // --- Public API (tests, remote.ts) — thin delegates -----------------------

  openFile(path: string, options?: OpenFileOptions): Promise<void> {
    return this.documents.openFile(path, options);
  }

  openFileDialog(): Promise<void> {
    return this.documents.openFileDialog();
  }

  newFile(): void {
    this.documents.newFile();
  }

  save(tabId?: string): Promise<boolean> {
    return this.documents.save(tabId);
  }

  saveAs(tabId?: string): Promise<boolean> {
    return this.documents.saveAs(tabId);
  }

  exportHtml(): Promise<void> {
    return this.documents.exportHtml();
  }

  exportPdf(): Promise<void> {
    return this.documents.exportPdf();
  }

  /**
   * Pick a folder and make it the workspace root: point the explorer at it and
   * start watching it, without needing to open a file first. This is the
   * cockpit entry point — "open the folder my agent is working in."
   */
  openFolderDialog(): Promise<void> {
    return this.workspace.openFolderDialog();
  }

  /** Open a folder as the workspace. With a remote handler registered, the
   *  request goes through it first. `dir` is ssh://host/path, or a bare
   *  path: a folder on this computer (the recent list, Open Folder…), or,
   *  with `onHost`, a path on this window's remote session (the connect
   *  flow). A remote window reading a local recent as a host path opened it
   *  on the host and rewrote its recent entry as ssh://. */
  async openFolder(
    dir: string,
    opts: { newWindow?: boolean; onHost?: boolean } = {},
  ): Promise<void> {
    // One window per folder (#62): focus the window that has it, or let a
    // new window open it when this one is in use. `newWindow` (#66) skips
    // "this window is empty, use it".
    const onHost = !!opts.onHost;
    const route = await api
      .routeFolder(dir, !!opts.newWindow, onHost)
      .catch(() => ({ action: 'here' as const }));
    if (route.action !== 'here') return;
    const openResolved = async (path: string) => {
      if (!(await this.closeNoFolderTerminals())) return;
      await this.workspace.openFolder(path);
      await this.restoreFolderTabs(path);
    };
    return this.remoteHandler
      ? this.remoteHandler.openFolder(dir, openResolved, { onHost })
      : openResolved(dir);
  }

  /**
   * Extension point for remote sessions (remote.ts): route folder opens
   * through `handler` and let it attach its UI once init() has built the
   * app. May be called before or after init().
   */
  setRemoteHandler(handler: RemoteHandler): void {
    this.remoteHandler = handler;
    if (this.ready) handler.attach();
  }

  /** Record `dir` at the front of the recent-folders list (see workspace.ts). */
  rememberRecentFolder(dir: string): void {
    this.workspace.rememberRecentFolder(dir);
    this.refreshRecents();
  }

  /** Re-mark recents as open/not open (#66); set in registerCommands. */
  private refreshRecents: () => void = () => {};

  /** Remote sessions, before the backend switches machine: resolve dirty
   *  tabs (DocumentController.prepareOriginSwitch), then clear the agent
   *  context where it lives while the old routing is still active. */
  async prepareOriginSwitch(
    target: string | null,
    kind: OriginSwitchKind = 'open',
  ): Promise<boolean> {
    if (!(await this.confirmTerminalsForOriginSwitch(kind))) return false;
    this.originSwitchKind = kind;
    if (!(await this.documents.prepareOriginSwitch(target))) return false;
    await this.agent.beginOriginSwitch();
    // This window's terminals belong to the machine it is leaving: close
    // them. Remote sessions are stopped now, while the window still routes
    // to that host; local ones once the switch has worked (a failed connect
    // reattaches them instead).
    const sessions = this.cockpit.detachForOriginSwitch();
    const from = await api.remoteSession().catch(() => null);
    if (from) {
      const stop = Promise.all(sessions.map((s) => api.tmuxKillSession(s).catch(() => undefined)));
      this.cockpit.stoppingSessions(stop);
      await stop;
    } else {
      this.stopLocalSessionsOnCommit = true;
    }
    return true;
  }

  /**
   * A window with no folder takes one: its terminals (rooted at `~`, in
   * sessions of the window with no folder) would stay next to the folder's
   * own and never be found again after a restart. Like a switch between
   * this computer and a host, they close (after asking when a program is
   * running) and the folder's sessions open in their place. False = the
   * user cancelled; the folder does not open.
   */
  private async closeNoFolderTerminals(): Promise<boolean> {
    if (!this.cockpit.hasTerminals() || this.ctx.workspaceRoot) return true;
    if (await api.remoteSession().catch(() => null)) return true; // a connect did this already
    if (!(await this.confirmTerminalsForOriginSwitch('open'))) return false;
    const sessions = this.cockpit.detachForOriginSwitch();
    const stop = Promise.all(sessions.map((s) => api.tmuxKillSession(s).catch(() => undefined)));
    this.cockpit.stoppingSessions(stop);
    await stop;
    return true;
  }

  /** Set by prepareOriginSwitch when the window leaves a local folder. */
  private stopLocalSessionsOnCommit = false;
  /** The switch in progress: a plain disconnect opens no folder after it. */
  private originSwitchKind: OriginSwitchKind = 'open';

  /** Running programs in this window's terminals: ask before a switch
   *  closes them. True = go ahead. */
  private async confirmTerminalsForOriginSwitch(kind: OriginSwitchKind): Promise<boolean> {
    if (!this.cockpit.hasTerminals()) return true;
    const status = await quitStatusOrUnchecked(api.windowCloseStatus());
    // The core checks local terminals only; on a host, ask its tmux.
    const sessions = this.cockpit.terminalSessions();
    if (sessions.length && (await api.remoteSession().catch(() => null))) {
      try {
        const running = await api.tmuxRemoteBusy(sessions);
        for (const command of running) status.busy.push({ window: '', command, keeps_running: false });
      } catch (e) {
        status.busy.push({ window: '', command: '', keeps_running: false, unchecked: String(e) });
      }
    }
    const text = originSwitchConfirmText(status, kind);
    if (!text) return true;
    try {
      return await ask(text, {
        title: 'Terminals',
        kind: 'warning',
        okLabel: 'Close Terminals',
        cancelLabel: 'Cancel',
      });
    } catch {
      return false;
    }
  }

  /** Remote sessions, after the backend switched: drop other-machine tabs
   *  (DocumentController.commitOriginSwitch) and every piece of state that
   *  names a path on the old machine — workspace, watcher pin, JS trust. */
  commitOriginSwitch(target: string | null): void {
    this.documents.commitOriginSwitch(target);
    if (this.stopLocalSessionsOnCommit) {
      this.stopLocalSessionsOnCommit = false;
      this.cockpit.stoppingSessions(api.tmuxKillLocalWindowSessions());
    }
    this.workspace.resetForOriginSwitch();
    this.htmlScripts.reset();
    this.agent.endOriginSwitch();
    // No folder and no tab left: the welcome screen (a connect opens its
    // folder right after this, which hides it again).
    if (!this.tabs.activeTab()) this.welcome.show();
    // A plain disconnect opens no folder, so the terminal drawer that was
    // open comes back now, on this computer, instead of when a folder opens.
    if (this.originSwitchKind === 'disconnect') this.cockpit.reopenAfterOriginSwitch();
    this.originSwitchKind = 'open';
  }

  /** Remote sessions: the backend switch failed after prepare. */
  cancelOriginSwitch(): void {
    this.originSwitchKind = 'open';
    this.agent.endOriginSwitch();
    this.stopLocalSessionsOnCommit = false;
    this.cockpit.cancelOriginSwitch();
  }

  /** Unsubscribe all Tauri event listeners. Called before exit. */
  destroy(): void {
    for (const unlisten of this.unlisteners) unlisten();
    this.unlisteners = [];
    // Quit persists the config itself right after this; a debounced save
    // still pending would only land late with the same (or staler) state.
    this.debouncedSaveConfig.cancel();
  }

  /** Wiki links: the file list `[[...]]` resolves against, and Backlinks. */
  private createWikiLinks(): WikiLinks {
    const wiki = new WikiLinks({
      root: () => this.ctx.workspaceRoot,
      origin: () => this.tabs.getOrigin(),
      activePath: () => this.tabs.activeTab()?.path ?? null,
      showHidden: () => this.fileTree.isShowHidden(),
      listFiles: (root, hidden) => api.listWorkspaceFiles(root, hidden),
      search: (root, regex, hidden) => api.searchInFiles(root, regex, false, hidden, true),
      onIndexChanged: () => this.panes.refreshWikiLinks(),
      openAt: async (path, line) => {
        await this.openFile(path);
        this.editor.gotoLine(line);
        this.panes.focusEditor();
      },
      createEntry: (parent, name, isDir) => api.createEntry(parent, name, isDir),
      openFile: (path) => this.openFile(path, { folderOnly: true }),
      showError: (text) => void message(text, { title: 'Wiki link', kind: 'error' }),
    });
    this.bus.on(EVENTS.TAB_SWITCHED, () => wiki.noteChanged());
    this.bus.on(EVENTS.TAB_SAVED, () => wiki.noteChanged());
    // Same rule as Quick open (changesFileList): a structural change or a
    // changed .gitignore alters the file list. Any change may add or remove
    // a link, so backlinks refresh.
    this.ctx.listenTauri<FsChange[]>('watcher://changes', (e) => {
      if (changesFileList(e.payload)) wiki.invalidateIndex();
      else wiki.noteChanged();
    });
    return wiki;
  }

  /** Image files dropped onto the markdown editor go into the document at
   *  the drop point; everything else (and drops elsewhere) opens as usual. */
  private takeImageDrop(paths: string[], x: number, y: number): string[] {
    const images = paths.filter(isImagePath);
    if (images.length === 0 || !this.images.wantsImages()) return paths;
    const at = this.editor.posAtPoint(x, y);
    if (at === null) return paths;
    void this.images.dropPaths(images, at);
    return paths.filter((p) => !isImagePath(p));
  }

  /** Quick open / command palette (palette.ts) over the workspace root. */
  private createPalette(): Palette {
    const palette = new Palette({
      root: () => this.ctx.workspaceRoot ?? this.fileTree.getRoot(),
      origin: () => this.tabs.getOrigin(),
      showHidden: () => this.fileTree.isShowHidden(),
      listFiles: (root, hidden, onPartial) =>
        api.listWorkspaceFilesStream(root, hidden, onPartial ?? (() => {})),
      openFile: (path) => this.openFile(path),
      // No editor groups yet, so "to the side" = open and show the split.
      openToSide: async (path) => {
        await this.openFile(path);
        this.setViewMode('split');
      },
      activePath: () => this.tabs.activeTab()?.path ?? null,
      gotoLine: (line) => {
        this.editor.gotoLine(line);
        this.panes.focusEditor();
      },
      lineCount: () => (this.tabs.activeTab() ? this.editor.getLineCount() : 0),
    });
    for (const path of this.config.last_open_files) palette.noteOpened(path, LOCAL_ORIGIN);
    // Same rule as the backend cache (file_index.rs), see changesFileList.
    this.ctx.listenTauri<FsChange[]>('watcher://changes', (e) => {
      if (changesFileList(e.payload)) palette.invalidateFiles();
    });
    return palette;
  }

  /** The built-in palette commands (app/builtin-commands.ts). */
  private registerCommands(): void {
    commands.register(...this.diff.reviewCommands());
    // #66: "Open recent: …" commands, marked when open in a window. The
    // marks follow other windows, so refresh whenever this one gains focus.
    const recentCmds = new RecentFolderCommands(
      commands,
      () => this.ctx.config.recent_folders ?? [],
      (spec) => this.openFolder(spec),
    );
    void recentCmds.refresh();
    this.refreshRecents = () => {
      void recentCmds.refresh();
      this.welcome.refreshMarks();
    };
    void onWindowFocus(() => this.refreshRecents());
    // Track window focus state for terminal notifications (#205).
    void onWindowFocusChange((focused) => {
      this.cockpit.setTerminalWindowFocused(focused);
    });
    registerBuiltinCommands(commands, {
      bus: this.bus,
      tabs: this.tabs,
      root: () => this.ctx.workspaceRoot ?? this.fileTree.getRoot(),
      hasFolder: () => this.ctx.workspaceRoot !== null,
      setViewMode: (mode) => this.setViewMode(mode),
      // "Show", not toggle: a view that is already open stays open.
      showSidebarView: (view) => {
        this.focusMode.exit();
        if (this.fileTree.isVisible() && this.activityBar.getView() === view) {
          if (view === 'search') this.searchView.focus();
        } else {
          this.activityBar.request(view, 'click');
        }
      },
      openLinePrompt: () => this.palette.open('line'),
      openFolderInNewWindow: () => void this.workspace.openFolderDialog({ newWindow: true }),
      toggleHtmlScripts: () => this.htmlScripts.toggle(false),
      checkForUpdates: () => void this.updates.check(true),
      terminal: {
        isVisible: () => this.cockpit.isVisible(),
        split: (dir) => this.cockpit.splitTerminal(dir),
        closePane: () => this.cockpit.closeTerminalPane(),
        focusPane: (delta) => this.cockpit.focusTerminalPane(delta),
      },
    });
  }

  /**
   * Put the active document in one view mode. The palette commands
   * (builtin-commands.ts) call this; it delegates to the per-document view
   * control, which owns the state and ignores a view the file can't show.
   */
  private setViewMode(mode: ViewMode): void {
    this.viewMode.setViewMode(mode);
  }

  private applyTabSwitch(tab: Tab): void {
    const endSwitch = span('tab-switch', tab.title);
    // A tab is active → we're no longer on the welcome screen.
    this.welcome.hide();
    // Close any preview-search widget — its highlights belong to the old
    // document and its search root is about to be replaced.
    this.panes.closeSearch();

    // Always load the editor buffer and preview for the tab — the diff is a
    // third view layered on top of a real file, so the underlying editor
    // state must be current for when the user toggles back to it.
    const endEditor = span('tab-switch:editor');
    this.loadEditorForTab(tab);
    endEditor();
    const endPreview = span('tab-switch:preview-kickoff');
    this.panes.applyPreviewForTab(tab, effectiveView(tab.viewMode, tab.path));
    endPreview();
    this.updateStatusbarForTab(tab);
    this.workspace.updateBaseDirForTab(tab);

    // The tab's own view: Diff shows the diff pane over the editor area (the
    // buffer stays loaded underneath so switching back is instant).
    this.viewMode.applyToActive({ focus: true });
    this.agent.publishSoon();
    endSwitch();
  }

  private loadEditorForTab(tab: Tab): void {
    if (!this.editor.restoreStateFor(tab.id)) {
      this.editor.loadFresh(tab.content, tab.path);
    }
    this.toolbar.setFileType(tab.path);
  }

  private updateStatusbarForTab(tab: Tab): void {
    this.statusbar.setActiveFile(tab.path, tab.title);
    this.statusbar.updateModified(tab.modified);
    this.statusbar.updateCounts(
      this.editor.getWordCount(),
      this.editor.getLineCount(),
      this.editor.getCharCount(),
      this.editor.getSelectedCharCount(),
    );
  }

  /** Remote sessions (remote.ts): base dir that the status bar shortens
   *  file paths against while an SSH workspace is open. */
  setRemotePathBase(base: string | null): void {
    this.statusbar.setPathBase(base);
  }

  /** Auto-update (updater.ts): quiet startup check + the menu item. The
   *  relaunch runs the same unsaved-changes flow and teardown as Quit. */
  private initUpdates(): void {
    this.updates = new UpdateManager({
      config: this.config,
      saveConfig: () => this.debouncedSaveConfig(),
      resolveUnsaved: () => this.lifecycle.resolveBeforeRestart(),
      beforeRestart: () => this.lifecycle.prepareExit(),
    });
    // Dev builds (`tauri dev`) skip the automatic check; the menu item works.
    if (!import.meta.env.DEV) this.updates.scheduleStartupCheck();
  }

  /** Open the settings modal, persisting any change and applying it live.
   *  With a section, open (never toggle closed) scrolled to it. */
  private openSettings(section?: 'agents'): void {
    const host = {
      config: this.config,
      userRun: {
        view: () => this.userRun.view,
        saveCommands: async (cmds: UserCommand[]) => { await this.userRun.saveCommands(cmds); },
        saveHooks: async (hooks: SaveHook[]) => { await this.userRun.saveHooks(hooks); },
        reload: async () => { await this.userRun.load(); },
        openFile: () => {
          this.settingsDialog.close();
          void this.userRun.openConfigFile();
        },
      },
      onChange: () => {
        this.cockpit.applySettings();
        // Bridge switched off → remove what it already wrote, now.
        if (!this.config.agent_context_enabled) void this.agent.clear();
        else this.agent.publishSoon();
        void this.refreshAgentTools();
        // A committed Settings change is written now, not after the 2 s
        // debounce: quitting (or a crash) right after closing Settings must
        // not lose it.
        this.debouncedSaveConfig.cancel();
        void this.persistConfig();
      },
    };
    if (section) this.settingsDialog.showSection(host, section);
    else this.settingsDialog.toggle(host);
  }

  /** Status bar "Agent tools on/off": the MCP server is serving and the
   *  user allows sharing. */
  private async refreshAgentTools(): Promise<void> {
    const running = await api.mcpServerRunning().catch(() => false);
    this.statusbar.setAgentTools({
      running: running === true,
      // Missing in a partial config = the Rust default (on).
      enabled: this.config.agent_context_enabled !== false,
    });
  }

  /** A window with no file tabs that opens a local folder (Recent folders,
   *  Open Folder, a routed new window) gets that folder's saved tabs back,
   *  as `sparkdown <folder>` does. A window with tabs keeps its own. */
  private async restoreFolderTabs(dir: string): Promise<void> {
    if (this.tabs.getOrigin() !== LOCAL_ORIGIN || this.tabs.getOpenPaths().length > 0) return;
    const saved = await api.folderSession(dir).catch(() => null);
    if (!saved || saved.open_files.length === 0) return;
    await this.documents.restoreTabs(saved.open_files, saved.active_file);
    this.welcome.hide();
    void this.documents.loadRestoredTabs();
  }

  /** The active tab's file, when it is a local file (what restore reopens). */
  private activeLocalPath(): string | null {
    const tab = this.tabs.activeTab();
    return tab?.path && tab.origin === LOCAL_ORIGIN ? tab.path : null;
  }

  private async persistConfig(): Promise<void> {
    // Close Folder (#127) is reloading this window empty: a late save would
    // write the old folder's tabs back into its (dropped) session section.
    if (this.savesSuspended) return;
    try {
      const config: AppConfig = {
        theme: this.theme.getTheme(),
        // Local tabs only: the next launch starts local, so a remote path
        // would be read from this machine's disk.
        last_open_files: this.tabs.getOpenPaths(LOCAL_ORIGIN),
        last_active_file: this.activeLocalPath(),
        recent_folders: this.config.recent_folders,
        terminal_visible: this.cockpit.isVisible(),
        terminal_height: this.cockpit.currentTerminalHeight(),
        terminals_only: this.cockpit.isTerminalsOnly(),
        sidebar_width: this.fileTree.getWidth(),
        sidebar_visible: this.fileTree.isVisible(),
        sidebar_view: this.activityBar.getView(),
        preview_visible: this.viewMode.getDefaultMode() !== 'edit',
        default_view_mode: this.viewMode.getDefaultMode(),
        word_wrap: this.editor.isWordWrapEnabled(),
        show_hidden_files: this.fileTree.isShowHidden(),
        enable_diagrams: this.config.enable_diagrams,
        use_tmux: this.config.use_tmux,
        terminal_scrollback: this.config.terminal_scrollback ?? TERMINAL_SCROLLBACK_DEFAULT,
        terminal_notify: this.config.terminal_notify ?? true,
        terminal_notify_bell: this.config.terminal_notify_bell ?? false,
        agent_context_enabled: this.config.agent_context_enabled,
        agent_args: this.config.agent_args ?? {},
        check_updates_automatically: this.config.check_updates_automatically ?? true,
        last_update_check_ms: this.config.last_update_check_ms ?? 0,
        highest_update_version_seen: this.config.highest_update_version_seen ?? '',
        // Kept current by the cockpit (terminal split layout per workspace).
        terminal_layouts: this.config.terminal_layouts ?? {},
        mcp_install_prompt_dismissed: this.config.mcp_install_prompt_dismissed ?? [],
        mcp_external_agents: this.config.mcp_external_agents ?? false,
        git_background_fetch: this.config.git_background_fetch ?? true,
        git_run_anyway: this.config.git_run_anyway ?? {},
        diff_layout: this.config.diff_layout === 'split' ? 'split' : 'inline',
      };
      await api.saveConfig(config);
      this.configSaveFailures = 0;
    } catch (err) {
      console.error('Failed to save config:', err);
      this.configSaveFailures++;
      if (this.configSaveFailures >= 3) {
        this.configSaveFailures = 0;
        await message(
          'Failed to save preferences after multiple attempts. Your settings may not persist across sessions.',
          { title: 'Settings Error', kind: 'warning' }
        );
      }
    }
  }
}
