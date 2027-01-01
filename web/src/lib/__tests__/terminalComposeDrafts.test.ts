// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import {
  clearComposeDraftIfHeld,
  composeDraftKey,
  discardComposeDraft,
  getComposeDraft,
  setComposeDraft,
  setComposeDraftIfHeld,
  shellComposeDrafts,
  sweepOrphanComposeDrafts,
} from "../terminalComposeDrafts";
import { useComposeDraftSaved } from "../composeDrafts";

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
    const a = composeDraftKey("a", "paired", 0);
    setComposeDraft(a, "line one\nline two  ");
    expect(getComposeDraft(a)).toBe("line one\nline two  ");
    expect(getComposeDraft(composeDraftKey("b", "paired", 0)), "another Session").toBe("");
    expect(getComposeDraft(composeDraftKey("a", "paired", 1)), "another terminal").toBe("");
    setComposeDraft(a, "  \n");
    expect(getComposeDraft(a)).toBe("");
  });

  it("clears a draft on this page when storage refuses both the empty record and the removal", () => {
    const key = composeDraftKey("a", "paired", 0);
    setComposeDraft(key, "sent already");
    const { result } = renderHook(() => useComposeDraftSaved(shellComposeDrafts(key)));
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
    const [kept, swept] = [composeDraftKey("live", "paired", 0), composeDraftKey("gone", "paired", 0)];
    const { result } = renderHook(() => useComposeDraftSaved(shellComposeDrafts(kept)));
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
    const key = composeDraftKey("a", "paired", 0);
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

  it("Undo brings back a dictated copy kept over another tab's draft, which stays stored", () => {
    const key = composeDraftKey("u", "paired", 0);
    setComposeDraft(key, "mine");
    deliver(otherTabWrites(key, "theirs"));
    expect(setComposeDraftIfHeld(key, "mine words", "mine")).toBe(false);
    let undo!: () => void;
    discardComposeDraft(key, "mine words", (u) => ((undo = u), () => {}));
    expect(getComposeDraft(key)).toBe("theirs");
    undo();
    expect([getComposeDraft(key), storedText(key)]).toEqual(["mine words", "theirs"]);
  });

  it("keeps a draft storage refused here when two of the other tab's earlier writes are announced after it", () => {
    const key = composeDraftKey("a", "paired", 0);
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
    const key = composeDraftKey("a", "paired", 0);
    if (held !== null) deliver(otherTabWrites(key, held));
    const refused = refuseWrites();
    expect(setComposeDraft(key, "a draft too long to store"), "kept in memory only").toBe(false);
    refused.mockRestore();
    if (mine) expect(setComposeDraft(composeDraftKey("c", "paired", 0), "mine"), "stored").toBe(true);
    const events = later.map(([value, session]) =>
      otherTabWrites(session ? composeDraftKey(session, "paired", 0) : key, value as string | null),
    );
    deliver(...events);
    const last = later.findLast(([, session]) => !session)![0];
    expect(getComposeDraft(key), "this tab reads the other tab's latest").toBe(last ?? "");
    expect(clearComposeDraftIfHeld(key, "a draft too long to store"), "a stale sheet can't clear it").toBe(false);
    expect(storedText(key)).toBe(last ?? "");
  });

  it.each([
    ["moves a draft stored before ids to the new key when the page loads", null, false, ["typed in v1.28.0", null]],
    ["keeps a draft already under the new key, and drops the old one", "newer", false, ["newer", null]],
    ["leaves a draft storage refuses to copy for the next load", null, true, ["", "typed in v1.28.0"]],
  ] as const)("%s", async (_, stored, refused, want) => {
    const key = composeDraftKey("a", "paired", 0);
    const old = "terminal:compose-draft:a:paired:0";
    window.localStorage.setItem(old, "typed in v1.28.0");
    if (stored) setComposeDraft(key, stored);
    if (refused) refuseWrites();
    vi.resetModules();
    const fresh = await import("../terminalComposeDrafts");
    vi.restoreAllMocks();
    expect([fresh.getComposeDraft(key), window.localStorage.getItem(old)]).toEqual(want);
  });

  it("sweeps only the drafts of Sessions that are gone, keeping every live and trashed one", () => {
    const keys = {
      live: composeDraftKey("live", "paired", 0),
      livePaired: composeDraftKey("live", "paired", 1),
      trashed: composeDraftKey("trashed", "paired", 0),
      colon: composeDraftKey("id:with:colons", "paired", 0),
      gone: composeDraftKey("gone", "paired", 0),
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

describe("an agent terminal's draft from before Compose shared the Session's draft", () => {
  const OLD = "terminal:compose-draft-v2:s:agent:0";
  it.each([
    ["moves into an empty Session draft", null, "compose", "compose", false],
    ["leaves a Session draft that is the same", "same", "same", "same", false],
    ["joins a different one, Structured first", "structured", "compose", "structured\n\ncompose", false],
    [
      "leaves a draft an earlier load already joined",
      "structured\n\ncompose",
      "compose",
      "structured\n\ncompose",
      false,
    ],
    ["stays for the next load when storage refuses the copy", "structured", "compose", "structured", true],
  ])("%s", async (_name, structured, compose, after, refuse) => {
    if (structured !== null) window.localStorage.setItem("acp:draft:s", structured);
    window.localStorage.setItem(OLD, `id\u001f${compose}`);
    window.localStorage.setItem("terminal:compose-draft-v2:s:paired:0", "id\u001fshell");
    if (refuse) refuseWrites();
    vi.resetModules();
    await import("../terminalComposeDrafts");
    expect(window.localStorage.getItem("acp:draft:s")).toBe(after);
    expect(window.localStorage.getItem(OLD) !== null, "old key").toBe(refuse);
    expect(storedText("terminal:compose-draft-v2:s:paired:0"), "a paired shell's").toBe("shell");
  });
});
