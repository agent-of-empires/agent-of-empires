// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";

import { clearFileDrafts, fileDraftKey, getFileDraft, setFileDraft } from "../fileEditGuard";

import {
  focusSessionPath,
  loadedFocusSessionId,
  openFocusWindow,
  reloadDocument,
  replaceDocument,
} from "../sessionRoute";

describe("focus window routes", () => {
  afterEach(() => vi.restoreAllMocks());

  it("opens a session's focus window beside this one, with its id escaped", () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    openFocusWindow("a b/c");
    expect(open).toHaveBeenCalledWith("/session/a%20b%2Fc?focus=1", "_blank", "noopener");
    expect(focusSessionPath("a b/c")).toBe("/session/a%20b%2Fc?focus=1");
  });

  it("reads the focus session from the URL the document loaded with, not the current route", () => {
    const entries = vi.spyOn(performance, "getEntriesByType");
    entries.mockReturnValue([{ name: "https://aoe.test/session/s1?focus=1" } as PerformanceEntry]);
    expect(loadedFocusSessionId()).toBe("s1");

    entries.mockReturnValue([{ name: "https://aoe.test/session/s1" } as PerformanceEntry]);
    expect(loadedFocusSessionId()).toBeNull();

    // Without a navigation entry, the current URL is the best guess.
    entries.mockReturnValue([]);
    window.history.replaceState(null, "", "/session/s2?focus=1");
    expect(loadedFocusSessionId()).toBe("s2");
    window.history.replaceState(null, "", "/");
  });
});

describe("loading a new document with something unsaved", () => {
  const preventUnload = (event: Event) => event.preventDefault();
  afterEach(() => {
    window.removeEventListener("beforeunload", preventUnload);
    vi.restoreAllMocks();
  });

  it.each([
    { where: "the phone app, answered no", ua: "AoEApp/1", unsaved: true, yes: false, asked: 1, loads: 0 },
    { where: "the phone app, answered yes", ua: "AoEApp/1", unsaved: true, yes: true, asked: 1, loads: 1 },
    { where: "the phone app, nothing unsaved", ua: "AoEApp/1", unsaved: false, yes: false, asked: 0, loads: 1 },
    {
      where: "Safari on the iPhone, answered no",
      ua: "(iPhone) Safari/604.1",
      unsaved: true,
      yes: false,
      asked: 1,
      loads: 0,
    },
    {
      where: "a desktop browser, which asks by itself",
      ua: "Safari/604.1",
      unsaved: true,
      yes: false,
      asked: 0,
      loads: 1,
    },
  ])("$where", ({ ua, unsaved, yes, asked, loads }) => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ua);
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(yes);
    const [reload, replace] = [vi.fn(), vi.fn()];
    vi.spyOn(window, "location", "get").mockReturnValue({ ...window.location, reload, replace });
    if (unsaved) window.addEventListener("beforeunload", preventUnload);

    reloadDocument();
    expect([confirm.mock.calls.length, reload.mock.calls.length]).toEqual([asked, loads]);
    replaceDocument("/session/s1");
    expect([confirm.mock.calls.length, replace.mock.calls.length]).toEqual([2 * asked, loads]);
  });
});

describe("stored file drafts during document navigation", () => {
  const key = fileDraftKey("s1", "/repo/a.ts");
  const storageKey = "aoe:file-draft:v1:" + key;
  const preventUnload = (event: Event) => event.preventDefault();

  afterEach(() => {
    window.removeEventListener("beforeunload", preventUnload);
    clearFileDrafts();
    vi.restoreAllMocks();
  });

  it.each([false, true])("keeps or discards stored file drafts when confirmation is %s", (yes) => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("AoEApp/1");
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(yes);
    const reload = vi.fn();
    vi.spyOn(window, "location", "get").mockReturnValue({ ...window.location, reload });

    setFileDraft(key, {
      original: { content: "original", version: "v1", is_binary: false, truncated: false },
      text: "unsaved edit",
      pendingSave: null,
    });

    window.addEventListener("beforeunload", preventUnload);

    reloadDocument();

    expect(confirm).toHaveBeenCalledOnce();

    if (yes) {
      expect(reload).toHaveBeenCalledOnce();
      expect(getFileDraft(key)).toBeUndefined();
      expect(sessionStorage.getItem(storageKey)).toBeNull();
    } else {
      expect(reload).not.toHaveBeenCalled();
      expect(getFileDraft(key)?.text).toBe("unsaved edit");
      expect(sessionStorage.getItem(storageKey)).not.toBeNull();
    }
  });
});
