// @vitest-environment jsdom
// A sidebar click focuses the clicked Session's input, now or once it mounts (#1454).

import { afterEach, describe, expect, it, vi } from "vitest";
import {
  FOCUS_TERMINAL_EVENT,
  consumePendingTerminalFocus,
  requestSessionInputFocus,
  type FocusTerminalDetail,
} from "../terminalFocus";

function captureDispatch(): () => FocusTerminalDetail[] {
  const seen: FocusTerminalDetail[] = [];
  const handler = (e: Event) => {
    seen.push((e as CustomEvent<FocusTerminalDetail>).detail);
  };
  window.addEventListener(FOCUS_TERMINAL_EVENT, handler);
  return () => {
    window.removeEventListener(FOCUS_TERMINAL_EVENT, handler);
    return seen;
  };
}

afterEach(() => {
  consumePendingTerminalFocus("agent", undefined, "picked");
  consumePendingTerminalFocus("composer");
  consumePendingTerminalFocus("paired");
  vi.restoreAllMocks();
});

describe("requestSessionInputFocus", () => {
  it("targets the selected session's agent terminal for non-structured view sessions on a fine pointer", () => {
    const done = captureDispatch();
    requestSessionInputFocus({ id: "picked", view: "terminal" }, false);
    const events = done();
    expect(events).toEqual([{ target: "agent", sessionId: "picked" }]);
    expect(consumePendingTerminalFocus("agent", undefined, "outgoing")).toBe(false);
    expect(consumePendingTerminalFocus("agent", undefined, "picked")).toBe(true);
  });

  it("does not revive a Session's focus request after another control takes and loses focus", () => {
    const editor = document.createElement("textarea");
    document.body.append(editor);
    try {
      requestSessionInputFocus({ id: "picked", view: "terminal" }, false);
      editor.focus();
      editor.blur();
      expect(consumePendingTerminalFocus("agent", undefined, "picked")).toBe(false);
    } finally {
      editor.remove();
    }
  });
});
