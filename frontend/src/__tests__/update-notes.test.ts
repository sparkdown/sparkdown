// @vitest-environment jsdom
import { describe, it, expect } from 'vitest';
import { highlightsFromNotes, renderNotes, MAX_NOTES_CHARS } from '../update-notes';

describe('highlightsFromNotes', () => {
  it('takes the Highlights section with its Before you update line', () => {
    const notes = [
      'SparkDown 0.4.9',
      '',
      '### Highlights',
      '- One',
      '- Two',
      '',
      '**Before you update:** read this.',
      '',
      '### Fixed',
      '- Other',
    ].join('\n');
    expect(highlightsFromNotes(notes)).toBe('- One\n- Two\n\n**Before you update:** read this.');
  });

  it('keeps deeper headings inside the section', () => {
    const notes = '## Highlights\n- A\n### Detail\n- B\n## Next\n- C';
    expect(highlightsFromNotes(notes)).toBe('- A\n### Detail\n- B');
  });

  it('shows all of older notes that have no Highlights heading', () => {
    expect(highlightsFromNotes('### Fixed\n- A fix\n')).toBe('### Fixed\n- A fix');
  });

  it('is empty for missing notes', () => {
    expect(highlightsFromNotes(null)).toBe('');
    expect(highlightsFromNotes('   \n')).toBe('');
  });

  it('caps very long notes at a line end', () => {
    const long = Array.from({ length: 400 }, (_, i) => `- line ${i} ${'x'.repeat(20)}`).join('\n');
    const out = highlightsFromNotes(long);
    expect(out.length).toBeLessThanOrEqual(MAX_NOTES_CHARS + 2);
    expect(out.endsWith('\n…')).toBe(true);
  });

  it('reads a long heading line within a time limit', async () => {
    // Typed loosely: the frontend tsconfig has no Node types.
    const vm: {
      runInNewContext(code: string, context: object, options: { timeout: number }): unknown;
    } = await import('node:vm' as string);
    const mod: { stripTypeScriptTypes(code: string): string } = await import('node:module' as string);
    const source: string = (await import('../update-notes.ts?raw')).default;
    const code = mod.stripTypeScriptTypes(source)
      .replace("import { trapFocus } from './modal';", '')
      .replace(/^export /gm, '');
    const long = `# a${' '.repeat(30000)}a`;
    let result: string | null = null;
    try {
      result = vm.runInNewContext(
        `${code}\nhighlightsFromNotes(notes);`,
        { notes: `${long}\n## Highlights ##\n- A\n## Next\n- B` },
        { timeout: 2000 },
      ) as string;
    } catch {
      result = null;
    }
    expect(result).toBe('- A');
  });

  it('keeps the existing heading text and closing marks', () => {
    const el = document.createElement('div');
    const cases: [string, string | null][] = [
      ['## Highlights ##', 'Highlights'],
      ['# C#', 'C'],
      ['#   Spaced title   ', 'Spaced title'],
      ['# Title # #', 'Title #'],
      ['# ###', ''],
      ['#\u00a0Highlights\u00a0##', 'Highlights'],
      ['####### Seven', null],
      ['#No space', null],
    ];
    for (const [line, title] of cases) {
      renderNotes(line, el);
      const h = el.querySelector('.update-notes-heading');
      expect(h ? h.textContent : null).toBe(title);
    }
    expect(highlightsFromNotes('# Highlights###\n- A')).toBe('- A');
  });
});

describe('renderNotes', () => {
  it('renders bullets, bold, code and paragraphs as elements with text only', () => {
    const el = document.createElement('div');
    renderNotes('- **Bold:** text with `code`\n  and more\n- Two\n\nA paragraph\nwrapped.', el);
    const items = el.querySelectorAll('li');
    expect(items).toHaveLength(2);
    expect(items[0].querySelector('strong')?.textContent).toBe('Bold:');
    expect(items[0].querySelector('code')?.textContent).toBe('code');
    expect(items[0].textContent).toBe('Bold: text with code and more');
    expect(el.querySelector('p')?.textContent).toBe('A paragraph wrapped.');
  });

  it('keeps HTML in the notes as text and shows a link by its label', () => {
    const el = document.createElement('div');
    renderNotes('- <img src=x onerror="alert(1)"> and <b>tag</b>\n- see [the docs](https://example.com)', el);
    expect(el.querySelector('img')).toBeNull();
    expect(el.querySelector('b')).toBeNull();
    expect(el.querySelector('a')).toBeNull();
    const items = [...el.querySelectorAll('li')].map((li) => li.textContent);
    expect(items[0]).toBe('<img src=x onerror="alert(1)"> and <b>tag</b>');
    expect(items[1]).toBe('see the docs');
  });

  it('renders headings as plain bold lines', () => {
    const el = document.createElement('div');
    renderNotes('### Detail\n- B', el);
    expect(el.querySelector('.update-notes-heading')?.textContent).toBe('Detail');
    expect(el.querySelector('h3')).toBeNull();
  });
});
