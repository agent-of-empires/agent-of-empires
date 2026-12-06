// @vitest-environment jsdom

import type { ComponentProps, RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";
import type { SessionResponse } from "../../lib/types";
import type { TypedLineEvent } from "../../lib/typedLine";
import type { LiveFrame } from "../../hooks/useLiveTerminal";
import { HIDDEN_INPUT_SENTINEL } from "../../lib/hiddenInputDiff";
import { textWidth } from "../../lib/liveTermLines";
import { MobileKeyBarContext, type MobileKeyBar } from "../../lib/mobileKeyBar";
import { stubMatchMedia } from "../../hooks/__tests__/fixtures";

const live = vi.hoisted(() => ({ connected: true, isOwner: true, frame: null as unknown }));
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
const terminal = vi.hoisted(() => ({
  onTyped: (_event: TypedLineEvent) => {},
  onProxyFocusChange: (_focused: boolean) => {},
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({
    inputRef,
    onInputFocusChange,
    onTyped,
    onProxyFocusChange,
    inputDescription,
  }: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    onInputFocusChange: (focused: boolean) => void;
    onTyped: (event: TypedLineEvent) => void;
    onProxyFocusChange: (focused: boolean) => void;
    inputDescription?: string;
  }) => {
    terminal.onTyped = onTyped;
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

/** A one-screen frame whose cursor sits at the end of `row`, the last line. `row` may hold hard rows split by "\n";
 *  `wrapAt` soft-wraps a single row there. */
function frameAt(row: string, cursor = true, wrapAt?: number): LiveFrame {
  const lines = ["$ ssh build-01", ...(wrapAt ? [row.slice(0, wrapAt), row.slice(wrapAt)] : row.split("\n"))];
  return {
    content: lines.join("\n") + "\n",
    lines,
    rows: lines.length,
    history: 0,
    cursor: cursor ? { x: textWidth(lines.at(-1)!), y: lines.length - 1 } : null,
    altScreen: false,
    mouse: false,
    mouseSgr: false,
    wrapped: wrapAt ? [1] : [],
  } as unknown as LiveFrame;
}

describe("LiveTerminalView typing bar at a password prompt", () => {
  afterEach(() => {
    live.frame = null;
    live.isOwner = true;
  });

  it("hides and keeps nothing typed at the prompt, holds through a frame without a cursor, and starts over after", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="paired-host"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    const bar = await screen.findByRole("button", { name: "Message row title" });
    const input = screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Live terminal input" });
    const line = () => screen.queryByTestId("terminal-typing-line")?.textContent;
    const typed = (event: TypedLineEvent) => act(() => terminal.onTyped(event));
    act(() => bar.click());
    typed({ type: "edit", deleted: 0, data: "sudo ls" });

    live.frame = frameAt("[sudo] password for kate:");
    input.value = HIDDEN_INPUT_SENTINEL + "sudo ls";
    rerender(view());
    expect(line(), "the prompt starts the line over").toBe("Hidden while a password is typed");
    expect(input.value, "the textarea drops what was typed").toBe(HIDDEN_INPUT_SENTINEL);
    typed({ type: "edit", deleted: 0, data: "hunter2" });
    typed({ type: "paste", text: "hunter2" });
    expect(screen.getByRole("button", { name: "Message row title. Typing is hidden at a password prompt" })).toBe(bar);
    expect(document.body.textContent, "typed at the prompt").not.toContain("hunter2");

    live.frame = frameAt("[sudo] password for kate:", false);
    rerender(view());
    expect(line(), "a frame without a reliable cursor keeps the mask").toBe("Hidden while a password is typed");

    input.value = HIDDEN_INPUT_SENTINEL + "hunter2";
    live.frame = frameAt("$ ");
    rerender(view());
    expect(line(), "leaving the prompt").toBe("");
    expect(input.value, "leaving drops the textarea's copy").toBe(HIDDEN_INPUT_SENTINEL);
    typed({ type: "edit", deleted: 0, data: "ls" });
    expect(line()).toBe("ls");
  });

  it("judges the whole wrapped line at the cursor, and not what the bar shows as typed", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="paired-host"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    const bar = await screen.findByRole("button", { name: "Message row title" });
    act(() => bar.click());
    const line = () => screen.queryByTestId("terminal-typing-line")?.textContent;
    // Text with a hard newline arrives as a paste, as Compose and the key row's Paste send it.
    const typed = (data: string) =>
      act(() =>
        terminal.onTyped(data.includes("\n") ? { type: "paste", text: data } : { type: "edit", deleted: 0, data }),
      );
    // (case, the cursor line as typing begins, typed, the next cursor rows, its soft-wrap column, the bar after)
    const cases: [string, string, string, string, number | undefined, string][] = [
      [
        "a prompt wrapped over two rows",
        "$ ",
        "echo password:",
        "Enter passphrase for key '/home/kate/.ssh/id_ed25519':",
        40,
        "Hidden while a password is typed",
      ],
      ["a typed line ending in password:", "$ ", "echo password:", "$ echo password:", undefined, "echo password:"],
      [
        "text typed ahead of a prompt that ends with the same text",
        "$ sudo ls",
        "word:",
        "Password:",
        undefined,
        "Hidden while a password is typed",
      ],
      [
        "a typed line after a prompt with a wide character",
        "界 $ ",
        "echo password:",
        "界 $ echo password:",
        undefined,
        "echo password:",
      ],
      [
        "a typed line after a prompt with a combining character",
        "cafe\u0301 $ ",
        "echo password:",
        "cafe\u0301 $ echo password:",
        undefined,
        "echo password:",
      ],
      // A password typed ahead under a pasted command must stay hidden; these come first, since the table stops at its
      // first failure.
      [
        "a password typed ahead under a pasted command, ending like the prompt",
        "$ ",
        "sudo ls\nword:",
        "$ sudo ls\n[sudo] Password:",
        undefined,
        "Hidden while a password is typed",
      ],
      [
        "a password typed ahead under a pasted command, equal to the whole prompt",
        "$ ",
        "su\nPassword:",
        "$ su\nPassword:",
        undefined,
        "Hidden while a password is typed",
      ],
      // A pasted line the shell shows on a row of its own draws the same frame as a password prompt under a pasted
      // command ("$ ls" / "echo password:" against "$ su" / "Password:"), so it masks.
      [
        "a hard-newline paste whose last line ends in password:",
        "$ ",
        "ls\necho password:",
        "$ ls\necho password:",
        undefined,
        "Hidden while a password is typed",
      ],
      [
        "a hard-newline paste after a continuation prompt",
        "$ ",
        "ls\necho password:",
        "$ ls\n> echo password:",
        undefined,
        "Hidden while a password is typed",
      ],
      [
        "a real prompt under a pasted command, with text pasted after it",
        "$ ",
        "sudo ls\nhunter2",
        "$ sudo ls\n[sudo] password for kate:",
        undefined,
        "Hidden while a password is typed",
      ],
    ];
    for (const [name, before, text, row, wrapAt, shown] of cases) {
      act(() => terminal.onTyped({ type: "clear" }));
      live.frame = frameAt(before);
      rerender(view());
      typed(text);
      live.frame = frameAt(row, true, wrapAt);
      rerender(view());
      expect(line(), name).toBe(shown);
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
      await screen.findByRole("button", { name: "Message row title" });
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

  it("starts the line over when another window takes control", async () => {
    const view = () => (
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />
    );
    const { rerender } = render(view());
    const bar = await screen.findByRole("button", { name: "Message row title" });
    act(() => bar.click());
    act(() => terminal.onTyped({ type: "edit", deleted: 0, data: "draft" }));
    expect(screen.queryByTestId("terminal-typing-line")?.textContent).toBe("draft");
    live.isOwner = false;
    rerender(view());
    live.isOwner = true;
    rerender(view());
    expect(screen.queryByTestId("terminal-typing-line")?.textContent).toBe("");
  });

  it("opens on typing through App's keyboard proxy, and its close button puts the proxy away", async () => {
    render(
      <LiveTerminalView
        readOnly={false}
        session={makeSession({ status: "Running" })}
        surface="agent"
        terminalIndex={0}
      />,
    );
    await screen.findByRole("button", { name: "Message row title" });
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    try {
      proxy.focus();
      act(() => terminal.onProxyFocusChange(true));
      act(() => terminal.onTyped({ type: "edit", deleted: 0, data: "hi" }));
      expect(screen.queryByTestId("terminal-typing-line")?.textContent).toBe("hi");
      act(() => screen.getByRole("button", { name: "Close keyboard" }).click());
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
      await screen.findByRole("button", { name: "Message row title" });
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
});

describe("LiveTerminalView typing bar without a key row", () => {
  it("with no keys in the row the bar keeps the bottom edge", async () => {
    localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileToolbarKeys: [] }));
    try {
      render(<LiveTerminalView readOnly={false} session={makeSession()} surface="agent" terminalIndex={0} />);
      await screen.findByRole("button", { name: "Message row title" });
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
      await screen.findByRole("button", { name: "Message row title" });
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
        await screen.findByRole("button", { name: "Message row title" });
        const row = document.querySelector("[data-terminal-toolbar]");
        expect(row !== null, name).toBe(rowShown);
        const bar = document.querySelector<HTMLElement>("[data-terminal-typing-bar]")!;
        expect(within(bar).queryByRole("button", { name: "Compose" }) !== null, `${name}: the bar's Compose`).toBe(
          !rowShown,
        );
        expect(screen.getAllByRole("button", { name: "Compose" }), `${name}: one Compose control`).toHaveLength(1);
        cleanup();
      }
    } finally {
      localStorage.removeItem("aoe-web-settings");
    }
  });
});
