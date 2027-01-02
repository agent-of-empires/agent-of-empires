import { describe, expect, it } from "vitest";

import { deriveRowModel, rowSubagentGroups } from "../sidebar/rowModel";
import { EMPTY_OPTIMISTIC } from "../../lib/sidebarOptimistic";
import type { SessionResponse } from "../../lib/types";
import { makeSession, makeWorkspace } from "./fixtures";

const derive = (sessions: SessionResponse[], pluginAttention: ReadonlySet<string>) =>
  deriveRowModel(makeWorkspace("w", sessions), EMPTY_OPTIMISTIC, {
    idleDecayWindowMs: 0,
    isActive: false,
    unreadIndicatorEnabled: false,
    pluginAttention,
  });

describe("deriveRowModel plugin attention (#4446)", () => {
  it.each<[string, Partial<SessionResponse>, string[], boolean, string]>([
    ["a toned idle session", {}, ["s1"], true, "needs your attention"],
    ["an untoned idle session", {}, [], false, "needs your attention"],
    ["a toned Error session keeps the error hint", { status: "Error" }, ["s1"], true, "needs attention (error)"],
    ["a toned Waiting session keeps the waiting hint", { status: "Waiting" }, ["s1"], true, "waiting for you"],
    ["a toned archived session", { archived_at: "2025-01-02T00:00:00Z" }, ["s1"], false, "needs your attention"],
    ["a toned snoozed session", { snoozed_until: "2099-01-01T00:00:00Z" }, ["s1"], false, "needs your attention"],
  ])("%s", (_name, over, toned, needsAttention, attentionHint) => {
    const model = derive([makeSession(over)], new Set(toned));
    expect(model.needsAttention).toBe(needsAttention);
    expect(model.attentionHint).toBe(attentionHint);
  });
});

describe("deriveRowModel grouped activity", () => {
  it("takes status and activity from the same grouped session, not the first one", () => {
    const model = derive(
      [
        makeSession({ id: "idle", status: "Idle", activity: "Idle session activity" }),
        makeSession({ id: "error", status: "Error", activity: "Error session activity" }),
      ],
      new Set(),
    );
    expect(model.status).toBe("Error");
    expect(model.activity).toBe("Error session activity");
  });
});

describe("rowSubagentGroups", () => {
  const kids = (prefix: string, n: number) =>
    Array.from({ length: n }, (_, i) => ({
      id: `${prefix}${i + 1}`,
      title: `${prefix}${i + 1}`,
      state: "running" as const,
    }));
  const session = (id: string, title: string, n: number, total = n) =>
    makeSession({ id, title, subagents: n ? kids(id, n) : undefined, subagents_total: n ? total : undefined });
  it.each<[string, SessionResponse[], string | null, string[]]>([
    ["one session keeps all five and no label", [session("a", "A", 5, 6)], null, ["-:a1,a2,a3,a4,a5+1"]],
    [
      "two full sessions fill the cap round-robin in daemon order",
      [session("a", "A", 5), session("b", "B", 5, 7)],
      null,
      ["A:a1,a2,a3+2", "B:b1,b2+5"],
    ],
    ["only the second session has subagents", [session("a", "A", 0), session("b", "B", 2)], null, ["B:b1,b2+0"]],
    [
      "an untitled session reads as the branch",
      [session("a", "A", 1), session("b", " ", 1)],
      "feat",
      ["A:a1+0", "feat:b1+0"],
    ],
  ])("%s", (_name, sessions, branch, want) => {
    const groups = rowSubagentGroups(makeWorkspace("w", sessions, { branch }));
    expect(groups.map((g) => `${g.label ?? "-"}:${g.shown.map((c) => c.id).join(",")}+${g.hidden}`)).toEqual(want);
  });
});
