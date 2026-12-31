// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";
import type { LiveFrame } from "../../hooks/useLiveTerminal";
import { HIDDEN_INPUT_SENTINEL } from "../../lib/hiddenInputDiff";
import { HOLD_REPEAT_DELAY_MS, HOLD_REPEAT_INTERVAL_MS } from "../../hooks/useHoldRepeat";
import { JOYSTICK_FIRST_REPEAT_MS } from "../../lib/arrowJoystick";
import { bindHiddenInput } from "../../lib/mobileKeyboardProxy";
import { stubMatchMedia } from "../../hooks/__tests__/fixtures";

const live = vi.hoisted(() => ({ frame: null as unknown, sent: [] as string[] }));
vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({
    state: {
      connected: true,
      reconnecting: false,
      retryCount: 0,
      frame: live.frame,
      reading: false,
      isOwner: true,
      ownerKnown: true,
      transport: null,
      stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
    },
    sendData: (data: string) => {
      live.sent.push(data);
    },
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
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({
    inputRef,
    onInputFocusChange,
    inputDescription,
  }: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    onInputFocusChange: (focused: boolean) => void;
    inputDescription?: string;
  }) => {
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
  await screen.findByRole("button", { name: TYPE });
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
    expect(screen.getByRole("button", { name: "Hide keyboard" })).toBeTruthy();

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
    const bar = screen.getByRole("button", { name: TYPE });
    act(() => bar.click());
    expect(document.activeElement).toBe(input);
  });
});

const TYPE = "Type in terminal. Opens the keyboard; keys go straight to row title";
const REPLY =
  "Reply in terminal. Opens the keyboard; keys go straight to row title. row title is waiting for your reply";

describe("LiveTerminalView typing bar", () => {
  it("opens the keyboard on a tap, steps aside for Typing in terminal, and Hide keyboard puts it away", async () => {
    const view = render(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: TYPE });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    view.rerender(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Waiting" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: REPLY });
    expect(document.activeElement, "waiting never opens the keyboard by itself").not.toBe(input);
    expect(screen.queryByRole("button", { name: "Hide keyboard" })).toBeNull();

    act(() => screen.getByRole("button", { name: REPLY }).click());
    expect(document.activeElement).toBe(input);
    const row = document.querySelector<HTMLElement>("[data-terminal-typing-bar]")!;
    expect(screen.queryByRole("button", { name: REPLY }), "the button steps aside").toBeNull();
    expect(row.textContent).toBe("Typing in terminalCompose");
    expect(input.getAttribute("aria-description")).toBe("Message row title");
    act(() => screen.getByRole("button", { name: "Hide keyboard" }).click());
    expect(document.activeElement).not.toBe(input);
    expect(screen.queryByRole("button", { name: "Hide keyboard" })).toBeNull();
    expect(screen.getByRole("button", { name: REPLY })).toBeTruthy();
  });
});

/** A one-screen frame whose cursor sits at the end of `row`, the last line; `wrapAt` soft-wraps `row` there. */
function frameAt(row: string, cursor = true, wrapAt?: number): LiveFrame {
  const lines = ["$ ssh build-01", ...(wrapAt ? [row.slice(0, wrapAt), row.slice(wrapAt)] : [row])];
  return {
    content: lines.join("\n") + "\n",
    lines,
    rows: lines.length,
    history: 0,
    cursor: cursor ? { x: lines.at(-1)!.length, y: lines.length - 1 } : null,
    altScreen: false,
    mouse: false,
    mouseSgr: false,
    wrapped: wrapAt ? [1] : [],
  } as unknown as LiveFrame;
}

describe("LiveTerminalView Compose at a password prompt", () => {
  afterEach(() => {
    live.frame = null;
  });

  const compose = () =>
    within(document.querySelector<HTMLElement>("[data-terminal-typing-bar]")!).queryByRole("button", {
      name: "Compose",
    });

  it("hides Compose at the prompt, holds through a frame without a cursor, and brings it back after", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="paired-host"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    await screen.findByRole("button", { name: TYPE });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    expect(compose()).not.toBeNull();

    live.frame = frameAt("[sudo] password for kate:");
    input.value = HIDDEN_INPUT_SENTINEL + "sudo ls";
    rerender(view());
    expect(compose(), "at the prompt").toBeNull();
    expect(input.value, "the textarea drops what was typed").toBe(HIDDEN_INPUT_SENTINEL);

    live.frame = frameAt("[sudo] password for kate:", false);
    rerender(view());
    expect(compose(), "a frame without a reliable cursor keeps the last answer").toBeNull();

    input.value = HIDDEN_INPUT_SENTINEL + "hunter2";
    live.frame = frameAt("$ ");
    rerender(view());
    expect(compose(), "leaving the prompt").not.toBeNull();
    expect(input.value, "leaving drops the textarea's copy").toBe(HIDDEN_INPUT_SENTINEL);
  });

  it("judges the whole wrapped line at the cursor, so a command echoed there that ends like a prompt hides Compose until the line changes", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="paired-host"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    await screen.findByRole("button", { name: TYPE });
    const cases: [string, string, number | undefined, boolean][] = [
      ["a prompt wrapped over two rows", "Enter passphrase for key '/home/dev/.ssh/id_ed25519':", 40, true],
      ["a command echoed at the cursor ending in password:", "$ echo password:", undefined, true],
      ["the same line once it changes", "$ echo password: x", undefined, false],
    ];
    for (const [name, row, wrapAt, hidden] of cases) {
      live.frame = frameAt(row, true, wrapAt);
      rerender(view());
      expect(compose() === null, name).toBe(hidden);
    }
  });

  it("sends a composition open when a prompt appears before dropping the textarea's copy", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="paired-host"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    await screen.findByRole("button", { name: TYPE });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    const deliver = vi.fn(() => true);
    const unbind = bindHiddenInput(input, deliver, "test");
    try {
      live.frame = frameAt("$ echo ");
      rerender(view());
      input.dispatchEvent(new CompositionEvent("compositionstart"));
      input.value = HIDDEN_INPUT_SENTINEL + "日本";
      input.dispatchEvent(new InputEvent("input", { isComposing: true }));
      live.frame = frameAt("$ echo password:");
      rerender(view());
      expect(compose(), "at the prompt").toBeNull();
      expect(input.value, "kept while composing").toBe(HIDDEN_INPUT_SENTINEL + "日本");
      input.dispatchEvent(new CompositionEvent("compositionend", { data: "日本" }));
      expect(deliver.mock.calls).toEqual([[{ inputType: "edit", deleted: 0, data: "日本" }]]);
      expect(input.value, "dropped once sent").toBe(HIDDEN_INPUT_SENTINEL);
    } finally {
      unbind();
    }
  });

  it.each([
    ["the foreground terminal drops App's proxy copy too", true, HIDDEN_INPUT_SENTINEL],
    ["a background terminal leaves App's proxy to the foreground one", false, HIDDEN_INPUT_SENTINEL + "sudo ls"],
  ])("at the prompt, %s", async (name, active, proxyAfter) => {
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.appendChild(proxy);
    try {
      const view = () => (
        <LiveTerminalView
          readOnly={false}
          active={active}
          session={makeSession({ status: "Running" })}
          surface="paired-host"
          terminalIndex={0}
        />
      );
      const { rerender } = render(view());
      await screen.findByRole("button", { name: TYPE });
      const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
      proxy.value = HIDDEN_INPUT_SENTINEL + "sudo ls";
      input.value = HIDDEN_INPUT_SENTINEL + "sudo ls";
      live.frame = frameAt("[sudo] password for kate:");
      rerender(view());
      expect(input.value, `${name}: its own textarea`).toBe(HIDDEN_INPUT_SENTINEL);
      expect(proxy.value, `${name}: App's proxy`).toBe(proxyAfter);
    } finally {
      proxy.remove();
    }
  });
});

describe("LiveTerminalView key row", () => {
  it("a Backspace hold on a terminal that goes inactive stops, and its release sends nothing", async () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: ["backspace"] }));
    const view = (active: boolean) => (
      <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} active={active} />
    );
    const { rerender } = render(view(true));
    const back = await screen.findByRole("button", { name: "Backspace" });
    live.sent.length = 0;
    vi.useFakeTimers();
    try {
      fireEvent.pointerDown(back);
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS + HOLD_REPEAT_INTERVAL_MS));
      const before = live.sent.length;
      expect(before, "the hold repeats while active").toBeGreaterThan(0);
      rerender(view(false));
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INTERVAL_MS * 3));
      fireEvent.pointerUp(back);
      fireEvent.click(back, { detail: 1 });
      expect(live.sent.length, "sends after the terminal went inactive").toBe(before);
    } finally {
      vi.useRealTimers();
      localStorage.removeItem("aoe-web-settings");
    }
  });
});

describe("LiveTerminalView arrow joystick in the bottom row", () => {
  const pads = () => [...document.querySelectorAll("[data-arrow-joystick]")];

  it("a drag held on a terminal that goes inactive stops repeating", async () => {
    const view = (active: boolean) => (
      <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} active={active} />
    );
    const { rerender } = render(view(true));
    await screen.findByRole("button", { name: TYPE });
    const pad = pads()[0]!;
    live.sent.length = 0;
    vi.useFakeTimers();
    try {
      fireEvent.pointerDown(pad, { pointerId: 1, isPrimary: true, clientX: 100, clientY: 100 });
      fireEvent.pointerMove(pad, { pointerId: 1, isPrimary: true, clientX: 130, clientY: 100 });
      act(() => vi.advanceTimersByTime(JOYSTICK_FIRST_REPEAT_MS));
      expect(live.sent, "the drag repeats while active").toEqual(["\x1b[C", "\x1b[C"]);
      rerender(view(false));
      act(() => vi.advanceTimersByTime(2000));
      expect(live.sent, "nothing after the terminal went inactive").toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("LiveTerminalView Ctrl while typing", () => {
  it("clears a latched Ctrl when the OS dismisses the soft keyboard or the terminal blurs", async () => {
    const vv = stubViewport();
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    await screen.findByRole("button", { name: TYPE });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
      raiseKeyboard(vv, input);
      fireEvent.click(screen.getByRole("button", { name: "Ctrl" }));
      expect(screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed")).toBe("true");

      act(() => {
        vv.height = FULL_HEIGHT;
        vv.dispatchEvent(new Event("resize"));
        vi.advanceTimersByTime(1000);
      });
      expect(document.activeElement, "OS dismiss keeps focus").toBe(input);
      expect(screen.queryByRole("button", { name: "Ctrl" }), "OS dismiss").toBeNull();
      act(() => {
        vv.height = KEYBOARD_UP_HEIGHT;
        vv.dispatchEvent(new Event("resize"));
        vi.advanceTimersByTime(1000);
      });
      expect(screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed"), "after OS dismiss").toBe(
        "false",
      );

      fireEvent.click(screen.getByRole("button", { name: "Ctrl" }));
      act(() => input.blur());
      expect(screen.queryByRole("button", { name: "Ctrl" }), "blur").toBeNull();
      fireEvent.click(screen.getByRole("button", { name: TYPE }));
      expect(screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed"), "after blur").toBe("false");
    } finally {
      vi.useRealTimers();
    }
  });
});
