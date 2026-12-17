// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import {
  clearComposeDraftIfHeld,
  composeDraftKey,
  discardComposeDraft,
  getComposeDraft,
  readComposeDraft,
  setComposeDraft,
  sweepOrphanComposeDrafts,
  useComposeDraftSaved,
} from "../terminalComposeDrafts";

afterEach(() => {
  vi.restoreAllMocks();
  window.localStorage.clear();
});

let writes = 0;
/** What another tab's `setComposeDraft` writes, and the storage event this tab receives for it. */
function otherTabWrites(key: string, text: string | null): StorageEvent {
  const oldValue = window.localStorage.getItem(key);
  const newValue = `other${++writes}\u001f${text ?? ""}`;
  window.localStorage.setItem(key, newValue);
  return new StorageEvent("storage", { key, oldValue, newValue });
}
const deliver = (...events: StorageEvent[]) => events.forEach((e) => window.dispatchEvent(e));
const storedText = (key: string) => window.localStorage.getItem(key)?.split("\u001f")[1] ?? null;
const refuseWrites = () =>
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new DOMException("full", "QuotaExceededError");
  });

describe("terminalComposeDrafts", () => {
  it("keeps a draft exactly as typed, per Session terminal, and drops one that is only whitespace", () => {
    const a = composeDraftKey("a", "agent", 0);
    setComposeDraft(a, "line one\nline two  ");
    expect(getComposeDraft(a)).toBe("line one\nline two  ");
    expect(getComposeDraft(composeDraftKey("b", "agent", 0)), "another Session").toBe("");
    expect(getComposeDraft(composeDraftKey("a", "paired", 0)), "another terminal").toBe("");
    setComposeDraft(a, "  \n");
    expect(getComposeDraft(a)).toBe("");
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

  it("clears a draft on this page when storage refuses both the empty record and the removal", () => {
    const key = composeDraftKey("a", "agent", 0);
    setComposeDraft(key, "sent already");
    const { result } = renderHook(() => useComposeDraftSaved(key));
    for (const method of ["setItem", "removeItem"] as const)
      vi.spyOn(Storage.prototype, method).mockImplementation(() => {
        throw new DOMException("denied", "SecurityError");
      });
    act(() => expect(setComposeDraft(key, ""), "not cleared in storage").toBe(false));
    expect(storedText(key), "storage still holds it").toBe("sent already");
    expect(getComposeDraft(key), "but this page reads it as cleared").toBe("");
    expect(result.current, "and the Draft dot goes").toBe(false);
    setComposeDraft(key, "  \n");
    expect(getComposeDraft(key), "whitespace clears it too").toBe("");
  });

  it("keeps a draft storage refuses in memory until a stored write or a sweep replaces it", () => {
    const refused = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    const [kept, swept] = [composeDraftKey("live", "agent", 0), composeDraftKey("gone", "agent", 0)];
    const { result } = renderHook(() => useComposeDraftSaved(kept));
    act(() => expect(setComposeDraft(kept, "unstored"), "not stored").toBe(false));
    setComposeDraft(swept, "unstored too");
    expect(getComposeDraft(kept)).toBe("unstored");
    expect(result.current, "the Draft dot shows").toBe(true);

    sweepOrphanComposeDrafts(new Set(["live"]));
    expect(getComposeDraft(swept), "its Session is gone").toBe("");
    refused.mockRestore();
    expect(setComposeDraft(kept, "stored"), "storage works again").toBe(true);
    expect(storedText(kept)).toBe("stored");
    act(() => {
      window.localStorage.setItem(kept, "from another tab");
      window.dispatchEvent(new StorageEvent("storage", { key: kept }));
    });
    expect(getComposeDraft(kept), "no stale memory copy shadows storage").toBe("from another tab");
  });

  it("lets another tab's saved draft replace one storage refused here, so a stale sheet can't clear it", () => {
    const key = composeDraftKey("a", "agent", 0);
    const refused = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    expect(setComposeDraft(key, "a draft too long to store"), "kept in memory only").toBe(false);
    refused.mockRestore();
    window.localStorage.setItem(key, "shorter");
    window.dispatchEvent(new StorageEvent("storage", { key, newValue: "shorter" }));
    expect(getComposeDraft(key), "this tab reads the other tab's draft").toBe("shorter");
    expect(clearComposeDraftIfHeld(key, "a draft too long to store"), "not cleared").toBe(false);
    expect(window.localStorage.getItem(key)).toBe("shorter");
  });

  it("keeps a draft storage refused here when the other tab's earlier write is announced after it", () => {
    const key = composeDraftKey("a", "agent", 0);
    // The other tab's write lands first; its storage event is still on the way.
    window.localStorage.setItem(key, "shorter");
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    expect(setComposeDraft(key, "a newer draft too long to store"), "kept in memory only").toBe(false);
    window.dispatchEvent(new StorageEvent("storage", { key, newValue: "shorter" }));
    expect(getComposeDraft(key), "the late event doesn't replace the newer draft").toBe(
      "a newer draft too long to store",
    );
  });

  it("keeps a draft storage refused here when two of the other tab's earlier writes are announced after it", () => {
    const key = composeDraftKey("a", "agent", 0);
    const early = [otherTabWrites(key, "first"), otherTabWrites(key, "second")];
    refuseWrites();
    expect(setComposeDraft(key, "a newer draft too long to store"), "kept in memory only").toBe(false);
    deliver(...early);
    expect(getComposeDraft(key), "neither late event replaces the newer draft").toBe("a newer draft too long to store");
  });

  it.each([
    { case: "saves, then puts back what storage held", held: "old", later: [["new"], ["old"]] },
    { case: "saves, then sends, on a key storage didn't hold", held: null, later: [["theirs"], [null]] },
    { case: "saves another draft first", held: "old", later: [["elsewhere", "b"], ["new"], ["old"]] },
    { case: "writes after this tab stored another draft", held: "old", mine: true, later: [["new"], ["old"]] },
  ])("drops a draft storage refused here once another tab $case", ({ held, later, mine }) => {
    const key = composeDraftKey("a", "agent", 0);
    if (held !== null) deliver(otherTabWrites(key, held));
    const refused = refuseWrites();
    expect(setComposeDraft(key, "a draft too long to store"), "kept in memory only").toBe(false);
    refused.mockRestore();
    if (mine) expect(setComposeDraft(composeDraftKey("c", "agent", 0), "mine"), "stored").toBe(true);
    const events = later.map(([value, session]) =>
      otherTabWrites(session ? composeDraftKey(session, "agent", 0) : key, value as string | null),
    );
    deliver(...events);
    const last = later.findLast(([, session]) => !session)![0];
    expect(getComposeDraft(key), "this tab reads the other tab's latest").toBe(last ?? "");
    expect(clearComposeDraftIfHeld(key, "a draft too long to store"), "a stale sheet can't clear it").toBe(false);
    expect(storedText(key)).toBe(last ?? "");
  });

  it("sweeping a gone Session dismisses its discard's Undo, which then can't write the draft back", () => {
    const key = composeDraftKey("gone", "agent", 0);
    setComposeDraft(key, "draft");
    let undo = () => {};
    const dismiss = vi.fn();
    discardComposeDraft(key, "draft", (u) => {
      undo = u;
      return dismiss;
    });
    sweepOrphanComposeDrafts(new Set(["live"]));
    expect(dismiss).toHaveBeenCalled();
    undo();
    expect(window.localStorage.getItem(key)).toBeNull();
  });

  it("reads a draft stored before ids until this page stores the draft it read, which removes the old key", () => {
    const [a, b] = ["read-a", "read-b"].map((id) => composeDraftKey(id, "agent", 0));
    const old = (id: string) => `terminal:compose-draft:${id}:agent:0`;
    window.localStorage.setItem(old("read-a"), "typed in v1.28.0");
    window.localStorage.setItem(old("read-b"), "cleared later");
    expect(
      [a, b].map((key) => readComposeDraft(key).text),
      "the sheet opens with them",
    ).toEqual(["typed in v1.28.0", "cleared later"]);
    setComposeDraft(a, "edited");
    setComposeDraft(b, "");
    expect([a, b].map(getComposeDraft)).toEqual(["edited", ""]);
    expect(
      ["read-a", "read-b"].map((id) => window.localStorage.getItem(old(id))),
      "old keys",
    ).toEqual([null, null]);
  });

  // A v1.28.0 tab writes the old key while this page's draft is stored; this page never shows that text.
  it.each<[string, string, (key: string) => void]>([
    ["sent", "mixed-sent", (key) => expect(clearComposeDraftIfHeld(key, "A")).toBe(true)],
    ["discarded", "mixed-discarded", (key) => discardComposeDraft(key, "A", () => undefined)],
    [
      "cleared while storage refuses writes, so the clear removes the key",
      "mixed-full",
      (key) => {
        const spy = refuseWrites();
        expect(clearComposeDraftIfHeld(key, "A")).toBe(true);
        spy.mockRestore();
      },
    ],
  ])("keeps an older tab's later draft when this page's draft is %s, and shows it", (_, id, clear) => {
    const key = composeDraftKey(id, "agent", 0);
    const old = `terminal:compose-draft:${id}:agent:0`;
    expect(getComposeDraft(key)).toBe("");
    setComposeDraft(key, "A");
    window.localStorage.setItem(old, "B");
    expect(getComposeDraft(key), "this page's draft wins while it has one").toBe("A");
    clear(key);
    expect([window.localStorage.getItem(old), getComposeDraft(key)]).toEqual(["B", "B"]);
  });

  it("keeps an older tab's later draft when this page clears a draft storage refused", () => {
    const key = composeDraftKey("mixed-unstored", "agent", 0);
    const old = "terminal:compose-draft:mixed-unstored:agent:0";
    let spy = refuseWrites();
    expect(setComposeDraft(key, "A")).toBe(false);
    spy.mockRestore();
    window.localStorage.setItem(old, "B");
    spy = refuseWrites();
    expect(getComposeDraft(key), "the refused draft stays in this page").toBe("A");
    expect(clearComposeDraftIfHeld(key, "A")).toBe(true);
    spy.mockRestore();
    expect([window.localStorage.getItem(old), getComposeDraft(key)]).toEqual(["B", "B"]);
  });

  it("keeps an older tab's edit made after this page read the old key, and shows it once this page's draft is cleared", () => {
    const key = composeDraftKey("mixed-edit", "agent", 0);
    const old = "terminal:compose-draft:mixed-edit:agent:0";
    window.localStorage.setItem(old, "L");
    expect(readComposeDraft(key).text).toBe("L");
    window.localStorage.setItem(old, "M");
    setComposeDraft(key, "Y");
    expect([window.localStorage.getItem(old), getComposeDraft(key)]).toEqual(["M", "Y"]);
    setComposeDraft(key, "");
    expect(getComposeDraft(key)).toBe("M");
  });

  it("keeps an older tab's edit made while the sheet is open, though the Draft indicator read it", () => {
    const key = composeDraftKey("mixed-open", "agent", 0);
    const old = "terminal:compose-draft:mixed-open:agent:0";
    window.localStorage.setItem(old, "L");
    expect(readComposeDraft(key).text, "the sheet opens with it").toBe("L");
    window.localStorage.setItem(old, "M");
    const saved = renderHook(() => useComposeDraftSaved(key));
    expect(saved.result.current).toBe(true);
    setComposeDraft(key, "L, edited");
    expect(window.localStorage.getItem(old)).toBe("M");
    setComposeDraft(key, "");
    expect(getComposeDraft(key)).toBe("M");
  });

  // The sheet opens with old text B; the Draft indicator reads another tab's draft A, which that tab then sends.
  it.each([
    ["keeps an older tab's draft that returns to the text the sheet opened with", true, "B"],
    ["clears the old text the sheet still holds, though the Draft indicator read a stored draft", false, null],
  ])("%s", (_, olderTabRewrites, left) => {
    const key = composeDraftKey(`mixed-aba-${olderTabRewrites}`, "agent", 0);
    const old = `terminal:compose-draft:mixed-aba-${olderTabRewrites}:agent:0`;
    window.localStorage.setItem(old, "B");
    expect(readComposeDraft(key).text, "the sheet opens with it").toBe("B");
    const saved = renderHook(() => useComposeDraftSaved(key));
    act(() => deliver(otherTabWrites(key, "A")));
    expect([saved.result.current, getComposeDraft(key)], "the indicator reads the other tab's draft").toEqual([
      true,
      "A",
    ]);
    if (olderTabRewrites)
      for (const text of ["C", "B"]) {
        window.localStorage.setItem(old, text);
        deliver(new StorageEvent("storage", { key: old, newValue: text }));
      }
    act(() => deliver(otherTabWrites(key, "")));
    expect(clearComposeDraftIfHeld(key, "B"), "the sheet sends what it holds").toBe(true);
    expect([window.localStorage.getItem(old), getComposeDraft(key)]).toEqual([left, left ?? ""]);
  });

  it("keeps the old key when the sheet opens with a stored draft that another tab clears as it opens", () => {
    const key = composeDraftKey("mixed-source", "agent", 0);
    const old = "terminal:compose-draft:mixed-source:agent:0";
    window.localStorage.setItem(old, "A");
    setComposeDraft(key, "A");
    const read = Storage.prototype.getItem;
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(function (this: Storage, k: string) {
      const value = read.call(this, k);
      if (k === key) window.localStorage.removeItem(key);
      return value;
    });
    expect(readComposeDraft(key).text, "the sheet opens with the stored draft").toBe("A");
    vi.restoreAllMocks();
    setComposeDraft(key, "A, edited");
    expect(window.localStorage.getItem(old)).toBe("A");
  });

  it("hides old text this page replaced but storage wouldn't remove, until a reload", async () => {
    const key = composeDraftKey("mixed-stuck", "agent", 0);
    const old = "terminal:compose-draft:mixed-stuck:agent:0";
    window.localStorage.setItem(old, "L");
    expect(readComposeDraft(key).text).toBe("L");
    const spy = vi.spyOn(Storage.prototype, "removeItem").mockImplementation(() => {
      throw new DOMException("denied", "SecurityError");
    });
    setComposeDraft(key, "Y");
    spy.mockRestore();
    setComposeDraft(key, "");
    expect(getComposeDraft(key), "this page").toBe("");
    vi.resetModules();
    const fresh = await import("../terminalComposeDrafts");
    expect(fresh.getComposeDraft(key), "after a reload, the known limit").toBe("L");
  });

  it("shows a draft stored before ids while storage refuses every write, and keeps it for a later load", async () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    window.localStorage.setItem(old, "typed in v1.28.0");
    const spy = refuseWrites();
    const saved = renderHook(() => useComposeDraftSaved(key));
    expect([readComposeDraft(key), saved.result.current], "what Compose and the Draft indicator read").toEqual([
      { text: "typed in v1.28.0", stored: true },
      true,
    ]);
    expect(setComposeDraft(key, "typed in v1.28.0, edited"), "the edit is refused").toBe(false);
    expect(readComposeDraft(key)).toEqual({ text: "typed in v1.28.0, edited", stored: false });
    spy.mockRestore();
    vi.resetModules();
    const fresh = await import("../terminalComposeDrafts");
    expect(fresh.getComposeDraft(key), "the next load").toBe("typed in v1.28.0");
  });

  it("keeps another tab's newer draft when this page loads before that tab stores it", async () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    window.localStorage.setItem(old, "typed in v1.28.0");
    // This page loads and reads the old key; then the other tab stores its edit, which removes the old key.
    const writes = vi.spyOn(Storage.prototype, "setItem");
    vi.resetModules();
    const fresh = await import("../terminalComposeDrafts");
    expect(fresh.getComposeDraft(key)).toBe("typed in v1.28.0");
    expect(writes, "loading writes nothing").not.toHaveBeenCalled();
    writes.mockRestore();
    const edit = otherTabWrites(key, "the other tab's edit");
    window.localStorage.removeItem(old);
    deliver(edit, new StorageEvent("storage", { key: old, oldValue: "typed in v1.28.0", newValue: null }));
    expect([fresh.getComposeDraft(key), storedText(key)]).toEqual(["the other tab's edit", "the other tab's edit"]);
  });

  it("reads an older page's later edit under the old key only until this page stores the draft", () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    const olderPageWrites = (text: string) => {
      window.localStorage.setItem(old, text);
      window.dispatchEvent(new StorageEvent("storage", { key: old, newValue: text }));
    };
    olderPageWrites("L");
    expect(getComposeDraft(key)).toBe("L");
    olderPageWrites("M");
    expect(getComposeDraft(key)).toBe("M");
    setComposeDraft(key, "Y");
    olderPageWrites("N");
    expect(getComposeDraft(key), "this page's draft").toBe("Y");
  });

  it("drops a draft refused with none stored once another tab saves, even if that tab's clear then removes the key", () => {
    const key = composeDraftKey("a", "agent", 0);
    const spy = refuseWrites();
    setComposeDraft(key, "X");
    spy.mockRestore();
    // The other tab saves, then its clear falls back to removal; this page hears of both only afterwards.
    const saved = otherTabWrites(key, "A");
    window.localStorage.removeItem(key);
    deliver(saved, new StorageEvent("storage", { key, oldValue: saved.newValue, newValue: null }));
    expect(readComposeDraft(key)).toEqual({ text: "", stored: true });
  });

  it("clears a draft by removing it when storage is too full for the empty record", () => {
    const key = composeDraftKey("a", "agent", 0);
    setComposeDraft(key, "x");
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    expect(setComposeDraft(key, ""), "cleared in storage").toBe(true);
    expect(window.localStorage.getItem(key)).toBeNull();
    expect(getComposeDraft(key)).toBe("");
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
    const [oldLive, oldGone] = ["terminal:compose-draft:live:agent:2", "terminal:compose-draft:gone:agent:2"];
    window.localStorage.setItem(oldLive, "stored before ids");
    window.localStorage.setItem(oldGone, "stored before ids");
    sweepOrphanComposeDrafts(new Set(["live", "trashed", "id:with:colons"]));
    expect(
      [oldLive, oldGone].map((k) => window.localStorage.getItem(k)),
      "drafts stored before ids",
    ).toEqual(["stored before ids", null]);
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
