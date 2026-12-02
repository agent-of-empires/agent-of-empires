// @vitest-environment jsdom

import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";

import { stubMatchMedia } from "../../hooks/__tests__/fixtures";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";
import { LiveUpdatesStatus } from "../LiveUpdatesStatus";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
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
  function HeaderWithNotice() {
    const [shown, setShown] = useState(true);
    return (
      <header>
        <button type="button">Before</button>
        {shown && <LiveUpdatesStatus onReconnect={() => {}} onDismiss={() => setShown(false)} />}
        <button type="button">More</button>
      </header>
    );
  }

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
