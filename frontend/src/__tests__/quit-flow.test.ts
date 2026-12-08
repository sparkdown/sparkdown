import { describe, it, expect, vi, beforeEach } from 'vitest';

const calls: string[] = [];
const state = { begin: true, prepare: true, status: { busy: [] as any[], unsaved: [] as string[] } };
vi.mock('../api', () => ({
  api: {
    quitBegin: vi.fn(async () => {
      calls.push('begin');
      return state.begin;
    }),
    quitEnd: vi.fn(async () => {
      calls.push('end');
    }),
    quitStatus: vi.fn(async () => state.status),
    quitPrepareOthers: vi.fn(async () => {
      calls.push('prepare');
      return state.prepare;
    }),
    quit: vi.fn(async () => {
      calls.push('quit');
    }),
    windowClose: vi.fn(async () => {
      calls.push('window_close');
    }),
  },
}));
const ask = vi.fn();
vi.mock('@tauri-apps/plugin-dialog', () => ({ ask: (...a: unknown[]) => ask(...a) }));
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => ({ hide: vi.fn() }) }));
import { EXIT_STEP_TIMEOUT_MS, LifecycleController } from '../app/lifecycle';

function controller(resolve: () => Promise<boolean>) {
  const deps = {
    resolveUnsavedChanges: vi.fn(resolve),
    persistConfig: vi.fn(async () => {}),
    clearAgentContext: vi.fn(async () => {}),
    destroy: vi.fn(),
  };
  return { lc: new LifecycleController({ listenTauri: vi.fn() } as any, deps), deps };
}

describe('quit flow (#88)', () => {
  beforeEach(() => {
    calls.length = 0;
    state.begin = true;
    state.prepare = true;
    state.status = { busy: [], unsaved: [] };
    ask.mockReset();
  });

  it('Cancel on the combined prompt keeps everything open', async () => {
    state.status = { busy: [{ window: 'B', command: 'sleep', keeps_running: true }], unsaved: ['A'] };
    ask.mockResolvedValue(false);
    const { lc, deps } = controller(async () => true);
    await lc.requestQuit();
    expect(ask).toHaveBeenCalledTimes(1);
    expect(deps.resolveUnsavedChanges).not.toHaveBeenCalled();
    expect(calls).toEqual(['begin', 'end']);
  });

  it('Cancel on the save prompt does not quit', async () => {
    const { lc, deps } = controller(async () => false);
    await lc.requestQuit();
    expect(calls).toEqual(['begin', 'end']);
    expect(deps.destroy).not.toHaveBeenCalled();
  });

  it('another window cancelling stops the quit', async () => {
    state.prepare = false;
    const { lc } = controller(async () => true);
    await lc.requestQuit();
    expect(calls).toEqual(['begin', 'prepare', 'end']);
  });

  it('two quit requests at once run one flow (one prompt)', async () => {
    let release!: (v: boolean) => void;
    const { lc, deps } = controller(() => new Promise<boolean>((r) => (release = r)));
    const first = lc.requestQuit();
    const second = lc.requestQuit(); // same ⌘Q via the other native path
    await Promise.resolve();
    await new Promise((r) => setTimeout(r, 0));
    release(false);
    await Promise.all([first, second]);
    expect(deps.resolveUnsavedChanges).toHaveBeenCalledTimes(1);
    expect(calls.filter((c) => c === 'begin')).toHaveLength(1);
  });

  it('does nothing when another window owns the quit', async () => {
    state.begin = false;
    const { lc, deps } = controller(async () => true);
    await lc.requestQuit();
    expect(deps.resolveUnsavedChanges).not.toHaveBeenCalled();
    expect(calls).toEqual(['begin', 'end']);
  });

  it('a confirmed quit exits even when saving the config fails', async () => {
    // Item 26: Quit on the "couldn't check these terminals" prompt did
    // nothing. A failing exit step must not turn a confirmed quit into a
    // silent cancel (the window was already torn down by then).
    state.status = {
      busy: [{ window: 'Untitled window', command: '', keeps_running: true, unchecked: 'tmux: no server running' }],
      unsaved: [],
    };
    ask.mockResolvedValue(true);
    const { lc, deps } = controller(async () => true);
    deps.persistConfig.mockRejectedValue(new Error('config save failed'));
    await lc.requestQuit();
    expect(ask).toHaveBeenCalledTimes(1);
    expect(calls).toEqual(['begin', 'prepare', 'quit']);
  });

  it('a confirmed quit exits even when clearing the agent context never settles', async () => {
    vi.useFakeTimers();
    try {
      ask.mockResolvedValue(true);
      const { lc, deps } = controller(async () => true);
      deps.clearAgentContext.mockImplementation(() => new Promise<void>(() => {}));
      deps.destroy.mockImplementation(() => {
        throw new Error('listener already gone');
      });
      const done = lc.requestQuit();
      await vi.advanceTimersByTimeAsync(EXIT_STEP_TIMEOUT_MS + 50);
      await done;
      expect(calls).toEqual(['begin', 'prepare', 'quit']);
    } finally {
      vi.useRealTimers();
    }
  });

  it('exits only after every window agreed', async () => {
    const { lc } = controller(async () => true);
    await lc.requestQuit();
    expect(calls).toEqual(['begin', 'prepare', 'quit']);
  });

  it('closing one window hands its tmux sessions on before it closes; a quit does not', async () => {
    const handlers = new Map<string, (e: { payload: unknown }) => void>();
    const deps = {
      resolveUnsavedChanges: vi.fn(async () => true),
      persistConfig: vi.fn(async () => {}),
      clearAgentContext: vi.fn(async () => {}),
      destroy: vi.fn(() => calls.push('destroy')),
      releaseSessions: vi.fn(async () => {
        calls.push('release');
      }),
    };
    const ctx = {
      listenTauri: (name: string, fn: (e: { payload: unknown }) => void) => handlers.set(name, fn),
    };
    const lc = new LifecycleController(ctx as any, deps);
    lc.registerCloseGuard();
    handlers.get('close-requested')!({ payload: { mode: 'close' } });
    await vi.waitFor(() => expect(calls).toContain('window_close'));
    expect(calls).toEqual(['release', 'destroy', 'window_close']);

    calls.length = 0;
    const quitting = controller(async () => true);
    const release = vi.fn(async () => {});
    Object.assign(quitting.deps, { releaseSessions: release });
    await quitting.lc.requestQuit();
    expect(release).not.toHaveBeenCalled();
  });
});
