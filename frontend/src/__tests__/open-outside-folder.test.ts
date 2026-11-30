// @vitest-environment jsdom
/**
 * A link, terminal path or agent request for a file outside the window's
 * folder is refused by the backend. The user sees why instead of nothing.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';

const { message, readFile } = vi.hoisted(() => ({
  message: vi.fn(async (_text: string, _opts?: unknown) => {}),
  readFile: vi.fn(),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn(), save: vi.fn(), message }));
vi.mock('../api', () => ({ api: { readFile } }));

import { DocumentController, openFailureMessage } from '../app/documents';

const REFUSED = "Invalid path: /r/out-link.md is not inside this window's folder";
const MISSING = 'Invalid path: Invalid or inaccessible path: /r/missing.md';

function controller() {
  const openTab = vi.fn();
  const ctx = { tabs: { setContentLoader: () => {}, openTab, getAll: () => [], activeTab: () => null } };
  const docs = new DocumentController(ctx as never, {} as never);
  (docs as unknown as { closePristineUntitled(): void }).closePristineUntitled = () => {};
  return { docs, openTab };
}

beforeEach(() => {
  message.mockClear();
  readFile.mockReset();
});

describe('opening a file outside the folder', () => {
  it('names the file and the reason', () => {
    expect(openFailureMessage('/r/out-link.md', REFUSED, { folderOnly: true })).toBe(
      "out-link.md is not inside this window's folder, so it was not opened.",
    );
    expect(openFailureMessage('/r/a.md', 'IO error: No such file', { folderOnly: true })).toBeNull();
    expect(openFailureMessage('/r/out-link.md', REFUSED, {})).toBeNull();
  });

  it('says a missing link target was not found, only when asked to', () => {
    expect(openFailureMessage('/r/missing.md', MISSING, { folderOnly: true, reportMissing: true })).toBe(
      'missing.md was not found, so it was not opened.',
    );
    expect(openFailureMessage('/r/missing.md', MISSING, { folderOnly: true })).toBeNull();
  });

  it('shows the not-found message for a clicked link to a missing file', async () => {
    readFile.mockRejectedValue(MISSING);
    const { docs } = controller();
    await docs.openFile('/r/missing.md', { folderOnly: true, reportMissing: true });
    expect(message).toHaveBeenCalledTimes(1);
    expect(message.mock.calls[0][0]).toBe('missing.md was not found, so it was not opened.');
  });

  it('shows the message for a folder-only open that was refused', async () => {
    readFile.mockRejectedValue(REFUSED);
    const { docs, openTab } = controller();
    await docs.openFile('/r/out-link.md', { folderOnly: true });
    expect(openTab).not.toHaveBeenCalled();
    expect(message).toHaveBeenCalledTimes(1);
    expect(message.mock.calls[0][0]).toContain("out-link.md is not inside this window's folder");
  });

  it('stays quiet for other errors and for paths the user picked', async () => {
    const { docs } = controller();
    readFile.mockRejectedValue('IO error: No such file');
    await docs.openFile('/r/gone.md', { folderOnly: true });
    readFile.mockRejectedValue(REFUSED);
    await docs.openFile('/r/out-link.md');
    expect(message).not.toHaveBeenCalled();
  });
});
