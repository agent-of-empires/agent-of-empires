import { describe, expect, it } from "vitest";
import type { SetupStatus } from "../api";
import { shouldOpenFirstSession } from "../setup";

const status = (over: Partial<SetupStatus> = {}): SetupStatus => ({
  finished: false,
  deferred: false,
  agent_installed: true,
  ...over,
});

const viewer = { readOnly: false, cityhall: false, automated: false, pathname: "/", status: status() };

describe("shouldOpenFirstSession", () => {
  it("opens only on an unfinished, undeferred, writable dashboard root with an agent", () => {
    expect(shouldOpenFirstSession(viewer)).toBe(true);
    for (const [label, over] of [
      ["deep link", { pathname: "/settings/theme" }],
      ["finished", { status: status({ finished: true }) }],
      ["deferred", { status: status({ deferred: true }) }],
      ["no agent", { status: status({ agent_installed: false }) }],
      ["read-only", { readOnly: true }],
      ["CityHall", { cityhall: true }],
      ["automated", { automated: true }],
      ["status unavailable", { status: null }],
    ] as const) {
      expect(shouldOpenFirstSession({ ...viewer, ...over }), label).toBe(false);
    }
  });
});
