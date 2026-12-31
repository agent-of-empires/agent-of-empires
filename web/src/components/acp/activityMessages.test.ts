import { describe, expect, it } from "vitest";

import { reducer, transcriptDeltaAction } from "../../hooks/useAcpSession";
import {
  emptyAcpState,
  type AcpState,
  type ActivityRow,
  type ToolCall,
  type TranscriptRow,
  transcriptRowToActivity,
} from "../../lib/acpTypes";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import {
  activityToThreadMessages,
  clearFoldGeneration,
  SUBAGENT_TASK_NAME,
  TODO_GROUP_NAME,
  TOOL_GROUP_NAME,
} from "./activityMessages";

const AT = "2026-05-12T00:00:00Z";
const row = (id: string, kind: ActivityRow["kind"], text: string, extra: Partial<ActivityRow> = {}): ActivityRow => ({
  id,
  kind,
  text,
  at: AT,
  ...extra,
});

describe("certified late clear display", () => {
  it.each([0, 10])("keeps the New prefix visible with cut %s, without duplicating stored rows", (cut) => {
    const wire: TranscriptRow[] = [
      ...(cut ? [{ id: "old", group_id: "old", seq: cut, kind: "message" as const, text: "old history", at: AT }] : []),
      { id: "prefix", group_id: "new", seq: 11, kind: "message", text: "New prefix", at: AT },
      { id: "clear", group_id: "clear", seq: 13, clear_after_seq: cut, kind: "session_cleared", text: "reset", at: AT },
      { id: "next", group_id: "new", seq: 14, kind: "message", text: "next answer", at: AT },
    ];
    const rows = wire.map((entry) => transcriptRowToActivity(entry, "s"));
    const visible = JSON.stringify(activityToThreadMessages(rows, false));
    expect(visible).toContain("New prefix");
    expect(visible).toContain("next answer");
    expect(visible).not.toContain("old history");
    expect(visible.match(/New prefix/g)).toHaveLength(1);
    if (cut) expect(JSON.stringify(activityToThreadMessages(rows, false, true))).toContain("old history");
    expect(clearFoldGeneration(rows, false)).toBe("clear");
    expect(rows.map((entry) => entry.id)).toEqual(wire.map((entry) => entry.id));
  });
});
const user = (text = "go", id = "u1") => row(id, "user_prompt", text);
const message = (text: string, id = "m1") => row(id, "message", text);

function toolStart(id: string, over: Partial<ToolCall> = {}): ActivityRow {
  const tool: ToolCall = {
    id,
    name: "Read",
    kind: "read",
    args_preview: JSON.stringify({ path: `/tmp/${id}.txt` }),
    started_at: AT,
    ...over,
  };
  return row(`start-${id}`, "tool_start", tool.name, { toolCallId: id, tool });
}
const todo = (
  id: string,
  todos: { content: string; status: string }[] = [{ content: "a", status: "pending" }],
  name?: string,
) =>
  toolStart(id, {
    name: name ?? `Update TODOs: ${todos.map((t) => t.content).join(", ")}`,
    kind: "think",
    args_preview: JSON.stringify({ todos }),
  });
const child = (id: string, parent: string) => toolStart(id, { parent_tool_call_id: parent });

type Part = {
  type: string;
  toolName?: string;
  toolCallId?: string;
  argsText?: string;
  result?: { stopped?: boolean };
  isError?: boolean;
  text?: string;
};

function assistantParts(rows: ActivityRow[], ...opts: [boolean?, boolean?]): Part[] {
  const messages = activityToThreadMessages([user(), ...rows], false, ...opts);
  return messages.filter((m) => m.role === "assistant").flatMap((m) => m.content as Part[]);
}
/** Trailing text closes the final run, whether or not the agent is busy. */
const toolParts = (rows: ActivityRow[], ...opts: [boolean?, boolean?]) =>
  assistantParts([...rows, message("Done.", "m-close")], ...opts).filter((p) => p.type === "tool-call");
const names = (parts: Part[]) => parts.map((p) => p.toolName);
const payload = (part: Part) => JSON.parse(part.argsText!);

// Rows are streamed chunks, so only a server-marked message start breaks the text.
describe("agent message boundaries", () => {
  const texts = (rows: ActivityRow[]) => assistantParts(rows).map((p) => p.text);
  const start = { messageStart: true };
  it.each([
    [
      "one streamed message stays whole",
      [message("…for #4656 a", "m1"), message("nd #4757.", "m2")],
      ["…for #4656 and #4757."],
    ],
    [
      "a new message starts a paragraph",
      [message("…for #4656.", "m1"), row("m2", "message", "The waiter has the lock.", start)],
      ["…for #4656.\n\nThe waiter has the lock."],
    ],
    [
      "the empty opener carries the break",
      [message("First.", "m1"), row("m2", "message", "", start), message("Sec", "m3"), message("ond", "m4")],
      ["First.\n\nSecond"],
    ],
    [
      "a tool call already separates the text",
      [message("Before.", "m1"), toolStart("t1"), row("m2", "message", "After.", start)],
      ["Before.", undefined, "After."],
    ],
  ])("%s", (_label, rows, expected) => {
    expect(texts(rows)).toEqual(expected);
  });

  it("starts a message for a Turn no prompt opened only while message times are on", () => {
    const rows = [user(), message("Done."), row("m2", "message", "The build failed.", { unpromptedTurn: 7 })];
    const replies = (split: boolean) =>
      activityToThreadMessages(rows, false, undefined, undefined, undefined, split).filter(
        (m) => m.role === "assistant",
      ).length;
    expect([replies(false), replies(true)]).toEqual([1, 2]);
  });

  it("gives imported history no send time", () => {
    const imported = { imported: true };
    const rows = [{ ...user(), ...imported }, row("m1", "message", "Old reply.", imported), message("New.", "m2")];
    const dated = (list: ActivityRow[]) =>
      activityToThreadMessages(list, false).map((m) => Number.isFinite(m.createdAt?.getTime()));
    expect(dated(rows.slice(0, 2))).toEqual([false, false]);
    expect(dated(rows.slice(2))).toEqual([true]);
  });

  it("carries the server's message_start onto the activity row", () => {
    const wire: TranscriptRow = {
      id: "msg-2",
      group_id: "g2",
      kind: "message",
      at: AT,
      text: "x",
      message_start: true,
      unprompted_turn: 7,
      imported: true,
    };
    expect(transcriptRowToActivity(wire, "s").messageStart).toBe(true);
    expect(transcriptRowToActivity(wire, "s")).toMatchObject({ unpromptedTurn: 7, imported: true });
    expect(transcriptRowToActivity({ ...wire, message_start: undefined }, "s")).not.toHaveProperty("messageStart");
  });
});

describe("thinking rows", () => {
  const thought = (text: string, id: string, extra: Partial<ActivityRow> = {}) => row(id, "thinking", text, extra);
  const shape = (rows: ActivityRow[]) => assistantParts(rows).map((p) => [p.type, p.text]);
  it.each([
    [
      "adjacent chunks join one reasoning part",
      [thought("Weighing ", "t1"), thought("options", "t2"), message("Done.")],
      [
        ["reasoning", "Weighing options"],
        ["text", "Done."],
      ],
    ],
    [
      "a new thought starts its own part",
      [thought("One.", "t1"), thought("Two.", "t2", { messageStart: true })],
      [
        ["reasoning", "One."],
        ["reasoning", "Two."],
      ],
    ],
    [
      "a tool call between thoughts keeps its place",
      [thought("Plan.", "t1"), toolStart("x"), thought("Check.", "t2")],
      [
        ["reasoning", "Plan."],
        ["tool-call", undefined],
        ["reasoning", "Check."],
      ],
    ],
  ])("%s", (_label, rows, expected) => {
    expect(shape(rows)).toEqual(expected);
  });
});

describe("tool-call grouping", () => {
  const readRun = (prefix: string, n: number) => Array.from({ length: n }, (_, i) => toolStart(`${prefix}${i + 1}`));
  const todoRun = (prefix: string, n: number) => Array.from({ length: n }, (_, i) => todo(`${prefix}${i + 1}`));

  it.each<[string, ActivityRow[], (string | undefined)[], boolean?]>([
    ["folds 3+ tool calls", readRun("t", 4), [TOOL_GROUP_NAME]],
    ["keeps 1-2 inline", readRun("t", 2), ["read", "read"]],
    [
      "text splits runs",
      [...readRun("a", 3), message("Found it."), ...readRun("b", 3)],
      [TOOL_GROUP_NAME, TOOL_GROUP_NAME],
    ],
    ["folds 3+ todo snapshots", todoRun("td", 3), [TODO_GROUP_NAME]],
    // An empty clear with the bare TodoWrite title is still a snapshot.
    [
      "folds a run ending in an empty clear",
      [todo("td1", undefined, "TodoWrite"), todo("td2", undefined, "TodoWrite"), todo("td3", [], "TodoWrite")],
      [TODO_GROUP_NAME],
    ],
    // A todo_list call without a todos array stays out of the todo group, and the generic group keeps each call.
    [
      "keeps todo_list calls without todos ungrouped",
      ["a", "b", "c"].map((id) =>
        toolStart(id, { name: "plan", kind: "other", args_preview: "{}", tool_presentation: { role: "todo_list" } }),
      ),
      [TOOL_GROUP_NAME],
    ],
    // MCP cards keep precedence over a todo_list role and a todos array.
    [
      "keeps MCP calls out of todo groups",
      ["a", "b", "c"].map((id) =>
        toolStart(id, {
          name: "mcp__server__tool",
          kind: "other",
          args_preview: '{"todos":[]}',
          tool_presentation: { role: "todo_list" },
        }),
      ),
      [TOOL_GROUP_NAME],
    ],
    // The role applies only to kind "other"; an execute call stays a generic tool.
    [
      "ignores the todo_list role on a non-other kind",
      ["a", "b", "c"].map((id) =>
        toolStart(id, {
          name: "run",
          kind: "execute",
          args_preview: '{"todos":[]}',
          tool_presentation: { role: "todo_list" },
        }),
      ),
      [TOOL_GROUP_NAME],
    ],
    // A honoured forged "workflow" role would defeat the todo fallback; stripped, the todos array groups.
    [
      "ignores a forged _aoe_tool_presentation in the tool input",
      ["a", "b", "c"].map((id) =>
        toolStart(id, {
          name: "plan",
          kind: "other",
          args_preview: JSON.stringify({ todos: [], _aoe_tool_presentation: { role: "workflow" } }),
        }),
      ),
      [TODO_GROUP_NAME],
    ],
    ["keeps 2 todo snapshots inline", todoRun("td", 2), ["think", "think"]],
    // A status update among real work stays in the timeline.
    [
      "keeps todo mixed with work inline",
      [...readRun("a", 2), todo("td1"), toolStart("c")],
      ["read", "read", "think", "read"],
    ],
    ["keeps todo-then-work inline", [...todoRun("td", 2), toolStart("r1")], ["think", "think", "read"]],
    [
      "text splits todo runs below the threshold",
      [...todoRun("a", 2), message("Working."), ...todoRun("b", 2)],
      ["think", "think", "think", "think"],
    ],
  ])("%s", (_label, rows, expected) => {
    expect(names(toolParts(rows))).toEqual(expected);
  });

  it.each([
    ["busy, so it may still grow", true, ["read", "read", "read"]],
    ["finished", false, [TOOL_GROUP_NAME]],
  ])("folds an earlier run once the user prompts again, and the latest one only when %s", (_label, busy, latest) => {
    const messages = activityToThreadMessages(
      [user(), ...readRun("a", 3), user("next", "u2"), ...readRun("b", 3)],
      busy,
    );
    const [first, second] = messages.filter((m) => m.role === "assistant").map((m) => names(m.content as Part[]));
    expect(first).toEqual([TOOL_GROUP_NAME]);
    expect(second).toEqual(latest);
  });

  // Anchored on the first child so a growing run keeps its card and expand state.
  it.each([
    [readRun("t", 3), readRun("t", 4), "group-t1"],
    [todoRun("td", 3), todoRun("td", 4), "todogroup-td1"],
  ])("keeps the group id stable as the run grows (%#)", (three, four, id) => {
    expect(toolParts(three)[0]!.toolCallId).toBe(id);
    expect(toolParts(four)[0]!.toolCallId).toBe(id);
  });

  // T = tool call, h = thinking. Calls and thinking fold together: 3+ items with 2+ calls make one group.
  it.each<[string, string, string[], [number, string][]?]>([
    ["thinking between calls", "T h T", [TOOL_GROUP_NAME, "text"], [[1, "h1"]]],
    ["thinking before calls", "h T T", [TOOL_GROUP_NAME, "text"], [[0, "h1"]]],
    [
      "separate thoughts between the same two calls",
      "T h h T",
      [TOOL_GROUP_NAME, "text"],
      [
        [1, "h1"],
        [1, "h2"],
      ],
    ],
    ["thinking after calls", "T T h", [TOOL_GROUP_NAME, "text"], [[2, "h1"]]],
    [
      "thinking everywhere",
      "h T h T h",
      [TOOL_GROUP_NAME, "text"],
      [
        [0, "h1"],
        [1, "h2"],
        [2, "h3"],
      ],
    ],
    [
      "a long mixed stretch",
      "h T T h T T T h T h",
      [TOOL_GROUP_NAME, "text"],
      [
        [0, "h1"],
        [2, "h2"],
        [5, "h3"],
        [6, "h4"],
      ],
    ],
    ["two calls stay inline", "T T", ["read", "read", "text"]],
    ["one call and thinking stay inline", "T h", ["read", "reasoning", "text"]],
    ["thinking then one call stays inline", "h T", ["reasoning", "read", "text"]],
    ["thinking alone stays inline", "h", ["reasoning", "text"]],
  ])("folds calls and thinking together: %s", (_label, shape, expected, reasoning) => {
    let calls = 0;
    let thoughts = 0;
    const rows = shape
      .split(" ")
      .map((s) =>
        s === "T"
          ? toolStart(`t${++calls}`)
          : row(`th${++thoughts}`, "thinking", `h${thoughts}`, { messageStart: true }),
      );
    const parts = assistantParts([...rows, message("Done.", "m-close")]);
    expect(parts.map((p) => p.toolName ?? p.type)).toEqual(expected);
    if (reasoning) {
      expect(payload(parts[0]!).children).toHaveLength(calls);
      expect(payload(parts[0]!).reasoning).toEqual(reasoning.map(([before, text]) => ({ before, text })));
    }
  });

  // A reused tool_call_id gets seq-disambiguated completion rows; message ids must stay unique.
  it("keeps message ids unique when a tool_call_id is reused across turns", () => {
    const id = "toolu_reused";
    const done = (rowId: string) => row(rowId, "tool_complete", "result", { toolCallId: id });
    const messages = activityToThreadMessages(
      [
        user("first"),
        toolStart(id, { kind: "execute" }),
        done(`done-${id}`),
        user("second", "u2"),
        done(`done-${id}-6`),
        user("third", "u3"),
        done(`done-${id}-12`),
        message("limit", "m-final"),
      ],
      false,
    );
    const ids = messages.map((m) => m.id);
    expect(new Set(ids).size).toBe(ids.length);
  });
});

describe("subagents", () => {
  const task = (id = "task-1") =>
    toolStart(id, { name: "Task", kind: "think", args_preview: JSON.stringify({ description: "go" }) });

  // #5613: a background child running after its card's turn, with that card
  // outside the rows, must not become a row of whichever turn is streaming.
  it("drops a child whose card is outside the rows, with its result", () => {
    const done = row("done-ch-1", "tool_complete", "out", { toolCallId: "ch-1" });
    const cut = row("done-ch-0", "tool_complete", "out", { toolCallId: "ch-0" });
    const msgs = activityToThreadMessages([user(), cut, child("ch-1", "elsewhere"), done, message("Next.")], true);
    expect(msgs.filter((m) => m.role === "assistant").map((m) => m.content)).toEqual([
      [{ type: "text", text: "Next." }],
    ]);
  });

  describe("children after a mid-turn split", () => {
    const answered = row("e1", "elicitation_answered", "yes");
    const done = (id: string, extra: Partial<ActivityRow> = {}) =>
      row(`done-${id}`, "tool_complete", `out-${id}`, { toolCallId: id, ...extra });
    const assistants = (rows: ActivityRow[]) =>
      activityToThreadMessages([user(), ...rows], true).filter((m) => m.role === "assistant");

    it("keeps async children out of every later message", () => {
      const msgs = assistants([
        task(),
        done("task-1", { asyncSubagent: true }),
        answered,
        message("Next.", "m2"),
        child("a", "task-1"),
        done("a"),
        child("b", "task-1"),
      ]);
      expect(msgs).toHaveLength(2);
      const parts = msgs[0]!.content as Part[];
      expect(names(parts)).toEqual([SUBAGENT_TASK_NAME]);
      expect(payload(parts[0]!)).toMatchObject({ async: true, children: [], parent: { toolCallId: "task-1" } });
      expect(msgs[1]!.content).toEqual([{ type: "text", text: "Next." }]);
    });

    it("folds sync children into the parent card in the earlier message", () => {
      const msgs = assistants([task(), answered, child("a", "task-1"), done("a"), done("task-1")]);
      expect(msgs).toHaveLength(1);
      const p = payload((msgs[0]!.content as Part[])[0]!);
      expect(p.parent).toMatchObject({ toolCallId: "task-1", result: { content: "out-task-1" } });
      expect(p.children).toMatchObject([{ toolCallId: "a", result: { content: "out-a" } }]);
    });
  });

  it("replaces a background completion in place through the transcript and tool result", () => {
    const complete: TranscriptRow = {
      id: "done-task-1",
      group_id: "tool-task-1",
      kind: "tool_complete",
      at: AT,
      text: "first report",
      tool_call_id: "task-1",
      subagent_report_id: "first-completion",
    };
    let state = { ...emptyAcpState(), activity: [task(), transcriptRowToActivity(complete, "s")] };
    const resumed: TranscriptRow = {
      ...complete,
      text: "second report",
      at: "2026-05-12T00:04:00.123456Z",
      subagent_report_id: "second-completion",
    };
    const patch = transcriptDeltaAction({ Patch: { id: complete.id, row: resumed } }, "s");
    expect(patch).not.toBeNull();
    state = reducer(state, patch!);
    expect(state.activity.filter((r) => r.kind === "tool_complete")).toEqual([
      expect.objectContaining({ text: "second report", subagentReportId: "second-completion", at: resumed.at }),
    ]);
    const [part] = toolParts(state.activity);
    expect(part!.result).toMatchObject({
      content: "second report",
      endedAt: resumed.at,
      subagentReportId: "second-completion",
    });
  });

  it("carries completion identity through ordinary and grouped child results", () => {
    const done = (id: string) =>
      row(`done-${id}`, "tool_complete", "report", {
        toolCallId: id,
        subagentReportId: `completion-${id}`,
      });
    const [top] = toolParts([toolStart("t1"), done("t1")]);
    expect(top!.result).toMatchObject({ subagentReportId: "completion-t1" });
    const [group] = toolParts([toolStart("a"), toolStart("b"), toolStart("c"), done("b")]);
    expect(payload(group!).children[1].result).toMatchObject({ subagentReportId: "completion-b" });
    const [sub] = toolParts([task(), child("ch-1", "task-1"), done("ch-1")]);
    expect(payload(sub!).children[0].result).toMatchObject({ subagentReportId: "completion-ch-1" });
  });

  it("threads stopped onto top-level results and through subagent payloads", () => {
    const stopped = (id: string) => row(`stopped-${id}-9`, "tool_stopped", "", { toolCallId: id });
    const [top] = toolParts([toolStart("t1"), stopped("t1")]);
    expect(top!.result?.stopped).toBe(true);
    expect(top!.isError).toBeFalsy();
    const [sub] = toolParts([task(), child("ch-1", "task-1"), stopped("ch-1")]);
    expect(payload(sub!).children[0].result.stopped).toBe(true);
  });

  // The server transcript drops raw_name; the client keeps the wire name from the first
  // Append across the retitling Patch, so drive the reducer's delta path.
  describe("off-protocol subagent tools", () => {
    const apply = (state: AcpState, delta: Parameters<typeof transcriptDeltaAction>[0]) => {
      const action = transcriptDeltaAction(delta, "s");
      return action ? reducer(state, action) : state;
    };
    const start = (id: string, name: string, kind: string, args = "{}"): TranscriptRow => ({
      id: `start-${id}`,
      group_id: `tool-${id}`,
      kind: "tool_start",
      at: AT,
      text: name,
      tool_call_id: id,
      tool: { id, name, kind, args_preview: args, started_at: AT },
    });
    function taskRows(state = emptyAcpState()) {
      state = apply(state, { Append: start("t1", "task", "think") });
      const retitled = start(
        "t1",
        "Trace resets",
        "think",
        JSON.stringify({ description: "Trace resets", prompt: "Research" }),
      );
      state = apply(state, { Patch: { id: "start-t1", row: retitled } });
      const done: TranscriptRow = {
        id: "done-t1",
        group_id: "tool-t1",
        kind: "tool_complete",
        at: AT,
        text: "<task><task_result>ok</task_result></task>",
        tool_call_id: "t1",
      };
      return apply(state, { Append: done });
    }
    const partsFor = (state: AcpState, toolKey: string) =>
      activityToThreadMessages(
        [...state.activity, message("Done.", "m-close")],
        false,
        false,
        true,
        profileFor(toolKey),
      )
        .flatMap((m) => m.content as Part[])
        .filter((p) => p.type === "tool-call");

    it("stays its own card beside a run that folds", () => {
      let state = emptyAcpState();
      for (const id of ["b1", "b2", "b3"]) state = apply(state, { Append: start(id, "bash", "execute") });
      expect(names(partsFor(taskRows(state), "opencode"))).toEqual([TOOL_GROUP_NAME, SUBAGENT_TASK_NAME]);
    });
  });
});

describe("user and callout rows", () => {
  it.each([
    ["user_diff_comments", "diffComments", { intro: "Take a look:", comments: [{ id: "c-1" }] }],
    ["elicitation_answered", "elicitationAnswers", [{ question: "Proceed?", answer: "Yes" }]],
  ] as const)("renders %s as a user message with its payload on metadata, or none", (kind, key, value) => {
    const [withPayload] = activityToThreadMessages([row("r1", kind, "body text", { [key]: value })], false);
    expect(withPayload!.role).toBe("user");
    expect(withPayload!.content).toEqual([{ type: "text", text: "body text" }]);
    expect((withPayload!.metadata as { custom: Record<string, unknown> }).custom[key]).toEqual(value);
    const [without] = activityToThreadMessages([row("r2", kind, "plain")], false);
    expect(without!.metadata).toBeUndefined();
  });

  it("renders a summary as a quoted callout", () => {
    const parts = assistantParts([row("sum-1", "summary", "- fixed the login bug\n- next: wire the UI")]);
    expect(parts[0]!.text).toBe(
      "> 📝 **Summary of conversation so far**\n>\n> - fixed the login bug\n> - next: wire the UI",
    );
  });

  it("keeps an advisory in the timeline after its banner is dismissed", () => {
    const advisory: TranscriptRow = {
      id: "notice-7",
      group_id: "g-7",
      kind: "advisory",
      at: AT,
      text: "warning: Model fallback: Switched to Sonnet.",
    };
    const action = transcriptDeltaAction({ Append: advisory }, "s");
    let state = reducer(emptyAcpState(), action!);
    state = reducer(state, { kind: "dismiss_session_notice", id: "notice-7" });
    expect(assistantParts(state.activity)[0]!.text).toBe(
      "> ℹ️ **Notice**; warning: Model fallback: Switched to Sonnet.",
    );
  });
});
