// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";

import { loadScrollState, saveScrollState } from "./acpScrollState";

afterEach(() => window.localStorage.clear());

describe("acpScrollState", () => {
  it("round-trips a saved state per session", () => {
    saveScrollState("s1", { stuck: false, top: 420 });
    expect(loadScrollState("s1")).toEqual({ stuck: false, top: 420 });
    expect(loadScrollState("s2")).toBeNull();
  });
});
