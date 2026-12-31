import { beforeEach, describe, expect, it } from "vitest";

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
  type ActivityMessageConverter,
  clearFoldGeneration,
  createActivityMessageConverter,
  SUBAGENT_TASK_NAME,
  TODO_GROUP_NAME,
  TOOL_GROUP_NAME,
} from "./activityMessages";

let convertActivityMessages: ActivityMessageConverter;
beforeEach(() => {
  convertActivityMessages = createActivityMessageConverter();
});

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
    const visible = JSON.stringify(convertActivityMessages(rows, false));
    expect(visible).toContain("New prefix");
    expect(visible).toContain("next answer");
    expect(visible).not.toContain("old history");
    expect(visible.match(/New prefix/g)).toHaveLength(1);
    if (cut) expect(JSON.stringify(convertActivityMessages(rows, false, true))).toContain("old history");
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
  const messages = convertActivityMessages([user(), ...rows], false, ...opts);
  return messages.filter((m) => m.role === "assistant").flatMap((m) => m.content as Part[]);
}
/** Trailing text closes the final run, whether or not the agent is busy. */
const toolParts = (rows: ActivityRow[], ...opts: [boolean?, boolean?]) =>
  assistantParts([...rows, message("Done.", "m-close")], ...opts).filter((p) => p.type === "tool-call");
const names = (parts: Part[]) => parts.map((p) => p.toolName);
const payload = (part: Part) => JSON.parse(part.argsText!);

describe("message reuse", () => {
  it("keeps finished messages while the tail grows, replaces rows, and reorders chunks", () => {
    const finished = [user(), message("Done."), user("next", "u2")];
    const first = message("a", "tail-1");
    const second = message("b", "tail-2");
    const third = message("c", "tail-3");
    const initial = convertActivityMessages([...finished, first], true);
    const grown = convertActivityMessages([...finished, first, second, third], true);
    const reordered = convertActivityMessages([...finished, first, third, second], true);
    const replaced = convertActivityMessages([...finished, { ...first, text: "new" }], true);
    for (const messages of [grown, reordered, replaced]) {
      messages.slice(0, 3).forEach((m, i) => expect(m).toBe(initial[i]));
      expect(messages[3]).not.toBe(initial[3]);
    }
    expect(initial[3]!.content).toEqual([{ type: "text", text: "a" }]);
    expect(grown[3]!.content).toEqual([{ type: "text", text: "abc" }]);
    expect(reordered[3]!.content).toEqual([{ type: "text", text: "acb" }]);
    expect(replaced[3]!.content).toEqual([{ type: "text", text: "new" }]);
  });

  it("reuses initial tools in a growing tail without mutating earlier results", () => {
    const rows = [user(), toolStart("a")];
    const initial = convertActivityMessages(rows, true);
    const grownRows = [...rows, toolStart("b")];
    const grown = convertActivityMessages(grownRows, true);
    const done = convertActivityMessages([...grownRows, row("done-a", "tool_complete", "out")], true);
    const initialPart = (initial[1]!.content as Part[])[0]!;
    expect((grown[1]!.content as Part[])[0]).toBe(initialPart);
    expect((done[1]!.content as Part[])[0]).not.toBe(initialPart);
    expect((done[1]!.content as Part[])[0]!.result).toMatchObject({ content: "out" });
    expect(initialPart.result).toBeUndefined();
    expect((done[1]!.content as Part[])[1]).toBe((grown[1]!.content as Part[])[1]);
    const patched = { ...rows[1]!, tool: { ...rows[1]!.tool!, name: "Retitled", args_preview: '{"path":"new"}' } };
    const updated = convertActivityMessages([rows[0]!, patched], true);
    expect(payload((updated[1]!.content as Part[])[0]!)).toMatchObject({ path: "new", _aoe_title: "Retitled" });
  });

  it("routes late children and completions back to the old message without changing its snapshots", () => {
    const rows = [user(), toolStart("parent", { raw_name: "task" }), user("next", "u2"), message("Next.")];
    const profile = profileFor("opencode");
    const build = (list: ActivityRow[]) => convertActivityMessages(list, true, false, true, profile);
    const initial = build(rows);
    const withChild = [...rows, child("child", "parent")];
    const started = build(withChild);
    const completedRows = [...withChild, row("done-child", "tool_complete", "child result")];
    const completed = build(completedRows);
    const launched = build([
      ...completedRows,
      row("done-parent", "tool_complete", "launched", { asyncSubagent: true }),
    ]);
    const taskPayload = (messages: typeof initial) => payload((messages[1]!.content as Part[])[0]!);
    expect(taskPayload(initial).children).toEqual([]);
    expect(taskPayload(started).children).toMatchObject([{ toolCallId: "child" }]);
    expect(taskPayload(started).children[0].result).toBeUndefined();
    expect(taskPayload(completed).children[0].result).toMatchObject({ content: "child result" });
    expect(taskPayload(launched)).toMatchObject({
      async: true,
      children: [],
      parent: { result: { content: "launched" } },
    });
    for (const next of [started, completed, launched]) {
      expect(next[1]).not.toBe(initial[1]);
      expect(next[3]).toBe(initial[3]);
    }
    expect(completed[1]).not.toBe(started[1]);
    expect(launched[1]).not.toBe(completed[1]);
    expect(build(completedRows)[1]!.content).toEqual(completed[1]!.content);
    expect(taskPayload(initial).children).toEqual([]);
  });

  it.each([
    ["profile", [toolStart("task", { kind: "think", raw_name: "task" })], ["think"], [SUBAGENT_TASK_NAME]],
    ["todos", [todo("a"), todo("b"), todo("c")], [TODO_GROUP_NAME], [TOOL_GROUP_NAME]],
    ["busy", [toolStart("a"), toolStart("b"), toolStart("c")], [TOOL_GROUP_NAME], ["read", "read", "read"]],
  ] as const)("invalidates grouping for %s but keeps the user message", (option, calls, expectedBefore, expected) => {
    const rows = [user(), ...calls];
    const original = convertActivityMessages(rows, false);
    const busy = option === "busy";
    const todosEnabled = option !== "todos";
    const profile = profileFor(option === "profile" ? "opencode" : null);
    const changed = convertActivityMessages(rows, busy, false, todosEnabled, profile);
    expect(names(original[1]!.content as Part[])).toEqual(expectedBefore);
    expect(names(changed[1]!.content as Part[])).toEqual(expected);
    expect(changed[0]).toBe(original[0]);
    expect(changed[1]).not.toBe(original[1]);
    expect(changed[1]!.status?.type).toBe(busy ? "running" : undefined);
    expect(convertActivityMessages(rows, busy, false, todosEnabled, profile)[1]).toBe(changed[1]);
    expect(convertActivityMessages(rows, false)[1]!.content).toEqual(original[1]!.content);
  });

  it.each(["user_prompt", "user_diff_comments", "elicitation_answered", "advisory", "compaction_summary"] as const)(
    "reuses a single-row %s, including its running wrapper",
    (kind) => {
      const rows = [row("single", kind, "body")];
      const initial = convertActivityMessages(rows, false);
      const busy = convertActivityMessages(rows, true);
      expect(convertActivityMessages(rows, true)[0]).toBe(busy[0]);
      expect(convertActivityMessages(rows, false)[0]).toBe(initial[0]);
      expect(initial[0]!.status?.type).toBeUndefined();
      expect(busy[0]!.status?.type).toBe(initial[0]!.role === "assistant" ? "running" : undefined);
    },
  );

  it("keeps independent views' message identity across alternating windows and grouping options", () => {
    const firstView = createActivityMessageConverter();
    const secondView = createActivityMessageConverter();
    const rows = [todo("a"), todo("b"), todo("c"), message("Done.")];
    const window = rows.slice(0, 3);
    const first = firstView(rows, false);
    const second = secondView(window, false, false, false);
    expect(names(first[0]!.content as Part[])).toEqual([TODO_GROUP_NAME, undefined]);
    expect(names(second[0]!.content as Part[])).toEqual([TOOL_GROUP_NAME]);
    for (let i = 0; i < 3; i++) {
      expect(firstView(rows, false)[0]).toBe(first[0]);
      expect(secondView(window, false, false, false)[0]).toBe(second[0]);
    }
  });

  it("rebuilds overlapping assistant windows as earlier chunks load without changing prior snapshots", () => {
    const history = Array.from({ length: 5 }, (_, i) => message(`${i}`, `chunk-${i}`));
    const recent = [user("next", "u2"), message("New.", "new")];
    const stable = convertActivityMessages(recent, false);
    const snapshots = [];
    for (let start = history.length - 1; start >= 0; start--) {
      const rows = [...history.slice(start), ...recent];
      const messages = convertActivityMessages(rows, false);
      expect(messages[0]!.id).toBe(`assistant-chunk-${start}`);
      expect(messages[0]!.content).toEqual([
        {
          type: "text",
          text: history
            .slice(start)
            .map((r) => r.text)
            .join(""),
        },
      ]);
      expect(messages[1]).toBe(stable[0]);
      expect(messages[2]).toBe(stable[1]);
      expect(convertActivityMessages(rows, false)[0]).toBe(messages[0]);
      snapshots.push(messages[0]!);
    }
    expect(snapshots.map((m) => (m.content as Part[])[0]!.text)).toEqual(["4", "34", "234", "1234", "01234"]);
    expect(convertActivityMessages([], false)).toEqual([]);
    expect(convertActivityMessages(recent, false)[1]!.content).toEqual(stable[1]!.content);
  });

  it("keeps the clear fold stable as history grows and preserves imported dates when unfolded", () => {
    const recent = [row("clear", "session_cleared", "Conversation cleared"), user(), message("New.")];
    const before = convertActivityMessages(recent, false);
    const history = [
      { ...user("old", "old-user"), imported: true },
      row("old-reply", "message", "Old.", { imported: true }),
      ...recent,
    ];
    const folded = convertActivityMessages(history, false);
    folded.forEach((m, i) => expect(m).toBe(before[i]));
    const unfolded = convertActivityMessages(history, false, true);
    expect(unfolded.slice(0, 2).map((m) => Number.isFinite(m.createdAt?.getTime()))).toEqual([false, false]);
    unfolded.slice(2).forEach((m, i) => expect(m).toBe(before[i]));
    expect(convertActivityMessages(history.slice(1), false, true)[0]!.content).toEqual(unfolded[1]!.content);
  });
});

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
      convertActivityMessages(rows, false, undefined, undefined, undefined, split).filter((m) => m.role === "assistant")
        .length;
    expect([replies(false), replies(true)]).toEqual([1, 2]);
  });

  it("gives imported history no send time", () => {
    const imported = { imported: true };
    const rows = [{ ...user(), ...imported }, row("m1", "message", "Old reply.", imported), message("New.", "m2")];
    const dated = (list: ActivityRow[]) =>
      convertActivityMessages(list, false).map((m) => Number.isFinite(m.createdAt?.getTime()));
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
    const messages = convertActivityMessages(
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
    const messages = convertActivityMessages(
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
    const msgs = convertActivityMessages([user(), cut, child("ch-1", "elsewhere"), done, message("Next.")], true);
    expect(msgs.filter((m) => m.role === "assistant").map((m) => m.content)).toEqual([
      [{ type: "text", text: "Next." }],
    ]);
  });

  describe("children after a mid-turn split", () => {
    const answered = row("e1", "elicitation_answered", "yes");
    const done = (id: string, extra: Partial<ActivityRow> = {}) =>
      row(`done-${id}`, "tool_complete", `out-${id}`, { toolCallId: id, ...extra });
    const assistants = (rows: ActivityRow[]) =>
      convertActivityMessages([user(), ...rows], true).filter((m) => m.role === "assistant");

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
      convertActivityMessages([...state.activity, message("Done.", "m-close")], false, false, true, profileFor(toolKey))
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
    const [withPayload] = convertActivityMessages([row("r1", kind, "body text", { [key]: value })], false);
    expect(withPayload!.role).toBe("user");
    expect(withPayload!.content).toEqual([{ type: "text", text: "body text" }]);
    expect((withPayload!.metadata as { custom: Record<string, unknown> }).custom[key]).toEqual(value);
    const [without] = convertActivityMessages([row("r2", kind, "plain")], false);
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
