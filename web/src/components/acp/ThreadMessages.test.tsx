// @vitest-environment jsdom
//
// A bare <img src="/api/.../attachments/..."> can't carry the passphrase-mode
// device-binding header, so it renders broken. Pin that the Image part
// resolves through ArtifactImage's authenticated fetch instead (see artifactMedia.tsx).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import {
  AssistantRuntimeProvider,
  ThreadPrimitive,
  useExternalStoreRuntime,
  type ThreadMessageLike,
} from "@assistant-ui/react";

import { parseJsonObject } from "../../lib/acpArgs";
import { writeClipboard } from "../../lib/clipboard";
import * as openInNewTabModule from "../../lib/openInNewTab";
import type { ActivityRow, ToolCall } from "../../lib/acpTypes";
import { activityToThreadMessages, SUBAGENT_TASK_NAME, TODO_GROUP_NAME, TOOL_GROUP_NAME } from "./activityMessages";
import { DismissLabelledPromptContext } from "./dismissLabelledPrompt";
import { AssistantMessage, SendResultStatus, UserMessage } from "./ThreadMessages";

vi.mock("../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

vi.mock("../../lib/acpArgs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/acpArgs")>();
  return { ...actual, parseJsonObject: vi.fn(actual.parseJsonObject) };
});

const ATTACHMENT_URL = "/api/sessions/s1/acp/attachments/att1";

function Harness({ messages }: { messages: ThreadMessageLike[] }) {
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages,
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

describe("UserMessage image part", () => {
  it("renders an attachment through authenticated fetch, never as a bare <img src>", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    const { container } = render(
      <Harness messages={[{ role: "user", content: [{ type: "image", image: ATTACHMENT_URL }] }]} />,
    );

    await waitFor(() => {
      const img = container.querySelector("img.acp-artifact-image");
      expect(img).not.toBeNull();
      expect(img?.getAttribute("src")).toBe("blob:mock-url");
    });
    expect(fetch).toHaveBeenCalledWith(ATTACHMENT_URL);
    expect(container.querySelector(`img[src="${ATTACHMENT_URL}"]`)).toBeNull();
  });
});

describe("UserMessage attachment bubble", () => {
  it("renders the image and the text in one bubble, image first", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    const rows: ActivityRow[] = [
      {
        id: "p1",
        kind: "user_prompt",
        text: "look at this",
        at: "2026-10-06T00:00:00Z",
        attachments: [{ id: "att1", kind: "image", mimeType: "image/png", url: ATTACHMENT_URL }],
      },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);

    const bubbles = container.querySelectorAll('[data-testid="user-message-bubble"]');
    expect(bubbles).toHaveLength(1);
    await waitFor(() => expect(bubbles[0]!.querySelector("img.acp-artifact-image")).not.toBeNull());
    const img = bubbles[0]!.querySelector("img.acp-artifact-image")!;
    const text = Array.from(bubbles[0]!.querySelectorAll("p")).find((p) => p.textContent === "look at this")!;
    expect(img.compareDocumentPosition(text) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });
});

describe("UserMessage send labels", () => {
  it("sets Not confirmed in the warning text colour", () => {
    const rows: ActivityRow[] = [
      { id: "p1", kind: "user_prompt", text: "Bump the changelog", at: "2026-10-06T00:00:00Z", unconfirmed: true },
    ];
    render(<Harness messages={activityToThreadMessages(rows, false)} />);
    expect(screen.getByTestId("user-message-unconfirmed").className.split(/\s+/)).toContain("text-status-warning-text");
  });

  it.each([
    ["notSent", "Dismiss this unsent message"],
    ["unconfirmed", "Dismiss this unconfirmed message"],
  ] as const)("offers Dismiss on a %s message, for that message", (label, name) => {
    const dismiss = vi.fn();
    const rows: ActivityRow[] = [
      { id: "p0", kind: "user_prompt", text: "Sent fine", at: "2026-10-06T00:00:00Z" },
      { id: "p1", kind: "user_prompt", text: "Bump the changelog", at: "2026-10-06T00:00:01Z", [label]: true },
    ];
    render(
      <DismissLabelledPromptContext.Provider value={dismiss}>
        <Harness messages={activityToThreadMessages(rows, false)} />
      </DismissLabelledPromptContext.Provider>,
    );
    expect(screen.getAllByRole("button", { name: /^Dismiss this/ })).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name }));
    expect(dismiss).toHaveBeenCalledWith("p1");
  });

  it.each([
    [1, "1 attachment wasn't kept"],
    [2, "2 attachments weren't kept"],
  ])("says when %s attachment bytes weren't kept across a reload", (count, line) => {
    const rows: ActivityRow[] = [
      {
        id: "p1",
        kind: "user_prompt",
        text: "See these",
        at: "2026-10-06T00:00:00Z",
        notSent: true,
        attachmentsNotKept: count,
      },
    ];
    render(<Harness messages={activityToThreadMessages(rows, false)} />);
    expect(screen.getByTestId("user-message-attachments-not-kept").textContent).toBe(line);
  });

  it.each([
    ["notSent", "Refused (400): <b>prompt too long</b>"],
    ["unconfirmed", "Error 500: boom"],
  ] as const)("says why under a %s label, as plain text", (label, why) => {
    const rows: ActivityRow[] = [
      { id: "p1", kind: "user_prompt", text: "Bump", at: "2026-10-06T00:00:00Z", [label]: true, sendFailure: why },
    ];
    render(<Harness messages={activityToThreadMessages(rows, false)} />);
    const reason = screen.getByTestId("user-message-send-failure");
    expect([reason.textContent, reason.children.length, reason.title]).toEqual([why, 0, why]);
    const labelLine = screen.getByTestId(label === "notSent" ? "user-message-not-sent" : "user-message-unconfirmed");
    expect(labelLine.compareDocumentPosition(reason) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });
});

describe("SendResultStatus", () => {
  const sent = (id: string, label?: "notSent" | "unconfirmed"): ActivityRow => ({
    id,
    kind: "user_prompt",
    text: id,
    at: "2026-10-06T00:00:00Z",
    ...(label && { [label]: true }),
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

describe("AssistantMessage compaction summary", () => {
  it("renders the retained summary collapsed under its own label", () => {
    const rows: ActivityRow[] = [
      {
        id: "compaction-summary-1",
        kind: "compaction_summary",
        text: "Kept **PINEAPPLE-42**",
        at: "2026-10-06T00:00:00Z",
      },
      // An empty row only anchors a summary that has not arrived yet.
      { id: "compaction-summary-2", kind: "compaction_summary", text: "", at: "2026-10-06T00:00:00Z" },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    expect(container.querySelectorAll("details")).toHaveLength(1);
    const details = container.querySelector("details");
    expect(details).not.toBeNull();
    expect(details!.open).toBe(false);
    expect(details!.querySelector("summary")?.textContent).toContain("Compaction summary");
    expect(details!.textContent).toContain("PINEAPPLE-42");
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

  it("renders each thought start as its own collapsed block", () => {
    const rows: ActivityRow[] = [
      { id: "thought-1", kind: "thinking", text: "Weighing PINEAPPLE-7", at: "2026-10-06T00:00:00Z" },
      {
        id: "thought-2",
        kind: "thinking",
        text: "Checking PINEAPPLE-8",
        at: "2026-10-06T00:00:00Z",
        messageStart: true,
      },
      { id: "msg-3", kind: "message", text: "Done.", at: "2026-10-06T00:00:00Z" },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    const blocks = container.querySelectorAll("details");
    expect(blocks).toHaveLength(2);
    expect(blocks[0].open).toBe(false);
    expect(blocks[1].open).toBe(false);
    expect(blocks[0].textContent).toContain("PINEAPPLE-7");
    expect(blocks[1].textContent).toContain("PINEAPPLE-8");
  });
});

describe("AssistantMessage table copy across an interrupted turn", () => {
  const at = "2026-05-12T00:00:00Z";
  const CUT_OFF = "| a | b |\n|---|---|\n| 1 | 2";
  const thread = (busy: boolean) =>
    activityToThreadMessages(
      [
        { id: "u1", kind: "user_prompt", text: "go", at },
        { id: "m1", kind: "message", text: CUT_OFF, at },
      ],
      busy,
    );

  it("offers no copy while the turn runs, then copies the received rows once it stops mid-row", async () => {
    const { container, rerender, getByRole, queryByRole } = render(<Harness messages={thread(true)} />);
    // The display has caught up with everything received, so only the running turn withholds the copy.
    await waitFor(() => expect(container.querySelector("tbody td:last-child")?.textContent).toBe("2"));
    expect(queryByRole("button", { name: /copy table/i })).toBeNull();

    rerender(<Harness messages={thread(false)} />);
    fireEvent.click(getByRole("button", { name: "Copy table as markdown" }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(CUT_OFF));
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

  it("renders adjacent thoughts inside a group as separate Thinking blocks", () => {
    const thought = (id: string, text: string): ActivityRow => ({ id, kind: "thinking", text, at, messageStart: true });
    const rows: ActivityRow[] = [
      { id: "u1", kind: "user_prompt", text: "go", at },
      start("t1"),
      thought("th1", "first thought"),
      thought("th2", "second thought"),
      start("t2"),
      { id: "m1", kind: "message", text: "Done.", at },
    ];
    const { container } = render(<Harness messages={activityToThreadMessages(rows, false)} />);
    fireEvent.click(screen.getByText("2 actions"));
    const blocks = [...container.querySelectorAll("details")].filter(
      (d) => d.querySelector("summary")?.textContent === "Thinking",
    );
    expect(blocks.map((d) => d.textContent)).toEqual(["Thinkingfirst thought", "Thinkingsecond thought"]);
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

  it.each([
    ["with child cards", true],
    ["without any", false],
  ])("renders a subagent parent's own media under its card %s", (_name, withChild) => {
    const tool = (id: string, extra: Partial<ToolCall> = {}) => ({
      id,
      name: "Task",
      kind: "think",
      args_preview: '{"description":"go"}',
      started_at: at,
      ...extra,
    });
    const link = { kind: "resource_link" as const, uri: "https://example.com/report", name: "Full report" };
    const subagentRows: ActivityRow[] = [
      { id: "u1", kind: "user_prompt", text: "go", at },
      { id: "start-task-1", kind: "tool_start", text: "Task", at, toolCallId: "task-1", tool: tool("task-1") },
      ...(withChild
        ? ([
            {
              id: "start-c1",
              kind: "tool_start",
              text: "Read",
              at,
              toolCallId: "c1",
              tool: tool("c1", { name: "Read", kind: "read", parent_tool_call_id: "task-1" }),
            },
            { id: "done-c1", kind: "tool_complete", text: "ok", at, toolCallId: "c1" },
          ] as ActivityRow[])
        : []),
      { id: "done-task-1", kind: "tool_complete", text: "done", at, toolCallId: "task-1", output: [link] },
    ];
    const { getByRole } = render(<Harness messages={activityToThreadMessages(subagentRows, false)} />);
    expect(getByRole("link", { name: "Full report" }).getAttribute("href")).toBe("https://example.com/report");
  });

  it("renders an inline image result", () => {
    const { getByAltText } = render(
      <Harness
        messages={activityToThreadMessages(rows([{ kind: "image", mime_type: "image/png", data: "AAAA" }]), false)}
      />,
    );
    expect(getByAltText("tool output image (image/png)").getAttribute("src")).toBe("data:image/png;base64,AAAA");
  });

  it("keeps a Read's image result inside its card, collapsed until opened", () => {
    const { queryByAltText, getByAltText, getByRole } = render(
      <Harness
        messages={activityToThreadMessages(
          rows([{ kind: "image", mime_type: "image/png", data: "AAAA" }], "read"),
          false,
        )}
      />,
    );
    expect(queryByAltText("tool output image (image/png)")).toBeNull();
    fireEvent.click(getByRole("button", { name: /read/i }));
    expect(getByAltText("tool output image (image/png)").closest("[data-tool-id]")).not.toBeNull();
  });

  it("expands an inline image result in the lightbox", () => {
    const { getByAltText } = render(
      <Harness
        messages={activityToThreadMessages(rows([{ kind: "image", mime_type: "image/png", data: "AAAA" }]), false)}
      />,
    );
    fireEvent.click(getByAltText("tool output image (image/png)"));
    expect(screen.getByTestId("image-lightbox").querySelector("img")?.getAttribute("src")).toBe(
      "data:image/png;base64,AAAA",
    );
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

  it("copies each text part's own markdown from its inner button", () => {
    const { getAllByRole, getByRole } = render(
      <Harness messages={thread([reply("m1", "**one**"), ...read, reply("m2", "two")])} />,
    );
    const buttons = getAllByRole("button", { name: "Copy text as markdown" });
    expect(buttons).toHaveLength(2);
    fireEvent.click(buttons[0]!);
    expect(writeClipboard).toHaveBeenLastCalledWith("**one**");
    fireEvent.click(buttons[1]!);
    expect(writeClipboard).toHaveBeenLastCalledWith("two");
    // The last part has no row of its own: its button sits in the message footer.
    expect(buttons[0]!.closest(".group")!.querySelectorAll(".acp-copy-reveal")).toHaveLength(2);
    const footer = buttons[1]!.closest(".acp-copy-reveal");
    expect(footer?.contains(getByRole("button", { name: "Copy message as markdown" }))).toBe(true);
  });

  it("copies a write's carried diff with its tool call, though its text result is empty", () => {
    const path = "/tmp/out.sh";
    const messages = activityToThreadMessages(
      [
        prompt,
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
    const { getByRole } = render(<Harness messages={messages} />);
    fireEvent.click(getByRole("button", { name: "More copy options" }));
    fireEvent.click(getByRole("menuitem", { name: "Copy with tool calls" }));
    const copied = vi.mocked(writeClipboard).mock.lastCall?.[0] ?? "";
    expect(copied).toContain(`**Write ${path}**`);
    expect(copied).toContain(`\`\`\`diff\n--- /dev/null\n+++ ${path}\n`);
    expect(copied).toContain("\n+echo hi\n");
    expect(copied).not.toContain("_aoe_diffs");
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

  it("offers one button and no menu for a lone text part, since the two would copy the same thing", () => {
    const { getByRole, queryByRole } = render(<Harness messages={thread([reply("m1", "plain")])} />);
    expect(getByRole("button", { name: "Copy message as markdown" })).toBeTruthy();
    expect(queryByRole("button", { name: "More copy options" })).toBeNull();
    expect(queryByRole("button", { name: "Copy text as markdown" })).toBeNull();
  });

  it("copies what has arrived while the message runs, per part once a tool call ends the first", () => {
    const { getByRole, getAllByRole, queryByRole, rerender } = render(
      <Harness messages={thread([reply("m1", "half")], true)} />,
    );
    expect(queryByRole("button", { name: "Copy text as markdown" })).toBeNull();
    fireEvent.click(getByRole("button", { name: "Copy message as markdown" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("half");

    rerender(<Harness messages={thread([reply("m1", "half"), ...read, reply("m2", "more")], true)} />);
    const inner = getAllByRole("button", { name: "Copy text as markdown" });
    expect(inner).toHaveLength(2);
    fireEvent.click(inner[1]!);
    expect(writeClipboard).toHaveBeenLastCalledWith("more");
  });

  it("copies the text of a prompt that also carries an attachment, from under the shared bubble", () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, blob: async () => new Blob(["x"]) }));
    const { getByRole, getByTestId } = render(
      <Harness
        messages={[
          {
            role: "user",
            content: [
              { type: "text", text: "look at **this**" },
              { type: "image", image: "/api/sessions/s1/acp/attachments/att1" },
            ],
          },
        ]}
      />,
    );
    expect(getByTestId("user-message-bubble")).toBeTruthy();
    fireEvent.click(getByRole("button", { name: "Copy prompt" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("look at **this**");
  });

  it("copies a user prompt's raw markdown from the footer under its bubble", () => {
    const { getByRole } = render(
      <Harness messages={[{ role: "user", content: [{ type: "text", text: "do **this**\nand that" }] }]} />,
    );
    fireEvent.click(getByRole("button", { name: "Copy prompt" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("do **this**\nand that");
  });
});
