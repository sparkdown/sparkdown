/**
 * Pull / Push / Commit / Discard confirmation when a repository's own Git
 * settings will run commands or change how Git connects. Cancel is the
 * default; "Run anyway" is remembered per repo until those settings change.
 */
import { trapFocus } from './modal';
import { escapeHtml, escapeReviewText, hasUnicodeControls } from './utils';
import type { RepoCommandConfirm, RepoCommandKey } from './api';

export const REPO_COMMANDS_TITLE = 'This repository runs its own commands';
export const REPO_COMMANDS_BODY =
  'Its Git settings will run these commands when you Pull, Push, Commit or Discard:';
export const REPO_NETWORK_TITLE = 'This repository has its own network settings';
export const REPO_NETWORK_BODY =
  'Its Git settings set the proxy, certificates or request headers Git uses when you Pull or Push:';
export const REPO_COMMANDS_AND_NETWORK_BODY =
  'Its Git settings will run these commands, or change how Git connects, when you Pull, Push, Commit or Discard:';
export const REPO_COMMANDS_CANCEL = 'Cancel';

/** Title and body for the listed keys: commands keep the commands wording. */
function repoCommandsWording(keys: RepoCommandKey[]): { title: string; body: string } {
  const network = keys.filter((k) => k.network).length;
  if (network === 0) return { title: REPO_COMMANDS_TITLE, body: REPO_COMMANDS_BODY };
  if (network === keys.length) return { title: REPO_NETWORK_TITLE, body: REPO_NETWORK_BODY };
  return { title: REPO_COMMANDS_TITLE, body: REPO_COMMANDS_AND_NETWORK_BODY };
}
export const REPO_COMMANDS_RUN = 'Run anyway';

/** The dialog's HTML body (exported for tests). */
export function repoCommandsDialogHtml(keys: RepoCommandKey[]): string {
  const rows = keys
    .map((k) => {
      const bidi =
        hasUnicodeControls(k.key) || hasUnicodeControls(k.value) ? ' change-row-bidi' : '';
      const value = k.value === '' ? '(empty)' : k.value;
      return (
        `<li class="repo-cmd-item${bidi}">` +
        `<code class="repo-cmd-key">${escapeReviewText(k.key)}</code>` +
        `<code class="repo-cmd-value">${escapeReviewText(value)}</code>` +
        `</li>`
      );
    })
    .join('');
  const { title, body } = repoCommandsWording(keys);
  return (
    `<h2 class="repo-cmd-title">${escapeHtml(title)}</h2>` +
    `<p class="repo-cmd-body">${escapeHtml(body)}</p>` +
    `<ul class="repo-cmd-list">${rows}</ul>` +
    `<div class="repo-cmd-buttons">` +
    `<button type="button" class="repo-cmd-cancel">${escapeHtml(REPO_COMMANDS_CANCEL)}</button>` +
    `<button type="button" class="repo-cmd-run">${escapeHtml(REPO_COMMANDS_RUN)}</button>` +
    `</div>`
  );
}

/** How a caller remembers and asks; each part can be replaced in tests. */
export interface RepoCommandsAsk {
  /** Remembered "Run anyway" fingerprint for a repo, or undefined. */
  remembered?(root: string): string | undefined;
  /** Persist a "Run anyway" fingerprint until the repo's settings change. */
  remember?(root: string, fingerprint: string): void;
  confirm?(keys: RepoCommandKey[]): Promise<boolean>;
}

/**
 * Whether to go ahead after the core answered `needs_confirmation`: true when
 * the user already said "Run anyway" for exactly this list, or says it now
 * (and it is remembered); false on Cancel.
 */
export async function confirmRepoCommandsFor(
  root: string | null,
  ask: RepoCommandConfirm,
  how: RepoCommandsAsk,
): Promise<boolean> {
  if (root && how.remembered?.(root) === ask.fingerprint) return true;
  const ok = await (how.confirm ?? showRepoCommandsDialog)(ask.keys);
  if (ok && root) how.remember?.(root, ask.fingerprint);
  return ok;
}

/** The confirmation modal. Cancel / Escape / backdrop resolve false. */
export function showRepoCommandsDialog(keys: RepoCommandKey[]): Promise<boolean> {
  return new Promise((resolve) => {
    const overlay = document.createElement('div');
    overlay.className = 'settings-overlay repo-cmd-overlay';
    const dialog = document.createElement('div');
    dialog.className = 'settings-dialog repo-cmd-dialog';
    dialog.setAttribute('role', 'alertdialog');
    dialog.setAttribute('aria-modal', 'true');
    dialog.setAttribute('aria-labelledby', 'repo-cmd-title');
    dialog.tabIndex = -1;
    dialog.innerHTML = repoCommandsDialogHtml(keys);
    dialog.querySelector('.repo-cmd-title')?.setAttribute('id', 'repo-cmd-title');
    overlay.appendChild(dialog);
    document.body.appendChild(overlay);
    const modal = trapFocus(dialog);
    const done = (ok: boolean) => {
      document.removeEventListener('keydown', onKey, true);
      overlay.remove();
      modal.release();
      resolve(ok);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        done(false);
      }
    };
    document.addEventListener('keydown', onKey, true);
    overlay.addEventListener('click', (e) => {
      if (e.target === overlay) done(false);
    });
    dialog.querySelector('.repo-cmd-cancel')!.addEventListener('click', () => done(false));
    dialog.querySelector('.repo-cmd-run')!.addEventListener('click', () => done(true));
    // Cancel is the default focused button.
    dialog.querySelector<HTMLButtonElement>('.repo-cmd-cancel')!.focus();
  });
}
