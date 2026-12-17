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
});
