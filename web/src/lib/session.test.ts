import { it, expect, beforeEach, afterEach, vi } from "vitest";
import { isSessionActive } from "./session";
import type { SessionResponse, SessionStatus } from "./types";

const NOW = Date.parse("2026-05-01T12:00:00Z");
const WINDOW = 20 * 60 * 1000;

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date(NOW));
});

afterEach(() => {
  vi.useRealTimers();
});

/** A session that entered its status `ago` ms before NOW. */
const session = (status: SessionStatus, ago: number): Pick<SessionResponse, "status" | "idle_entered_at"> => ({
  status,
  idle_entered_at: new Date(NOW - ago).toISOString(),
});

it("isSessionActive counts fresh idle only with a window, and accepts a bare status", () => {
  expect(isSessionActive(session("Idle", 1_000))).toBe(false);
  expect(isSessionActive(session("Idle", 1_000), WINDOW)).toBe(true);
  expect(isSessionActive(session("Idle", WINDOW + 1_000), WINDOW)).toBe(false);
  expect(isSessionActive("Running")).toBe(true);
  expect(isSessionActive("Idle")).toBe(false);
});
