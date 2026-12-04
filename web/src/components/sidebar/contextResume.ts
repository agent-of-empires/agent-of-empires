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

/**
 * The `ctx:no` badge's title, or null when the row gets no badge. An agent that never resumes, or a Structured session
 * with no ACP session yet, is not news; a terminal row reports `no_target` only once stopped without a captured target.
 */
export function contextResumeBadgeTitle(
  availability: ContextResumeAvailability | undefined,
  structured: boolean,
): string | null {
  if (availability?.state !== "unavailable") return null;
  if (availability.reason === "agent_unsupported" || (structured && availability.reason === "no_target")) return null;
  const detail = UNAVAILABLE_DETAIL[availability.reason];
  return detail ? `Context resume unavailable: ${detail}` : "Context resume unavailable";
}
