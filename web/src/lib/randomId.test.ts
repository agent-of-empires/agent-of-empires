import { afterEach, describe, expect, it, vi } from "vitest";
import { newRandomId } from "./randomId";

describe("newRandomId", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("returns unique non-empty ids with and without randomUUID or getRandomValues", () => {
    const real = globalThis.crypto;
    const cryptos: [string, unknown][] = [
      ["native", real],
      ["getRandomValues only", { getRandomValues: (a: Uint8Array) => real.getRandomValues(a) }],
      ["none", {}],
      ["undefined", undefined],
    ];
    for (const [name, c] of cryptos) {
      vi.stubGlobal("crypto", c);
      const ids = new Set(Array.from({ length: 50 }, newRandomId));
      expect(ids.size, name).toBe(50);
      expect([...ids].every(Boolean), name).toBe(true);
    }
  });
});
