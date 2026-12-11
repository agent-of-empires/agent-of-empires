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

  it("reads a draft stored before ids whole until its next write, which removes it and writes only the new key", () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    window.localStorage.setItem(old, "typed\u001fwith a unit separator");
    expect(getComposeDraft(key), "read whole").toBe("typed\u001fwith a unit separator");
    expect(setComposeDraft(key, "rewritten"), "stored").toBe(true);
    expect(window.localStorage.getItem(old), "the old key is gone").toBeNull();
    expect(getComposeDraft(key)).toBe("rewritten");
    setComposeDraft(composeDraftKey("b", "agent", 0), "");
    expect(
      Object.keys(window.localStorage).filter((k) => k.startsWith("terminal:compose-draft:")),
      "old prefix",
    ).toEqual([]);
  });

  it("keeps a draft an older page saves under the old key after this page holds one, when this page sends its own", () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    setComposeDraft(key, "A");
    window.localStorage.setItem(old, "B");
    expect(clearComposeDraftIfHeld(key, "A"), "sent").toBe(true);
    expect(window.localStorage.getItem(old), "the older page's draft").toBe("B");
    expect(getComposeDraft(key), "which this page now reads").toBe("B");
  });

  it("removes an old-key draft this page reads behind a clear, by a clear or an edit, and keeps one it can't see", () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    for (const [held, write, after] of [
      ["", "", ""],
      ["", "edited", "edited"],
    ]) {
      setComposeDraft(key, held);
      window.localStorage.setItem(old, "B");
      expect(getComposeDraft(key), `read behind a clear, then "${write}"`).toBe("B");
      setComposeDraft(key, write);
      expect([window.localStorage.getItem(old), getComposeDraft(key)], `"${write}"`).toEqual([null, after]);
    }
    setComposeDraft(key, "A");
    window.localStorage.setItem(old, "B");
    setComposeDraft(key, "A2");
    expect([window.localStorage.getItem(old), getComposeDraft(key)], "behind text").toEqual(["B", "A2"]);
  });

  it("gives a refused draft up to an older page's later write under the old key, only where that key is read", () => {
    const key = composeDraftKey("a", "agent", 0);
    const old = "terminal:compose-draft:a:agent:0";
    const olderPageWrites = (text: string) => {
      window.localStorage.setItem(old, text);
      window.dispatchEvent(new StorageEvent("storage", { key: old, newValue: text }));
    };
    window.localStorage.setItem(old, "earlier");
    let spy = refuseWrites();
    setComposeDraft(key, "A");
    spy.mockRestore();
    expect(readComposeDraft(key), "over the earlier old-key draft").toEqual({ text: "A", stored: false });
    olderPageWrites("B");
    expect(readComposeDraft(key), "after the older page's write").toEqual({ text: "B", stored: true });
    expect(clearComposeDraftIfHeld(key, "A"), "sending the refused copy").toBe(false);
    expect(window.localStorage.getItem(old), "keeps that write").toBe("B");

    window.localStorage.clear();
    setComposeDraft(key, "X");
    spy = refuseWrites();
    setComposeDraft(key, "A");
    spy.mockRestore();
    olderPageWrites("B");
    expect(getComposeDraft(key), "behind stored text, the old key is not read").toBe("A");
  });

  it("doesn't bring back a draft stored before ids once one typed over it while refused is sent", () => {
    const key = composeDraftKey("a", "agent", 0);
    window.localStorage.setItem("terminal:compose-draft:a:agent:0", "L");
    const spy = refuseWrites();
    setComposeDraft(key, "L typed on");
    spy.mockRestore();
    setComposeDraft(key, "L typed on more");
    clearComposeDraftIfHeld(key, "L typed on more");
    expect(getComposeDraft(key)).toBe("");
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
