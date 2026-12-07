// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";
import { act, renderHook } from "@testing-library/react";
import {
  composeDraftKey,
  getComposeDraft,
  setComposeDraft,
  sweepOrphanComposeDrafts,
  useComposeDraftSaved,
} from "../terminalComposeDrafts";

afterEach(() => window.localStorage.clear());

describe("terminalComposeDrafts", () => {
  it("keeps a draft exactly as typed, per Session terminal, and drops one that is only whitespace", () => {
    const a = composeDraftKey("a", "agent", 0);
    setComposeDraft(a, "line one\nline two  ");
    expect(getComposeDraft(a)).toBe("line one\nline two  ");
    expect(getComposeDraft(composeDraftKey("b", "agent", 0)), "another Session").toBe("");
    expect(getComposeDraft(composeDraftKey("a", "paired", 0)), "another terminal").toBe("");
    setComposeDraft(a, "  \n");
    expect(window.localStorage.getItem(a)).toBeNull();
  });

  it("tells a subscriber when its draft appears and goes, from this tab and another", () => {
    const key = composeDraftKey("a", "agent", 0);
    const { result } = renderHook(() => useComposeDraftSaved(key));
    expect(result.current).toBe(false);
    act(() => setComposeDraft(key, "hi"));
    expect(result.current, "saved here").toBe(true);
    act(() => {
      window.localStorage.removeItem(key);
      window.dispatchEvent(new StorageEvent("storage", { key }));
    });
    expect(result.current, "cleared in another tab").toBe(false);
  });

  it("sweeps only the drafts of Sessions that are gone, keeping every live and trashed one", () => {
    const keys = {
      live: composeDraftKey("live", "agent", 0),
      livePaired: composeDraftKey("live", "paired", 1),
      trashed: composeDraftKey("trashed", "agent", 0),
      colon: composeDraftKey("id:with:colons", "agent", 0),
      gone: composeDraftKey("gone", "agent", 0),
    };
    for (const key of Object.values(keys)) setComposeDraft(key, "text");
    window.localStorage.setItem("acp:draft:gone", "not ours");
    sweepOrphanComposeDrafts(new Set(["live", "trashed", "id:with:colons"]));
    expect(Object.fromEntries(Object.entries(keys).map(([name, key]) => [name, getComposeDraft(key)]))).toEqual({
      live: "text",
      livePaired: "text",
      trashed: "text",
      colon: "text",
      gone: "",
    });
    expect(window.localStorage.getItem("acp:draft:gone"), "another feature's key").toBe("not ours");
  });
});
