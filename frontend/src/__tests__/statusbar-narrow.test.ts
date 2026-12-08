// @vitest-environment jsdom
/**
 * The status bar in a narrow window (down to the 600 px minimum): which
 * items shrink, in which order, and which keep their size. Computed styles
 * of the real index.html status bar under statusbar.css.
 */
import { describe, it, expect, beforeAll } from 'vitest';

const fs: { readFileSync(p: string, enc: string): string } = await import('node:fs' as string);

function mountRealStatusBar(): void {
  const html = fs.readFileSync('index.html', 'utf8');
  const start = html.indexOf('<div id="status-bar"');
  const end = html.indexOf('<script', start);
  const bar = html.slice(start, html.lastIndexOf('</div>', end));
  const style = document.createElement('style');
  style.textContent = fs.readFileSync('src/styles/statusbar.css', 'utf8');
  document.head.replaceChildren(style);
  document.body.innerHTML = bar;
  // The update chip as updater.ts fills it: label, then its buttons.
  const chip = document.getElementById('status-update')!;
  chip.classList.remove('hidden');
  chip.innerHTML =
    '<span class="status-update-label">Update 0.4.9 available</span>' +
    '<button class="status-update-btn">What\'s new</button>' +
    '<button class="status-update-btn">Dismiss</button>';
}

const cs = (el: Element) => getComputedStyle(el);
const shrink = (sel: string) => Number(cs(document.querySelector(sel)!).flexShrink);

const barChildren = () => [...document.getElementById('status-bar')!.children];
const id = (el: Element) => el.id || el.className;

describe('status bar in a narrow window', () => {
  beforeAll(mountRealStatusBar);

  it('keeps Ln/Col, Wrap and the update buttons at their size', () => {
    expect(shrink('#status-cursor')).toBe(0);
    expect(shrink('#status-wrap')).toBe(0);
    for (const b of document.querySelectorAll('.status-update-btn')) {
      expect(Number(cs(b).flexShrink)).toBe(0);
    }
    // Ln/Col and Wrap are bar items of their own, not in the counts group
    // that drops items.
    const bar = document.getElementById('status-bar')!;
    expect(document.getElementById('status-cursor')!.parentElement).toBe(bar);
    expect(document.getElementById('status-wrap')!.parentElement).toBe(bar);
  });

  it('shrinks only the chip label, with an ellipsis, not the chip as one box', () => {
    // The chip box takes no space, so its label and buttons are bar items:
    // the label can give way while the buttons stay.
    expect(cs(document.getElementById('status-update')!).display).toBe('contents');
    const label = cs(document.querySelector('.status-update-label')!);
    expect(Number(label.flexShrink)).toBeGreaterThan(0);
    // It keeps a few letters and the ellipsis ("Update…") rather than vanishing.
    expect(parseFloat(label.minWidth)).toBeGreaterThan(0);
    expect(label.overflow).toBe('hidden');
    expect(label.textOverflow).toBe('ellipsis');
    expect(label.whiteSpace).toBe('nowrap');
  });

  it('a hidden chip still takes no room', () => {
    const chip = document.getElementById('status-update')!;
    chip.classList.add('hidden');
    expect(cs(chip).display).toBe('none');
    chip.classList.remove('hidden');
  });

  it('drops whole counts instead of cutting them', () => {
    const group = document.getElementById('status-counts')!;
    expect([...group.children].map((c) => c.id)).toEqual([
      'status-words',
      'status-reading-time',
      'status-chars',
      'status-lines',
    ]);
    const g = cs(group);
    expect(g.flexWrap).toBe('wrap');
    expect(g.overflow).toBe('hidden');
    expect(g.minWidth).toBe('0px');
    // Each count fills a whole line, so one that wraps is out of sight.
    for (const c of group.children) expect(cs(c).height).toBe('100%');
    // A zero-width first item: the first count also wraps away when it no
    // longer fits, instead of staying on the line cut mid-word.
    const before = getComputedStyle(group, '::before');
    expect(before.width).toBe('0px');
    expect(before.height).toBe('100%');
  });

  it('gives way in order: path, counts, chip label, then the left labels', () => {
    const path = shrink('#status-path');
    const label = shrink('.status-update-label');
    const counts = shrink('#status-counts');
    const left = ['#status-branch', '#status-remote', '#status-agent'].map(shrink);
    // Weights far apart, so each only shrinks once the one before is gone.
    // Shrinking is shared by weight times width: the left labels' weight is
    // so small that they lose far less than a pixel (no stray "m…" for
    // "main") while the label or the counts can still give way.
    expect(path).toBeGreaterThanOrEqual(counts * 100);
    expect(counts).toBeGreaterThanOrEqual(label * 100);
    for (const l of left) {
      expect(l).toBeGreaterThan(0);
      expect(label).toBeGreaterThanOrEqual(l * 1e5);
    }
    for (const sel of ['#status-path', '#status-counts', '#status-branch', '#status-remote', '#status-agent']) {
      expect(cs(document.querySelector(sel)!).minWidth, sel).toBe('0px');
    }
  });

  it('nothing else in the bar shrinks', () => {
    const shrinking = barChildren()
      .filter((el) => Number(cs(el).flexShrink) > 0)
      .map(id);
    expect(shrinking.sort()).toEqual(
      [
        'status-agent',
        'status-branch',
        'status-counts',
        'status-path',
        'status-remote',
        'status-spacer',
      ].sort(),
    );
  });
});
