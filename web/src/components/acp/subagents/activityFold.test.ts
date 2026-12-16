import { describe, expect, it } from "vitest";

import { foldActivity, type ActivityNode } from "./activityFold";
import type { ActivityTool } from "./model";

const tool = (i: number, kind = "read", status: ActivityTool["status"] = "ok"): ActivityTool => ({
  id: `t${i}`,
  kind,
  name: kind,
  target: null,
  status,
});

const shape = (nodes: ActivityNode[]) =>
  nodes.map((n) => (n.type === "row" ? n.tool.id : `fold(${n.tools.map((t) => t.id).join(",")})`));

describe("foldActivity", () => {
  const kinds = (spec: string) => [...spec].map((k, i) => tool(i, k === "r" ? "read" : "execute"));

  it("shows a short list, or one that would fold whole, as rows", () => {
    expect(shape(foldActivity(kinds("rrrree")))).toEqual(["t0", "t1", "t2", "t3", "t4", "t5"]);
    expect(foldActivity(kinds("rrrrrrrrrr")).every((n) => n.type === "row")).toBe(true);
  });

  it("never folds across an error", () => {
    const tools = [tool(0), tool(1), tool(2, "read", "err"), ...Array.from({ length: 6 }, (_, i) => tool(i + 3))];
    expect(shape(foldActivity(tools))).toEqual(["t0", "t1", "t2", "fold(t3,t4,t5,t6,t7,t8)"]);
  });

  it("shows head and tail of a long run and keeps every error as a row", () => {
    const tools = Array.from({ length: 54 }, (_, i) =>
      tool(i, i % 2 ? "read" : "execute", i === 20 || i === 40 ? "err" : "ok"),
    );
    const nodes = foldActivity(tools);
    expect(shape(nodes).slice(0, 3)).toEqual(["t0", "t1", "t2"]);
    expect(shape(nodes).slice(-4)).toEqual(["t50", "t51", "t52", "t53"]);
    const rows = nodes.filter((n) => n.type === "row").map((n) => (n as { tool: ActivityTool }).tool.id);
    expect(rows).toContain("t20");
    expect(rows).toContain("t40");
    const folds = nodes.filter((n) => n.type === "fold") as Extract<ActivityNode, { type: "fold" }>[];
    expect(folds).toHaveLength(3);
    expect(folds.flatMap((f) => f.tools)).toHaveLength(54 - 3 - 4 - 2);
    expect(folds.every((f) => f.tools.every((t) => t.status !== "err"))).toBe(true);
  });
});
