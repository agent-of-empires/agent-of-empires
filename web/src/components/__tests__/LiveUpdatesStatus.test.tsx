// @vitest-environment jsdom

import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";

import { stubMatchMedia } from "../../hooks/__tests__/fixtures";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";
import { LiveUpdatesStatus } from "../LiveUpdatesStatus";

// jsdom lays nothing out, so every element has no box; give one to all but a display:none element, as a browser
// would for a control its breakpoint hides.
beforeEach(() => {
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(function (this: Element) {
    const rects = getComputedStyle(this).display === "none" ? [] : [new DOMRect(0, 0, 1, 1)];
    return Object.assign(rects, { item: (i: number) => rects[i] ?? null }) as unknown as DOMRectList;
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  Reflect.deleteProperty(window, "matchMedia");
});

function renderStatus(wide: boolean) {
  if (wide) stubMatchMedia(true, "(min-width: 768px)");
  const props = { onReconnect: vi.fn(), onDismiss: vi.fn() };
  render(<LiveUpdatesStatus {...props} />);
  return props;
}

describe("LiveUpdatesStatus", () => {
  it("wide: says so in a status with Reconnect and Dismiss", () => {
    const props = renderStatus(true);
    const status = screen.getByRole("status");
    expect(status.textContent).toContain("Live updates are delayed");
    fireEvent.click(within(status).getByRole("button", { name: "Reconnect" }));
    expect(props.onReconnect).toHaveBeenCalledOnce();
    fireEvent.click(within(status).getByRole("button", { name: "Dismiss" }));
    expect(props.onDismiss).toHaveBeenCalledOnce();
  });

  it("phone: a dot named for the notice opens it, and each action closes it", () => {
    const props = renderStatus(false);
    const dot = within(screen.getByRole("status")).getByRole("button", { name: "Live updates are delayed" });
    expect(screen.queryByRole("button", { name: "Reconnect" })).toBeNull();

    fireEvent.click(dot);
    expect(dot.getAttribute("aria-expanded")).toBe("true");
    const popover = screen.getByRole("dialog", { name: "Live updates are delayed" });
    expect(popover.textContent).toContain("Live updates are delayed");
    fireEvent.click(within(popover).getByRole("button", { name: "Reconnect" }));
    expect(props.onReconnect).toHaveBeenCalledOnce();
    expect(screen.queryByRole("dialog")).toBeNull();

    fireEvent.click(dot);
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Dismiss" }));
    expect(props.onDismiss).toHaveBeenCalledOnce();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("phone: Escape closes the popover and returns focus to the dot", () => {
    renderStatus(false);
    const dot = screen.getByRole("button", { name: "Live updates are delayed" });
    fireEvent.click(dot);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(dot);
  });

  // Dismiss removes the notice, as App stops rendering it; focus must not fall to the page body.
  function HeaderWithNotice({ hiddenNext = false }: { hiddenNext?: boolean }) {
    const [shown, setShown] = useState(true);
    return (
      <header>
        <button type="button">Before</button>
        {shown && <LiveUpdatesStatus onReconnect={() => {}} onDismiss={() => setShown(false)} />}
        {/* A desktop-only control an active Session renders, hidden on a phone. */}
        {hiddenNext && (
          <button type="button" style={{ display: "none" }}>
            Terminal
          </button>
        )}
        <button type="button">More</button>
      </header>
    );
  }

  const dismissFromPhone = () => {
    fireEvent.click(screen.getByRole("button", { name: "Live updates are delayed" }));
    const dismiss = screen.getByRole("button", { name: "Dismiss" });
    dismiss.focus();
    fireEvent.click(dismiss);
  };

  it("phone with an active Session: skips a hidden desktop control for the next visible one", () => {
    render(<HeaderWithNotice hiddenNext />);
    dismissFromPhone();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "More" }));
  });

  it("after crossing the breakpoint, hands focus off from the notice mounted now", () => {
    const viewport = stubMatchMedia(true, "(min-width: 768px)");
    render(<HeaderWithNotice />);
    expect(screen.getByRole("status").textContent).toContain("Live updates are delayed");
    act(() => viewport.set(false));
    dismissFromPhone();
    expect(screen.queryByRole("status")).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "More" }));
  });

  it.each([
    ["wide", true],
    ["phone", false],
  ])("%s: dismissing from the keyboard hands focus to the next header control", (_label, wide) => {
    if (wide) stubMatchMedia(true, "(min-width: 768px)");
    render(<HeaderWithNotice />);
    if (!wide) fireEvent.click(screen.getByRole("button", { name: "Live updates are delayed" }));
    const dismiss = screen.getByRole("button", { name: "Dismiss" });
    dismiss.focus();
    fireEvent.click(dismiss);
    expect(screen.queryByRole("status")).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "More" }));
  });

  it("phone: Reconnect closes the popover and keeps focus on the dot", () => {
    renderStatus(false);
    const dot = screen.getByRole("button", { name: "Live updates are delayed" });
    fireEvent.click(dot);
    const reconnect = screen.getByRole("button", { name: "Reconnect" });
    reconnect.focus();
    fireEvent.click(reconnect);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(dot);
  });

  it("phone: Escape in the open popover is its own, not the app's", () => {
    const onEscape = vi.fn();
    renderHook(() => useKeyboardShortcuts(() => ({ onEscape }) as unknown as ShortcutActions, true));
    renderStatus(false);
    const dot = screen.getByRole("button", { name: "Live updates are delayed" });
    fireEvent.click(dot);
    fireEvent.keyDown(screen.getByRole("button", { name: "Reconnect" }), { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(onEscape).not.toHaveBeenCalled();
  });
});
