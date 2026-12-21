import type { AcpState, ActivityRow } from "../../lib/acpTypes";

const PROMPT_KINDS: ReadonlyArray<ActivityRow["kind"]> = ["user_prompt", "user_diff_comments"];
/** Rows the Daemon or AoE adds around a turn; none of them is the Agent's answer. */
const NOT_AN_ANSWER: ReadonlyArray<ActivityRow["kind"]> = ["notice", "advisory", "empty_output", "context_reset"];

/**
 * The id of the last message when its turn ended without an answer, else null. The Daemon restarts an Agent that
 * refused a turn for its missing sign-in, which clears the startup error and leaves only this to go by.
 */
export function unansweredPromptId(
  state: Pick<AcpState, "activity" | "optimisticRows" | "turnActive" | "startupError" | "queuedPrompts">,
): string | null {
  // The startup error banner has its own sign-in steps, and a queued message is still going to be sent.
  if (state.turnActive || state.startupError !== null || state.queuedPrompts.length > 0) return null;
  const last = state.activity.findLast((row) => !NOT_AN_ANSWER.includes(row.kind));
  if (!last || !PROMPT_KINDS.includes(last.kind)) return null;
  // A refused send is marked on its optimistic row, or by the Daemon on its server row.
  if (last.notSent) return null;
  return state.optimisticRows.some((row) => row.id === last.id && row.notSent) ? null : last.id;
}

/** How an Agent signs in, shared by the startup error banner and the composer's sign-in popover. */
export interface SignInSteps {
  agentName: string;
  /** Run in a terminal where the Agent runs; null when aoe doesn't know the Agent's command. */
  command: string | null;
  /** The API key alternative, read from the environment that runs `aoe serve`. */
  apiKeyEnv: string | null;
}

export function signInSteps(agent: string | null | undefined, agentName: string, sandboxed: boolean): SignInSteps {
  if (agent === "claude" || agent === "claude-code") {
    return { agentName, command: "claude auth login", apiKeyEnv: "ANTHROPIC_API_KEY" };
  }
  if (agent === "codex") {
    // Codex's browser sign-in calls back to localhost, which a container can't receive.
    return { agentName, command: sandboxed ? "codex login --device-auth" : "codex login", apiKeyEnv: "OPENAI_API_KEY" };
  }
  return { agentName, command: null, apiKeyEnv: null };
}
