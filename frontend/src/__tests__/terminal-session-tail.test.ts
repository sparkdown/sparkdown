// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { sessionPrefixFor, sessionTail } from '../terminal';

describe('sessionTail', () => {
  it('cuts this workspace prefix', () => {
    expect(sessionTail('sd-54d69607-bash-1', 'sd-54d69607-')).toBe('bash-1');
    expect(sessionTail('sd-54d69607-zsh-3-a-claude', 'sd-54d69607-')).toBe('zsh-3-a-claude');
  });
  it('cuts another sd- prefix, such as a session from before a folder was open', () => {
    expect(sessionTail('sd-none-bash-1', 'sd-54d69607-')).toBe('bash-1');
    expect(sessionTail('sd-aaaaaaaa-fish-2', 'sd-54d69607-')).toBe('fish-2');
  });
  it('leaves other names alone', () => {
    expect(sessionTail('work', 'sd-54d69607-')).toBe('work');
  });
});

describe('sessionPrefixFor', () => {
  it('one prefix per folder, one per window with no folder', () => {
    expect(sessionPrefixFor('/w', 'w-a')).toBe(sessionPrefixFor('/w', 'w-b'));
    const a = sessionPrefixFor(null, 'w-a');
    const b = sessionPrefixFor(null, 'w-b');
    expect(a).not.toBe(b);
    expect(a).not.toBe('sd-none-');
    expect(a).toMatch(/^sd-[0-9a-f]{8}-$/);
    // sessionTail reads either back.
    expect(sessionTail(`${a}zsh-2`, sessionPrefixFor('/w', 'w-a'))).toBe('zsh-2');
    // Outside Tauri there is no window label.
    expect(sessionPrefixFor(null, null)).toBe('sd-none-');
  });
});
