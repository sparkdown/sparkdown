// @vitest-environment jsdom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { installObjectGroupByPolyfill, mermaidConfig } from '../mermaid-loader';

// Mock DOMPurify before importing preview
vi.mock('dompurify', () => ({
  default: {
    addHook: vi.fn(),
    removeHook: vi.fn(),
    sanitize: vi.fn((html: string) => html),
  },
}));

// Import after the mocks are registered
import { PreviewPane } from '../preview';
import { EventBus } from '../events';

function makeLivePane() {
  const pane = new PreviewPane(new EventBus());
  const container = document.createElement('div');
  pane.init(container);
  pane.setRenderMode('test.md');
  pane.setPathResolver(() => '/tmp/test.md');
  pane.setOriginResolver(() => null);
  return { pane, container };
}

type GroupBy = <T>(
  items: Iterable<T>,
  callbackfn: (value: T, index: number) => PropertyKey,
) => Record<PropertyKey, T[]>;

const O = Object as unknown as { groupBy?: GroupBy };

describe('mermaidConfig', () => {
  it('keeps the mermaid 11 layout and look for both themes', () => {
    expect(mermaidConfig('light')).toEqual({
      startOnLoad: false,
      theme: 'default',
      layout: 'dagre',
      look: 'classic',
      securityLevel: 'strict',
    });
    expect(mermaidConfig('dark')).toMatchObject({ theme: 'dark', layout: 'dagre', look: 'classic', securityLevel: 'strict' });
  });
});

describe('Object.groupBy polyfill', () => {
  const nativeDescriptor = Object.getOwnPropertyDescriptor(Object, 'groupBy');

  beforeEach(() => {
    delete O.groupBy;
    expect(O.groupBy).toBeUndefined();
    installObjectGroupByPolyfill();
  });

  afterEach(() => {
    delete O.groupBy;
    if (nativeDescriptor) Object.defineProperty(Object, 'groupBy', nativeDescriptor);
  });

  it('installs a non-enumerable, writable, configurable function', () => {
    const d = Object.getOwnPropertyDescriptor(Object, 'groupBy');
    expect(typeof d?.value).toBe('function');
    expect(d).toMatchObject({ writable: true, enumerable: false, configurable: true });
    expect(d?.value.name).toBe('groupBy');
    expect(d?.value.length).toBe(2);
    expect(Object.keys(Object)).not.toContain('groupBy');
  });

  it('groups values in order and passes (value, index)', () => {
    const seen: Array<[number, number]> = [];
    const result = O.groupBy!([1, 2, 3, 4, 5], (n, i) => {
      seen.push([n, i]);
      return n % 2 ? 'odd' : 'even';
    });
    expect(seen).toEqual([[1, 0], [2, 1], [3, 2], [4, 3], [5, 4]]);
    expect(Object.getPrototypeOf(result)).toBeNull();
    expect(Object.keys(result)).toEqual(['odd', 'even']);
    expect(result.odd).toEqual([1, 3, 5]);
    expect(result.even).toEqual([2, 4]);
  });

  it('matches the native implementation on mixed keys', () => {
    if (!nativeDescriptor) return; // runtime without native groupBy to compare against
    const nativeGroupBy = nativeDescriptor.value as GroupBy;
    const sym = Symbol('s');
    const items = ['a', 'bb', 'cc', 'ddd', 'e', '__proto__', 'x'];
    const key = (s: string): PropertyKey =>
      s === '__proto__' ? '__proto__' : s === 'x' ? sym : s.length === 2 ? 2 : String(s.length);
    const expected = nativeGroupBy(items, key);
    const actual = O.groupBy!(items, key);
    expect(Reflect.ownKeys(actual)).toEqual(Reflect.ownKeys(expected));
    for (const k of Reflect.ownKeys(expected)) expect(actual[k]).toEqual(expected[k]);
    expect(actual[sym]).toEqual(['x']);
    expect(Object.getPrototypeOf(actual)).toBeNull();
    expect(Object.prototype.hasOwnProperty.call(actual, '__proto__')).toBe(true);
  });

  it('accepts any iterable and converts keys with ToPropertyKey once', () => {
    let calls = 0;
    const objKey = { toString: () => { calls++; return 'k'; } };
    const result = O.groupBy!(new Set(['p', 'q']), () => objKey as unknown as PropertyKey);
    expect(result.k).toEqual(['p', 'q']);
    expect(calls).toBe(2);
    expect(O.groupBy!('aba', (c) => c)).toEqual(Object.assign(Object.create(null), { a: ['a', 'a'], b: ['b'] }));
    expect(Object.keys(O.groupBy!([], () => 'x'))).toEqual([]);
  });

  it('throws TypeError like the spec', () => {
    expect(() => O.groupBy!(null as unknown as Iterable<number>, () => 'x')).toThrow(TypeError);
    expect(() => O.groupBy!(undefined as unknown as Iterable<number>, () => 'x')).toThrow(TypeError);
    expect(() => O.groupBy!([1], 'x' as unknown as () => PropertyKey)).toThrow(TypeError);
    expect(() => O.groupBy!({ length: 1, 0: 1 } as unknown as Iterable<number>, () => 'x')).toThrow(TypeError);
  });

  it('closes the iterator when the callback throws', () => {
    let closed = false;
    const iterable: Iterable<number> = {
      [Symbol.iterator]() {
        let i = 0;
        return {
          next: () => ({ value: i++, done: false }),
          return: () => { closed = true; return { value: undefined, done: true }; },
        };
      },
    };
    expect(() => O.groupBy!(iterable, (n) => { if (n === 2) throw new Error('boom'); return 'k'; })).toThrow('boom');
    expect(closed).toBe(true);
  });

  it('does not replace a native implementation', () => {
    const marker = function groupBy() { return 'native'; };
    Object.defineProperty(Object, 'groupBy', { value: marker, writable: true, configurable: true });
    installObjectGroupByPolyfill();
    expect(O.groupBy).toBe(marker);
  });
});

// Mock mermaid module
const measuredIds: string[] = [];
vi.mock('mermaid', () => {
  let runCalls: Array<{ id: string; source: string }> = [];
  const mockModule = {
    default: {
      initialize: vi.fn(),
      render: vi.fn(async (id: string, source: string) => {
        runCalls.push({ id, source });
        // Like mermaid: the root svg carries the render id, its <style> is
        // scoped by it, and a label can keep an id from the diagram source.
        let label = source.includes('label-id') ? '<span id="status-bar">x</span>' : '';
        // An HTML label is measured in the page before the box is sized:
        // record the ids it had while it was there.
        const html = /"(<[^"]*)"/.exec(source)?.[1];
        if (html) {
          const probe = document.createElement('div');
          probe.innerHTML = html;
          document.body.appendChild(probe);
          measuredIds.push(...[...probe.querySelectorAll('[id]')].map((e) => e.id));
          probe.remove();
          label = html;
        }
        return {
          svg:
            `<svg id="${id}" data-source="${source}"><style>#${id} .node{fill:red}</style>` +
            `<defs><marker id="${id}_arrow"></marker></defs>` +
            `<path marker-end="url(#${id}_arrow)"></path>` +
            `<foreignObject>${label}</foreignObject>rendered</svg>`,
        };
      }),
      _runCalls: () => runCalls,
      _clearRunCalls: () => { runCalls = []; },
    },
  };
  return mockModule;
});

import { MermaidLoader, prefixDiagramIds, prefixSourceIds } from '../mermaid-loader';

describe('MermaidLoader cache', () => {
  const CACHE_MAX = 64;
  let mermaid: any;

  beforeEach(async () => {
    const mod = await import('mermaid');
    mermaid = mod.default;
    mermaid._clearRunCalls();
    vi.clearAllMocks();
  });

  function makeLoader() {
    return new MermaidLoader();
  }

  function makeContainer(sources: string[]) {
    const container = document.createElement('div');
    sources.forEach((src) => {
      const node = document.createElement('div');
      node.className = 'mermaid';
      node.textContent = src;
      container.appendChild(node);
    });
    return container;
  }

  it('keys cache by full source string to prevent collisions', async () => {
    const loader = makeLoader();
    await loader.ensureLoaded();

    // Render "Aa" and "BB" separately (hash collision under 31*h+c)
    const container1 = makeContainer(['Aa']);
    await loader.renderAll(container1);
    const svg1 = container1.querySelector('svg')?.outerHTML || '';

    const container2 = makeContainer(['BB']);
    await loader.renderAll(container2);
    const svg2 = container2.querySelector('svg')?.outerHTML || '';

    // They must have rendered separately (2 mermaid.render calls)
    expect(mermaid._runCalls().length).toBe(2);
    expect(svg1).toContain('data-source="Aa"');
    expect(svg2).toContain('data-source="BB"');

    // Re-render "Aa" from cache (no new run call)
    mermaid._clearRunCalls();
    const container3 = makeContainer(['Aa']);
    await loader.renderAll(container3);
    expect(mermaid._runCalls().length).toBe(0); // served from cache
    expect(container3.querySelector('svg')?.outerHTML).toContain('data-source="Aa"');
  });

  it('evicts least recently used entry at 65th insert', async () => {
    const loader = makeLoader();
    await loader.ensureLoaded();

    // Fill cache with CACHE_MAX distinct sources
    const sources = Array(CACHE_MAX)
      .fill(0)
      .map((_, i) => `graph${i}`);

    for (const src of sources) {
      const container = makeContainer([src]);
      await loader.renderAll(container);
    }

    expect(mermaid._runCalls().length).toBe(CACHE_MAX);
    mermaid._clearRunCalls();

    // Insert 65th diagram (should evict the oldest, which is sources[0])
    const container = makeContainer(['new']);
    await loader.renderAll(container);
    expect(mermaid._runCalls().length).toBe(1);
    mermaid._clearRunCalls();

    // Re-render the first source; it was evicted, so it must re-run
    const container2 = makeContainer([sources[0]]);
    await loader.renderAll(container2);
    expect(mermaid._runCalls().length).toBe(1);
  });

  it('refreshes position on cache hit', async () => {
    const loader = makeLoader();
    await loader.ensureLoaded();

    // Insert first diagram
    const first = 'first';
    const container1 = makeContainer([first]);
    await loader.renderAll(container1);
    mermaid._clearRunCalls();

    // Fill cache with CACHE_MAX - 1 more diagrams
    for (let i = 0; i < CACHE_MAX - 1; i++) {
      const container = makeContainer([`mid${i}`]);
      await loader.renderAll(container);
    }
    mermaid._clearRunCalls();

    // Hit first diagram (moves it to end of LRU)
    const container2 = makeContainer([first]);
    await loader.renderAll(container2);
    expect(mermaid._runCalls().length).toBe(0); // still cached

    // Add one more to evict oldest (should be mid0, not first)
    const container3 = makeContainer(['last']);
    await loader.renderAll(container3);
    mermaid._clearRunCalls();

    // First should still be cached (it was refreshed)
    const container4 = makeContainer([first]);
    await loader.renderAll(container4);
    expect(mermaid._runCalls().length).toBe(0);

    // But mid0 should have been evicted
    const container5 = makeContainer(['mid0']);
    await loader.renderAll(container5);
    expect(mermaid._runCalls().length).toBe(1);
  });

  it('resetCache clears all entries', async () => {
    const loader = makeLoader();
    await loader.ensureLoaded();

    const container1 = makeContainer(['graph TD\nA-->B']);
    await loader.renderAll(container1);
    mermaid._clearRunCalls();

    loader.resetCache();

    // Re-render must run again (cache was cleared)
    const container2 = makeContainer(['graph TD\nA-->B']);
    await loader.renderAll(container2);
    expect(mermaid._runCalls().length).toBe(1);
  });

  it('updateTheme resets cache', async () => {
    const loader = makeLoader();
    await loader.ensureLoaded();

    const container1 = makeContainer(['graph TD\nA-->B']);
    await loader.renderAll(container1);
    mermaid._clearRunCalls();

    loader.updateTheme('dark');

    // Re-render must run again (cache was cleared)
    const container2 = makeContainer(['graph TD\nA-->B']);
    await loader.renderAll(container2);
    expect(mermaid._runCalls().length).toBe(1);
  });

  it('renderImmediateForExport draws diagrams in the requested theme, and rerenderForTheme draws them back', async () => {
    const { pane } = makeLivePane();
    const md = '```mermaid\ngraph TD\nA-->B\n```';
    pane.notifyThemeChanged('dark');
    await pane.renderImmediateForExport(md);
    expect(mermaid.initialize).toHaveBeenLastCalledWith(expect.objectContaining({ theme: 'dark' }));
    mermaid._clearRunCalls();

    await pane.renderImmediateForExport(md, 'light');
    expect(mermaid.initialize).toHaveBeenLastCalledWith(expect.objectContaining({ theme: 'default' }));
    expect(mermaid._runCalls().length).toBe(1);

    mermaid._clearRunCalls();
    pane.notifyThemeChanged('dark');
    await pane.rerenderForTheme(md);
    expect(mermaid.initialize).toHaveBeenLastCalledWith(expect.objectContaining({ theme: 'dark' }));
    expect(mermaid._runCalls().length).toBe(1);
  });

  it('setBaseDir resets cache in PreviewPane', async () => {
    const { pane } = makeLivePane();
    pane.setBaseDir('/tmp/proj1');

    const container = document.createElement('div');
    pane.init(container);

    await pane.renderImmediateForExport('```mermaid\ngraph TD\nA-->B\n```');
    
    const loader = (pane as any).mermaidLoader;
    const cacheSize = loader.svgCache.size;
    expect(cacheSize).toBeGreaterThan(0);

    // setBaseDir should reset the cache
    pane.setBaseDir('/tmp/proj2');
    expect(loader.svgCache.size).toBe(0);
  });
});

describe('diagram ids', () => {
  it('renames ids in a drawn diagram and keeps its own references working', async () => {
    const loader = new MermaidLoader();
    await loader.ensureLoaded();
    const container = document.createElement('div');
    const node = document.createElement('div');
    node.className = 'mermaid';
    node.textContent = 'graph TD\nA["label-id"]';
    container.appendChild(node);
    document.body.appendChild(container);
    try {
      await loader.renderAll(container);
      // The diagram's div is still in place and drawn.
      expect(container.contains(node)).toBe(true);
      expect(node.getAttribute('data-processed')).toBe('true');
      const svg = node.querySelector('svg')!;
      expect(svg.id.startsWith('user-content-sd-mermaid-')).toBe(true);
      // An id from a label no longer matches an app element's id.
      expect(node.querySelector('[id="status-bar"]')).toBeNull();
      expect(node.querySelector('[id="user-content-status-bar"]')).not.toBeNull();
      // The <style> selector and the marker reference follow the rename.
      expect(node.querySelector('style')!.textContent).toBe(`#${svg.id} .node{fill:red}`);
      const marker = node.querySelector('marker')!;
      expect(node.querySelector('path')!.getAttribute('marker-end')).toBe(`url(#${marker.id})`);
    } finally {
      container.remove();
    }
  });

  it('prefixes ids, names and in-diagram references once', () => {
    const out = prefixDiagramIds(
      '<svg id="d"><g id="user-content-kept" name="n"></g>' +
        '<a href="#terminal-panel">t</a>' +
        '<path fill="url(#grad)" style="stroke: url(\'#grad\')" aria-labelledby="t1 t2"></path>' +
        '<style>#d .a{} #dx .b{}</style></svg>',
    );
    const t = document.createElement('template');
    t.innerHTML = out;
    const root = t.content;
    expect(root.querySelector('svg')!.id).toBe('user-content-d');
    expect(root.querySelector('g')!.id).toBe('user-content-kept');
    expect(root.querySelector('g')!.getAttribute('name')).toBe('user-content-n');
    expect(root.querySelector('a')!.getAttribute('href')).toBe('#user-content-terminal-panel');
    const path = root.querySelector('path')!;
    expect(path.getAttribute('fill')).toBe('url(#user-content-grad)');
    expect(path.getAttribute('style')).toBe("stroke: url('#user-content-grad')");
    expect(path.getAttribute('aria-labelledby')).toBe('user-content-t1 user-content-t2');
    // Only selectors for ids that were renamed change.
    expect(root.querySelector('style')!.textContent).toBe('#user-content-d .a{} #dx .b{}');
  });

  it('a label with an app id is measured under the id it is drawn with', async () => {
    // With its own id the label took the app's rules for #status-bar
    // (26px high, one line) while mermaid measured it, then drew larger
    // under the renamed id and was cut off.
    const loader = new MermaidLoader();
    await loader.ensureLoaded();
    const container = document.createElement('div');
    const node = document.createElement('div');
    node.className = 'mermaid';
    node.textContent =
      'flowchart LR\n  A["<span id=\'status-bar\'>Status bar label with longer text</span>"] --> B';
    container.appendChild(node);
    document.body.appendChild(container);
    measuredIds.length = 0;
    try {
      await loader.renderAll(container);
      expect(measuredIds).toEqual(['user-content-status-bar']);
      const drawn = [...node.querySelectorAll('foreignObject [id]')].map((e) => e.id);
      expect(drawn).toEqual(measuredIds);
      expect(document.getElementById('status-bar')).toBeNull();
    } finally {
      container.remove();
    }
  });

  it('prefixes id and name attributes of label tags, not plain text', () => {
    expect(prefixSourceIds(`A["<span id='status-bar'>id=status-bar</span>"]`)).toBe(
      `A["<span id='user-content-status-bar'>id=status-bar</span>"]`,
    );
    expect(prefixSourceIds('B["<a name=top class=x>t</a>"] --> C[id=x]')).toBe(
      'B["<a name=user-content-top class=x>t</a>"] --> C[id=x]',
    );
    expect(prefixSourceIds('D["<b ID=\"user-content-kept\">k</b>"]')).toBe(
      'D["<b ID=\"user-content-kept\">k</b>"]',
    );
    // Arrows and other mermaid syntax are not tags.
    expect(prefixSourceIds('A <--> B\nC <|-- D')).toBe('A <--> B\nC <|-- D');
  });

  it('returns an empty string for an empty diagram', () => {
    expect(prefixDiagramIds('')).toBe('');
  });
});
