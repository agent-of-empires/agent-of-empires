// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";

afterEach(() => vi.resetModules());

it("reads a code typed or in a link, and nothing else", async () => {
  const { parseDeviceCode } = await import("./deviceCode");
  for (const input of ["BCDF-GHJK", " bcdf ghjk ", "https://aoe.example.com/login#code=BCDF-GHJK"]) {
    expect(parseDeviceCode(input)).toBe("BCDFGHJK");
  }
  for (const input of ["", "BCDF-GHJ", "ABCD-EFGH", "a".repeat(64), "https://aoe.example.com/?token=BCDFGHJK"]) {
    expect(parseDeviceCode(input)).toBeNull();
  }
});

it("takes a scanned code out of the address and the history entry, and keeps it out of storage", async () => {
  window.history.replaceState(null, "", "/login#code=BCDF-GHJK");
  const entries = window.history.length;
  expect((await import("./deviceCode")).scannedDeviceCode).toBe("BCDFGHJK");
  expect(window.location.href).not.toContain("BCDF");
  expect(window.history.length).toBe(entries);
  expect(JSON.stringify({ ...localStorage, ...sessionStorage })).not.toContain("BCDF");
});
