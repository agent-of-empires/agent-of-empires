// @vitest-environment jsdom
import { act, renderHook, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, expect, it, onTestFinished, vi } from "vitest";
import { toastBus } from "../../lib/toastBus";
import { SETUP_READ_DEADLINE_MS, useFirstSessionOpen, useSetupStatus } from "../useSetupStatus";
import { mockToastApi } from "./fixtures";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  vi.useRealTimers();
  server.resetHandlers();
  toastBus.handler = null;
});
afterAll(() => server.close());

const status = (agent: boolean) => ({ finished: false, deferred: false, agent_installed: agent });

it("re-reads an agentless first run when the tab comes back", async () => {
  let agent = false;
  server.use(http.get("*/api/setup", () => HttpResponse.json(status(agent))));
  const { result } = renderHook(() => useSetupStatus(true));
  await waitFor(() => expect(result.current.status?.agent_installed).toBe(false));
  agent = true;
  act(() => void document.dispatchEvent(new Event("visibilitychange")));
  await waitFor(() => expect(result.current.status?.agent_installed).toBe(true));
});

it("a first read that never answers counts as failed after the deadline", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  server.use(http.get("*/api/setup", () => new Promise<Response>(() => {})));
  const { result } = renderHook(() => useSetupStatus(true));
  expect(result.current.status).toBeUndefined();
  act(() => vi.advanceTimersByTime(SETUP_READ_DEADLINE_MS));
  expect(result.current.status).toBeNull();
});

it("a failed first-run save is reported and still lets the form open, without blocking the page", async () => {
  server.use(http.patch("*/api/setup", () => HttpResponse.json({ error: "disk full" }, { status: 500 })));
  const errors: string[] = [];
  toastBus.handler = mockToastApi({ error: (message) => errors.push(message) });
  const open = vi.fn();
  const refresh = vi.fn(async () => null);
  const { result } = renderHook(() => useFirstSessionOpen(true, open, refresh));
  expect(result.current).toBe(true);
  await waitFor(() => expect(errors).toHaveLength(1));
  await waitFor(() => expect(result.current).toBe(false));
  expect(open).toHaveBeenCalledTimes(1);
  expect(refresh).not.toHaveBeenCalled();
});

it("saves first run only from the frame that opens the form, and leaving / before it waits for the next visit", async () => {
  const frames: FrameRequestCallback[] = [];
  const frame = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => frames.push(cb));
  onTestFinished(() => frame.mockRestore());
  server.use(http.patch("*/api/setup", () => new HttpResponse(null, { status: 204 })));
  const patches = vi.spyOn(globalThis, "fetch");
  onTestFinished(() => patches.mockRestore());
  const open = vi.fn();
  const refresh = vi.fn(async () => null);
  const { rerender } = renderHook(({ opens }) => useFirstSessionOpen(opens, open, refresh), {
    initialProps: { opens: true },
  });
  // A background tab holds this frame back.
  expect(frames).toHaveLength(1);
  expect(patches).not.toHaveBeenCalled();

  rerender({ opens: false });
  act(() => frames[0]!(0));
  expect(open).not.toHaveBeenCalled();
  expect(patches).not.toHaveBeenCalled();

  rerender({ opens: true });
  expect(frames).toHaveLength(2);
  act(() => frames[1]!(0));
  expect(open).toHaveBeenCalledOnce();
  expect(patches).toHaveBeenCalledOnce();
  await waitFor(() => expect(refresh).toHaveBeenCalledOnce());
});
