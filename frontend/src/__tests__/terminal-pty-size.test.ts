// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { ptySizeUsable } from '../terminal';

describe('ptySizeUsable', () => {
  it("refuses xterm's minimum fit from a container with no width", () => {
    expect(ptySizeUsable(2, 1)).toBe(false);
    expect(ptySizeUsable(2, 24)).toBe(false);
    expect(ptySizeUsable(80, 1)).toBe(false);
  });
  it('accepts real pane sizes', () => {
    expect(ptySizeUsable(58, 8)).toBe(true);
    expect(ptySizeUsable(20, 2)).toBe(true);
    expect(ptySizeUsable(200, 60)).toBe(true);
  });
});
