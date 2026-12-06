// @vitest-environment jsdom

import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MobileTerminalToolbar } from "../MobileTerminalToolbar";
import { HOLD_REPEAT_DELAY_MS, HOLD_REPEAT_INTERVAL_MS } from "../../hooks/useHoldRepeat";
import {
  DEFAULT_TOOLBAR_KEYS,
  MAX_TOOLBAR_KEYS,
  TAB_LONG_PRESS_MS,
  TOOLBAR_KEY_CATALOG,
  type ToolbarKeyId,
} from "../../lib/terminalToolbarKeys";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  delete (window as { isSecureContext?: boolean }).isSecureContext;
  delete (navigator as { clipboard?: unknown }).clipboard;
});

function secureContext(value: boolean) {
  Object.defineProperty(window, "isSecureContext", { value, configurable: true });
}

function renderToolbar(
  opts: {
    keys?: readonly ToolbarKeyId[];
    inputEl?: HTMLTextAreaElement | null;
    keyboardOpen?: boolean;
    compact?: boolean;
    secretPrompt?: boolean;
    modeLine?: boolean;
    disabled?: boolean;
  } = {},
) {
  const sendData = vi.fn<(data: string) => boolean>(() => true);
  const sendPaste = vi.fn<(text: string, submit: boolean) => boolean>(() => true);
  const onCompose = vi.fn();
  const onCtrlToggle = vi.fn();
  const toolbar = (disabled: boolean | undefined) => (
    <MobileTerminalToolbar
      captureWriteAdmission={() => () => true}
      keys={opts.keys ?? TOOLBAR_KEY_CATALOG.map((k) => k.id)}
      sendData={sendData}
      sendPaste={sendPaste}
      onCompose={onCompose}
      secretPrompt={opts.secretPrompt}
      modeLine={opts.modeLine}
      inputElRef={{ current: opts.inputEl ?? null }}
      keyboardOpen={opts.keyboardOpen ?? false}
      compact={opts.compact ?? false}
      ctrlActive={false}
      onCtrlToggle={onCtrlToggle}
      onCtrlClear={vi.fn()}
      disabled={disabled}
    />
  );
  const result = render(toolbar(opts.disabled));
  const enable = () => result.rerender(toolbar(false));
  const disable = () => result.rerender(toolbar(true));
  return { ...result, sendData, sendPaste, onCompose, onCtrlToggle, enable, disable };
}

describe("MobileTerminalToolbar keys", () => {
  it("renders the configured keys in order, Shift+Tab only without the agent's mode line, and nothing for an empty row", () => {
    const labels = () => screen.getAllByRole("button").map((b) => b.getAttribute("aria-label"));
    renderToolbar({ keys: DEFAULT_TOOLBAR_KEYS });
    expect(labels()).toEqual(["Escape", "Tab", "Shift+Tab", "Enter", "Ctrl", "Paste from clipboard"]);
    cleanup();
    renderToolbar({ keys: DEFAULT_TOOLBAR_KEYS, modeLine: true });
    expect(labels(), "with a mode line").toEqual(["Escape", "Tab", "Enter", "Ctrl", "Paste from clipboard"]);
    cleanup();
    expect(renderToolbar({ keys: ["shift-tab"], modeLine: true }).container.firstChild, "only Shift+Tab").toBeNull();
    cleanup();
    renderToolbar({ keys: ["enter", "esc"] });
    expect(screen.getAllByRole("button").map((b) => b.getAttribute("aria-label"))).toEqual(["Enter", "Escape"]);
    cleanup();
    expect(renderToolbar({ keys: [] }).container.firstChild).toBeNull();
  });

  it("disables the Compose key at a password prompt", () => {
    const { onCompose } = renderToolbar({ keys: ["compose"], secretPrompt: true });
    const compose = screen.getByRole("button", { name: "Compose" });
    expect(compose).toHaveProperty("disabled", true);
    fireEvent.click(compose);
    expect(onCompose).not.toHaveBeenCalled();
  });

  // A pointer gesture's click has detail 1; a keyboard or assistive-tech activation has 0 and always sends Tab.
  it.each([
    { case: "a tap", steps: ["down", "up", "click"], sent: ["\t"] },
    { case: "a hold", steps: ["down", "hold", "up", "click"], sent: ["\x1b[Z"] },
    { case: "a hold the browser cancels", steps: ["down", "hold", "cancel"], sent: ["\x1b[Z"] },
    { case: "a touch the browser cancels", steps: ["down", "cancel"], sent: [] },
    {
      case: "a click-only activation after a hold that ended with no click",
      steps: ["down", "hold", "up", "invoke"],
      sent: ["\x1b[Z", "\t"],
    },
    {
      case: "a click-only activation during a hold",
      steps: ["down", "hold", "invoke", "up", "click"],
      sent: ["\x1b[Z", "\t"],
    },
  ])("Tab sends Tab on a tap and Shift+Tab once held: $case", ({ steps, sent }) => {
    vi.useFakeTimers();
    const { sendData } = renderToolbar({ keys: ["tab"] });
    const tab = screen.getByRole("button", { name: "Tab" });
    for (const step of steps) {
      if (step === "down") fireEvent.pointerDown(tab);
      else if (step === "hold") act(() => vi.advanceTimersByTime(TAB_LONG_PRESS_MS));
      else if (step === "up") fireEvent.pointerUp(tab);
      else if (step === "cancel") fireEvent.pointerCancel(tab);
      else if (step === "click") fireEvent.click(tab, { detail: 1 });
      else fireEvent.click(tab);
    }
    act(() => vi.advanceTimersByTime(TAB_LONG_PRESS_MS * 2));
    expect(sendData.mock.calls.map(([d]) => d)).toEqual(sent);
  });

  it("ends the compact row with Enter unless the row already has it or is full", () => {
    const labels = () => screen.getAllByRole("button").map((b) => b.getAttribute("aria-label"));
    renderToolbar({ keys: ["esc", "tab"], compact: true });
    expect(labels()).toEqual(["Escape", "Tab", "Enter"]);
    cleanup();
    renderToolbar({ keys: ["enter", "esc"], compact: true });
    expect(labels()).toEqual(["Enter", "Escape"]);
    cleanup();
    const full = TOOLBAR_KEY_CATALOG.map((k) => k.id)
      .filter((id) => id !== "enter")
      .slice(0, MAX_TOOLBAR_KEYS);
    renderToolbar({ keys: full, compact: true });
    expect(labels()).not.toContain("Enter");
  });

  it("repeats a held key until release, without a trailing tap", () => {
    vi.useFakeTimers();
    const { sendData } = renderToolbar({ keys: ["backspace"] });
    const back = screen.getByLabelText("Backspace");
    fireEvent.pointerDown(back);
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS - 1));
    expect(sendData).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1 + 2 * HOLD_REPEAT_INTERVAL_MS));
    expect(sendData).toHaveBeenCalledTimes(3);
    fireEvent.pointerUp(back);
    fireEvent.click(back, { detail: 1 });
    act(() => vi.advanceTimersByTime(10 * HOLD_REPEAT_INTERVAL_MS));
    expect(sendData).toHaveBeenCalledTimes(3);
    expect(new Set(sendData.mock.calls.map(([d]) => d))).toEqual(new Set(["\x7f"]));
  });

  it("sends nothing when the browser cancels the touch", () => {
    vi.useFakeTimers();
    const { sendData } = renderToolbar({ keys: ["page-up"] });
    const key = screen.getByLabelText("Page up");
    fireEvent.pointerDown(key);
    fireEvent.pointerCancel(key);
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS * 2));
    expect(sendData).not.toHaveBeenCalled();
  });

  // Every toolbar send bypasses the textarea's beforeinput, so the retained syllable must be gone before the PTY
  // sees the key, or the next Korean keystroke rewrites the stale value into the new line.
  it("drops the retained IME shadow before each out-of-band send", () => {
    vi.useFakeTimers();
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    const local = document.createElement("textarea");
    // Asserted inside the mock: an implementation that sent first and
    // cleared afterwards would still pass a check made after the call.
    const seen: Array<{ data: string; local: string; proxy: string }> = [];
    const { sendData } = renderToolbar({ inputEl: local });
    sendData.mockImplementation((data: string) => {
      seen.push({ data, local: local.value, proxy: proxy.value });
      return true;
    });

    for (const label of ["Tab", "Escape", "Ctrl+C interrupt"]) {
      local.value = "ㅎ";
      proxy.value = "ㅎ";
      fireEvent.click(screen.getByLabelText(label));
    }
    local.value = "ㅎ";
    proxy.value = "ㅎ";
    const back = screen.getByLabelText("Backspace");
    fireEvent.pointerDown(back);
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS));
    fireEvent.pointerUp(back);

    expect(seen.map((s) => s.data)).toEqual(["\t", "\x1b", "\x03", "\x7f"]);
    expect(seen.some((s) => s.local.includes("ㅎ") || s.proxy.includes("ㅎ"))).toBe(false);
    proxy.remove();
  });
});

describe("MobileTerminalToolbar paste", () => {
  it("sends clipboard text as one tmux paste", async () => {
    secureContext(true);
    const item = {
      types: ["text/plain"],
      getType: async () => new Blob(["line 1\nline 2"], { type: "text/plain" }),
    };
    Object.defineProperty(navigator, "clipboard", { value: { read: async () => [item] }, configurable: true });
    const { sendData, sendPaste, onCompose } = renderToolbar({ keyboardOpen: true });

    fireEvent.click(screen.getByLabelText("Paste from clipboard"));
    await waitFor(() => expect(sendPaste).toHaveBeenCalledWith("line 1\nline 2", false));
    expect(sendData).not.toHaveBeenCalled();
    expect(onCompose).not.toHaveBeenCalled();
  });

  it("opens the compose sheet when the clipboard read is refused", async () => {
    secureContext(true);
    Object.defineProperty(navigator, "clipboard", {
      value: { read: async () => Promise.reject(new Error("denied")) },
      configurable: true,
    });
    const { sendPaste, onCompose } = renderToolbar();

    fireEvent.click(screen.getByLabelText("Paste from clipboard"));
    await waitFor(() => expect(onCompose).toHaveBeenCalledTimes(1));
    expect(sendPaste).not.toHaveBeenCalled();
  });

  it("on a plain-HTTP origin pastes through execCommand into the focused input, else opens compose", async () => {
    secureContext(false);
    const editable = document.createElement("textarea");
    document.body.appendChild(editable);
    editable.focus();

    for (const [granted, composes] of [
      [true, 0],
      [false, 1],
    ] as const) {
      const execCommand = vi.fn(() => granted);
      Object.defineProperty(document, "execCommand", { value: execCommand, configurable: true });
      const { sendData, sendPaste, onCompose, unmount } = renderToolbar({ keyboardOpen: true });
      fireEvent.click(screen.getByLabelText("Paste from clipboard"));
      await waitFor(() => expect(execCommand).toHaveBeenCalledWith("paste"));
      // The focused input's own paste handler sends; the toolbar never does.
      expect(sendData).not.toHaveBeenCalled();
      expect(sendPaste).not.toHaveBeenCalled();
      expect(onCompose).toHaveBeenCalledTimes(composes);
      unmount();
    }
    document.body.removeChild(editable);
  });
});

function CtrlLatchHarness({ sendData }: { sendData: (data: string) => boolean }) {
  const [ctrlActive, setCtrlActive] = useState(false);
  return (
    <MobileTerminalToolbar
      captureWriteAdmission={() => () => true}
      keys={["ctrl", "ctrl-c", "enter", "backspace"]}
      sendData={sendData}
      sendPaste={vi.fn()}
      onCompose={vi.fn()}
      inputElRef={{ current: null }}
      keyboardOpen={false}
      compact={false}
      ctrlActive={ctrlActive}
      onCtrlToggle={() => setCtrlActive((v) => !v)}
      onCtrlClear={() => setCtrlActive(false)}
    />
  );
}

describe("MobileTerminalToolbar Ctrl latch", () => {
  it("tapping Ctrl toggles the latch and Ctrl+C interrupt clears it", () => {
    const sendData = vi.fn(() => true);
    render(<CtrlLatchHarness sendData={sendData} />);
    const ctrl = screen.getByRole("button", { name: "Ctrl" });
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");

    fireEvent.click(ctrl);
    expect(ctrl.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(ctrl);
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");

    fireEvent.click(ctrl);
    fireEvent.click(screen.getByRole("button", { name: "Ctrl+C interrupt" }));
    expect(sendData).toHaveBeenCalledWith("\x03");
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(screen.getByRole("button", { name: "Ctrl+C interrupt" }));
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    expect(sendData.mock.calls).toEqual([["\x03"], ["\x03"]]);
  });
  it("ordinary keys consume Ctrl and held repetitions never rearm it", () => {
    vi.useFakeTimers();
    const sendData = vi.fn(() => true);
    render(<CtrlLatchHarness sendData={sendData} />);
    const ctrl = screen.getByRole("button", { name: "Ctrl" });
    fireEvent.click(ctrl);
    fireEvent.click(screen.getByRole("button", { name: "Enter" }));
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    expect(sendData.mock.calls).toEqual([["\r"]]);

    fireEvent.click(ctrl);
    const back = screen.getByRole("button", { name: "Backspace" });
    fireEvent.pointerDown(back);
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS));
    expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    for (let tick = 0; tick < 3; tick++) {
      act(() => vi.advanceTimersByTime(HOLD_REPEAT_INTERVAL_MS));
      expect(ctrl.getAttribute("aria-pressed")).toBe("false");
    }
    fireEvent.pointerUp(back);
    fireEvent.click(back, { detail: 1 });
    act(() => vi.advanceTimersByTime(10 * HOLD_REPEAT_INTERVAL_MS));
    expect(sendData.mock.calls).toEqual([["\r"], ["\x7f"], ["\x7f"], ["\x7f"], ["\x7f"]]);
  });
});

describe("MobileTerminalToolbar before the socket opens", () => {
  it("while disabled no key sends, pastes, composes, latches Ctrl, repeats or long-presses, and each acts once enabled", async () => {
    vi.useFakeTimers();
    secureContext(true);
    Object.defineProperty(navigator, "clipboard", {
      value: { readText: () => Promise.resolve("x") },
      configurable: true,
    });
    const { sendData, sendPaste, onCompose, onCtrlToggle, enable } = renderToolbar({ disabled: true });
    const keys = screen.getAllByRole("button");
    expect(keys.every((k) => (k as HTMLButtonElement).disabled)).toBe(true);
    for (const key of keys) fireEvent.click(key);
    // A held repeat key acts on pointerdown, which still reaches a disabled button.
    fireEvent.pointerDown(screen.getByRole("button", { name: "Backspace" }));
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS + 3 * HOLD_REPEAT_INTERVAL_MS));
    fireEvent.pointerUp(screen.getByRole("button", { name: "Backspace" }));
    fireEvent.pointerDown(screen.getByRole("button", { name: "Tab" }));
    act(() => vi.advanceTimersByTime(TAB_LONG_PRESS_MS));
    fireEvent.pointerUp(screen.getByRole("button", { name: "Tab" }));
    await act(async () => {});
    const calls = () => [sendData, sendPaste, onCompose, onCtrlToggle].map((f) => f.mock.calls.length);
    expect(calls(), "disabled: send, paste, compose, ctrl").toEqual([0, 0, 0, 0]);

    enable();
    fireEvent.click(screen.getByRole("button", { name: "Escape" }));
    fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    fireEvent.click(screen.getByRole("button", { name: "Ctrl" }));
    fireEvent.pointerDown(screen.getByRole("button", { name: "Backspace" }));
    act(() => vi.advanceTimersByTime(HOLD_REPEAT_DELAY_MS + HOLD_REPEAT_INTERVAL_MS));
    expect(sendData.mock.calls.length, "enabled: Escape and the held Backspace send").toBeGreaterThanOrEqual(2);
    expect(
      [onCompose, onCtrlToggle].map((f) => f.mock.calls.length),
      "enabled: compose, ctrl",
    ).toEqual([1, 1]);
  });

  it("a Tab hold the row's going disabled cuts short sends nothing, then or on its release", () => {
    vi.useFakeTimers();
    const { sendData, disable, enable } = renderToolbar({ keys: ["tab"] });
    fireEvent.pointerDown(screen.getByRole("button", { name: "Tab" }));
    disable();
    act(() => vi.advanceTimersByTime(TAB_LONG_PRESS_MS * 2));
    enable();
    fireEvent.pointerUp(screen.getByRole("button", { name: "Tab" }));
    fireEvent.click(screen.getByRole("button", { name: "Tab" }), { detail: 1 });
    expect(sendData).not.toHaveBeenCalled();
  });

  it("a hold never outlives a disabled spell, and the next tap or keyboard press sends once", () => {
    vi.useFakeTimers();
    type Step = "down" | "release" | "disable" | "enable" | "key" | "invoke" | "tap" | number;
    const HOLD = HOLD_REPEAT_DELAY_MS;
    const REPEATS = 3 * HOLD_REPEAT_INTERVAL_MS;
    // (case, starts disabled, steps, sends). "release" is pointerup plus the click a browser only
    // delivers to an enabled button; "key" is a keyboard activation, keydown then click; "invoke" is a
    // click with no pointer or key before it, as voice control or switch access sends.
    const cases: [string, boolean, Step[], number][] = [
      ["armed before connect, released after", true, ["down", "enable", HOLD + REPEATS, "release", "tap"], 1],
      [
        "held across a disconnect and reconnect",
        false,
        ["down", HOLD, "disable", REPEATS, "enable", REPEATS, "release", "tap"],
        2,
      ],
      ["click-only activation after reconnect", false, ["down", HOLD, "disable", "release", "enable", "invoke"], 2],
      [
        "released while disconnected, then a keyboard press",
        false,
        ["down", HOLD, "disable", "release", "enable", "key"],
        2,
      ],
    ];
    for (const [label, startsDisabled, steps, sends] of cases) {
      const toolbar = renderToolbar({ disabled: startsDisabled });
      let disabled = startsDisabled;
      const key = () => screen.getByRole("button", { name: "Backspace" });
      for (const step of steps) {
        if (typeof step === "number") act(() => vi.advanceTimersByTime(step));
        else if (step === "down") fireEvent.pointerDown(key());
        else if (step === "release") {
          fireEvent.pointerUp(key());
          if (!disabled) fireEvent.click(key(), { detail: 1 });
        } else if (step === "disable") {
          toolbar.disable();
          disabled = true;
        } else if (step === "enable") {
          toolbar.enable();
          disabled = false;
        } else if (step === "key") {
          fireEvent.keyDown(key(), { key: "Enter" });
          fireEvent.click(key(), { detail: 0 });
        } else if (step === "invoke") {
          fireEvent.click(key(), { detail: 0 });
        } else {
          fireEvent.pointerDown(key());
          fireEvent.pointerUp(key());
          fireEvent.click(key(), { detail: 1 });
        }
      }
      expect(toolbar.sendData.mock.calls.length, label).toBe(sends);
      toolbar.unmount();
    }
  });
});
