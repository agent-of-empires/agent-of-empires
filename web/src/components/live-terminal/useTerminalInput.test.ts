// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, renderHook } from "@testing-library/react";
import { useTerminalInput } from "./useTerminalInput";
import { clearMobileKeyboardProxyInput, deliverMobileKeyboardProxyInput } from "../../lib/mobileKeyboardProxy";

afterEach(() => {
  cleanup();
  document.body.replaceChildren();
});

describe("useTerminalInput Tab escape", () => {
  it("lets onTabEscape take a plain Tab from the pane's input and App's keyboard proxy before it is sent", () => {
    const input = document.createElement("textarea");
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(input, proxy);
    const sendData = vi.fn((_data: string) => true);
    let escape = false;
    const onTabEscape = vi.fn(() => escape);
    const { result } = renderHook(() =>
      useTerminalInput({
        active: true,
        inputRef: { current: input },
        ctrlActiveRef: { current: false },
        clearCtrl: () => {},
        sendData,
        sendPaste: () => true,
        uploadPastedImage: async () => null,
        captureWriteAdmission: () => () => true,
        onTabEscape,
      }),
    );
    const routes = {
      "pane input": (init: KeyboardEventInit) => {
        const e = new KeyboardEvent("keydown", { ...init, cancelable: true });
        result.current.onKeyDown(e);
        return e;
      },
      "keyboard proxy": (init: KeyboardEventInit) => {
        const e = new KeyboardEvent("keydown", { ...init, bubbles: true, cancelable: true });
        proxy.dispatchEvent(e);
        return e;
      },
    };
    const cases: [string, KeyboardEventInit, boolean, string | null][] = [
      ["taken", { key: "Tab" }, true, null],
      ["declined", { key: "Tab" }, false, "\t"],
      ["Shift+Tab is never offered", { key: "Tab", shiftKey: true }, true, "\x1b[Z"],
    ];
    for (const [route, press] of Object.entries(routes)) {
      for (const [name, init, taken, sent] of cases) {
        escape = taken;
        sendData.mockClear();
        onTabEscape.mockClear();
        const e = press(init);
        const label = `${route}: ${name}`;
        expect(e.defaultPrevented, label).toBe(true);
        expect(sendData.mock.calls, label).toEqual(sent === null ? [] : [[sent]]);
        expect(onTabEscape, label).toHaveBeenCalledTimes(init.shiftKey ? 0 : 1);
      }
    }
  });
});

describe("useTerminalInput typed line", () => {
  it("reports what reached the pane for the typing bar, and nothing for a refused send", () => {
    const input = document.createElement("textarea");
    document.body.append(input);
    let accept = true;
    const sendData = vi.fn((_data: string) => accept);
    const onTyped = vi.fn();
    const ctrl = { current: false };
    const clearCtrl = vi.fn(() => (ctrl.current = false));
    const { result } = renderHook(() =>
      useTerminalInput({
        active: true,
        inputRef: { current: input },
        ctrlActiveRef: ctrl,
        clearCtrl,
        sendData,
        sendPaste: () => accept,
        uploadPastedImage: async () => null,
        captureWriteAdmission: () => () => true,
        onTyped,
      }),
    );
    const type = (text: string) => {
      input.value += text;
      input.dispatchEvent(new Event("input"));
    };
    const key = (init: KeyboardEventInit) => result.current.onKeyDown(new KeyboardEvent("keydown", init));
    const compose = (data: string) =>
      result.current.onCompositionUpdate(new CompositionEvent("compositionupdate", { data }));
    const ctrlChord = (text: string) => {
      ctrl.current = true;
      type(text);
    };
    const cases: [string, boolean, () => void, unknown[]][] = [
      ["a typed letter", true, () => type("a"), [{ type: "edit", deleted: 0, data: "a" }]],
      ["a refused edit", false, () => type("b"), []],
      ["Enter", true, () => key({ key: "Enter" }), [{ type: "clear" }]],
      ["a refused Enter", false, () => key({ key: "Enter" }), []],
      ["Escape", true, () => key({ key: "Escape" }), [{ type: "clear" }]],
      ["an arrow", true, () => key({ key: "ArrowUp" }), [{ type: "clear" }]],
      ["Ctrl+C", true, () => key({ key: "c", ctrlKey: true }), [{ type: "clear" }]],
      ["an IME composition", true, () => compose("ほ"), [{ type: "composing", text: "ほ" }]],
      ["a virtual-Ctrl chord", true, () => ctrlChord("c"), [{ type: "clear" }]],
      ["a refused virtual-Ctrl chord", false, () => ctrlChord("d"), []],
    ];
    for (const [name, accepted, act, events] of cases) {
      accept = accepted;
      onTyped.mockClear();
      act();
      expect(
        onTyped.mock.calls.map(([e]) => e),
        name,
      ).toEqual(events);
      if (name.includes("virtual-Ctrl"))
        expect(ctrl.current, `${name}: Ctrl stays latched only if refused`).toBe(!accepted);
      ctrl.current = false;
    }
  });
});

describe("useTerminalInput keyboard proxy focus", () => {
  it("reports App's proxy gaining and losing focus while this terminal receives its input", () => {
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    proxy.focus();
    const onProxyFocusChange = vi.fn();
    const { unmount } = renderHook(() =>
      useTerminalInput({
        active: true,
        inputRef: { current: null },
        ctrlActiveRef: { current: false },
        clearCtrl: () => {},
        sendData: () => true,
        sendPaste: () => true,
        uploadPastedImage: async () => null,
        captureWriteAdmission: () => () => true,
        onProxyFocusChange,
      }),
    );
    proxy.blur();
    proxy.focus();
    unmount();
    expect(onProxyFocusChange.mock.calls.map(([f]) => f)).toEqual([true, false, true, false]);
  });

  it("reports the proxy's focus before a held edit, so the bar the focus clears keeps it", () => {
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.append(proxy);
    proxy.focus();
    clearMobileKeyboardProxyInput();
    deliverMobileKeyboardProxyInput({ inputType: "edit", deleted: 0, data: "hi" });
    const seen: unknown[] = [];
    const { unmount } = renderHook(() =>
      useTerminalInput({
        active: true,
        inputRef: { current: null },
        ctrlActiveRef: { current: false },
        clearCtrl: () => {},
        sendData: () => true,
        sendPaste: () => true,
        uploadPastedImage: async () => null,
        captureWriteAdmission: () => () => true,
        onProxyFocusChange: (focused) => seen.push({ focused }),
        onTyped: (event) => seen.push(event),
      }),
    );
    unmount();
    expect(seen.slice(0, 2), "a proxy edit held while the Session mounts shows in the bar").toEqual([
      { focused: true },
      { type: "edit", deleted: 0, data: "hi" },
    ]);
  });
});
