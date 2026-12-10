// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { TelemetryStatus } from "../../lib/api";

const fetchTelemetryStatus = vi.fn<() => Promise<TelemetryStatus | null>>();
const setTelemetryConsent = vi.fn<(enabled: boolean) => Promise<TelemetryStatus | null>>();
vi.mock("../../lib/api", () => ({
  fetchTelemetryStatus: () => fetchTelemetryStatus(),
  setTelemetryConsent: (enabled: boolean) => setTelemetryConsent(enabled),
}));

import { USAGE_COUNTS_DECLINE_LABEL, UsageCountsBanner } from "../UsageCountsBanner";
import { notifyTelemetryConsent } from "../../lib/telemetryConsentEvents";

const status = (over: Partial<TelemetryStatus> = {}): TelemetryStatus => ({
  enabled: false,
  responded: false,
  do_not_track: false,
  ...over,
});

beforeEach(() => {
  fetchTelemetryStatus.mockReset();
  setTelemetryConsent.mockReset();
});
afterEach(cleanup);

it.each([
  ["already answered", status({ responded: true })],
  ["DO_NOT_TRACK", status({ do_not_track: true })],
  ["unreadable status", null],
])("never asks when %s", async (_label, answer) => {
  const read = Promise.resolve(answer);
  fetchTelemetryStatus.mockReturnValue(read);
  const { container } = render(<UsageCountsBanner />);
  // The read has answered and its state update has committed.
  await act(() => read);
  expect(fetchTelemetryStatus).toHaveBeenCalledOnce();
  expect(container.innerHTML).toBe("");
});

it.each([
  ["Share", true],
  [USAGE_COUNTS_DECLINE_LABEL, false],
])("%s answers and hides the banner", async (button, enabled) => {
  fetchTelemetryStatus.mockResolvedValue(status());
  setTelemetryConsent.mockResolvedValue(status({ enabled, responded: true }));
  render(<UsageCountsBanner />);
  fireEvent.click(await screen.findByRole("button", { name: button }));
  expect(setTelemetryConsent).toHaveBeenCalledWith(enabled);
  await waitFor(() => expect(screen.queryByRole("region", { name: "Usage counts" })).toBeNull());
});

it("a failed save keeps asking and says so", async () => {
  fetchTelemetryStatus.mockResolvedValue(status());
  setTelemetryConsent.mockResolvedValue(null);
  render(<UsageCountsBanner />);
  fireEvent.click(await screen.findByRole("button", { name: "Share" }));
  expect((await screen.findByRole("alert")).textContent).toBe("Couldn't save. Try again.");
  expect(screen.getByRole("region", { name: "Usage counts" })).toBeTruthy();
});

it("an unreadable status is read again once the banner shows, as after a reconnect", async () => {
  fetchTelemetryStatus.mockResolvedValueOnce(null).mockResolvedValueOnce(status());
  const { rerender } = render(<UsageCountsBanner />);
  await waitFor(() => expect(fetchTelemetryStatus).toHaveBeenCalledOnce());
  rerender(<UsageCountsBanner hidden />);
  rerender(<UsageCountsBanner />);
  expect(await screen.findByRole("region", { name: "Usage counts" })).toBeTruthy();
  expect(fetchTelemetryStatus).toHaveBeenCalledTimes(2);
});

it("an answer saved elsewhere while the first read is pending keeps the banner closed", async () => {
  let reply!: (s: TelemetryStatus) => void;
  const read = new Promise<TelemetryStatus>((r) => (reply = r));
  fetchTelemetryStatus.mockReturnValue(read);
  const { container } = render(<UsageCountsBanner />);
  expect(fetchTelemetryStatus).toHaveBeenCalledOnce();
  // The read's answer is queued before React renders the consent update.
  await act(async () => {
    notifyTelemetryConsent(status({ responded: true }));
    reply(status());
    await read;
  });
  expect(container.innerHTML).toBe("");
});
