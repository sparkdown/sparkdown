import { api, type ChangeStat, type FileLayers, type GitChange, type StageSide } from './api';
import { escapeAttr, escapeHtml, escapeReviewText, hasUnicodeControls } from './utils';
import {
  partitionChanges,
  noiseReasonLabel,
  abridgeHunks,
  isIndentChangeOnly,
  parseHunks,
  type DiffHunk,
  type NoiseReason,
} from './meat';
import { ReviewState, workspaceId } from './review-state';
import { showContextMenu } from './context-menu';
import { openHowFor } from './accept-conflict';

/** How a row was activated: show its diff, or open it in the editor. */
export type OpenHow = 'diff' | 'editor';

export interface ChangesViewOptions {
  /** Machine the repo lives on (null = local): part of the review key. */
  origin?(): string | null;
  /** Pending (not yet reviewed) files in the queue changed. */
  onPending?(pending: number, total: number): void;
  /** Any reviewed mark or the selection changed (diff header re-sync). */
  onReviewChange?(): void;
  /** Reviewed marks store (tests inject one with a fake persistence). */
  review?: ReviewState;
  /** #172: Discard Changes for these repo-relative paths (row icon, context
   *  menu, Discard All). The handler confirms first. */
  onDiscard?(paths: string[]): void;
  /** #172: why Discard is unavailable (remote session), or null. */
  discardDisabledReason?(): string | null;
  /** Accept ours or theirs for one conflicted file (the handler confirms). */
  onAcceptConflict?(path: string, side: 'ours' | 'theirs'): void;
  /** Why Accept ours / theirs is unavailable (remote session), or null. */
  acceptDisabledReason?(): string | null;
}

/** Outcome of one status + stats load. */
type LoadResult = 'ok' | 'stale' | 'error' | 'no-root' | 'no-repo';

const STATUS_LETTER: Record<GitChange['status'], string> = {
  modified: 'M',
  added: 'A',
  deleted: 'D',
  renamed: 'R',
  untracked: 'U',
  conflicted: 'C',
};

const CHECK_SVG =
  '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3.5" aria-hidden="true"><path d="m5 12 5 5 9-10"/></svg>';
/** Discard (undo arrow). */
const DISCARD_SVG =
  '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 14 4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/></svg>';
const CARET_SVG =
  '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" aria-hidden="true"><path d="m9 6 6 6-6 6"/></svg>';

/** More files than this: the meter is one continuous bar, not segments. */
const MAX_METER_SEGMENTS = 48;

/**
 * Changes view — the review queue (docs/ui-revamp, item 7): "what did my
 * agent just change, and what have I read?" Lists the git working-tree
 * changes with a per-file reviewed checkbox, +/− counts and a progress
 * meter; "Worth reading" first, generated/vendored files folded into a
 * collapsed "Probably noise" group (the meat heuristic).
 *
 * The queue (counts, meter, badge) is the "Worth reading" group; when only
 * noise changed, the noise files are the queue. Reviewed marks are keyed by
 * path + change fingerprint (review-state.ts), so a file that changes again
 * after review is pending again. Read-only; git-backed; refreshed by the
 * filesystem watcher.
 */
export class ChangesView {
  private listEl: HTMLElement;
  private root: string | null = null;
  /** The repo's top-level dir from the last git status. Change paths are
   *  relative to this — NOT to `root`, which may be a subdirectory of the
   *  repo (the sidebar re-roots to an opened file's parent). */
  private repoRoot: string | null = null;
  private onOpen: (path: string, status: GitChange['status'], how: OpenHow) => void;
  private lastChanges: GitChange[] = [];
  /** "merge", "rebase", or "other" when unmerged files are present. */
  private conflictOp: string | null = null;
  /** Untracked nested repos (folders, #47): listed, never opened or queued. */
  private nestedRepos: GitChange[] = [];
  private stats = new Map<string, ChangeStat>();
  /** path → fingerprint of the current change (review key). */
  private prints = new Map<string, string>();
  /** The selected row (the file the diff pane follows). */
  private current: string | null = null;
  /** Whether the collapsed "noise" group is expanded. Off by default so the
   *  list reads as a "meat" (reading) view; the user opts into the full list. */
  private showNoise = false;
  private lastLoad: LoadResult = 'no-root';
  readonly review: ReviewState;

  private onStatus: (changes: GitChange[]) => void;
  private readonly opts: ChangesViewOptions;
  /** Bumped every time the root changes. A refresh captures it before its
   *  async gitStatus and drops the result if the root moved on meanwhile, so a
   *  slow status for folder A can't overwrite folder B after an A→B switch. */
  private generation = 0;

  constructor(
    listEl: HTMLElement,
    onOpen: (path: string, status: GitChange['status'], how: OpenHow) => void,
    onStatus: (changes: GitChange[]) => void = () => {},
    opts: ChangesViewOptions = {},
  ) {
    this.listEl = listEl;
    this.onOpen = onOpen;
    this.onStatus = onStatus;
    this.opts = opts;
    this.review = opts.review ?? new ReviewState();
    this.listEl.setAttribute('role', 'listbox');
    this.listEl.setAttribute('aria-label', 'Changed files');
    this.listEl.tabIndex = 0;
    this.listEl.addEventListener('click', (e) => this.onClick(e));
    this.listEl.addEventListener('contextmenu', (e) => this.onContextMenu(e));
    this.listEl.addEventListener('keydown', (e) => {
      if (this.handleKey(e)) {
        e.preventDefault();
        e.stopPropagation();
      }
    });
  }

  setRoot(root: string | null): void {
    if (root === this.root) return;
    this.root = root;
    this.generation++;
  }

  /** Re-query git status and re-render the list. Safe to call frequently. */
  async refresh(): Promise<void> {
    const result = await this.load();
    if (result === 'stale') return;
    this.render();
  }

  /**
   * Refresh the status, stats and pending count (for the badge) without
   * touching the list DOM — cheap enough to run from the watcher even when
   * the Changes panel isn't visible.
   */
  async refreshCount(): Promise<void> {
    await this.load();
  }

  /** git status → numstat/fingerprints → reviewed marks → callbacks. */
  private async load(): Promise<LoadResult> {
    const root = this.root;
    if (!root) {
      this.setChanges(null, [], []);
      return (this.lastLoad = 'no-root');
    }
    const gen = this.generation;
    let status;
    try {
      status = await api.gitStatus(root);
    } catch {
      if (gen !== this.generation) return 'stale'; // root moved on
      this.setChanges(null, [], []);
      return (this.lastLoad = 'error');
    }
    if (gen !== this.generation) return 'stale'; // root moved on
    if (!status.is_repo) {
      this.setChanges(null, [], []);
      return (this.lastLoad = 'no-repo');
    }
    const repoRoot = status.top_level ?? root;
    let stats: ChangeStat[] | null = null;
    const files = status.changes.filter((c) => !c.is_dir);
    if (files.length > 0) {
      try {
        stats = await api.gitChangeStats(repoRoot, files);
      } catch {
        stats = null; // counts unknown; keep the old fingerprints
      }
      if (gen !== this.generation) return 'stale';
    }
    const origin = this.opts.origin?.() ?? null;
    try {
      await this.review.setWorkspace(workspaceId(origin, repoRoot));
    } catch {
      // Marks unavailable: everything reads as pending.
    }
    if (gen !== this.generation) return 'stale';
    this.setChanges(status.top_level, status.changes, stats, status.conflict_op ?? null);
    return (this.lastLoad = 'ok');
  }

  /** Apply a load: stats, fingerprints, reconcile marks, fire callbacks. */
  private setChanges(
    repoRoot: string | null,
    changes: GitChange[],
    stats: ChangeStat[] | null,
    conflictOp: string | null = null,
  ): void {
    this.repoRoot = repoRoot;
    this.conflictOp = changes.some((c) => c.status === 'conflicted') ? conflictOp : null;
    // A folder entry (untracked nested repo) is not a file: it never joins
    // the review queue, the counts, or a tab (#47).
    this.nestedRepos = changes.filter((c) => c.is_dir);
    changes = changes.filter((c) => !c.is_dir);
    this.lastChanges = changes;
    const prevPrints = this.prints;
    this.stats = new Map();
    this.prints = new Map();
    for (const s of stats ?? []) this.stats.set(s.path, s);
    for (const c of changes) {
      const fp =
        this.stats.get(c.path)?.fingerprint ??
        (stats === null ? prevPrints.get(c.path) : undefined) ??
        `${c.status}:unknown`;
      this.prints.set(c.path, fp);
    }
    // Only a load with real fingerprints may drop marks: a failed stats call
    // must not reset the review.
    if (stats !== null || changes.length === 0) {
      if (repoRoot) this.review.reconcile(this.prints);
    }
    if (this.current && !this.prints.has(this.current)) this.current = null;
    this.onStatus(changes);
    this.emitPending();
  }

  private emitPending(): void {
    const queue = this.queueFiles();
    const pending = queue.filter((c) => !this.isReviewed(c.path)).length;
    this.opts.onPending?.(pending, queue.length);
  }

  /** The repo top-level dir change paths are relative to (null off-repo). */
  getRepoRoot(): string | null {
    return this.repoRoot;
  }

  /** "merge", "rebase", or "other" when the list has conflicted files. */
  getConflictOp(): string | null {
    return this.conflictOp;
  }

  /** Whether `path` is currently untracked (governs how to fetch its diff). */
  isUntracked(path: string): boolean {
    return this.lastChanges.some((c) => c.path === path && c.status === 'untracked');
  }

  // --- Queue model --------------------------------------------------------

  /** A changed file by repo-relative path. */
  change(path: string): GitChange | undefined {
    return this.lastChanges.find((c) => c.path === path);
  }

  /** Line counts for `path` (null when unknown). */
  statFor(path: string): ChangeStat | null {
    return this.stats.get(path) ?? null;
  }

  isReviewed(path: string): boolean {
    const fp = this.prints.get(path);
    return fp !== undefined && this.review.isReviewed(path, fp);
  }

  hasChanges(): boolean {
    return this.lastChanges.length > 0;
  }

  getCurrent(): string | null {
    return this.current;
  }

  /** The groups in display order: pending first, reviewed after, each
   *  keeping git's order. */
  groups(): {
    conflicts: GitChange[];
    meat: GitChange[];
    noise: Array<GitChange & { reason: NoiseReason }>;
  } {
    const conflicts = this.lastChanges.filter((c) => c.status === 'conflicted');
    const rest = this.lastChanges.filter((c) => c.status !== 'conflicted');
    const { meat, noise } = partitionChanges(rest);
    const byReview = <T extends GitChange>(list: T[]): T[] => [
      ...list.filter((c) => !this.isReviewed(c.path)),
      ...list.filter((c) => this.isReviewed(c.path)),
    ];
    return { conflicts: byReview(conflicts), meat: byReview(meat), noise: byReview(noise) };
  }

  /** The files the counts, meter and badge are about. */
  private queueFiles(): GitChange[] {
    const { conflicts, meat, noise } = this.groups();
    const main = [...conflicts, ...meat];
    return main.length > 0 ? main : noise;
  }

  /** Files j/k walk through: the visible rows (noise only when expanded,
   *  or when the selection is inside it). */
  navOrder(): GitChange[] {
    const { conflicts, meat, noise } = this.groups();
    const main = [...conflicts, ...meat];
    const inNoise = this.current !== null && noise.some((c) => c.path === this.current);
    return this.showNoise || inNoise || main.length === 0 ? [...main, ...noise] : main;
  }

  /** Select `path` (no open). Re-renders the selection only. */
  select(path: string | null): void {
    if (path !== null && !this.prints.has(path)) return;
    if (this.current === path) return;
    this.current = path;
    this.syncSelection();
    this.opts.onReviewChange?.();
  }

  /** Where the queue would start: the current file, else the first pending,
   *  else the first file. */
  startFile(): string | null {
    if (this.current) return this.current;
    const order = this.navOrder();
    return (order.find((c) => !this.isReviewed(c.path)) ?? order[0])?.path ?? null;
  }

  /** Move the selection by `delta` rows from `from` (default: the current
   *  file) and open it. Returns the new path, or null at either end. */
  move(delta: 1 | -1, from: string | null = this.current): string | null {
    const order = this.navOrder();
    if (order.length === 0) return null;
    const idx = from ? order.findIndex((c) => c.path === from) : -1;
    const next = idx === -1 ? (delta === 1 ? 0 : order.length - 1) : idx + delta;
    const target = order[next];
    if (!target) return null;
    this.select(target.path);
    this.onOpen(target.path, target.status, openHowFor(target.status));
    return target.path;
  }

  /** Set the reviewed mark of `path` (default: the current file). */
  setReviewed(path: string | null, reviewed: boolean): void {
    if (!path) return;
    const fp = this.prints.get(path);
    if (fp === undefined) return;
    this.review.set(path, fp, reviewed);
    this.afterReviewChange();
  }

  toggleReviewed(path: string | null = this.current): void {
    if (!path) return;
    this.setReviewed(path, !this.isReviewed(path));
  }

  /**
   * Space: mark `path` (default: current) reviewed and open the next pending
   * file after it in the queue (wrapping), or stay put when none is left.
   * Returns the file opened next, or null.
   */
  markReviewedAndNext(path: string | null = this.current): string | null {
    const target = path ?? this.startFile();
    if (!target) return null;
    const order = this.navOrder();
    const idx = order.findIndex((c) => c.path === target);
    const rotated = idx === -1 ? order : [...order.slice(idx + 1), ...order.slice(0, idx)];
    const next = rotated.find((c) => c.path !== target && !this.isReviewed(c.path)) ?? null;
    this.setReviewed(target, true);
    if (!next) {
      this.select(target);
      return null;
    }
    this.select(next.path);
    this.onOpen(next.path, next.status, openHowFor(next.status));
    return next.path;
  }

  /** Mark every changed file reviewed (Changes: Mark all as reviewed). */
  markAllReviewed(): void {
    for (const c of this.lastChanges) {
      const fp = this.prints.get(c.path);
      if (fp !== undefined) this.review.set(c.path, fp, true);
    }
    this.afterReviewChange();
  }

  /** Drop every mark (Changes: Reset review). */
  resetReview(): void {
    this.review.clear();
    this.afterReviewChange();
  }

  private afterReviewChange(): void {
    if (this.lastLoad === 'ok' && this.lastChanges.length > 0) this.renderList();
    this.emitPending();
    this.opts.onReviewChange?.();
  }

  /** Open `path` (default: current) as a diff or in the editor. */
  open(how: OpenHow, path: string | null = this.current ?? this.startFile()): void {
    const c = path ? this.change(path) : undefined;
    if (!c) return;
    this.select(c.path);
    this.onOpen(c.path, c.status, how);
  }

  /**
   * Review keys (the list and the diff pane; never the editor/terminal):
   * ↓/↑ move and open (j/k also work, vim-style, but are not advertised),
   * Space toggles: a pending file is marked reviewed and the next pending
   * one opens; a reviewed file goes back to pending and stays selected.
   * Enter opens the diff, Shift+Enter opens the editor at the first changed
   * line. Returns true when the key was handled.
   */
  handleKey(e: KeyboardEvent, opts: { enter?: boolean } = {}): boolean {
    if (e.metaKey || e.ctrlKey || e.altKey) return false;
    // #172: the Menu key / Shift+F10 on the focused list asks to discard the
    // selected file (the confirmation dialog is the keyboard-safe step; the
    // mouse context menu has no keyboard navigation).
    if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) {
      const inList = !!e.target && e.target instanceof Node && this.listEl.contains(e.target);
      if (!inList || !this.opts.onDiscard || !this.current) return false;
      this.requestDiscard([this.current]);
      return true;
    }
    const t = e.target as HTMLElement | null;
    if (t && (t.closest?.('input, textarea, select, [contenteditable="true"]') || t.isContentEditable))
      return false;
    if (t && t !== this.listEl && t.tagName === 'BUTTON' && (e.key === ' ' || e.key === 'Enter'))
      return false; // let a focused button activate itself
    if (!this.hasChanges()) return false;
    switch (e.key) {
      case 'j':
      case 'ArrowDown':
        if (e.shiftKey) return false;
        this.move(1);
        return true;
      case 'k':
      case 'ArrowUp':
        if (e.shiftKey) return false;
        this.move(-1);
        return true;
      case ' ': {
        const cur = this.current ?? this.startFile();
        if (cur && this.isReviewed(cur)) this.setReviewed(cur, false);
        else this.markReviewedAndNext();
        return true;
      }
      case 'Enter':
        if (opts.enter === false && !e.shiftKey) return false;
        this.open(e.shiftKey ? 'editor' : 'diff');
        return true;
      default:
        return false;
    }
  }

  // --- Rendering ----------------------------------------------------------

  private onClick(e: MouseEvent): void {
    const target = e.target as HTMLElement;
    if (target.closest('.changes-noise-toggle')) {
      this.showNoise = !this.showNoise;
      this.renderList();
      return;
    }
    const row = target.closest<HTMLElement>('.change-row');
    const path = row?.dataset.path;
    if (!row || !path) return;
    if (target.closest('.change-discard')) {
      e.stopPropagation();
      this.requestDiscard([path]);
      return;
    }
    const accept = target.closest<HTMLElement>('.change-accept');
    if (accept) {
      e.stopPropagation();
      const side = accept.dataset.side === 'theirs' ? 'theirs' : 'ours';
      this.opts.onAcceptConflict?.(path, side);
      return;
    }
    if (target.closest('.change-check')) {
      this.toggleReviewed(path);
      return;
    }
    this.select(path);
    const status = row.dataset.status as GitChange['status'];
    this.onOpen(path, status, openHowFor(status));
  }

  /** Right-click a file row → Accept / Mark as pending and Revert / Discard Changes… */
  private onContextMenu(e: MouseEvent): void {
    const row = (e.target as HTMLElement).closest<HTMLElement>('.change-row');
    const path = row?.dataset.path;
    if (this.opts.onDiscard && !row && e.target === this.listEl) {
      // Keyboard-initiated (Menu key / Shift+F10 on the list): handleKey
      // already asked for the selected file; don't open a mouse menu too.
      e.preventDefault();
      return;
    }
    if (!row || !path) return;
    e.preventDefault();
    const reason = this.opts.discardDisabledReason?.() ?? null;
    const change = this.change(path);
    const reviewed = this.isReviewed(path);
    const items = [
      {
        label: reviewed ? 'Mark as pending' : 'Accept (mark reviewed)',
        onClick: () => this.toggleReviewed(path),
      },
    ];
    if (change?.status === 'conflicted' && this.opts.onAcceptConflict) {
      const blocked = this.opts.acceptDisabledReason?.() ?? null;
      items.push(
        {
          label: blocked ? 'Accept ours (not available in remote sessions)' : 'Accept ours…',
          onClick: () => this.opts.onAcceptConflict?.(path, 'ours'),
        },
        {
          label: blocked ? 'Accept theirs (not available in remote sessions)' : 'Accept theirs…',
          onClick: () => this.opts.onAcceptConflict?.(path, 'theirs'),
        },
      );
    }
    if (this.opts.onDiscard) {
      items.push({
        label: reason ? 'Revert / Discard Changes… (not available in remote sessions)' : 'Revert / Discard Changes…',
        onClick: () => this.requestDiscard([path]),
      });
    }
    showContextMenu(e.clientX, e.clientY, items);
  }

  /** Discard these files (the handler confirms first, or explains why it
   *  can't in a remote session). */
  requestDiscard(paths: string[]): void {
    const live = paths.filter((p) => this.change(p));
    if (live.length > 0) this.opts.onDiscard?.(live);
  }

  /** Discard All: every changed file (never nested repos / folders). */
  discardAll(): void {
    this.requestDiscard(this.lastChanges.map((c) => c.path));
  }

  private render(): void {
    switch (this.lastLoad) {
      case 'no-root':
        return this.renderEmpty('Open a folder to see changes.');
      case 'error':
        return this.renderEmpty('Could not read git status.');
      case 'no-repo':
        return this.renderEmpty('This folder is not a git repository.');
      default:
        if (this.lastChanges.length === 0 && this.nestedRepos.length === 0)
          return this.renderEmpty('No changes. Working tree is clean.');
        this.renderList();
    }
  }

  private renderEmpty(msg: string): void {
    this.listEl.removeAttribute('aria-activedescendant');
    this.listEl.innerHTML = `<div class="changes-empty">${escapeHtml(msg)}</div>`;
  }

  private renderList(): void {
    const { conflicts, meat, noise } = this.groups();
    const queue = this.queueFiles();
    const reviewed = queue.filter((c) => this.isReviewed(c.path)).length;
    const parts: string[] = queue.length > 0 ? [this.renderSummary(queue, reviewed)] : [];

    if (conflicts.length > 0) {
      const left = conflicts.length - conflicts.filter((c) => this.isReviewed(c.path)).length;
      parts.push(
        `<div class="changes-group-h">Conflicted <span class="changes-group-count">${left === 0 ? 'all reviewed' : `${left} left`}</span></div>`,
      );
      parts.push(conflicts.map((c) => this.renderRow(c)).join(''));
    }

    if (meat.length > 0) {
      const left = meat.length - meat.filter((c) => this.isReviewed(c.path)).length;
      parts.push(
        `<div class="changes-group-h">Worth reading <span class="changes-group-count">${left === 0 ? 'all reviewed' : `${left} left`}</span></div>`,
      );
      parts.push(meat.map((c) => this.renderRow(c)).join(''));
    } else if (noise.length > 0) {
      parts.push(
        `<div class="changes-empty changes-empty-inline">Only generated / dependency files changed.</div>`,
      );
    }

    if (noise.length > 0) {
      const open = this.showNoise || meat.length === 0;
      parts.push(
        `<button type="button" class="changes-noise-toggle changes-group-h" aria-expanded="${open}" title="${escapeHtml(summarizeNoise(noise))}">` +
          `<span class="changes-noise-caret${open ? ' open' : ''}">${CARET_SVG}</span>` +
          `<span class="changes-noise-label">Probably noise</span>` +
          `<span class="changes-group-count">${noise.length}</span>` +
          `</button>`,
      );
      if (open) {
        parts.push(
          `<div class="changes-noise-group">${noise.map((c) => this.renderRow(c, true)).join('')}</div>`,
        );
      }
    }
    if (this.nestedRepos.length > 0) {
      parts.push(
        `<div class="changes-group-h">Nested repositories <span class="changes-group-count">${this.nestedRepos.length}</span></div>`,
      );
      parts.push(this.nestedRepos.map((c) => this.renderFolderRow(c)).join(''));
    }
    this.listEl.innerHTML = parts.join('');
    this.syncSelection();
  }

  /** "3 / 7 reviewed", the meter, the key hints. */
  private renderSummary(queue: GitChange[], reviewed: number): string {
    const total = queue.length;
    const pending = total - reviewed;
    const again = this.review.changedAgainCount();
    const sub =
      pending === 0
        ? 'All caught up'
        : again > 0
          ? `${again} changed again since you reviewed ${again === 1 ? 'it' : 'them'}`
          : 'Changed since you last looked';
    const currentPending =
      this.current !== null &&
      queue.some((c) => c.path === this.current) &&
      !this.isReviewed(this.current);
    let meter: string;
    if (total <= MAX_METER_SEGMENTS) {
      const segs: string[] = [];
      for (let i = 0; i < reviewed; i++) segs.push('<i class="done"></i>');
      if (currentPending) segs.push('<i class="now"></i>');
      const rest = pending - (currentPending ? 1 : 0);
      for (let i = 0; i < rest; i++) segs.push('<i></i>');
      meter = segs.join('');
    } else {
      // Too many files for readable segments: one proportional bar.
      const now = currentPending ? 1 : 0;
      meter =
        `<i class="done" style="flex:${reviewed}"></i>` +
        (now ? `<i class="now" style="flex:1"></i>` : '') +
        `<i style="flex:${pending - now}"></i>`;
    }
    return (
      `<div class="changes-review">` +
      `<div class="changes-review-top"><strong>${reviewed}<span> / ${total} reviewed</span></strong></div>` +
      `<small class="changes-review-sub">${escapeHtml(sub)}</small>` +
      `<div class="changes-meter" role="progressbar" aria-label="Reviewed files" aria-valuemin="0" aria-valuemax="${total}" aria-valuenow="${reviewed}">${meter}</div>` +
      `<div class="changes-keys" aria-hidden="true"><span><kbd>↑</kbd><kbd>↓</kbd> move</span><span><kbd>Space</kbd> reviewed</span><span><kbd>↩</kbd> open</span></div>` +
      `</div>`
    );
  }

  /** An untracked nested repo: a folder row like git's own `?? proj/`. It
   *  has no data-path, so it is not selectable and never opens a tab. */
  private renderFolderRow(c: GitChange): string {
    const name = c.path.split('/').pop() ?? c.path;
    const dir = c.path.slice(0, c.path.length - name.length).replace(/\/$/, '');
    const title = `${c.path}/ is a separate git repository (untracked here). Open it as its own folder to review its changes.`;
    return (
      `<div class="change-row change-row-folder" aria-disabled="true" title="${escapeReviewText(title)}">` +
      `<span class="change-check"></span>` +
      `<span class="change-badge change-${c.status}">${STATUS_LETTER[c.status]}</span>` +
      `<span class="change-file"><b class="change-name">${escapeReviewText(name)}/</b>` +
      (dir ? `<em class="change-dir">${escapeReviewText(dir)}</em>` : '') +
      `</span>` +
      `<span class="change-counts"><span class="change-bin">repo</span></span>` +
      `</div>`
    );
  }

  /** One file row. `noise` rows are shorter and recessive. */
  private renderRow(c: GitChange, noise = false): string {
    const reviewed = this.isReviewed(c.path);
    const again = !reviewed && this.review.isChangedAgain(c.path);
    const name = c.path.split('/').pop() ?? c.path;
    const dir = c.path.slice(0, c.path.length - name.length).replace(/\/$/, '');
    const stat = this.stats.get(c.path);
    let counts = '';
    if (stat?.binary) counts = '<span class="change-bin">bin</span>';
    else if (stat) {
      const adds = stat.adds ?? 0;
      const dels = stat.dels ?? 0;
      counts =
        (adds > 0 ? `<span class="change-adds">+${adds}</span>` : '') +
        (adds > 0 && dels > 0 ? ' ' : '') +
        (dels > 0 ? `<span class="change-dels">−${dels}</span>` : '');
    }
    const cls = [
      'change-row',
      noise ? 'change-row-noise' : '',
      reviewed ? 'reviewed' : '',
      again ? 'changed-again' : '',
      c.status === 'conflicted' && this.opts.onAcceptConflict ? 'change-row-conflict' : '',
    ]
      .filter(Boolean)
      .join(' ');
    const title = again ? `${c.path} — changed since you reviewed it` : c.path;
    const bidi = hasUnicodeControls(c.path) ? ' change-row-bidi' : '';
    const rowCls = [cls, bidi].filter(Boolean).join(' ');
    return (
      // `data-path` must stay the real path so the row acts on the file git
      // actually tracks; the visible name/dir are rendered through
      // `escapeReviewText` so a U+202E in the name cannot show one extension
      // while the row opens / discards another.
      `<div class="${rowCls}" role="option" aria-selected="false" data-path="${escapeAttr(c.path)}" data-status="${c.status}" title="${escapeReviewText(title)}">` +
      `<span class="change-check" role="checkbox" aria-checked="${reviewed}" aria-label="Reviewed" title="${reviewed ? 'Accepted — mark as pending' : 'Accept and mark reviewed (Space)'}">${reviewed ? CHECK_SVG : ''}</span>` +
      `<span class="change-badge change-${c.status}">${STATUS_LETTER[c.status]}</span>` +
      `<span class="change-file"><b class="change-name">${escapeReviewText(name)}</b>` +
      (dir ? `<em class="change-dir">${escapeReviewText(dir)}</em>` : '') +
      `</span>` +
      `<span class="change-counts">${counts}${layerBadge(c)}</span>` +
      this.renderAcceptButtons(c) +
      this.renderDiscardButton(c) +
      `</div>`
    );
  }

  /** Accept ours / Accept theirs on a conflicted row. */
  private renderAcceptButtons(c: GitChange): string {
    if (c.status !== 'conflicted' || !this.opts.onAcceptConflict) return '';
    const reason = this.opts.acceptDisabledReason?.() ?? null;
    const ours = reason ?? 'Accept ours (this side of the conflict)';
    const theirs = reason ?? 'Accept theirs (the other side of the conflict)';
    const dis = reason ? ' aria-disabled="true"' : '';
    // One wrapper so both buttons share a second line under the name; side
    // by side in the row's grid they ran past its columns and wrapped onto
    // the next row.
    return (
      `<span class="change-accepts">` +
      `<button type="button" class="change-accept" data-side="ours" tabindex="-1" title="${escapeHtml(ours)}" aria-label="${escapeReviewText(`Accept ours for ${c.path}`)}"${dis}>Ours</button>` +
      `<button type="button" class="change-accept" data-side="theirs" tabindex="-1" title="${escapeHtml(theirs)}" aria-label="${escapeReviewText(`Accept theirs for ${c.path}`)}"${dis}>Theirs</button>` +
      `</span>`
    );
  }

  /** The row's hover Discard icon (#172); disabled with the reason remotely. */
  private renderDiscardButton(c: GitChange): string {
    if (!this.opts.onDiscard) return '';
    const reason = this.opts.discardDisabledReason?.() ?? null;
    const title = reason ?? 'Revert / Discard Changes… (Shift+F10 on the selected file)';
    return (
      `<button type="button" class="change-discard" tabindex="-1" title="${escapeHtml(title)}" aria-label="${escapeReviewText(`Discard changes in ${c.path}`)}"${reason ? ' aria-disabled="true"' : ''}>` +
      DISCARD_SVG +
      `</button>`
    );
  }

  /** Reflect `current` on the rows (and the meter's "now" segment). */
  private syncSelection(): void {
    let activeId: string | null = null;
    const rows = this.listEl.querySelectorAll<HTMLElement>('.change-row');
    rows.forEach((el, i) => {
      const on = el.dataset.path === this.current;
      el.classList.toggle('current', on);
      el.setAttribute('aria-selected', String(on));
      el.id = `change-row-${i}`;
      if (on) {
        activeId = el.id;
        el.scrollIntoView?.({ block: 'nearest' });
      }
    });
    if (activeId) this.listEl.setAttribute('aria-activedescendant', activeId);
    else this.listEl.removeAttribute('aria-activedescendant');
    // The meter's "now" segment tracks the selection.
    const summary = this.listEl.querySelector('.changes-review');
    if (summary && this.lastLoad === 'ok') {
      const queue = this.queueFiles();
      const reviewed = queue.filter((c) => this.isReviewed(c.path)).length;
      const tmp = document.createElement('div');
      tmp.innerHTML = this.renderSummary(queue, reviewed);
      const fresh = tmp.firstElementChild;
      if (fresh) summary.replaceWith(fresh);
    }
  }
}

/** A compact reason summary for the noise group header, e.g.
 *  "dependency, lockfile" — the distinct reasons, most common first. */
function summarizeNoise(noise: ReadonlyArray<{ reason: NoiseReason }>): string {
  const counts = new Map<NoiseReason, number>();
  for (const n of noise) counts.set(n.reason, (counts.get(n.reason) ?? 0) + 1);
  return [...counts.entries()]
    .sort((a, b) => b[1] - a[1])
    .slice(0, 3)
    .map(([reason]) => noiseReasonLabel(reason))
    .join(', ');
}

// --- Diff rendering ---------------------------------------------------------

/** Is this line part of git's file-header preamble (dropped from the render —
 *  the panel already names the file)? Only meaningful for lines that appear
 *  BEFORE the first `@@` hunk header: inside a hunk body every line carries a
 *  `+`, `-` or space marker and a content line such as `-- comment` is emitted
 *  by git as `--- comment`, which would collide with the `--- ` / `+++ ` file
 *  header tests. The caller must therefore only apply this to the preamble
 *  section (see `stripPreamble`). */
function isPreamble(line: string): boolean {
  return (
    line.startsWith('diff --git') ||
    line.startsWith('index ') ||
    line.startsWith('--- ') ||
    line.startsWith('+++ ') ||
    line.startsWith('new file') ||
    line.startsWith('deleted file') ||
    line.startsWith('old mode') ||
    line.startsWith('new mode') ||
    line.startsWith('similarity ') ||
    line.startsWith('rename ')
  );
}

/** Split `diff` on newlines and drop git's file-header preamble, defined as
 *  the lines BEFORE the first `@@` hunk header. Everything from the first
 *  `@@` onward (headers and hunk bodies) is preserved verbatim so a content
 *  line that happens to start with `-- ` or `++ ` (rendered by git as
 *  `--- ...` / `+++ ...`) is never dropped. Lines inside the leading
 *  preamble that do not match `isPreamble` (e.g. a stray blank) are kept so
 *  nothing gets quietly discarded. */
function stripPreamble(diff: string): string[] {
  const lines = diff.split('\n');
  let firstHunk = -1;
  for (let i = 0; i < lines.length; i++) {
    if (lines[i].startsWith('@@')) {
      firstHunk = i;
      break;
    }
  }
  if (firstHunk < 0) {
    // No hunk header at all — the whole input is preamble/noise. Still filter
    // the recognised header lines so a bare `diff --git` block renders empty.
    return lines.filter((l) => !isPreamble(l));
  }
  const head = lines.slice(0, firstHunk).filter((l) => !isPreamble(l));
  return head.concat(lines.slice(firstHunk));
}

/** Classify one unified-diff body line for rendering. */
function classifyDiffLine(
  line: string,
): { kind: 'meta'; text: string } | { kind: 'line'; cls: string; mark: string; text: string } {
  if (line.startsWith('+')) return { kind: 'line', cls: 'diff-add', mark: '+', text: line.slice(1) };
  if (line.startsWith('-')) return { kind: 'line', cls: 'diff-del', mark: '−', text: line.slice(1) };
  if (line.startsWith('\\')) return { kind: 'meta', text: line };
  return { kind: 'line', cls: 'diff-context', mark: ' ', text: line.slice(1) };
}

/** Render one diff body line (add / del / context) to HTML. The +/− marker
 *  sits in its own gutter span; the text keeps its indentation. */
function renderDiffLine(line: string): string {
  const classified = classifyDiffLine(line);
  if (classified.kind === 'meta') {
    // "\ No newline at end of file"
    return `<div class="diff-line diff-meta">${escapeReviewText(classified.text)}</div>`;
  }
  const { cls, mark, text } = classified;
  // Neutralise Unicode bidi overrides and invisible formatting characters in
  // diff text so the reviewer sees exactly what git stored, not what the bidi
  // algorithm redraws. A warning class on the line lets the stylesheet badge
  // it for extra visibility.
  const flagged = hasUnicodeControls(text) ? ' diff-line-bidi' : '';
  return (
    `<div class="diff-line ${cls}${flagged}"><span class="diff-mark" aria-hidden="true" data-find-skip>${mark}</span>` +
    `<span class="diff-text">${escapeReviewText(text) || '&nbsp;'}</span></div>`
  );
}

/** How the file diff is laid out. */
export type DiffLayout = 'inline' | 'split';

/** Read a stored layout preference; anything other than "split" is inline. */
export function parseDiffLayout(value: unknown): DiffLayout {
  return value === 'split' ? 'split' : 'inline';
}

/** One side of a side-by-side row. */
interface SplitSide {
  /** Unified-diff line including its marker, or null when this side is empty. */
  line: string | null;
  /** 1-based line number on this side, or null. */
  lineNo: number | null;
  /** A `\\ No newline…` marker that follows this side, if any. */
  meta?: string;
}

/** One aligned row in a side-by-side hunk. */
export interface SplitRow {
  left: SplitSide;
  right: SplitSide;
  /** New-file line "Open in editor" jumps to for this row (always ≥ 1). */
  openLine: number;
}

/**
 * Pair a hunk's lines into side-by-side rows: context on both sides, then
 * each run of removals and additions zipped so a changed line sits across
 * from its replacement, with leftover lines opposite an empty cell.
 */
export function alignHunkRows(hunk: DiffHunk): SplitRow[] {
  const parsed = parseHunkHeader(hunk.header);
  let oldLine = parsed?.oldStart ?? 1;
  let newLine = parsed?.newStart ?? 1;
  const rows: SplitRow[] = [];
  const lines = hunk.lines;
  let i = 0;

  const takeMeta = (): string | undefined => {
    if (i < lines.length && lines[i].startsWith('\\')) return lines[i++];
    return undefined;
  };

  while (i < lines.length) {
    const raw = lines[i];
    if (raw.startsWith('\\')) {
      const meta = lines[i++];
      const last = rows[rows.length - 1];
      if (last) {
        if (last.right.line != null) last.right.meta = last.right.meta ?? meta;
        else if (last.left.line != null) last.left.meta = last.left.meta ?? meta;
        else last.right.meta = meta;
      } else {
        rows.push({
          left: { line: null, lineNo: null },
          right: { line: null, lineNo: null, meta },
          openLine: Math.max(1, newLine),
        });
      }
      continue;
    }
    if (raw.startsWith('+') || raw.startsWith('-')) {
      const dels: SplitSide[] = [];
      const adds: SplitSide[] = [];
      while (i < lines.length && (lines[i].startsWith('+') || lines[i].startsWith('-'))) {
        if (lines[i].startsWith('-')) {
          const side: SplitSide = { line: lines[i++], lineNo: oldLine++ };
          const meta = takeMeta();
          if (meta) side.meta = meta;
          dels.push(side);
        } else {
          const side: SplitSide = { line: lines[i++], lineNo: newLine++ };
          const meta = takeMeta();
          if (meta) side.meta = meta;
          adds.push(side);
        }
      }
      const upcoming = Math.max(1, newLine);
      const n = Math.max(dels.length, adds.length);
      for (let j = 0; j < n; j++) {
        const left = dels[j] ?? { line: null, lineNo: null };
        const right = adds[j] ?? { line: null, lineNo: null };
        rows.push({ left, right, openLine: right.lineNo ?? upcoming });
      }
      continue;
    }
    i++;
    const left: SplitSide = { line: raw, lineNo: oldLine };
    const right: SplitSide = { line: raw, lineNo: newLine };
    const meta = takeMeta();
    if (meta) right.meta = meta;
    const openLine = Math.max(1, newLine);
    oldLine++;
    newLine++;
    rows.push({ left, right, openLine });
  }
  return rows;
}

function renderMetaLine(meta: string): string {
  return `<div class="diff-line diff-meta">${escapeReviewText(meta)}</div>`;
}

/** Line-number gutter, optionally the Open-in-editor control for that row. */
function renderLineNo(
  lineNo: number | null,
  open: boolean,
  openLine: number,
): string {
  if (lineNo == null && !open) return '';
  const n = lineNo ?? openLine;
  if (open) {
    return (
      `<button type="button" class="diff-open-line diff-lnum" data-find-skip data-line="${openLine}" ` +
      `title="Open in editor" aria-label="Open line ${openLine} in editor">${n}</button>`
    );
  }
  return `<span class="diff-lnum" aria-hidden="true" data-find-skip>${n}</span>`;
}

function renderSplitCell(
  side: 'left' | 'right',
  cell: SplitSide,
  openLine: number,
  opts: RenderDiffOptions,
  skipFind: boolean,
): string {
  const canOpen = opts.openInEditor !== false;
  if (cell.line == null) {
    return '<div class="diff-line diff-blank"><span class="diff-text">&nbsp;</span></div>';
  }
  const classified = classifyDiffLine(cell.line);
  if (classified.kind === 'meta') {
    return renderMetaLine(classified.text);
  }
  const { cls, mark, text } = classified;
  const flagged = hasUnicodeControls(text) ? ' diff-line-bidi' : '';
  const skip = skipFind ? ' data-find-skip' : '';
  // Right lines (context or added) open their own new-file line. Left
  // deletions open the place they used to occupy. Left context is not a
  // control: the matching right number is.
  const openBtn = canOpen && (side === 'right' || cls === 'diff-del');
  const target = side === 'right' ? (cell.lineNo ?? openLine) : openLine;
  const lnum = renderLineNo(cell.lineNo, openBtn, target);
  return (
    `<div class="diff-line ${cls}${flagged}"${skip}>${lnum}` +
    `<span class="diff-mark" aria-hidden="true" data-find-skip>${mark}</span>` +
    `<span class="diff-text">${escapeReviewText(text) || '&nbsp;'}</span>` +
    `${cell.meta ? renderMetaLine(cell.meta) : ''}</div>`
  );
}

function renderSplitRow(row: SplitRow, opts: RenderDiffOptions): string {
  const leftSkip = !!row.left.line && !row.left.line.startsWith('+') && !row.left.line.startsWith('-');
  return (
    `<div class="diff-split-row">` +
    renderSplitCell('left', row.left, row.openLine, opts, leftSkip) +
    renderSplitCell('right', row.right, row.openLine, opts, false) +
    `</div>`
  );
}


/** `@@ -a,b +c,d @@ context` → its parts; null for a non-header. */
export function parseHunkHeader(
  header: string,
): { oldStart: number; newStart: number; context: string } | null {
  const m = /^@@+ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@+ ?(.*)$/.exec(header);
  if (!m) return null;
  return { oldStart: Number(m[1]), newStart: Number(m[2]), context: m[3].trim() };
}

/**
 * The new-file line "Open in editor" jumps to for a hunk: its first added
 * line, or, for a pure deletion, the line that now sits where the removed
 * lines were. Context lines before the first change count; removed lines do
 * not (they are not in the new file). Always ≥ 1.
 */
export function firstChangedLine(hunk: DiffHunk): number {
  const h = parseHunkHeader(hunk.header);
  if (!h) return 1;
  let line = h.newStart;
  for (const l of hunk.lines) {
    if (l.startsWith('+') || l.startsWith('-')) break;
    if (!l.startsWith('\\')) line++;
  }
  return Math.max(1, line);
}

/**
 * The nearest markdown heading at or above `line` (1-based) in `content`,
 * e.g. "## Tools"; headings inside fenced code blocks don't count. Null when
 * there is none.
 */
export function nearestHeading(content: string, line: number): string | null {
  const lines = content.split('\n');
  let fence: string | null = null;
  let found: string | null = null;
  const last = Math.min(line, lines.length);
  for (let i = 0; i < last; i++) {
    const l = lines[i].replace(/\r$/, '');
    const f = /^\s{0,3}(`{3,}|~{3,})/.exec(l);
    if (f) {
      if (fence === null) fence = f[1][0];
      else if (f[1][0] === fence) fence = null;
      continue;
    }
    if (fence !== null) continue;
    const h = /^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$/.exec(l);
    if (h) found = `${h[1]} ${h[2]}`;
  }
  if (found && found.length > 72) found = `${found.slice(0, 71)}…`;
  return found;
}

/** What a diff looks like at a glance (for the diff header). */
export interface DiffSummary {
  hunks: number;
  adds: number;
  dels: number;
  /** New-file line of the first change (Shift+Enter target). */
  firstLine: number;
}

export function summarizeDiff(diff: string): DiffSummary {
  const body = stripPreamble(diff);
  const hunks = parseHunks(body).filter((h) => h.header);
  let adds = 0;
  let dels = 0;
  for (const h of hunks) {
    for (const l of h.lines) {
      if (l.startsWith('+')) adds++;
      else if (l.startsWith('-')) dels++;
    }
  }
  return { hunks: hunks.length, adds, dels, firstLine: hunks[0] ? firstChangedLine(hunks[0]) : 1 };
}

export interface RenderDiffOptions {
  /** Reading (meat-abridged, the default) vs full verbatim. */
  reading?: boolean;
  /** Markdown file content (new side): hunk labels use its nearest heading. */
  markdown?: string | null;
  /** Show "Open in editor" per hunk (false for a deleted file). */
  openInEditor?: boolean;
  /** Inline (unified, the default) or side-by-side columns. */
  layout?: DiffLayout;
  /** When set, each hunk gets a Stage or Unstage button for this layer. */
  stage?: {
    side: StageSide;
    fingerprint: string;
    disabledReason?: string | null;
  };
}

/** One hunk as a box: a header (heading or @@ context · line N, plus
 *  "Open in editor") and its lines. */
function renderHunk(hunk: DiffHunk, opts: RenderDiffOptions): string {
  const out: string[] = ['<section class="diff-hunk">'];
  // Reading mode keeps a re-indented hunk visible; say it is only whitespace.
  const note =
    (opts.reading ?? true) && isIndentChangeOnly(hunk)
      ? '<span class="diff-hunk-note">whitespace only</span>'
      : '';
  if (hunk.header) {
    const h = parseHunkHeader(hunk.header);
    const line = firstChangedLine(hunk);
    let label = hunk.header;
    if (h) {
      const heading = opts.markdown != null ? nearestHeading(opts.markdown, line) : null;
      const where = heading ?? (h.context || null);
      label = where ? `${where} · line ${line}` : `line ${line}`;
    }
    const stageBtn = renderStageButton(opts, hunk.header);
    out.push(
      `<div class="diff-hunk-head"><span class="diff-hunk-label" title="${escapeReviewText(hunk.header)}">${escapeReviewText(label)}</span>` +
        note +
        stageBtn +
        (opts.openInEditor !== false && h
          ? `<button type="button" class="diff-open-line" data-line="${line}">Open in editor</button>`
          : '') +
        `</div>`,
    );
  }
  if (!hunk.header && note) out.push(`<div class="diff-hunk-head">${note}</div>`);
  if (opts.layout === 'split') {
    out.push('<div class="diff-split">');
    for (const row of alignHunkRows(hunk)) out.push(renderSplitRow(row, opts));
    out.push('</div>');
  } else {
    for (const line of hunk.lines) out.push(renderDiffLine(line));
  }
  out.push('</section>');
  return out.join('');
}

/**
 * Render a unified-diff string to styled HTML: one box per hunk (header with
 * the nearest heading / @@ context and an "Open in editor" link), then its
 * added/removed/context lines. Kept dependency-free — a small line
 * classifier is all a diff needs, and it keeps the bundle tiny.
 *
 * When `reading` is true (the default — the "meat" reading diff), import-only
 * and whitespace-only hunks are folded away behind a placeholder so only
 * substantive changes show; pass `reading: false` for the full, verbatim diff.
 */
export function renderUnifiedDiff(diff: string, opts: RenderDiffOptions = {}): string {
  const reading = opts.reading ?? true;
  if (!diff.trim()) {
    return '<div class="diff-empty">No textual changes (binary file or identical).</div>';
  }
  const body = stripPreamble(diff);
  // A trailing newline in git's output is not a context line.
  if (body.length > 0 && body[body.length - 1] === '') body.pop();
  const hunks = parseHunks(body);

  if (!reading) {
    const cls = opts.layout === 'split' ? 'diff diff-layout-split' : 'diff';
    return `<div class="${cls}">${hunks.map((h) => renderHunk(h, opts)).join('')}</div>`;
  }

  const parts = abridgeHunks(hunks);
  const anyHunks = parts.some((p) => p.kind === 'hunk');
  const anyOmitted = parts.some((p) => p.kind === 'omitted');
  const cls = opts.layout === 'split' ? 'diff diff-layout-split' : 'diff';
  const out: string[] = [`<div class="${cls}">`];
  // When every hunk is substantive there's nothing to fold, and Reading
  // renders identically to Full — say so, or the toggle looks broken.
  if (anyHunks && !anyOmitted) {
    out.push(
      '<div class="diff-note">Nothing to fold — every change here is substantive, so Reading matches Full.</div>',
    );
  }
  for (const part of parts) {
    if (part.kind === 'hunk') {
      out.push(renderHunk(part.hunk, opts));
    } else {
      const label =
        part.reason === 'import'
          ? `${part.count} import-only ${plural(part.count, 'hunk')} folded`
          : `${part.count} formatting-only ${plural(part.count, 'hunk')} folded`;
      out.push(
        `<div class="diff-omitted" title="Switch to Full to see these">${escapeHtml(label)} — switch to Full to see ${part.count === 1 ? 'it' : 'them'}</div>`,
      );
    }
  }
  // Everything was folded away — tell the reader it's all boilerplate rather
  // than showing a blank pane.
  if (!anyHunks) {
    out.push(
      '<div class="diff-empty">Only imports / formatting changed. Switch to Full to see them.</div>',
    );
  }
  out.push('</div>');
  return out.join('');
}

function plural(n: number, word: string): string {
  return n === 1 ? word : `${word}s`;
}

function renderStageButton(opts: RenderDiffOptions, header: string): string {
  const stage = opts.stage;
  if (!stage || !header) return '';
  const label = stage.side === 'staged' ? 'Unstage' : 'Stage';
  const reason = stage.disabledReason;
  return (
    `<button type="button" class="diff-stage-hunk" data-side="${stage.side}" data-header="${escapeAttr(header)}" data-fp="${escapeAttr(stage.fingerprint)}"` +
    (reason ? ` aria-disabled="true" title="${escapeAttr(reason)}"` : ` title="${label} this hunk"`) +
    `>${label}</button>`
  );
}

/** Counts across both layers, used in the diff header. */
export function summarizeLayers(layers: FileLayers): { hunks: number; adds: number; dels: number; firstLine: number } {
  const a = summarizeDiff(layers.staged);
  const b = summarizeDiff(layers.unstaged);
  return {
    hunks: a.hunks + b.hunks,
    adds: a.adds + b.adds,
    dels: a.dels + b.dels,
    firstLine: b.hunks ? b.firstLine : a.firstLine,
  };
}

/** Staged section above unstaged, each with Stage/Unstage (all and per hunk). */
export function renderLayeredDiff(
  layers: FileLayers,
  opts: Omit<RenderDiffOptions, 'stage'> & { disabledReason?: string | null } = {},
): string {
  const parts: string[] = [];
  const add = (title: string, side: StageSide, diff: string, fp: string, binary: boolean) => {
    if (!binary && !diff.trim()) return;
    const label = side === 'staged' ? 'Unstage all' : 'Stage all';
    const reason = opts.disabledReason;
    const head =
      `<div class="diff-layer-head"><span class="diff-layer-title">${title}</span>` +
      `<button type="button" class="diff-stage-file" data-side="${side}" data-fp="${escapeAttr(fp)}"` +
      (reason ? ` aria-disabled="true" title="${escapeAttr(reason)}"` : ` title="${label} in this file"`) +
      `>${label}</button></div>`;
    const body = binary
      ? '<div class="diff-empty">Binary file — stage or unstage the whole file.</div>'
      : renderUnifiedDiff(diff, {
          reading: opts.reading,
          markdown: opts.markdown,
          openInEditor: opts.openInEditor,
          layout: opts.layout,
          stage: { side, fingerprint: fp, disabledReason: reason },
        });
    parts.push(`<section class="diff-layer" data-side="${side}">${head}${body}</section>`);
  };
  add('Staged', 'staged', layers.staged, layers.staged_fp, layers.binary_staged);
  add('Unstaged', 'unstaged', layers.unstaged, layers.unstaged_fp, layers.binary_unstaged);
  if (!parts.length) {
    return '<div class="diff-empty">No textual changes (binary file or identical).</div>';
  }
  return `<div class="diff-layers">${parts.join('')}</div>`;
}


function layerBadge(c: { staged: boolean; unstaged?: boolean }): string {
  const unstaged = c.unstaged ?? !c.staged;
  if (c.staged && unstaged) return '<span class="change-layer">Partially staged</span>';
  if (c.staged) return '<span class="change-layer">Staged</span>';
  return '';
}
