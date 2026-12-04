// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";
import type { LiveFrame } from "../../hooks/useLiveTerminal";
import { clearMobileKeyboardProxyInput, deliverMobileKeyboardProxyInput } from "../../lib/mobileKeyboardProxy";
import { MobileKeyBarContext } from "../../lib/mobileKeyBar";

const live = vi.hoisted(() => ({
  connected: true,
  frame: null as unknown,
  sendData: vi.fn<(data: string) => boolean>(() => true),
  sendPaste: vi.fn<(text: string, submit: boolean) => boolean>(() => true),
}));
vi.mock("../../hooks/useLiveTerminal", () => ({
  frameLines: (content: string) => content.split("\n"),
  useLiveTerminal: () => ({
    state: {
      connected: live.connected,
      reconnecting: false,
      retryCount: 0,
      frame: live.frame,
      reading: false,
      isOwner: true,
      ownerKnown: true,
      transport: null,
      stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
    },
    sendData: live.sendData,
    sendPaste: live.sendPaste,
    maxRetries: 5,
    manualReconnect: vi.fn(),
    claim: vi.fn(),
  }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../lib/api", () => ({
  ensureSession: async () => ({ ok: true, message: null }),
  ensureTerminal: async () => ({ ok: true }),
  isStartRefusal: () => false,
  pasteImage: vi.fn(),
}));
const pane = vi.hoisted(() => ({ focusTyping: undefined as (() => void) | undefined }));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({ focusTyping }: { focusTyping?: () => void }) => {
    pane.focusTyping = focusTyping;
    return <div data-testid="pane" />;
  },
}));

afterEach(() => {
  cleanup();
  live.frame = null;
  live.connected = true;
  live.sendData.mockClear();
  live.sendPaste.mockClear();
  localStorage.removeItem("aoe-web-settings");
  clearMobileKeyboardProxyInput();
});

const view = (session = makeSession({ status: "Running" })) => (
  <MobileKeyBarContext.Provider value="always">
    <LiveTerminalView readOnly={false} session={session} surface="agent" terminalIndex={0} />
  </MobileKeyBarContext.Provider>
);
const field = () => screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Message row title" });
const sent = () => [
  ...live.sendData.mock.calls.map(([data]) => ({ data })),
  ...live.sendPaste.mock.calls.map(([text, submit]) => ({ text, submit })),
];

/** A one-screen frame whose cursor sits at the end of `row`. */
function frameAt(row: string): LiveFrame {
  const lines = ["$ ssh build-01", row];
  return {
    content: lines.join("\n") + "\n",
    lines,
    rows: lines.length,
    history: 0,
    cursor: { x: row.length, y: 1 },
    altScreen: false,
    mouse: false,
    mouseSgr: false,
    wrapped: [],
  } as unknown as LiveFrame;
}

describe("LiveTerminalView typing field", () => {
  // (case, text in the field, key, what reaches the pane, text left in the field)
  it.each([
    {
      case: "Return sends the text and Enter",
      text: "fix the tests",
      key: {},
      pane: [{ text: "fix the tests", submit: true }],
      left: "",
    },
    { case: "Return on an empty field sends Enter", text: "", key: {}, pane: [{ data: "\r" }], left: "" },
    { case: "Shift+Return keeps the text", text: "line one", key: { shiftKey: true }, pane: [], left: "line one" },
    // Input sent before the socket opens would only queue, and a tab that turns out not to own the pane drops it.
    {
      case: "Return before the socket opens keeps the text",
      text: "early",
      key: {},
      pane: [],
      left: "early",
      connected: false,
    },
  ])("$case", async ({ text, key, pane: expected, left, connected = true }) => {
    live.connected = connected;
    render(view());
    fireEvent.change(await screen.findByRole("textbox", { name: "Message row title" }), { target: { value: text } });
    fireEvent.keyDown(field(), { key: "Enter", ...key });
    expect(sent()).toEqual(expected);
    expect(field().value).toBe(left);
    if (!connected) expect(screen.getByText("Not sent: terminal not connected.")).toBeTruthy();
  });

  it("passes Tab through only on an empty field, from the keyboard or the key row, and always sends Shift+Tab", async () => {
    render(view());
    await screen.findByRole("textbox", { name: "Message row title" });
    const rowTab = screen.getByRole("button", { name: "Tab" });
    // (case, text in the field, action, what reaches the pane)
    const cases: [string, string, () => void, string[]][] = [
      ["Tab, empty", "", () => fireEvent.keyDown(field(), { key: "Tab" }), ["\t"]],
      ["Tab, with text", "ls", () => fireEvent.keyDown(field(), { key: "Tab" }), []],
      ["key row Tab, empty", "", () => fireEvent.click(rowTab), ["\t"]],
      ["key row Tab, with text", "ls", () => fireEvent.click(rowTab), []],
      ["Shift+Tab, with text", "ls", () => fireEvent.keyDown(field(), { key: "Tab", shiftKey: true }), ["\x1b[Z"]],
    ];
    for (const [name, text, act, expected] of cases) {
      live.sendData.mockClear();
      fireEvent.change(field(), { target: { value: text } });
      act();
      expect(
        live.sendData.mock.calls.map(([d]) => d),
        name,
      ).toEqual(expected);
      expect(field().value, `${name}: the text stays`).toBe(text);
    }
  });

  it("sends a character typed with the key row's Ctrl latched as the chord, not into the field", async () => {
    render(view());
    await screen.findByRole("textbox", { name: "Message row title" });
    fireEvent.click(screen.getByRole("button", { name: "Ctrl" }));
    const typed = new InputEvent("beforeinput", { inputType: "insertText", data: "c", cancelable: true });
    act(() => void field().dispatchEvent(typed));
    expect(typed.defaultPrevented).toBe(true);
    expect(live.sendData.mock.calls).toEqual([["\x03"]]);
    expect(screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed")).toBe("false");
  });

  it("becomes a password field at a password prompt, keeping no text across, and returns after", async () => {
    const { rerender } = render(view());
    fireEvent.change(await screen.findByRole("textbox", { name: "Message row title" }), {
      target: { value: "sudo ls" },
    });
    live.frame = frameAt("[sudo] password for kate:");
    rerender(view());
    const secret = screen.getByLabelText<HTMLInputElement>("Password for row title");
    expect(secret.type).toBe("password");
    expect(secret.value, "the plain text doesn't cross into the password field").toBe("");
    fireEvent.change(secret, { target: { value: "hunter2" } });
    fireEvent.keyDown(secret, { key: "Enter" });
    expect(live.sendPaste.mock.calls).toEqual([["hunter2", true]]);

    fireEvent.change(screen.getByLabelText("Password for row title"), { target: { value: "unsent" } });
    live.frame = frameAt("$ ");
    rerender(view());
    expect(screen.queryByLabelText("Password for row title")).toBeNull();
    expect(field().value, "the password doesn't cross into the plain field").toBe("");
  });

  it("takes focus on a tap on the pane", async () => {
    render(view());
    await screen.findByRole("textbox", { name: "Message row title" });
    act(() => pane.focusTyping!());
    expect(document.activeElement).toBe(field());
  });

  it("takes focus from App's keyboard proxy and puts what it caught in the field, sending nothing", async () => {
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    try {
      proxy.focus();
      deliverMobileKeyboardProxyInput({ inputType: "edit", deleted: 0, data: "hello" });
      render(view());
      await screen.findByRole("textbox", { name: "Message row title" });
      expect(document.activeElement).toBe(field());
      expect(field().value).toBe("hello");
      expect(sent()).toEqual([]);
    } finally {
      proxy.remove();
    }
  });

  it("shows the ⇧Tab key unless the agent's manifest declares a mode line", async () => {
    for (const [mode_line, shown] of [
      [undefined, true],
      [false, true],
      [true, false],
    ] as const) {
      render(view(makeSession({ status: "Running", mode_line })));
      await screen.findByRole("textbox", { name: "Message row title" });
      expect(screen.queryByRole("button", { name: "Shift+Tab" }) !== null, `mode_line ${mode_line}`).toBe(shown);
      cleanup();
    }
  });
});
