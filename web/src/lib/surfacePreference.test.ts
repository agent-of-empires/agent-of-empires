import { afterEach, describe, expect, it, vi } from "vitest";

import {
  preferenceFor,
  readSurfacePreference,
  SURFACE_PREFERENCE_KEY,
  writeSurfacePreference,
} from "./surfacePreference";

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

describe("surface preference", () => {
  it("defaults to following the session", () => {
    expect(readSurfacePreference()).toBe("auto");
  });

  it("round-trips a device's choice", () => {
    for (const preference of ["terminal", "structured", "auto"] as const) {
      writeSurfacePreference(preference);
      expect(localStorage.getItem(SURFACE_PREFERENCE_KEY)).toBe(preference);
      expect(readSurfacePreference()).toBe(preference);
    }
  });

  it("pins only a choice the Session's runtime does not already make", () => {
    // A choice that matches the default leaves the device following its runtime again.
    expect(preferenceFor("terminal", "terminal")).toBe("auto");
    expect(preferenceFor("structured", "structured")).toBe("auto");
    expect(preferenceFor("structured", "terminal")).toBe("structured");
    expect(preferenceFor("terminal", "structured")).toBe("terminal");
  });

  it("ignores a value this version does not know", () => {
    localStorage.setItem(SURFACE_PREFERENCE_KEY, "chat");
    expect(readSurfacePreference()).toBe("auto");
  });

  it("falls back to following the session when storage is denied", () => {
    // Private modes and disabled storage throw rather than returning null.
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("denied");
    });
    expect(readSurfacePreference()).toBe("auto");
    expect(() => writeSurfacePreference("structured")).not.toThrow();
  });
});
