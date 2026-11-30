// @vitest-environment jsdom
import { describe, it, expect, afterEach } from 'vitest';
import {
  REPO_COMMANDS_AND_NETWORK_BODY,
  REPO_COMMANDS_BODY,
  REPO_COMMANDS_CANCEL,
  REPO_COMMANDS_RUN,
  REPO_COMMANDS_TITLE,
  REPO_NETWORK_BODY,
  REPO_NETWORK_TITLE,
  repoCommandsDialogHtml,
  showRepoCommandsDialog,
} from '../git-repo-commands';

const keys = [
  { key: 'core.fsmonitor', value: 'touch /tmp/x', network: false },
  { key: 'filter.lfs.clean', value: 'git-lfs clean -- %f', network: false },
];

const networkKeys = [
  { key: 'http.proxy', value: 'http://127.0.0.1:9', network: true },
  { key: 'remote.origin.proxy', value: 'http://127.0.0.1:9', network: true },
];

afterEach(() => {
  document.body.innerHTML = '';
});

describe('repo commands dialog', () => {
  it('names the keys and values in plain words', () => {
    const html = repoCommandsDialogHtml(keys);
    expect(html).toContain(REPO_COMMANDS_TITLE);
    expect(html).toContain(REPO_COMMANDS_BODY);
    expect(html).toContain('core.fsmonitor');
    expect(html).toContain('touch /tmp/x');
    expect(html).toContain('filter.lfs.clean');
    expect(html).toContain('git-lfs clean -- %f');
    expect(html).toContain(REPO_COMMANDS_CANCEL);
    expect(html).toContain(REPO_COMMANDS_RUN);
    expect(html).not.toContain(REPO_NETWORK_TITLE);
  });

  it('names network settings as the reason when only those are listed', () => {
    const html = repoCommandsDialogHtml(networkKeys);
    expect(html).toContain(REPO_NETWORK_TITLE);
    expect(html).toContain(REPO_NETWORK_BODY);
    expect(html).not.toContain(REPO_COMMANDS_TITLE);
    expect(html).toContain('http.proxy');
    expect(html).toContain('remote.origin.proxy');
    expect(html).toContain('http://127.0.0.1:9');
  });

  it('keeps the commands title and names both reasons for a mixed list', () => {
    const html = repoCommandsDialogHtml([...keys, ...networkKeys]);
    expect(html).toContain(REPO_COMMANDS_TITLE);
    expect(html).toContain(REPO_COMMANDS_AND_NETWORK_BODY);
    expect(html).not.toContain(REPO_NETWORK_TITLE);
    expect(html).not.toContain(REPO_COMMANDS_BODY);
  });

  it('focuses Cancel by default, and Run anyway resolves true', async () => {
    const pending = showRepoCommandsDialog(keys);
    const dialog = document.querySelector('.repo-cmd-dialog') as HTMLElement;
    expect(dialog).toBeTruthy();
    const cancel = dialog.querySelector<HTMLButtonElement>('.repo-cmd-cancel')!;
    const run = dialog.querySelector<HTMLButtonElement>('.repo-cmd-run')!;
    expect(document.activeElement).toBe(cancel);
    run.click();
    await expect(pending).resolves.toBe(true);
    expect(document.querySelector('.repo-cmd-dialog')).toBeNull();
  });

  it('Cancel, Escape and the backdrop resolve false', async () => {
    const a = showRepoCommandsDialog(keys);
    document.querySelector<HTMLButtonElement>('.repo-cmd-cancel')!.click();
    await expect(a).resolves.toBe(false);

    const b = showRepoCommandsDialog(keys);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await expect(b).resolves.toBe(false);

    const c = showRepoCommandsDialog(keys);
    document.querySelector('.repo-cmd-overlay')!.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    await expect(c).resolves.toBe(false);
  });
});
