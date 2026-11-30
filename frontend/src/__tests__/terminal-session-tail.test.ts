// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { sessionTail } from '../terminal';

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
