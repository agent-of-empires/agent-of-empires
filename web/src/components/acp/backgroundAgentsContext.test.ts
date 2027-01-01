import { describe, expect, it } from "vitest";

import { reduceFrames, transcriptRowToActivity, type ActivityRow, type SubagentRecord } from "../../lib/acpTypes";
import { paneAgents } from "./backgroundAgentsContext";

const startedAt = "2026-01-01T00:00:00Z";
const finishedAt = "2026-01-01T00:04:00.123456Z";
const launch: ActivityRow = {
  id: "start-launch",
  kind: "tool_start",
  text: "Explore",
  at: startedAt,
  tool: { id: "launch", name: "Explore", kind: "think", args_preview: "{}", started_at: startedAt },
};
const current = transcriptRowToActivity(
  {
    id: "done-launch",
    group_id: "tool-launch",
    kind: "tool_complete",
    tool_call_id: "launch",
    text: "second text-only report",
    at: finishedAt,
    subagent_report_id: "current-completion",
  },
  "root",
);
const roster = (over: Partial<SubagentRecord> = {}): SubagentRecord => ({
  session_id: "child",
  parent_session_id: "root",
  parent_tool_call_id: "launch",
  state: "idle",
  stop_reason: "end_turn",
  cancel_capable: true,
  background: true,
  runs: 2,
  report_id: "current-completion",
  ...over,
});

describe("paneAgents resumed background reports", () => {
  it.each([
    ["launch and latest result", [launch, current]],
    ["only the latest result", [current]],
  ] as const)("shows the second text-only report and finish time from a cold roster with %s", (_label, rows) => {
    const [agent] = paneAgents([], [roster()], rows);
    expect(agent).toMatchObject({
      status: "completed",
      result: "second text-only report",
      endedAt: finishedAt,
      record: { report: "second text-only report", endedAt: finishedAt },
    });
    expect(agent!.record!.earlierReport).toBeUndefined();
  });

  it("does not present a stale first result as the current report before its replacement row arrives", () => {
    const first = {
      ...current,
      text: "first report",
      at: "2026-01-01T00:01:00Z",
      subagentReportId: "first-completion",
    };
    const [agent] = paneAgents([], [roster()], [launch, first]);
    expect(agent!.status).toBe("completed");
    expect(agent!.result).toBeNull();
    expect(agent!.endedAt).toBeNull();
    expect(agent!.record!.earlierReport).toBe("first report");
  });

  it.each([undefined, null])(
    "keeps a marked report historical after a silent resume clears its ID to %s",
    (cleared) => {
      const settledAt = "2026-01-01T00:05:00Z";
      const history = [
        { subagent: roster({ runs: 1 }), at: finishedAt },
        { subagent: roster({ state: "unknown", stop_reason: null, runs: 1 }), at: "2026-01-01T00:04:10Z" },
        {
          subagent: roster({ state: "running", stop_reason: null, runs: 1, report_id: cleared }),
          at: "2026-01-01T00:04:20Z",
        },
        { subagent: roster({ runs: 1, report_id: cleared }), at: settledAt },
      ];
      const { subagents } = reduceFrames(
        history.map((SubagentUpdated, i) => ({ session_id: "root", seq: i + 1, event: { SubagentUpdated } })),
      );
      const [live] = paneAgents([], subagents, [launch, current]);
      const [cold] = paneAgents([], [roster({ runs: 1, report_id: cleared })], [launch, current]);
      expect(live).toMatchObject({ status: "completed", result: null, endedAt: settledAt });
      expect(cold).toMatchObject({ status: "completed", result: null, endedAt: null });
      expect(live?.record?.earlierReport).toBe(current.text);
      expect(cold?.record?.earlierReport).toBe(current.text);
    },
  );

  it("shows the current resumed error rather than older roster error text", () => {
    const failed: ActivityRow = { ...current, kind: "tool_error", text: "current failure" };
    const [agent] = paneAgents([], [roster({ stop_reason: "error", error: "earlier failure" })], [launch, failed]);
    expect(agent).toMatchObject({ status: "error", endedAt: finishedAt });
    expect(agent!.record!.error).toBe("current failure");
  });

  it("keeps a current hand-back while running and during a terminal error", () => {
    const read = (over: Partial<SubagentRecord>, rows: ActivityRow[] = [current]) => {
      const [agent] = paneAgents([], [roster(over)], [launch, ...rows]);
      return agent;
    };
    expect(read({ state: "running", stop_reason: null })).toMatchObject({
      status: "running",
      result: current.text,
      endedAt: null,
    });
    const ended = { stop_reason: "error", error: "roster diagnostic" };
    expect(read(ended)).toMatchObject({
      status: "error",
      result: current.text,
      record: { error: "roster diagnostic" },
    });
    const failed: ActivityRow = { ...current, id: "done-error", kind: "tool_error", text: "terminal diagnostic" };
    expect(read(ended, [current, failed])).toMatchObject({
      status: "error",
      result: current.text,
      record: { error: "terminal diagnostic" },
    });
  });

  it.each([
    ["live cancellation", "2026-01-01T00:05:00Z"],
    ["cold snapshot without a cancellation timestamp", undefined],
  ])("retains the hand-back and uses only the cancellation time from %s", (_label, idle_since) => {
    const stopped: ActivityRow = {
      ...current,
      id: "stopped-launch",
      kind: "tool_stopped",
      subagentReportId: undefined,
    };
    const [agent] = paneAgents([], [roster({ stop_reason: "cancelled", idle_since })], [launch, current, stopped]);
    expect(agent).toMatchObject({ status: "stopped", result: current.text, endedAt: idle_since ?? null });
  });

  it("does not reuse the previous completion after cancellation clears its marker", () => {
    const [agent] = paneAgents([], [roster({ stop_reason: "cancelled", report_id: null })], [launch, current]);
    expect(agent!.status).toBe("stopped");
    expect(agent!.result).toBeNull();
    expect(agent!.endedAt).toBeNull();
  });
});
