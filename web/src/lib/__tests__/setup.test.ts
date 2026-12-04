import { describe, expect, it } from "vitest";
import type { SetupStatus, SetupStep, SetupStepKey } from "../api";
import { firstOpenIndex, openRequiredStep, shouldRedirectToSetup } from "../setup";

const KEYS: SetupStepKey[] = ["agents", "project", "first_session"];

function status(over: Partial<SetupStatus> = {}, steps: Partial<Record<SetupStepKey, Partial<SetupStep>>> = {}) {
  return {
    finished: false,
    deferred: false,
    tmux: true,
    git: true,
    agent_hooks_acknowledged: true,
    steps: KEYS.map((key) => ({
      key,
      required: key === "agents",
      configured: false,
      confirmed: false,
      skipped: false,
      ...steps[key],
    })),
    ...over,
  } satisfies SetupStatus;
}

const viewer = { readOnly: false, cityhall: false, automated: false };

describe("shouldRedirectToSetup", () => {
  it("redirects only an unfinished, undeferred, writable dashboard root", () => {
    expect(shouldRedirectToSetup({ ...viewer, status: status(), pathname: "/" })).toBe(true);
    for (const [label, over] of [
      ["deep link", { pathname: "/settings/theme" }],
      ["finished", { status: status({ finished: true }) }],
      ["deferred", { status: status({ deferred: true }) }],
      ["read-only", { readOnly: true }],
      ["CityHall", { cityhall: true }],
      ["automated", { automated: true }],
      ["status unavailable", { status: null }],
    ] as const) {
      expect(shouldRedirectToSetup({ ...viewer, status: status(), pathname: "/", ...over }), label).toBe(false);
    }
  });
});

describe("step progress", () => {
  it("opens on the first step that is neither done nor skipped", () => {
    const agentSeen = { configured: true, confirmed: true };
    expect(firstOpenIndex(status({}, { agents: agentSeen, project: { configured: true } }).steps)).toBe(2);
    expect(firstOpenIndex(status({}, { agents: agentSeen, project: { skipped: true } }).steps)).toBe(2);
    // An agent found on PATH isn't a choice: setup still opens on Agent.
    expect(firstOpenIndex(status({}, { agents: { configured: true }, project: { configured: true } }).steps)).toBe(0);
    const all = Object.fromEntries(KEYS.map((k) => [k, { configured: true }]));
    expect(firstOpenIndex(status({}, all).steps)).toBe(0);
  });

  it("blocks finish on an unconfigured required step", () => {
    expect(openRequiredStep(status().steps)?.key).toBe("agents");
    expect(openRequiredStep(status({}, { agents: { configured: true } }).steps)).toBeUndefined();
  });
});
