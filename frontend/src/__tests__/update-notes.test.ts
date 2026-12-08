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
