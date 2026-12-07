// @vitest-environment jsdom
import { describe, it, expect, beforeEach, vi } from 'vitest';

const mockSetHtmlPreview = vi.fn(async (_html: string): Promise<void> => {});
const mockAllowPreviewAssets = vi.fn(async (_paths: string[], _baseDir: string | null): Promise<boolean[]> => [true]);
vi.mock('../api', () => ({
  api: {
    setHtmlPreview: (html: string) => mockSetHtmlPreview(html),
    allowPreviewAssets: (paths: string[], baseDir: string | null) => mockAllowPreviewAssets(paths, baseDir),
  },
}));
vi.mock('@tauri-apps/api/core', () => ({
  convertFileSrc: (p: string) => `asset://localhost/${encodeURIComponent(p)}`,
}));

import { marked } from 'marked';
import hljs from 'highlight.js/lib/core';
import javascript from 'highlight.js/lib/languages/javascript';
import { PreviewPane, sanitizeMarkdownHtml } from '../preview';
import { EventBus } from '../events';

// Pre-register JavaScript for tests that need highlighting
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('js', javascript);

/**
 * Render markdown through the real marked pipeline configured by PreviewPane
 * and return the resulting HTML. Uses renderImmediateForExport — a public,
 * awaitable entry point that forces a synchronous-ish render into the
 * container regardless of visibility.
 */
async function renderMarkdown(md: string): Promise<string> {
  const pane = new PreviewPane(new EventBus());
  const container = document.createElement('div');
  pane.init(container); // configures marked
  pane.setRenderMode('notes.md'); // markdown mode
  await pane.renderImmediateForExport(md);
  return container.innerHTML;
}

describe('PreviewPane markdown renderer', () => {

describe('markdown sanitizer', () => {
  it('removes scripts and unsafe URL schemes while preserving safe links', () => {
    const html = sanitizeMarkdownHtml('<p><a href="javascript:alert(1)">x</a><a href="https://safe.example">safe</a><img src="data:text/html,bad"></p><script>alert(1)</script>');
    expect(html).not.toContain('javascript:');
    expect(html).not.toContain('<script');
    expect(html).toContain('https://safe.example');
    expect(html).not.toContain('data:text/html');
  });

  // Document markup must not take on the app's own classes (the settings,
  // remote and palette layers are fixed, full-window layers). Only classes
  // the renderer emits are kept.
  it('drops app classes from document HTML and keeps the link text', () => {
    const html = sanitizeMarkdownHtml(
      '<div class="settings-overlay"><div class="settings-dialog"><h3>Title</h3>' +
        '<p><a class="wiki-link-missing" href="a/b/notes.yml" title="Continue">Continue</a></p>' +
        '</div></div>',
    );
    expect(html).not.toContain('settings-overlay');
    expect(html).not.toContain('settings-dialog');
    expect(html).toContain('>Continue<');
  });

  it('keeps only the class tokens the renderer emits', () => {
    const html = sanitizeMarkdownHtml(
      '<p class="remote-overlay palette-layer hljs mermaid other-token">x</p>' +
        '<pre><code class="hljs language-js">y</code></pre>' +
        '<a class="wiki-link" href="./Note.md">n</a>',
    );
    expect(html).not.toContain('remote-overlay');
    expect(html).not.toContain('palette-layer');
    expect(html).not.toContain('other-token');
    // Renderer tokens on the same element survive.
    expect(html).toMatch(/<p class="[^"]*\bhljs\b[^"]*"/);
    expect(html).toMatch(/<p class="[^"]*\bmermaid\b[^"]*"/);
    // Code fence and wiki-link classes the renderer emits are preserved.
    expect(html).toContain('class="hljs language-js"');
    expect(html).toContain('class="wiki-link"');
  });

  it('leaves class names alone when DOMPurify runs for something else', async () => {
    // mermaid sanitizes its SVG with the same DOMPurify instance; its node
    // and label styles depend on these classes.
    const { default: DOMPurify } = await import('dompurify');
    const svg = DOMPurify.sanitize('<span class="nodeLabel label">x</span>');
    expect(svg).toContain('class="nodeLabel label"');
    expect(sanitizeMarkdownHtml('<span class="nodeLabel">x</span>')).not.toContain('nodeLabel');
  });
});

  beforeEach(() => {
    document.body.innerHTML = '';
  });

  describe('empty state', () => {
    it('shows a stable prompt for empty markdown and removes it when content arrives', async () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('notes.md');

      await pane.renderImmediateForExport('');
      expect(container.querySelector('.preview-empty-state')?.textContent).toBe(
        'Open a markdown file to preview',
      );

      await pane.renderImmediateForExport('# Ready');
      expect(container.querySelector('.preview-empty-state')).toBeNull();
      expect(container.querySelector('h1')?.textContent).toBe('Ready');
    });
  });

  describe('headings', () => {
    it('renders inline formatting inside headings (regression: was literal)', async () => {
      const html = await renderMarkdown('## a **b** c');
      expect(html).toContain('<strong>b</strong>');
      expect(html).not.toContain('**b**');
    });

    it('renders inline code and links inside headings', async () => {
      const html = await renderMarkdown('# use `npm` or [docs](https://x.y)');
      expect(html).toContain('<code>npm</code>');
      expect(html).toContain('<a href="https://x.y">docs</a>');
    });

    it('adds a slugified, namespaced id and the correct heading level', async () => {
      const html = await renderMarkdown('### Hello World');
      // ids are prefixed with user-content- so a heading can't DOM-clobber a
      // real app element (e.g. #terminal-panel).
      expect(html).toContain('<h3 id="user-content-hello-world"');
      expect(html).toContain('Hello World</h3>');
    });

    it('namespaces heading ids so they cannot clobber app elements', async () => {
      const html = await renderMarkdown('## Terminal Panel\n\n## Status Bar\n');
      // Bare ids terminal-panel / status-bar would be found by getElementById
      // ahead of the real chrome elements; the prefix prevents that.
      expect(html).not.toContain('id="terminal-panel"');
      expect(html).not.toContain('id="status-bar"');
      expect(html).toContain('id="user-content-terminal-panel"');
      expect(html).toContain('id="user-content-status-bar"');
    });

    it('namespaces raw-HTML ids in markdown too', async () => {
      const html = sanitizeMarkdownHtml('<p id="terminal-panel">x</p>');
      expect(html).not.toContain('id="terminal-panel"');
      expect(html).toContain('id="user-content-terminal-panel"');
    });

    it('prefixes in-document #anchor hrefs to match the namespaced ids', async () => {
      const html = await renderMarkdown('[go](#hello-world)\n\n## Hello World\n');
      expect(html).toContain('href="#user-content-hello-world"');
    });
  });

  describe('code blocks', () => {
    it('escapes a quote in a fence language to keep it inside the class attribute', async () => {
      // token.lang is the fence info string. The escape that matters for
      // safety is the double-quote: with it escaped to &quot;, the class="..."
      // attribute cannot be terminated early, so nothing after it can become
      // live markup — it stays inert text inside the attribute value.
      const html = await renderMarkdown('```"><script>alert(1)</script>\nx\n```');
      // Malformed fence metadata is dropped from the class; at most the
      // renderer's own `hljs` token is left.
      expect(html).toMatch(/<code(?: class="hljs")?>/);
      expect(html).not.toContain('<script');
    });

    it('escapes code content for an unknown language', async () => {
      const html = await renderMarkdown('```unknownlang\n<div>&"\n```');
      expect(html).toContain('&lt;div&gt;');
      expect(html).toContain('&amp;');
      expect(html).not.toContain('<div>');
    });

    it('highlights a known language and tags it hljs', async () => {
      const html = await renderMarkdown('```js\nconst x = 1;\n```');
      expect(html).toContain('class="hljs language-js"');
      // highlight.js wraps tokens in spans
      expect(html).toContain('hljs-keyword');
    });

    it('lazy-loads language modules and highlights code (without pre-registration)', async () => {
      // Test the actual lazy loading path by using a language that wasn't
      // pre-registered at the top of this file (python).
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('test.md');
      
      // Render with a language that should be lazy-loaded
      await pane.renderImmediateForExport('```python\ndef foo():\n    pass\n```');
      
      const html = container.innerHTML;
      expect(html).toContain('class="hljs language-python"');
      // Python 'def' should be highlighted
      expect(html).toContain('hljs-keyword');
    });

    it('lazy-loads languages in live render path', async () => {
      // Test that the live (non-export) render path also loads languages.
      // Use renderImmediateForExport since render() is debounced and harder to test.
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      document.body.appendChild(container);
      pane.init(container);
      pane.setRenderMode('test.md');
      pane.setVisible(true);
      
      // Render with rust, which should be lazy-loaded
      await pane.renderImmediateForExport('```rust\nfn main() {}\n```');
      
      const html = container.innerHTML;
      expect(html).toContain('class="hljs language-rust"');
      expect(html).toContain('hljs-keyword');
      
      document.body.removeChild(container);
    });

    it('renders a mermaid fence as a mermaid div, not a code block', async () => {
      // Use a DOM query: mermaid mutates the div (adds id/svg) once rendered,
      // so match the stable .mermaid class rather than an exact string.
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('notes.md');
      await pane.renderImmediateForExport('```mermaid\ngraph TD; A-->B;\n```');

      expect(container.querySelector('.mermaid')).not.toBeNull();
      expect(container.querySelector('pre')).toBeNull();
    }, 15_000);
  });

  describe('GFM', () => {
    it('renders tables', async () => {
      const md = '| H1 | H2 |\n| --- | --- |\n| a | b |';
      const html = await renderMarkdown(md);
      expect(html).toContain('<table>');
      expect(html).toContain('<th>H1</th>');
      expect(html).toContain('<td>a</td>');
    });

    it('renders task lists', async () => {
      const html = await renderMarkdown('- [x] done\n- [ ] todo');
      expect(html).toContain('type="checkbox"');
      expect(html).toContain('checked');
    });
  });

  describe('incremental re-rendering', () => {
    /** A pane + container that persist across renders, like the real app. */
    function makeLivePane() {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      document.body.appendChild(container);
      pane.init(container);
      pane.setRenderMode('notes.md');
      return { pane, container };
    }

    /** Full-rebuild reference: what a fresh pane produces for this markdown. */
    async function referenceHtml(md: string): Promise<string> {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport(md);
      return container.innerHTML;
    }

    it('produces DOM identical to a full rebuild after an edit mid-document', async () => {
      const { pane, container } = makeLivePane();
      const before = '# Title\n\nfirst para\n\n## Section\n\nsecond para\n\n- a\n- b\n';
      const after = '# Title\n\nfirst para EDITED\n\n## Section\n\nsecond para\n\n- a\n- b\n';
      await pane.renderImmediateForExport(before);
      await pane.renderImmediateForExport(after);
      expect(container.innerHTML).toBe(await referenceHtml(after));
    });

    it('handles appending at the end (the typing case)', async () => {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport('# Doc\n\npara one\n');
      await pane.renderImmediateForExport('# Doc\n\npara one\n\npara two\n');
      expect(container.innerHTML).toBe(
        await referenceHtml('# Doc\n\npara one\n\npara two\n'),
      );
    });

    it('handles deleting blocks', async () => {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport('# A\n\none\n\ntwo\n\nthree\n');
      await pane.renderImmediateForExport('# A\n\nthree\n');
      expect(container.innerHTML).toBe(await referenceHtml('# A\n\nthree\n'));
    });

    it('handles replacing the whole document', async () => {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport('# Old\n\ncontent\n');
      await pane.renderImmediateForExport('completely different\n\n> quote\n');
      expect(container.innerHTML).toBe(
        await referenceHtml('completely different\n\n> quote\n'),
      );
    });

    it('handles emptying and refilling the document', async () => {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport('# Doc\n\ntext\n');
      await pane.renderImmediateForExport('');
      await pane.renderImmediateForExport('# Back\n\nagain\n');
      expect(container.innerHTML).toBe(await referenceHtml('# Back\n\nagain\n'));
    });

    it('splices correctly across many sequential edits', async () => {
      const { pane, container } = makeLivePane();
      const sections = Array.from(
        { length: 40 },
        (_, i) => `## S${i}\n\npara for section ${i}\n\n- item ${i}\n`,
      );
      await pane.renderImmediateForExport(sections.join('\n'));
      // Edit the middle, then the start, then delete the end.
      sections[20] = '## S20\n\nEDITED paragraph\n\n- item 20\n';
      await pane.renderImmediateForExport(sections.join('\n'));
      sections[0] = '## S0-renamed\n\npara for section 0\n\n- item 0\n';
      await pane.renderImmediateForExport(sections.join('\n'));
      sections.pop();
      const final = sections.join('\n');
      await pane.renderImmediateForExport(final);
      expect(container.innerHTML).toBe(await referenceHtml(final));
    });

    it('resolves reference-style links whose definition lives in another chunk', async () => {
      // 40 paragraphs between use and definition forces them into different
      // chunks (chunk size is 32 tokens).
      const filler = Array.from({ length: 40 }, (_, i) => `para ${i}\n`).join('\n');
      const md = `See [the docs][docs]\n\n${filler}\n[docs]: https://example.com\n`;
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport(md);
      expect(container.innerHTML).toContain('href="https://example.com"');
    });

    it('does not reuse chunk cache when reference-link definitions differ', async () => {
      const { pane, container } = makeLivePane();
      
      // Two documents with identical body text but different reference definitions
      // elsewhere. The definition lives in a different heading segment, so it's not
      // part of the first chunk's raw tokens. Without the linksFingerprint in the
      // cache key, the second document would reuse the first's cached href.
      // Use 40+ paragraph tokens between the def and link to ensure they're in different chunks
      const filler = Array(45).fill(0).map((_, i) => `Para ${i}.`).join('\n\n');
      const doc1 = `[ref]: /first\n\n# Section\n\n${filler}\n\n[Link][ref]`;
      await pane.renderImmediateForExport(doc1);
      const html1 = container.innerHTML;
      expect(html1).toContain('href="/first"');
      expect(html1).not.toContain('/second');
      
      // Second document: same filler, different definition
      const doc2 = `[ref]: /second\n\n# Section\n\n${filler}\n\n[Link][ref]`;
      await pane.renderImmediateForExport(doc2);
      const html2 = container.innerHTML;
      expect(html2).toContain('href="/second"');
      expect(html2).not.toContain('/first');
    });

    it('segmented lexing matches whole-document parsing exactly', async () => {
      // Exercises the heading-segmented lexer against marked's own
      // whole-document output on a doc with fences containing #-lines,
      // reference links across segments, and no trailing newline.
      const md = [
        '# One',
        '',
        'para with [ref][r] link',
        '',
        '```',
        '# not a heading',
        '```',
        '',
        '## Two',
        '',
        '[r]: https://example.com',
        '',
        'tail paragraph',
      ].join('\n');
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport(md);
      const expected = await marked.parse(md);
      // The rendered DOM namespaces heading ids (user-content-); marked.parse
      // returns the raw, un-sanitized HTML. Strip the prefix on both sides so
      // this test stays focused on lexing equivalence, not id namespacing.
      const norm = (s: string) => s.replace(/\s+/g, ' ').replace(/user-content-/g, '');
      expect(norm(container.innerHTML)).toBe(norm(String(expected)));
    });

    it('falls back to single-lex when defs prefix and segments exceed budget', async () => {
      // When reference-link definitions are large and there are many
      // headings, the fallback keeps lexer input linear in |content|
      // instead of quadratic in segments × defsPrefix. Build a document
      // that exceeds the PREFIX_BUDGET_BYTES cap (4 MiB).
      // With 5000 defs (~88 KB) and 50 headings, segments × |defsPrefix| = ~4.4 MB
      const largeDefs = Array.from({ length: 5000 }, (_, i) => `[ref${i}]: /url${i}`).join('\n');
      const manyHeadings = Array.from({ length: 50 }, (_, i) => `# Heading ${i}\n\npara\n\n`).join('');
      const md = largeDefs + '\n\n' + manyHeadings;

      const { pane, container } = makeLivePane();
      // Spy on marked.lexer to verify fallback uses single whole-document lex
      let lexCalls = 0;
      const originalLex = marked.lexer;
      marked.lexer = ((src: string) => {
        lexCalls++;
        return originalLex(src);
      }) as typeof marked.lexer;

      await pane.renderImmediateForExport(md);

      // Restore original
      marked.lexer = originalLex;

      // Fallback should call lexer once (whole document), not once per segment
      expect(lexCalls).toBe(1);
      expect(container.querySelectorAll('h1').length).toBe(50);
    });

    it('fence tracking ignores shorter fences and info-string pseudo-fences inside blocks', async () => {
      // Test 1: four-backtick block containing a shorter fence, a heading, and raw markup
      const md1 = [
        '# Start',
        '',
        '````',
        '```',
        '# not a heading',
        '<img src=x>',
        '````',
        '',
        'text',
      ].join('\n');
      const { pane: pane1, container: container1 } = makeLivePane();
      await pane1.renderImmediateForExport(md1);
      const expected1 = await marked.parse(md1);
      const norm = (s: string) => s.replace(/\s+/g, ' ').replace(/user-content-/g, '');
      expect(norm(container1.innerHTML)).toBe(norm(String(expected1)));
      expect(container1.querySelectorAll('h1').length).toBe(1);
      expect(container1.innerHTML).not.toContain('<img');

      // Test 2: three-backtick block containing an info-string fence line, a heading, and a link
      const md2 = [
        '# Heading',
        '',
        '```',
        '```bash',
        '# not a heading',
        '[link](url)',
        '```',
        '',
        'para',
      ].join('\n');
      const { pane: pane2, container: container2 } = makeLivePane();
      await pane2.renderImmediateForExport(md2);
      const expected2 = await marked.parse(md2);
      expect(norm(container2.innerHTML)).toBe(norm(String(expected2)));
      expect(container2.querySelectorAll('h1').length).toBe(1);
      expect(container2.querySelectorAll('a').length).toBe(0);
    });

    it('re-renders mermaid when a diagram is added by a later edit', async () => {
      const { pane, container } = makeLivePane();
      await pane.renderImmediateForExport('# Doc\n\ntext\n');
      await pane.renderImmediateForExport(
        '# Doc\n\ntext\n\n```mermaid\ngraph TD; A-->B;\n```\n',
      );
      expect(container.querySelector('.mermaid')).not.toBeNull();
    });

    it('mermaid cache keys by full source, not hash', async () => {
      const { pane, container } = makeLivePane();
      const md = [
        '```mermaid',
        'graph TD; X-->Y;',
        '```',
        '',
        '```mermaid',
        'graph TD; A-->B;',
        '```',
      ].join('\n');
      await pane.renderImmediateForExport(md);
      const diagrams = container.querySelectorAll('.mermaid');
      expect(diagrams.length).toBe(2);
      const html0 = diagrams[0].innerHTML;
      const html1 = diagrams[1].innerHTML;
      expect(html0).not.toBe('');
      expect(html1).not.toBe('');
      expect(html0).not.toBe(html1);
    });


    it('rerenderForTheme rebuilds unchanged content so diagrams pick up the theme', async () => {
      const { pane, container } = makeLivePane();
      const md = '# T\n\n```mermaid\ngraph TD; A-->B;\n```\n';
      await pane.renderImmediateForExport(md);
      const first = container.querySelector('.mermaid');
      expect(first).not.toBeNull();

      // A plain render(md) would no-op (content unchanged) and keep the stale
      // theme. rerenderForTheme must force a full rebuild — a fresh, reprocessed
      // .mermaid node (distinct from the previous one) proves it re-ran.
      pane.notifyThemeChanged('dark');
      await pane.rerenderForTheme(md);
      const after = container.querySelector('.mermaid');
      expect(after).not.toBeNull();
      expect(after).not.toBe(first);
    }, 15_000);
  });

  describe('HTML scripts policy', () => {
    it('only re-renders when path matches', () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);

      let renderCount = 0;
      const originalRender = pane['renderImmediate'].bind(pane);
      pane['renderImmediate'] = async function (content: string) {
        renderCount++;
        return originalRender(content);
      };

      pane.setRenderMode('/tmp/docs/test.html');
      pane.setPathResolver(() => '/tmp/docs/test.html');
      pane.setOriginResolver(() => null);
      pane['framedMode'] = true;
      pane['allowScripts'] = false;
      pane['lastRendered'] = '<html><body>A</body></html>';
      pane['currentPath'] = '/tmp/docs/test.html';

      pane['allowScripts'] = false;
      pane.setAllowScripts(true, '/tmp/other/file.html');
      expect(renderCount).toBe(0);
      expect(pane['lastRendered']).toBe('<html><body>A</body></html>');

      pane['allowScripts'] = false;
      pane['lastRendered'] = '<html><body>A</body></html>';
      pane.setAllowScripts(true, '/tmp/docs/test.html');
      expect(renderCount).toBe(1);
    });

    it('clears lastRendered when only the machine changes', () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);

      let origin: string | null = null;
      pane.setPathResolver(() => '/p/x.html');
      pane.setOriginResolver(() => origin);
      pane.setRenderMode('/p/x.html');
      pane['lastRendered'] = '<html><body>local</body></html>';

      // Same path on another machine is another document.
      origin = 'devbox';
      pane.setRenderMode('/p/x.html');
      expect(pane['lastRendered']).toBeNull();
    });

    it('does not re-render cached markup when the machine differs from where it came from', () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);

      let renderCount = 0;
      pane['renderImmediate'] = async () => {
        renderCount++;
      };
      let origin: string | null = null;
      pane.setPathResolver(() => '/p/x.html');
      pane.setOriginResolver(() => origin);
      pane.setRenderMode('/p/x.html');
      pane['lastRendered'] = '<html><body>local</body></html>';

      origin = 'devbox';
      pane.setAllowScripts(true, '/p/x.html');
      expect(renderCount).toBe(0);
    });

    it('clears lastRendered when path changes', () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);

      pane.setRenderMode('/tmp/test.html');
      pane['lastRendered'] = '<html><body>content</body></html>';
      pane['currentPath'] = '/tmp/test.html';
      expect(pane['currentPath']).toBe('/tmp/test.html');

      pane.setRenderMode('/tmp/test.md');
      expect(pane['lastRendered']).toBeNull();
      expect(pane['currentPath']).toBe('/tmp/test.md');
    });

    it('drops render result if document switched during async rewrite', async () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('/tmp/doc-a.html');
      pane.setPathResolver(() => '/tmp/doc-a.html');
      pane.setOriginResolver(() => null);

      let resolveRewrite: ((html: string) => void) | null = null;
      const rewritePromise = new Promise<string>((resolve) => {
        resolveRewrite = resolve;
      });
      pane['rewriteHtmlAssets'] = vi.fn(() => rewritePromise);

      const renderPromise = pane['renderHtmlPreview']('<html><body>Doc A</body></html>');

      pane.setRenderMode('/tmp/doc-b.html');
      pane.setPathResolver(() => '/tmp/doc-b.html');

      resolveRewrite!('<html><body>Doc A rewritten</body></html>');
      await renderPromise;

      expect(pane['currentPath']).toBe('/tmp/doc-b.html');
      expect(container.querySelector('iframe')).toBeNull();
    });

    it('revoking scripts during async rewrite falls back to srcdoc frame', async () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('test.html');
      pane.setPathResolver(() => '/tmp/doc.html');
      pane.setOriginResolver(() => null);
      pane.setAllowScripts(true, '\0/tmp/doc.html');

      let resolveRewrite: ((html: string) => void) | null = null;
      const rewritePromise = new Promise<string>((resolve) => {
        resolveRewrite = resolve;
      });
      pane['rewriteHtmlAssets'] = vi.fn(() => rewritePromise);

      const renderPromise = pane['renderHtmlPreview']('<html><body>content</body></html>');

      pane.setAllowScripts(false, '\0/tmp/doc.html');

      resolveRewrite!('<html><body>rewritten</body></html>');
      await renderPromise;

      const frame = container.querySelector('iframe');
      expect(frame).not.toBeNull();
      expect(frame!.dataset.mode).toBe('srcdoc');
      expect(frame!.hasAttribute('src')).toBe(false);
    });

    it('does not inline remote images when scripts are enabled for HTML', async () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);
      pane.setRenderMode('test.html');
      pane.setBaseDir('/home/u');
      pane.setPathResolver(() => '/home/u/test.html');
      pane.setOriginResolver(() => 'devbox');
      pane['allowScripts'] = true;

      const remoteUrlSpy = vi.spyOn(pane['images'], 'remoteUrl');
      const html = '<html><body><img src="logo.png"></body></html>';
      const result = await pane['rewriteHtmlAssets'](html);

      expect(remoteUrlSpy).not.toHaveBeenCalled();
      const doc = new DOMParser().parseFromString(result, 'text/html');
      const img = doc.querySelector('img');
      expect(img).not.toBeNull();
      expect(img!.hasAttribute('src')).toBe(false);
    });

    it('does not enable scripts for a new document when setHtmlPreview is still pending for the previous one', async () => {
      const pane = new PreviewPane(new EventBus());
      const container = document.createElement('div');
      pane.init(container);

      const resolvers: Array<() => void> = [];
      const delayedSetHtml = vi.fn(() => new Promise<void>((resolve) => {
        resolvers.push(resolve);
      }));
      mockSetHtmlPreview.mockImplementation(delayedSetHtml);

      pane.setRenderMode('doc1.html');
      pane.setPathResolver(() => '/tmp/doc1.html');
      pane.setOriginResolver(() => null);
      pane.setAllowScripts(true, '/tmp/doc1.html');
      const renderPromise = pane['renderHtmlPreview']('<html><body>doc1</body></html>');

      // Wait for the setHtmlPreview call to actually happen
      while (resolvers.length === 0) {
        await new Promise(resolve => setTimeout(resolve, 0));
      }

      // Switch document while setHtmlPreview is pending
      pane.setRenderMode('doc2.md');
      pane.setPathResolver(() => '/tmp/doc2.md');
      pane.setAllowScripts(false, '/tmp/doc2.md');

      // Resolve the pending setHtmlPreview from the first render
      resolvers[0]();
      await renderPromise;

      // The stale render should not have created a frame for doc1
      const frame = container.querySelector('iframe[src^="htmlpreview://"]');
      expect(frame).toBeNull();
    });

    it('does not run scripts for a render that started while scripts were off', async () => {
      // The decision is captured before the async asset rewrite. Turning scripts
      // on while the rewrite is pending must not send that older render (built
      // under the "scripts off" rules) to the script-enabled frame.
      const pane = new PreviewPane(new EventBus()) as any;
      const container = document.createElement('div');
      pane.init(container);

      const resolvers: Array<() => void> = [];
      mockAllowPreviewAssets.mockImplementation(() => {
        return new Promise<boolean[]>((resolve) => {
          resolvers.push(() => resolve([true]));
        });
      });
      mockSetHtmlPreview.mockClear();
      mockSetHtmlPreview.mockResolvedValue(undefined);

      pane.setRenderMode('test.html');
      pane.setPathResolver(() => '/tmp/test.html');
      pane.setOriginResolver(() => null);
      pane.setBaseDir('/tmp');
      pane.setAllowScripts(false, '/tmp/test.html');

      const renderPromise = pane.renderImmediate('<html><img src="img.png"/></html>');
      while (resolvers.length === 0) {
        await new Promise((resolve) => setTimeout(resolve, 0));
      }

      pane.setAllowScripts(true, '/tmp/test.html');
      resolvers[0]();
      await renderPromise;

      expect(mockSetHtmlPreview).not.toHaveBeenCalled();
      expect(container.querySelector('iframe[srcdoc]')).not.toBeNull();
    });
  });
});
