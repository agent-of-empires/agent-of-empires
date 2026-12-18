import { describe, expect, it } from "vitest";
import { pickWorkerStoppedVariant } from "./workerStoppedBanner";

const T = "2026-01-01T00:00:00Z";
const base = { workerStopped: true, startupError: null, trashedAt: null, archivedAt: null, snoozedUntil: null };

describe("pickWorkerStoppedVariant", () => {
  it.each([
    ["not stopped", { workerStopped: false }, "none"],
    ["startup error owns the chrome", { startupError: "missing API key" }, "none"],
    ["trashed", { trashedAt: T }, "trashed"],
    ["trash wins over archive and snooze", { trashedAt: T, archivedAt: T, snoozedUntil: T }, "trashed"],
    // Reconnecting an archived or snoozed session would race the reconciler, which skips it.
    ["archived", { archivedAt: T }, "archived"],
    ["snoozed", { snoozedUntil: T }, "snoozed"],
    ["archive wins over snooze", { archivedAt: T, snoozedUntil: T }, "archived"],
    ["external teardown", {}, "generic"],
    ["empty startup error is not an error", { startupError: "" }, "generic"],
    ["empty startup error falls through to archived", { startupError: "", archivedAt: T }, "archived"],
    ["stopping yields the generic banner", { workerStopping: true }, "none"],
    ["stopping keeps triage banners", { workerStopping: true, archivedAt: T }, "archived"],
  ])("%s", (_label, overrides, expected) => {
    expect(pickWorkerStoppedVariant({ ...base, ...overrides })).toBe(expected);
  });
});
