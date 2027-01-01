// @vitest-environment jsdom
//
// A bare <img src="/api/.../attachments/..."> can't carry the passphrase-mode
// device-binding header, so it renders broken. Pin that the Image part
// resolves through ArtifactImage's authenticated fetch instead (see artifactMedia.tsx).

import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import {
  AssistantRuntimeProvider,
  ThreadPrimitive,
  useExternalStoreRuntime,
  type ThreadMessageLike,
} from "@assistant-ui/react";

import { parseJsonObject } from "../../lib/acpArgs";
import { AcpPrefsProvider, type AcpPrefs } from "../../lib/acpPrefs";
import { writeClipboard } from "../../lib/clipboard";
import { messageTimeFull } from "../../lib/messageTime";
import * as openInNewTabModule from "../../lib/openInNewTab";
import type { ActivityRow, ToolCall } from "../../lib/acpTypes";
import { activityToThreadMessages, SUBAGENT_TASK_NAME, TODO_GROUP_NAME, TOOL_GROUP_NAME } from "./activityMessages";
import { DismissLabelledPromptContext, PutBackLabelledPromptContext } from "./dismissLabelledPrompt";
import { PromptActionsContext } from "./messageActions";
import { AssistantMessage, SendResultStatus, UserMessage } from "./ThreadMessages";

vi.mock("../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

vi.mock("../../lib/acpArgs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/acpArgs")>();
  return { ...actual, parseJsonObject: vi.fn(actual.parseJsonObject) };
});

const ATTACHMENT_URL = "/api/sessions/s1/acp/attachments/att1";

function Harness({ messages, isRunning = false }: { messages: ThreadMessageLike[]; isRunning?: boolean }) {
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages,
    isRunning,
    convertMessage: (m) => m,
    onNew: async () => {},
  });
  return (
    <AssistantRuntimeProvider runtime={runtime}>
      <ThreadPrimitive.Messages components={{ UserMessage, AssistantMessage }} />
    </AssistantRuntimeProvider>
  );
}

beforeEach(() => {
  vi.stubGlobal("URL", {
    createObjectURL: vi.fn(() => "blob:mock-url"),
    revokeObjectURL: vi.fn(),
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("AssistantMessage nonterminal native tool output", () => {
  it("renders streamed output after a correlated local failure without inventing a terminal", async () => {
    const at = "2026-05-12T00:00:00Z";
    const rows: ActivityRow[] = [
      { id: "prompt", kind: "user_prompt", text: "run", at },
      {
        id: "start-native-tool",
        kind: "tool_start",
        text: "Bash",
        at,
        toolCallId: "native-tool",
        tool: {
          id: "native-tool",
          name: "Bash",
          kind: "execute",
          args_preview: JSON.stringify({ command: "printf streaming" }),
          started_at: at,
        },
        output: [{ kind: "text", text: "partial native output" }],
      },
    ];
    const messages = activityToThreadMessages(rows, false);
    const parts = messages.flatMap((message) => (typeof message.content === "string" ? [] : message.content));
    const tool = parts.find((part) => part.type === "tool-call");
    expect(tool).toBeDefined();
    expect(tool && "result" in tool ? tool.result : undefined).toBeUndefined();
    const { container, rerender } = render(<Harness messages={messages} />);
    fireEvent.click(screen.getByRole("button", { name: /printf streaming/ }));
    expect(screen.getByText("partial native output")).toBeTruthy();
    expect(container.textContent).toContain("running");
    expect(screen.queryByText("done")).toBeNull();
    expect(screen.queryByText("stopped")).toBeNull();
    expect(screen.queryByText("failed")).toBeNull();
    rerender(
      <Harness
        messages={activityToThreadMessages(
          [
            ...rows,
            {
              id: "done-native-tool",
              kind: "tool_complete",
              text: "native final output",
              at,
              toolCallId: "native-tool",
            },
          ],
          false,
        )}
      />,
    );
    await waitFor(() => expect(container.textContent).toContain("native final output"));
    expect(screen.queryByText("partial native output")).toBeNull();
    expect(screen.getByText("done")).toBeTruthy();
  });
});

describe("UserMessage attachment bubble", () => {
  it("renders the image with its name and sizes, and the text, in one bubble, image first", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    const rows: ActivityRow[] = [
      {
        id: "p1",
        kind: "user_prompt",
        text: "look at this",
        at: "2026-10-06T00:00:00Z",
        attachments: [
          { id: "att1", kind: "image", mimeType: "image/png", name: "screen.png", size: 217_088, url: ATTACHMENT_URL },
        ],
      },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);

    const bubbles = container.querySelectorAll('[data-testid="user-message-bubble"]');
    expect(bubbles).toHaveLength(1);
    await waitFor(() => expect(bubbles[0]!.querySelector("img.acp-artifact-image")).not.toBeNull());
    const img = bubbles[0]!.querySelector("img.acp-artifact-image")!;
    const text = Array.from(bubbles[0]!.querySelectorAll("p")).find((p) => p.textContent === "look at this")!;
    expect(img.compareDocumentPosition(text) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(img.getAttribute("alt")).toBe("screen.png");
    const card = bubbles[0]!.querySelector('[data-testid="user-image"] figcaption')!;
    expect(card.textContent).toBe("screen.png212 KB");
    Object.defineProperties(img, { naturalWidth: { value: 390 }, naturalHeight: { value: 844 } });
    fireEvent.load(img);
    expect(card.textContent).toBe("screen.png390 × 844 · 212 KB");
  });

  it("keeps each image's own name on a Not sent row whose two images share a URL", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    // Two files with the same bytes get the same in-browser URL, and a Not sent row keeps those URLs.
    const same = { kind: "image" as const, mimeType: "image/png", size: 1_024, url: "data:image/png;base64,AAAA" };
    const rows: ActivityRow[] = [
      {
        id: "u2",
        kind: "user_prompt",
        text: "",
        at: "2026-10-06T00:00:00Z",
        notSent: true,
        attachments: [
          { ...same, id: "a", name: "before.png" },
          { ...same, id: "b", name: "after.png" },
        ],
      },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    await waitFor(() => expect(container.querySelectorAll("img.acp-artifact-image")).toHaveLength(2));
    const images = Array.from(container.querySelectorAll("img.acp-artifact-image"));
    expect(images.map((img) => img.getAttribute("alt"))).toEqual(["before.png", "after.png"]);
    const names = Array.from(container.querySelectorAll('[data-testid="user-image"] figcaption span:first-child'));
    expect(names.map((n) => n.textContent)).toEqual(["before.png", "after.png"]);
  });
});

describe("UserMessage send labels", () => {
  it.each([
    ["notSent", "Dismiss this unsent message"],
    ["unconfirmed", "Dismiss this unconfirmed message"],
    ["outcomeUnknown", "Dismiss this unknown outcome"],
  ] as const)("offers Dismiss on a %s message, for that message", (label, name) => {
    const dismiss = vi.fn();
    const rows: ActivityRow[] = [
      { id: "p0", kind: "user_prompt", text: "Sent fine", at: "2026-10-06T00:00:00Z" },
      {
        id: "p1",
        kind: "user_prompt",
        text: "Bump the changelog",
        at: "2026-10-06T00:00:01Z",
        promptSeq: 7,
        browserLabel: 3,
        [label]: true,
      },
    ];
    render(
      <DismissLabelledPromptContext.Provider value={dismiss}>
        <Harness messages={activityToThreadMessages(rows, false)} />
      </DismissLabelledPromptContext.Provider>,
    );
    expect(screen.getAllByRole("button", { name: /^Dismiss this/ })).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name }));
    expect(dismiss).toHaveBeenCalledWith("p1", 7, 3);
  });

  it("offers Put back on a Not sent message only, and says why until the message box is emptied", () => {
    let onFree = () => {};
    const putBack = vi.fn((_id: string, _attempt?: number, _label?: number | null, free?: () => void) => {
      onFree = free!;
      return "busy" as const;
    });
    const rows: ActivityRow[] = [
      { id: "p1", kind: "user_prompt", text: "Unsent", at: "2026-10-06T00:00:00Z", promptSeq: 7, notSent: true },
      { id: "p2", kind: "user_prompt", text: "Unconfirmed", at: "2026-10-06T00:00:01Z", unconfirmed: true },
    ];
    render(
      <PutBackLabelledPromptContext.Provider value={putBack}>
        <Harness messages={activityToThreadMessages(rows, false)} />
      </PutBackLabelledPromptContext.Provider>,
    );
    const button = screen.getByRole("button", { name: "Put this unsent message back in the message box" });
    expect(screen.getAllByRole("button", { name: /^Put this/ })).toHaveLength(1);
    fireEvent.click(button);
    expect(putBack).toHaveBeenCalledWith("p1", 7, undefined, expect.any(Function));
    const status = screen.getByTestId("user-message-put-back-status");
    expect(status.textContent).toBe("Empty the message box to put this back");
    act(() => onFree());
    expect(status.textContent).toBe("");
  });

  it("marks a resent message beside its copy button after a moment, and offers no second Send again", async () => {
    vi.useFakeTimers();
    onTestFinished(() => vi.useRealTimers());
    const rows: ActivityRow[] = ["Check the logs", "Check the config"].map((text, i): ActivityRow => ({
      id: `p${i}`,
      kind: "user_prompt",
      text,
      at: `2026-10-06T00:00:0${i}Z`,
    }));
    const actions = { edit: vi.fn(() => "put" as const), resend: vi.fn(), resending: ["p1"] };
    render(
      <PromptActionsContext.Provider value={actions}>
        <Harness messages={activityToThreadMessages(rows, false)} />
      </PromptActionsContext.Provider>,
    );
    act(() => vi.advanceTimersByTime(399));
    expect(screen.queryByTestId("user-message-sending-again-mark")).toBeNull();
    act(() => vi.advanceTimersByTime(1));
    vi.useRealTimers();
    const marks = screen.getAllByTestId("user-message-sending-again");
    expect(marks.map((m) => [m.textContent, m.getAttribute("role")])).toEqual([
      ["", "status"],
      ["Sending again", "status"],
    ]);
    const root = document.querySelector(`[aria-describedby="${marks[1]!.id}"]`);
    expect(root?.textContent).toContain("Check the config");
    // Beside the copy button of the message it belongs to, and silent: the status line speaks for it.
    const mark = screen.getByTestId("user-message-sending-again-mark");
    expect(mark.closest(".acp-copy-row")?.querySelector('[aria-label="Copy prompt"]')).not.toBeNull();
    expect(root?.contains(mark)).toBe(true);
    expect(mark.getAttribute("aria-hidden")).toBe("true");
    fireEvent.contextMenu(screen.getByText("Check the config"));
    await screen.findByTestId("message-menu-edit");
    expect(screen.queryByTestId("message-menu-resend")).toBeNull();
  });

  it.each([
    ["notSent", "Refused (400): <b>prompt too long</b>"],
    ["unconfirmed", "Error 500: boom"],
    ["outcomeUnknown", "conversation reset outcome is unknown: reply lost"],
  ] as const)("says why under a %s label, as plain text", (label, why) => {
    const rows: ActivityRow[] = [
      { id: "p1", kind: "user_prompt", text: "Bump", at: "2026-10-06T00:00:00Z", [label]: true, sendFailure: why },
    ];
    render(<Harness messages={activityToThreadMessages(rows, false)} />);
    const reason = screen.getByTestId("user-message-send-failure");
    expect([reason.textContent, reason.children.length, reason.title]).toEqual([why, 0, why]);
    const labelLine = screen.getByTestId(
      {
        notSent: "user-message-not-sent",
        unconfirmed: "user-message-unconfirmed",
        outcomeUnknown: "user-message-outcome-unknown",
      }[label],
    );
    expect(labelLine.compareDocumentPosition(reason) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });
});

describe("UserMessage diff-comments card", () => {
  it("copies a legacy card's rebuilt prompt from the menu, as its Copy prompt does, not the sentinel", async () => {
    vi.mocked(writeClipboard).mockClear();
    const payload = {
      intro: "Take a look:",
      outro: "",
      isMultiRepo: false,
      comments: [
        { id: "c1", filePath: "src/app.ts", side: "new", startLine: 3, endLine: 3, body: "Handle the error." },
      ].map((c) => ({ ...c, capturedSnippet: "run();", createdAt: "2026-01-01T00:00:00Z" })),
    };
    const bin = String.fromCharCode(...new TextEncoder().encode(JSON.stringify(payload)));
    const text = `<!-- aoe:diff-comments:v1 ${btoa(bin)} -->\nHandle the error.\n`;
    const rows: ActivityRow[] = [{ id: "p1", kind: "user_prompt", text, at: "2026-10-06T00:00:00Z" }];
    render(<Harness messages={activityToThreadMessages(rows, false)} />);
    fireEvent.click(screen.getByRole("button", { name: "Copy prompt" }));
    fireEvent.contextMenu(screen.getByText("Handle the error."));
    fireEvent.click(await screen.findByTestId("message-menu-copy"));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledTimes(2));
    const [card, menu] = vi.mocked(writeClipboard).mock.calls.map(([copied]) => copied);
    expect(menu).toBe(card);
    expect(menu).toContain("Handle the error.");
    expect(menu).not.toContain("aoe:diff-comments");
  });
});

describe("SendResultStatus", () => {
  const sent = (id: string, label?: "notSent" | "unconfirmed", promptSeq?: number): ActivityRow => ({
    id,
    kind: "user_prompt",
    text: id,
    at: "2026-10-06T00:00:00Z",
    ...(label && { [label]: true }),
    ...(promptSeq !== undefined && { promptSeq }),
  });

  it("says nothing about rows marked before it mounted, then says when a message is marked", () => {
    const view = render(<SendResultStatus rows={[sent("old", "notSent")]} />);
    const status = screen.getByRole("status");
    expect(status.textContent).toBe("");
    view.rerender(<SendResultStatus rows={[sent("old", "notSent"), sent("new")]} />);
    expect(status.textContent).toBe("");
    view.rerender(<SendResultStatus rows={[sent("old", "notSent"), sent("new", "unconfirmed")]} />);
    expect(status.textContent).toBe("Your message may not have been sent.");
    view.rerender(
      <SendResultStatus rows={[sent("old", "notSent"), sent("new", "unconfirmed"), sent("x", "notSent")]} />,
    );
    expect(status.textContent).toBe("Your message was not sent.");
    expect(status.getAttribute("aria-live")).toBe("polite");
  });

  it("says why when the marked row carries a reason", () => {
    const view = render(<SendResultStatus rows={[sent("a")]} />);
    view.rerender(<SendResultStatus rows={[{ ...sent("a", "notSent"), sendFailure: "Refused (400): too long" }]} />);
    expect(screen.getByRole("status").textContent).toBe("Your message was not sent. Refused (400): too long");
  });

  it("announces a label the Daemon puts on a message already shown, not one in history that loads", () => {
    const unknown: ActivityRow = { ...sent("a"), outcomeUnknown: true, sendFailure: "reply lost" };
    const view = render(<SendResultStatus rows={[sent("a")]} serverRows={[]} />);
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("old", "notSent"), sent("a")]} />);
    expect(screen.getByRole("status").textContent).toBe("");
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("old", "notSent"), unknown]} />);
    expect(screen.getByRole("status").textContent).toBe("The outcome of your message is unknown. reply lost");
  });

  it("announces a refusal once when its text goes back to the composer, however late its server row comes", () => {
    const refused: ActivityRow = { ...sent("a", "notSent"), sendFailure: "too long" };
    const error = { message: "Could not send prompt (400). too long", promptId: "a" };
    const view = render(<SendResultStatus rows={[sent("a")]} serverRows={[]} />);
    const status = screen.getByRole("status");
    view.rerender(<SendResultStatus rows={[]} serverRows={[]} error={error} />);
    expect(status.textContent).toBe(error.message);
    const said = status.firstChild;
    // The reconnect replays older history and the message, first without its label.
    for (const row of [sent("a"), refused]) {
      view.rerender(<SendResultStatus rows={[]} serverRows={[sent("old", "notSent"), row]} error={error} />);
      expect(status.firstChild).toBe(said);
    }
    // The same message sent again is a new send.
    view.rerender(<SendResultStatus rows={[sent("a")]} serverRows={[sent("old", "notSent")]} />);
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("old", "notSent"), refused]} />);
    expect(status.firstChild).not.toBe(said);
    expect(status.textContent).toBe("Your message was not sent. too long");
  });

  it("announces a refusal once when its server row came first, and a later failed attempt again", () => {
    const error = { message: "Could not send prompt (400). too long", promptId: "a" };
    const view = render(<SendResultStatus rows={[sent("a")]} serverRows={[]} />);
    const status = screen.getByRole("status");
    // The Daemon stores the message before it tries to hand it over, and its row takes this one's place.
    const rows: ActivityRow[] = [];
    const stored = [sent("a", undefined, 4)];
    view.rerender(<SendResultStatus rows={rows} serverRows={stored} />);
    expect(status.textContent).toBe("");
    view.rerender(<SendResultStatus rows={rows} serverRows={stored} error={error} />);
    expect(status.textContent).toBe(error.message);
    const said = status.firstChild;
    view.rerender(<SendResultStatus rows={rows} serverRows={[sent("old", "notSent", 1), sent("a", "notSent", 4)]} />);
    expect(status.firstChild).toBe(said);
    // The queue sends it again under its id, and that attempt fails too.
    view.rerender(<SendResultStatus rows={rows} serverRows={[sent("old", "notSent", 1), sent("a", "notSent", 9)]} />);
    expect(status.firstChild).not.toBe(said);
    expect(status.textContent).toBe("Your message was not sent.");
  });

  it("announces the label of a message sent here that a reconnect brings back", () => {
    const view = render(<SendResultStatus rows={[sent("a")]} serverRows={[]} />);
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("a")]} />);
    view.rerender(<SendResultStatus rows={[]} serverRows={[]} />);
    expect(screen.getByRole("status").textContent).toBe("");
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("old", "unconfirmed"), sent("a", "notSent")]} />);
    expect(screen.getByRole("status").textContent).toBe("Your message was not sent.");
    const said = screen.getByRole("status").firstChild;
    view.rerender(<SendResultStatus rows={[]} serverRows={[]} />);
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("a", "notSent")]} />);
    expect(screen.getByRole("status").firstChild).toBe(said);
  });

  it("keeps answering for the 100 messages sent here most recently", () => {
    const view = render(<SendResultStatus rows={[]} serverRows={[]} />);
    for (let i = 0; i <= 100; i++) view.rerender(<SendResultStatus rows={[sent(`m${i}`)]} serverRows={[]} />);
    const status = screen.getByRole("status");
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("m0", "notSent")]} />);
    expect(status.textContent).toBe("");
    view.rerender(<SendResultStatus rows={[]} serverRows={[sent("m0", "notSent"), sent("m100", "notSent")]} />);
    expect(status.textContent).toBe("Your message was not sent.");
  });

  it("announces a second failure with the same label as a new message", () => {
    const view = render(<SendResultStatus rows={[sent("a"), sent("b")]} />);
    const status = screen.getByRole("status");
    view.rerender(<SendResultStatus rows={[sent("a", "unconfirmed"), sent("b")]} />);
    const first = status.firstChild;
    expect(status.textContent).toBe("Your message may not have been sent.");
    view.rerender(<SendResultStatus rows={[sent("a", "unconfirmed"), sent("b", "unconfirmed")]} />);
    expect(screen.getByRole("status")).toBe(status);
    expect(status.textContent).toBe("Your message may not have been sent.");
    expect(status.firstChild).not.toBe(first);
  });
});

describe("UserMessage image click", () => {
  it("expands the attachment in an overlay and closes on Escape or backdrop click", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    const { container } = render(
      <Harness messages={[{ role: "user", content: [{ type: "image", image: ATTACHMENT_URL }] }]} />,
    );
    await waitFor(() => expect(container.querySelector("img.acp-artifact-image")).not.toBeNull());
    expect(screen.queryByTestId("image-lightbox")).toBeNull();

    const thumb = container.querySelector("img.acp-artifact-image")!.closest("button")!;
    fireEvent.click(thumb);
    expect(screen.getByTestId("image-lightbox").querySelector("img")?.getAttribute("src")).toBe("blob:mock-url");
    // Focus moves to the close button and Tab cannot reach the thread behind it.
    const close = screen.getByRole("button", { name: "Close image" });
    expect(document.activeElement).toBe(close);
    expect(fireEvent.keyDown(document, { key: "Tab" })).toBe(false);

    // The app dispatches global shortcuts from a document capture listener; it must not see keys while the modal is open.
    const globalShortcut = vi.fn();
    document.addEventListener("keydown", globalShortcut, true);
    fireEvent.keyDown(document, { key: "`", code: "Backquote", ctrlKey: true });
    expect(globalShortcut).not.toHaveBeenCalled();

    fireEvent.keyDown(document, { key: "Escape" });
    document.removeEventListener("keydown", globalShortcut, true);
    expect(screen.queryByTestId("image-lightbox")).toBeNull();
    expect(document.activeElement).toBe(thumb);

    fireEvent.click(thumb);
    fireEvent.click(screen.getByRole("button", { name: "Close image" }));
    expect(screen.queryByTestId("image-lightbox")).toBeNull();
    expect(document.activeElement).toBe(thumb);

    fireEvent.click(container.querySelector("img.acp-artifact-image")!);
    fireEvent.click(screen.getByTestId("image-lightbox"));
    expect(screen.queryByTestId("image-lightbox")).toBeNull();
  });
});

describe("UserMessage file attachment", () => {
  it("shares the bubble with the text and opens through the authenticated opener", () => {
    const open = vi.spyOn(openInNewTabModule, "openInNewTab").mockResolvedValue({ ok: true });
    const rows: ActivityRow[] = [
      {
        id: "p2",
        kind: "user_prompt",
        text: "see doc",
        at: "2026-10-06T00:00:00Z",
        attachments: [
          { id: "att2", kind: "resource", mimeType: "application/pdf", name: "spec.pdf", size: 1, url: "/api/f/att2" },
        ],
      },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    const bubble = container.querySelector('[data-testid="user-message-bubble"]')!;
    expect(bubble.textContent).toContain("spec.pdf");
    expect(bubble.textContent).toContain("see doc");

    fireEvent.click(screen.getByText("spec.pdf"));
    expect(open).toHaveBeenCalledWith("/api/f/att2", "spec.pdf");
  });
});

describe("UserMessage plugin origin", () => {
  const at = "2026-10-06T00:00:00Z";
  const prompt = (id: string, originPlugin?: string, originSession?: string): ActivityRow => ({
    id,
    kind: "user_prompt",
    text: `text ${id}`,
    at,
    ...(originPlugin ? { originPlugin } : {}),
    ...(originSession ? { originSession } : {}),
  });

  it("labels a plugin-sent prompt with its sender and leaves a typed one unlabelled", () => {
    const { container } = render(
      <Harness
        messages={activityToThreadMessages(
          [prompt("typed"), prompt("sent", "cron"), prompt("peer", undefined, "0123456789abcdef")],
          false,
        )}
      />,
    );
    const labels = container.querySelectorAll('[data-testid="user-message-origin"]');
    expect(labels).toHaveLength(2);
    expect(labels[0]!.textContent).toBe("Sent by plugin cron");
    expect(labels[1]!.textContent).toBe("Sent by session 01234567");
    expect(container.querySelector('[data-testid="user-message-origin-link"]')?.getAttribute("href")).toBe(
      "/session/0123456789abcdef",
    );
    expect(container.textContent).toContain("text sent");
    expect(container.textContent).toContain("text typed");
  });
});

describe("AssistantMessage thinking", () => {
  it("renders summarized thinking collapsed ahead of the reply", () => {
    const rows: ActivityRow[] = [
      { id: "thought-1", kind: "thinking", text: "Weighing PINEAPPLE-7", at: "2026-10-06T00:00:00Z" },
      { id: "msg-2", kind: "message", text: "Done.", at: "2026-10-06T00:00:00Z" },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    const details = container.querySelector("details");
    expect(details).not.toBeNull();
    expect(details!.open).toBe(false);
    expect(details!.querySelector("summary")?.textContent).toBe("Thinking");
    expect(details!.textContent).toContain("PINEAPPLE-7");
    const reply = screen.getByText("Done.");
    expect(details!.compareDocumentPosition(reply) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });
});

describe("AssistantMessage group parts", () => {
  const at = "2026-05-12T00:00:00Z";
  const start = (id: string, tool: Partial<ToolCall> = {}): ActivityRow => ({
    id: `start-${id}`,
    kind: "tool_start",
    text: "Read",
    at,
    toolCallId: id,
    tool: { id, name: "Read", kind: "read", args_preview: "{}", started_at: at, ...tool },
  });
  const todo = (id: string) =>
    start(id, { name: "TodoWrite", kind: "think", args_preview: JSON.stringify({ todos: [] }) });
  const task = start("task-1", { name: "Task", kind: "think", args_preview: '{"description":"go"}' });
  const child = (id: string) => start(id, { parent_tool_call_id: "task-1" });

  const note = "The agent did not share this reply.";
  const done = (id: string, fields: Partial<ActivityRow> = {}): ActivityRow => ({
    id: `done-${id}`,
    kind: "tool_complete",
    text: "ok",
    at,
    toolCallId: id,
    ...fields,
  });
  const show = (rows: ActivityRow[]) =>
    render(
      <Harness
        messages={activityToThreadMessages([...rows, { id: "m1", kind: "message", text: "Done.", at }], false)}
      />,
    );

  it("counts withheld replies on a folded todo group and marks the one snapshot when expanded", () => {
    const { container } = show([
      ...["td1", "td2", "td3"].map((id) =>
        start(id, { kind: "other", args_preview: '{"todos":[]}', tool_presentation: { role: "todo_list" } }),
      ),
      done("td1"),
      done("td2", { text: note, outputRedacted: true }),
      done("td3"),
    ]);
    expect(container.textContent).toContain("1 reply withheld");
    expect(screen.queryByText(note)).toBeNull();
    fireEvent.click(screen.getByText("updated 3 times"));
    expect(container.textContent).not.toContain("1 reply withheld");
    const cards = [...container.querySelectorAll('[data-tool-id="td1"], [data-tool-id="td2"], [data-tool-id="td3"]')];
    const [first, second, third] = cards as [Element, Element, Element];
    expect(cards).toHaveLength(3);
    const shown = screen.getByText(note);
    expect(first.contains(shown)).toBe(false);
    expect(second.compareDocumentPosition(shown) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(third.compareDocumentPosition(shown) & Node.DOCUMENT_POSITION_PRECEDING).toBeTruthy();
  });

  it.each([true, false])("an async launch shows a withheld reply (%s) and still runs", (outputRedacted) => {
    const { container } = show([task, done("task-1", { text: note, asyncSubagent: true, outputRedacted })]);
    expect(screen.queryAllByText(note)).toHaveLength(outputRedacted ? 1 : 0);
    expect(container.textContent).toMatch(/running/i);
  });

  it.each<[string, string, ActivityRow[]]>([
    ["tool group", TOOL_GROUP_NAME, [start("t1"), start("t2"), start("t3")]],
    ["todo group", TODO_GROUP_NAME, [todo("td1"), todo("td2"), todo("td3")]],
    ["subagent", SUBAGENT_TASK_NAME, [task, child("c1"), child("c2")]],
    [
      "async subagent",
      SUBAGENT_TASK_NAME,
      [
        task,
        { id: "done-task-1", kind: "tool_complete", text: "launched", at, toolCallId: "task-1", asyncSubagent: true },
      ],
    ],
  ])("does not re-parse an unchanged %s payload when the message re-renders", (_label, toolName, tools) => {
    const messages = (reply: string) =>
      activityToThreadMessages(
        [{ id: "u1", kind: "user_prompt", text: "go", at }, ...tools, { id: "m1", kind: "message", text: reply, at }],
        false,
      );
    const groupArgs = messages("a")
      .flatMap((m) => m.content as { toolName?: string; argsText?: string }[])
      .find((p) => p.toolName === toolName)?.argsText;
    expect(groupArgs).toBeTruthy();
    const groupParses = () => vi.mocked(parseJsonObject).mock.calls.filter(([s]) => s === groupArgs).length;

    const { rerender, getByText } = render(<Harness messages={messages("a")} />);
    const afterMount = groupParses();
    expect(afterMount).toBeGreaterThan(0);
    // A streaming reply grows the text part while the group's payload stays the same.
    rerender(<Harness messages={messages("a longer reply")} />);
    getByText("a longer reply");
    expect(groupParses()).toBe(afterMount);
  });
});

describe("AssistantMessage sync Task prompt", () => {
  const at = "2026-05-12T00:00:00Z";
  const SENTINEL = "END-OF-PROMPT";
  const prompt = `${"x".repeat(20_000)}${SENTINEL}`;
  const start = (id: string, tool: Partial<ToolCall>): ActivityRow => ({
    id: `start-${id}`,
    kind: "tool_start",
    text: tool.name ?? "Read",
    at,
    toolCallId: id,
    tool: { id, name: "Read", kind: "read", args_preview: "{}", started_at: at, ...tool },
  });

  it("carries an oversized Task prompt through to the card's Input section", async () => {
    const rows: ActivityRow[] = [
      { id: "u1", kind: "user_prompt", text: "go", at },
      // The ingest cap cut `args_preview`, so only `prompt` still holds the tail.
      start("task-1", {
        name: "Task",
        kind: "think",
        args_preview: `{"prompt":"${"x".repeat(100)}\u2026[truncated]`,
        prompt,
      }),
      start("c1", { parent_tool_call_id: "task-1" }),
    ];
    const { getByRole, getAllByRole, queryByText } = render(
      <Harness messages={activityToThreadMessages(rows, false)} />,
    );
    // The header's name is "subagentTask" + a live elapsed badge, so anchor on the prefix.
    fireEvent.click(getByRole("button", { name: /^subagentTask/ }));
    // The first "Copy prompt" belongs to the user message; the card's Input section is the last.
    fireEvent.click(await waitFor(() => getAllByRole("button", { name: "Copy prompt" }).at(-1)!));
    await waitFor(() => expect(writeClipboard).toHaveBeenLastCalledWith(prompt));
    expect(queryByText("(no prompt recorded)")).toBeNull();
  });
});

describe("AssistantMessage tool output media", () => {
  const at = "2026-05-12T00:00:00Z";
  // The file-level URL stub has no constructor, which link-scheme checks need.
  beforeEach(() => vi.unstubAllGlobals());
  const rows = (output: NonNullable<ActivityRow["output"]>, kind = "other"): ActivityRow[] => [
    { id: "u1", kind: "user_prompt", text: "go", at },
    {
      id: "start-t1",
      kind: "tool_start",
      text: "Capture",
      at,
      toolCallId: "t1",
      tool: { id: "t1", name: "Capture", kind, args_preview: '{"path":"a.rs"}', started_at: at },
    },
    { id: "done-t1", kind: "tool_complete", text: "Captured", at, toolCallId: "t1", output },
  ];

  it("renders a tool result's links and embedded text under its card", () => {
    const { getByText, getByRole } = render(
      <Harness
        messages={activityToThreadMessages(
          rows([
            { kind: "resource_link", uri: "https://example.com/report", name: "Full report" },
            { kind: "resource", uri: "file:///notes.md", mime_type: "text/markdown", text: "first finding" },
          ]),
          false,
        )}
      />,
    );
    expect(getByRole("link", { name: "Full report" }).getAttribute("href")).toBe("https://example.com/report");
    getByText("first finding");
  });

  it("keeps a write's structured diff so its card expands", () => {
    const path = "/tmp/out.sh";
    const messages = activityToThreadMessages(
      [
        { id: "u1", kind: "user_prompt", text: "go", at },
        {
          id: "start-w1",
          kind: "tool_start",
          text: `Write ${path}`,
          at,
          toolCallId: "w1",
          tool: {
            id: "w1",
            name: `Write ${path}`,
            kind: "edit",
            args_preview: JSON.stringify({ file_path: path }),
            started_at: at,
            diffs: [{ path, old_text: null, new_text: "echo hi\n", created_at: at }],
          },
        },
        { id: "done-w1", kind: "tool_complete", text: "", at, toolCallId: "w1" },
      ],
      false,
    );
    const { container, getByRole } = render(<Harness messages={messages} />);
    // The card's own header, not the first button of the thread (the prompt has a copy button).
    fireEvent.click(getByRole("button", { name: /out\.sh/ }));
    expect(container.querySelector('[data-testid="string-diff"]')).not.toBeNull();
  });

  it("ignores malformed carried diffs instead of crashing the card", () => {
    const messages = activityToThreadMessages(
      [
        { id: "u1", kind: "user_prompt", text: "go", at },
        {
          id: "start-w2",
          kind: "tool_start",
          text: "Write /tmp/x",
          at,
          toolCallId: "w2",
          tool: {
            id: "w2",
            name: "Write /tmp/x",
            kind: "edit",
            args_preview: JSON.stringify({ file_path: "/tmp/x", _aoe_diffs: [null, { path: 1 }] }),
            started_at: at,
          },
        },
        { id: "done-w2", kind: "tool_complete", text: "", at, toolCallId: "w2" },
      ],
      false,
    );
    const { container, queryByRole } = render(<Harness messages={messages} />);
    expect(container.textContent).toContain("/tmp/x");
    // No diff to show, so the card has no expandable header.
    expect(queryByRole("button", { name: /\/tmp\/x/ })).toBeNull();
  });
});

describe("AssistantMessage copy buttons", () => {
  const at = "2026-05-12T00:00:00Z";
  const prompt: ActivityRow = { id: "u1", kind: "user_prompt", text: "go", at };
  const reply = (id: string, text: string): ActivityRow => ({ id, kind: "message", text, at });
  const read: ActivityRow[] = [
    {
      id: "start-t1",
      kind: "tool_start",
      text: "Read",
      at,
      toolCallId: "t1",
      tool: { id: "t1", name: "Read", kind: "read", args_preview: '{"path":"a.rs"}', started_at: at },
    },
    { id: "done-t1", kind: "tool_complete", text: "fn a() {}", at, toolCallId: "t1" },
  ];
  const thread = (rows: ActivityRow[], busy = false) => activityToThreadMessages([prompt, ...rows], busy);

  beforeEach(() => {
    vi.mocked(writeClipboard).mockClear();
  });

  it("copies the text parts from the outer button, and tool calls too from its menu", () => {
    const { getByRole } = render(<Harness messages={thread([reply("m1", "before"), ...read, reply("m2", "after")])} />);
    fireEvent.click(getByRole("button", { name: "Copy message as markdown" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("before\n\nafter");

    fireEvent.click(getByRole("button", { name: "More copy options" }));
    fireEvent.click(getByRole("menuitem", { name: "Copy with tool calls" }));
    const full = vi.mocked(writeClipboard).mock.lastCall?.[0] ?? "";
    expect(full.startsWith("before\n\n")).toBe(true);
    expect(full.endsWith("\n\nafter")).toBe(true);
    expect(full).toContain("**Read**");
    expect(full).toContain('"path": "a.rs"');
    expect(full).toContain("fn a() {}");
  });

  it.each<[string, () => HTMLElement]>([
    ["a tool card", () => screen.getAllByText(/a\.rs/)[0]!],
    ["a Thinking block", () => screen.getByText("Weighing PINEAPPLE-7")],
    ["a subagent's section", () => screen.getByTestId("subagent-detail")],
  ])("leaves a right-click or long press on %s to the browser", async (_n, target) => {
    const thought: ActivityRow = { id: "th1", kind: "thinking", text: "Weighing PINEAPPLE-7", at };
    const tool = (id: string, name: string, extra: Partial<ToolCall> = {}): ActivityRow => ({
      id: `start-${id}`,
      kind: "tool_start",
      text: name,
      at,
      toolCallId: id,
      tool: { id, name, kind: "think", args_preview: '{"description":"go"}', started_at: at, ...extra },
    });
    const task = [tool("task-1", "Task"), tool("c1", "Read", { parent_tool_call_id: "task-1" })];
    render(<Harness messages={thread([thought, reply("m1", "before"), ...read, ...task, reply("m2", "after")])} />);
    // Not prevented, and no press held: the browser's own menu and selection stay.
    expect(fireEvent.contextMenu(target())).toBe(true);
    fireEvent.touchStart(target(), { touches: [{ clientX: 1, clientY: 1 }] });
    expect(document.querySelector("[data-pressing]")).toBeNull();
    fireEvent.touchEnd(target());
    expect(screen.queryByTestId("message-menu-copy")).toBeNull();
    fireEvent.contextMenu(screen.getByText("after"));
    expect(await screen.findByTestId("message-menu-copy")).toBeTruthy();
  });
});

describe("message times", () => {
  const sentAt = new Date("2026-12-16T22:05:09Z");
  const prefs: AcpPrefs = {
    showToolDurations: true,
    wrapToolOutput: false,
    replayEvents: 0,
    compactionReminder: false,
    compactionReminderPercent: 75,
    noticeDisplay: "persistent",
    noticeTimeoutSecs: 10,
    showMessageTimes: true,
  };

  it("labels each prompt and reply, with the full date and time on hover", async () => {
    render(
      <AcpPrefsProvider value={prefs}>
        <Harness
          messages={[
            { role: "user", content: [{ type: "text", text: "hi" }], createdAt: sentAt },
            { role: "assistant", content: [{ type: "text", text: "hello" }], createdAt: sentAt },
          ]}
        />
      </AcpPrefsProvider>,
    );
    const times = screen.getAllByTestId("message-time");
    expect(times).toHaveLength(2);
    expect(times[0].getAttribute("datetime")).toBe("2026-12-16T22:05:09.000Z");
    act(() => times[0].focus());
    expect((await screen.findByRole("tooltip")).textContent).toContain(messageTimeFull(sentAt));

    // The placeholder reply shown while the agent hasn't answered yet gets no time.
    cleanup();
    render(
      <AcpPrefsProvider value={prefs}>
        <Harness isRunning messages={[{ role: "user", content: [{ type: "text", text: "hi" }], createdAt: sentAt }]} />
      </AcpPrefsProvider>,
    );
    expect(screen.getAllByTestId("message-time")).toHaveLength(1);
  });
});
