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

  expect(collectDeviceSignIn).not.toHaveBeenCalledWith("BCDFGHJK", true);

  // The answer that signs in gets lost once.
  let finished!: (value: { ok: boolean; waiting?: boolean }) => void;
  vi.mocked(collectDeviceSignIn).mockImplementation((_code, finish) =>
    finish ? new Promise((resolve) => (finished = resolve)) : Promise.resolve({ ok: true }),
  );
  await tick(1500);
  screen.getByText(/Signing in/);
  expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
  expect(document.activeElement).not.toBe(document.body);
  finished({ ok: false, waiting: true });
  await tick(1500);
  expect(onSuccess).not.toHaveBeenCalled();
  finished({ ok: true });
  await tick();
  expect(collectDeviceSignIn).toHaveBeenLastCalledWith("BCDFGHJK", true);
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

it("offers Back while the code is checked and while the Daemon can't be reached", async () => {
  let claimed!: (value: { ok: true; number: number }) => void;
  vi.mocked(claimDeviceCode).mockReturnValue(new Promise((resolve) => (claimed = resolve)));
  vi.mocked(collectDeviceSignIn).mockResolvedValue({ ok: false, waiting: true });
  render(<DeviceSignIn code="BCDFGHJK" onSuccess={() => {}} onCancel={() => {}} />);
  screen.getByText(/Checking the code/);
  const back = screen.getByRole("button", { name: "Back" });
  back.focus();
  claimed({ ok: true, number: 47 });
  await tick();
  screen.getByText(/Waiting for Allow/);
  expect(document.activeElement).toBe(back);
  await tick(5000);
  screen.getByText(/Waiting for Allow/);
  fireEvent.click(screen.getByRole("button", { name: "Back" }));
  screen.getByLabelText("Code");
});

it("goes back to an empty code field while waiting, and a late Allow signs nobody in", async () => {
  const onSuccess = vi.fn();
  let answer!: (value: { ok: boolean }) => void;
  vi.mocked(collectDeviceSignIn).mockReturnValue(new Promise((resolve) => (answer = resolve)));
  render(<DeviceSignIn code="BCDFGHJK" onSuccess={onSuccess} onCancel={() => {}} />);
  await tick();
  await tick(1500);
  expect(collectDeviceSignIn).toHaveBeenCalledOnce();
  fireEvent.click(screen.getByRole("button", { name: "Back" }));
  const field = screen.getByLabelText<HTMLInputElement>("Code");
  expect(field.value).toBe("");
  expect(document.activeElement).toBe(field);

  answer({ ok: true });
  await tick(5000);
  expect(onSuccess).not.toHaveBeenCalled();
  expect(collectDeviceSignIn).toHaveBeenCalledExactlyOnceWith("BCDFGHJK", false);
});
