/**
 * Per-turn step budget for the `streamText` tool loop.
 *
 * `AOE_AGENT_MAX_STEPS` sets how many model steps one user turn may take
 * before the loop stops. The default is 64: at the old hardcoded 16, a turn
 * that needed more than about 31 tool calls ended right after a tool result,
 * with no assistant reply (#6772).
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module
 * scope.
 */

import type { FinishReason, StoppedBy } from "ai";

/** Step budget used when `AOE_AGENT_MAX_STEPS` is unset or invalid. */
export const DEFAULT_MAX_STEPS = 64;

/** The environment variable that sets the per-turn step budget. */
export const MAX_STEPS_ENV = "AOE_AGENT_MAX_STEPS";

type Env = Record<string, string | undefined>;

/**
 * The step budget from `AOE_AGENT_MAX_STEPS`: a positive integer, or the
 * default when the variable is unset or blank. An invalid value also gets
 * the default, reported through `onInvalid` so a typo does not silently
 * shrink or grow the budget.
 */
export function maxSteps(
  env: Env = process.env,
  onInvalid: (value: string) => void = (value) =>
    process.stderr.write(
      `[aoe-agent] ${MAX_STEPS_ENV}=${JSON.stringify(value)} is not a positive integer; using ${DEFAULT_MAX_STEPS}\n`,
    ),
): number {
  const raw = env[MAX_STEPS_ENV]?.trim();
  if (!raw) return DEFAULT_MAX_STEPS;
  const parsed = /^\d+$/.test(raw) ? Number(raw) : NaN;
  if (!Number.isSafeInteger(parsed) || parsed < 1) {
    onInvalid(raw);
    return DEFAULT_MAX_STEPS;
  }
  return parsed;
}

/**
 * Notice appended to a turn the step budget cut off. It reads as a closing
 * remark, so it fits a turn that streamed no text and one that streamed a
 * preamble before its last tool call.
 */
export function cutoffNotice(stepBudget: number): string {
  return `\n[aoe-agent] stopped after ${stepBudget} steps; the turn was cut off before a final reply. Set ${MAX_STEPS_ENV} to a larger value to allow more steps.\n`;
}

/**
 * Whether a turn ended because the step budget ran out mid-work: the last
 * model call asked for more tool calls (`tool-calls`), and a `stopWhen`
 * condition, not the model, ended the loop. A turn that reaches the same
 * count and finishes on its own is not cut off.
 */
export function budgetExhausted(
  finishReason: FinishReason | undefined,
  stoppedBy: StoppedBy | undefined,
): boolean {
  return finishReason === "tool-calls" && stoppedBy === "stop-condition";
}
