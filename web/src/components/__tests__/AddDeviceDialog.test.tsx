// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AddDeviceDialog } from "../AddDeviceDialog";
import { ELEVATION_CONFIRMED_EVENT } from "../../lib/fetchInterceptor";
import { READ_RETRY_PAUSE_MS } from "../../lib/readRetry";
import { writeClipboard } from "../../lib/clipboard";
import { allowDevice, closeDeviceCode, createDeviceCode, fetchDeviceCodeStatus } from "../../lib/api";

vi.mock("../../lib/clipboard", () => ({ writeClipboard: vi.fn() }));
vi.mock("../../lib/api", () => ({
  allowDevice: vi.fn(),
  closeDeviceCode: vi.fn(),
  createDeviceCode: vi.fn(),
  fetchDeviceCodeStatus: vi.fn(),
}));

const MADE = {
  id: "one",
  code: "BCDF-GHJK",
  address: "https://aoe.example.com",
  link: "https://aoe.example.com/login#code=BCDF-GHJK",
  qr_svg: "<svg xmlns='http://www.w3.org/2000/svg'/>",
  expires_in_secs: 120,
};
const NEEDS_PASSPHRASE = {
  ok: false as const,
  code: "elevation_required",
  error: "",
};
const NO_ANSWER = { ok: false as const, code: null, error: "Network error" };
const ENDED = { ok: false as const, code: "device_code_ended", error: "That code has ended" };
const CLAIMED = {
  state: "claimed" as const,
  number: 47,
  user_agent: "Mozilla/5.0 (iPhone) Safari/604.1",
  ip: "203.0.113.7",
  expires_in_secs: 120,
};
const CLAIMED_NOW = { ok: true as const, value: CLAIMED };
const ALLOWED = { ok: true as const, value: { state: "allowed" as const } };
const OK = { ok: true as const, value: {} };

const tick = (ms = 0) => act(() => vi.advanceTimersByTimeAsync(ms));
const confirmPassphrase = async () => {
  act(() => void window.dispatchEvent(new Event(ELEVATION_CONFIRMED_EVENT)));
  await tick();
};

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(createDeviceCode).mockResolvedValue({ ok: true, value: MADE });
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue({
    ok: true,
    value: CLAIMED,
  });
  vi.mocked(allowDevice).mockResolvedValue({ ok: true, value: {} });
});
afterEach(() => {
  cleanup();
  vi.resetAllMocks();
  vi.useRealTimers();
});

it("goes from the passphrase to a code, the number, Allow and signed in", async () => {
  vi.mocked(createDeviceCode).mockResolvedValueOnce(NEEDS_PASSPHRASE);
  vi.mocked(allowDevice).mockResolvedValueOnce(NEEDS_PASSPHRASE);
  const { unmount } = render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  expect(screen.queryByText(MADE.code)).toBeNull();
  await confirmPassphrase();
  screen.getByText(MADE.code);
  vi.mocked(writeClipboard).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  fireEvent.click(screen.getByRole("button", { name: "Copy link" }));
  await tick();
  screen.getByText(/Couldn't copy the link/);
  fireEvent.click(screen.getByRole("button", { name: "Copy link" }));
  await tick();
  expect(writeClipboard).toHaveBeenCalledWith(MADE.link);
  screen.getByRole("button", { name: "Copied" });
  expect(screen.queryByText(/Couldn't copy the link/)).toBeNull();

  await tick(1000);
  expect(screen.getByTestId("add-device-number").textContent).toBe("47");
  expect(allowDevice).not.toHaveBeenCalled();
  const allow = screen.getByRole("button", { name: "Allow" });
  allow.focus();
  fireEvent.click(allow);
  await tick();
  await confirmPassphrase();
  expect(allowDevice).toHaveBeenCalledTimes(2);

  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue({
    ok: true,
    value: { state: "signed_in" },
  });
  await tick(1000);
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Done" }));
  unmount();
  expect(closeDeviceCode).not.toHaveBeenCalled();
});

it("keeps asking after an Allow without an answer, and says the device is signed in", async () => {
  render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  await tick(1000);
  vi.mocked(allowDevice).mockResolvedValue({ ok: false, code: null, error: "Network error" });
  // A browser takes the focus from a button that is disabled while it works.
  screen.getByRole("button", { name: "Close" }).blur();
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  await tick();
  expect(document.activeElement).toBe(screen.getByText(/No answer from the Daemon/));

  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue({ ok: true, value: { state: "signed_in" } });
  await tick(1000);
  screen.getByText(/is signed in/);
});

it("lets a late answer to Allow change nothing about the code that came after", async () => {
  let answer = (_: Awaited<ReturnType<typeof allowDevice>>) => {};
  vi.mocked(allowDevice).mockReturnValue(new Promise((resolve) => (answer = resolve)));
  const { unmount } = render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  await tick(1000);
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValueOnce({ ok: false, code: "device_code_ended", error: "" });
  await tick(1000);
  vi.mocked(createDeviceCode).mockResolvedValue({ ok: true, value: { ...MADE, id: "two" } });
  fireEvent.click(screen.getByRole("button", { name: "Get a new code" }));
  await tick();
  await tick(1000);
  answer({ ok: true, value: {} });
  await tick();
  screen.getByRole("button", { name: "Allow" });
  unmount();
  expect(closeDeviceCode).toHaveBeenCalledExactlyOnceWith("two");
});

it("ends the code when the dialog closes before Allow, also while the code is still on its way", async () => {
  const shown = render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  shown.unmount();
  expect(closeDeviceCode).toHaveBeenCalledExactlyOnceWith("one");

  let answer = (_: Awaited<ReturnType<typeof createDeviceCode>>) => {};
  vi.mocked(createDeviceCode).mockReturnValue(new Promise((resolve) => (answer = resolve)));
  const waiting = render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  waiting.unmount();
  answer({ ok: true, value: { ...MADE, id: "two" } });
  await tick();
  expect(closeDeviceCode).toHaveBeenLastCalledWith("two");
});

it("offers a new code when one has ended, and says when wrong codes ended it", async () => {
  render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue({
    ok: false,
    code: "device_code_ended",
    error: "",
  });
  await tick(1000);
  expect(screen.queryByText(MADE.code)).toBeNull();
  const close = screen.getByRole("button", { name: "Close" });
  expect(document.activeElement, "left where it was").toBe(close);
  const again = screen.getByRole("button", { name: "Get a new code" });
  again.focus();
  fireEvent.click(again);
  await tick();
  screen.getByText(MADE.code);
  expect(document.activeElement, "its button is gone").toBe(close);
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue({ ok: true, value: { state: "too_many_guesses" } });
  await tick(1000);
  screen.getByText(/Too many wrong codes/);
});

const slowAllowed = () => {
  vi.setSystemTime(Date.now() + READ_RETRY_PAUSE_MS);
  return ALLOWED;
};
it.each([
  ["it ends right after it was allowed", [OK], [ALLOWED], 0, false],
  ["an answer was missed after Allow", [OK], [ALLOWED, NO_ANSWER], 0, true],
  ["the next answer comes late, as after a retry or sleep", [OK], [ALLOWED], READ_RETRY_PAUSE_MS, true],
  ['"allowed" itself was slow to arrive', [OK], [slowAllowed], 0, true],
  ["Allow is still on its way", [new Promise<never>(() => {})], [NO_ANSWER], 0, true],
  ["Allow had no answer, and the code runs out later", [NO_ANSWER], [CLAIMED_NOW], 0, false],
  ["Allow and the next poll had no answer", [NO_ANSWER], [NO_ANSWER], 0, true],
  ["a second Allow finds it gone after a lost one", [NO_ANSWER, ENDED], [], 0, true],
])("tells a code that ended from a device that may be signed in: %s", async (_, allows, polls, late, maybe) => {
  render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  await tick(1000);
  for (const answer of allows) {
    vi.mocked(allowDevice).mockImplementationOnce(async () => answer);
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
    await tick();
  }
  expect(allowDevice).toHaveBeenCalledTimes(allows.length);
  for (const answer of polls) {
    vi.mocked(fetchDeviceCodeStatus).mockImplementationOnce(async () =>
      typeof answer === "function" ? answer() : answer,
    );
    await tick(1000);
  }
  vi.setSystemTime(Date.now() + late);
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue(ENDED);
  await tick(1000);
  screen.getByText(maybe ? /may be signed in\. Look in Settings/ : "This code has ended.");
  screen.getByRole("button", { name: "Get a new code" });
});

it("goes by the answer to a first Allow that came too late, also when a poll saw the end first", async () => {
  let answer = (_: Awaited<ReturnType<typeof allowDevice>>) => {};
  vi.mocked(allowDevice).mockReturnValue(new Promise((resolve) => (answer = resolve)));
  render(<AddDeviceDialog onClose={() => {}} />);
  await tick();
  await tick(1000);
  vi.setSystemTime(Date.now() + 150_000);
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  vi.mocked(fetchDeviceCodeStatus).mockResolvedValue(ENDED);
  await tick(1000);
  screen.getByText(/may be signed in/);
  answer(ENDED);
  await tick();
  screen.getByText("This code has ended.");
});
