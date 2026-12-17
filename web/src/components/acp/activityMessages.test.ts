import { describe, expect, it } from "vitest";

import { reducer, transcriptDeltaAction } from "../../hooks/useAcpSession";
import {
  emptyAcpState,
  type AcpState,
  type ActivityRow,
  type ToolCall,
  type ToolOutputBlock,
  type TranscriptRow,
  transcriptRowToActivity,
} from "../../lib/acpTypes";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import { classifyMcp } from "../../lib/mcpClassify";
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
/** A busy agent's trailing run may still grow, so it stays flat. */
const openToolParts = (rows: ActivityRow[], ...opts: [boolean?, boolean?]) =>
  activityToThreadMessages([user(), ...rows], true, ...opts)
    .filter((m) => m.role === "assistant")
    .flatMap((m) => m.content as Part[])
    .filter((p) => p.type === "tool-call");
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

  it("carries the server's message_start onto the activity row", () => {
    const wire: TranscriptRow = {
      id: "msg-2",
      group_id: "g2",
      kind: "message",
      at: AT,
      text: "x",
      message_start: true,
    };
    expect(transcriptRowToActivity(wire, "s").messageStart).toBe(true);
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

describe("clearFoldGeneration", () => {
  const TURNS = [user("q1"), message("a1"), user("q2", "u2"), message("a2", "m2")];
  const cleared = [...TURNS, row("c1", "session_cleared", "cleared")];
  it.each([
    ["no clear", TURNS, false, "none"],
    ["turn appended", [...TURNS, message("a3", "m3")], false, "none"],
    ["cleared shown", cleared, true, "all"],
    ["folded", cleared, false, "c1"],
    ["folded twice", [...cleared, row("c2", "session_cleared", "again")], false, "c2"],
  ])("%s", (_label, rows, showCleared, expected) => {
    expect(clearFoldGeneration(rows, showCleared)).toBe(expected);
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

  it.each<[string, ActivityRow[]]>([
    ["generic", readRun("t", 12)],
    ["todo", todoRun("td", 3)],
  ])(
    "keeps a still-growing trailing %s run flat until later content or the end of the turn closes it",
    (_label, run) => {
      expect(openToolParts(run)).toHaveLength(run.length);
      expect(names(openToolParts(run)).every((n) => n !== TOOL_GROUP_NAME && n !== TODO_GROUP_NAME)).toBe(true);
      expect(toolParts(run).length).toBeLessThan(run.length);
      const finished = assistantParts(run).filter((p) => p.type === "tool-call");
      expect(finished.length).toBeLessThan(run.length);
    },
  );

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

  it("uses the generic group for todo-shaped runs when todos are disabled", () => {
    expect(names(toolParts(todoRun("td", 3), false, false))).toEqual([TOOL_GROUP_NAME]);
  });

  it("preserves snapshot order in the todo payload", () => {
    const [group] = toolParts([
      todo("td1", undefined, "TodoWrite"),
      todo("td2", undefined, "TodoWrite"),
      todo("td3", [], "TodoWrite"),
    ]);
    expect(payload(group!).children.map((c: Part) => c.toolCallId)).toEqual(["td1", "td2", "td3"]);
  });

  // Anchored on the first child so a growing run keeps its card and expand state.
  it.each([
    [readRun("t", 3), readRun("t", 4), "group-t1"],
    [todoRun("td", 3), todoRun("td", 4), "todogroup-td1"],
  ])("keeps the group id stable as the run grows (%#)", (three, four, id) => {
    expect(toolParts(three)[0]!.toolCallId).toBe(id);
    expect(toolParts(four)[0]!.toolCallId).toBe(id);
  });

  it.each([10, 11, 15, 25, 50])("folds a run of %i calls into one group", (n) => {
    const parts = toolParts(readRun("t", n));
    expect(parts.map((p) => p.toolCallId)).toEqual(["group-t1"]);
    expect(payload(parts[0]!).children).toHaveLength(n);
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

  // Todo snapshots fold only between thoughts, so each thought keeps its place relative to the updates.
  it.each<[string, string, string[]]>([
    ["thoughts between single updates", "d h d h d", ["think", "reasoning", "think", "reasoning", "think", "text"]],
    ["a fold on each side of a thought", "d d d h d d d", [TODO_GROUP_NAME, "reasoning", TODO_GROUP_NAME, "text"]],
    ["a thought before a fold", "h d d d", ["reasoning", TODO_GROUP_NAME, "text"]],
    ["a thought after a fold", "d d d h", [TODO_GROUP_NAME, "reasoning", "text"]],
    ["a short run beside a fold", "d h d d d", ["think", "reasoning", TODO_GROUP_NAME, "text"]],
  ])("keeps thinking in order among todo updates: %s", (_label, shape, expected) => {
    let updates = 0;
    let thoughts = 0;
    const rows = shape
      .split(" ")
      .map((s) => (s === "d" ? todo(`td${++updates}`) : row(`th${++thoughts}`, "thinking", `h${thoughts}`)));
    const parts = assistantParts([...rows, message("Done.", "m-close")]);
    expect(parts.map((p) => p.toolName ?? p.type)).toEqual(expected);
  });

  // A todo update or sub-agent card stays inline and splits the stretch; each side folds on its own.
  it.each<[string, string, string[]]>([
    ["thinking around a todo update", "T T T T h d h T T T T", [TOOL_GROUP_NAME, "think", TOOL_GROUP_NAME, "text"]],
    [
      "two todo updates among long runs",
      "T T T T h T T T T h d h T T T T",
      [TOOL_GROUP_NAME, "think", TOOL_GROUP_NAME, "text"],
    ],
    ["a sub-agent card", "T T T T h s h T T T T", [TOOL_GROUP_NAME, SUBAGENT_TASK_NAME, TOOL_GROUP_NAME, "text"]],
    ["a side too short to fold", "T d T T T", ["read", "think", TOOL_GROUP_NAME, "text"]],
    ["a todo update at the edge", "d T T T", ["think", TOOL_GROUP_NAME, "text"]],
  ])("folds each side of a todo update or sub-agent card: %s", (_label, shape, expected) => {
    let n = 0;
    const rows = shape.split(" ").flatMap((s) => {
      const id = `x${++n}`;
      if (s === "T") return [toolStart(id)];
      if (s === "d") return [todo(id)];
      if (s === "s")
        return [
          toolStart(id, { name: "Task", kind: "think", args_preview: JSON.stringify({ description: "go" }) }),
          child(`${id}-c`, id),
        ];
      return [row(id, "thinking", `h${n}`, { messageStart: true })];
    });
    const parts = assistantParts([...rows, message("Done.", "m-close")]);
    expect(parts.map((p) => p.toolName ?? p.type)).toEqual(expected);
  });

  it("anchors the group id on the first call, however much thinking leads", () => {
    const parts = assistantParts([
      row("th1", "thinking", "a"),
      ...readRun("t", 3),
      row("th2", "thinking", "b"),
      message("Done.", "m-close"),
    ]).filter((p) => p.type === "tool-call");
    expect(parts.map((p) => p.toolCallId)).toEqual(["group-t1"]);
  });

  it("keeps thinking in place while the run is still open", () => {
    const parts = activityToThreadMessages(
      [user(), toolStart("t1"), row("th1", "thinking", "Hmm."), toolStart("t2"), toolStart("t3")],
      true,
    )
      .filter((m) => m.role === "assistant")
      .flatMap((m) => m.content as Part[]);
    expect(parts.map((p) => p.toolName ?? p.type)).toEqual(["read", "reasoning", "read", "read"]);
  });

  it("gives text-split runs distinct ids", () => {
    const parts = toolParts([...readRun("a", 3), message("Found it."), ...readRun("b", 3)]);
    expect(parts.map((p) => p.toolCallId)).toEqual(["group-a1", "group-b1"]);
  });

  it("does not group across user prompts", () => {
    const messages = activityToThreadMessages(
      [user("first"), ...readRun("t", 2), user("second", "u2"), toolStart("t3")],
      false,
    );
    const assistants = messages.filter((m) => m.role === "assistant");
    expect(assistants).toHaveLength(2);
    expect(assistants.flatMap((m) => names(m.content as Part[]))).not.toContain(TOOL_GROUP_NAME);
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

  it("collapses a parent Task and its children into one part, not a generic group", () => {
    const parts = toolParts([task(), child("a", "task-1"), child("b", "task-1"), child("c", "task-1")]);
    expect(names(parts)).toEqual([SUBAGENT_TASK_NAME]);
    const p = payload(parts[0]!);
    expect(p.parent.toolCallId).toBe("task-1");
    expect(p.children.map((c: Part) => c.toolCallId)).toEqual(["a", "b", "c"]);
  });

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

    it("does not split streamed text around a child call", () => {
      const msgs = assistants([
        task(),
        message("🐤 plugin-", "m2"),
        child("a", "task-1"),
        message("linear#4 reviewed", "m3"),
      ]);
      expect((msgs[0]!.content as Part[]).filter((p) => p.type === "text")).toEqual([
        { type: "text", text: "🐤 plugin-linear#4 reviewed" },
      ]);
    });
  });

  it("collapses a childless async launch with async set", () => {
    const done = row("done-task-1", "tool_complete", "Async agent launched\nagentId: secret", {
      toolCallId: "task-1",
      asyncSubagent: true,
    });
    const parts = toolParts([task(), done]);
    expect(names(parts)).toEqual([SUBAGENT_TASK_NAME]);
    expect(payload(parts[0]!)).toMatchObject({ async: true, children: [], parent: { toolCallId: "task-1" } });
  });

  it("threads stopped onto top-level results and through subagent payloads", () => {
    const stopped = (id: string) => row(`stopped-${id}-9`, "tool_stopped", "", { toolCallId: id });
    const [top] = toolParts([toolStart("t1"), stopped("t1")]);
    expect(top!.result?.stopped).toBe(true);
    expect(top!.isError).toBeFalsy();
    const [sub] = toolParts([task(), child("ch-1", "task-1"), stopped("ch-1")]);
    expect(payload(sub!).children[0].result.stopped).toBe(true);
  });

  it.each([
    ["_aoe_parent_tool_call_id", { parent_tool_call_id: "task-parent-1" }, "task-parent-1"],
    [
      "_aoe_memory_recall",
      { memory_recall: { mode: "synthesize" as const, synthesized_text: "remembered" } },
      { mode: "synthesize", synthesized_text: "remembered" },
    ],
    ["_aoe_prompt", { prompt: "the full prompt" }, "the full prompt"],
    [
      "_aoe_diffs",
      { diffs: [{ path: "/a.md", old_text: null, new_text: "x", created_at: AT }] },
      [{ path: "/a.md", old_text: null, new_text: "x", created_at: AT }],
    ],
  ])("smuggles %s through argsText", (key, over, expected) => {
    const parent = toolStart("task-parent-1");
    const [part] = toolParts(
      key === "_aoe_parent_tool_call_id" ? [parent, toolStart("x", over)] : [toolStart("x", over)],
    );
    const smuggled = key === "_aoe_parent_tool_call_id" ? payload(part!).children[0].argsText : part!.argsText;
    expect(JSON.parse(smuggled!)[key]).toEqual(expected);
  });

  it("keeps a number a double would round as its recorded digits", () => {
    const [part] = toolParts([toolStart("x", { args_preview: '{"id":9007199254740993,"n":1.50}' })]);
    expect(part!.argsText).toContain('"id":9007199254740993');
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

    it("normalizes a declared subagent tool into a childless, non-async part", () => {
      const [sub] = partsFor(taskRows(), "opencode");
      expect(sub!.toolName).toBe(SUBAGENT_TASK_NAME);
      const p = payload(sub!);
      expect(p.children).toEqual([]);
      expect(p.async).toBeUndefined();
      expect(p.parent.argsText).toContain("Trace resets");
      expect(p.parent.argsText).toContain("_aoe_raw_tool_name");
    });

    it("stays its own card beside a run that folds", () => {
      let state = emptyAcpState();
      for (const id of ["b1", "b2", "b3"]) state = apply(state, { Append: start(id, "bash", "execute") });
      expect(names(partsFor(taskRows(state), "opencode"))).toEqual([TOOL_GROUP_NAME, SUBAGENT_TASK_NAME]);
    });

    it("does not classify the tool for an agent that does not declare it", () => {
      expect(names(partsFor(taskRows(), "codex"))).not.toContain(SUBAGENT_TASK_NAME);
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

describe("tool output media", () => {
  const resultOf = (content: string, output: ToolOutputBlock[]) => {
    const [msg] = activityToThreadMessages(
      [user(), toolStart("t1"), row("done-t1", "tool_complete", content, { toolCallId: "t1", output })],
      false,
    ).filter((m) => m.role === "assistant");
    const part = (msg!.content as { type: string; result?: Record<string, unknown> }[]).find(
      (p) => p.type === "tool-call",
    );
    return part?.result;
  };

  it("carries a completion's media blocks onto the tool part's result, minus text that content repeats", () => {
    const media: ToolOutputBlock[] = [
      { kind: "image", mime_type: "image/png", data: "AAAA" },
      { kind: "resource_link", uri: "https://example.com/r", name: "Report" },
      // An embedded terminal has no text in `content`, so its placeholder is the only trace of it.
      { kind: "text", text: "[terminal t-1]" },
    ];
    const result = resultOf("Captured", [{ kind: "text", text: "Captured" }, ...media]);
    expect(result?.output).toEqual(media);
    expect(result?.content).toBe("Captured");
  });

  it.each<[string, ToolOutputBlock[]]>([
    ["no media", []],
    ["only text that content repeats", [{ kind: "text", text: "Captured" }]],
  ])("leaves the result without an output key for %s", (_name, output) => {
    expect(resultOf("Captured", output)).not.toHaveProperty("output");
  });
});

describe("question calls past the preview cap", () => {
  it("carries the leading question of a cut preview so the title is not read as an MCP call", () => {
    const full = JSON.stringify({ questions: [{ question: "Status: ready", options: ["x".repeat(64)] }] });
    const card = (args_preview: string, name = "Status: ready"): ToolCall => {
      const [part] = toolParts([toolStart("q1", { name, kind: "other", args_preview })]);
      return { id: "q1", name, kind: "other", args_preview: part!.argsText!, started_at: AT };
    };
    const claude = profileFor("claude");
    expect(classifyMcp(card(`${full.slice(0, 60)}…`), claude).isMcp).toBe(false);
    expect(classifyMcp(card(full), claude).isMcp).toBe(false);
    const nested = `{"metadata":{"question":"survey: ask"},"payload":"${"x".repeat(64)}…`;
    expect(classifyMcp(card(nested, "survey: ask"), claude).isMcp).toBe(true);
  });
});
