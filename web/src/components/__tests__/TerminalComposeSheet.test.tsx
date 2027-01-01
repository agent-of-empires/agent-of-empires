// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { TerminalComposeSheet } from "../TerminalComposeSheet";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import { closeModals } from "../../hooks/useFocusTrap";
import { usePhoneAppLinks } from "../../lib/phoneApp";
import { startRecorder, type Recorder } from "../../lib/speechRecorder";
import type { SpeechText } from "../../lib/api";
import { composeDraftKey, getComposeDraft, setComposeDraft, shellComposeDrafts } from "../../lib/terminalComposeDrafts";
import type { ComposeDrafts } from "../../lib/composeDrafts";
import { agentComposeDrafts, clearSentDraft, getDraft, loadDraft, setDraft } from "../../lib/acpDrafts";

vi.mock("../../lib/speechRecorder");
// jsdom draws nothing and complains about it.
HTMLCanvasElement.prototype.getContext = () => null;

afterEach(() => {
  vi.restoreAllMocks();
  cleanup();
  window.localStorage.clear();
  toastBus.handler = null;
});

const MINIMIZE = "Minimize. Your draft is kept";

/** A second sheet with `labelled` false stands for another tab, so `screen` queries find the first. */
function renderSheet(draft: string | ComposeDrafts, delivered = true, labelled = true) {
  const drafts = typeof draft === "string" ? shellComposeDrafts(draft) : draft;
  const onSubmit = vi.fn<(text: string) => boolean>(() => delivered);
  const onClose = vi.fn<(refocusTerminal: boolean) => void>();
  const sheet = (secretPrompt: boolean, active = true) => (
    <TerminalComposeSheet
      active={active}
      readOnly={false}
      secretPrompt={secretPrompt}
      drafts={drafts}
      title="api"
      bottomInset={0}
      onSubmit={onSubmit}
      notSentReason="Not sent: terminal not connected."
      canSend={false}
      onClose={onClose}
    />
  );
  const utils = render(sheet(false));
  const text = labelled
    ? screen.getByLabelText<HTMLTextAreaElement>("Message")
    : screen.getAllByLabelText<HTMLTextAreaElement>("Message")[1]!;
  const type = (value: string) => fireEvent.input(text, { target: { value } });
  const passwordPrompt = () => utils.rerender(sheet(true));
  const hide = () => utils.rerender(sheet(false, false));
  return { ...utils, onSubmit, onClose, text, type, passwordPrompt, hide };
}

describe("TerminalComposeSheet", () => {
  it("Send pastes the draft with Enter, drops the keyboard, then clears it", () => {
    const first = renderSheet("deliver");
    expect(document.activeElement).toBe(first.text);
    expect(screen.getByRole("button", { name: "Send" })).toHaveProperty("disabled", true);

    first.type("fix the\nbug");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(first.onSubmit.mock.calls).toEqual([["fix the\nbug"]]);
    expect(first.onClose).toHaveBeenCalledWith(false);
    expect(document.activeElement === first.text).toBe(false);
    first.unmount();

    expect(renderSheet("deliver").text.value).toBe("");
  });

  it("a held Cmd+Enter sends the draft once, also when that send was refused", () => {
    const { onSubmit, text, type } = renderSheet("held", false);
    type("fix the bug");
    for (const repeat of [false, true, true]) fireEvent.keyDown(text, { key: "Enter", metaKey: true, repeat });
    expect(onSubmit).toHaveBeenCalledOnce();
  });

  it("keeps the draft per terminal and drops the keyboard across minimize, a swipe down, backdrop, and Escape", () => {
    const sheet = renderSheet("keep-a");
    const typingAtClose: boolean[] = [];
    sheet.onClose.mockImplementation(() => {
      typingAtClose.push(document.activeElement === sheet.text);
      sheet.text.focus();
    });
    expect(screen.getByRole("dialog", { name: "Compose a message to api" })).toBeTruthy();
    sheet.type("half written");
    for (const name of [MINIMIZE, "Discard draft"]) {
      expect(fireEvent.mouseDown(screen.getByRole("button", { name })), `${name} keeps focus mid-tap`).toBe(false);
    }
    fireEvent.click(screen.getByRole("button", { name: MINIMIZE }));
    const header = screen.getByRole("button", { name: MINIMIZE }).closest(".touch-none")!;
    const swipe = (dy: number) => {
      fireEvent.touchStart(header, { touches: [{ clientY: 100 }] });
      fireEvent.touchEnd(header, { changedTouches: [{ clientY: 100 + dy }] });
    };
    swipe(30);
    expect(sheet.onClose, "a short drag springs back").toHaveBeenCalledTimes(1);
    swipe(120);
    fireEvent.click(document.querySelector("[data-compose-backdrop]")!);
    fireEvent.keyDown(sheet.text, { key: "Escape" });
    expect(sheet.onClose.mock.calls).toEqual([[false], [false], [false], [false]]);
    expect(typingAtClose).toEqual([false, false, false, false]);
    expect(sheet.onSubmit).not.toHaveBeenCalled();
    sheet.unmount();

    expect(renderSheet("keep-a").text.value).toBe("half written");
    cleanup();
    expect(renderSheet("keep-b").text.value).toBe("");
  });

  it("the agent terminal's Compose shares the Structured view's draft, and a paired shell keeps its own", () => {
    let undo: (() => boolean | void) | undefined;
    const infoAction = vi.fn((_message: string, _label: string, onAction: () => boolean | void) => {
      undo = onAction;
      return () => {};
    });
    toastBus.handler = { infoAction } as unknown as ToastApi;
    setDraft("s1", "typed in Structured");
    const agent = agentComposeDrafts("s1");
    const sheet = renderSheet(agent);
    expect(sheet.text.value).toBe("typed in Structured");
    sheet.type("typed in Structured, then Compose");
    expect(loadDraft("s1"), "what the Structured view opens with").toBe("typed in Structured, then Compose");
    sheet.unmount();
    expect(renderSheet(composeDraftKey("s1", "paired", 0)).text.value, "a paired shell").toBe("");
    cleanup();

    renderSheet(agent);
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    expect(getDraft("s1"), "discarded").toBe("");
    undo!();
    expect(getDraft("s1"), "Undo").toBe("typed in Structured, then Compose");
    cleanup();
    renderSheet(agent);
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    cleanup();
    // The Structured view types and sends meanwhile.
    setDraft("s1", "sent from Structured");
    clearSentDraft("s1");
    undo!();
    expect(getDraft("s1"), "an Undo after a Structured write").toBe("");
    setDraft("s1", "typed in Structured, then Compose");

    renderSheet(agent);
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(getDraft("s1"), "sent").toBe("");
  });

  it("discards the draft from the bin, and Undo brings back the exact text with the caret at the end", () => {
    let undo: (() => boolean | void) | undefined;
    const infoAction = vi.fn((_message: string, _label: string, onAction: () => boolean | void) => {
      undo = onAction;
      return () => {};
    });
    toastBus.handler = { infoAction } as unknown as ToastApi;
    const sheet = renderSheet("discard");
    expect(screen.getByRole("button", { name: "Discard draft" })).toHaveProperty("disabled", true);
    const draft = "first line\n  second line  ";
    sheet.type(draft);
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    expect(sheet.onClose).toHaveBeenCalledWith(false);
    expect(infoAction).toHaveBeenCalledWith("Draft discarded", "Undo", expect.any(Function));
    sheet.unmount();
    expect(getComposeDraft("discard"), "discarded").toBe("");

    undo!();
    const back = renderSheet("discard");
    expect(back.text.value).toBe(draft);
    expect([back.text.selectionStart, back.text.selectionEnd]).toEqual([draft.length, draft.length]);
  });

  it("drops a discard's Undo, toast and all, once the draft is written or Compose opens again, so it never replaces a newer draft", () => {
    const undos: Array<() => boolean | void> = [];
    const dismissed: Array<ReturnType<typeof vi.fn>> = [];
    const infoAction = vi.fn((_message: string, _label: string, onAction: () => boolean | void) => {
      undos.push(onAction);
      const dismiss = vi.fn();
      dismissed.push(dismiss);
      return dismiss;
    });
    toastBus.handler = { infoAction } as unknown as ToastApi;
    const first = renderSheet("stale-undo");
    first.type("draft A");
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    first.unmount();
    expect(dismissed[0], "still on offer").not.toHaveBeenCalled();

    const second = renderSheet("stale-undo");
    expect(dismissed[0], "reopening dismisses the toast").toHaveBeenCalled();
    second.type("draft B");
    fireEvent.click(screen.getByRole("button", { name: MINIMIZE }));
    second.unmount();
    undos[0]!();
    expect(getComposeDraft("stale-undo"), "newer draft kept").toBe("draft B");

    const third = renderSheet("stale-undo");
    fireEvent.click(screen.getByRole("button", { name: "Discard draft" }));
    third.unmount();
    setComposeDraft("stale-undo", "typed in another way");
    expect(dismissed[1], "a write dismisses the toast").toHaveBeenCalled();
    setComposeDraft("stale-undo", "");
    undos[1]!();
    expect(getComposeDraft("stale-undo"), "written since, though empty again").toBe("");
  });

  it.each(["Send", "Discard draft"])(
    "%s from a sheet left open in another tab keeps the newer draft that tab saved",
    (action) => {
      toastBus.handler = { infoAction: vi.fn(() => () => {}) } as unknown as ToastApi;
      setComposeDraft("two-tabs", "older");
      const sheet = renderSheet("two-tabs");
      expect(sheet.text.value).toBe("older");
      // The other tab edits and minimizes: only storage changes here.
      window.localStorage.setItem("two-tabs", "newer");
      window.dispatchEvent(new StorageEvent("storage", { key: "two-tabs", newValue: "newer" }));

      fireEvent.click(screen.getByRole("button", { name: action }));
      expect(sheet.onClose).toHaveBeenCalled();
      expect(getComposeDraft("two-tabs")).toBe("newer");
      // An Undo would write the older text back over the newer draft.
      expect(toastBus.handler!.infoAction, "no Undo offered").not.toHaveBeenCalled();
    },
  );

  it("stays open with the draft and says why when the pane cannot take the paste, until the next edit", () => {
    const sheet = renderSheet("undelivered", false);
    sheet.type("still here");
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(sheet.onSubmit).toHaveBeenCalledWith("still here");
    expect(sheet.onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toBe("Not sent: terminal not connected.");
    sheet.type("still here!");
    expect(screen.queryByRole("alert")).toBeNull();
    sheet.type("still here");
    sheet.unmount();
    expect(renderSheet("undelivered").text.value).toBe("still here");
  });

  it("a failed final text keeps the draft, holds Send back meanwhile, and Try again puts the text in its place", async () => {
    const results = [
      { ok: false as const, code: "speech_unreachable", message: "The speech server does not answer." },
      { ok: true as const, text: "fix the worktree" },
    ];
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => async () => results.shift()!, cancel: () => {} };
    });
    const { text, type, onSubmit, unmount } = renderSheet("dictated");
    const send = () => screen.queryByRole<HTMLButtonElement>("button", { name: "Send" });

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const stop = await screen.findByRole("button", { name: "Stop dictating" });
    // An edit dictation takes back never reached the draft, so it can't make the draft look like another tab's.
    type("fix the work treex");
    fireEvent.click(stop);
    expect(send()).toBeNull();
    fireEvent.keyDown(text, { key: "Enter", metaKey: true });
    expect(onSubmit).not.toHaveBeenCalled();

    expect((await screen.findByRole("alert")).textContent).toContain("The speech server does not answer.");
    expect(text.value).toBe("fix the work tree");
    expect(screen.queryByText("Draft kept until you reload")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await vi.waitFor(() => expect(text.value).toBe("fix the worktree"));
    expect(send()!.disabled).toBe(false);
    unmount();
    expect(getComposeDraft("dictated")).toBe("fix the worktree");
  });

  it("the arrow sends the final text once it is in and closes, and a refused send keeps it", async () => {
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => async () => ({ ok: true, text: "fix the worktree" }), cancel: () => {} };
    });
    for (const taken of [false, true]) {
      const { text, onSubmit, onClose, unmount } = renderSheet(`arrow-${taken}`, taken);
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop and send" }));
      expect(onSubmit).not.toHaveBeenCalled();
      await vi.waitFor(() => expect(onSubmit).toHaveBeenCalledExactlyOnceWith("fix the worktree"));
      expect(onClose.mock.calls).toEqual(taken ? [[false]] : []);
      expect(text.value).toBe("fix the worktree");
      unmount();
    }
  });

  it("tells the Daemon what was fixed once a message is sent, and only where fixes are noticed", async () => {
    const sent: string[] = [];
    let suggestions: object | null = { on: true, waiting: 0, phrases: ["pull request"] };
    vi.spyOn(window, "fetch").mockImplementation(async (url, init) => {
      if (init?.method === "POST") sent.push(`${url as string} ${init.body as string}`);
      return Response.json({ connection: { provider: "own", live_drafts: true }, suggestions });
    });
    vi.mocked(startRecorder).mockImplementation(async ({ policy }, { onDraft }) => {
      await policy();
      onDraft("open a pool");
      return { levels: [], stop: () => async () => ({ ok: true, text: "open a pool request" }), cancel: () => {} };
    });
    const round = async (draftKey: string, taken: boolean, emptied = false) => {
      const { text, type, unmount } = renderSheet(draftKey, taken);
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
      await vi.waitFor(() => expect(text.value).toBe("open a pool request"));
      if (emptied) type("");
      type("open a pull request for my secret plan");
      fireEvent.click(await screen.findByRole("button", { name: "Send" }));
      unmount();
    };
    await round("refused", false);
    expect(sent).toEqual([]);
    await round("taken", true);
    const fixes = [{ heard: "pool request", wanted: "pull request" }];
    expect(sent).toEqual([`/api/speech/suggestions ${JSON.stringify({ fixes })}`]);
    await round("emptied", true, true);
    suggestions = null;
    await round("cloud", true);
    expect(sent).toHaveLength(1);
  });

  it.each(["elsewhere", "in the form"])("speech set up %s counts over an answer from before it", async (where) => {
    const reads: ((connection: object | null) => Promise<void>)[] = [];
    vi.spyOn(window, "fetch").mockImplementation(async (_url, init) => {
      if (init?.method === "PUT") return Response.json({ connection: { provider: "own" }, seconds: 1 });
      const answer = Promise.withResolvers<Response>();
      reads.push((connection) =>
        act(async () => answer.resolve(Response.json({ connection, local_server: null, cloud_providers: [] }))),
      );
      return answer.promise;
    });
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => null, cancel: () => {} });
    renderSheet(`set up ${where}`);
    const comeBack = () => act(async () => window.dispatchEvent(new Event("focus")));
    const dictate = () => fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await reads[0]!(null);
    await comeBack();
    await comeBack();
    expect(reads).toHaveLength(3);

    dictate();
    await screen.findByRole("dialog", { name: "Set up dictation" });
    if (where === "elsewhere") await reads[2]!({ provider: "own" });
    else {
      await vi.waitFor(() => expect(reads).toHaveLength(4));
      await reads[3]!(null);
      fireEvent.click(screen.getByRole("button", { name: /My own server/ }));
      fireEvent.change(screen.getByLabelText("Address"), { target: { value: "desk" } });
      fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    }
    await vi.waitFor(() => expect(screen.queryByRole("dialog", { name: "Set up dictation" })).toBeNull());

    await reads[1]!(null);
    dictate();
    await screen.findByRole("button", { name: "Stop dictating" });
  });

  it("says so when another Session hides the sheet between the arrow and the final text", async () => {
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    const final = Promise.withResolvers<SpeechText>();
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => () => final.promise, cancel: () => {} };
    });
    const { text, onSubmit, hide } = renderSheet("arrow-hidden");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop and send" }));
    hide();
    await act(async () => final.resolve({ ok: true, text: "fix the worktree" }));
    expect(error).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("not sent"));
    expect(onSubmit).not.toHaveBeenCalled();
    expect(text.value).toBe("fix the work tree");
  });

  it("after an edit around the draft Try again replaces only the draft, and an edit of the draft takes it away", async () => {
    const results = [
      { ok: false as const, code: "speech_unreachable", message: "No answer." },
      { ok: false as const, code: "speech_unreachable", message: "No answer." },
      { ok: true as const, text: "fix the worktree" },
      { ok: false as const, code: "speech_unreachable", message: "No answer." },
    ];
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => async () => results.shift()!, cancel: () => {} };
    });
    const { text, type } = renderSheet("edited");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    type("typed while it works");
    expect(text.value).toBe("fix the work tree");

    await screen.findByRole("button", { name: "Try again" });
    type("fix the work tree, then rebase");
    type("Please fix the work tree, then rebase");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await vi.waitFor(() => expect(text.value).toBe("Please fix the worktree, then rebase"));

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    await screen.findByRole("button", { name: "Try again" });
    type(text.value.replace("work tree", "tree"));
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("Cancel during Try again keeps what was typed after the failure", async () => {
    const finals: Promise<SpeechText>[] = [
      Promise.resolve({ ok: false, code: null, message: "No answer." }),
      new Promise(() => {}),
    ];
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => () => finals.shift()!, cancel: () => {} };
    });
    const { text, type } = renderSheet("retried");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    await screen.findByRole("button", { name: "Try again" });
    type("Please fix the work tree");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel dictation" }));
    expect(text.value).toBe("Please fix the work tree");
    expect(getComposeDraft("retried")).toBe("Please fix the work tree");
  });

  it.each([
    ["heard", { ok: true, text: "run clippy" }, "Please run clippy"],
    ["finishing", { ok: true, text: "run clippy" }, "Please run clippy"],
    ["failed", { ok: false, code: "speech_changed", message: "No answer." }, "Please run"],
    ["cancelled", "Cancel dictation", "Please"],
    ["minimized", MINIMIZE, "Please run"],
    ["refused", { ok: true, text: "run clippy" }, "Please run clippy"],
    ["beside another", { ok: true, text: "run clippy" }, "Please run clippy"],
    ["beside another, failed", { ok: false, code: null, message: "No answer." }, "Please run"],
  ] as const)("a tapped notification waits for the dictation to end: %s", async (key, end, draft) => {
    const other = key.startsWith("beside") ? Promise.withResolvers<SpeechText>() : null;
    if (other) {
      const first = renderSheet("other");
      first.onClose.mockImplementation(first.unmount);
      const opened = { levels: [], stop: () => () => other.promise, cancel: () => {} };
      vi.mocked(startRecorder).mockResolvedValueOnce(opened);
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    }
    const final = Promise.withResolvers<SpeechText>();
    const transcribe = vi.fn(() => final.promise);
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("run");
      return { levels: [], stop: () => transcribe, cancel: () => {} };
    });
    const { onClose, type, unmount } = renderSheet(key, key !== "refused", !other);
    onClose.mockImplementation(unmount);
    const went = vi.fn(() => expect(closeModals()).toBe(true));
    renderHook(() => usePhoneAppLinks(went));
    const tap = async () => {
      const detail = `${window.location.origin}/session/s-2`;
      window.dispatchEvent(new CustomEvent("aoe-app-open", { cancelable: true, detail }));
      await act(() => new Promise((done) => setTimeout(done)));
    };
    type("Please");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const stop = await screen.findByRole("button", { name: "Stop dictating" });
    if (key === "finishing") fireEvent.click(stop);
    if (key === "refused") fireEvent.click(screen.getByRole("button", { name: "Stop and send" }));
    await tap();
    const failed = key.endsWith("failed");
    const otherEnds = async () => {
      other?.resolve({ ok: true, text: "and push" });
      if (other) await vi.waitFor(() => expect(getComposeDraft("other")).toBe("and push"));
      await act(() => new Promise((done) => setTimeout(done)));
    };
    if (!failed) await otherEnds();
    expect(went).not.toHaveBeenCalled();

    if (typeof end === "string") fireEvent.click(screen.getByRole("button", { name: end }));
    else final.resolve(end);
    if (failed || key === "refused") {
      await (failed ? screen.findByRole("button", { name: "Try again" }) : screen.findByText(/^Not sent/));
      await otherEnds();
      expect(went, "it stays, until the next tap").not.toHaveBeenCalled();
      await tap();
    }
    await vi.waitFor(() => expect(went).toHaveBeenCalledOnce());
    expect(onClose).toHaveBeenCalledOnce();
    expect(getComposeDraft(key)).toBe(draft);
    expect(transcribe, "nothing is sent again by itself").toHaveBeenCalledOnce();
  });

  it("hides the microphone where the Daemon refuses speech", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 403 }));
    renderSheet("refused");
    await vi.waitFor(() => expect(screen.queryByRole("button", { name: "Dictate" })).toBeNull());
    expect(screen.getByRole("button", { name: "Send" })).toBeTruthy();
  });

  it("Cancel stops a recording also while its final text comes, and a password prompt ends one with Try again and hides the microphone", async () => {
    const cancel = vi.fn();
    const finals: Promise<SpeechText>[] = [
      new Promise(() => {}),
      Promise.resolve({ ok: false, code: null, message: "No answer." }),
    ];
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => finals.shift()!, cancel });
    const { passwordPrompt } = renderSheet("secret");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel dictation" }));
    expect(cancel).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    await screen.findByRole("button", { name: "Try again" });
    passwordPrompt();
    expect(cancel).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("button", { name: /Dictat|Try again/ })).toBeNull();
  });

  it("a late draft, Cancel or final text leaves a newer draft another tab stored, and keeps its own until a reload", async () => {
    const final = Promise.withResolvers<SpeechText>();
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => () => final.promise, cancel: () => {} };
    });
    // The other tab writes to storage and announces it; this page's own copy is what getComposeDraft reads.
    const key = composeDraftKey("sess", "agent", 0);
    const stored = () => localStorage.getItem(key)?.split("\u001f")[1];
    const otherTabSaves = (text: string) => {
      localStorage.setItem(key, `${text}\u001f${text}`);
      window.dispatchEvent(new StorageEvent("storage", { key, newValue: localStorage.getItem(key) }));
    };
    const sheet = renderSheet(key);
    const dictate = () => fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    dictate();
    await vi.waitFor(() => expect(sheet.text.value).toBe("fix the work tree"));
    expect(stored()).toBe("fix the work tree");

    otherTabSaves("newer");
    fireEvent.click(screen.getByRole("button", { name: "Cancel dictation" }));
    expect(sheet.text.value).toBe("");
    dictate();
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    final.resolve({ ok: true, text: "fix the worktree" });
    await vi.waitFor(() => expect(sheet.text.value).toBe("fix the worktree"));
    expect(stored()).toBe("newer");
    expect(screen.getByText("Draft kept until you reload")).toBeTruthy();

    otherTabSaves("newest");
    sheet.unmount();
    expect(renderSheet(key).text.value).toBe("fix the worktree");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(stored()).toBe("newest");
  });

  it("Try again after a failure that wrote nothing keeps an edit made before it", async () => {
    const finals = [Promise.resolve<SpeechText>({ ok: false, code: null, message: "No answer." })];
    const success = Promise.withResolvers<SpeechText>();
    finals.push(success.promise);
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => finals.shift()!, cancel: () => {} });
    const { text, type } = renderSheet("retry placement");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    const retry = await screen.findByRole("button", { name: "Try again" });
    type("Please ");
    fireEvent.click(retry);
    type("Please x");
    success.resolve({ ok: true, text: "fix the worktree" });
    await vi.waitFor(() => expect(text.value).toBe("Please fix the worktree"));
  });

  it("a tap while the microphone opens cancels, and one that opens later is closed", async () => {
    const opening = Promise.withResolvers<Recorder>();
    vi.mocked(startRecorder).mockReturnValue(opening.promise);
    const cancel = vi.fn();
    renderSheet("cancelled");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel dictation" }));
    expect(screen.getByRole("button", { name: "Dictate" })).toBeTruthy();
    opening.resolve({ levels: [], stop: () => null, cancel });
    await vi.waitFor(() => expect(cancel).toHaveBeenCalledOnce());
  });
});
