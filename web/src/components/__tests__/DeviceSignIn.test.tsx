// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { DeviceSignIn } from "../DeviceSignIn";
import { claimDeviceCode, collectDeviceSignIn } from "../../lib/api";

vi.mock("../../lib/api", () => ({
  claimDeviceCode: vi.fn(),
  collectDeviceSignIn: vi.fn(),
}));

const tick = (ms = 0) => act(() => vi.advanceTimersByTimeAsync(ms));

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(claimDeviceCode).mockResolvedValue({ ok: true, number: 47 });
});
afterEach(() => {
  cleanup();
  vi.resetAllMocks();
  vi.useRealTimers();
});

it("shows the number for a typed code and signs in only after Allow", async () => {
  const onSuccess = vi.fn();
  vi.mocked(collectDeviceSignIn).mockResolvedValue({
    ok: false,
    waiting: true,
  });
  render(<DeviceSignIn code={null} onSuccess={onSuccess} onCancel={() => {}} />);
  fireEvent.change(screen.getByLabelText("Code"), {
    target: { value: "bcdf ghjk" },
  });
  fireEvent.click(screen.getByRole("button", { name: "Continue" }));
  expect(document.activeElement).not.toBe(document.body);
  await tick();
  expect(claimDeviceCode).toHaveBeenCalledExactlyOnceWith("BCDFGHJK");
  expect(screen.getByTestId("device-number").textContent).toBe("47");
  await tick(3000);
  expect(onSuccess).not.toHaveBeenCalled();

  vi.mocked(collectDeviceSignIn).mockResolvedValue({ ok: true });
  await tick(1500);
  expect(collectDeviceSignIn).toHaveBeenLastCalledWith("BCDFGHJK");
  expect(onSuccess).toHaveBeenCalledOnce();
});

it("stops when the other device refuses", async () => {
  vi.mocked(collectDeviceSignIn).mockResolvedValue({
    ok: false,
    waiting: false,
    error: "That code has ended",
  });
  render(<DeviceSignIn code="BCDFGHJK" onSuccess={() => {}} onCancel={() => {}} />);
  await tick();
  await tick(1500);
  screen.getByText("That code has ended");
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Back" }));
  await tick(5000);
  expect(collectDeviceSignIn).toHaveBeenCalledOnce();
});
