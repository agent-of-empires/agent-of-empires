// @vitest-environment jsdom
import { act, render } from "@testing-library/react";
import { useAui } from "@assistant-ui/react";
import { useEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setDraft, setDraftAttachments, getDraftAttachments } from "../../../lib/acpDrafts";
import { nextRevision } from "../../../lib/attachmentStore";
import { toastBus } from "../../../lib/toastBus";
import { WRITE_RECEIPT_DEADLINE_MS } from "../../../lib/api";
import {
  emptyAcpState,
  type ActivityRow,
  type PromptAttachmentInput,
  type PromptCapabilities,
} from "../../../lib/acpTypes";

const session = vi.hoisted(() => ({
  activity: [] as ActivityRow[],
  optimistic: [] as ActivityRow[],
  caps: null as PromptCapabilities | null,
  releaseSend: null as (() => void) | null,
}));
const sendPrompt = vi.hoisted(() =>
  vi.fn(
    (): Promise<unknown> =>
      new Promise<unknown>((resolve) => {
        session.releaseSend = () => resolve({ kind: "accepted", promptId: "p-1", queued: false });
      }),
  ),
);
// The places Send again takes in the send order; `expire` runs out a place's time, so a claim then fails.
const places = vi.hoisted(() => {
  const made: { claim: () => boolean; release: () => void; expire: () => void }[] = [];
  const state = {
    made,
    reserve: vi.fn((_sessionId: string, _forId: string, _deadlineMs: number, onExpire?: () => void) => {
      let held = true;
      const place = {
        claim: vi.fn(() => held && !(held = false)),
        release: vi.fn(),
        expire: () => {
          held = false;
          onExpire?.();
        },
      };
      made.push(place);
      return place;
    }),
  };
  return state;
});
const unsentRows = vi.hoisted(() => ({
  restoreUnsentPrompt: vi.fn(),
  markPromptNotSent: vi.fn(),
  keepNotSent: vi.fn(),
  showSendFailure: vi.fn(),
  dismissLabelledPrompt: vi.fn(),
  removeLabelledPrompt: vi.fn(),
}));

// Each stored-attachment read, so a test can wait until every one has finished.
const loads = vi.hoisted(() => [] as Promise<unknown>[]);
vi.mock("../../../lib/api", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../../lib/api")>();
  return {
    ...real,
    loadStoredAttachment: (a: Parameters<typeof real.loadStoredAttachment>[0]) => {
      const read = real.loadStoredAttachment(a);
      loads.push(read);
      return read;
    },
  };
});

// Gates and counts the restore read/save so ordering is controlled, never slept on.
const store = vi.hoisted(() => ({
  gate: null as Promise<void> | null,
  saveGate: null as Promise<void> | null,
  clearGate: null as Promise<void> | null,
  // Another tab's save, which no gate holds.
  saveElsewhere: null as unknown as typeof import("../../../lib/attachmentStore").saveAttachments,
  fail: false,
  reads: 0,
  saves: 0,
  lastRead: Promise.resolve() as Promise<unknown>,
}));
vi.mock("../../../lib/attachmentStore", async (importOriginal) => {
  const real = await importOriginal<typeof import("../../../lib/attachmentStore")>();
  store.saveElsewhere = real.saveAttachments;
  return {
    ...real,
    loadAttachments: (id: string) => {
      store.reads += 1;
      const read = (async () => {
        await store.gate;
        if (store.fail) throw new Error("read failed");
        return real.loadAttachments(id);
      })();
      store.lastRead = read.catch(() => {});
      return read;
    },
    saveAttachments: async (...args: Parameters<typeof real.saveAttachments>) => {
      store.saves += 1;
      await store.saveGate;
      return real.saveAttachments(...args);
    },
    clearOwnAttachments: async (...args: Parameters<typeof real.clearOwnAttachments>) => {
      await store.clearGate;
      return real.clearOwnAttachments(...args);
    },
  };
});

vi.mock("../../../hooks/useAcpSession", () => ({
  reserveSendPlace: places.reserve,
  useAcpSession: () => ({
    state: {
      ...emptyAcpState(),
      activity: session.activity,
      optimisticRows: session.optimistic,
      promptCapabilities: session.caps,
    },
    sendPrompt,
    resending: [],
    ...unsentRows,
    forceEndTurn: async () => {},
  }),
}));

import { AcpRuntime } from "../AcpRuntime";
import { withOptimisticRows, withoutDismissedLabels, withoutPutBack } from "../optimisticRows";
import type { ComposerField } from "../composerField";

const row = (id: string, kind: ActivityRow["kind"], text: string): ActivityRow => ({
  id,
  kind,
  text,
  at: "2026-08-31T12:00:00Z",
});

afterEach(async () => {
  store.gate = null;
  store.saveGate = null;
  store.clearGate = null;
  store.fail = false;
  store.reads = 0;
  store.saves = 0;
  toastBus.handler = null;
  window.localStorage.clear();
  const { listAttachmentSessionIds, deleteAttachmentsUpTo } = await import("../../../lib/attachmentStore");
  await Promise.all((await listAttachmentSessionIds()).map((id) => deleteAttachmentsUpTo(id, [Infinity, ""])));
});

describe("AcpRuntime", () => {
  // A `/clear` shortens a kept message's parts; a stale store would read past them.
  it("rebuilds the runtime when a clear lands, and keeps it across an ordinary turn", async () => {
    let mounts = 0;
    const CountMounts = () => {
      useEffect(() => {
        mounts += 1;
      }, []);
      return null;
    };
    const Harness = () => <AcpRuntime sessionId="s1">{() => <CountMounts />}</AcpRuntime>;
    session.activity = [row("u1", "user_prompt", "q"), row("a1", "message", "a")];
    const { rerender } = render(<Harness />);
    const initial = mounts;

    session.activity = [...session.activity, row("a2", "message", "more")];
    await act(async () => rerender(<Harness />));
    expect(mounts, "an ordinary turn must not rebuild the runtime").toBe(initial);

    session.activity = [...session.activity, row("c1", "session_cleared", "Conversation cleared")];
    await act(async () => rerender(<Harness />));
    expect(mounts, "a clear must rebuild the runtime").toBe(initial + 1);
  });

  const stored = { kind: "image" as const, mimeType: "image/png", dataB64: "c3RvcmVk", name: "stored.png" };
  const staged = { kind: "image" as const, mimeType: "image/png", dataB64: "c3RhZ2Vk", name: "staged.png" };

  type Ctx = {
    pendingAttachments: PromptAttachmentInput[];
    setPendingAttachments: (u: (p: PromptAttachmentInput[]) => PromptAttachmentInput[]) => void;
    composerFieldRef: { current: ComposerField | null };
    putBackLabelledPrompt: (
      id: string,
      attempt: number | undefined,
      browserLabel?: number | null,
      onFree?: () => void,
    ) => "put" | "busy";
    editPrompt: (id: string, onFree: () => void) => "put" | "busy";
    resendPrompt: (id: string) => void;
    sendPrompt: (text: string, attachments?: PromptAttachmentInput[]) => Promise<unknown>;
  };
  function Panel({ ctx, field }: { ctx: Ctx; field?: ComposerField }) {
    const thread = useAui().thread;
    useEffect(() => {
      if (!field) return;
      ctx.composerFieldRef.current = field;
      return () => void (ctx.composerFieldRef.current = null);
    }, [ctx.composerFieldRef, field]);
    return (
      <>
        <span data-testid="names">{ctx.pendingAttachments.map((a) => a.name).join(",")}</span>
        <button
          type="button"
          onClick={() => void thread.append({ role: "user", content: [{ type: "text", text: "go" }] })}
        >
          append
        </button>
        <button type="button" onClick={() => ctx.setPendingAttachments((p) => [...p, staged])}>
          stage
        </button>
        <button
          type="button"
          onClick={(e) => {
            const button = e.currentTarget;
            button.dataset.result = ctx.putBackLabelledPrompt(
              "row-1",
              3,
              undefined,
              () => (button.dataset.free = "yes"),
            );
          }}
        >
          put back
        </button>
        <button
          type="button"
          onClick={(e) => {
            const button = e.currentTarget;
            button.dataset.result = ctx.editPrompt("row-1", () => (button.dataset.free = "yes"));
          }}
        >
          edit
        </button>
        <button type="button" onClick={() => ctx.resendPrompt("row-1")}>
          resend
        </button>
        <button type="button" onClick={() => void ctx.sendPrompt("go", [])}>
          send
        </button>
      </>
    );
  }
  const mount = (id: string, field?: ComposerField) =>
    render(<AcpRuntime sessionId={id}>{(ctx) => <Panel ctx={ctx} field={field} />}</AcpRuntime>);
  const names = (view: ReturnType<typeof mount>) => view.getByTestId("names").textContent;
  const click = (view: ReturnType<typeof mount>, label: string) => act(async () => view.getByText(label).click());
  // The next microtasks and the macrotask after them: no IndexedDB or React work can still be pending.
  const flush = () =>
    act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  // The box is in use until the stored files have loaded.
  const loaded = async () => {
    await vi.waitFor(() => expect(store.reads).toBeGreaterThan(0));
    await store.lastRead;
    await flush();
  };
  const hold = (gate: "gate" | "saveGate" | "clearGate") => {
    let release: () => void = () => {};
    store[gate] = new Promise<void>((resolve) => (release = resolve));
    return () => {
      store[gate] = null;
      release();
    };
  };
  const holdReads = () => hold("gate");
  // The box takes a restore only once it has read its stored files, which takes more than one task.
  const restored = async () => {
    await vi.waitFor(() => expect(store.reads).toBeGreaterThan(0));
    await act(() => store.lastRead);
    await flush();
  };

  // The idle Enter path submits through onNew, not the composer, and an unmount
  // mid-send must not rehydrate the sent text or image.
  it("clears the text draft and the restored attachments before the send resolves", async () => {
    session.activity = [];
    sendPrompt.mockClear();
    window.localStorage.setItem("acp:draft:sess-onnew", "sent via idle enter");
    await setDraftAttachments("sess-onnew", [stored]);
    const view = mount("sess-onnew");
    await vi.waitFor(() => expect(names(view)).toBe("stored.png"));
    await click(view, "append");

    expect(sendPrompt).toHaveBeenCalledOnce();
    expect(session.releaseSend).not.toBeNull();
    expect(window.localStorage.getItem("acp:draft:sess-onnew")).toBeNull();
    await vi.waitFor(() =>
      expect(window.localStorage.getItem("acp:draft-attachments-v2:sess-onnew")).not.toMatch(/^S:/),
    );
    expect(sendPrompt.mock.calls[0]?.[1]).toEqual([stored]);
    await vi.waitFor(async () => expect(await getDraftAttachments("sess-onnew")).toEqual([]));
    await act(async () => session.releaseSend?.());
  });

  it("keeps an unseen stored draft when a send lands before the restore read resolves", async () => {
    session.activity = [];
    sendPrompt.mockClear();
    await setDraftAttachments("sess-early", [stored]);
    const release = holdReads();
    const view = mount("sess-early");
    await click(view, "append");
    expect(sendPrompt.mock.calls[0]?.[1]).toEqual([]);

    release();
    await vi.waitFor(() => expect(names(view)).toBe("stored.png"));
    expect(window.localStorage.getItem("acp:draft-attachments-v2:sess-early")).toMatch(/^S:/);
    expect(await getDraftAttachments("sess-early")).toEqual([stored]);

    await click(view, "append");
    expect(sendPrompt.mock.calls[1]?.[1]).toEqual([stored]);
    await act(async () => session.releaseSend?.());
  });

  it("a replacement mount waits for the first mount's reconciliation, so its next send carries both", async () => {
    session.activity = [];
    sendPrompt.mockClear();
    await setDraftAttachments("sess-remount", [stored]);
    const release = holdReads();
    const first = mount("sess-remount");
    await click(first, "stage");
    first.unmount();
    // The replacement mounts while the first read is still pending: its restore must queue behind it.
    const second = mount("sess-remount");
    release();
    await vi.waitFor(() => expect(names(second)).toBe("stored.png,staged.png"));
    await click(second, "append");
    expect(sendPrompt.mock.calls[0]?.[1]).toEqual([stored, staged]);
    await act(async () => session.releaseSend?.());
  });

  it("keeps what was just staged when the stored draft is near the cap", async () => {
    session.activity = [];
    const older = Array.from({ length: 7 }, (_, i) => ({ ...stored, name: `old${i}.png` }));
    await setDraftAttachments("sess-cap", older);
    const release = holdReads();
    const view = mount("sess-cap");
    await click(view, "stage");
    await click(view, "stage");
    release();
    await vi.waitFor(() =>
      expect(names(view)).toBe("old0.png,old1.png,old2.png,old3.png,old4.png,old5.png,staged.png,staged.png"),
    );
  });

  it("does not overwrite the stored draft after a failed restore read", async () => {
    session.activity = [];
    await setDraftAttachments("sess-readfail", [stored]);
    store.fail = true;
    const errors: string[] = [];
    toastBus.handler = { push: () => {}, error: (m) => void errors.push(m), info: () => {}, openLink: () => {} };
    const view = mount("sess-readfail");
    await vi.waitFor(() => expect(store.reads).toBe(1));
    await store.lastRead;
    await flush();
    const savesBefore = store.saves;

    await click(view, "stage");
    await flush();
    expect(store.saves).toBe(savesBefore);
    expect(errors).toEqual([expect.stringMatching(/could not load saved attachments/i)]);
    store.fail = false;
    expect((await getDraftAttachments("sess-readfail"))?.map((a) => a.name)).toEqual(["stored.png"]);
  });

  describe("a send nothing kept", () => {
    const unsent = (rowId: string | null, attachments?: PromptAttachmentInput[]) => ({
      kind: "unsent" as const,
      text: "go",
      attachments,
      rowId,
      message: "Could not send prompt (400). too long",
      reason: "Refused (400): too long",
    });
    const answer = (outcome: unknown) => {
      let release: () => void = () => {};
      sendPrompt.mockImplementationOnce(() => new Promise((resolve) => (release = () => resolve(outcome))));
      return () => act(async () => release());
    };
    const typed = (text: string) => {
      const settle = vi.fn();
      return { occupied: () => text.trim() !== "", load: vi.fn(), settle, sending: vi.fn(() => settle) };
    };
    afterEach(() => {
      unsentRows.restoreUnsentPrompt.mockClear();
      unsentRows.markPromptNotSent.mockClear();
      unsentRows.keepNotSent.mockClear();
      unsentRows.showSendFailure.mockClear();
    });

    // Text typed after sending, then emptied just before the refusal settles: its save is still pending.
    it.each([
      ["", undefined],
      [" though the box was emptied before its draft saved", "typed after sending"],
    ])(
      "goes back in an empty field with its attachments%s, and its row carries the message the strip says why",
      async (_label, savedHere) => {
        session.activity = [];
        const field = typed("");
        const release = answer(unsent("row-1", [staged]));
        const id = savedHere ? "sess-unsent-saved" : "sess-unsent";
        const view = mount(id, field);
        await loaded();
        await click(view, "append");
        if (savedHere) setDraft(id, savedHere);
        await release();
        expect(unsentRows.restoreUnsentPrompt).toHaveBeenCalledWith("row-1", "Could not send prompt (400). too long");
        expect(unsentRows.markPromptNotSent).not.toHaveBeenCalled();
        expect(field.load).toHaveBeenCalledWith("go");
        expect(field.sending).toHaveBeenCalledExactlyOnceWith("go");
        expect(field.settle).toHaveBeenCalledExactlyOnceWith(null);
        expect(field.load.mock.invocationCallOrder[0]).toBeLessThan(field.settle.mock.invocationCallOrder[0]!);
        expect(names(view)).toBe("staged.png");
        expect(unsentRows.showSendFailure).not.toHaveBeenCalled();
      },
    );

    // Put back asks what the automatic restore asks, never loads over what the message box holds, and keeps the
    // message until the box's draft and files are stored.
    it.each([
      ["an empty message box takes the text and the files still in memory", "", "memory", "put", "staged.png", 0],
      ["a message box in use is left as it was", "newer", "memory", "busy", "", 0],
      ["a box just emptied takes it before its draft is saved", "", "memory", "put", "staged.png", 0, "newer"],
      ["files read back after a reload stay behind, and a toast says so", "", "reloaded", "put", "", 2],
      ["a landed server row takes the files this browser still holds", "", "landed", "put", "staged.png", 0],
      ["a draft storage refuses leaves the message to retry from", "", "refused", "put", "staged.png", 0],
      ["files another tab stored after this box loaded keep it in use", "", "elsewhere", "busy", "", 0],
      [
        "a Send that takes the files before they're stored still retires the message",
        "",
        "sent",
        "put",
        "staged.png",
        0,
      ],
      ["files another tab stored first leave the message to retry from", "", "superseded", "put", "staged.png", 0],
    ] as const)("Put back: %s", async (_label, text, shape, result, files, notKept, savedHere?: string) => {
      const file = (url: string) => [
        { id: "a", kind: "image" as const, mimeType: "image/png", name: "staged.png", size: 6, url },
      ];
      const inMemory = file(`data:image/png;base64,${staged.dataB64}`);
      const attempt = { ...row("row-1", "user_prompt", "go"), promptSeq: 3 };
      session.activity = [
        shape === "landed"
          ? { ...attempt, attachments: file("/api/sessions/s/acp/attachments/a") }
          : {
              ...attempt,
              notSent: true,
              ...(shape === "reloaded" ? { attachmentsNotKept: 2 } : { attachments: inMemory }),
            },
      ];
      session.optimistic = shape === "landed" ? [{ ...attempt, notSent: true, attachments: inMemory }] : [];
      unsentRows.removeLabelledPrompt.mockClear();
      const notes: string[] = [];
      toastBus.handler = { push: () => {}, error: () => {}, info: (m) => void notes.push(m), openLink: () => {} };
      const refuse = vi.spyOn(Storage.prototype, "setItem");
      if (shape === "refused")
        refuse.mockImplementation(() => {
          throw new DOMException("full", "QuotaExceededError");
        });
      const field = typed(text);
      const id = `sess-put-back-${shape}-${text}-${savedHere ?? ""}`;
      if (savedHere) setDraft(id, savedHere);
      const view = mount(id, field);
      await loaded();
      if (shape === "elsewhere") await setDraftAttachments(id, [stored]);
      const releaseSave = hold("saveGate");
      await click(view, "put back");
      // Send's clear queues behind Put back's held write, so a read of storage afterwards finds nothing.
      if (shape === "sent") void setDraftAttachments(id, []);
      if (shape === "superseded") await store.saveElsewhere(id, [stored], [Date.now() + 10_000, "tab"]);
      if (shape === "sent" || shape === "superseded") {
        await flush();
        expect(unsentRows.removeLabelledPrompt).not.toHaveBeenCalled();
      }
      releaseSave();
      expect(view.getByText("put back").dataset.result).toBe(result);
      expect(names(view)).toBe(files);
      await flush();
      // Settle Put back's write and any read of storage after it before checking the message stayed.
      if (shape === "superseded") {
        await getDraftAttachments(id);
        await store.lastRead;
        await flush();
      }
      refuse.mockRestore();
      if (result === "put") expect(field.load).toHaveBeenCalledWith("go");
      else expect(field.load).not.toHaveBeenCalled();
      if (result === "busy" || shape === "refused" || shape === "superseded")
        expect(unsentRows.removeLabelledPrompt).not.toHaveBeenCalled();
      else await vi.waitFor(() => expect(unsentRows.removeLabelledPrompt).toHaveBeenCalledWith("row-1", 3, undefined));
      expect(unsentRows.dismissLabelledPrompt).not.toHaveBeenCalled();
      expect(notes).toEqual(notKept ? [expect.stringContaining(`its ${notKept} attachments`)] : []);
      expect(unsentRows.showSendFailure).not.toHaveBeenCalled();
    });

    it("tells a press that found the box in use when the box is emptied", async () => {
      session.activity = [{ ...row("row-1", "user_prompt", "go"), promptSeq: 3, notSent: true }];
      session.optimistic = [];
      let text = "newer";
      const field = { occupied: () => text !== "", load: vi.fn() };
      const view = mount("sess-put-back-free", field);
      await loaded();
      await click(view, "put back");
      const button = view.getByText("put back");
      expect(button.dataset.result).toBe("busy");
      setDraft("sess-put-back-free", "newer");
      expect(button.dataset.free).toBeUndefined();
      text = "";
      // The box saves its draft 250 ms after typing stops.
      setDraft("sess-put-back-free", "");
      expect(button.dataset.free).toBe("yes");
    });

    it("tells a press that found the stored files loading when they load and none are left", async () => {
      session.activity = [{ ...row("row-1", "user_prompt", "go"), promptSeq: 3, notSent: true }];
      session.optimistic = [];
      await setDraftAttachments("sess-put-back-loading", [stored]);
      const releaseReads = holdReads();
      const view = mount("sess-put-back-loading", typed(""));
      await click(view, "put back");
      const button = view.getByText("put back");
      expect(button.dataset.result).toBe("busy");
      // Another tab sends them meanwhile.
      await setDraftAttachments("sess-put-back-loading", []);
      expect(button.dataset.free).toBeUndefined();
      releaseReads();
      await vi.waitFor(() => expect(button.dataset.free).toBe("yes"));
    });

    it("stays Not sent while a reopened Session's stored files are loading, which stay as stored", async () => {
      session.activity = [];
      await setDraftAttachments("sess-unsent-loading", [stored]);
      const field = typed("");
      const release = answer(unsent("row-1", [staged]));
      const releaseReads = holdReads();
      const view = mount("sess-unsent-loading", field);
      await click(view, "append");
      await release();
      expect(unsentRows.markPromptNotSent).toHaveBeenCalledWith("row-1", "go", [staged], "Refused (400): too long");
      expect(unsentRows.restoreUnsentPrompt).not.toHaveBeenCalled();
      expect(field.load).not.toHaveBeenCalled();
      releaseReads();
      await vi.waitFor(() => expect(names(view)).toBe("stored.png"));
      expect(await getDraftAttachments("sess-unsent-loading")).toEqual([stored]);
    });

    it.each([
      ["text typed", "newer", false, null],
      ["a file staged", "", true, null],
      ["text another tab saved", "", false, "theirs"],
    ])("stays in the transcript labelled Not sent, with why, over %s meanwhile", async (_label, text, stage, saved) => {
      session.activity = [];
      const field = typed(text);
      const release = answer(unsent("row-1"));
      const view = mount("sess-unsent-typed", field);
      await loaded();
      await click(view, "append");
      if (stage) await click(view, "stage");
      if (saved) window.localStorage.setItem("acp:draft:sess-unsent-typed", saved);
      await release();
      expect(unsentRows.markPromptNotSent).toHaveBeenCalledWith("row-1", "go", undefined, "Refused (400): too long");
      expect(unsentRows.showSendFailure).not.toHaveBeenCalled();
      expect(unsentRows.restoreUnsentPrompt).not.toHaveBeenCalled();
      expect(field.load).not.toHaveBeenCalled();
      expect(window.localStorage.getItem("acp:draft:sess-unsent-typed")).toBe(saved);
    });

    it.each([
      ["once the user has switched to another Session", true],
      ["with no composer mounted", false],
    ])("stays Not sent %s, and writes no stored draft or files", async (_label, switchTo) => {
      session.activity = [];
      const release = answer(unsent("row-x", [staged]));
      const x = mount("sess-x", typed(""));
      await flush();
      await click(x, "append");
      x.unmount();
      const other = typed("");
      if (switchTo) mount("sess-y", other);
      await flush();
      const saves = store.saves;
      await release();
      await flush();
      expect(unsentRows.markPromptNotSent).toHaveBeenCalledWith("row-x", "go", [staged], "Refused (400): too long");
      expect(unsentRows.restoreUnsentPrompt).not.toHaveBeenCalled();
      expect(other.load).not.toHaveBeenCalled();
      expect(window.localStorage.getItem("acp:draft:sess-x")).toBeNull();
      expect(window.localStorage.getItem("acp:draft:sess-y")).toBeNull();
      expect(store.saves).toBe(saves);
    });

    it.each([
      ["goes back to the composer of the Session reopened while it was out, with its attachments", false],
      ["stays Not sent in a reopened Session while another tab's save is pending, which still lands", true],
    ])("%s", async (_label, savePending) => {
      session.activity = [];
      const id = `sess-reopened-${savePending}`;
      const markerKey = `acp:draft-attachments-v2:${id}`;
      await setDraftAttachments(id, [staged]);
      const release = answer(unsent("row-r", [staged]));
      const first = mount(id);
      await vi.waitFor(() => expect(names(first)).toBe("staged.png"));
      await click(first, "append");
      await vi.waitFor(() => expect(window.localStorage.getItem(markerKey)).toMatch(/^C:/));
      first.unmount();
      const theirs = nextRevision();
      if (savePending) window.localStorage.setItem(markerKey, `S:${theirs[0]}:${theirs[1]}`);
      const field = typed("");
      store.reads = 0;
      const reopened = mount(id, field);
      await loaded();
      await release();
      if (savePending) {
        expect(unsentRows.markPromptNotSent).toHaveBeenCalledWith("row-r", "go", [staged], "Refused (400): too long");
        expect(field.load).not.toHaveBeenCalled();
        expect(await store.saveElsewhere(id, [stored], theirs)).toBe(true);
        expect(await getDraftAttachments(id)).toEqual([stored]);
        return;
      }
      expect(field.load).toHaveBeenCalledWith("go");
      expect(names(reopened)).toBe("staged.png");
      expect(unsentRows.restoreUnsentPrompt).toHaveBeenCalledWith("row-r", "Could not send prompt (400). too long");
      expect(unsentRows.markPromptNotSent).not.toHaveBeenCalled();
    });

    const reload = async (id: string) => {
      vi.resetModules();
      return (await import("../../../lib/acpDrafts")).getDraftAttachments(id);
    };

    it("goes back in the box when refused before its files are cleared, and a reload keeps them", async () => {
      session.activity = [];
      const id = "sess-refused-early";
      await setDraftAttachments(id, [staged]);
      const refuse = answer(unsent("row-1", [staged]));
      const field = typed("");
      const view = mount(id, field);
      await vi.waitFor(() => expect(names(view)).toBe("staged.png"));
      const releaseClear = hold("clearGate");
      await click(view, "append");
      await refuse();
      releaseClear();
      await vi.waitFor(() => expect(field.load).toHaveBeenCalledWith("go"));
      expect(unsentRows.markPromptNotSent).not.toHaveBeenCalled();
      await getDraftAttachments(id);
      view.unmount();
      expect(await reload(id)).toEqual([staged]);
    });

    it("leaves another tab's pending save to land when the send's marker overwrote that tab's", async () => {
      session.activity = [];
      const id = "sess-marker-gap";
      const markerKey = `acp:draft-attachments-v2:${id}`;
      await setDraftAttachments(id, [staged]);
      const refuse = answer(unsent("row-1", [staged]));
      const view = mount(id, typed(""));
      await vi.waitFor(() => expect(names(view)).toBe("staged.png"));
      const setItem = Storage.prototype.setItem;
      let theirs: ReturnType<typeof nextRevision> | undefined;
      const writes = vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key, value) {
        // The other tab's marker lands after this one's read, just before its write.
        if (!theirs && key === markerKey && value.startsWith("C:")) {
          theirs = nextRevision();
          setItem.call(this, key, `S:${theirs[0]}:other-tab`);
        }
        setItem.call(this, key, value);
      });
      await click(view, "append");
      await vi.waitFor(() => expect(window.localStorage.getItem(markerKey)).toMatch(/^C:/));
      writes.mockRestore();
      const saves = store.saves;
      await refuse();
      await vi.waitFor(() => expect(store.saves).toBe(saves + 1));
      await getDraftAttachments(id);
      view.unmount();
      expect(await store.saveElsewhere(id, [stored], [theirs![0], "other-tab"])).toBe(true);
      expect(await reload(id)).toEqual([stored]);
    });

    it("with no row (archived, or a failed wake) gets a Not sent row over newer text, with its attachments", async () => {
      session.activity = [];
      const field = typed("newer");
      const release = answer(unsent(null, [staged]));
      const view = mount("sess-unsent-norow", field);
      await loaded();
      await click(view, "append");
      await release();
      expect(field.load).not.toHaveBeenCalled();
      expect(unsentRows.keepNotSent).toHaveBeenCalledWith("go", [staged], "Refused (400): too long");
      expect(unsentRows.showSendFailure).not.toHaveBeenCalled();
      expect(unsentRows.markPromptNotSent).not.toHaveBeenCalled();
      expect(unsentRows.restoreUnsentPrompt).not.toHaveBeenCalled();
    });

    it.each([
      ["an accepted send", { kind: "accepted", promptId: "row-1", queued: false }, "go"],
      ["a send edited while it waited", { kind: "accepted", promptId: "row-1", queued: false, edited: "stop" }, "stop"],
      ["a refused send whose text the queue keeps", { kind: "refused", message: "Couldn't queue your message" }, null],
      ["a send that may have reached the Daemon", { kind: "uncertain", rowId: "row-1", message: null }, null],
    ])("leaves %s alone", async (_label, outcome, accepted) => {
      session.activity = [];
      const field = typed("");
      const release = answer(outcome);
      const view = mount("sess-kept", field);
      await loaded();
      await click(view, "append");
      await release();
      expect(field.settle).toHaveBeenCalledExactlyOnceWith(accepted);
      expect(field.load).not.toHaveBeenCalled();
      expect(unsentRows.restoreUnsentPrompt).not.toHaveBeenCalled();
      expect(unsentRows.markPromptNotSent).not.toHaveBeenCalled();
    });
  });

  describe("a sent prompt from its menu", () => {
    const sent = (...urls: string[]) => [
      {
        ...row("row-1", "user_prompt", "go"),
        attachments: urls.map((url, i) => {
          return { id: `a${i}`, kind: "image" as const, mimeType: "image/png", name: `f${i}.png`, size: 3, url };
        }),
      },
    ];
    const notes = { info: [] as string[], error: [] as string[] };
    let reads: (() => void)[] = [];
    const serve = (...urls: string[]) => {
      reads = [];
      loads.length = 0;
      places.made.length = 0;
      places.reserve.mockClear();
      session.caps = null;
      session.activity = sent(...urls);
      session.optimistic = [];
      notes.info = [];
      notes.error = [];
      toastBus.handler = {
        push: () => {},
        error: (m) => void notes.error.push(m),
        info: (m) => void notes.info.push(m),
        openLink: () => {},
      };
      // jsdom's FileReader reads only jsdom's Blob, not the one a Node Response gives.
      vi.stubGlobal("fetch", async (url: string) => {
        if (url.includes("slow")) await new Promise<void>((done) => reads.push(done));
        return { ok: !url.includes("gone"), blob: async () => new Blob(["png"]) };
      });
    };
    beforeEach(() => {
      sendPrompt.mockClear();
    });
    afterEach(() => vi.unstubAllGlobals());

    const noImages = { image: false, audio: false, embeddedContext: true, steering: false };
    it.each([
      ["an empty message box takes its text and files, sending nothing", "", "put", "f0.png", 0, null],
      ["a message box in use is left as it was", "newer", "busy", "", 0, null],
      ["a file that can't be reloaded stays behind, and a toast says so", "", "put", "f0.png", 1, null],
      ["a file the agent no longer takes stays behind, and a toast says so", "", "put", "", 0, noImages],
    ] as const)("Edit and send again: %s", async (_label, text, result, files, missing, caps) => {
      serve("/api/a", ...(missing ? ["/api/gone"] : []));
      session.caps = caps;
      const field = { occupied: () => text !== "", load: vi.fn() };
      const view = mount(`sess-edit-${result}-${missing}`, field);
      await restored();
      await click(view, "edit");
      expect(view.getByText("edit").dataset.result).toBe(result);
      // The box fills once the files are read, even when none of them is staged.
      await vi.waitFor(() => {
        expect(names(view)).toBe(files);
        if (result === "put") expect(field.load).toHaveBeenCalledWith("go", true);
      });
      if (result === "busy") expect(field.load).not.toHaveBeenCalled();
      const left = missing || (caps && result === "put");
      expect(notes.info).toEqual(left ? [expect.stringContaining("without one attachment")] : []);
      expect(sendPrompt).not.toHaveBeenCalled();
    });

    it("Edit and send again fills the box once its files are read, and only for the latest Edit", async () => {
      serve("/api/slow");
      const field = { occupied: () => false, load: vi.fn() };
      const view = mount("sess-edit-slow", field);
      await restored();
      await click(view, "edit");
      await click(view, "edit");
      await vi.waitFor(() => expect(reads).toHaveLength(2));
      // Nothing to send yet: the text waits for its file.
      expect(field.load).not.toHaveBeenCalled();
      for (const done of reads) done();
      await vi.waitFor(() => expect(names(view)).toBe("f0.png"));
      expect(field.load).toHaveBeenCalledTimes(1);
      // The first Edit gave way, rather than filling the box and turning the second away.
      expect(notes.info).toEqual([]);
    });

    it.each([
      ["a send from the idle composer", "append", "go", []],
      ["any other send (voice, /compact, a busy composer)", "send", "go", []],
      ["Send again", "resend", "go", [expect.objectContaining({ name: "f0.png" })]],
    ] as const)("%s cancels an Edit still reading its files, and says so once", async (_n, send, text, files) => {
      serve("/api/slow");
      const field = { occupied: () => false, load: vi.fn() };
      const view = mount(`sess-edit-sent-${send}`, field);
      await restored();
      await click(view, "edit");
      await vi.waitFor(() => expect(reads).toHaveLength(1));
      await click(view, send);
      for (const done of reads) done();
      await vi.waitFor(() => expect(sendPrompt.mock.calls.at(-1)?.slice(0, 2)).toEqual([text, files]));
      // Every file read has finished, and with it the Edit's own.
      await act(() => Promise.all(loads));
      await flush();
      expect(field.load).not.toHaveBeenCalled();
      expect(names(view)).toBe("");
      expect(notes.info).toEqual([expect.stringContaining("used meanwhile")]);
    });

    it.each([
      ["sends in the place it took at the click, once its files are read", "/api/slow", false],
      ["gives its place up and isn't sent when a file can't be reloaded", "/api/slow-gone", false],
      ["says it wasn't resent when its time runs out, and a late read sends nothing", "/api/slow", true],
    ] as const)("Send again %s", async (_label, url, expires) => {
      serve(url);
      const id = `sess-resend-place-${url.slice(5)}-${expires}`;
      const view = mount(id);
      await restored();
      await click(view, "resend");
      // The place is taken before its file is read.
      expect(places.reserve).toHaveBeenCalledWith(id, "row-1", WRITE_RECEIPT_DEADLINE_MS, expect.any(Function));
      expect(reads).toHaveLength(1);
      const [place] = places.made;
      if (expires) act(() => place!.expire());
      expect(notes.error).toEqual(expires ? [expect.stringContaining("was not resent")] : []);
      reads[0]();
      await act(() => Promise.all(loads));
      await flush();
      if (url === "/api/slow" && !expires) {
        expect(sendPrompt).toHaveBeenCalledWith("go", [expect.objectContaining({ name: "f0.png" })], place);
        expect(place!.release).not.toHaveBeenCalled();
      } else {
        expect(sendPrompt).not.toHaveBeenCalled();
        expect(place!.release).toHaveBeenCalledTimes(expires ? 0 : 1);
        expect(notes.error).toEqual([expect.stringContaining("was not resent")]);
      }
    });

    it.each([
      ["sends its text and every file", "/api/b", ["f0.png", "f1.png"]],
      ["refuses when a file can't be reloaded, as Retry does", "/api/gone", null],
    ] as const)("Send again %s", async (_label, second, sentFiles) => {
      serve("/api/a", second);
      const view = mount(`sess-resend-${second}`);
      await restored();
      await click(view, "resend");
      if (sentFiles) {
        const files = sentFiles.map((name) => expect.objectContaining({ name }));
        await vi.waitFor(() => expect(sendPrompt).toHaveBeenCalledWith("go", files, places.made[0]));
      } else {
        await vi.waitFor(() => expect(notes.error).toEqual([expect.stringContaining("was not resent")]));
        expect(sendPrompt).not.toHaveBeenCalled();
      }
    });
  });
});

describe("withOptimisticRows", () => {
  const sent = (id: string, afterId: string | null | undefined, label?: "notSent" | "unconfirmed"): ActivityRow => ({
    ...row(id, "user_prompt", id),
    afterId,
    ...(label && { [label]: true }),
  });
  const ids = (rows: ActivityRow[]) => rows.map((r) => r.id);
  const history = [row("hi", "user_prompt", "hi"), row("hi-reply", "message", "hello")];

  it("shows a refused message's landed server row once, labelled Not sent", () => {
    const refused = { ...sent("hi", "hi", "notSent"), sendFailure: "Refused (403)" };
    const out = withOptimisticRows(history, history, [refused]);
    expect(out).toHaveLength(2);
    expect(out[0]).toMatchObject({ id: "hi", notSent: true, sendFailure: "Refused (403)" });
  });

  it("keeps a refused message where it was sent, above a later message and its reply", () => {
    const activity = [...history, row("second", "user_prompt", "second"), row("second-reply", "message", "ok")];
    expect(ids(withOptimisticRows(activity, activity, [sent("first", "hi-reply", "notSent")]))).toEqual([
      "hi",
      "hi-reply",
      "first",
      "second",
      "second-reply",
    ]);
  });

  it("hides only the label of the dismissed attempt", () => {
    const rows = [
      { ...row("a", "user_prompt", "a"), promptSeq: 1, notSent: true as const },
      { ...row("b", "user_prompt", "b"), promptSeq: 2, outcomeUnknown: true as const },
      { ...row("c", "user_prompt", "c"), promptSeq: 3, notSent: true as const },
    ];
    const labels = (dismissed: string[]) =>
      withoutDismissedLabels(rows, dismissed).map((r) => !!(r.notSent || r.outcomeUnknown));
    expect(labels([])).toEqual([true, true, true]);
    expect(labels(["a@1", "b@2"])).toEqual([false, false, true]);
    // The agent still never got `a`.
    expect(withoutDismissedLabels(rows, ["a@1", "b@2"]).map((r) => !!r.neverSent)).toEqual([true, false, false]);
    // `c` failed again after its dismissed attempt.
    expect(labels(["c@1"])).toEqual([true, true, true]);
    expect(withoutPutBack(rows, ["a@1", "a@1:put-back"]).map((r) => r.id)).toEqual(["b", "c"]);
  });

  it.each([
    [
      "a message still awaiting its answer goes last",
      [sent("new", "hi", undefined)],
      history,
      ["hi", "hi-reply", "new"],
    ],
    [
      "two marked on one row keep their send order",
      [sent("x", "hi", "unconfirmed"), sent("y", "hi", "notSent")],
      history,
      ["hi", "x", "y", "hi-reply"],
    ],
    ["one sent into an empty transcript goes first", [sent("x", null, "notSent")], history, ["x", "hi", "hi-reply"]],
    [
      "one after a row this window doesn't show is hidden",
      [sent("x", "hi", "notSent")],
      history.slice(1),
      ["hi-reply"],
    ],
    [
      "one whose row has gone goes last once all history is loaded",
      [sent("x", "gone", "notSent")],
      history,
      ["hi", "hi-reply", "x"],
    ],
    [
      "one whose row isn't loaded is hidden while older history can still load",
      [sent("x", "gone", "unconfirmed")],
      history,
      ["hi", "hi-reply"],
      true,
    ],
    [
      "one sent before any history loaded goes last",
      [sent("x", undefined, "unconfirmed")],
      history,
      ["hi", "hi-reply", "x"],
      true,
    ],
  ])("%s", (_label, optimistic, windowed, want, olderUnloaded = false) => {
    expect(ids(withOptimisticRows(history, windowed, optimistic, olderUnloaded))).toEqual(want);
  });
});
