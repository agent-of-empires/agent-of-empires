import { describe, expect, it } from "vitest";

import { workspaceQueuedReason } from "./sessionQueuedReason";
import type { SessionResponse } from "../../lib/types";

const row = (fields: Partial<SessionResponse>) =>
  ({ id: "s", tool: "codex", acp_worker_state: "running", ...fields }) as SessionResponse;

describe("workspaceQueuedReason", () => {
  const name = (agent: string | null | undefined) => (agent === "codex" ? "Codex" : String(agent));
  const busy = row({ id: "a", queue_reason: "turn_active" });
  const compacting = row({ id: "b", queue_reason: "compacting" });
  it.each([
    [
      "one reason for every session with messages",
      [busy, row({ id: "b", queue_reason: "turn_active" })],
      [1, 2],
      "sends when Codex finishes",
    ],
    ["mixed reasons", [busy, compacting], [1, 1], null],
    ["a session without messages doesn't count", [busy, compacting], [1, 0], "sends when Codex finishes"],
    ["one session with no reason", [busy, row({ id: "b" })], [1, 1], null],
    ["no queued messages at all", [busy], [0], null],
  ] as [string, SessionResponse[], number[], string | null][])("%s", (_label, sessions, counts, want) => {
    expect(workspaceQueuedReason(sessions, counts, name)).toBe(want);
  });
});
