// @vitest-environment jsdom
//
// Tests for SendCommentsDialog: the three-piece compose dialog that
// forwards diff review comments to structured or terminal agents. Cover
// payload, empty/disabled state, hotkeys, and failure paths.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

import { SendCommentsDialog } from "../SendCommentsDialog";
import type { DiffComment } from "../types";

const reportTelemetrySeen = vi.fn();
vi.mock("../../../../lib/api", () => ({
  reportTelemetrySeen: (...args: unknown[]) => reportTelemetrySeen(...args),
}));

const fetchMock = vi.fn();

function comment(overrides?: Partial<DiffComment>): DiffComment {
  return {
    id: "c1",
    filePath: "src/foo.ts",
    side: "new",
    startLine: 10,
    endLine: 10,
    body: "Rename this",
    capturedSnippet: "const x = 1;",
    createdAt: "2026-01-01T00:00:00Z",
    ...overrides,
  };
}

function setup(overrides?: {
  comments?: DiffComment[];
  isMultiRepo?: boolean;
  delivery?: "structured" | "terminal";
  sendEnabled?: boolean;
  sendDisabledReason?: string;
  introDraft?: string;
  outroDraft?: string;
  clearAfterSend?: boolean;
}) {
  const onChangeIntro = vi.fn();
  const onChangeOutro = vi.fn();
  const onChangeClearAfterSend = vi.fn();
  const onClose = vi.fn();
  const onSent = vi.fn();
  const utils = render(
    <SendCommentsDialog
      sessionId="sess 1"
      delivery={overrides?.delivery ?? "structured"}
      comments={overrides?.comments ?? [comment()]}
      isMultiRepo={overrides?.isMultiRepo ?? false}
      sendEnabled={overrides?.sendEnabled ?? true}
      sendDisabledReason={overrides?.sendDisabledReason ?? "session is trashed"}
      introDraft={overrides?.introDraft ?? ""}
      outroDraft={overrides?.outroDraft ?? ""}
      clearAfterSend={overrides?.clearAfterSend ?? false}
      onChangeIntro={onChangeIntro}
      onChangeOutro={onChangeOutro}
      onChangeClearAfterSend={onChangeClearAfterSend}
      onClose={onClose}
      onSent={onSent}
    />,
  );
  return { ...utils, onChangeIntro, onChangeOutro, onChangeClearAfterSend, onClose, onSent };
}

function sendButton(container: HTMLElement): HTMLButtonElement {
  return Array.from(container.querySelectorAll("button")).find((b) =>
    /^(Send|Sending)/.test(b.textContent?.trim() ?? ""),
  ) as HTMLButtonElement;
}

beforeEach(() => {
  reportTelemetrySeen.mockClear();
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("SendCommentsDialog", () => {
  it("shows the empty-state preview and does not send when there are no comments", () => {
    const { container } = setup({ comments: [] });
    expect(container.textContent).toContain("No comments.");
    expect(sendButton(container).getAttribute("aria-disabled")).toBe("true");
    fireEvent.click(sendButton(container));
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("disables Send, exposes the reason to pointer and keyboard, and ignores clicks when sendEnabled is false", async () => {
    const { container } = setup({ sendEnabled: false, sendDisabledReason: "session is trashed" });
    const btn = sendButton(container);
    // aria-disabled keeps the reason reachable by hover and keyboard.
    expect(btn.getAttribute("aria-disabled")).toBe("true");
    expect(btn.disabled).toBe(false);

    const wrapper = btn.parentElement as HTMLElement;
    fireEvent.mouseEnter(wrapper);
    await waitFor(() => expect(document.body.textContent).toContain("session is trashed"));
    fireEvent.mouseLeave(wrapper);
    await waitFor(() => expect(document.body.textContent).not.toContain("session is trashed"));

    btn.focus();
    fireEvent.focus(btn);
    await waitFor(() => expect(document.body.textContent).toContain("session is trashed"));

    fireEvent.click(btn);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("submits the assembled prompt payload to the diff-comments endpoint and fires onSent", async () => {
    fetchMock.mockResolvedValue({ ok: true });
    const { container, onSent } = setup({
      comments: [comment({ body: "fix me" })],
      introDraft: "  hello  ",
      outroDraft: "",
    });

    fireEvent.click(sendButton(container));

    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));

    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/sessions/sess%201/acp/prompt/diff-comments");
    expect(init.method).toBe("POST");
    expect(init.headers["Content-Type"]).toBe("application/json");
    const body = JSON.parse(init.body);
    expect(body.intro).toBe("hello");
    expect(body.outro).toBe("Please address these comments.");
    expect(body.isMultiRepo).toBe(false);
    expect(body.comments).toHaveLength(1);
    expect(body.assembledMarkdown).toContain("hello");
    expect(body.assembledMarkdown).toContain("fix me");
    expect(reportTelemetrySeen).toHaveBeenCalledWith("diff_comments");
  });
  it("sends the assembled markdown to the terminal agent pane and retains comments on failure", async () => {
    fetchMock.mockResolvedValueOnce({ ok: false, status: 503, text: () => Promise.resolve("pane unavailable") });
    const { container, onSent } = setup({
      delivery: "terminal",
      comments: [comment({ body: "fix the range", startLine: 10, endLine: 12 })],
      introDraft: "Review this:",
    });
    fireEvent.click(sendButton(container));
    await waitFor(() => expect(container.textContent).toContain("pane unavailable"));
    expect(onSent).not.toHaveBeenCalled();
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/sessions/sess%201/send");
    expect(init.method).toBe("POST");
    const body = JSON.parse(init.body);
    expect(Object.keys(body)).toEqual(["message"]);
    expect(body.message).toContain("Review this:");
    expect(body.message).toContain("src/foo.ts");
    expect(body.message).toContain("lines 10-12 (new)");
    expect(body.message).toContain("fix the range");

    fetchMock.mockResolvedValueOnce({ ok: true });
    fireEvent.click(sendButton(container));
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
  });

  it("Cmd+Enter triggers a send", async () => {
    fetchMock.mockResolvedValue({ ok: true });
    const { onSent } = setup();
    fireEvent.keyDown(document, { key: "Enter", metaKey: true });
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("closes via Escape", () => {
    const { onClose } = setup();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it.each<[string, () => void, string[]]>([
    [
      "a non-ok response",
      () => fetchMock.mockResolvedValue({ ok: false, status: 500, text: () => Promise.resolve("boom") }),
      ["Failed to send (500)", "boom"],
    ],
    [
      "a JSON refusal with an empty message",
      () =>
        fetchMock.mockResolvedValue({
          ok: false,
          status: 409,
          text: () => Promise.resolve('{"message":""}'),
        }),
      ["Failed to send (409)"],
    ],
    [
      "a coded refusal with a message",
      () =>
        fetchMock.mockResolvedValue({
          ok: false,
          status: 409,
          text: () =>
            Promise.resolve(
              JSON.stringify({ error: "input_line_busy", message: "Send or clear it in the terminal, then retry." }),
            ),
        }),
      ["Send or clear it in the terminal, then retry."],
    ],
    ["a network rejection", () => fetchMock.mockRejectedValue(new Error("offline")), ["Failed to send: offline"]],
  ])("shows an error for %s without onSent or telemetry", async (_, seed, texts) => {
    seed();
    const { container, onSent } = setup();
    fireEvent.click(sendButton(container));
    await waitFor(() => expect(container.textContent).toContain(texts[0]));
    for (const t of texts) expect(container.textContent).toContain(t);
    expect(container.textContent).not.toContain("input_line_busy");
    expect(onSent).not.toHaveBeenCalled();
    expect(reportTelemetrySeen).not.toHaveBeenCalled();
  });

  it("ignores Escape while sending, and closes as soon as the failure shows", async () => {
    let finish!: (value: { ok: boolean; status: number; text: () => Promise<string> }) => void;
    fetchMock.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { container, onClose } = setup();
    fireEvent.click(sendButton(container));
    await waitFor(() => expect(sendButton(container).textContent?.trim()).toBe("Sending..."));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    finish({ ok: false, status: 500, text: () => Promise.resolve("boom") });
    await waitFor(() => {
      expect(container.textContent).toContain("Failed to send (500)");
      fireEvent.keyDown(document, { key: "Escape" });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("while sending, shows Sending..., ignores a second click and Escape", async () => {
    let resolveFetch: (v: { ok: boolean }) => void = () => {};
    fetchMock.mockReturnValue(new Promise((resolve) => (resolveFetch = resolve)));
    const { container, onSent, onClose } = setup();
    fireEvent.click(sendButton(container));
    await waitFor(() => expect(sendButton(container).textContent?.trim()).toBe("Sending..."));
    fireEvent.click(sendButton(container));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(onClose).not.toHaveBeenCalled();
    resolveFetch({ ok: true });
    await waitFor(() => expect(onSent).toHaveBeenCalledTimes(1));
  });
});
