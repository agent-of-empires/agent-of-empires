// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import {
  AssistantRuntimeProvider,
  ComposerPrimitive,
  useExternalStoreRuntime,
  type ThreadMessageLike,
} from "@assistant-ui/react";

import { requestComposerPrefill } from "../../lib/composerPrefill";
import type { PluginUiEntry } from "../../lib/api";
import type { PromptAttachmentInput, QueuedPrompt } from "../../lib/acpTypes";
import { buildSkillIndex, type SkillIndex } from "../../lib/skillProvenance";
import type { ComposerField } from "./composerField";
import { Composer } from "./Composer";

const { skillIndexRef, entriesRef } = vi.hoisted(() => ({
  skillIndexRef: { current: { labelsByKey: new Map<string, Set<string>>() } as SkillIndex },
  entriesRef: { current: [] as PluginUiEntry[] },
}));
vi.mock("../../hooks/useSkillIndex", () => ({ useSkillIndex: () => skillIndexRef.current }));
vi.mock("../../lib/pluginUiContext", () => ({
  usePluginUiEntries: () => entriesRef.current,
  usePluginUiPoke: () => vi.fn(),
  usePluginUiRefreshing: () => false,
  usePluginUiRevision: () => 0,
}));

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
        availableModes={[]}
        currentModeId={null}
        legacyMode="Default"
        configOptions={[]}
        pendingConfigOption={null}
        setConfigOption={() => {}}
        sessionUsage={null}
        availableCommands={[]}
        connected
        turnActive={isRunning}
        enqueuePrompt={() => {}}
        queueClearState={null}
        resumeAfterClear={() => {}}
        promptCapabilities={null}
        pendingAttachments={[]}
        setPendingAttachments={() => {}}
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
      json: async () => (String(url).startsWith("/api/agents") ? [] : { files: [] }),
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
  it("opens voice mode from the microphone only where the browser can listen", () => {
    const onOpenVoice = vi.fn();
    // jsdom has no Web Speech API, so the microphone needs one to appear.
    const globals = window as unknown as { SpeechRecognition?: unknown };
    globals.SpeechRecognition = function () {};
    try {
      const { unmount } = render(<Harness onOpenVoice={onOpenVoice} />);
      fireEvent.click(screen.getByRole("button", { name: "Voice mode" }));
      expect(onOpenVoice).toHaveBeenCalledTimes(1);
      unmount();

      render(<Harness />);
      expect(screen.queryByRole("button", { name: "Voice mode" })).toBeNull();
      cleanup();
    } finally {
      delete globals.SpeechRecognition;
    }

    render(<Harness onOpenVoice={onOpenVoice} />);
    expect(screen.queryByRole("button", { name: "Voice mode" })).toBeNull();
  });

  it("enables Send only for non-whitespace text", () => {
    const { textarea } = mount();
    const send = screen.getByRole("button", { name: "Send message" }) as HTMLButtonElement;
    expect(send.disabled).toBe(true);
    fireEvent.change(textarea(), { target: { value: "hello" } });
    expect(send.disabled).toBe(false);
    fireEvent.change(textarea(), { target: { value: "   " } });
    expect(send.disabled).toBe(true);
  });

  it("announces a reason that appears or changes from a status region that stays mounted", () => {
    const { rerender } = render(<Harness />);
    const status = screen.getByRole("status");
    expect(status.textContent).toBe("");
    rerender(<Harness sendReason="Sends when Claude Code starts." />);
    expect(screen.getByRole("status")).toBe(status);
    expect(status.textContent).toBe("Sends when Claude Code starts.");
    rerender(<Harness sendReason={null} />);
    expect([screen.getByRole("status") === status, status.textContent]).toEqual([true, ""]);
  });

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
    ["a stopped Session", false],
    ["a running turn", true],
  ] as const)("promises no later send with the Daemon unreachable, on %s", (_label, isRunning) => {
    const { textarea } = mount({ isRunning, connected: false, serverDown: true });
    fireEvent.change(textarea(), { target: { value: "hello" } });
    const send = screen.getByRole<HTMLButtonElement>("button", { name: "Send message" });
    expect([send.disabled, send.title]).toEqual([false, "Can't reach the Daemon right now."]);
    expect(screen.queryByTestId("composer-reason")).toBeNull();
  });

  it("says under the field what Send will do, as Send's name and its tooltip once there is text, and still sends", () => {
    const enqueuePrompt = vi.fn();
    const reason = "Claude Code is stopped: Send starts it, then sends.";
    const { textarea } = mount({ sendReason: reason, enqueuePrompt });
    const line = screen.getByTestId("composer-reason");
    const send = screen.getByRole("button", { name: reason }) as HTMLButtonElement;
    // The name already says it, so Send isn't also described by the line.
    expect([
      line.textContent,
      textarea().getAttribute("aria-describedby"),
      send.hasAttribute("aria-describedby"),
    ]).toEqual([reason, line.id, false]);
    expect(send.title).toBe("Type a message to send");
    fireEvent.change(textarea(), { target: { value: "hello" } });
    expect([send.disabled, send.title]).toEqual([false, reason]);
    fireEvent.click(send);
    expect(enqueuePrompt).toHaveBeenCalledWith("hello", undefined);
  });

  it.each(["text edited", "text restored", "file replaced", "view covered", "page left", "Clear unconfirmed"] as const)(
    "keeps a waiting draft when the %s",
    (changed) => {
      const enqueuePrompt = vi.fn();
      const file = { kind: "image" as const, mimeType: "image/png", name: "draft.png", dataB64: "AQID" };
      const props = {
        enqueuePrompt,
        pendingAttachments: [file],
        setPendingAttachments: vi.fn(),
        queueClearState: "pending" as const,
      };
      const { textarea, rerender } = mount(props);
      fireEvent.change(textarea(), { target: { value: "waiting draft" } });
      fireEvent.click(screen.getByRole("button", { name: "Send message" }));
      expect(textarea().value).toBe("waiting draft");

      if (changed === "text edited" || changed === "text restored") {
        fireEvent.change(textarea(), { target: { value: "new draft" } });
        if (changed === "text restored") fireEvent.change(textarea(), { target: { value: "waiting draft" } });
      } else if (changed === "file replaced") {
        props.pendingAttachments = [{ ...file }];
        rerender(<Harness {...props} />);
      } else if (changed === "view covered") {
        rerender(<Harness {...props} active={false} />);
      } else if (changed === "page left") {
        fireEvent(window, new Event("pagehide"));
      } else {
        rerender(<Harness {...props} queueClearState="unconfirmed" />);
        expect(screen.getByText(/Clear is unconfirmed/).closest('[role="status"]')).not.toBeNull();
        fireEvent.submit(textarea().form!);
      }

      rerender(<Harness {...props} active queueClearState={null} />);
      expect(textarea().value).toBe(changed === "text edited" ? "new draft" : "waiting draft");
      expect(enqueuePrompt).not.toHaveBeenCalled();
      expect(props.setPendingAttachments).not.toHaveBeenCalled();
    },
  );

  it("keeps a waiting draft when Clear settles while a selected file still loads", async () => {
    const readAsDataURL = FileReader.prototype.readAsDataURL;
    let finishReading!: () => void;
    vi.spyOn(FileReader.prototype, "readAsDataURL").mockImplementation(function (this: FileReader, file) {
      finishReading = () => readAsDataURL.call(this, file);
    });
    const props = {
      enqueuePrompt: vi.fn(),
      setPendingAttachments: vi.fn(),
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
    expect(textarea().value).toBe("waiting draft");
  });

  it.each([
    [{ amount: 0.42, currency: "USD" }, 120_000, "60%"],
    [null, 50_000, "25%"],
  ])("exposes usage and optional spend in the hint and tooltip (cost %o)", (cost, used, pct) => {
    mount({ sessionUsage: { used, size: 200_000, cost } });
    const spend = new Intl.NumberFormat(undefined, { style: "currency", currency: "USD" }).format(0.42);
    const hint = screen.getByLabelText(/Context window:/);
    expect(hint.textContent).toContain(pct);
    expect(hint.textContent?.includes(spend)).toBe(cost !== null);
    fireEvent.mouseEnter(hint.parentElement!);
    const tip = screen.getByRole("tooltip").textContent ?? "";
    expect(tip).toContain(used.toLocaleString());
    expect(tip).toContain(pct);
    expect(tip.includes(spend)).toBe(cost !== null);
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

  it("leaves the trailing cluster empty, so it hides, with no status and no usage", () => {
    mount();
    const trailing = screen.getByTestId("composer-trailing");
    expect(trailing.childNodes.length).toBe(0);
    expect(trailing.className).toContain("empty:hidden");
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

  it("applies each plugin draft operation id once", async () => {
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
    await waitFor(() => expect(textarea().value).toBe("hello"));
    entriesRef.current = [entry({ kind: "insert-text", id: "op-2", text: " world" })];
    rerender(<Harness />);
    await waitFor(() => expect(textarea().value).toBe("hello world"));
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

  it("shows the advertised argument hint without changing the inserted command", async () => {
    const { textarea } = mount({
      availableCommands: [
        { name: "mcp", description: "MCP servers", accepts_input: true, input_hint: "[reconnect|enable|disable]" },
        COMMANDS[1]!,
      ],
    });
    fireEvent.change(textarea(), { target: { value: "/mc" } });
    await waitFor(() => expect(option(/\/mcp/)).toHaveLength(1));
    expect(option(/\/mcp/)[0]!.textContent).toContain("[reconnect|enable|disable]");
    await pick(/\/mcp/);
    expect(textarea().value).toBe("/mcp ");
  });

  // assistant-ui marks the highlighted item with a bare `data-highlighted=""`, which a
  // `data-[highlighted=true]:` variant (`[data-highlighted="true"]`) never matches.
  it("styles the highlighted item through a variant that matches assistant-ui's attribute", async () => {
    const highlightSelectors = (el: Element) =>
      [...el.classList].flatMap((cls) => {
        const m = /^data-(?:\[([\w-]+)(?:=([^\]]+))?\]|([\w-]+)):bg-/.exec(cls);
        if (!m || (m[1] ?? m[3]) !== "highlighted") return [];
        return [m[2] === undefined ? "[data-highlighted]" : `[data-highlighted="${m[2]}"]`];
      });
    const { textarea } = mount({ availableCommands: COMMANDS });
    await typeAt(textarea(), "/", 1);
    const [first, second] = [option(/address-pr-comments/)[0]!, option(/\/help/)[0]!];
    fireEvent.mouseMove(second);
    await flush();

    expect(second.hasAttribute("data-highlighted")).toBe(true);
    const selectors = highlightSelectors(second);
    expect(selectors.length).toBeGreaterThan(0);
    for (const sel of selectors) {
      expect(second.matches(sel), `${sel} must match the highlighted item`).toBe(true);
      expect(first.matches(sel), `${sel} must not match an unhighlighted item`).toBe(false);
    }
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

  it("clears a recalled edit on acceptance while preserving newer text", async () => {
    const first = Promise.withResolvers<boolean>();
    const rejected = Promise.withResolvers<boolean>();
    const saved = Promise.withResolvers<boolean>();
    const editQueuedPrompt = vi
      .fn<ComposerProps["editQueuedPrompt"]>()
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(rejected.promise)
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
    await act(async () => saved.resolve(true));
    await waitFor(() => expect(textarea().value).toBe(""));
  });

  it("skips held rows when recalling a queued prompt", async () => {
    const { key, banner } = mountRecall({ queuedPrompts: [QUEUE[0]!, { ...QUEUE[1]!, held: true }] });
    await key("ArrowUp", "first queued");
    expect(banner()).toContain("1 of 1");
    await key("ArrowDown", "");
    expect(banner()).toBeNull();
  });

  it.each([true, false])(
    "keeps the replacement when the recalled row becomes held (active turn %s)",
    async (isRunning) => {
      const editQueuedPrompt = vi.fn();
      const enqueuePrompt = vi.fn();
      const { textarea, enter, rerender, banner } = mountRecall({ editQueuedPrompt, enqueuePrompt });
      await enter();
      fireEvent.change(textarea(), { target: { value: "replacement draft" } });
      rerender(
        <Harness
          isRunning={isRunning}
          queuedPrompts={[QUEUE[0]!, { ...QUEUE[1]!, held: true }]}
          editQueuedPrompt={editQueuedPrompt}
          enqueuePrompt={enqueuePrompt}
        />,
      );
      expect(
        screen.queryByRole("button", { name: "Save queued message" }),
        "Send doesn't offer a save it won't make",
      ).toBeNull();
      fireEvent.keyDown(textarea(), { key: "Enter" });
      await flush();
      expect(editQueuedPrompt).not.toHaveBeenCalled();
      expect(enqueuePrompt).not.toHaveBeenCalled();
      expect(textarea().value).toBe("replacement draft");
      expect(banner()).toBeNull();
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

  it.each([
    ["settles over a recalled message", true],
    ["stays unconfirmed", true],
    ["settles over a recalled message", false],
    ["stays unconfirmed", false],
  ] as const)(
    "drops the reason from Send and the line while a Clear %s, as Send is off (connected: %s)",
    async (clear, connected) => {
      const reason = "Claude Code is stopped: Send starts it, then sends.";
      const { textarea, enter, rerender } = mountRecall({ isRunning: false, sendReason: reason, connected });
      if (clear === "settles over a recalled message") {
        await enter();
        expect(screen.getByRole("button", { name: "Save queued message" })).toBeTruthy();
      } else {
        fireEvent.change(textarea(), { target: { value: "a new message" } });
        expect(screen.getByRole("button", { name: reason })).toBeTruthy();
      }
      const state = clear === "stays unconfirmed" ? "unconfirmed" : "pending";
      rerender(
        <Harness
          isRunning={false}
          connected={connected}
          queuedPrompts={QUEUE}
          sendReason={reason}
          queueClearState={state}
        />,
      );
      // Disconnected, Send's own name would promise a send on resume.
      expect(screen.getByRole<HTMLButtonElement>("button", { name: "Send message" }).disabled).toBe(true);
      expect(screen.queryByTestId("composer-reason")).toBeNull();
    },
  );

  it("exits recall, keeping the text, when the browsed entry drains", async () => {
    const { textarea, enter, banner, rerender } = mountRecall();
    await enter();
    rerender(<Harness isRunning queuedPrompts={[QUEUE[0]!]} />);
    fireEvent.keyDown(textarea(), { key: "ArrowUp" });
    await waitFor(() => expect(banner()).toBeNull());
    expect(textarea().value).toBe("second queued");
  });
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

  it("flushes a pending write on unmount", async () => {
    const { textarea, unmount } = await mountSession("sess-a");
    fireEvent.change(textarea(), { target: { value: "typed then switched" } });
    unmount();
    expect(stored("sess-a")).toBe("typed then switched");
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

describe("file-edit notification", () => {
  it("appends an explicitly requested notice to a mounted composer without sending", async () => {
    const enqueuePrompt = vi.fn();
    const { textarea } = mount({ enqueuePrompt });
    fireEvent.change(textarea(), { target: { value: "existing draft" } });
    act(() => requestComposerPrefill("sess", "I edited notes.txt."));
    await waitFor(() => expect(textarea().value).toBe("existing draft\n\nI edited notes.txt."));
    expect(enqueuePrompt).not.toHaveBeenCalled();
  });
  it("keeps a saved draft when a notification waits for the composer to mount", async () => {
    localStorage.setItem("acp:draft:sess", "saved draft");
    requestComposerPrefill("other", "other session");
    requestComposerPrefill("sess", "I edited notes.txt.");
    const { textarea } = mount();
    await waitFor(() => expect(textarea().value).toBe("saved draft\n\nI edited notes.txt."));
  });
});
