import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";

// Every copy of ws in the lockfile, top-level or nested, is 8.23.4 or later.
const lock = JSON.parse(readFileSync(new URL("../package-lock.json", import.meta.url), "utf8"));

function atLeast(version: string, floor: [number, number, number]): boolean {
  const parts = version.split(".").map((p) => Number.parseInt(p, 10));
  for (let i = 0; i < 3; i++) {
    if (parts[i] !== floor[i]) return parts[i] > floor[i];
  }
  return true;
}

describe("worker lockfile", () => {
  it("records ws 8.23.4 or later for every copy", () => {
    const copies = Object.entries(lock.packages as Record<string, { version?: string }>)
      .filter(([key]) => key === "node_modules/ws" || key.endsWith("/node_modules/ws"))
      .map(([key, entry]) => [key, entry.version ?? "0.0.0"] as const);
    expect(copies.length).toBeGreaterThan(0);
    for (const [key, version] of copies) {
      expect(atLeast(version, [8, 23, 4]), `${key} is ${version}`).toBe(true);
    }
  });
});
