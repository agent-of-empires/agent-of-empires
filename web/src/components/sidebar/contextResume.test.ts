import { describe, expect, it } from "vitest";

import { contextResumeBadgeTitle } from "./contextResume";
import type { ContextResumeAvailability } from "../../lib/types";

const unavailable = (reason: string) => ({ state: "unavailable", reason }) as ContextResumeAvailability;

describe("contextResumeBadgeTitle", () => {
  it.each([
    ["a shell or custom agent that never resumes", unavailable("agent_unsupported"), null],
    ["a Structured session with no ACP session yet", unavailable("no_target"), null, true],
    [
      "a stopped terminal session that never captured a target",
      unavailable("no_target"),
      "Context resume unavailable: no resume target has been captured",
    ],
    ["an available resume", { state: "available" } as ContextResumeAvailability, null],
    ["an unreported state", undefined, null],
    [
      "a resuming agent whose last resume failed",
      unavailable("previous_failure"),
      "Context resume unavailable: the previous resume attempt failed",
    ],
    [
      "a resuming agent behind a launcher",
      unavailable("command_unsupported"),
      "Context resume unavailable: the launch command hides the agent behind a launcher",
    ],
    ["a reason this build does not know", unavailable("future_reason"), "Context resume unavailable"],
  ] as const)("%s", (_, availability, want, structured = false) => {
    expect(contextResumeBadgeTitle(availability, structured)).toBe(want);
  });
});
