import { describe, expect, it } from "vitest";

import { contextResumeBadgeTitle } from "./contextResume";
import type { ContextResumeAvailability } from "../../lib/types";

const unavailable = (reason: string) => ({ state: "unavailable", reason }) as ContextResumeAvailability;

describe("contextResumeBadgeTitle", () => {
  it.each([
    ["a shell or custom agent that never resumes", unavailable("agent_unsupported"), null],
    ["a first session with nothing captured yet", unavailable("no_target"), null],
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
  ])("%s", (_, availability, want) => {
    expect(contextResumeBadgeTitle(availability)).toBe(want);
  });
});
