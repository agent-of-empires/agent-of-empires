// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { ConnectedDevices } from "../ConnectedDevices";
import type { DeviceSession } from "../../lib/api";

vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(),
  revokeDevice: vi.fn(),
  signOutAllDevices: vi.fn(),
}));

import { fetchDevices, revokeDevice, signOutAllDevices } from "../../lib/api";

const mockFetchDevices = vi.mocked(fetchDevices);
const mockRevokeDevice = vi.mocked(revokeDevice);
const mockSignOutAllDevices = vi.mocked(signOutAllDevices);

function device(overrides: Partial<DeviceSession> = {}): DeviceSession {
  const now = new Date().toISOString();
  return {
    session_id: "sess-1",
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15) Chrome/120.0",
    created_ip: "192.168.1.10",
    created_at: now,
    last_seen: now,
    current: false,
    ...overrides,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.useFakeTimers();
});

afterEach(() => {
  cleanup();
  vi.runOnlyPendingTimers();
  // Restore at teardown so a window.confirm spy can't leak into later tests
  // if an assertion throws before the per-test mockRestore runs.
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/** Advance the timers far enough to fire the deferred first load (setTimeout(load, 0)) and flush the awaited fetch
 *  promise + state update, all inside act() so React applies the update before we assert. */
async function flush(ms = 0) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

async function renderAndLoad() {
  const utils = render(<ConnectedDevices canAdd />);
  await flush(0);
  return utils;
}

function revokeButtons(container: HTMLElement): HTMLButtonElement[] {
  return Array.from(container.querySelectorAll("button")).filter((b) => b.textContent?.trim() === "Revoke");
}

function signOutButton(container: HTMLElement): HTMLButtonElement {
  return Array.from(container.querySelectorAll("button")).find((b) => b.textContent?.includes("Sign out all devices"))!;
}

describe("ConnectedDevices", () => {
  it("revokes a device by id and reloads the list", async () => {
    mockFetchDevices
      .mockResolvedValueOnce([
        device({ session_id: "me", current: true }),
        device({ session_id: "other", current: false }),
      ])
      .mockResolvedValueOnce([device({ session_id: "me", current: true })]);
    mockRevokeDevice.mockResolvedValue(true);

    const { container } = await renderAndLoad();
    expect(screen.getByText("this device")).toBeTruthy();

    const [revokeBtn] = revokeButtons(container);
    expect(revokeBtn).toBeTruthy();

    fireEvent.click(revokeBtn);
    await flush(0);

    expect(mockRevokeDevice).toHaveBeenCalledTimes(1);
    expect(mockRevokeDevice).toHaveBeenCalledWith("other");

    // After the reload the only device left is the current one, so no Revoke
    // button remains.
    expect(revokeButtons(container)).toHaveLength(0);
    expect(mockFetchDevices).toHaveBeenCalledTimes(2);
  });

  it("signs out all devices after confirmation and reloads", async () => {
    mockFetchDevices.mockResolvedValueOnce([device({ session_id: "me", current: true })]).mockResolvedValueOnce([]);
    mockSignOutAllDevices.mockResolvedValue(true);
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);

    const { container } = await renderAndLoad();
    expect(screen.getByText("this device")).toBeTruthy();

    fireEvent.click(signOutButton(container));
    await flush(0);

    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(mockSignOutAllDevices).toHaveBeenCalledTimes(1);
    expect(mockFetchDevices).toHaveBeenCalledTimes(2);
    expect(screen.getByText("No signed-in devices")).toBeTruthy();
  });
});
