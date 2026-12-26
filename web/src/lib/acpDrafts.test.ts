// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  __resetDraftPersistFailureNotifications,
  clearDraft,
  clearSentAttachments,
  clearSentDraft,
  clearSessionDraft,
  getDraft,
  getDraftAttachments,
  getScheduleAttempt,
  hasDraft,
  hasDraftAttachments,
  loadDraft,
  saveOwnDraft,
  saveScheduleAttempt,
  setDraft,
  setDraftAttachments,
  subscribeDrafts,
  sweepOrphanDrafts,
} from "./acpDrafts";
import type { PromptAttachmentInput } from "./acpTypes";
import { deleteAttachmentsUpTo, listAttachmentSessionIds, loadState, nextRevision } from "./attachmentStore";
import { toastBus } from "./toastBus";

// Lets a test hold a save in flight so queued-write ordering is exercised without sleeps.
const saveGate = vi.hoisted(() => ({
  hold: null as Promise<void> | null,
  deleteHold: null as Promise<void> | null,
  onClear: null as (() => Promise<void>) | null,
  fail: false,
}));
vi.mock("./attachmentStore", async (importOriginal) => {
  const real = await importOriginal<typeof import("./attachmentStore")>();
  return {
    ...real,
    saveAttachments: async (...args: Parameters<typeof real.saveAttachments>) => {
      await saveGate.hold;
      if (saveGate.fail) throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
      return real.saveAttachments(...args);
    },
    clearAttachments: async (...args: Parameters<typeof real.clearAttachments>) => {
      await saveGate.deleteHold;
      await saveGate.onClear?.();
      return real.clearAttachments(...args);
    },
  };
});

const img = (dataB64: string, name?: string): PromptAttachmentInput => ({
  kind: "image",
  mimeType: "image/png",
  dataB64,
  ...(name ? { name } : {}),
});

const quotaFull = () =>
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
  });

function toastErrors(): string[] {
  const errors: string[] = [];
  toastBus.handler = {
    push: (msg, kind) => {
      if (kind === "error") errors.push(msg);
    },
    error: (msg) => {
      errors.push(msg);
    },
    info: () => {},
    openLink: () => {},
  };
  return errors;
}

const unsubs: (() => void)[] = [];
function listen(filter: string[]) {
  const cb = vi.fn();
  unsubs.push(subscribeDrafts(cb, new Set(filter)));
  return cb;
}

beforeEach(async () => {
  window.localStorage.clear();
  __resetDraftPersistFailureNotifications();
  await Promise.all((await listAttachmentSessionIds()).map((id) => deleteAttachmentsUpTo(id, [Infinity, ""])));
});

// Sorted ids that hold a draft in IndexedDB; a clear leaves a tombstone, which is not a draft.
const storedIds = async () => {
  const held: string[] = [];
  for (const id of await listAttachmentSessionIds()) if ((await loadState(id))?.saved) held.push(id);
  return held.sort();
};

afterEach(() => {
  for (const unsub of unsubs.splice(0)) unsub();
  window.localStorage.clear();
  vi.restoreAllMocks();
  toastBus.handler = null;
});

describe("text drafts", () => {
  it("round-trip per session and remove the key when emptied", () => {
    expect([getDraft("s-1"), hasDraft("s-1")]).toEqual(["", false]);
    setDraft("s-1", "one");
    setDraft("s-2", "two");
    expect([getDraft("s-1"), getDraft("s-2"), hasDraft("s-1")]).toEqual(["one", "two", true]);
    setDraft("s-1", "");
    expect([getDraft("s-1"), hasDraft("s-1")]).toEqual(["", false]);
    expect(localStorage.getItem("acp:draft:s-1")).toBeNull();
  });

  it("clearDraft removes the key and notifies; it is a no-op when absent", () => {
    setDraft("s-1", "x");
    const cb = listen(["s-1"]);
    clearDraft("s-1");
    expect(localStorage.getItem("acp:draft:s-1")).toBeNull();
    expect(cb).toHaveBeenCalledTimes(1);
    expect(() => clearDraft("s-missing")).not.toThrow();
  });

  it("retains an unresolved scheduled save when an ordinary draft is sent", () => {
    const attempt = { sessionId: "s-1", id: "first", text: "scheduled", dueAt: null };
    expect(saveScheduleAttempt(attempt)).toBe(true);
    setDraft("s-1", "another message");
    clearDraft("s-1");
    expect(getDraft("s-1")).toBe("");
    expect(getScheduleAttempt("s-1")).toEqual(attempt);
    clearSessionDraft("s-1");
    expect(getScheduleAttempt("s-1")).toBeUndefined();
  });

  it("keeps dictated text across what another tab does to its own draft, until it is sent", () => {
    setDraft("s-kept", "old");
    expect(loadDraft("s-kept")).toBe("old");
    localStorage.removeItem("acp:draft:s-kept");
    const cb = listen(["s-kept"]);
    saveOwnDraft("s-kept", "old words", true);
    expect([getDraft("s-kept"), hasDraft("s-kept"), cb.mock.calls.length]).toEqual(["", true, 1]);
    localStorage.setItem("acp:draft:s-kept", "theirs");
    expect(loadDraft("s-kept")).toBe("old words");
    clearSentDraft("s-kept");
    expect([loadDraft("s-kept"), cb.mock.calls.length]).toEqual(["theirs", 2]);
  });
});

describe("sweepOrphanDrafts", () => {
  it("removes text and attachment drafts for inactive sessions only", async () => {
    // The clock is fixed from the first save, so a slow setup can't move a record past the sweep's cutoff.
    const t = Date.now();
    const clock = vi.spyOn(Date, "now").mockReturnValue(t);
    setDraft("s-keep", "alive");
    await setDraftAttachments("s-keep", [img("keep")]);
    setDraft("s-orphan", "gone");
    await setDraftAttachments("s-orphan", [img("gone")]);
    await setDraftAttachments("s-straddle", [img("old")]);
    // The page loaded at t + 1000. Another tab saves "s-late" after that, and its marker hasn't reached this tab when
    // the sweep runs later: its record must stay.
    clock.mockReturnValue(t + 1500);
    await setDraftAttachments("s-late", [img("late")]);
    localStorage.removeItem("acp:draft-attachments-v2:s-late");
    clock.mockReturnValue(t + 2000);
    localStorage.setItem("aoe:other", "untouched");
    // Another tab saves "s-straddle" with a revision a clock set back put before the cutoff, its marker landing just
    // after the sweep's first look and its record before the delete: the check inside the delete keeps it.
    const { saveAttachments } = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    const key = "acp:draft-attachments-v2:s-straddle";
    const getItem = Storage.prototype.getItem;
    let straddle: Promise<void> | undefined;
    const reads = vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, k: string) {
      const value = getItem.call(this, k);
      if (k === key && !straddle) {
        localStorage.setItem(key, `S:${t + 500}:other`);
        straddle = saveAttachments("s-straddle", [img("new")], [t + 500, "other"]);
      }
      return value;
    });
    sweepOrphanDrafts(new Set(["s-keep"]), t + 1000);
    expect(getDraft("s-keep")).toBe("alive");
    expect(await getDraftAttachments("s-keep")).toEqual([img("keep")]);
    expect(localStorage.getItem("acp:draft:s-orphan")).toBeNull();
    expect(localStorage.getItem("acp:draft-attachments-v2:s-orphan")).toBeNull();
    expect(localStorage.getItem("aoe:other")).toBe("untouched");
    await vi.waitFor(async () => expect(await storedIds()).toEqual(["s-keep", "s-late", "s-straddle"]));
    await straddle;
    expect(await getDraftAttachments("s-straddle")).toEqual([img("new")]);
    reads.mockRestore();
    clock.mockRestore();
  });

  it("notifies once only when something was removed", () => {
    setDraft("s-keep", "alive");
    const cb = listen(null);
    sweepOrphanDrafts(new Set(["s-keep"]));
    expect(cb).not.toHaveBeenCalled();
    setDraft("s-a", "a");
    setDraft("s-b", "b");
    cb.mockClear();
    sweepOrphanDrafts(new Set());
    expect(cb).toHaveBeenCalledTimes(1);
  });
});

describe("attachment drafts (#2493)", () => {
  describe("clearSentAttachments", () => {
    // Issued after this tab's last revision, so the clear this tab would issue next is newer and wipes it unless refused.
    const otherTabSaves = async (sessionId: string, files: PromptAttachmentInput[], marker = true) => {
      const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
      const rev = [nextRevision()[0], "other-tab"] as const;
      if (marker) localStorage.setItem(`acp:draft-attachments-v2:${sessionId}`, `S:${rev[0]}:${rev[1]}`);
      await real.saveAttachments(sessionId, files, rev);
    };

    it("clears files this tab stored", async () => {
      await setDraftAttachments("s-1", [img("MINE")]);
      await clearSentAttachments("s-1");
      expect(hasDraftAttachments("s-1")).toBe(false);
      expect(await storedIds()).toEqual([]);
    });

    it("clears files this tab restored", async () => {
      await setDraftAttachments("s-1", [img("MINE")]);
      vi.resetModules();
      const fresh = await import("./acpDrafts");
      expect(await fresh.getDraftAttachments("s-1")).toEqual([img("MINE")]);
      await fresh.clearSentAttachments("s-1");
      expect(fresh.hasDraftAttachments("s-1")).toBe(false);
    });

    it("leaves files another tab stored after this tab's last write, now and on the next send", async () => {
      await setDraftAttachments("s-1", [img("MINE")]);
      await otherTabSaves("s-1", [img("THEIRS")]);
      await clearSentAttachments("s-1");
      await clearSentAttachments("s-1");
      expect(await getDraftAttachments("s-1")).toEqual([img("THEIRS")]);
    });

    it("leaves files another tab stored when this tab never held any", async () => {
      expect(await getDraftAttachments("s-never")).toEqual([]);
      await otherTabSaves("s-never", [img("THEIRS")]);
      await clearSentAttachments("s-never");
      expect(await getDraftAttachments("s-never")).toEqual([img("THEIRS")]);
    });

    describe("another tab stores between the ownership check and the clear", () => {
      const storeBetween = async () => {
        await setDraftAttachments("s-1", [img("MINE")]);
        const own = (await loadState("s-1"))!.rev;
        const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
        saveGate.onClear = async () => {
          saveGate.onClear = null;
          await real.saveAttachments("s-1", [img("THEIRS")], [own[0] + 0.0005, "other-tab"]);
        };
      };

      it("leaves their files and resolves false", async () => {
        await storeBetween();
        expect(await clearSentAttachments("s-1")).toBe(false);
        expect(await getDraftAttachments("s-1")).toEqual([img("THEIRS")]);
      });

      it("does not overwrite the marker of a newer save in this tab", async () => {
        await storeBetween();
        const cleared = clearSentAttachments("s-1");
        void setDraftAttachments("s-1", [img("NEWER")]);
        const newerMarker = localStorage.getItem("acp:draft-attachments-v2:s-1");
        await cleared;
        expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).toBe(newerMarker);
      });
    });

    it("leaves files another tab stored whose marker this tab has not seen yet", async () => {
      await setDraftAttachments("s-1", [img("MINE")]);
      await otherTabSaves("s-1", [img("THEIRS")], false);
      await clearSentAttachments("s-1");
      expect(await storedIds()).toEqual(["s-1"]);
    });

    it("clears only the files this tab restored when another tab's save lands after the restore read", async () => {
      const t = Date.now();
      const clock = vi.spyOn(Date, "now").mockReturnValue(t);
      await setDraftAttachments("s-1", [img("OLD")]);
      vi.resetModules();
      const fresh = await import("./acpDrafts");
      const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
      const rev = [t + 1000, "other-tab"] as const;
      localStorage.setItem("acp:draft-attachments-v2:s-1", `S:${rev[0]}:${rev[1]}`);
      expect(await fresh.getDraftAttachments("s-1")).toEqual([img("OLD")]);
      await real.saveAttachments("s-1", [img("THEIRS")], rev);
      clock.mockReturnValue(t + 2000);
      await fresh.clearSentAttachments("s-1");
      expect(await storedIds()).toEqual(["s-1"]);
    });
  });

  it("round-trip per session and light hasDraft without text", async () => {
    expect([await getDraftAttachments("s-1"), hasDraftAttachments("s-1"), hasDraft("s-1")]).toEqual([[], false, false]);
    await setDraftAttachments("s-1", [img("ONE", "shot.png")]);
    await setDraftAttachments("s-2", [img("TWO")]);
    expect(await getDraftAttachments("s-1")).toEqual([img("ONE", "shot.png")]);
    expect(await getDraftAttachments("s-2")).toEqual([img("TWO")]);
    expect([hasDraftAttachments("s-1"), hasDraft("s-1")]).toEqual([true, true]);
  });

  it("stores a photo far past the localStorage quota", async () => {
    const photo = img("A".repeat(8 * 1024 * 1024), "photo.jpg");
    const errors = toastErrors();
    await setDraftAttachments("s-1", [photo]);
    expect(errors).toEqual([]);
    expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).toMatch(/^S:/);
    expect(await getDraftAttachments("s-1")).toEqual([photo]);
  });

  it("reports a failed read as null, not as an empty draft", async () => {
    await setDraftAttachments("s-1", [img("KEEP")]);
    const get = vi.spyOn(IDBObjectStore.prototype, "get").mockImplementationOnce(() => {
      throw new DOMException("read failed", "UnknownError");
    });
    expect(await getDraftAttachments("s-1")).toBeNull();
    get.mockRestore();
    expect(await getDraftAttachments("s-1")).toEqual([img("KEEP")]);
  });

  it("ignores first-version keys and databases, which other tabs may still write", async () => {
    localStorage.setItem("acp:draft-attachments:s-1", "1");
    localStorage.setItem("acp:draft-attachments:s-2", JSON.stringify([img("OLD")]));
    expect([hasDraftAttachments("s-1"), hasDraftAttachments("s-2")]).toEqual([false, false]);
    expect([await getDraftAttachments("s-1"), await getDraftAttachments("s-2")]).toEqual([[], []]);
    // The new protocol never touches them either.
    await setDraftAttachments("s-1", [img("NEW")]);
    expect(localStorage.getItem("acp:draft-attachments:s-1")).toBe("1");
  });

  it("treats a marker that cannot be written as a failed save, leaving no orphan record", async () => {
    const errors = toastErrors();
    quotaFull();
    await setDraftAttachments("s-1", [img("SAVED")]);
    vi.restoreAllMocks();
    expect(await getDraftAttachments("s-1")).toEqual([]);
    expect(await storedIds()).toEqual([]);
    expect(errors).toEqual([expect.stringMatching(/storage full/i)]);
  });

  it("does not restore a record whose marker was removed, as when a delete aborts on unload", async () => {
    await setDraftAttachments("s-1", [img("SENT")]);
    localStorage.removeItem("acp:draft-attachments-v2:s-1");
    expect(await storedIds()).toEqual(["s-1"]);
    expect(await getDraftAttachments("s-1")).toEqual([]);
  });

  it("a delayed clear leaves a newer draft that another context saved meanwhile", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    await setDraftAttachments("s-1", [img("A")]);
    let release: () => void = () => {};
    saveGate.deleteHold = new Promise<void>((resolve) => (release = resolve));
    try {
      // The clear removes the marker now, but its delete transaction is delayed.
      const clearing = setDraftAttachments("s-1", []);
      // Another tab stages a newer draft before that delete runs: marker and record both land.
      localStorage.setItem("acp:draft-attachments-v2:s-1", `S:${Date.now() + 10_000}:other-tab`);
      await real.saveAttachments("s-1", [img("OTHER-TAB")], [Date.now() + 10_000, "other-tab"]);
      release();
      await clearing;
      expect(await getDraftAttachments("s-1")).toEqual([img("OTHER-TAB")]);
    } finally {
      saveGate.deleteHold = null;
    }
  });

  it("an aborted save leaves a newer draft another tab saved meanwhile, marker included", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    toastErrors();
    let release: () => void = () => {};
    saveGate.hold = new Promise<void>((resolve) => (release = resolve));
    saveGate.fail = true;
    try {
      const failing = setDraftAttachments("s-1", [img("A")]);
      // Another tab's newer save commits (and marks the draft) before A's save aborts.
      await real.saveAttachments("s-1", [img("OTHER-TAB")], [Date.now() + 10_000, "other-tab"]);
      localStorage.setItem("acp:draft-attachments-v2:s-1", `S:${Date.now() + 10_000}:other-tab`);
      release();
      await failing;
      expect(hasDraftAttachments("s-1")).toBe(true);
      expect(await getDraftAttachments("s-1")).toEqual([img("OTHER-TAB")]);
    } finally {
      saveGate.hold = null;
      saveGate.fail = false;
    }
  });

  it("a delayed older save cannot resurrect a draft another tab cleared after it was issued", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    let release: () => void = () => {};
    saveGate.hold = new Promise<void>((resolve) => (release = resolve));
    try {
      const saving = setDraftAttachments("s-1", [img("A")]);
      // Another tab clears afterwards: its marker and delete land before A's save transaction exists.
      const clearedAt: [number, string] = [Date.now() + 10_000, "other-tab"];
      localStorage.setItem("acp:draft-attachments-v2:s-1", `C:${clearedAt[0]}:${clearedAt[1]}`);
      await real.clearAttachments("s-1", clearedAt);
      release();
      await saving;
      expect(hasDraftAttachments("s-1")).toBe(false);
      expect(await getDraftAttachments("s-1")).toEqual([]);
    } finally {
      saveGate.hold = null;
    }
  });

  it("heals a marker that an interleaved write in another tab clobbered", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    toastErrors();
    saveGate.fail = true;
    // Tab B's newer draft is committed. A's failed-save cleanup reads the marker, then B
    // publishes, then A's write lands on top of it: the stale read-compare-write interleaving.
    const future = Date.now() + 10_000;
    await real.saveAttachments("s-1", [img("OTHER-TAB")], [future, "other-tab"]);
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === "acp:draft-attachments-v2:s-1" && value.startsWith("C:")) {
        setItem.call(this, key, `S:${future}:other-tab`);
      }
      setItem.call(this, key, value);
    });
    try {
      await setDraftAttachments("s-1", [img("A")]);
    } finally {
      saveGate.fail = false;
      vi.restoreAllMocks();
    }
    expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).toMatch(/^S:/);
    expect(await getDraftAttachments("s-1")).toEqual([img("OTHER-TAB")]);
  });

  it("repairs a saved marker left over a tombstone when restore reads it", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    await real.saveAttachments("s-1", [img("OLD")], [100, "a"]);
    await real.clearAttachments("s-1", [200, "b"]);
    // A stale write left the saved marker, and the tab was interrupted before repairing it.
    localStorage.setItem("acp:draft-attachments-v2:s-1", "S:100:a");
    expect(await getDraftAttachments("s-1")).toEqual([]);
    await vi.waitFor(() => expect(hasDraftAttachments("s-1")).toBe(false));
    expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).toBe("C:200:b");
  });

  it("frees the stale bytes when even the tombstone does not fit the quota", async () => {
    toastErrors();
    await setDraftAttachments("s-1", [img("STALE")]);
    expect(await storedIds()).toEqual(["s-1"]);
    // Every write overflows, tombstones included; only deletes still work.
    vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    await setDraftAttachments("s-1", []);
    vi.restoreAllMocks();
    expect(await storedIds()).toEqual([]);
    expect(await listAttachmentSessionIds()).toEqual([]);
  });

  it("keeps the clear's revision fence when the tombstone only fits after the stale bytes are freed", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    await real.saveAttachments("s-1", [img("OLD")], [100, "a"]);
    vi.spyOn(IDBObjectStore.prototype, "put").mockImplementationOnce(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    let clears = 0;
    saveGate.onClear = async () => {
      // The second clear is the retry: a tab that read the marker before the clear now writes its
      // stale marker and commits its older save into the freed space.
      if (++clears === 2) {
        localStorage.setItem("acp:draft-attachments-v2:s-1", "S:200:a");
        await real.saveAttachments("s-1", [img("STALE")], [200, "a"]);
      }
    };
    const clear = setDraftAttachments("s-1", []);
    const clearMarker = localStorage.getItem("acp:draft-attachments-v2:s-1");
    try {
      await clear;
    } finally {
      saveGate.onClear = null;
    }
    expect(clears).toBe(2);
    expect(await loadState("s-1")).toMatchObject({ saved: false });
    expect((await real.loadAttachments("s-1"))?.attachments).toEqual([]);
    expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).toBe(clearMarker);
  });

  it("keeps a newer draft saved after the cleanup freed the bytes and before the tombstone retry", async () => {
    const real = await vi.importActual<typeof import("./attachmentStore")>("./attachmentStore");
    await real.saveAttachments("s-1", [img("OLD")], [100, "a"]);
    vi.spyOn(IDBObjectStore.prototype, "put").mockImplementationOnce(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    let clears = 0;
    saveGate.onClear = async () => {
      // The second clear is the retry, so the other tab's save lands between the delete and it.
      if (++clears === 2) await real.saveAttachments("s-1", [img("NEWER")], [Date.now() + 10_000, "other-tab"]);
    };
    try {
      await setDraftAttachments("s-1", []);
    } finally {
      saveGate.onClear = null;
    }
    expect(clears).toBe(2);
    expect((await real.loadAttachments("s-1"))?.attachments).toEqual([img("NEWER")]);
  });

  it("reconciles the marker under a per-session cross-tab lock when the browser has one", async () => {
    const names: string[] = [];
    Object.defineProperty(navigator, "locks", {
      configurable: true,
      value: { request: async (name: string, fn: () => Promise<void>) => (names.push(name), fn()) },
    });
    try {
      await setDraftAttachments("s-lock", [img("A")]);
      expect(names).toEqual(["aoe-attachment-draft:s-lock"]);
    } finally {
      Reflect.deleteProperty(navigator, "locks");
    }
  });

  it("the orphan sweep also drops first-version keys and the first-version database", async () => {
    localStorage.setItem("acp:draft-attachments:s-keep", "1");
    await new Promise<void>((resolve, reject) => {
      const open = indexedDB.open("aoe-composer-attachments", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("drafts");
      open.onsuccess = () => {
        open.result.close();
        resolve();
      };
      open.onerror = () => reject(open.error);
    });
    sweepOrphanDrafts(new Set(["s-keep"]));
    expect(localStorage.getItem("acp:draft-attachments:s-keep")).toBeNull();
    await vi.waitFor(async () =>
      expect((await indexedDB.databases()).map((d) => d.name)).not.toContain("aoe-composer-attachments"),
    );
  });

  it("restores only after writes already queued for the session have landed", async () => {
    let release: () => void = () => {};
    saveGate.hold = new Promise<void>((resolve) => (release = resolve));
    try {
      const first = setDraftAttachments("s-1", [img("A")]);
      const second = setDraftAttachments("s-1", [img("B")]);
      // Both saves wait on the gate, so this read is issued while A is in flight and B is queued.
      const restored = getDraftAttachments("s-1");
      release();
      await Promise.all([first, second]);
      expect(await restored).toEqual([img("B")]);
    } finally {
      saveGate.hold = null;
    }
  });

  it("applies overlapping writes in call order", async () => {
    const first = setDraftAttachments("s-1", [img("FIRST")]);
    const second = setDraftAttachments("s-1", [img("SECOND")]);
    await Promise.all([first, second]);
    expect(await getDraftAttachments("s-1")).toEqual([img("SECOND")]);
    const stage = setDraftAttachments("s-1", [img("THIRD")]);
    const clear = setDraftAttachments("s-1", []);
    await Promise.all([stage, clear]);
    expect([hasDraftAttachments("s-1"), await storedIds()]).toEqual([false, []]);
  });

  it("keeps a newer queued write when an older one fails", async () => {
    const errors = toastErrors();
    vi.spyOn(IDBObjectStore.prototype, "put").mockImplementationOnce(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    const older = setDraftAttachments("s-1", [img("OLDER")]);
    const newer = setDraftAttachments("s-1", [img("NEWER")]);
    await Promise.all([older, newer]);
    expect(hasDraftAttachments("s-1")).toBe(true);
    expect(await getDraftAttachments("s-1")).toEqual([img("NEWER")]);
    expect(errors).toEqual([]);
  });

  it("removes the marker and record on a failed write and toasts once", async () => {
    const errors = toastErrors();
    await setDraftAttachments("s-1", [img("OLD")]);
    // Only drafts overflow the quota; the tiny tombstone that replaces the stale record still fits.
    const put = IDBObjectStore.prototype.put;
    vi.spyOn(IDBObjectStore.prototype, "put").mockImplementation(function (this: IDBObjectStore, value, key) {
      if ((value as { attachments: unknown[] }).attachments.length > 0) {
        throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
      }
      return put.call(this, value, key);
    });
    await setDraftAttachments("s-1", [img("NEW-TOO-BIG")]);
    await setDraftAttachments("s-1", [img("BIGGER")]);
    vi.restoreAllMocks();
    expect(localStorage.getItem("acp:draft-attachments-v2:s-1")).not.toMatch(/^S:/);
    expect(await storedIds()).toEqual([]);
    expect(errors).toEqual([expect.stringMatching(/storage full/i)]);
  });
});

describe("persist-failure toast dedupe (#1345)", () => {
  it("toasts once per session until a successful write re-arms it", () => {
    const errors = toastErrors();
    quotaFull();
    setDraft("sess-a", "x");
    setDraft("sess-a", "xy");
    setDraft("sess-b", "b");
    setDraft("sess-b", "bb");
    expect(errors).toHaveLength(2);
    expect(errors[0]).toMatch(/storage full/i);
    vi.restoreAllMocks();
    setDraft("sess-a", "xyz");
    expect(window.localStorage.getItem("acp:draft:sess-a")).toBe("xyz");
    quotaFull();
    setDraft("sess-a", "xyzw");
    expect(errors).toHaveLength(3);
  });
});
