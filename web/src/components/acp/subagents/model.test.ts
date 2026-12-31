import { describe, expect, it } from "vitest";

import type { ActivityRow, BackgroundAgent, SubagentRecord, ToolCall } from "../../../lib/acpTypes";
import type { ToolCardProps } from "../ToolCardChrome";
import { fromBackground, fromInline } from "./model";

const agent = (over: Partial<BackgroundAgent>): BackgroundAgent => ({
  agentId: "a",
  toolCallId: "t",
  description: "d",
  prompt: "p",
  model: "",
  status: "completed",
  startedAt: "2026-01-01T00:00:00Z",
  endedAt: "2026-01-01T00:01:00Z",
  toolCount: 1,
  tools: [{ name: "Read", title: "a.ts" }],
  lastTool: "Read",
  lastText: null,
  result: null,
  warning: null,
  ...over,
});

describe("fromBackground", () => {
  it("shows a failed child's own error over the generic fallback", () => {
    const failed = agent({ status: "error", error: "Authentication required" });
    expect(fromBackground(failed).error).toBe("Authentication required");
    expect(fromBackground(agent({ status: "error" })).error).toBe("background agent error");
  });
});

describe("fromInline", () => {
  it("shows a background child as background and running until it reports", () => {
    const tool: ToolCall = {
      id: "launch",
      name: "Explore",
      kind: "think",
      args_preview: "{}",
      started_at: "2026-01-01T00:00:00Z",
    };
    const roster: SubagentRecord = {
      session_id: "child",
      parent_session_id: "root",
      parent_tool_call_id: "launch",
      state: "running",
      cancel_capable: true,
      background: true,
    };
    const record = fromInline(tool, undefined, [], roster);
    expect(record.background).toBe(true);
    expect(record.status).toBe("running");
    expect(record.report).toBe("");
  });
});

describe("fromInline activity rows", () => {
  const launch: ToolCall = {
    id: "task",
    name: "Task",
    kind: "other",
    args_preview: "{}",
    started_at: "2026-01-01T00:00:00Z",
  };
  const child = (id: string, name: string, args: Record<string, string>, kind = "other"): ToolCall => ({
    id,
    name,
    kind,
    args_preview: JSON.stringify(args),
    started_at: "2026-01-01T00:00:00Z",
  });

  it("ends a foreground card the turn stopped, at the stop time, with its open calls stopped", () => {
    const stopped: ActivityRow = { id: "s", kind: "tool_stopped", text: "", at: "2026-01-01T00:02:00Z" };
    const record = fromInline(launch, stopped, [{ tool: child("a", "Read", {}) }]);
    expect(record.status).toBe("stopped");
    expect(record.endedAt).toBe("2026-01-01T00:02:00Z");
    expect(record.report).toBe("");
    expect(record.tools[0]!.status).toBe("stopped");
  });
});

describe("fromInline resumed background child", () => {
  const launch: ToolCall = {
    id: "launch",
    name: "Explore",
    kind: "think",
    args_preview: "{}",
    started_at: "2026-01-01T00:00:00Z",
  };
  const first: ActivityRow = {
    id: "r",
    kind: "tool_complete",
    text: "first report",
    at: "2026-01-01T00:01:00Z",
  };
  const call = (startedAt: string, endedAt?: string): ToolCardProps => ({
    tool: { id: startedAt, name: "Read", kind: "read", args_preview: "{}", started_at: startedAt },
    result: endedAt ? { id: `d-${startedAt}`, kind: "tool_complete", text: "", at: endedAt } : undefined,
  });
  const roster = (over: Partial<SubagentRecord> = {}): SubagentRecord => ({
    session_id: "child",
    parent_session_id: "root",
    parent_tool_call_id: "launch",
    state: "running",
    cancel_capable: true,
    background: true,
    ...over,
  });

  it("follows a running or waiting roster past the first result and keeps that report apart", () => {
    const running = fromInline(launch, first, [], roster());
    expect(running.status).toBe("running");
    expect(running.endedAt).toBeUndefined();
    expect(running.report).toBe("");
    expect(running.earlierReport).toBe("first report");
    expect(fromInline(launch, first, [], roster({ state: "requires_action" })).status).toBe("waiting");
  });

  it("settles an idle child that ran again at its last call, not the first result", () => {
    const calls = [call("2026-01-01T00:02:00Z", "2026-01-01T00:03:00Z")];
    const record = fromInline(launch, first, calls, roster({ state: "idle", stop_reason: "end_turn" }));
    expect(record.status).toBe("done");
    expect(record.endedAt).toBe("2026-01-01T00:03:00Z");
    expect(record.report).toBe("");
    expect(record.earlierReport).toBe("first report");
  });

  it("keeps the first report of a child that ran once, or carries no run count", () => {
    const once = roster({ state: "idle", stop_reason: "end_turn", runs: 1 });
    for (const idle of [once, roster({ state: "idle", stop_reason: "end_turn" })]) {
      const record = fromInline(launch, first, [], idle);
      expect(record.report).toBe("first report");
      expect(record.earlierReport).toBeUndefined();
      expect(record.endedAt).toBe(first.at);
    }
  });

  it("fails an idle resumed child from its roster error, not the first result", () => {
    const calls = [call("2026-01-01T00:02:00Z", "2026-01-01T00:03:00Z")];
    const idle = roster({ state: "idle", stop_reason: "error", error: "boom" });
    const record = fromInline(launch, first, calls, idle);
    expect(record.status).toBe("failed");
    expect(record.error).toBe("boom");
  });

  it("uses the second text-only completion and its finish time from a cold roster", () => {
    const current: ActivityRow = {
      ...first,
      text: "second report",
      at: "2026-01-01T00:04:00.123456Z",
      subagentReportId: "current-completion",
    };
    const record = fromInline(
      launch,
      current,
      [],
      roster({
        state: "idle",
        stop_reason: "end_turn",
        runs: 2,
        report_id: "current-completion",
      }),
    );
    expect(record.status).toBe("done");
    expect(record.report).toBe("second report");
    expect(record.endedAt).toBe(current.at);
    expect(record.earlierReport).toBeUndefined();
  });

  it.each([undefined, "earlier-completion"])("does not accept an older result with marker %s", (subagentReportId) => {
    const record = fromInline(
      launch,
      { ...first, subagentReportId },
      [],
      roster({
        state: "idle",
        stop_reason: "end_turn",
        report_id: "current-completion",
      }),
    );
    expect(record.report).toBe("");
    expect(record.earlierReport).toBe("first report");
    expect(record.endedAt).toBeUndefined();
  });

  it("keeps cancellation without a completion marker from restoring an earlier report", () => {
    const record = fromInline(
      launch,
      { ...first, subagentReportId: "earlier-completion" },
      [],
      roster({
        state: "idle",
        stop_reason: "cancelled",
        runs: 2,
        report_id: null,
      }),
    );
    expect(record.status).toBe("stopped");
    expect(record.report).toBe("");
    expect(record.earlierReport).toBe("first report");
    expect(record.endedAt).toBeUndefined();
  });

  it("accepts a current resumed error and its finish time", () => {
    const current: ActivityRow = {
      ...first,
      kind: "tool_error",
      text: "resumed error",
      at: "2026-01-01T00:04:00Z",
      subagentReportId: "current-error",
    };
    const record = fromInline(
      launch,
      current,
      [],
      roster({
        state: "idle",
        stop_reason: "error",
        error: "roster error",
        runs: 2,
        report_id: "current-error",
      }),
    );
    expect(record.status).toBe("failed");
    expect(record.error).toBe("resumed error");
    expect(record.endedAt).toBe(current.at);
    expect(record.earlierReport).toBeUndefined();
  });

  it.each(["running", "requires_action"] as const)("shows a current hand-back without settling %s", (state) => {
    const record = fromInline(
      launch,
      { ...first, text: "current hand-back", subagentReportId: "current" },
      [call("2026-01-01T00:02:00Z")],
      roster({ state, report_id: "current" }),
    );
    expect(record.status).toBe(state === "running" ? "running" : "waiting");
    expect(record.report).toBe("current hand-back");
    expect(record.earlierReport).toBeUndefined();
    expect(record.endedAt).toBeUndefined();
    expect(record.tools[0]!.status).toBe("running");
  });

  it("still follows a running roster when the launch call was stopped", () => {
    const stopped: ActivityRow = { id: "s", kind: "tool_stopped", text: "", at: "2026-01-01T00:01:00Z" };
    const record = fromInline(launch, stopped, [], roster());
    expect(record.status).toBe("running");
    expect(record.earlierReport).toBeUndefined();
  });
});
