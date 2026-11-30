// @vitest-environment jsdom
import './helpers/dom-shims';
import { describe, it, expect, vi, beforeEach } from 'vitest';

/**
 * An agent pane whose shell ends right after it started stays open with a
 * message (and a console warning) instead of closing silently; a plain shell
 * or a later agent exit still closes as before.
 */

const api = vi.hoisted(() => ({
  terminalStart: vi.fn(async () => 'shell'),
  terminalClose: vi.fn(async () => {}),
  terminalWrite: vi.fn(async () => {}),
  terminalResize: vi.fn(async () => {}),
  tmuxSessions: vi.fn(async () => [] as string[]),
  tmuxKillSession: vi.fn(async () => {}),
  tmuxSendKeys: vi.fn(async () => {}),
  detectAgents: vi.fn(async () => [] as unknown[]),
  remoteSession: vi.fn(async () => null),
  shellName: vi.fn(async () => 'bash'),
  mcpShimCommand: vi.fn(async () => null),
  mcpAgentInstalled: vi.fn(async () => false),
  copyText: vi.fn(async () => {}),
}));

// Size the mocked xterm reports after a fit.
const fitSize = vi.hoisted(() => ({ cols: 80, rows: 24 }));

// Records tauri event listeners so we can assert none leak.
const listeners = vi.hoisted(() => ({
  active: 0,
  total: 0,
  exit: [] as ((e: { payload: { id: string } }) => void)[],
}));
const written = vi.hoisted(() => ({ text: '' }));

vi.mock('../api', () => ({ api }));

vi.mock('@tauri-apps/api/event', () => ({
  listen: async (event: string, handler: (e: { payload: { id: string } }) => void) => {
    if (event === 'terminal://exit') listeners.exit.push(handler);
    listeners.active++;
    listeners.total++;
    return () => {
      listeners.active--;
    };
  },
}));

vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class {
    fit() {}
  },
}));

vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    options: Record<string, unknown> = {};
    cols = fitSize.cols;
    rows = fitSize.rows;
    element: HTMLElement | null = null;
    buffer = { active: { getLine: () => null } };
    parser = { registerOscHandler: () => false };
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    attachCustomWheelEventHandler() {}
    onBell() {}
    registerLinkProvider() {
      return { dispose() {} };
    }
    open(container: HTMLElement) {
      this.element = document.createElement('div');
      container.appendChild(this.element);
    }
    onData() {
      return { dispose() {} };
    }
    write(data: string) {
      written.text += data;
    }
    focus() {}
    hasSelection() {
      return false;
    }
    getSelection() {
      return '';
    }
    clearSelection() {}
    dispose() {}
  },
}));

if (!globalThis.requestAnimationFrame) {
  globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) =>
    setTimeout(() => cb(0), 0) as unknown as number) as typeof requestAnimationFrame;
}

import { TerminalPane } from '../terminal';

beforeEach(() => {
  listeners.exit = [];
  written.text = '';
  api.terminalStart.mockClear();
});

async function startPane(launch: string | null) {
  const pane = new TerminalPane('t-agent', () => {});
  const onExit = vi.fn();
  pane.setOnExit(onExit);
  await pane.init(document.createElement('div'), '/cwd', 'sd-ab-bash-2-a-grok', launch);
  const exit = () => listeners.exit.forEach((h) => h({ payload: { id: 't-agent' } }));
  return { pane, onExit, exit };
}

describe('agent pane that exits right after it started', () => {
  it('stays open with a message and a console warning', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const { pane, onExit, exit } = await startPane('grok');
    exit();
    expect(onExit).toHaveBeenCalledTimes(1);
    expect(pane.isStartFailed()).toBe(true);
    expect(written.text).toContain('exited right after it started');
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
    pane.destroy();
  });

  it('counts the connect and login time: an exit 10 s after the start still shows it', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const now = vi.spyOn(Date, 'now');
    now.mockReturnValue(2_000_000);
    const { pane, exit } = await startPane('grok');
    now.mockReturnValue(2_000_000 + 10_000);
    exit();
    expect(pane.isStartFailed()).toBe(true);
    expect(written.text).toContain('exited right after it started');
    now.mockRestore();
    warn.mockRestore();
    pane.destroy();
  });

  it('a plain shell exit still closes silently', async () => {
    const { pane, onExit, exit } = await startPane(null);
    exit();
    expect(onExit).toHaveBeenCalledTimes(1);
    expect(pane.isStartFailed()).toBe(false);
    expect(written.text).not.toContain('exited right after it started');
    pane.destroy();
  });

  it('an agent that ran for a while closes silently', async () => {
    const now = vi.spyOn(Date, 'now');
    now.mockReturnValue(1_000_000);
    const { pane, onExit, exit } = await startPane('grok');
    now.mockReturnValue(1_000_000 + 60_000);
    exit();
    expect(onExit).toHaveBeenCalledTimes(1);
    expect(pane.isStartFailed()).toBe(false);
    now.mockRestore();
    pane.destroy();
  });
});
