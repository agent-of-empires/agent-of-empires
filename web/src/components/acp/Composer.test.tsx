// @vitest-environment jsdom
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import {
  AssistantRuntimeProvider,
  ComposerPrimitive,
  useExternalStoreRuntime,
  type ThreadMessageLike,
} from "@assistant-ui/react";

import { clearScheduleAttempt, getScheduleAttempt, saveScheduleAttempt } from "../../lib/acpDrafts";
import { requestComposerPrefill } from "../../lib/composerPrefill";
import { consumePendingSwitchAgent, getPendingSwitchAgent, requestSwitchAgent } from "../../lib/switchAgentTrigger";
import type { PluginUiEntry, SpeechText } from "../../lib/api";
import type { PromptAttachmentInput, QueuedPrompt } from "../../lib/acpTypes";
import { buildSkillIndex, type SkillIndex } from "../../lib/skillProvenance";
import { NoSound, startRecorder, type RecorderEvents } from "../../lib/speechRecorder";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import type { ComposerField } from "./composerField";
import { Composer } from "./Composer";
import { SandboxImageBuildingContext } from "../dialogHooks";
import { useCancelEscalation } from "./useCancelEscalation";
// Composer loads it on demand, which can take longer than `waitFor` waits.
import "../SpeechSetup";
import type { CompositionSendResult } from "./useComposerHooks";

const { skillIndexRef, entriesRef } = vi.hoisted(() => ({
  skillIndexRef: { current: { labelsByKey: new Map<string, Set<string>>() } as SkillIndex },
  entriesRef: { current: [] as PluginUiEntry[] },
}));
vi.mock("../../lib/speechRecorder");
vi.mock("../../hooks/useSkillIndex", () => ({ useSkillIndex: () => skillIndexRef.current }));
vi.mock("../../lib/pluginUiContext", () => ({
  usePluginUiEntries: () => entriesRef.current,
  usePluginUiPoke: () => vi.fn(),
  usePluginUiRefreshing: () => false,
  usePluginUiRevision: () => 0,
}));

// jsdom draws nothing and complains about it.
HTMLCanvasElement.prototype.getContext = () => null;

type ComposerProps = React.ComponentProps<typeof Composer>;

function Harness({
  isRunning = false,
  onCancel,
  ...overrides
}: Partial<ComposerProps> & { isRunning?: boolean; onCancel?: () => void }) {
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages: [],
    isRunning,
    convertMessage: (m) => m,
    onNew: async () => {},
    onCancel,
  });
  return (
    <AssistantRuntimeProvider runtime={runtime}>
      <Composer
        sessionId="sess"
        currentAgent="claude"
        currentProvider={null}
        availableModes={[]}
        currentModeId={null}
        legacyMode="Default"
        configOptions={[]}
        pendingConfigOption={null}
        setConfigOption={() => {}}
        sessionUsage={null}
        authStatus={null}
        availableCommands={[]}
        connected
        canCancelHostIntent={false}
        canForceEndTurn={false}
        stopTurn={() => {}}
        canSubmit
        turnActive={isRunning}
        enqueuePrompt={() => {}}
        queueClearState={null}
        resumeAfterClear={() => {}}
        promptCapabilities={null}
        pendingAttachments={[]}
        setPendingAttachments={() => {}}
        clearSentAttachments={() => {}}
        operationRetryActive={false}
        compositionControlRef={{ current: null }}
        attachmentReadGenerationRef={{ current: 0 }}
        queuedPrompts={[]}
        editQueuedPrompt={() => Promise.resolve(true)}
        {...overrides}
      />
    </AssistantRuntimeProvider>
  );
}

function mount(props: Parameters<typeof Harness>[0] = {}) {
  const utils = render(<Harness {...props} />);
  const textarea = () => utils.container.querySelector("textarea")!;
  return { ...utils, textarea };
}

beforeEach(() => {
  window.localStorage.clear();
  entriesRef.current = [];
  skillIndexRef.current = { labelsByKey: new Map() };
  // jsdom has no matchMedia; never matching selects the desktop path.
  vi.stubGlobal(
    "matchMedia",
    vi.fn().mockImplementation((query: string) => ({
      matches: false,
      media: query,
      onchange: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    })),
  );
  // The mounted Switch Agent modal reads agent display names from /api/agents.
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string) => ({
      ok: true,
      json: async () =>
        String(url).startsWith("/api/agents") ? [] : { files: [], connection: { provider: "own", live_drafts: true } },
    })),
  );
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  window.localStorage.clear();
});

/** assistant-ui applies composer writes on a scheduled task. */
async function flush() {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

describe("toolbar and send", () => {
  it("sends nothing while blocked, even text a restored draft put there, and says why", () => {
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ blockedReason: "Recreate the container to send messages.", enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "restored draft" } });
    expect([textarea().disabled, textarea().placeholder]).toEqual([true, "Recreate the container to send messages."]);
    const send = screen.getByRole("button", { name: "Recreate the container to send messages." }) as HTMLButtonElement;
    expect([send.disabled, send.title]).toEqual([true, "Recreate the container to send messages."]);
    fireEvent.keyDown(textarea(), { key: "Enter" });
    expect(enqueuePrompt).not.toHaveBeenCalled();
  });

  it.each([
    "text edited",
    "text restored",
    "file replaced",
    "file restored",
    "view covered",
    "page left",
    "submit authority lost",
    "Clear unconfirmed",
  ] as const)("keeps a waiting draft when the %s", (changed) => {
    const enqueuePrompt = vi.fn();
    const file = { kind: "image" as const, mimeType: "image/png", name: "draft.png", dataB64: "AQID" };
    const props = {
      enqueuePrompt,
      pendingAttachments: [file],
      setPendingAttachments: vi.fn(),
      clearSentAttachments: vi.fn(),
      queueClearState: "pending" as const,
    };
    const { textarea, rerender } = mount(props);
    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    expect(textarea().value).toBe("waiting draft");

    if (changed === "text edited" || changed === "text restored") {
      fireEvent.change(textarea(), { target: { value: "new draft" } });
      if (changed === "text restored") fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    } else if (changed === "file replaced" || changed === "file restored") {
      props.pendingAttachments = [{ ...file }];
      rerender(<Harness {...props} />);
      if (changed === "file restored") props.pendingAttachments = [file];
    } else if (changed === "view covered") {
      rerender(<Harness {...props} active={false} />);
    } else if (changed === "page left") {
      fireEvent(window, new Event("pagehide"));
    } else if (changed === "submit authority lost") {
      rerender(<Harness {...props} connected={false} canSubmit={false} />);
    } else {
      rerender(<Harness {...props} queueClearState="unconfirmed" />);
      expect(screen.getByText(/Clear is unconfirmed/).closest('[role="status"]')).not.toBeNull();
      fireEvent.submit(textarea().form!);
    }

    rerender(<Harness {...props} active queueClearState={null} />);
    expect(textarea().value).toBe(changed === "text edited" ? "new draft" : "waiting draft");
    expect(enqueuePrompt).not.toHaveBeenCalled();
    expect(props.setPendingAttachments).not.toHaveBeenCalled();
    expect(props.clearSentAttachments).not.toHaveBeenCalled();
  });

  it("sends the unchanged draft and attachment exactly once after Clear", () => {
    const enqueuePrompt = vi.fn();
    const file = { kind: "image" as const, mimeType: "image/png", name: "draft.png", dataB64: "AQID" };
    const props = { enqueuePrompt, pendingAttachments: [file], clearSentAttachments: vi.fn() };
    const { textarea, rerender } = mount({ ...props, queueClearState: "pending" });

    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    expect(enqueuePrompt).not.toHaveBeenCalled();

    rerender(<Harness {...props} />);
    rerender(<Harness {...props} connected={false} canSubmit={false} />);
    rerender(<Harness {...props} />);
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("waiting draft", [file]);
    expect(props.clearSentAttachments).toHaveBeenCalledTimes(1);
  });

  it("stores a waiting draft when the page is asked whether it may close, and still sends it", () => {
    const enqueuePrompt = vi.fn();
    const { textarea, rerender } = mount({ enqueuePrompt, queueClearState: "pending" });
    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    fireEvent(window, new Event("beforeunload", { cancelable: true }));
    expect(Object.values(window.localStorage).join()).toContain("waiting draft");
    rerender(<Harness enqueuePrompt={enqueuePrompt} />);
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("waiting draft", undefined);
  });

  it("sends a waiting draft once a dictation started during Clear ends having written nothing", async () => {
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => null, cancel: () => {} });
    const enqueuePrompt = vi.fn();
    const { textarea, rerender } = mount({ enqueuePrompt, queueClearState: "pending" });
    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const stop = await screen.findByRole("button", { name: "Stop dictating" });
    rerender(<Harness enqueuePrompt={enqueuePrompt} />);
    expect(enqueuePrompt).not.toHaveBeenCalled();
    fireEvent.click(stop);
    await waitFor(() => expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("waiting draft", undefined));
  });

  it("offers another recording when nothing was heard at Stop", async () => {
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => null, cancel: () => {} });
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    expect(screen.getByRole("alert").textContent).toContain("Nothing heard");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("button", { name: "Stop dictating" })).toBeTruthy();
    expect(startRecorder).toHaveBeenCalledTimes(2);
  });

  it("says so when the microphone takes long to open", async () => {
    vi.mocked(startRecorder).mockReturnValue(new Promise(() => {}));
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    act(() => vi.mocked(startRecorder).mock.lastCall![1].onSilent!(true));
    expect(screen.getByRole("alert").textContent).toContain("No sound yet");
    expect(screen.getByRole("button", { name: "Cancel dictation" })).toBeTruthy();
  });

  it.each([
    ["got no sound", () => Promise.reject(new NoSound())],
    [
      "ended by itself with nothing heard",
      async (_: unknown, { onEnded }: RecorderEvents) => {
        setTimeout(onEnded);
        return { levels: [], stop: () => null, cancel: () => {} };
      },
    ],
  ])("keeps a waiting draft when a dictation started during Clear %s and can be tried again", async (_, record) => {
    vi.mocked(startRecorder).mockImplementation(record);
    const enqueuePrompt = vi.fn();
    const { textarea, rerender } = mount({ enqueuePrompt, queueClearState: "pending" });
    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await screen.findByRole("button", { name: "Try again" });
    rerender(<Harness enqueuePrompt={enqueuePrompt} />);
    await flush();
    expect(enqueuePrompt).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("waiting draft", undefined);
  });

  it("keeps a waiting draft when Clear settles while a selected file still loads", async () => {
    const readAsDataURL = FileReader.prototype.readAsDataURL;
    let finishReading!: () => void;
    vi.spyOn(FileReader.prototype, "readAsDataURL").mockImplementation(function (this: FileReader, file) {
      finishReading = () => readAsDataURL.call(this, file);
    });
    const props = {
      enqueuePrompt: vi.fn(),
      setPendingAttachments: vi.fn(),
      clearSentAttachments: vi.fn(),
      promptCapabilities: { image: true, audio: false, embeddedContext: false },
    };
    const { textarea, container, rerender } = mount({ ...props, queueClearState: "pending" });
    fireEvent.change(textarea(), { target: { value: "waiting draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    fireEvent.change(container.querySelector('input[type="file"]')!, {
      target: { files: [new File([new Uint8Array([1, 2, 3])], "shot.png", { type: "image/png" })] },
    });
    expect(finishReading).toBeTypeOf("function");

    rerender(<Harness {...props} />);
    finishReading();
    await waitFor(() => expect(props.setPendingAttachments).toHaveBeenCalledWith(expect.any(Function)));
    expect(props.enqueuePrompt).not.toHaveBeenCalled();
    expect(props.clearSentAttachments).not.toHaveBeenCalled();
    expect(textarea().value).toBe("waiting draft");
  });

  it("renders plugin composer-status beside the usage hint for this session only", () => {
    const status = (id: string, session_id: string): PluginUiEntry => ({
      plugin_id: "acme.kit",
      slot: "composer-status",
      id,
      session_id,
      payload: { text: `status ${id}` },
    });
    entriesRef.current = [status("mine", "sess"), status("theirs", "other")];
    mount({ sessionUsage: { used: 50_000, size: 200_000, cost: null } });
    const slot = screen.getByTestId("plugin-composer-status");
    expect(slot.textContent).toBe("status mine");
    const trailing = screen.getByTestId("composer-trailing");
    expect(trailing.contains(slot)).toBe(true);
    expect(trailing.contains(screen.getByTestId("composer-usage"))).toBe(true);
  });

  it("stages pasted image files and leaves text paste alone", async () => {
    const setPendingAttachments = vi.fn();
    const { textarea } = mount({
      promptCapabilities: { image: true, audio: false, embeddedContext: false },
      setPendingAttachments,
    });
    const text = fireEvent.paste(textarea(), {
      clipboardData: { items: [], getData: (type: string) => (type === "text/plain" ? "plain text" : "") },
    });
    expect(text).toBe(true);
    expect(setPendingAttachments).not.toHaveBeenCalled();

    const image = new File([new Uint8Array([1, 2, 3])], "shot.png", { type: "image/png" });
    expect(fireEvent.paste(textarea(), { clipboardData: { items: [{ kind: "file", getAsFile: () => image }] } })).toBe(
      false,
    );
    await waitFor(() => expect(setPendingAttachments).toHaveBeenCalled());
    const update = setPendingAttachments.mock.calls[0]![0] as (
      prev: PromptAttachmentInput[],
    ) => PromptAttachmentInput[];
    expect(update([])).toEqual([{ kind: "image", mimeType: "image/png", name: "shot.png", dataB64: "AQID" }]);
  });

  it("applies plugin draft operations once and sends the live text and selection to actions", async () => {
    const entry = (op: Record<string, unknown>): PluginUiEntry => ({
      plugin_id: "acme.voice",
      slot: "composer-action",
      id: "dictate",
      session_id: "sess",
      payload: { label: "Voice", method: "voice.start", draft_operation: op },
    });
    entriesRef.current = [entry({ kind: "insert-text", id: "op-1", text: "hello" })];
    const { textarea, rerender } = mount();
    await waitFor(() => expect(textarea().value).toBe("hello"));
    rerender(<Harness />);
    await flush();
    expect(textarea().value).toBe("hello");
    entriesRef.current = [entry({ kind: "insert-text", id: "op-2", text: " world" })];
    rerender(<Harness />);
    await waitFor(() => expect(textarea().value).toBe("hello world"));

    // set-text restores the caret on the next frame, so hold that frame and move the caret away first.
    const frames: FrameRequestCallback[] = [];
    const raf = vi.spyOn(window, "requestAnimationFrame").mockImplementation((frame) => frames.push(frame));
    entriesRef.current = [entry({ kind: "set-text", id: "op-3", text: "draft text" })];
    rerender(<Harness />);
    await waitFor(() => expect(textarea().value).toBe("draft text"));
    textarea().setSelectionRange(0, 0);
    act(() => frames.splice(0).forEach((frame) => frame(0)));
    raf.mockRestore();
    expect([textarea().selectionStart, textarea().selectionEnd]).toEqual([10, 10]);
    textarea().setSelectionRange(0, 5);
    entriesRef.current = [entry({ kind: "replace-selection", id: "op-4", text: "new" })];
    rerender(<Harness />);
    await waitFor(() => expect(textarea().value).toBe("new text"));

    textarea().setSelectionRange(1, 6);
    fireEvent.click(screen.getByRole("button", { name: "Voice" }));
    await waitFor(() =>
      expect(fetch).toHaveBeenCalledWith(
        "/api/plugins/acme.voice/action",
        expect.objectContaining({
          method: "POST",
          body: JSON.stringify({
            method: "voice.start",
            params: { composer: { text: "new text", selection_start: 1, selection_end: 6 } },
            session_id: "sess",
          }),
        }),
      ),
    );
  });
});

describe("explicit retry composition", () => {
  it.each([
    { revision: "unchanged", editText: false, addFile: false, restoreText: false },
    { revision: "new text", editText: true, addFile: false, restoreText: false },
    { revision: "new file", editText: false, addFile: true, restoreText: false },
    { revision: "new text and file", editText: true, addFile: true, restoreText: false },
    { revision: "edited then restored text", editText: true, addFile: false, restoreText: true },
  ])("clears only owned input after held success: $revision", async ({ editText, addFile, restoreText }) => {
    const admission = Promise.withResolvers<CompositionSendResult>();
    const entered = Promise.withResolvers<void>();
    const enqueuePrompt = vi.fn(() => {
      entered.resolve();
      return admission.promise;
    });
    const submittedAttachments: PromptAttachmentInput[] = [
      { kind: "image", mimeType: "image/png", name: "submitted.png", dataB64: "AQID" },
    ];
    function RetryHarness() {
      const [pendingAttachments, setPendingAttachments] = useState(submittedAttachments);
      return (
        <Harness
          operationRetryActive
          enqueuePrompt={enqueuePrompt}
          promptCapabilities={{ image: true, audio: false, embeddedContext: false }}
          pendingAttachments={pendingAttachments}
          setPendingAttachments={setPendingAttachments}
          clearSentAttachments={() => setPendingAttachments([])}
        />
      );
    }
    const view = render(<RetryHarness />);
    const textarea = () => view.container.querySelector("textarea")!;
    fireEvent.change(textarea(), { target: { value: "submitted retry" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));
    await entered.promise;
    expect(enqueuePrompt).toHaveBeenCalledWith("submitted retry", submittedAttachments);
    expect(textarea().value).toBe("submitted retry");
    expect(textarea().disabled).toBe(false);
    expect(screen.getByRole("button", { name: "Remove submitted.png" })).toBeTruthy();

    if (editText) {
      fireEvent.change(textarea(), { target: { value: "newer draft" } });
      await waitFor(() => expect(textarea().value).toBe("newer draft"));
      if (restoreText) {
        fireEvent.change(textarea(), { target: { value: "submitted retry" } });
        await waitFor(() => expect(textarea().value).toBe("submitted retry"));
      }
    }
    if (addFile) {
      const file = new File([new Uint8Array([4, 5, 6])], "newer.png", { type: "image/png" });
      fireEvent.paste(textarea(), {
        clipboardData: { items: [{ kind: "file", getAsFile: () => file }] },
      });
      await screen.findByRole("button", { name: "Remove newer.png" });
    }
    const expectedText = editText && !restoreText ? "newer draft" : "submitted retry";
    fireEvent(window, new Event("pagehide"));
    expect(window.localStorage.getItem("acp:draft:sess")).toBe(expectedText);

    await act(async () => {
      admission.resolve("consumed");
      await admission.promise;
    });
    await flush();

    const revised = editText || addFile;
    expect(textarea().value).toBe(revised ? expectedText : "");
    expect(window.localStorage.getItem("acp:draft:sess")).toBe(revised ? expectedText : null);
    expect(screen.queryByRole("button", { name: "Remove submitted.png" }) !== null).toBe(revised);
    expect(screen.queryByRole("button", { name: "Remove newer.png" }) !== null).toBe(addFile);
    expect(enqueuePrompt).toHaveBeenCalledTimes(1);
  });
});

describe("Stop admission", () => {
  it("keeps graceful Stop disabled during native Unknown even when prompt intent may queue", async () => {
    const cancel = vi.fn();
    const { rerender } = mount({ isRunning: true, connected: false, canSubmit: true, stopTurn: cancel });
    const stop = screen.getByRole("button", { name: "Stop" }) as HTMLButtonElement;
    expect(stop.disabled).toBe(true);
    fireEvent.click(stop);
    expect(cancel).not.toHaveBeenCalled();
    rerender(<Harness isRunning connected canSubmit stopTurn={cancel} />);
    expect(stop.disabled).toBe(false);
    fireEvent.click(stop);
    await waitFor(() => expect(cancel).toHaveBeenCalledTimes(1));
  });

  it("preserves current-turn explicit local force after accepted cancel loses native readiness", async () => {
    const admission = Promise.withResolvers<boolean>();
    const entered = Promise.withResolvers<void>();
    const cancel = vi.fn(() => {
      entered.resolve();
      return admission.promise;
    });
    const force = vi.fn().mockResolvedValue(undefined);
    function Escalating({
      connected,
      turnSeq = 1,
      cancelling = false,
    }: {
      connected: boolean;
      turnSeq?: number;
      cancelling?: boolean;
    }) {
      const escalation = useCancelEscalation("sess", turnSeq, cancelling, cancel, force);
      return (
        <Harness
          isRunning
          connected={connected}
          canSubmit
          canForceEndTurn={escalation.canForceEndTurn}
          stopTurn={() => void escalation.onCancel()}
        />
      );
    }
    const { rerender } = render(<Escalating connected />);
    const stop = () => screen.getByRole("button", { name: "Stop" }) as HTMLButtonElement;
    fireEvent.click(stop());
    await entered.promise;
    rerender(<Escalating connected={false} />);
    expect(stop().disabled).toBe(true);
    await act(async () => {
      admission.resolve(true);
      await admission.promise;
    });
    expect(stop().disabled).toBe(false);
    fireEvent.click(stop());
    await waitFor(() => expect(force).toHaveBeenCalledTimes(1));
    expect(cancel).toHaveBeenCalledTimes(1);
    rerender(<Escalating connected={false} turnSeq={2} />);
    expect(stop().disabled).toBe(true);
    rerender(<Escalating connected={false} turnSeq={2} cancelling />);
    expect(stop().disabled).toBe(false);
    fireEvent.click(stop());
    await waitFor(() => expect(force).toHaveBeenCalledTimes(2));
    expect(cancel).toHaveBeenCalledTimes(1);
  });
});

describe("Escape", () => {
  // The control proves Escape reaches assistant-ui's cancel binding in this setup.
  it("does not cancel the running turn, although the primitive's default would", async () => {
    const pressEscape = (el: HTMLElement) => {
      el.focus();
      el.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    };
    const composerCancel = vi.fn();
    const { textarea } = mount({ isRunning: true, onCancel: composerCancel });
    pressEscape(textarea());
    await Promise.resolve();
    expect(composerCancel).not.toHaveBeenCalled();
    cleanup();

    const defaultCancel = vi.fn();
    function Bare() {
      const runtime = useExternalStoreRuntime<ThreadMessageLike>({
        messages: [],
        isRunning: true,
        convertMessage: (m) => m,
        onNew: async () => {},
        onCancel: defaultCancel,
      });
      return (
        <AssistantRuntimeProvider runtime={runtime}>
          <ComposerPrimitive.Root>
            <ComposerPrimitive.Input data-testid="bare-input" />
          </ComposerPrimitive.Root>
        </AssistantRuntimeProvider>
      );
    }
    render(<Bare />);
    pressEscape(screen.getByTestId("bare-input"));
    await Promise.resolve();
    expect(defaultCancel).toHaveBeenCalledTimes(1);
  });
});

describe("slash command popover", () => {
  const COMMANDS = [
    { name: "address-pr-comments", description: "Address PR comments", accepts_input: false },
    { name: "help", description: "Show help", accepts_input: false },
  ];
  const option = (text: RegExp) => screen.queryAllByRole("option").filter((el) => text.test(el.textContent ?? ""));

  /** Type with the caret positioned before the input event, as a user would. */
  async function typeAt(ta: HTMLTextAreaElement, value: string, caret: number) {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(ta, value);
    ta.setSelectionRange(caret, caret);
    fireEvent.input(ta);
    await flush();
  }

  // Items are clicked: jsdom does not route synthetic keydowns to the popover plugin.
  async function pick(label: RegExp) {
    fireEvent.click(option(label)[0]!);
    await flush();
  }

  it("closes the popover on accept so the next Enter is not swallowed", async () => {
    const { textarea } = mount({ availableCommands: COMMANDS });
    await typeAt(textarea(), "/addr", 5);
    expect(option(/address-pr-comments/)).toHaveLength(1);

    // Premise: jsdom must not resync the caret the way browsers usually do,
    // or this stops reproducing the stale-cursor corruption.
    let selectionChanges = 0;
    const count = () => selectionChanges++;
    document.addEventListener("selectionchange", count);
    await pick(/address-pr-comments/);
    document.removeEventListener("selectionchange", count);

    expect(textarea().value).toBe("/address-pr-comments ");
    expect(selectionChanges, "jsdom now resyncs the caret; this test no longer reproduces #3418").toBe(0);
    expect(option(/address-pr-comments/)).toHaveLength(0);
  });

  it("badges a skill-backed command and leaves a plain one unbadged", async () => {
    skillIndexRef.current = buildSkillIndex({
      roots: [
        { id: "claude-user", label: "Claude", relativePath: ".claude/skills", consumers: ["claude"], legacy: false },
      ],
      skills: [
        {
          directory: "aoe-review",
          name: "aoe-review",
          description: "",
          provenance: { kind: "external", root: "claude-user" },
          provenanceLabel: "external:claude-user",
          writable: false,
        },
      ],
    });
    const { textarea } = mount({
      availableCommands: [
        { name: "aoe-review", description: "Run the review skill", accepts_input: false },
        COMMANDS[1]!,
      ],
    });
    fireEvent.change(textarea(), { target: { value: "/" } });
    await waitFor(() => expect(option(/\/aoe-review/)).toHaveLength(1));
    expect(option(/\/aoe-review/)[0]!.textContent).toContain("Claude");
    expect(option(/\/help/)[0]!.textContent).not.toContain("Claude");
  });
});

describe("queue recall", () => {
  const QUEUE: QueuedPrompt[] = [
    { id: "q-a", text: "first queued", queuedAt: "2026-01-01T00:00:00Z" },
    { id: "q-b", text: "second queued", queuedAt: "2026-01-01T00:00:01Z" },
  ];

  beforeEach(() => {
    // Run rAF synchronously so the focus/caret/resize after loading text executes.
    vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation((cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });
  });

  const IMAGE: PromptAttachmentInput = { kind: "image", mimeType: "image/png", name: "shot.png", dataB64: "AQID" };

  function mountRecall(props: Parameters<typeof Harness>[0] = {}) {
    const utils = mount({ isRunning: true, queuedPrompts: QUEUE, ...props });
    const key = async (key: string, expected: string) => {
      fireEvent.keyDown(utils.textarea(), { key });
      await waitFor(() => expect(utils.textarea().value).toBe(expected));
    };
    const enter = async () => {
      utils.textarea().focus();
      utils.textarea().setSelectionRange(0, 0);
      await key("ArrowUp", "second queued");
    };
    const banner = () => screen.queryByText(/Editing queued message/)?.textContent ?? null;
    return { ...utils, key, enter, banner };
  }

  it("walks older and newer, stops at the oldest, and Esc restores the draft", async () => {
    const { key, enter, banner } = mountRecall();
    await enter();
    expect(banner()).toContain("1 of 2");
    await key("ArrowUp", "first queued");
    expect(banner()).toContain("2 of 2");
    await key("ArrowUp", "first queued");
    await key("ArrowDown", "second queued");
    await key("Escape", "");
    expect(banner()).toBeNull();
  });

  it.each(["Escape", "Enter"] as const)("keeps a late prefill out of a queued edit before %s", async (leave) => {
    const enqueuePrompt = vi.fn();
    const editQueuedPrompt = vi.fn(async () => true);
    const { textarea, enter, banner, unmount } = mountRecall({ enqueuePrompt, editQueuedPrompt });
    fireEvent.change(textarea(), { target: { value: "ordinary draft" } });
    await enter();
    fireEvent.change(textarea(), { target: { value: "edited queued message" } });
    act(() => requestComposerPrefill("sess", "CONTEXT HANDOFF", "before"));
    await flush();
    expect(textarea().value).toBe("edited queued message");
    expect(banner()).not.toBeNull();

    fireEvent.keyDown(textarea(), { key: leave });
    const expected = leave === "Escape" ? "CONTEXT HANDOFF\n\nordinary draft" : "CONTEXT HANDOFF";
    await waitFor(() => expect(textarea().value).toBe(expected));
    if (leave === "Enter") expect(editQueuedPrompt).toHaveBeenCalledExactlyOnceWith("q-b", "edited queued message");
    else expect(editQueuedPrompt).not.toHaveBeenCalled();
    expect(enqueuePrompt).not.toHaveBeenCalled();
    unmount();
    expect(localStorage.getItem("acp:draft:sess")).toBe(expected);
  });

  it("delivers a waiting prefill once to the next composer after a recalled edit unmounts", async () => {
    const first = mountRecall();
    fireEvent.change(first.textarea(), { target: { value: "ordinary draft" } });
    await first.enter();
    act(() => requestComposerPrefill("sess", "CONTEXT HANDOFF", "before"));
    await flush();
    expect(first.textarea().value).toBe("second queued");
    first.unmount();

    const other = mount({ sessionId: "other-recall-session" });
    expect(other.textarea().value).toBe("");
    other.unmount();
    const next = mount();
    await waitFor(() => expect(next.textarea().value).toBe("CONTEXT HANDOFF\n\nordinary draft"));
    next.unmount();
    const reopened = mount();
    await waitFor(() => expect(reopened.textarea().value).toBe("CONTEXT HANDOFF\n\nordinary draft"));
  });

  it("ends dictation on the first Escape and leaves the recalled message on the next, with the agent's Stop kept", async () => {
    const cancel = vi.fn();
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => null, cancel });
    const { textarea, enter, banner } = mountRecall();
    await enter();
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await screen.findByRole("button", { name: "Stop dictating" });
    expect(screen.getByRole("button", { name: "Stop" })).toBeTruthy();
    fireEvent.keyDown(textarea(), { key: "Escape" });
    expect(cancel).toHaveBeenCalledOnce();
    expect(banner()).not.toBeNull();
    fireEvent.keyDown(textarea(), { key: "Escape" });
    await waitFor(() => expect(banner()).toBeNull());
  });

  it("drops dictation when the recalled message goes: its final text across a Clear, Try again across Escape", async () => {
    const finals = [Promise.withResolvers<SpeechText>(), Promise.withResolvers<SpeechText>()];
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix it");
      return { levels: [], stop: () => () => finals[0]!.promise, cancel: () => {} };
    });
    const refused = { editQueuedPrompt: vi.fn(async () => false) };
    const { textarea, enter, rerender } = mountRecall();
    fireEvent.change(textarea(), { target: { value: "draft" } });
    await enter();
    const dictate = async () => {
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    };
    await dictate();
    rerender(<Harness isRunning queuedPrompts={QUEUE} queueClearState="pending" />);
    rerender(<Harness isRunning queuedPrompts={[]} queueClearState={null} />);
    await waitFor(() => expect(textarea().value).toBe("draft"));
    await act(async () => finals[0]!.resolve({ ok: true, text: "fix it now" }));
    expect(textarea().value).toBe("draft");

    finals.shift();
    rerender(<Harness isRunning queuedPrompts={QUEUE} queueClearState={null} {...refused} />);
    await enter();
    await dictate();
    await act(async () => finals[0]!.resolve({ ok: false, code: null, message: "No answer." }));
    await screen.findByRole("button", { name: "Try again" });
    fireEvent.keyDown(textarea(), { key: "Enter" });
    await flush();
    expect(refused.editQueuedPrompt).toHaveBeenCalledOnce();
    expect(screen.getByRole("button", { name: "Try again" }), "after a refused save").toBeTruthy();
    fireEvent.keyDown(textarea(), { key: "Escape" });
    await waitFor(() => expect(textarea().value).toBe("draft"));
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("saves no recalled message when the Speech server setup is submitted", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(async () =>
      Response.json({ connection: null, local_server: null, cloud_providers: [] }),
    );
    const editQueuedPrompt = vi.fn(() => Promise.resolve(true));
    const { enter, banner } = mountRecall({ editQueuedPrompt });
    await enter();
    // The first tap opens the setup once the Daemon has said no server is connected.
    await waitFor(() => expect(fetch).toHaveBeenCalled());
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const setup = await waitFor(() => {
      const form = screen.getByRole("dialog").querySelector("form");
      expect(form).not.toBeNull();
      return form!;
    });
    fireEvent.submit(setup);
    expect(editQueuedPrompt).not.toHaveBeenCalled();
    expect(banner()).not.toBeNull();
  });

  it("clears a recalled edit on acceptance while preserving newer text", async () => {
    const first = Promise.withResolvers<boolean>();
    const rejected = Promise.withResolvers<boolean>();
    const spokenOver = Promise.withResolvers<boolean>();
    const saved = Promise.withResolvers<boolean>();
    const failed: SpeechText = { ok: false, code: null, message: "No answer." };
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => async () => failed, cancel: () => {} });
    const editQueuedPrompt = vi
      .fn<ComposerProps["editQueuedPrompt"]>()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(rejected.promise)
      .mockReturnValueOnce(spokenOver.promise)
      .mockReturnValueOnce(saved.promise);
    const { textarea, enter } = mountRecall({ editQueuedPrompt });
    await enter();
    fireEvent.change(textarea(), { target: { value: "second queued edited" } });
    fireEvent.keyDown(textarea(), { key: "Enter" });
    expect(editQueuedPrompt).toHaveBeenCalledWith("q-b", "second queued edited");
    await flush();
    expect(textarea().value).toBe("second queued edited");

    fireEvent.change(textarea(), { target: { value: "newer edit" } });
    await act(async () => first.resolve(true));
    expect(textarea().value).toBe("newer edit");

    fireEvent.keyDown(textarea(), { key: "Enter" });
    expect(editQueuedPrompt).toHaveBeenLastCalledWith("q-b", "newer edit");
    await act(async () => rejected.resolve(false));
    expect(textarea().value).toBe("newer edit");

    fireEvent.keyDown(textarea(), { key: "Enter" });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    await screen.findByRole("button", { name: "Try again" });
    await act(async () => spokenOver.resolve(true));
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
    expect(textarea().value).toBe("newer edit");

    fireEvent.keyDown(textarea(), { key: "Enter" });
    await act(async () => saved.resolve(true));
    await waitFor(() => expect(textarea().value).toBe(""));
  });

  // Touch keyboards' Enter adds a line, so there the banner names Send. Each separator is glued to the text before it.
  const bannerNotice = (text: string) =>
    screen.getByText((_, el) => el?.tagName === "SPAN" && el.textContent === text.replaceAll(" ·", "\u00a0·"));
  it.each([
    [true, false, "Enter"],
    [false, true, "Send"],
  ])(
    "keeps the replacement when the recalled row becomes held (active turn %s, touch %s)",
    async (isRunning, touch, key) => {
      vi.stubGlobal(
        "matchMedia",
        vi.fn((query: string) => ({
          matches: touch && query === "(pointer: coarse)",
          media: query,
          addEventListener: vi.fn(),
          removeEventListener: vi.fn(),
        })),
      );
      const editQueuedPrompt = vi.fn();
      const enqueuePrompt = vi.fn();
      const { textarea, enter, rerender, banner, unmount } = mountRecall({ editQueuedPrompt, enqueuePrompt });
      vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
        onDraft("dictated draft");
        return { levels: [], stop: () => async () => ({ ok: true, text: "dictated draft" }), cancel: () => {} };
      });
      window.localStorage.setItem("acp:draft:sess", "another tab's draft");
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
      await waitFor(() => expect(textarea().value).toBe("dictated draft"));
      await enter();
      bannerNotice(`${key} saves · Esc restores draft · ↑ ↓ to browse`);
      fireEvent.change(textarea(), { target: { value: "replacement draft" } });
      rerender(
        <Harness
          isRunning={isRunning}
          connected={false}
          canSubmit={false}
          queuedPrompts={[QUEUE[0]!, { ...QUEUE[1]!, held: true }]}
          editQueuedPrompt={editQueuedPrompt}
          enqueuePrompt={enqueuePrompt}
        />,
      );
      expect(
        screen.queryByRole("button", { name: "Save queued message" }),
        "Send doesn't offer a save it won't make",
      ).toBeNull();
      const keep = screen.getByRole("button", { name: "Keep as draft" });
      expect((keep as HTMLButtonElement).disabled).toBe(false);
      bannerNotice(`Delivery unconfirmed · ${key} keeps it as a draft · Esc restores draft`);
      expect(screen.getByTestId("composer-reason-status").textContent).toContain(
        `Delivery unconfirmed: ${key} keeps it as a draft.`,
      );
      if (touch) fireEvent.click(keep);
      else fireEvent.keyDown(textarea(), { key: "Enter" });
      await flush();
      expect(editQueuedPrompt).not.toHaveBeenCalled();
      expect(enqueuePrompt).not.toHaveBeenCalled();
      expect(textarea().value).toBe("replacement draft");
      expect(banner()).toBeNull();
      unmount();
      expect(window.localStorage.getItem("acp:draft:sess")).toBe("replacement draft");
    },
  );

  it("sends through enqueue on plain mid-turn Enter", async () => {
    const enqueuePrompt = vi.fn();
    const { textarea } = mountRecall({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "brand new" } });
    fireEvent.keyDown(textarea(), { key: "Enter" });
    await waitFor(() => expect(enqueuePrompt).toHaveBeenCalledWith("brand new", undefined));
  });

  it("reports its field as taken while a queued message is recalled, even with its text cleared", async () => {
    const composerFieldRef: { current: ComposerField | null } = { current: null };
    const { textarea, enter } = mountRecall({ composerFieldRef });
    expect(composerFieldRef.current?.occupied()).toBe(false);
    await enter();
    fireEvent.change(textarea(), { target: { value: "" } });
    expect(composerFieldRef.current?.occupied(), "a recalled message with its text cleared").toBe(true);
    fireEvent.keyDown(textarea(), { key: "Escape" });
    await waitFor(() => expect(screen.queryByText(/Editing queued message/)).toBeNull());
    expect(composerFieldRef.current?.occupied()).toBe(false);
  });

  it("names Send for saving while a queued message is recalled in a stopped Session, with no line, and saves it", async () => {
    const editQueuedPrompt = vi.fn<ComposerProps["editQueuedPrompt"]>().mockResolvedValue(true);
    const enqueuePrompt = vi.fn();
    const reason = "Claude Code is stopped: Send starts it, then sends.";
    const { enter } = mountRecall({ isRunning: false, sendReason: reason, editQueuedPrompt, enqueuePrompt });
    expect(screen.getByTestId("composer-reason").textContent).toBe(reason);
    await enter();
    const send = screen.getByRole("button", { name: "Save queued message" }) as HTMLButtonElement;
    expect([send.title, screen.queryByTestId("composer-reason")]).toEqual(["Save queued message", null]);
    fireEvent.click(send);
    await waitFor(() => expect(editQueuedPrompt).toHaveBeenCalledWith("q-b", "second queued"));
    expect(enqueuePrompt).not.toHaveBeenCalled();
    expect(await screen.findByRole("button", { name: reason }), "after the save").toBeTruthy();
  });

  it.each([
    ["the recalled message's text is cleared, so Send sends the attachment", "clear", ["", [IMAGE]]],
    ["the recalled message drains, so Send sends its text as a new message", "drain", ["second queued", [IMAGE]]],
  ] as const)("names Send by its reason again once %s", async (_case, change, sent) => {
    const [editQueuedPrompt, enqueuePrompt] = [vi.fn(), vi.fn()];
    const reason = "Claude Code is stopped: Send starts it, then sends.";
    const props = {
      isRunning: false,
      sendReason: reason,
      promptCapabilities: { image: true, audio: false, embeddedContext: false },
      pendingAttachments: [IMAGE],
      editQueuedPrompt,
      enqueuePrompt,
    };
    const { textarea, enter, rerender } = mountRecall(props);
    await enter();
    expect(screen.getByRole("button", { name: "Save queued message" })).toBeTruthy();
    if (change === "clear") fireEvent.change(textarea(), { target: { value: "  " } });
    else rerender(<Harness {...props} queuedPrompts={[QUEUE[0]!]} />);
    const send = screen.getByRole("button", { name: reason }) as HTMLButtonElement;
    expect([send.title, screen.getByTestId("composer-reason").textContent]).toEqual([reason, reason]);
    fireEvent.click(send);
    await waitFor(() => expect(enqueuePrompt).toHaveBeenCalledWith(...sent));
    expect(editQueuedPrompt).not.toHaveBeenCalled();
  });
});

// "settled": another tab cleared the attempt meanwhile.
it.each(["before", "after", "settled before"])("keeps Try again: Send later answers %s a failure", async (at) => {
  let answer!: (result: "saved") => void;
  const update = vi.fn(() => new Promise<"saved">((resolve) => (answer = resolve)));
  let fail!: () => void;
  const finals = [
    () => new Promise<SpeechText>((resolve) => (fail = () => resolve({ ok: false, code: null, message: "No answer" }))),
    async (): Promise<SpeechText> => ({ ok: true, text: "and tomorrow" }),
  ];
  vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => finals.shift()!(), cancel: () => {} });
  const { textarea } = mount({
    sessionId: "later-dictated",
    enqueuePrompt: vi.fn(),
    scheduled: { prompts: [], readAt: 0, pending: false, error: "", update },
  });
  fireEvent.change(textarea(), { target: { value: "Pick up here later" } });
  fireEvent.click(screen.getByRole("button", { name: "Send options" }));
  fireEvent.click(screen.getByRole("button", { name: /In 15 min/ }));
  await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
  fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
  fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
  window.localStorage.setItem("acp:draft:later-dictated", "another tab's draft");
  const steps = [() => answer("saved"), () => fail()];
  const [first, second] = at === "after" ? steps.reverse() : steps;
  await act(async () => first!());
  // Until both are in, a reload would still find the text as one that was scheduled.
  const attempt = getScheduleAttempt("later-dictated")!;
  expect(attempt.text).toBe("Pick up here later");
  if (at === "settled before") clearScheduleAttempt(attempt);
  await act(async () => second!());
  expect(getScheduleAttempt("later-dictated")).toBeUndefined();
  // The saved text goes, so Send cannot send it a second time.
  expect([textarea().value, window.localStorage.getItem("acp:draft:later-dictated")]).toEqual([
    "",
    "another tab's draft",
  ]);
  fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  await waitFor(() => expect(textarea().value).toBe("and tomorrow"));
});

it.each([
  ["recorded before it, then sends", ["dictate", "send"], 1],
  ["recorded after it, and does not send", ["send", "dictate"], 0],
] as const)("keeps Try again while a Send waits for a Clear: %s", async (_case, steps, sent) => {
  const failed: SpeechText = { ok: false, code: null, message: "No answer" };
  vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => async () => failed, cancel: () => {} });
  const enqueuePrompt = vi.fn();
  const { textarea, rerender } = mount({ enqueuePrompt, queueClearState: "pending" });
  fireEvent.change(textarea(), { target: { value: "Run the tests" } });
  for (const step of steps) {
    if (step === "send") fireEvent.keyDown(textarea(), { key: "Enter" });
    else {
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
      await screen.findByRole("button", { name: "Try again" });
    }
  }
  expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
  rerender(<Harness enqueuePrompt={enqueuePrompt} queueClearState={null} />);
  await flush();
  expect(enqueuePrompt).toHaveBeenCalledTimes(sent);
  expect(screen.queryAllByRole("button", { name: "Try again" })).toHaveLength(1 - sent);
});

it.each(["in the box", "beneath a recalled message"])("clears a Send later settled by another tab, %s", async (at) => {
  const text = "Pick up here later";
  let answer!: (result: "saved") => void;
  const update = vi.fn(() => new Promise<"saved">((resolve) => (answer = resolve)));
  const { textarea, unmount } = mount({
    sessionId: "later-settled",
    enqueuePrompt: vi.fn(),
    queuedPrompts: [{ id: "q", text, queuedAt: "2026-01-01T00:00:00Z" }],
    scheduled: { prompts: [], readAt: 0, pending: false, error: "", update },
  });
  fireEvent.change(textarea(), { target: { value: text } });
  fireEvent.click(screen.getByRole("button", { name: "Send options" }));
  fireEvent.click(screen.getByRole("button", { name: /In 15 min/ }));
  await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
  if (at !== "in the box") {
    textarea().setSelectionRange(0, 0);
    fireEvent.keyDown(textarea(), { key: "ArrowUp" });
    await screen.findByText(/Editing queued message/);
  }
  clearScheduleAttempt(getScheduleAttempt("later-settled")!);
  await act(async () => answer("saved"));
  expect(textarea().value).toBe(at === "in the box" ? "" : text);
  // What a reload would find.
  unmount();
  expect(window.localStorage.getItem("acp:draft:later-settled")).toBeNull();
});

it("retries an unconfirmed scheduled draft with its original ID and time after remount", async () => {
  const update = vi
    .fn<NonNullable<ComposerProps["scheduled"]>["update"]>()
    .mockResolvedValueOnce("unknown")
    .mockResolvedValueOnce("saved");
  const props = {
    sessionId: "scheduled-draft",
    isRunning: false,
    enqueuePrompt: vi.fn(),
    scheduled: { prompts: [], readAt: 0, pending: false, error: "", update },
  };
  const first = mount(props);
  fireEvent.change(first.textarea(), { target: { value: "Pick up here later" } });
  fireEvent.click(first.getByRole("button", { name: "Send options" }));
  fireEvent.click(first.getByRole("button", { name: /In 15 min/ }));
  await waitFor(() => expect(update).toHaveBeenCalledTimes(1));
  const [attempt] = update.mock.calls[0];
  expect(attempt).toMatchObject({ action: "create", text: "Pick up here later", due_at: expect.any(String) });
  first.unmount();

  const second = mount(props);
  await waitFor(() => expect(second.textarea().value).toBe("Pick up here later"));
  expect(second.getByRole<HTMLButtonElement>("button", { name: "Send message" }).disabled).toBe(true);
  expect(fireEvent.keyDown(second.textarea(), { key: "Enter" })).toBe(false);
  expect(props.enqueuePrompt).not.toHaveBeenCalled();
  fireEvent.click(second.getByRole("button", { name: "Send options" }));
  fireEvent.click(second.getByRole("button", { name: /Retry saving/ }));
  await waitFor(() => expect(second.textarea().value).toBe(""));
  expect(update.mock.calls).toEqual([[attempt], [{ ...attempt, retry: true }]]);
});

describe("draft persistence", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  const stored = (id: string) => window.localStorage.getItem(`acp:draft:${id}`);
  const advance = (ms: number) =>
    act(() => {
      vi.advanceTimersByTime(ms);
    });
  // Seeded text arrives via setText, which the store applies on a scheduled task.
  async function mountSession(sessionId: string) {
    const utils = mount({ sessionId });
    await act(async () => {
      vi.advanceTimersByTime(50);
    });
    return utils;
  }

  it("writes the draft after the 250ms debounce and re-seeds it on remount", async () => {
    const first = await mountSession("sess-reload");
    fireEvent.change(first.textarea(), { target: { value: "unsent draft text" } });
    expect(stored("sess-reload")).toBeNull();
    advance(250);
    expect(stored("sess-reload")).toBe("unsent draft text");
    first.unmount();
    expect((await mountSession("sess-reload")).textarea().value).toBe("unsent draft text");
  });

  it("clears the draft synchronously on send so a racing remount cannot restore it", async () => {
    const first = await mountSession("sess-send");
    fireEvent.change(first.textarea(), { target: { value: "sent text" } });
    advance(250);
    expect(stored("sess-send")).toBe("sent text");
    act(() => {
      fireEvent.click(first.getByLabelText("Send message"));
    });
    expect(stored("sess-send")).toBeNull();
    first.unmount();
    expect((await mountSession("sess-send")).textarea().value).toBe("");
  });

  // A send clears the stored draft; a refusal puts the text back (AcpRuntime loads the field), which must save again.
  it("saves a sent draft the Daemon refuses at once", async () => {
    const composerFieldRef: { current: ComposerField | null } = { current: null };
    const { textarea, getByLabelText, unmount } = mount({ sessionId: "sess-refused", composerFieldRef });
    await act(async () => {
      vi.advanceTimersByTime(50);
    });
    fireEvent.change(textarea(), { target: { value: "hello" } });
    advance(250);
    act(() => {
      fireEvent.click(getByLabelText("Send message"));
    });
    await act(async () => {
      composerFieldRef.current!.load("hello");
      vi.advanceTimersByTime(50);
    });
    expect(textarea().value).toBe("hello");
    unmount();
    expect(stored("sess-refused")).toBe("hello");
  });

  it("asks before unload only while the draft cannot be stored", async () => {
    const { textarea } = await mountSession("sess-full");
    fireEvent.change(textarea(), { target: { value: "unsaved words" } });
    const full = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
    });
    onTestFinished(() => full.mockRestore());
    const leave = () => {
      const event = new Event("beforeunload", { cancelable: true });
      act(() => void window.dispatchEvent(event));
      return event.defaultPrevented;
    };
    expect(leave()).toBe(true);
    full.mockRestore();
    expect(leave()).toBe(false);
    expect(stored("sess-full")).toBe("unsaved words");
  });

  it("flushes a pending write on unmount", async () => {
    const { textarea, unmount } = await mountSession("sess-a");
    fireEvent.change(textarea(), { target: { value: "typed then switched" } });
    unmount();
    expect(stored("sess-a")).toBe("typed then switched");
  });

  // An empty composer used to save "" on leave, which removes the key, so another tab's draft was lost.
  it.each([
    ["the page is hidden", false],
    ["the composer unmounts", true],
  ])("keeps another tab's saved draft when %s with nothing typed here", async (_label, unmountIt) => {
    const { unmount } = await mountSession("sess-other-tab");
    advance(250);
    window.localStorage.setItem("acp:draft:sess-other-tab", "theirs");
    if (unmountIt) unmount();
    else fireEvent(window, new Event("pagehide"));
    expect(stored("sess-other-tab")).toBe("theirs");
  });

  it("restores the original draft after leaving a recalled edit during Clear", async () => {
    const sessionId = "sess-clear-recall";
    const { textarea, rerender, unmount } = mount({
      sessionId,
      queuedPrompts: [{ id: "old", text: "old queued prompt", queuedAt: "2026-01-01T00:00:00Z" }],
    });
    fireEvent.change(textarea(), { target: { value: "original draft" } });
    textarea().setSelectionRange(0, 0);
    fireEvent.keyDown(textarea(), { key: "ArrowUp" });
    await act(async () => vi.advanceTimersByTime(50));
    expect(textarea().value).toBe("old queued prompt");

    rerender(<Harness sessionId={sessionId} queueClearState="pending" />);
    fireEvent.change(textarea(), { target: { value: "edited queued prompt" } });
    advance(250);
    expect(stored(sessionId)).toBe("original draft");
    unmount();
    expect((await mountSession(sessionId)).textarea().value).toBe("original draft");
  });
});

it.each([false, true])(
  "keeps the switch-agent recap across remount (another Session opens a dialog: %s)",
  async (other) => {
    const primer = Promise.withResolvers<Response>();
    const primerStarted = Promise.withResolvers<void>();
    onTestFinished(async () => {
      await act(async () =>
        primer.resolve(Response.json({ primer: "Prior conversation", unprocessed_prompt: "Finish the task" })),
      );
      consumePendingSwitchAgent("sess");
      consumePendingSwitchAgent("other");
    });
    const originalFetch = globalThis.fetch;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (url === "/api/acp/agents")
          return Response.json([
            { name: "claude", description: "Claude", command: "claude-agent-acp" },
            { name: "codex", description: "Codex", command: "codex-acp" },
          ]);
        if (url.endsWith("/acp/switch-agent"))
          return Response.json({
            session_id: "sess",
            agent: "codex",
            before_seq: 41,
            switch_seq: 42,
            status: "switched",
          });
        if (url.endsWith("/acp/context-primer?before_seq=41")) {
          primerStarted.resolve();
          return primer.promise;
        }
        return originalFetch(url, init);
      }),
    );
    const enqueuePrompt = vi.fn();
    const original = mount({ enqueuePrompt });
    act(() => requestSwitchAgent("sess"));
    fireEvent.click(await screen.findByRole("button", { name: "Switch to codex" }));
    await primerStarted.promise;
    expect(screen.queryByTestId("switch-agent-modal")).toBeNull();
    original.unmount();
    const replacement = mount({ currentAgent: "codex", enqueuePrompt });
    if (other) act(() => requestSwitchAgent("other"));
    fireEvent.change(replacement.textarea(), { target: { value: "My draft" } });
    await act(async () =>
      primer.resolve(Response.json({ primer: "Prior conversation", unprocessed_prompt: "Finish the task" })),
    );
    await waitFor(() => expect(replacement.textarea().value).toContain("Prior conversation"));
    expect(replacement.textarea().value).toContain("Finish the task");
    expect(replacement.textarea().value).toMatch(/\[MY NEXT REQUEST\]\nFinish the task\n\nMy draft$/);
    expect(getPendingSwitchAgent()).toBe(other ? "other" : null);
    expect(enqueuePrompt).not.toHaveBeenCalled();
    replacement.unmount();
    expect(localStorage.getItem("acp:draft:sess")).toContain("Prior conversation");
  },
);

describe("file-edit notification", () => {
  it("appends an explicitly requested notice to a mounted composer without sending", async () => {
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "existing draft" } });
    act(() => requestComposerPrefill("sess", "I edited notes.txt.", "after"));
    await waitFor(() => expect(textarea().value).toBe("existing draft\n\nI edited notes.txt."));
    expect(enqueuePrompt).not.toHaveBeenCalled();
  });
  it("keeps a saved draft when a notification waits for the composer to mount", async () => {
    localStorage.setItem("acp:draft:sess", "saved draft");
    requestComposerPrefill("other", "other session", "after");
    requestComposerPrefill("sess", "I edited notes.txt.", "after");
    requestComposerPrefill("sess", "CONTEXT HANDOFF", "before");
    requestComposerPrefill("sess", "I edited readme.txt.", "after");
    requestComposerPrefill("sess", "Second recap", "before");
    const { textarea } = mount();
    await waitFor(() =>
      expect(textarea().value).toBe(
        "CONTEXT HANDOFF\n\nSecond recap\n\nsaved draft\n\nI edited notes.txt.\n\nI edited readme.txt.",
      ),
    );
  });
});

describe("dictation", () => {
  it.each(["Escape", "Stop"] as const)("keeps a recap out of an active dictation until %s", async (end) => {
    const final = Promise.withResolvers<SpeechText>();
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => () => final.promise, cancel: () => {} };
    });
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "Please" } });
    textarea().setSelectionRange(6, 6);
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const stop = await screen.findByRole("button", { name: "Stop dictating" });
    expect(textarea().value).toBe("Please fix the work tree");
    act(() => requestComposerPrefill("sess", "CONTEXT HANDOFF", "before"));
    expect(textarea().value).toBe("Please fix the work tree");
    if (end === "Escape") fireEvent.keyDown(textarea(), { key: "Escape" });
    else {
      fireEvent.click(stop);
      await act(async () => final.resolve({ ok: true, text: "fix the worktree" }));
    }
    const draft = end === "Escape" ? "Please" : "Please fix the worktree";
    await waitFor(() => expect(textarea().value).toBe(`CONTEXT HANDOFF\n\n${draft}`));
    expect(enqueuePrompt).not.toHaveBeenCalled();
  });

  it("neither Enter nor Send sends until the final text is in the field, and a sent message takes its error along", async () => {
    const finals = [
      { ok: true as const, text: "fix the worktree" },
      { ok: false as const, code: "speech_unreachable", message: "The speech server does not answer." },
    ];
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => async () => finals.shift()!, cancel: () => {} };
    });
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ isRunning: true, enqueuePrompt });
    const send = () => screen.queryByRole<HTMLButtonElement>("button", { name: /message/i });

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const stop = await screen.findByRole("button", { name: "Stop dictating" });
    expect(textarea().value).toBe("fix the work tree");
    expect(send()).toBeNull();
    fireEvent.keyDown(textarea(), { key: "Enter" });
    expect(enqueuePrompt).not.toHaveBeenCalled();
    fireEvent.click(stop);
    await waitFor(() => expect(textarea().value).toBe("fix the worktree"));
    expect(send()!.disabled).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    expect((await screen.findByRole("alert")).textContent).toContain("The speech server does not answer.");
    fireEvent.keyDown(textarea(), { key: "Enter" });
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("fix the worktree fix the work tree", undefined);
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("counts a fix once the message is accepted, also after it came back unsent", async () => {
    const status = { connection: { provider: "own" }, suggestions: { on: true, waiting: 0, phrases: [] } };
    const fetched = vi.mocked(fetch);
    fetched.mockImplementation(async () => Response.json(status));
    vi.mocked(startRecorder).mockImplementation(async ({ policy }) => {
      await policy();
      return { levels: [], stop: () => async () => ({ ok: true, text: "fix the crown job" }), cancel: () => {} };
    });
    const posted = () => fetched.mock.calls.flatMap(([, init]) => (init?.method === "POST" ? [init.body] : []));
    const composerFieldRef: { current: ComposerField | null } = { current: null };
    const { textarea } = mount({ isRunning: true, composerFieldRef });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    await waitFor(() => expect(textarea().value).toBe("fix the crown job"));
    fireEvent.change(textarea(), { target: { value: "fix the cron job" } });
    const send = () => {
      fireEvent.keyDown(textarea(), { key: "Enter" });
      return composerFieldRef.current!.sending!("fix the cron job")!;
    };
    let settle = send();
    expect(textarea().value).toBe("");
    await act(async () => {
      composerFieldRef.current!.load("fix the cron job");
      settle(null);
    });
    settle = send();
    await flush();
    expect(posted()).toEqual([]);
    await act(async () => settle("fix the cron job"));
    expect(posted()).toEqual([JSON.stringify({ fixes: [{ heard: "crown", wanted: "cron" }] })]);
  });

  it("counts fixes per message, in the text that went out", async () => {
    const status = { connection: { provider: "own" }, suggestions: { on: true, waiting: 0, phrases: [] } };
    const fetched = vi.mocked(fetch);
    fetched.mockImplementation(async () => Response.json(status));
    vi.mocked(startRecorder).mockImplementation(async ({ policy }) => {
      await policy();
      return { levels: [], stop: () => async () => ({ ok: true, text: "fix the crown job" }), cancel: () => {} };
    });
    const posted = () => fetched.mock.calls.filter(([, init]) => init?.method === "POST").length;
    const composerFieldRef: { current: ComposerField | null } = { current: null };
    const { textarea } = mount({ isRunning: true, composerFieldRef });
    const send = async () => {
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
      await waitFor(() => expect(textarea().value).toBe("fix the crown job"));
      fireEvent.change(textarea(), { target: { value: "fix the cron job" } });
      fireEvent.keyDown(textarea(), { key: "Enter" });
      return composerFieldRef.current!.sending!("fix the cron job")!;
    };
    const [first, second, edited] = [await send(), await send(), await send()];
    await act(async () => second("fix the cron job"));
    expect(posted()).toBe(1);
    await act(async () => first("fix the cron job"));
    expect(posted()).toBe(2);
    await act(async () => edited("fix the job"));
    expect(posted()).toBe(2);
  });

  it("the arrow stops and sends the final text, once it is in", async () => {
    const final = Promise.withResolvers<SpeechText>();
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => () => final.promise, cancel: () => {} };
    });
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "Please" } });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop and send" }));
    expect(screen.queryByRole("button", { name: "Stop and send" })).toBeNull();
    expect(enqueuePrompt).not.toHaveBeenCalled();
    await act(async () => final.resolve({ ok: true, text: "fix the worktree" }));
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("Please fix the worktree", undefined);
    expect(textarea().value).toBe("");
  });

  it.each([
    ["the final text fails", { ok: false, code: null, message: "No answer." }],
    ["nothing was heard", { ok: true, text: "" }],
    ["it is cancelled meanwhile", null],
  ] as [string, SpeechText | null][])("the arrow sends nothing when %s, nor does a later Stop", async (_, first) => {
    const finals = [Promise.withResolvers<SpeechText>(), Promise.withResolvers<SpeechText>()];
    const waits = finals.map(({ promise }) => promise);
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => waits.shift()!, cancel: () => {} });
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "Please" } });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop and send" }));
    if (first) await act(async () => finals[0]!.resolve(first));
    else fireEvent.click(screen.getByRole("button", { name: "Cancel dictation" }));
    expect(textarea().value).toBe("Please");

    const again = screen.queryByRole("button", { name: "Try again" });
    expect(!!again).toBe(first?.ok === false);
    if (again) fireEvent.click(again);
    else {
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    }
    await act(async () => finals[1]!.resolve({ ok: true, text: "fix the worktree" }));
    expect(textarea().value).toBe("Please fix the worktree");
    expect(enqueuePrompt).not.toHaveBeenCalled();
  });

  it("the arrow saves a recalled queued message, and there is none while a Clear holds Send off", async () => {
    vi.mocked(startRecorder).mockResolvedValue({
      levels: [],
      stop: () => async () => ({ ok: true, text: "and the lint" }),
      cancel: () => {},
    });
    const editQueuedPrompt = vi.fn(async () => true);
    const queuedPrompts = [{ id: "q1", text: "run the tests", queuedAt: "2026-06-23T00:00:00Z" }];
    const props = { isRunning: true, queuedPrompts, editQueuedPrompt };
    const { textarea, rerender } = mount(props);
    textarea().focus();
    fireEvent.keyDown(textarea(), { key: "ArrowUp" });
    await waitFor(() => expect(textarea().value).toBe("run the tests"));
    textarea().setSelectionRange(13, 13);
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop and save" }));
    await waitFor(() => expect(editQueuedPrompt).toHaveBeenCalledExactlyOnceWith("q1", "run the tests and the lint"));

    fireEvent.click(await screen.findByRole("button", { name: "Dictate" }));
    await screen.findByRole("button", { name: "Stop and send" });
    rerender(<Harness {...props} queueClearState="unconfirmed" />);
    expect(screen.queryByRole("button", { name: /^Stop and/ })).toBeNull();
    rerender(<Harness {...props} scheduled={{ prompts: [], readAt: 0, pending: true, error: "", update: vi.fn() }} />);
    expect(screen.queryByRole("button", { name: /^Stop and/ })).toBeNull();
    expect(screen.getByRole("button", { name: "Stop dictating" })).toBeTruthy();
  });

  it.each([
    ["before the press, sends its text as a new one", false, "run the tests and the lint", []],
    ["after a press that said save, keeps the text and says so", true, null, ["Queued message not saved"]],
  ] as const)("the arrow, when the recalled message was delivered %s", async (_, pressedFirst, sent, said) => {
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    onTestFinished(() => void (toastBus.handler = null));
    const final = Promise.withResolvers<SpeechText>();
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => final.promise, cancel: () => {} });
    const [enqueuePrompt, editQueuedPrompt] = [vi.fn(), vi.fn(async () => true)];
    const queuedPrompts = [{ id: "q1", text: "run the tests", queuedAt: "2026-06-23T00:00:00Z" }];
    const props = { isRunning: true, enqueuePrompt, editQueuedPrompt };
    const { textarea, rerender } = mount({ ...props, queuedPrompts });
    textarea().focus();
    fireEvent.keyDown(textarea(), { key: "ArrowUp" });
    await waitFor(() => expect(textarea().value).toBe("run the tests"));
    textarea().setSelectionRange(13, 13);
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const save = await screen.findByRole("button", { name: "Stop and save" });
    if (pressedFirst) fireEvent.click(save);
    rerender(<Harness {...props} queuedPrompts={[]} />);
    if (!pressedFirst) fireEvent.click(screen.getByRole("button", { name: "Stop and send" }));
    await act(async () => final.resolve({ ok: true, text: "and the lint" }));
    expect(enqueuePrompt.mock.calls.map(([text]) => text)).toEqual(sent ? [sent] : []);
    expect(editQueuedPrompt).not.toHaveBeenCalled();
    expect(textarea().value).toBe(sent ? "" : "run the tests and the lint");
    expect(error.mock.calls.map(([text]) => text.split(":")[0])).toEqual(said);
  });

  it("has no arrow while the text waits for the retry of a Send later", async () => {
    vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => null, cancel: () => {} });
    const attempt = { id: "a", text: "run the tests", dueAt: null, sessionId: "sess" };
    expect(saveScheduleAttempt(attempt)).toBe(true);
    onTestFinished(() => void clearScheduleAttempt(attempt));
    const { textarea } = mount();
    fireEvent.change(textarea(), { target: { value: "run the tests" } });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await screen.findByRole("button", { name: "Stop dictating" });
    expect(screen.queryByRole("button", { name: "Stop and send" })).toBeNull();
  });

  it("says so when the box closes between the arrow and the final text, and not after a plain Stop", async () => {
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    onTestFinished(() => void (toastBus.handler = null));
    for (const [button, times] of [
      ["Stop dictating", 0],
      ["Stop and send", 1],
    ] as const) {
      const final = Promise.withResolvers<SpeechText>();
      vi.mocked(startRecorder).mockResolvedValue({ levels: [], stop: () => () => final.promise, cancel: () => {} });
      const enqueuePrompt = vi.fn();
      const { rerender, unmount } = mount({ enqueuePrompt });
      fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
      fireEvent.click(await screen.findByRole("button", { name: button }));
      rerender(<Harness enqueuePrompt={enqueuePrompt} active={false} />);
      await act(async () => final.resolve({ ok: true, text: "fix the worktree" }));
      expect(enqueuePrompt).not.toHaveBeenCalled();
      expect(error).toHaveBeenCalledTimes(times);
      unmount();
    }
  });

  it("takes a press just after the recording ended by itself as the same stop", async () => {
    const final = Promise.withResolvers<SpeechText>();
    const stop = vi.fn(() => () => final.promise);
    let ended!: () => void;
    vi.mocked(startRecorder).mockImplementation(async (_options, { onEnded }) => {
      ended = onEnded;
      return { levels: [], stop, cancel: () => {} };
    });
    const enqueuePrompt = vi.fn();
    mount({ enqueuePrompt });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    const arrow = await screen.findByRole("button", { name: "Stop and send" });
    await act(async () => {
      ended();
      arrow.click();
    });
    await act(async () => final.resolve({ ok: true, text: "fix the worktree" }));
    expect(stop).toHaveBeenCalledOnce();
    expect(enqueuePrompt).toHaveBeenCalledExactlyOnceWith("fix the worktree", undefined);
  });

  it("leaves a newer draft another tab stored when dictation writes, and keeps its own text until Send", async () => {
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => null, cancel: () => {} };
    });
    const stored = () => window.localStorage.getItem("acp:draft:sess");
    const enqueuePrompt = vi.fn();
    const first = mount({ isRunning: true, enqueuePrompt });
    window.localStorage.setItem("acp:draft:sess", "theirs");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await waitFor(() => expect(first.textarea().value).toBe("fix the work tree"));
    first.unmount();
    expect(stored()).toBe("theirs");

    const second = mount({ isRunning: true, enqueuePrompt });
    await waitFor(() => expect(second.textarea().value).toBe("fix the work tree"));
    fireEvent.keyDown(second.textarea(), { key: "Enter" });
    expect(enqueuePrompt).toHaveBeenCalledWith("fix the work tree", undefined);
    second.unmount();
    expect(stored()).toBe("theirs");
    const third = mount();
    await waitFor(() => expect(third.textarea().value).toBe("theirs"));
  });

  it("stores a note that arrives after a dictated message was sent, over another tab's draft", async () => {
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => null, cancel: () => {} };
    });
    const { textarea, unmount } = mount({ isRunning: true });
    window.localStorage.setItem("acp:draft:sess", "theirs");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    fireEvent.keyDown(textarea(), { key: "Enter" });
    await waitFor(() => expect(textarea().value).toBe(""));
    act(() => requestComposerPrefill("sess", "I edited notes.txt.", "after"));
    unmount();
    expect(window.localStorage.getItem("acp:draft:sess")).toBe("I edited notes.txt.");
  });

  it("puts dictated text after a handoff recap and stores both, over another tab's draft", async () => {
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => null, cancel: () => {} };
    });
    const { textarea, rerender, unmount } = mount();
    window.localStorage.setItem("acp:draft:sess", "theirs");
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop dictating" }));
    rerender(<Harness primerPrefill={{ id: "p", text: "Go on from here." }} />);
    await waitFor(() => expect(textarea().value).toBe("Go on from here.\n\nfix the work tree"));
    unmount();
    expect(window.localStorage.getItem("acp:draft:sess")).toBe("Go on from here.\n\nfix the work tree");
  });

  it("Escape on its buttons brings the old text back, and a blocked box ends the recording with the draft kept", async () => {
    const cancel = vi.fn();
    vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
      onDraft("fix the work tree");
      return { levels: [], stop: () => null, cancel };
    });
    const { textarea, rerender } = mount();
    fireEvent.change(textarea(), { target: { value: "draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    fireEvent.keyDown(await screen.findByRole("button", { name: "Stop dictating" }), { key: "Escape" });
    expect(textarea().value).toBe("draft");

    fireEvent.click(screen.getByRole("button", { name: "Dictate" }));
    await screen.findByRole("button", { name: "Stop dictating" });
    rerender(<Harness blockedReason="Reconnecting" />);
    expect(cancel).toHaveBeenCalledTimes(2);
    expect(textarea().value).toBe("draft fix the work tree");
  });
});

it("keeps another Session's switch dialog open when a switch closed for its image build completes", async () => {
  onTestFinished(() => void consumePendingSwitchAgent("b"));
  let finishSwitch: (response: unknown) => void = () => {};
  const json = (body: unknown) => ({ ok: true, status: 200, json: async () => body });
  vi.stubGlobal(
    "fetch",
    vi.fn((url: string) => {
      if (String(url).includes("/switch-agent")) return new Promise((resolve) => (finishSwitch = resolve));
      if (String(url).startsWith("/api/acp/agents")) {
        return Promise.resolve(json([{ name: "codex", description: "Codex", command: "codex-acp" }]));
      }
      return Promise.resolve(json(String(url).startsWith("/api/agents") ? [] : { primer: "recap" }));
    }),
  );
  const view = (building: boolean) => (
    <>
      <SandboxImageBuildingContext.Provider value={building}>
        <Harness sessionId="a" />
      </SandboxImageBuildingContext.Provider>
      <Harness sessionId="b" />
    </>
  );
  const { rerender, container } = render(view(false));
  act(() => requestSwitchAgent("a"));
  const confirm = await screen.findByRole("button", { name: /^Switch to codex/i });
  await waitFor(() => expect((confirm as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(confirm);
  await screen.findByText("Switching...");
  rerender(view(true));
  await waitFor(() => expect(screen.queryByTestId("switch-agent-modal")).toBeNull());

  act(() => requestSwitchAgent("b"));
  await screen.findByTestId("switch-agent-modal");
  finishSwitch(json({ session_id: "a", agent: "codex", before_seq: 1, switch_seq: 2, status: "switched" }));

  await waitFor(() => expect(container.querySelector("textarea")!.value).toContain("CONTEXT HANDOFF"));
  await flush();
  expect(screen.queryByTestId("switch-agent-modal")).not.toBeNull();
});
