// @vitest-environment jsdom

import type { ComponentProps, RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";
import type { SessionResponse } from "../../lib/types";
import type { TypedLineEvent } from "../../lib/typedLine";
import { stubMatchMedia } from "../../hooks/__tests__/fixtures";

const live = vi.hoisted(() => ({ connected: true }));
vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({
    state: {
      connected: live.connected,
      reconnecting: false,
      retryCount: 0,
      frame: null,
      reading: false,
      isOwner: true,
      ownerKnown: true,
      transport: null,
      stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
    },
    sendData: vi.fn(),
    sendPaste: vi.fn(),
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
const terminal = vi.hoisted(() => ({ onTyped: (_event: TypedLineEvent) => {} }));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({
    inputRef,
    onInputFocusChange,
    onTyped,
    inputDescription,
  }: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    onInputFocusChange: (focused: boolean) => void;
    onTyped: (event: TypedLineEvent) => void;
    inputDescription?: string;
  }) => {
    terminal.onTyped = onTyped;
    return (
      <textarea
        aria-label="Live terminal input"
        aria-description={inputDescription}
        ref={inputRef}
        onFocus={() => onInputFocusChange(true)}
        onBlur={() => onInputFocusChange(false)}
      />
    );
  },
}));

const FULL_HEIGHT = 800;
const KEYBOARD_UP_HEIGHT = 500;

function stubViewport() {
  const target = new EventTarget();
  const vv = Object.assign(target, { height: FULL_HEIGHT });
  Object.defineProperty(window, "visualViewport", { configurable: true, value: vv });
  return vv;
}

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
  document.dispatchEvent(new Event("visibilitychange"));
}

async function openTerminal() {
  render(<LiveTerminalView readOnly={false} session={makeSession({ id: "ios" })} surface="agent" terminalIndex={0} />);
  await screen.findByRole("button", { name: "Message row title" });
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame"] });
  return screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
}

function raiseKeyboard(vv: { height: number } & EventTarget, input: HTMLTextAreaElement) {
  act(() => {
    input.focus();
    vv.height = KEYBOARD_UP_HEIGHT;
    vv.dispatchEvent(new Event("resize"));
    vi.advanceTimersByTime(1000);
  });
}

const IPHONE_UA = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15";
const ANDROID_UA = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/130.0 Mobile Safari/537.36";

beforeEach(() => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(IPHONE_UA);
  stubMatchMedia(true, "(pointer: coarse)");
  Object.defineProperty(window, "innerHeight", { configurable: true, writable: true, value: FULL_HEIGHT });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  // @ts-expect-error cleanup
  delete window.visualViewport;
  Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
});

describe("LiveTerminalView typing bar across an iOS app switch", () => {
  // activeElement survives the switch. WebKit replays blur and focus around page deactivation, but a suspended page
  // may not see them, so both event histories must end the same way.
  it.each([
    { name: "no focus events", replay: false },
    { name: "a replayed focusout and focusin", replay: true },
  ])("offers the typing bar, and a tap focuses, after $name when the keyboard stays down", async ({ replay }) => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);
    expect(screen.getByRole("button", { name: "Close keyboard" })).toBeTruthy();

    act(() => {
      if (replay) input.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
      setVisibility("hidden");
      // No resize: viewport events can be missed while suspended.
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      if (replay) input.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).not.toBe(input);
    const bar = screen.getByRole("button", { name: "Message row title" });
    act(() => bar.click());
    expect(document.activeElement).toBe(input);
  });

  it("keeps focus when iOS restores the keyboard on return", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    act(() => {
      setVisibility("hidden");
      setVisibility("visible");
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
    expect(screen.getByRole("button", { name: "Close keyboard" })).toBeTruthy();
  });

  it("keeps focus when the keyboard comes back within the settle", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    act(() => {
      setVisibility("hidden");
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      vi.advanceTimersByTime(300);
      vv.height = KEYBOARD_UP_HEIGHT;
      vv.dispatchEvent(new Event("resize"));
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  it("waits for a viewport still moving at the settle deadline", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    const moveTo = (height: number) => {
      vv.height = height;
      vv.dispatchEvent(new Event("resize"));
    };
    act(() => {
      setVisibility("hidden");
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      vi.advanceTimersByTime(400);
      moveTo(740);
      vi.advanceTimersByTime(400);
      moveTo(KEYBOARD_UP_HEIGHT);
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  it("leaves focus alone off iOS", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ANDROID_UA);
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    act(() => {
      setVisibility("hidden");
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  it("does not release focus when the page is hidden again before the settle ends", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    act(() => {
      setVisibility("hidden");
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      vi.advanceTimersByTime(100);
      setVisibility("hidden");
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  it("does not undo a reopen tapped during the settle", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    raiseKeyboard(vv, input);

    act(() => {
      setVisibility("hidden");
      vv.height = FULL_HEIGHT;
      setVisibility("visible");
      vi.advanceTimersByTime(400);
    });
    act(() => screen.getByRole("button", { name: "Close keyboard" }).click());
    act(() => screen.getByRole("button", { name: "Message row title" }).click());
    act(() => {
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  // A hardware keyboard never occludes the viewport, so absence of occlusion says nothing about it.
  it("keeps focus when no soft keyboard was ever seen for this focus", async () => {
    const vv = stubViewport();
    const input = await openTerminal();
    act(() => input.focus());

    act(() => {
      setVisibility("hidden");
      setVisibility("visible");
      vi.advanceTimersByTime(1000);
    });

    expect(vv.height).toBe(FULL_HEIGHT);
    expect(document.activeElement).toBe(input);
    expect(screen.getByRole("button", { name: "Close keyboard" })).toBeTruthy();
  });
});

describe("LiveTerminalView typing bar", () => {
  it("says who typing goes to, and asks for a reply only while the Agent waits", async () => {
    // (case, status, surface, accessible name, waiting style)
    const cases: [
      string,
      SessionResponse["status"],
      ComponentProps<typeof LiveTerminalView>["surface"],
      string,
      boolean,
    ][] = [
      ["running agent", "Running", "agent", "Message row title", false],
      ["idle agent", "Idle", "agent", "Message row title", false],
      ["waiting agent", "Waiting", "agent", "Reply to row title. row title is waiting for your reply", true],
      ["waiting Session's paired terminal", "Waiting", "paired-host", "Message row title", false],
    ];
    for (const [name, status, surface, label, waiting] of cases) {
      render(
        <LiveTerminalView readOnly={false} session={makeSession({ status })} surface={surface} terminalIndex={0} />,
      );
      const bar = await screen.findByRole("button", { name: label });
      expect(bar.textContent, name).toBe(`❯${waiting ? "Reply to row title" : "Message row title"}`);
      expect(bar.hasAttribute("data-waiting"), name).toBe(waiting);
      cleanup();
    }
  });

  it("never opens the keyboard when the Session starts waiting, and its close button puts it away", async () => {
    const view = render(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: "Message row title" });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    view.rerender(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Waiting" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: "Reply to row title. row title is waiting for your reply" });
    expect(document.activeElement).not.toBe(input);
    expect(screen.queryByRole("button", { name: "Close keyboard" })).toBeNull();

    act(() => screen.getByRole("button", { name: /^Reply to row title/ }).click());
    expect(document.activeElement).toBe(input);
    act(() => screen.getByRole("button", { name: "Close keyboard" }).click());
    expect(document.activeElement).not.toBe(input);
    expect(screen.queryByRole("button", { name: "Close keyboard" })).toBeNull();
  });

  it("shows the typed line while the keyboard is open, keeps its name, and starts empty on each open", async () => {
    render(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    const bar = await screen.findByRole("button", { name: "Message row title" });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    const line = () => screen.queryByTestId("terminal-typing-line");
    const typed = (event: TypedLineEvent) => act(() => terminal.onTyped(event));

    act(() => bar.click());
    expect(line()?.textContent).toBe("");
    typed({ type: "edit", deleted: 0, data: "fix the tests" });
    expect(line()?.textContent).toBe("fix the tests");
    expect(line()?.getAttribute("aria-hidden"), "the focused input already reads each keystroke").toBe("true");
    expect(bar.textContent).not.toContain("Message row title");
    expect(screen.getByRole("button", { name: "Message row title" })).toBe(bar);
    typed({ type: "paste", text: "one\ntwo" });
    expect(line()?.textContent).toBe("2 lines · two");
    typed({ type: "clear" });
    expect(line()?.textContent).toBe("");

    typed({ type: "edit", deleted: 0, data: "draft" });
    act(() => screen.getByRole("button", { name: "Close keyboard" }).click());
    expect(line()).toBeNull();
    expect(bar.textContent).toBe("❯Message row title");
    act(() => bar.click());
    expect(line()?.textContent, "a reopened keyboard starts empty").toBe("");
    expect(input.getAttribute("aria-description")).toBe("Message row title");
  });

  it("keeps the typed line across a reconnect, and starts it over for another Session or after view-only", async () => {
    const view = (id: string, readOnly = false) => (
      <LiveTerminalView
        readOnly={readOnly}
        session={makeSession({ id, status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view("first"));
    const bar = await screen.findByRole("button", { name: "Message row title" });
    act(() => bar.click());
    const line = () => screen.queryByTestId("terminal-typing-line")?.textContent;
    const draft = () => act(() => terminal.onTyped({ type: "edit", deleted: 0, data: "draft" }));
    try {
      draft();
      live.connected = false;
      rerender(view("first"));
      live.connected = true;
      rerender(view("first"));
      expect(line(), "tmux keeps the line across a reconnect").toBe("draft");

      // Another Session shows its starting panel until its ensure answers, then the bar again.
      rerender(view("second"));
      await waitFor(() => expect(line(), "another Session").toBe(""));

      draft();
      rerender(view("second", true));
      rerender(view("second"));
      expect(line(), "back from view-only").toBe("");
    } finally {
      live.connected = true;
    }
  });
});
