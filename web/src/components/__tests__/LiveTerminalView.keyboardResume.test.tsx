// @vitest-environment jsdom

import type { ComponentProps, RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";
import type { SessionResponse } from "../../lib/types";
import type { LiveFrame } from "../../hooks/useLiveTerminal";
import { HIDDEN_INPUT_SENTINEL } from "../../lib/hiddenInputDiff";
import { HOLD_REPEAT_DELAY_MS, HOLD_REPEAT_INTERVAL_MS } from "../../hooks/useHoldRepeat";
import { JOYSTICK_FIRST_REPEAT_MS } from "../../lib/arrowJoystick";
import { bindHiddenInput } from "../../lib/mobileKeyboardProxy";
import { MobileKeyBarContext, type MobileKeyBar } from "../../lib/mobileKeyBar";
import { stubMatchMedia } from "../../hooks/__tests__/fixtures";
import { useTerminalInput } from "../live-terminal/useTerminalInput";

const live = vi.hoisted(() => ({ connected: true, isOwner: true, frame: null as unknown, sent: [] as string[] }));
vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({
    state: {
      connected: live.connected,
      reconnecting: false,
      retryCount: 0,
      frame: live.frame,
      reading: false,
      isOwner: live.isOwner,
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
const terminal = vi.hoisted(() => ({
  onProxyFocusChange: (_focused: boolean) => {},
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({
    inputRef,
    onInputFocusChange,
    onProxyFocusChange,
    inputDescription,
  }: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    onInputFocusChange: (focused: boolean) => void;
    onProxyFocusChange: (focused: boolean) => void;
    inputDescription?: string;
  }) => {
    terminal.onProxyFocusChange = onProxyFocusChange;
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
    expect(screen.getByRole("button", { name: "Hide keyboard" })).toBeTruthy();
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
    act(() => screen.getByRole("button", { name: TYPE }).click());
    act(() => {
      vi.advanceTimersByTime(1000);
    });

    expect(document.activeElement).toBe(input);
  });

  it("offers Type in one tap when iOS drops the keyboard but keeps App's proxy focused", async () => {
    const vv = stubViewport();
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    try {
      const input = await openTerminal();
      act(() => {
        proxy.focus();
        terminal.onProxyFocusChange(true);
        vv.height = KEYBOARD_UP_HEIGHT;
        vv.dispatchEvent(new Event("resize"));
        vi.advanceTimersByTime(1000);
      });

      act(() => {
        setVisibility("hidden");
        vv.height = FULL_HEIGHT;
        setVisibility("visible");
        vi.advanceTimersByTime(1000);
      });

      expect(document.activeElement).toBe(proxy);
      act(() => screen.getByRole("button", { name: TYPE }).click());
      expect(document.activeElement).toBe(input);
    } finally {
      proxy.remove();
    }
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
    expect(screen.getByRole("button", { name: "Hide keyboard" })).toBeTruthy();
  });
});

const TYPE = "Type in terminal. Opens the keyboard; keys go straight to row title";
const REPLY =
  "Reply in terminal. Opens the keyboard; keys go straight to row title. row title is waiting for your reply";

describe("LiveTerminalView typing bar", () => {
  it("says where keys go, and reads Reply in terminal only while the Agent waits, without a highlight", async () => {
    // (case, status, surface, accessible name, waiting)
    const cases: [
      string,
      SessionResponse["status"],
      ComponentProps<typeof LiveTerminalView>["surface"],
      string,
      boolean,
    ][] = [
      ["running agent", "Running", "agent", TYPE, false],
      ["idle agent", "Idle", "agent", TYPE, false],
      ["waiting agent", "Waiting", "agent", REPLY, true],
      ["waiting Session's paired terminal", "Waiting", "paired-host", TYPE, false],
    ];
    for (const [name, status, surface, label, waiting] of cases) {
      render(
        <LiveTerminalView readOnly={false} session={makeSession({ status })} surface={surface} terminalIndex={0} />,
      );
      const bar = await screen.findByRole("button", { name: label });
      expect(bar.textContent, name).toBe(waiting ? "Reply in terminal" : "Type in terminal");
      expect(bar.hasAttribute("data-waiting"), name).toBe(waiting);
      expect(bar.className, `${name}: no highlight`).not.toContain("status-waiting");
      cleanup();
    }
  });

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
    live.isOwner = true;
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

  it("opens on typing through App's keyboard proxy, and Hide keyboard puts the proxy away", async () => {
    render(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: TYPE });
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    try {
      proxy.focus();
      act(() => terminal.onProxyFocusChange(true));
      expect(screen.getByText("Typing in terminal")).toBeTruthy();
      act(() => screen.getByRole("button", { name: "Hide keyboard" }).click());
      expect(document.activeElement).not.toBe(proxy);
    } finally {
      proxy.remove();
    }
  });
});

describe("LiveTerminalView key row before the socket opens", () => {
  it("the key row is there, disabled, before the socket opens, and the typing bar sits on it", async () => {
    live.connected = false;
    try {
      const view = () => (
        <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
      );
      const { rerender } = render(view());
      await screen.findByRole("button", { name: TYPE });
      const keys = () => [...document.querySelectorAll<HTMLButtonElement>("[data-terminal-toolbar] button")];
      expect(keys().length, "key row before connect").toBeGreaterThan(0);
      expect(
        keys().every((k) => k.disabled),
        "keys disabled before connect",
      ).toBe(true);
      expect(document.querySelector("[data-terminal-typing-bar]")!.hasAttribute("data-bottom-edge")).toBe(false);
      live.connected = true;
      rerender(view());
      expect(
        keys().some((k) => k.disabled),
        "keys enabled once connected",
      ).toBe(false);
    } finally {
      live.connected = true;
    }
  });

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
  const rowEnd = () => document.querySelector("[data-terminal-typing-bar]")!.lastElementChild!;

  it("is the bottom row's last control with the keyboard closed and open, and nothing floats over the terminal", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    await screen.findByRole("button", { name: TYPE });
    expect(pads()).toHaveLength(1);
    expect(rowEnd().contains(pads()[0]!), "last with the keyboard closed").toBe(true);
    act(() => screen.getByRole("button", { name: TYPE }).click());
    screen.getByRole("button", { name: "Hide keyboard" });
    expect(pads()).toHaveLength(1);
    expect(rowEnd().contains(pads()[0]!), "last with the keyboard open").toBe(true);
    expect(within(rowEnd() as HTMLElement).getByRole("group", { name: "Arrow keys" })).toBeTruthy();
  });

  it("with the setting off, shows neither the pad nor its arrow buttons", async () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ showArrowJoystick: false }));
    try {
      render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
      await screen.findByRole("button", { name: TYPE });
      expect(pads()).toHaveLength(0);
      expect(screen.queryByRole("group", { name: "Arrow keys" })).toBeNull();
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });

  it("keeps its slot before the socket opens, with the arrow buttons disabled", async () => {
    live.connected = false;
    try {
      render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
      await screen.findByRole("button", { name: TYPE });
      expect(pads()).toHaveLength(1);
      expect(screen.getByRole("button", { name: "Up" }).getAttribute("aria-disabled")).toBe("true");
    } finally {
      live.connected = true;
    }
  });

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

describe("LiveTerminalView typing bar without a key row", () => {
  it("with no keys in the row the bar keeps the bottom edge", async () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: [] }));
    try {
      render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
      await screen.findByRole("button", { name: TYPE });
      expect(document.querySelector("[data-terminal-toolbar]")).toBeNull();
      expect(document.querySelector("[data-terminal-typing-bar]")!.hasAttribute("data-bottom-edge")).toBe(true);
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });
});

describe("LiveTerminalView key bar setting", () => {
  it("shows the key row always, or only while the keyboard is up, and the typing bar keeps the row's gap without it", async () => {
    type Step = "focus" | "keyboard up" | "keyboard down" | "proxy focus" | "proxy blur";
    // (case, Key bar, steps, key row shown)
    const cases: [string, MobileKeyBar, Step[], boolean][] = [
      ["always, keyboard down", "always", [], true],
      ["only with keyboard, keyboard down", "keyboard", [], false],
      ["only with keyboard, tapped before the keyboard reports", "keyboard", ["focus"], true],
      ["only with keyboard, keyboard up", "keyboard", ["focus", "keyboard up"], true],
      // A hardware keyboard never opens the soft one; on iOS it types through App's proxy.
      ["only with keyboard, a hardware keyboard typing through App's proxy", "keyboard", ["proxy focus"], true],
      ["only with keyboard, App's proxy loses focus", "keyboard", ["proxy focus", "proxy blur"], false],
      [
        "only with keyboard, closed by Android's back gesture with focus kept",
        "keyboard",
        ["focus", "keyboard up", "keyboard down"],
        false,
      ],
      [
        "always, closed by Android's back gesture with focus kept",
        "always",
        ["focus", "keyboard up", "keyboard down"],
        true,
      ],
    ];
    for (const [name, mode, steps, shown] of cases) {
      const vv = stubViewport();
      render(
        <MobileKeyBarContext.Provider value={mode}>
          <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
        </MobileKeyBarContext.Provider>,
      );
      await screen.findByRole("button", { name: TYPE });
      const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "requestAnimationFrame", "cancelAnimationFrame"] });
      for (const step of steps) {
        act(() => {
          if (step === "focus") input.focus();
          else if (step === "proxy focus" || step === "proxy blur") terminal.onProxyFocusChange(step === "proxy focus");
          else {
            vv.height = step === "keyboard up" ? KEYBOARD_UP_HEIGHT : FULL_HEIGHT;
            vv.dispatchEvent(new Event("resize"));
            vi.advanceTimersByTime(1000);
          }
        });
      }
      expect(document.querySelector("[data-terminal-toolbar]") !== null, name).toBe(shown);
      const bar = document.querySelector("[data-terminal-typing-bar]");
      expect(bar, name).not.toBeNull();
      expect(bar!.hasAttribute("data-bottom-edge"), `${name}: the bar holds the bottom gap`).toBe(!shown);
      cleanup();
      vi.useRealTimers();
    }
  });

  it("keeps Compose in the typing bar while a row with Compose is hidden, and leaves it to the row when shown", async () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: ["esc", "compose"] }));
    try {
      // (case, Key bar, key row shown)
      const cases: [string, MobileKeyBar, boolean][] = [
        ["only with keyboard, keyboard closed", "keyboard", false],
        ["always", "always", true],
      ];
      for (const [name, mode, rowShown] of cases) {
        render(
          <MobileKeyBarContext.Provider value={mode}>
            <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
          </MobileKeyBarContext.Provider>,
        );
        await screen.findByRole("button", { name: TYPE });
        const row = document.querySelector("[data-terminal-toolbar]");
        expect(row !== null, name).toBe(rowShown);
        const bar = document.querySelector<HTMLElement>("[data-terminal-typing-bar]")!;
        expect(within(bar).queryByRole("button", { name: "Compose" }) !== null, `${name}: the bar's Compose`).toBe(
          !rowShown,
        );
        expect(screen.getAllByRole("button", { name: "Compose" }), `${name}: one Compose control`).toHaveLength(1);
        cleanup();
      }

      localStorage.setItem(
        "aoe-web-settings",
        JSON.stringify({
          mobileToolbarKeys: ["esc", "tab", "shift-tab", "backspace", "enter", "paste", "home", "compose"],
        }),
      );
      render(
        <MobileKeyBarContext.Provider value="always">
          <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
        </MobileKeyBarContext.Provider>,
      );
      fireEvent.click(await screen.findByRole("button", { name: TYPE }));
      const openRow = document.querySelector("[data-terminal-toolbar]");
      expect(openRow, "eight keys ending in compose, keyboard open: the row is shown").not.toBeNull();
      expect(within(openRow!).queryByRole("button", { name: "Compose" })).toBeNull();
      expect(
        within(document.querySelector("[data-terminal-typing-bar]")!).getByRole("button", { name: "Compose" }),
      ).toBeTruthy();
      expect(screen.getAllByRole("button", { name: "Compose" }), "one Compose control").toHaveLength(1);
      cleanup();
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });
});

describe("LiveTerminalView Ctrl while typing", () => {
  it("shows Ctrl after Type in terminal, and Hide keyboard clears a latch", async () => {
    localStorage.removeItem("aoe-web-settings");
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    await screen.findByRole("button", { name: TYPE });
    expect(screen.queryByRole("button", { name: "Ctrl" }), "closed").toBeNull();
    expect(screen.getByRole("button", { name: "Escape" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: TYPE }));
    const ctrl = screen.getByRole("button", { name: "Ctrl" });
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(ctrl);
    expect(ctrl.getAttribute("aria-pressed")).toBe("true");

    fireEvent.click(screen.getByRole("button", { name: "Hide keyboard" }));
    expect(screen.queryByRole("button", { name: "Ctrl" }), "hidden again").toBeNull();

    fireEvent.click(screen.getByRole("button", { name: TYPE }));
    expect(screen.getByRole("button", { name: "Ctrl" }).getAttribute("aria-pressed")).toBe("false");
  });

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

  it("keeps a latched Ctrl while the toggle stays visible", async () => {
    const vv = stubViewport();
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    fireEvent.click(await screen.findByRole("button", { name: TYPE }));
    const ctrl = screen.getByRole("button", { name: "Ctrl" });
    fireEvent.click(ctrl);
    act(() => {
      vv.height = FULL_HEIGHT;
      vv.dispatchEvent(new Event("resize"));
    });
    expect(ctrl.isConnected, "hardware keyboard").toBe(true);
    expect(ctrl.getAttribute("aria-pressed"), "hardware keyboard").toBe("true");
    cleanup();

    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: ["esc", "ctrl", "paste"] }));
    try {
      render(
        <MobileKeyBarContext.Provider value="always">
          <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
        </MobileKeyBarContext.Provider>,
      );
      const saved = await screen.findByRole("button", { name: "Ctrl" });
      fireEvent.click(saved);
      fireEvent.click(screen.getByRole("button", { name: TYPE }));
      fireEvent.click(screen.getByRole("button", { name: "Hide keyboard" }));
      const still = screen.getByRole("button", { name: "Ctrl" });
      expect(still.isConnected, "saved Ctrl in Always mode").toBe(true);
      expect(still.getAttribute("aria-pressed"), "saved Ctrl in Always mode").toBe("true");
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });

  it("sends Tab and Shift+Tab from the terminal input and leaves focus there", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    fireEvent.click(await screen.findByRole("button", { name: TYPE }));
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    expect(document.activeElement).toBe(input);
    const ctrl = screen.getByRole("button", { name: "Ctrl" });
    // Same handler MobileLiveTerminal attaches. Both chords are sent, so focus stays on the input.
    const sent: string[] = [];
    const { result, unmount } = renderHook(() =>
      useTerminalInput({
        active: true,
        inputRef: { current: input },
        ctrlActiveRef: { current: false },
        clearCtrl: () => {},
        sendData: (data) => {
          sent.push(data);
          return true;
        },
        sendPaste: () => true,
        uploadPastedImage: async () => null,
        captureWriteAdmission: () => () => true,
        onTabEscape: () => false,
      }),
    );
    const onKeyDown = (event: Event) => result.current.onKeyDown(event as KeyboardEvent);
    input.addEventListener("keydown", onKeyDown);
    try {
      for (const [shiftKey, data] of [
        [false, "\t"],
        [true, "\x1b[Z"],
      ] as const) {
        const event = new KeyboardEvent("keydown", { key: "Tab", shiftKey, bubbles: true, cancelable: true });
        input.dispatchEvent(event);
        expect(event.defaultPrevented, shiftKey ? "Shift+Tab" : "Tab").toBe(true);
        expect(document.activeElement, shiftKey ? "Shift+Tab" : "Tab").toBe(input);
        expect(sent.at(-1), shiftKey ? "Shift+Tab" : "Tab").toBe(data);
        expect(ctrl.isConnected, shiftKey ? "Shift+Tab" : "Tab").toBe(true);
      }
      expect(document.activeElement).not.toBe(ctrl);
    } finally {
      input.removeEventListener("keydown", onKeyDown);
      unmount();
    }
  });

  it("keeps a saved Ctrl-only row mounted in Always mode, and the closed default row has no Ctrl", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
    await screen.findByRole("button", { name: TYPE });
    expect(screen.queryByRole("button", { name: "Ctrl" }), "closed default").toBeNull();
    cleanup();

    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: ["ctrl"] }));
    try {
      render(
        <MobileKeyBarContext.Provider value="always">
          <LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />
        </MobileKeyBarContext.Provider>,
      );
      await screen.findByRole("button", { name: TYPE });
      const row = document.querySelector("[data-terminal-toolbar]");
      expect(row, "Ctrl-only row stays mounted").not.toBeNull();
      expect(within(row as HTMLElement).getByRole("button", { name: "Ctrl" })).toBeTruthy();
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });
});
