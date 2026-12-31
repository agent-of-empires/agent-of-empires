// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";

import {
  clearAttachments,
  clearOwnAttachments,
  compareRevisions,
  deleteAttachmentsUpTo,
  loadAttachments,
  loadState,
  nextRevision,
  saveAttachments,
} from "./attachmentStore";

describe("attachmentStore", () => {
  const att = (dataB64: string) => [{ kind: "image" as const, mimeType: "image/png", dataB64 }];

  it("a clear is a tombstone that older saves, from any tab, cannot overwrite", async () => {
    await saveAttachments("s-rev", att("OLD"), [100, "a"]);
    await saveAttachments("s-rev", att("NEWER"), [200, "a"]);
    await clearAttachments("s-rev", [150, "a"]);
    expect((await loadAttachments("s-rev"))?.attachments).toEqual(att("NEWER"));
    await clearAttachments("s-rev", [250, "a"]);
    expect((await loadAttachments("s-rev"))?.attachments).toEqual([]);
    expect(await loadState("s-rev")).toEqual({ rev: [250, "a"], saved: false });
    // A save issued before the clear arrives late: its own transaction sees the tombstone.
    await saveAttachments("s-rev", att("LATE"), [220, "b"]);
    expect(await loadState("s-rev")).toEqual({ rev: [250, "a"], saved: false });
    await saveAttachments("s-rev", att("AFTER"), [300, "a"]);
    expect(await loadState("s-rev")).toEqual({ rev: [300, "a"], saved: true });
    await deleteAttachmentsUpTo("s-rev", [300, "a"]);
    expect((await loadAttachments("s-rev"))?.attachments).toBeUndefined();
  });

  it("issues revisions from the shared wall clock, not a clock that stops during sleep", () => {
    const hourAhead = Date.now() + 3_600_000;
    const now = vi.spyOn(Date, "now").mockReturnValue(hourAhead);
    // performance.now() would put this tab an hour behind; it must follow Date.now().
    const first = nextRevision();
    const second = nextRevision();
    now.mockRestore();
    expect(first[0]).toBeGreaterThanOrEqual(hourAhead);
    expect(compareRevisions(first, second)).toBeLessThan(0);
  });

  it("a bounded delete frees a record unless a newer revision replaced it", async () => {
    await saveAttachments("s-up", att("OLD"), [100, "a"]);
    await deleteAttachmentsUpTo("s-up", [150, "a"]);
    expect((await loadAttachments("s-up"))?.attachments).toBeUndefined();
    await saveAttachments("s-up", att("NEWER"), [300, "b"]);
    await deleteAttachmentsUpTo("s-up", [150, "a"]);
    expect((await loadAttachments("s-up"))?.attachments).toEqual(att("NEWER"));
  });

  it("breaks equal clocks by tab id, so exactly one side is newer", async () => {
    await saveAttachments("s-tie", att("FROM-B"), [100, "b"]);
    await clearAttachments("s-tie", [100, "a"]);
    expect((await loadAttachments("s-tie"))?.attachments).toEqual(att("FROM-B"));
    await clearAttachments("s-tie", [100, "b"]);
    expect(await loadState("s-tie")).toEqual({ rev: [100, "b"], saved: false });
    await saveAttachments("s-tie", att("FROM-A"), [100, "a"]);
    expect(await loadState("s-tie")).toEqual({ rev: [100, "b"], saved: false });
    await saveAttachments("s-tie", att("FROM-B2"), [100, "c"]);
    await saveAttachments("s-tie", att("LATE-B"), [100, "b"]);
    expect((await loadAttachments("s-tie"))?.attachments).toEqual(att("FROM-B2"));
  });

  it("clears only files at an own revision, as a tombstone at the revision it replaced", async () => {
    await saveAttachments("s-own", att("MINE"), [100, "a"]);
    expect(await clearOwnAttachments("s-own", [[50, "a"]])).toBeNull();
    expect(await loadState("s-own")).toEqual({ rev: [100, "a"], saved: true });
    expect(await clearOwnAttachments("s-own", [[100, "a"]])).toEqual([100, "a"]);
    expect(await loadState("s-own")).toEqual({ rev: [100, "a"], saved: false });
    expect(await saveAttachments("s-own", att("THEIRS"), [120, "b"])).toBe(true);
    expect(await clearOwnAttachments("s-own", [[100, "a"]])).toBeNull();
    expect(await clearOwnAttachments("s-own", [[120, "b"]], true)).toEqual([120, "b"]);
    expect(await loadState("s-own")).toBeUndefined();
  });
});
