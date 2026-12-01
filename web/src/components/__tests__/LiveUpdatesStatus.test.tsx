// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import { stubMatchMedia } from "../../hooks/__tests__/fixtures";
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
});
