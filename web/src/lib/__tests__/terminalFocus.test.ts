// @vitest-environment jsdom
// A sidebar click focuses the clicked Session's input, now or once it mounts (#1454).

import { afterEach, describe, expect, it, vi } from "vitest";
import {
  FOCUS_TERMINAL_EVENT,
  consumePendingTerminalFocus,
  cancelPendingSessionInputFocus,
  focusSidebarFallback,
  requestSessionInputFocus,
  setPendingTerminalFocus,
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

  it.each(["agent", "paired"] as const)(
    "does not revive the focus of a %s terminal once another control had it",
    (target) => {
      const editor = document.createElement("textarea");
      document.body.append(editor);
      try {
        setPendingTerminalFocus(target, undefined, "picked");
        editor.focus();
        editor.blur();
        expect(consumePendingTerminalFocus(target, undefined, "picked")).toBe(false);
      } finally {
        editor.remove();
      }
    },
  );
});

it("a synchronous redirect from the fallback still cancels the selected terminal's intent", () => {
  const fallback = document.createElement("button");
  const other = document.createElement("button");
  document.body.append(fallback, other);
  try {
    fallback.addEventListener("focus", () => other.focus(), { once: true });
    requestSessionInputFocus({ id: "picked", view: "terminal" }, false);
    focusSidebarFallback(fallback);
    expect(document.activeElement).toBe(other);
    expect(consumePendingTerminalFocus("agent", undefined, "picked")).toBe(false);
  } finally {
    fallback.remove();
    other.remove();
  }
});

it("settles only the failed selected Session's own pending terminal intent", () => {
  requestSessionInputFocus({ id: "picked", view: "terminal" }, false);
  cancelPendingSessionInputFocus("outgoing");
  expect(consumePendingTerminalFocus("agent", undefined, "picked")).toBe(true);
  requestSessionInputFocus({ id: "picked", view: "terminal" }, false);
  cancelPendingSessionInputFocus("picked");
  expect(consumePendingTerminalFocus("agent", undefined, "picked")).toBe(false);
});
