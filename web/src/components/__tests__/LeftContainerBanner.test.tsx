// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  acknowledgeLeftContainer,
  getLeftContainerAcknowledgements,
  type LeftContainerAcknowledgementResult,
} from "../../lib/api";
import { LeftContainerBanner } from "../LeftContainerBanner";

vi.mock("../../lib/api", () => ({
  getLeftContainerAcknowledgements: vi.fn(),
  acknowledgeLeftContainer: vi.fn(),
}));
const read = vi.mocked(getLeftContainerAcknowledgements);
const acknowledge = vi.mocked(acknowledgeLeftContainer);
const at = (count: number, id = "s1") => (
  <LeftContainerBanner session={{ id, left_container: `left at tcp://old for ${id}`, left_container_count: count }} />
);
const dismiss = async () => fireEvent.click(await screen.findByRole("button", { name: /^dismiss/i }));

beforeEach(() => {
  vi.resetAllMocks();
  read.mockResolvedValue({});
  acknowledge.mockImplementation(async (_id, { count }) => ({ kind: "ok", count }));
});
afterEach(cleanup);

it("does not flash a dismissed notice while loading, and shows identical text for a new occurrence", async () => {
  const initial = Promise.withResolvers<Record<string, number> | null>();
  read.mockReturnValueOnce(initial.promise);
  const view = render(at(2));
  await waitFor(() => expect(read).toHaveBeenCalledOnce());
  expect(screen.queryByRole("status")).toBeNull();
  expect(screen.queryByRole("button")).toBeNull();
  await act(async () => {
    initial.resolve({ s1: 2 });
    await initial.promise;
  });
  expect(screen.queryByRole("status")).toBeNull();
  view.rerender(at(1));
  expect(screen.queryByRole("status")).toBeNull();
  view.rerender(at(4));
  expect(screen.getByRole("status").textContent).toBe("left at tcp://old for s1");
  await dismiss();
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(read).toHaveBeenCalledWith("web");
  expect(acknowledge).toHaveBeenCalledWith("s1", { surface: "web", count: 4 });
});

it("shows an actionable warning when the acknowledgement read fails", async () => {
  read.mockResolvedValueOnce(null);
  render(at(1));
  expect((await screen.findByRole("status")).textContent).toBe("left at tcp://old for s1");
  await dismiss();
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(acknowledge).toHaveBeenCalledWith("s1", { surface: "web", count: 1 });
});

it.each(["ok", "error"] as const)("a late older write %s cannot undo a newer acknowledgement", async (kind) => {
  const older = Promise.withResolvers<LeftContainerAcknowledgementResult>();
  const newer = Promise.withResolvers<LeftContainerAcknowledgementResult>();
  acknowledge.mockReturnValueOnce(older.promise).mockReturnValueOnce(newer.promise);
  const view = render(at(1));
  await dismiss();
  await waitFor(() => expect(acknowledge).toHaveBeenCalledTimes(1));
  view.rerender(at(2));
  await dismiss();
  await waitFor(() => expect(acknowledge).toHaveBeenCalledTimes(2));
  await act(async () => {
    newer.resolve({ kind: "ok", count: 2 });
    await newer.promise;
  });
  expect(screen.queryByRole("status")).toBeNull();
  await act(async () => {
    older.resolve(kind === "ok" ? { kind, count: 1 } : { kind, message: "Save failed" });
    await older.promise;
  });
  expect(screen.queryByRole("status")).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
  view.rerender(at(3));
  expect(screen.getByRole("status")).toBeTruthy();
});

it("an older failed save cannot hide the newer occurrence's retry", async () => {
  const older = Promise.withResolvers<LeftContainerAcknowledgementResult>();
  acknowledge.mockReturnValueOnce(older.promise).mockResolvedValueOnce({ kind: "error", message: "Save failed" });
  const view = render(at(1));
  await dismiss();
  await waitFor(() => expect(acknowledge).toHaveBeenCalledTimes(1));
  view.rerender(at(2));
  await dismiss();
  await screen.findByRole("alert");
  await act(async () => {
    older.resolve({ kind: "error", message: "Old save failed" });
    await older.promise;
  });
  fireEvent.click(screen.getByRole("button", { name: /retry dismissing/i }));
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(acknowledge).toHaveBeenLastCalledWith("s1", { surface: "web", count: 2 });
});

it("keeps a failed dismissal visible and retries only on request", async () => {
  acknowledge.mockResolvedValueOnce({ kind: "error", message: "Save failed" });
  render(at(1));
  await dismiss();
  expect((await screen.findByRole("alert")).textContent).toContain("Couldn't save");
  expect(screen.getByRole("status")).toBeTruthy();
  expect(acknowledge).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("button", { name: /retry dismissing/i }));
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(acknowledge).toHaveBeenCalledTimes(2);
});

it.each(["read", "write", "error"] as const)("isolates a late %s after switching Sessions", async (source) => {
  const initial = Promise.withResolvers<Record<string, number> | null>();
  const pending = Promise.withResolvers<LeftContainerAcknowledgementResult>();
  if (source === "read") read.mockReturnValueOnce(initial.promise);
  else acknowledge.mockReturnValueOnce(pending.promise);
  const view = render(at(1));
  await waitFor(() => expect(read).toHaveBeenCalledTimes(1));
  if (source !== "read") {
    await dismiss();
    await waitFor(() => expect(acknowledge).toHaveBeenCalledTimes(1));
  }
  view.rerender(at(1, "s2"));
  await waitFor(() => expect(read).toHaveBeenCalledTimes(2));
  await act(async () => {
    if (source === "read") {
      initial.resolve({ s1: 10, s2: 10 });
      await initial.promise;
    } else {
      pending.resolve(source === "write" ? { kind: "ok", count: 10 } : { kind: "error", message: "Save failed" });
      await pending.promise;
    }
  });
  expect(screen.getByRole("status").textContent).toBe("left at tcp://old for s2");
  expect(screen.queryByRole("alert")).toBeNull();
  await dismiss();
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(acknowledge).toHaveBeenLastCalledWith("s2", { surface: "web", count: 1 });
});
