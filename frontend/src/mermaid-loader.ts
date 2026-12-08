let mermaidModule: any = null;
let loading: Promise<void> | null = null;


/**
 * Object.groupBy (ES2024) for older WebKit (Safari < 17.4; tauri.conf.json
 * still allows macOS 10.15). mermaid 12 bundles chevrotain, whose grammar
 * validation calls it: the usecase-beta parser runs that validation when it
 * loads, and the langium parsers (pie, gitGraph, ...) carry the same code but
 * skip it in production mode. Installed before mermaid loads, only when the
 * native one is missing. Follows the spec: items must be iterable, the
 * callback gets (value, index), keys go through ToPropertyKey once, and the
 * result is a null-prototype object of arrays.
 */
export function installObjectGroupByPolyfill(): void {
  const O = Object as unknown as { groupBy?: unknown };
  if (typeof O.groupBy === 'function') return;
  Object.defineProperty(Object, 'groupBy', {
    value: function groupBy<T>(
      items: Iterable<T>,
      callbackfn: (value: T, index: number) => PropertyKey,
    ): Record<PropertyKey, T[]> {
      if (items === null || items === undefined) {
        throw new TypeError('Object.groupBy called on null or undefined');
      }
      if (typeof callbackfn !== 'function') {
        throw new TypeError('Object.groupBy: callback is not a function');
      }
      const groups: Record<PropertyKey, T[]> = Object.create(null);
      let k = 0;
      for (const value of items) {
        if (k >= Number.MAX_SAFE_INTEGER) {
          throw new TypeError('Object.groupBy: too many items');
        }
        // A computed property name applies ToPropertyKey exactly once.
        const key = Reflect.ownKeys({ [callbackfn(value, k)]: 0 })[0];
        const group = groups[key];
        if (group) group.push(value);
        else groups[key] = [value];
        k++;
      }
      return groups;
    },
    writable: true,
    enumerable: false,
    configurable: true,
  });
}

/**
 * Options for mermaid.initialize(). initialize() replaces the whole site
 * config, so every call (first load and theme switch) must pass all of them.
 *
 * mermaid 12 changed the defaults: the top-level `layout` went from 'dagre'
 * to 'elk', and flowchart, sequence, class, state and other diagrams now
 * default to `look: 'neo'` (and a 'redux-color' theme). Top-level values
 * passed here override those per-diagram defaults, so this keeps the
 * mermaid 11 rendering and stops flowcharts from loading the ~1.5 MB ELK
 * chunk.
 *
 * `securityLevel` is pinned explicitly because initialize() replaces the
 * whole site config.
 */
export function mermaidConfig(theme: 'light' | 'dark') {
  return {
    startOnLoad: false,
    theme: theme === 'dark' ? 'dark' : 'default',
    layout: 'dagre',
    look: 'classic',
    securityLevel: 'strict',
  } as const;
}

const CACHE_MAX = 64;
let renderSeq = 0;

/**
 * Prefix for every id and name in a drawn diagram, the same one the markdown
 * sanitizer gives heading ids (USER_CONTENT_PREFIX in preview.ts). A diagram
 * label can carry HTML with an id, such as `A["<span id='status-bar'>x</span>"]`,
 * and mermaid keeps it. Without the prefix that element would come before the
 * app's own #status-bar or #terminal-host in document order and
 * getElementById would return it instead.
 */
const DIAGRAM_ID_PREFIX = 'user-content-';

/** Attributes that can hold `url(#id)` references to the diagram's own ids. */
const URL_REF_ATTRS = [
  'fill', 'stroke', 'clip-path', 'mask', 'filter',
  'marker-start', 'marker-mid', 'marker-end', 'style',
];

function escapeRegExp(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/**
 * Give every id and name in a mermaid SVG the `user-content-` prefix and
 * update the references to them: `url(#id)` values, `#id` hrefs, aria
 * id lists, and `#id` selectors in the diagram's own <style>. mermaid has already cleaned the
 * SVG (strict mode, see mermaidConfig); this only renames, so labels, styles and
 * markers draw as before. The string is parsed into an inert <template>.
 */
export function prefixDiagramIds(svg: string): string {
  if (!svg) return '';
  const template = document.createElement('template');
  template.innerHTML = svg;
  const renamed = new Map<string, string>();
  const all = Array.from(template.content.querySelectorAll('*'));
  for (const el of all) {
    for (const attr of ['id', 'name']) {
      const value = el.getAttribute(attr);
      if (value && !value.startsWith(DIAGRAM_ID_PREFIX)) {
        const next = DIAGRAM_ID_PREFIX + value;
        el.setAttribute(attr, next);
        if (attr === 'id') renamed.set(value, next);
      }
    }
  }
  const prefixed = (id: string) =>
    id.startsWith(DIAGRAM_ID_PREFIX) ? id : DIAGRAM_ID_PREFIX + id;
  const rewriteUrl = (value: string) =>
    value.replace(/url\(\s*(['"]?)#([^)'"\s]+)\1\s*\)/g, (_m, q, id) => `url(${q}#${prefixed(id)}${q})`);
  for (const el of all) {
    for (const attr of URL_REF_ATTRS) {
      const value = el.getAttribute(attr);
      if (value && value.includes('url(')) el.setAttribute(attr, rewriteUrl(value));
    }
    for (const attr of ['href', 'xlink:href']) {
      const value = el.getAttribute(attr);
      if (value && value.length > 1 && value[0] === '#') {
        el.setAttribute(attr, '#' + prefixed(value.slice(1)));
      }
    }
    for (const attr of ['aria-labelledby', 'aria-describedby']) {
      const value = el.getAttribute(attr);
      if (value) el.setAttribute(attr, value.split(/\s+/).filter(Boolean).map(prefixed).join(' '));
    }
  }
  if (renamed.size > 0) {
    const ids = Array.from(renamed.keys()).sort((a, b) => b.length - a.length);
    const selector = new RegExp(`#(${ids.map(escapeRegExp).join('|')})(?![\\w-])`, 'g');
    for (const style of Array.from(template.content.querySelectorAll('style'))) {
      const css = style.textContent ?? '';
      style.textContent = rewriteUrl(css).replace(selector, (_m, id) => '#' + renamed.get(id));
    }
  }
  return template.innerHTML;
}

/**
 * Give `id` and `name` attributes of HTML tags in a diagram's labels the
 * diagram prefix before mermaid draws it. mermaid measures each label in the
 * page: with its own id (`<span id='status-bar'>`) the label picked up the
 * app's rules for that id while it was measured, and once renamed it drew
 * at its real size in a box sized for the other one, cut off. Text outside
 * a tag is left as written.
 */
export function prefixSourceIds(source: string): string {
  return source.replace(/<[A-Za-z][^<>]*>/g, (tag) =>
    tag.replace(
      /(\s)(id|name)(\s*=\s*)(["']?)([^"'\s>]+)\4/gi,
      (m, space, attr, eq, quote, value: string) =>
        value.startsWith(DIAGRAM_ID_PREFIX)
          ? m
          : `${space}${attr}${eq}${quote}${DIAGRAM_ID_PREFIX}${value}${quote}`,
    ),
  );
}

export class MermaidLoader {
  private svgCache = new Map<string, string>();
  private theme: 'light' | 'dark' =
    document.documentElement.dataset.theme === 'dark' ? 'dark' : 'light';

  async ensureLoaded(): Promise<void> {
    if (mermaidModule) return;
    if (loading) return loading;

    loading = (async () => {
      installObjectGroupByPolyfill();
      const mod = await import('mermaid');
      mermaidModule = mod.default;
      mermaidModule.initialize(mermaidConfig(this.theme));
    })();

    return loading;
  }

  async renderAll(container: HTMLElement): Promise<void> {
    if (!mermaidModule) return;

    const nodes = container.querySelectorAll<HTMLElement>('.mermaid');
    if (nodes.length === 0) return;

    const toRender: Array<{ node: HTMLElement; source: string }> = [];
    nodes.forEach((node) => {
      if (node.getAttribute('data-processed')) return;
      const source = node.textContent ?? '';
      const cached = this.svgCache.get(source);
      if (cached) {
        this.svgCache.delete(source);
        this.svgCache.set(source, cached);
        node.innerHTML = cached;
        node.setAttribute('data-processed', 'true');
        return;
      }
      toRender.push({ node, source });
    });

    // mermaid.render returns the SVG as a string, so its ids are renamed
    // before it is put in the page. The render id is not the node's id:
    // render() first removes any element that already has that id.
    for (const { node, source } of toRender) {
      const renderId = `sd-mermaid-${Date.now()}-${renderSeq++}`;
      try {
        const result = await mermaidModule.render(renderId, prefixSourceIds(source));
        const svg = prefixDiagramIds(typeof result === 'string' ? result : (result?.svg ?? ''));
        node.innerHTML = svg;
        node.setAttribute('data-processed', 'true');
        this.svgCache.set(source, svg);
        if (this.svgCache.size > CACHE_MAX) {
          const oldest = this.svgCache.keys().next().value;
          if (oldest !== undefined) this.svgCache.delete(oldest);
        }
      } catch (err) {
        console.warn('Mermaid render error:', err);
      }
    }
  }

  /** The theme diagrams are drawn with. */
  getTheme(): 'light' | 'dark' {
    return this.theme;
  }

  updateTheme(theme: 'light' | 'dark'): void {
    this.theme = theme;
    this.svgCache.clear();
    if (!mermaidModule) return;
    mermaidModule.initialize(mermaidConfig(theme));
  }

  resetCache(): void {
    this.svgCache.clear();
  }
}
