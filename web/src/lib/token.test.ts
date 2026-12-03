// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { getToken, saveToken, clearToken } from "./token";

beforeEach(() => localStorage.clear());
afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

it("persists a trimmed token, ignores blank ones, and clears it", () => {
  expect(getToken()).toBeNull();
  saveToken("  abc123  ");
  expect(localStorage.getItem("aoe_auth_token")).toBe("abc123");
  saveToken("   ");
  expect(getToken()).toBe("abc123");
  clearToken();
  expect(getToken()).toBeNull();
});

it("tolerates storage that throws", () => {
  for (const method of ["getItem", "setItem", "removeItem"] as const) {
    vi.spyOn(Storage.prototype, method).mockImplementation(() => {
      throw new Error("blocked");
    });
  }
  expect(getToken()).toBeNull();
  expect(() => saveToken("abc123")).not.toThrow();
  expect(() => clearToken()).not.toThrow();
});

describe("captureFromUrl on import", () => {
  const originalUrl = window.location.href;
  afterEach(() => window.history.replaceState(null, "", originalUrl));

  async function importAt(url: string) {
    vi.resetModules();
    window.history.replaceState(null, "", url);
    await import("./token");
  }

  it("stores ?token= and strips it from the URL, keeping other params and the hash", async () => {
    await importAt("/x?token=abc&y=1#h");
    expect(localStorage.getItem("aoe_auth_token")).toBe("abc");
    expect(window.location.pathname + window.location.search + window.location.hash).toBe("/x?y=1#h");
  });

  it("leaves the token in the URL when storage is unavailable", async () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("blocked");
    });
    await importAt("/x?token=abc&y=1#h");
    expect(window.location.pathname + window.location.search + window.location.hash).toBe("/x?token=abc&y=1#h");
  });
});
