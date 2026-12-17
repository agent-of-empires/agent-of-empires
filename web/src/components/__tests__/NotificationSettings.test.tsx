// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@testing-library/react";

import type { PushState } from "../../hooks/usePushSubscription";

const enable = vi.fn();
const disable = vi.fn();
const sendTest = vi.fn();
let currentState: PushState = { kind: "off" };

vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({
    state: currentState,
    health: "unknown",
    enable,
    disable,
    sendTest,
    refresh: vi.fn(),
  }),
}));

vi.mock("../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/platform")>()),
  installHint: () => null,
}));

import { NotificationSettings } from "../NotificationSettings";

function renderFor(state: PushState) {
  currentState = state;
  enable.mockClear();
  disable.mockClear();
  sendTest.mockClear();
  return render(<NotificationSettings />).container;
}

function buttonByText(container: HTMLElement, match: string): HTMLButtonElement | null {
  const buttons = container.querySelectorAll("button");
  for (const b of buttons) {
    if (b.textContent && b.textContent.includes(match)) {
      return b as HTMLButtonElement;
    }
  }
  return null;
}

describe("NotificationSettings", () => {
  it("'off' offers Enable, which calls hook.enable()", () => {
    const container = renderFor({ kind: "off" });
    expect(buttonByText(container, "Send test notification")).toBeNull();
    fireEvent.click(buttonByText(container, "Enable notifications")!);
    expect(enable).toHaveBeenCalledTimes(1);
  });

  it("'enabled' offers Send test, Re-subscribe, and Turn off wired to their primitives", () => {
    const container = renderFor({ kind: "enabled" });
    expect(buttonByText(container, "Enable notifications")).toBeNull();
    fireEvent.click(buttonByText(container, "Send test notification")!);
    fireEvent.click(buttonByText(container, "Re-subscribe")!);
    fireEvent.click(buttonByText(container, "Turn off")!);
    expect(sendTest).toHaveBeenCalledTimes(1);
    expect(enable).toHaveBeenCalledTimes(1);
    expect(disable).toHaveBeenCalledTimes(1);
  });
});
