// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const original = {
  content: "original\r\n",
  version: "v1",
  is_binary: false,
  truncated: false,
};

const prefix = "aoe:file-draft:v1:";

async function reloadGuard() {
  vi.resetModules();
  return import("../fileEditGuard");
}

beforeEach(() => {
  sessionStorage.clear();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  sessionStorage.clear();
});

describe("file draft recovery", () => {
  it("clears file drafts without removing unrelated tab storage", async () => {
    const guard = await reloadGuard();
    const first = guard.fileDraftKey("s1", "notes.txt");
    const second = guard.fileDraftKey("s2", "notes.txt");

    guard.setFileDraft(first, { original, text: "first", pendingSave: null });
    guard.setFileDraft(second, { original, text: "second", pendingSave: null });
    sessionStorage.setItem("unrelated-setting", "keep");

    const discard = vi.fn();
    guard.registerFileEditor(first, null, discard);

    guard.clearFileDrafts();

    expect(guard.getFileDraft(first)).toBeUndefined();
    expect(guard.getFileDraft(second)).toBeUndefined();
    expect(guard.isFileEditorOpen()).toBe(false);
    expect(discard).toHaveBeenCalledOnce();
    expect(sessionStorage.getItem("unrelated-setting")).toBe("keep");

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(first)).toBeUndefined();
    expect(reloaded.getFileDraft(second)).toBeUndefined();
  });

  it("does not remove a newer draft when an older save succeeds", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    let complete!: (result: { ok: boolean; status: number; error: undefined }) => void;
    const promise = new Promise<{ ok: boolean; status: number; error: undefined }>((resolve) => {
      complete = resolve;
    });

    guard.startFileSave(key, { original, text: "older edit" }, promise);
    guard.clearFileDrafts();
    guard.setFileDraft(key, { original, text: "newer edit", pendingSave: null });

    complete({ ok: true, status: 204, error: undefined });
    await promise;

    expect(guard.getFileDraft(key)?.text).toBe("newer edit");

    const reloaded = await reloadGuard();
    expect(reloaded.getFileDraft(key)?.text).toBe("newer edit");
  });

  it("keeps cleanup functional when storage removal fails", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, { original, text: "draft", pendingSave: null });

    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(() => {
      throw new Error("Storage unavailable");
    });

    expect(() => guard.clearFileDrafts()).not.toThrow();
    expect(guard.getFileDraft(key)).toBeUndefined();
  });

  it("keeps the current draft when writing to storage fails", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, { original, text: "old edit", pendingSave: null });

    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("Quota exceeded");
    });

    guard.setFileDraft(key, { original, text: "latest edit", pendingSave: null });

    expect(guard.getFileDraft(key)?.text).toBe("latest edit");
    expect(sessionStorage.getItem(prefix + key)).toBeNull();
  });

  it("restores the text and original version after a document reload", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, {
      original,
      text: "unsaved edit",
      pendingSave: null,
    });

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(key)).toEqual({
      original,
      text: "unsaved edit",
      pendingSave: null,
      restored: true,
    });
  });

  it("keeps different sessions and files apart", async () => {
    const guard = await reloadGuard();
    const first = guard.fileDraftKey("s1", "notes.txt");
    const second = guard.fileDraftKey("s2", "notes.txt");
    const third = guard.fileDraftKey("s1", "other.txt");

    guard.setFileDraft(first, { original, text: "first", pendingSave: null });
    guard.setFileDraft(second, { original, text: "second", pendingSave: null });
    guard.setFileDraft(third, { original, text: "third", pendingSave: null });

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(first)?.text).toBe("first");
    expect(reloaded.getFileDraft(second)?.text).toBe("second");
    expect(reloaded.getFileDraft(third)?.text).toBe("third");
  });

  it("does not restore a discarded draft", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, { original, text: "draft", pendingSave: null });
    guard.setFileDraft(key, null);

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(key)).toBeUndefined();
    expect(sessionStorage.getItem(prefix + key)).toBeNull();
  });

  it("discards recovered drafts only for the selected session", async () => {
    const guard = await reloadGuard();
    const first = guard.fileDraftKey("s1", "notes.txt");
    const second = guard.fileDraftKey("s2", "notes.txt");

    guard.setFileDraft(first, { original, text: "first", pendingSave: null });
    guard.setFileDraft(second, { original, text: "second", pendingSave: null });

    const reloaded = await reloadGuard();
    vi.spyOn(window, "confirm").mockReturnValue(true);

    expect(reloaded.confirmFileEditRemoval(["s1"])).toBe(true);

    const reopened = await reloadGuard();

    expect(reopened.getFileDraft(first)).toBeUndefined();
    expect(reopened.getFileDraft(second)?.text).toBe("second");
  });

  it("clears storage after a successful save even without a mounted editor", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    const promise = Promise.resolve({
      ok: true,
      status: 204,
      error: undefined,
    });

    const save = guard.startFileSave(key, { original, text: "saved" }, promise);

    await promise;

    expect(save.result?.ok).toBe(true);
    expect(guard.getFileDraft(key)?.pendingSave).toBe(save);
    expect(sessionStorage.getItem(prefix + key)).toBeNull();

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(key)).toBeUndefined();
  });

  it("restores a failed save without retrying it", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    const promise = Promise.resolve({
      ok: false,
      status: 409,
      error: "File changed",
    });

    guard.startFileSave(key, { original, text: "conflicting edit" }, promise);

    await promise;

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft(key)?.text).toBe("conflicting edit");
    expect(reloaded.getFileDraft(key)?.original.version).toBe("v1");
    expect(reloaded.getFileDraft(key)?.pendingSave).toBeNull();
  });

  it("ignores malformed stored entries", async () => {
    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, { original, text: "valid", pendingSave: null });
    sessionStorage.setItem(prefix + "broken", "{invalid");
    sessionStorage.setItem(prefix + "incomplete", JSON.stringify({ text: "invalid" }));

    const reloaded = await reloadGuard();

    expect(reloaded.getFileDraft("broken")).toBeUndefined();
    expect(reloaded.getFileDraft("incomplete")).toBeUndefined();
    expect(reloaded.getFileDraft(key)?.text).toBe("valid");
  });

  it("keeps editing and discarding functional when storage is unavailable", async () => {
    const unavailable = () => {
      throw new Error("Storage unavailable");
    };

    vi.stubGlobal("sessionStorage", {
      get length() {
        return unavailable();
      },
      getItem: unavailable,
      setItem: unavailable,
      removeItem: unavailable,
    });

    const guard = await reloadGuard();
    const key = guard.fileDraftKey("s1", "notes.txt");

    guard.setFileDraft(key, { original, text: "in-memory edit", pendingSave: null });
    expect(guard.getFileDraft(key)?.text).toBe("in-memory edit");

    guard.setFileDraft(key, null);
    expect(guard.getFileDraft(key)).toBeUndefined();
  });
});
