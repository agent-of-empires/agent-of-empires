import type { ContextResumeAvailability, ContextResumeUnavailableReason } from "../../lib/types";

const UNAVAILABLE_DETAIL: Record<ContextResumeUnavailableReason, string> = {
  agent_unsupported: "this agent has no verified native resume path",
  sandbox_unsupported: "the sandbox has no authoritative resume target",
  command_unsupported: "the launch command hides the agent behind a launcher",
  forced_fresh: "the next launch was explicitly reset",
  invalid_target: "the saved resume target is invalid",
  fork_pending: "the requested fork has not completed",
  previous_failure: "the previous resume attempt failed",
  no_target: "no resume target has been captured",
};

// An agent that never resumes, or a session with nothing to resume yet, is not news.
const QUIET: ReadonlySet<string> = new Set<ContextResumeUnavailableReason>(["agent_unsupported", "no_target"]);

/** The `ctx:no` badge's title, or null when the row gets no badge. */
export function contextResumeBadgeTitle(availability: ContextResumeAvailability | undefined): string | null {
  if (availability?.state !== "unavailable" || QUIET.has(availability.reason)) return null;
  const detail = UNAVAILABLE_DETAIL[availability.reason];
  return detail ? `Context resume unavailable: ${detail}` : "Context resume unavailable";
}
