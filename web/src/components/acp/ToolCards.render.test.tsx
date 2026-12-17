// @vitest-environment jsdom
// Shiki is mocked so HighlightedBlock renders a plain <pre> synchronously.

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: vi.fn((): string | undefined => undefined),
  highlightSnippet: vi.fn().mockResolvedValue(null),
  getSnippetHighlighter: vi.fn().mockResolvedValue(null),
  langHintForPath: () => "",
}));

const { shikiThemeRef } = vi.hoisted(() => ({
  shikiThemeRef: { current: { theme: "dark-plus", appearance: "dark" } },
}));
vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => shikiThemeRef.current,
}));

vi.mock("../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

const { skillIndexRef } = vi.hoisted(() => ({
  skillIndexRef: { current: { labelsByKey: new Map<string, Set<string>>() } as SkillIndex },
}));
vi.mock("../../hooks/useSkillIndex", () => ({
  useSkillIndex: () => skillIndexRef.current,
}));

import {
  applyReducedState,
  emptyAcpState,
  type ActivityRow,
  type BackgroundAgent,
  type BackgroundTask,
  type SubagentRecord,
  type ToolCall,
  type ToolOutputBlock,
} from "../../lib/acpTypes";
import { writeClipboard } from "../../lib/clipboard";
import { ToolOutputBlock as PayloadOutput } from "./ToolPayload";
import { highlightSnippet, peekHighlight } from "../../lib/snippetHighlighter";
import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import type { FileRef, FileRefSession } from "../../lib/fileRef";
import { buildSkillIndex, type SkillIndex } from "../../lib/skillProvenance";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { BackgroundAgentsContext } from "./backgroundAgentsContext";
import { AsyncSubagentCard, extractTaskResult, SubagentCard, ToolGroupCard } from "./GroupToolCards";
import { TodoGroupCard } from "./TodoCards";
import { formatDurationMs, formatDurationSeconds } from "./ToolCardChrome";
import { ToolCard } from "./ToolCards";
import { fixtures, makeCompletion, makeError, makeStopped, makeToolCall } from "./__fixtures__/toolCalls";
import { renderWithLateResolution } from "../../__tests__/lateResolution";

afterEach(() => {
  cleanup();
  skillIndexRef.current = { labelsByKey: new Map() };
});

interface RenderOpts {
  toolKey?: string | null;
  session?: FileRefSession | null;
  onOpenFileRef?: (ref: FileRef) => void;
  nested?: boolean;
}

function wrap(node: React.ReactNode, { toolKey = null, session = null, onOpenFileRef }: RenderOpts = {}) {
  return (
    <AcpFileRefContext.Provider value={{ fileRefSession: session, onOpenFileRef }}>
      <AgentProfileProvider profile={profileFor(toolKey)}>{node}</AgentProfileProvider>
    </AcpFileRefContext.Provider>
  );
}

function renderCard(tool: ToolCall, result?: ActivityRow, opts: RenderOpts = {}) {
  const rendered = render(wrap(<ToolCard tool={tool} result={result} nested={opts.nested} />, opts));
  const text = () => rendered.container.textContent ?? "";
  const toggle = () => fireEvent.click(rendered.container.querySelector("button")!);
  return { ...rendered, text, toggle };
}

const args = (a: Record<string, unknown>) => JSON.stringify(a);
const MEMORY_DIR = "/home/u/.claude/projects/proj/memory";

describe("ToolCard headers", () => {
  it.each<[string, ToolCall, ActivityRow | undefined, RenderOpts, string[], string[]]>([
    ["bash", fixtures.bash, makeCompletion({ text: "a\nb" }), {}, ["bash", "ls -la", "done"], []],
    [
      "read with range",
      makeToolCall({ kind: "read", args_preview: args({ path: "src/main.ts", offset: 1, limit: 10 }) }),
      undefined,
      {},
      ["read", "src/main.ts", "L1–10", "running"],
      [],
    ],
    [
      "read with non-default offset",
      makeToolCall({ kind: "read", args_preview: args({ path: "src/main.ts", offset: 2, limit: 2 }) }),
      undefined,
      {},
      ["read", "src/main.ts", "L2–3", "running"],
      [],
    ],
    [
      "read with one-line range",
      makeToolCall({ kind: "read", args_preview: args({ path: "src/main.ts", offset: 5, limit: 1 }) }),
      undefined,
      {},
      ["read", "src/main.ts", "L5–5", "running"],
      [],
    ],
    ["edit", fixtures.edit, undefined, {}, ["edit", "/tmp/main.rs"], []],
    ["write", fixtures.write, undefined, {}, ["write", "/tmp/new.rs"], []],
    ["codex structured diff", fixtures.codexEdit, undefined, {}, ["edit", "src/codex.rs"], ["(unknown file)"]],
    ["delete", fixtures.del, undefined, {}, ["delete", "/tmp/gone.rs"], []],
    [
      "search",
      makeToolCall({ kind: "search", args_preview: args({ query: "TODO", path: "src" }) }),
      makeCompletion({ text: "hit1\nhit2\nhit3" }),
      {},
      ["search", "TODO", "in src", "3 matches"],
      [],
    ],
    ["fetch", fixtures.fetch, undefined, {}, ["fetch", "example.com"], []],
    ["think", makeToolCall({ kind: "think", name: "Reasoning" }), undefined, {}, ["Reasoning"], ["running"]],
    [
      "generic",
      makeToolCall({ kind: "weird", name: "DoThing" }),
      makeCompletion({ text: "out" }),
      {},
      ["weird", "DoThing"],
      [],
    ],
    // A failed think's error is its whole content, so it routes to the generic card.
    [
      "failed think",
      makeToolCall({ kind: "think", name: "task" }),
      makeError({ text: "AI_NoSuchToolError: unavailable tool 'task'. Available tools: Read, Write, Bash." }),
      {},
      ["failed", "unavailable tool 'task'", "Available tools: Read, Write, Bash."],
      [],
    ],
    ["stopped", fixtures.bash, makeStopped(), {}, ["stopped"], ["running", "failed", "done"]],
    [
      "stopped duration is frozen",
      makeToolCall({ kind: "execute", started_at: "2026-05-21T00:00:00Z" }),
      makeStopped({ at: "2026-05-21T00:00:01Z" }),
      {},
      ["1.0s"],
      [],
    ],
    [
      "completed duration",
      makeToolCall({ kind: "execute", started_at: "2026-01-01T00:00:00.000Z" }),
      makeCompletion({ at: "2026-01-01T00:00:02.500Z" }),
      {},
      ["2.5s"],
      [],
    ],
    ["mcp", fixtures.mcp, undefined, { toolKey: "claude" }, ["MCP", "Slack", "Send message"], []],
    [
      "memory file",
      makeToolCall({ kind: "read", args_preview: args({ path: `${MEMORY_DIR}/feedback_x.md` }) }),
      makeCompletion({ text: "body" }),
      { toolKey: "claude" },
      ["Memory", "recalled", "feedback_x.md"],
      [],
    ],
    [
      "memory index",
      makeToolCall({ kind: "read", args_preview: args({ path: `${MEMORY_DIR}/MEMORY.md` }) }),
      makeCompletion({ text: "index body" }),
      { toolKey: "claude" },
      ["Memory index", "read index"],
      [],
    ],
    ["memory recall", fixtures.memoryRecallList, undefined, {}, ["Memory recall", "Recalled", "2 memories"], []],
    ["memory synthesize", fixtures.memoryRecallSynthesize, undefined, {}, ["Memory recall", "Synthesised memory"], []],
    [
      "subagent child",
      makeToolCall({ kind: "read", args_preview: args({ path: "child.ts", _aoe_parent_tool_call_id: "p" }) }),
      undefined,
      { nested: true },
      ["child.ts"],
      ["subagent"],
    ],
    ["claude todos", fixtures.todoWrite, undefined, { toolKey: "claude" }, ["todos", "Step one", "Step three"], []],
    // An empty todos array is a real clear, not a bare think card.
    [
      "claude todos clear",
      makeToolCall({ name: "TodoWrite", kind: "think", args_preview: args({ todos: [] }) }),
      makeCompletion(),
      { toolKey: "claude" },
      ["todos", "todos cleared"],
      [],
    ],
    [
      "opencode todos",
      makeToolCall({
        name: "5 todos",
        args_preview: args({
          todos: [
            { content: "Check ACP schema", status: "completed" },
            { content: "Render OpenCode todos", status: "in_progress" },
          ],
        }),
      }),
      undefined,
      { toolKey: "opencode" },
      ["todos", "2 items", "Check ACP schema", "Render OpenCode todos"],
      [],
    ],
    ["claude skill", fixtures.skill, undefined, { toolKey: "claude" }, ["skill", "investigate"], []],
    ["wakeup", fixtures.scheduleWakeup, undefined, { toolKey: "claude" }, ["checking deploy", "in 5m"], []],
    [
      "wakeup with humanised delay",
      makeToolCall({
        name: "ScheduleWakeup",
        args_preview: args({ delaySeconds: 194, reason: "check CI", prompt: "x" }),
      }),
      makeCompletion(),
      { toolKey: "claude" },
      ["scheduled wakeup", "in 3m 14s", "check CI"],
      [],
    ],
    [
      "cron create",
      makeToolCall({ name: "CronCreate", args_preview: args({ _aoe_title: "CronCreate", schedule: "0 9 * * *" }) }),
      makeCompletion(),
      { toolKey: "claude" },
      ["cron schedule created", "0 9 * * *"],
      [],
    ],
    [
      "cron list",
      makeToolCall({ name: "CronList" }),
      makeCompletion({ text: "schedule A" }),
      { toolKey: "claude" },
      ["cron schedules", "list active schedules"],
      [],
    ],
    [
      "cron delete",
      makeToolCall({ name: "CronDelete", args_preview: args({ id: "job-7" }) }),
      makeCompletion(),
      { toolKey: "claude" },
      ["cron schedule deleted", "job-7"],
      [],
    ],
    ["tool search", fixtures.toolSearch, undefined, { toolKey: "claude" }, ["tool search", "select:Read,Edit"], []],
    [
      "monitor",
      fixtures.monitor,
      undefined,
      { toolKey: "claude" },
      ["monitor", "errors in deploy.log", "persistent"],
      [],
    ],
    ["task stop", fixtures.taskStop, undefined, { toolKey: "claude" }, ["task stop", "task-abc123"], []],
    [
      "send message",
      fixtures.sendMessage,
      undefined,
      { toolKey: "claude" },
      ["send message", "ace246fde7e3ac073", "Fix graph diff bug"],
      ["Follow-up fix details"],
    ],
    ["empty tool search", makeToolCall({ name: "ToolSearch" }), undefined, { toolKey: "claude" }, ["search tools"], []],
    ["empty monitor", makeToolCall({ name: "Monitor" }), undefined, { toolKey: "claude" }, ["background watch"], []],
    ["empty task stop", makeToolCall({ name: "TaskStop" }), undefined, { toolKey: "claude" }, ["stop task"], []],
    [
      "empty send message",
      makeToolCall({ name: "SendMessage" }),
      undefined,
      { toolKey: "claude" },
      ["send message", "agent"],
      [],
    ],
    [
      "send message error",
      fixtures.sendMessage,
      makeError({ text: "agent not found" }),
      { toolKey: "claude" },
      ["send message", "tool failed", "agent not found"],
      [],
    ],
    // Harness names are Claude-only; a coincidental Monitor elsewhere is generic.
    ["codex Monitor", fixtures.monitor, undefined, { toolKey: "codex" }, ["Monitor"], ["errors in deploy.log"]],
    [
      "codex SendMessage",
      fixtures.sendMessage,
      undefined,
      { toolKey: "codex" },
      ["SendMessage"],
      ["Fix graph diff bug"],
    ],
  ])("%s", (_label, tool, result, opts, contains, excludes) => {
    const { text } = renderCard(tool, result, opts);
    for (const s of contains) expect(text()).toContain(s);
    for (const s of excludes) expect(text()).not.toContain(s);
  });

  it("renders the resolved skill's provenance badge", () => {
    skillIndexRef.current = buildSkillIndex({
      roots: [
        { id: "claude-user", label: "Claude", relativePath: ".claude/skills", consumers: ["claude"], legacy: false },
      ],
      skills: [
        {
          directory: "investigate",
          name: "investigate",
          description: "",
          provenance: { kind: "external", root: "claude-user" },
          provenanceLabel: "external:claude-user",
          writable: false,
        },
      ],
    });
    expect(renderCard(fixtures.skill, makeCompletion({ text: "ran" }), { toolKey: "claude" }).text()).toContain(
      "Claude",
    );
  });
});

describe("ToolCard expanded bodies", () => {
  it.each<[string, ToolCall, ActivityRow | undefined, RenderOpts, string[], string[]]>([
    ["bash output", fixtures.bash, makeCompletion({ text: "hello world\n" }), {}, ["hello world"], []],
    [
      "monitor timeout chip and body",
      makeToolCall({
        name: "Monitor",
        args_preview: args({ description: "watch", command: "npm run build", timeout_ms: 90000 }),
      }),
      makeCompletion({ text: "build ok" }),
      { toolKey: "claude" },
      ["1m 30s", "npm run build", "build ok"],
      [],
    ],
    [
      "send message input and result",
      fixtures.sendMessage,
      makeCompletion({ text: '{"success":true,"resumedAgentId":"ace246fde7e3ac073"}' }),
      { toolKey: "claude" },
      ["send message", "toace246fde7e3ac073", "summaryFix graph diff bug", "Follow-up fix details", "resumedAgentId"],
      [],
    ],
    [
      "skill input without bookkeeping",
      makeToolCall({ name: "Skill", args_preview: args({ skill: "investigate", _aoe_title: "Skill", arg: "value" }) }),
      makeCompletion({ text: "ran" }),
      { toolKey: "claude" },
      ["input", "value"],
      ["_aoe_title"],
    ],
    [
      "question input cut at the preview cap",
      makeToolCall({
        name: "Status: ready",
        args_preview: args({ _aoe_question: "Status: ready", _aoe_title: "Status: ready", note: "kept" }),
      }),
      makeCompletion({ text: "answered" }),
      { toolKey: "claude" },
      ["kept"],
      ["_aoe_question"],
    ],
    [
      "memory frontmatter",
      makeToolCall({ kind: "read", args_preview: args({ path: `${MEMORY_DIR}/feedback_x.md` }) }),
      makeCompletion({ text: "---\nname: feedback x\ntype: feedback\ndescription: a note\n---\nbody text here" }),
      {},
      ["a note", "body text here"],
      [],
    ],
    [
      "recalled memory paths",
      fixtures.memoryRecallList,
      undefined,
      {},
      ["user_role.md", "feedback_no_em_dashes.md"],
      [],
    ],
  ])("%s", (_label, tool, result, opts, contains, excludes) => {
    const { text, toggle } = renderCard(tool, result, opts);
    toggle();
    for (const s of contains) expect(text()).toContain(s);
    for (const s of excludes) expect(text()).not.toContain(s);
  });

  it("keeps a successful card collapsed until toggled", () => {
    const { text } = renderCard(fixtures.bash, makeCompletion({ text: "hello world\n" }));
    expect(text()).toContain("bash");
    expect(text()).not.toContain("hello world");
  });

  it("renders one structured diff body per file", () => {
    const { container, toggle } = renderCard(fixtures.codexEditMultiFile);
    toggle();
    expect(container.querySelectorAll('[data-testid="string-diff"]').length).toBe(2);
  });

  it("renders a memory edit from its structured diff when the args carry no text", () => {
    const path = `${MEMORY_DIR}/feedback_x.md`;
    const { container, text, toggle } = renderCard(
      makeToolCall({
        name: "Edit",
        kind: "edit",
        args_preview: args({ file_path: path }),
        diffs: [
          { path, old_text: "---\nname: x\n---\nold line", new_text: "---\nname: x\n---\nnew line", created_at: "" },
        ],
      }),
      undefined,
      { toolKey: "claude" },
    );
    expect(text()).toContain("updated");
    expect(text()).toContain("+1");
    toggle();
    expect(container.querySelectorAll('[data-testid="string-diff"]').length).toBe(1);
  });

  it.each([
    ["picks the diff matching the memory path", "old line", 1],
    ["treats an emptied previous file as an edit", "", 1],
  ])("memory edit %s", (_label, oldText, expectedDiffs) => {
    const path = `${MEMORY_DIR}/feedback_z.md`;
    const other = `${MEMORY_DIR}/other.md`;
    const { container, toggle } = renderCard(
      makeToolCall({
        name: "Edit",
        kind: "edit",
        args_preview: args({ file_path: path }),
        diffs: [
          { path: other, old_text: "unrelated before", new_text: "unrelated after", created_at: "" },
          { path, old_text: oldText, new_text: "new line", created_at: "" },
        ],
      }),
      undefined,
      { toolKey: "claude" },
    );
    toggle();
    expect(container.querySelectorAll('[data-testid="string-diff"]').length).toBe(expectedDiffs);
    expect(container.textContent).toContain("new line");
    expect(container.textContent).not.toContain("unrelated after");
  });

  it("renders a newly written memory file as content, not a diff", () => {
    const path = `${MEMORY_DIR}/feedback_y.md`;
    const { container, text, toggle } = renderCard(
      makeToolCall({
        name: "Write",
        kind: "edit",
        args_preview: args({ file_path: path }),
        diffs: [
          { path, old_text: null, new_text: "---\nname: y\ndescription: a note\n---\nfresh body", created_at: "" },
        ],
      }),
      undefined,
      { toolKey: "claude" },
    );
    toggle();
    expect(text()).toContain("saved");
    expect(text()).toContain("fresh body");
    expect(container.querySelector('[data-testid="string-diff"]')).toBeNull();
  });

  it("renders synthesized memory as markdown with the envelope and line numbers stripped", () => {
    const { getByTestId, toggle } = renderCard(fixtures.memoryRecallSynthesize);
    toggle();
    const body = getByTestId("memory-recall-synthesized");
    expect(body.textContent).toContain("User is a senior engineer working on agent-of-empires.");
    expect(body.textContent).not.toContain("system-reminder");
    expect(body.textContent).not.toMatch(/^\s*\d+\t/m);
    expect(body.querySelector("h1")?.textContent).toBe("User profile");
    expect(body.querySelectorAll("li").length).toBe(2);
  });

  it("sanitizes dangerous HTML in synthesized memory", () => {
    const tool = makeToolCall({
      memory_recall: {
        mode: "synthesize",
        synthesized_text: 'Hi <img src=x onerror="alert(1)"> <a href="javascript:alert(2)">link</a>',
      },
    });
    const { getByTestId, toggle } = renderCard(tool);
    toggle();
    const body = getByTestId("memory-recall-synthesized");
    expect(body.querySelector("img")).toBeNull();
    expect(body.innerHTML).not.toContain("onerror");
    expect(body.innerHTML).not.toContain("javascript:");
  });

  it.each([
    // An OSC 8 hyperlink with no color codes must still take the ANSI path.
    [
      "See \x1b]8;;https://example.com/pr/8\x1b\\the PR\x1b]8;;\x1b\\ now",
      "See the PR now",
      "https://example.com/pr/8",
    ],
    ["run \x1b]8;;javascript:alert(1)\x1b\\this\x1b]8;;\x1b\\ now", "run this now", null],
  ])("renders hyperlinks in output against the scheme allowlist (%#)", (output, visible, href) => {
    const { container, text, toggle } = renderCard(fixtures.bash, makeCompletion({ text: output }));
    toggle();
    expect(text()).toContain(visible);
    expect(text()).not.toContain("]8;;");
    const links = container.querySelectorAll("a");
    expect(links.length).toBe(href ? 1 : 0);
    if (href) {
      expect(links[0]!.getAttribute("href")).toBe(href);
      expect(links[0]!.textContent).toBe("the PR");
    }
  });
});

describe("formatted tool input and output", () => {
  const ghTool = makeToolCall({
    name: "mcp__github__create_pull_request",
    kind: "other",
    args_preview: args({ owner: "acme", draft: true, body: "## Why\n\n- **bold** point" }),
  });
  const open = (tool: ToolCall, output: string) => {
    const r = renderCard(tool, makeCompletion({ text: output }), { toolKey: "claude" });
    r.toggle();
    return r;
  };

  const cards = (block: Element) =>
    [...block.querySelectorAll('[data-testid="payload-value"]')].map((n) => n.textContent);

  it("gives each short argument its own card and renders a prose argument as markdown", () => {
    const { container } = open(ghTool, "done");
    const input = container.querySelector('[data-testid="tool-input"]')!;
    expect(cards(input)).toEqual(["owneracme", "drafttrue"]);
    const section = input.querySelector('[data-testid="payload-section"]')!;
    expect(section.querySelector("h2")?.textContent).toBe("Why");
    expect(section.querySelector("strong")?.textContent).toBe("bold");
  });

  it("lays out JSON output as a tree and shows the exact text under Raw", () => {
    const { container, getAllByRole } = open(ghTool, '{"number":7,"labels":["bug","web"],"head":{"ref":"main"}}');
    const output = container.querySelector('[data-testid="tool-output"]')!;
    expect(cards(output)).toEqual(["number7", "labelsbugweb", "headrefmain"]);
    expect([...output.querySelectorAll("dt")].map((n) => n.textContent)).toEqual(["ref"]);
    expect([...output.querySelectorAll('[data-testid="value-pill"]')].map((n) => n.textContent)).toEqual([
      "bug",
      "web",
    ]);
    fireEvent.click(getAllByRole("button", { name: "Raw" }).at(-1)!);
    expect(output.textContent).toContain('{"number":7,"labels":["bug","web"],"head":{"ref":"main"}}');
  });

  it("keeps a large number's digits in its card, Raw and copy", () => {
    const tool = makeToolCall({ name: "WeirdTool", kind: "other", args_preview: '{"id":9007199254740993}' });
    const { container, getAllByRole } = open(tool, "ok");
    const input = container.querySelector('[data-testid="tool-input"]')!;
    expect(cards(input)).toEqual(["id9007199254740993"]);
    fireEvent.click(getAllByRole("button", { name: "Raw" })[0]!);
    expect(input.textContent).toContain('{"id":9007199254740993}');
    expect(input.querySelector('[aria-label="Copy input"], [title="Copy input"]')).not.toBeNull();
  });

  it("offers one copy of a plain-text output, not one per header", () => {
    const { container } = open(ghTool, "line one\nline two");
    const output = container.querySelector('[data-testid="tool-output"]')!;
    const copies = output.querySelectorAll('[aria-label^="Copy"], [title^="Copy"]');
    expect([...copies].map((n) => n.getAttribute("aria-label") ?? n.getAttribute("title"))).toEqual(["Copy output"]);
  });

  it("keeps a JSON field's own code fence as content, but unwraps the fence around a whole text output", () => {
    const fenced = "```txt\nhello\n```";
    const field = open(ghTool, JSON.stringify({ content: fenced })).container;
    expect(field.querySelector('[data-testid="tool-output"]')?.textContent).toContain("```txt");
    const whole = open(ghTool, fenced).container;
    const output = whole.querySelector('[data-testid="tool-output"]')!;
    expect(output.textContent).toContain("hello");
    expect(output.textContent).not.toContain("```");
  });

  it("opens a long text output with one click, not once per enclosing fold", () => {
    const text = Array.from({ length: 100 }, (_, i) => `line ${i}`).join("\n");
    const { container, getByRole } = open(ghTool, text);
    const output = container.querySelector('[data-testid="tool-output"]')!;
    expect(output.textContent).not.toContain("Show all");
    const more = getByRole("button", { name: "Show 76 more lines" });
    more.focus();
    fireEvent.click(more);
    expect(output.textContent).toContain("line 99");
    expect(output.textContent).not.toContain("Show all");
    expect(more.isConnected).toBe(false);
    expect(output.contains(document.activeElement)).toBe(true);
  });

  it("keeps a field's expansion when an earlier field goes away", () => {
    const long = Array.from({ length: 40 }, (_, i) => `row ${i}`).join("\n");
    const { getAllByRole, queryByRole, rerender } = render(
      <PayloadOutput text={JSON.stringify({ a: long, b: long })} />,
    );
    fireEvent.click(getAllByRole("button", { name: /^Show \d+ more lines$/ })[1]!);
    rerender(<PayloadOutput text={JSON.stringify({ b: long })} />);
    expect(queryByRole("button", { name: /^Show \d+ more lines$/ })).toBeNull();
  });

  it("keeps keyboard focus in the payload when Show all opens it", () => {
    const empty = JSON.stringify(Object.fromEntries(Array.from({ length: 60 }, (_, i) => [`k${i}`, {}])));
    const { container, getAllByRole } = open(fixtures.mcp, empty);
    const output = container.querySelector('[data-testid="tool-output"]')!;
    const showAll = getAllByRole("button", { name: "Show all" }).find((b) => output.contains(b))!;
    showAll.focus();
    fireEvent.click(showAll);
    expect(showAll.isConnected).toBe(false);
    expect(output.contains(document.activeElement)).toBe(true);
  });

  it("folds a long run of cards even when their values are empty objects", () => {
    const empty = JSON.stringify(Object.fromEntries(Array.from({ length: 60 }, (_, i) => [`k${i}`, {}])));
    const { container } = open(fixtures.mcp, empty);
    expect(container.querySelector('[data-testid="tool-output"]')?.textContent).toContain("Show all");
  });

  it("keeps Raw in place and focused while it swaps the cards for the exact text", () => {
    const { getAllByRole } = open(ghTool, '{"a":1}');
    const raw = getAllByRole("button", { name: "Raw" }).at(-1)!;
    raw.focus();
    fireEvent.click(raw);
    expect(raw.isConnected).toBe(true);
    expect(raw.getAttribute("aria-pressed")).toBe("true");
    expect(document.activeElement).toBe(raw);
  });

  it.each([
    ["an MCP tool", fixtures.mcp],
    ["fetch", fixtures.fetch],
  ])("shows the output of %s as the plain text it is", (_label, tool) => {
    const text = "<testsuite>\n  <testcase/>\n</testsuite>\n[ERROR]: timeout\ndef __init__(self):\n    pass";
    const { container } = open(tool, text);
    const output = container.querySelector('[data-testid="tool-output"]')!;
    expect(output.querySelector('[data-testid="tool-markdown"]')).toBeNull();
    expect(output.textContent).toContain(text);
  });

  it("puts a markdown table in a horizontal scroll container", () => {
    const { container } = open(fixtures.skill, "| a | b |\n| - | - |\n| 1 | 2 |");
    const table = container.querySelector('[data-testid="tool-output"] table')!;
    expect(table.parentElement?.classList.contains("acp-table-wrap")).toBe(true);
  });

  it("shows an argv command as one shell line", () => {
    const tool = makeToolCall({
      name: "mcp__jobs__start_job",
      kind: "other",
      args_preview: args({ identifier: "build", command: ["bash", "/tmp/build then.sh"] }),
    });
    const { container } = open(tool, "started");
    const section = container.querySelector('[data-testid="payload-section"]')!;
    expect(section.textContent).toContain("bash '/tmp/build then.sh'");
    expect(section.textContent).not.toContain("[");
  });

  it("renders markdown output without loading images or unsafe links", () => {
    const { container } = open(
      fixtures.skill,
      "# Result\n\n![pixel](https://tracker.example/p.gif)\n\n[ok](https://example.com) [bad](javascript:alert(1))",
    );
    const output = container.querySelector('[data-testid="tool-output"]')!;
    expect(output.querySelector("h1")?.textContent).toBe("Result");
    expect(output.querySelector("img")).toBeNull();
    expect(output.textContent).toContain("[image: pixel]");
    expect([...output.querySelectorAll("a")].map((a) => a.getAttribute("href"))).toEqual(["https://example.com"]);
    expect(output.textContent).toContain("bad");
  });

  it("shows raw HTML in markdown output as literal text, never as elements", () => {
    const { container } = open(fixtures.skill, "before\n\n<script>alert(1)</script><b>x</b>\n\nafter");
    const output = container.querySelector('[data-testid="tool-markdown"]')!;
    expect(output.querySelector("script, b")).toBeNull();
    expect(output.textContent).toContain("<script>alert(1)</script><b>x</b>");
  });
});

describe("failed-card folding", () => {
  it("opens a failed card on first paint and folds and reopens on toggle", () => {
    const { text, toggle } = renderCard(fixtures.bash, makeError({ text: "boom: command failed" }));
    expect(text()).toContain("tool failed");
    expect(text()).toContain("boom: command failed");
    toggle();
    expect(text()).not.toContain("tool failed");
    toggle();
    expect(text()).toContain("tool failed");
  });

  it("auto-opens a card that fails mid-stream, then respects the user's fold", () => {
    const { text, toggle, rerender } = renderCard(fixtures.bash);
    expect(text()).not.toContain("tool failed");
    rerender(wrap(<ToolCard tool={fixtures.bash} result={makeError({ text: "boom" })} />));
    expect(text()).toContain("tool failed");
    toggle();
    rerender(wrap(<ToolCard tool={fixtures.bash} result={makeError({ text: "boom again" })} />));
    expect(text()).not.toContain("tool failed");
  });

  it.each([
    ["memory recall", fixtures.memoryRecallList],
    ["wakeup", fixtures.scheduleWakeup],
    ["memory file", makeToolCall({ kind: "read", args_preview: args({ file_path: `${MEMORY_DIR}/feedback.md` }) })],
  ])("auto-opens and folds a failed %s card", (_label, tool) => {
    const { text, toggle } = renderCard(tool, makeError({ text: "kind-specific boom" }), { toolKey: "claude" });
    expect(text()).toContain("tool failed");
    toggle();
    expect(text()).not.toContain("tool failed");
  });
});

describe("structured output media", () => {
  const withOutput = (output: ToolOutputBlock[]) => renderCard(fixtures.generic, makeCompletion({ output }));

  it.each<[string, ToolOutputBlock, string, string | null, string]>([
    ["image data", { kind: "image", mime_type: "image/png", data: "AAAA" }, "img", "data:image/png;base64,AAAA", ""],
    ["audio data", { kind: "audio", mime_type: "audio/wav", data: "QUJD" }, "audio", "data:audio/wav;base64,QUJD", ""],
    [
      "link",
      { kind: "resource_link", uri: "file:///report.pdf", name: "report.pdf" },
      "a",
      "file:///report.pdf",
      "report.pdf",
    ],
    [
      "blob download",
      { kind: "resource", uri: "file:///out.bin", mime_type: "application/octet-stream", data: "QkxPQg==" },
      'a[download="out.bin"]',
      "data:application/octet-stream;base64,QkxPQg==",
      "out.bin",
    ],
    ["text", { kind: "text", text: "structured text" }, "pre", null, "structured text"],
    ["text resource", { kind: "resource", uri: "file:///x.txt", text: "resource body" }, "pre", null, "resource body"],
  ])("renders %s", (_label, block, selector, attr, visible) => {
    const { container, text } = withOutput([block]);
    const el = [...container.querySelectorAll(selector)].at(-1);
    expect(el).toBeTruthy();
    if (attr) expect(el!.getAttribute(selector === "a" || selector.startsWith("a[") ? "href" : "src")).toBe(attr);
    expect(text()).toContain(visible);
  });

  it("keeps a failed Read's output under the attempted action, not outside the card", () => {
    const { container, getByText } = renderCard(
      fixtures.read,
      makeError({ output: [{ kind: "text", text: "partial output" }] }),
    );
    const details = container.querySelector("details");
    expect(details).not.toBeNull();
    expect(getByText("partial output").closest("details")).toBe(details);
  });

  // Agent-controlled uris never reach a sink; unusable blocks degrade to a placeholder.
  it.each<[string, ToolOutputBlock, string, string]>([
    ["image without data", { kind: "image", mime_type: "image/png" }, "img", "image (image/png)"],
    [
      "javascript image",
      { kind: "image", mime_type: "image/png", uri: "javascript:alert(1)" },
      "img",
      "image (image/png)",
    ],
    ["audio without data", { kind: "audio", mime_type: "audio/wav" }, "audio", "audio (audio/wav)"],
    ["javascript link", { kind: "resource_link", uri: "javascript:alert(1)", name: "evil.html" }, "a", "evil.html"],
  ])("degrades %s to a placeholder", (_label, block, selector, label) => {
    const { container, text } = withOutput([block]);
    expect(container.querySelector(selector)).toBeNull();
    expect(text()).toContain(label);
  });
});

describe("repo-relative paths", () => {
  const session: FileRefSession = { project_path: "/tmp", main_repo_path: null, workspace_repos: [] };

  it.each<[string, ToolCall, FileRefSession, string, string | null]>([
    ["edit", fixtures.edit, session, "main.rs", "/tmp/main.rs"],
    ["read", fixtures.read, session, "main.rs", "/tmp/main.rs"],
    ["delete", fixtures.del, session, "gone.rs", "/tmp/gone.rs"],
    ["write", fixtures.write, session, "new.rs", "/tmp/new.rs"],
  ])("%s", (_label, tool, fileRefSession, shown, hidden) => {
    const { text } = renderCard(tool, undefined, { session: fileRefSession });
    expect(text()).toContain(shown);
    if (hidden) expect(text()).not.toContain(hidden);
  });

  it("renders each multi-file diff header relative", () => {
    const tool = makeToolCall({
      kind: "edit",
      diffs: [
        { path: "/tmp/src/alpha.rs", old_text: "a", new_text: "b", created_at: "2026-05-21T00:00:00Z" },
        { path: "/tmp/src/beta.rs", old_text: null, new_text: "c", created_at: "2026-05-21T00:00:00Z" },
      ],
    });
    const { text, toggle } = renderCard(tool, undefined, { session });
    expect(text()).toContain("src/alpha.rs");
    expect(text()).toContain("+1 more");
    expect(text()).not.toContain("/tmp/src/alpha.rs");
    toggle();
    expect(text()).toContain("src/beta.rs");
    expect(text()).not.toContain("/tmp/src/beta.rs");
  });

  it.each([
    ["read", "read"],
    ["edit", "write"],
    ["delete", "delete"],
  ])("falls back to (unknown file) for a path-less %s tool", (kind, label) => {
    const { text } = renderCard(makeToolCall({ name: "", kind }), undefined, { session });
    expect(text()).toContain(label);
    expect(text()).toContain("(unknown file)");
  });

  it("keeps the absolute path in the title tooltip", () => {
    const { container } = renderCard(fixtures.edit, undefined, { session });
    expect(container.querySelector('[title="/tmp/main.rs"]')!.textContent).toContain("main.rs");
  });

  it("opens the file via onOpenFileRef, or renders plain text without a handler", () => {
    const path = "/tmp/main.rs";
    const onOpenFileRef = vi.fn();
    const { container } = renderCard(fixtures.read, undefined, { session, onOpenFileRef });
    fireEvent.click(container.querySelector(`button[title="${path}"]`)!);
    expect(onOpenFileRef).toHaveBeenCalledWith({ path });
    cleanup();
    const plain = renderCard(fixtures.read, undefined, { session });
    expect(plain.container.querySelector(`button[title="${path}"]`)).toBeNull();
    expect(plain.container.querySelector(`[title="${path}"]`)).not.toBeNull();
  });
});

describe("TodoGroupCard", () => {
  const snapshot = (
    id: string,
    content: string,
    status = "in_progress",
    result = makeCompletion({ toolCallId: id }),
  ) => ({
    tool: makeToolCall({ id, name: "TodoWrite", args_preview: args({ todos: [{ content, status }] }) }),
    result,
  });
  const items = [snapshot("td1", "Step Alpha"), snapshot("td2", "Step Bravo"), snapshot("td3", "Step Charlie")];
  const renderGroup = (groupItems: typeof items, toolKey = "claude") =>
    render(wrap(<TodoGroupCard items={groupItems} />, { toolKey }));

  it("shows only the latest snapshot collapsed and every snapshot in order when expanded", () => {
    const { container, getByRole } = renderGroup(items);
    expect(container.textContent).toContain("updated 3 times");
    expect(container.textContent).toContain("Step Charlie");
    expect(container.textContent).toContain("1 active");
    expect(container.textContent).not.toContain("Step Alpha");
    fireEvent.click(getByRole("button", { name: /updated 3 times/ }));
    const text = container.textContent ?? "";
    expect(text.indexOf("Step Alpha")).toBeGreaterThan(-1);
    expect(text.indexOf("Step Alpha")).toBeLessThan(text.indexOf("Step Bravo"));
    expect(text).toContain("1 items");
  });

  it("copies the previewed list as a markdown checklist", () => {
    const { getByRole } = renderGroup(items);
    fireEvent.click(getByRole("button", { name: "Copy todos" }));
    expect(writeClipboard).toHaveBeenCalledWith("- [ ] Step Charlie (in progress)");
  });

  it.each([
    // An empty clear counts toward the fold and previews as cleared.
    [
      "empty clear",
      {
        tool: makeToolCall({ id: "c", name: "TodoWrite", kind: "think", args_preview: args({ todos: [] }) }),
        result: makeCompletion(),
      },
      ["updated 4 times", "todos cleared"],
      ["Step Charlie"],
    ],
    // Failed and stopped tails preview the last live snapshot but label the header.
    [
      "failed tail",
      snapshot("td4", "Broken plan", "in_progress", makeError()),
      ["Step Charlie", "failed"],
      ["Broken plan"],
    ],
    [
      "stopped tail",
      snapshot("td4", "Interrupted plan", "in_progress", makeStopped()),
      ["Step Charlie", "stopped"],
      ["Interrupted plan", "done"],
    ],
  ])("%s", (_label, tail, contains, excludes) => {
    const { container } = renderGroup([...items, tail]);
    for (const s of contains) expect(container.textContent).toContain(s);
    for (const s of excludes) expect(container.textContent).not.toContain(s);
  });

  it("keeps opencode todowrite groups visible", () => {
    const oc = ["OpenCode Alpha", "OpenCode Bravo", "OpenCode Charlie"].map((c, i) => ({
      ...snapshot(`oc${i}`, c),
      tool: makeToolCall({
        id: `oc${i}`,
        name: `${i} todos`,
        args_preview: args({ todos: [{ content: c, status: "pending" }] }),
      }),
    }));
    const { container } = renderGroup(oc, "opencode");
    expect(container.textContent).toContain("updated 3 times");
    expect(container.textContent).toContain("OpenCode Charlie");
    expect(container.textContent).not.toContain("OpenCode Alpha");
  });

  it("renders nothing when no item is a todo write", () => {
    const { container } = renderGroup([{ tool: fixtures.bash, result: makeCompletion() }]);
    expect(container.textContent).toBe("");
  });
});

describe("ToolGroupCard", () => {
  const item = (
    id: string,
    kind: string,
    argsPreview: Record<string, unknown>,
    result = makeCompletion({ toolCallId: id }),
  ) => ({
    tool: makeToolCall({ id, kind, name: kind, args_preview: args(argsPreview) }),
    result,
    kind,
  });

  const mixed = (failing: boolean) => [
    item("g1", "execute", { command: "ls" }),
    item("g2", "read", { path: "a.ts" }),
    item("g3", "read", { path: "b.ts" }, failing ? makeError() : makeCompletion({ toolCallId: "g3" })),
    item("d1", "delete", { path: "z.ts" }),
    item("f1", "fetch", { url: "https://y" }),
    item("t1", "think", {}),
    item("o1", "switch_mode", {}),
  ];

  it("tallies kinds and errors, and renders children when expanded", () => {
    const { container, getAllByRole } = render(<ToolGroupCard items={mixed(false)} />);
    for (const s of ["7 actions", "Read 2", "Bash 1", "Delete 1", "Fetch 1", "Think 1", "Switch_mode 1"]) {
      expect(container.textContent).toContain(s);
    }
    expect(container.textContent).not.toContain("z.ts");
    fireEvent.click(getAllByRole("button")[0]!);
    expect(container.textContent).toContain("z.ts");
  });

  it("counts failed children in the header and opens by default, as a failed card does", () => {
    const { container } = render(<ToolGroupCard items={mixed(true)} />);
    expect(container.textContent).toContain("1 error");
    expect(container.textContent).toContain("z.ts");
  });

  it("renders nothing for an empty run", () => {
    expect(render(<ToolGroupCard items={[]} />).container.textContent).toBe("");
  });
});

describe("SubagentCard", () => {
  it("shows the task, child count, and children when expanded", () => {
    const tool = makeToolCall({ id: "task-1", name: "Task", args_preview: args({ description: "investigate bug" }) });
    const children = [
      {
        tool: makeToolCall({ id: "c1", kind: "read", args_preview: args({ path: "x.ts" }) }),
        result: makeCompletion(),
      },
    ];
    const { container, getByRole } = render(<SubagentCard tool={tool} result={makeCompletion()} children={children} />);
    expect(container.textContent).toContain("subagent");
    expect(container.textContent).toContain("investigate bug");
    fireEvent.click(getByRole("button", { name: /investigate bug/ }));
    // A done agent keeps Activity to its summary row until opened.
    expect(container.textContent).toContain("1 call");
    expect(container.textContent).not.toContain("x.ts");
    fireEvent.click(getByRole("button", { name: "Activity" }));
    expect(container.textContent).toContain("x.ts");
  });

  it("shows the roster title and its settled status for the matching tool call", () => {
    const tool = makeToolCall({ id: "task-1", name: "Task", args_preview: args({ description: "investigate bug" }) });
    const subagents: SubagentRecord[] = [
      {
        session_id: "child-1",
        parent_session_id: "s",
        parent_tool_call_id: "task-1",
        title: "Auth audit",
        state: "idle",
        stop_reason: "end_turn",
        cancel_capable: false,
      },
    ];
    const { container } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [], subagents }}>
        <SubagentCard tool={tool} result={makeCompletion()} children={[]} />
      </BackgroundAgentsContext.Provider>,
    );
    expect(container.textContent).toContain("Auth audit");
    expect(container.textContent).not.toContain("investigate bug");
    expect(container.textContent).toContain("done");
    expect(container.textContent).not.toContain("idle");
  });

  it.each([
    ["running", undefined, "running"],
    ["requires_action", undefined, "Waiting on you"],
    ["idle", "end_turn", "done"],
    ["idle", undefined, "done"],
    ["idle", "cancelled", "stopped"],
    ["idle", "error", "failed"],
    ["unknown", undefined, "running"],
  ])("shows the %s state (stop reason %s) as %j", (state, stop_reason, word) => {
    const tool = makeToolCall({ id: "task-1", name: "Task", args_preview: args({ description: "d" }) });
    const subagents = [
      {
        session_id: "child-1",
        parent_session_id: "s",
        parent_tool_call_id: "task-1",
        state,
        stop_reason,
        cancel_capable: false,
      },
    ] as SubagentRecord[];
    const { container } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [], subagents }}>
        <SubagentCard tool={tool} children={[]} />
      </BackgroundAgentsContext.Provider>,
    );
    expect(container.textContent).toContain(`d ${word}`);
    expect(container.textContent).not.toContain("idle");
  });

  it("renders an off-protocol launch with its prompt and unwrapped report", () => {
    const tool = makeToolCall({
      kind: "think",
      args_preview: args({ description: "Trace clear session resets", prompt: "Research only, do not edit files." }),
    });
    const result = makeCompletion({
      text: '<task id="ses_1" state="completed"><task_result>No files edited. Conclusion: safe.</task_result></task>',
    });
    const { container, getByRole } = render(<SubagentCard tool={tool} result={result} children={[]} />);
    expect(container.textContent).toContain("Trace clear session resets");
    expect(container.textContent).not.toContain("0 tools");
    fireEvent.click(getByRole("button", { name: /Trace clear session resets/ }));
    expect(container.textContent).toContain("Research only, do not edit files.");
    expect(container.textContent).toContain("No files edited. Conclusion: safe.");
    expect(container.textContent).not.toContain("task_result");
  });

  it.each([
    ['<task id="ses_1" state="completed"><task_result>done here</task_result></task>', "done here"],
    ['\n  <task id="s"><task_result>\n  ok\n  </task_result></task>  \n', "ok"],
    ["just a plain report", "just a plain report"],
    ["<task_result>no closing task tag", "<task_result>no closing task tag"],
    ["<task><task_result>use Vec<String> and a < b</task_result></task>", "use Vec<String> and a < b"],
  ])("extractTaskResult(%j)", (input, expected) => {
    expect(extractTaskResult(input)).toBe(expected);
  });
});

describe("delegation card from the session identity", () => {
  // The adapter hides the Agent call: the card is the delegation message id and
  // no background-agent record exists.
  const card = makeToolCall({
    id: "msg-1",
    name: "Explore repo",
    kind: "think",
    args_preview: args({ description: "Explore repo", prompt: "find the bug" }),
  });
  const child: SubagentRecord = {
    session_id: "child-1",
    parent_session_id: "root",
    parent_tool_call_id: "msg-1",
    title: "Explore repo",
    state: "running",
    cancel_capable: true,
  };
  const view = (
    record: SubagentRecord,
    result?: ActivityRow,
    cancelSubagent = vi.fn().mockResolvedValue(undefined),
  ) => (
    <BackgroundAgentsContext.Provider value={{ agents: [], subagents: [record], cancelSubagent }}>
      {wrap(<ToolCard tool={card} result={result} />)}
    </BackgroundAgentsContext.Provider>
  );

  it("has one Stop, which confirms and then cancels the child by session id", () => {
    const cancelSubagent = vi.fn().mockResolvedValue(undefined);
    const { container, getAllByRole, getByRole } = render(
      view({ ...child, background: true }, undefined, cancelSubagent),
    );
    expect(container.textContent).toContain("Explore repo");
    expect(getAllByRole("button", { name: "Stop" })).toHaveLength(1);
    fireEvent.click(getByRole("button", { name: "Stop" }));
    expect(cancelSubagent).not.toHaveBeenCalled();
    fireEvent.click(getByRole("button", { name: "Stop sub-agent" }));
    expect(cancelSubagent).toHaveBeenCalledWith("child-1");
  });

  it("offers no Stop when the child cannot be cancelled, or the session is read-only", () => {
    const { queryByRole } = render(view({ ...child, cancel_capable: false }));
    expect(queryByRole("button", { name: "Stop" })).toBeNull();
    const readOnly = render(
      <BackgroundAgentsContext.Provider
        value={{ agents: [], subagents: [child], cancelSubagent: vi.fn(), readOnly: true }}
      >
        {wrap(<ToolCard tool={card} />)}
      </BackgroundAgentsContext.Provider>,
    );
    expect(readOnly.queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it.each([
    ["end_turn", "done"],
    ["error", "failed"],
    ["cancelled", "stopped"],
  ])("stops looking active once the child is idle with no reply (%s)", (stop_reason, word) => {
    const { container, queryByRole } = render(view({ ...child, state: "idle", stop_reason }));
    expect(container.textContent).toContain(`Explore repo ${word}`);
    expect(container.textContent).not.toMatch(/running|idle/);
    expect(queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it("shows a failed child's error text", () => {
    const { container, getByRole } = render(
      view({ ...child, state: "idle", stop_reason: "error", error: "Authentication required" }),
    );
    fireEvent.click(getByRole("button", { name: /Explore repo/ }));
    expect(container.textContent).toContain("Authentication required");
  });

  it("ends a foreground card the turn end stopped, with its stop time", () => {
    const stopped = makeStopped({ toolCallId: "msg-1" });
    const { container, getByRole } = render(view(child, stopped));
    expect(container.textContent).toContain("Explore repo stopped");
    expect(container.querySelector(".animate-pulse")).toBeNull();
    fireEvent.click(getByRole("button", { name: /Explore repo/ }));
    expect(container.textContent).toContain("Stopped before it reported.");
    expect(container.textContent).not.toContain("Finished without");
  });

  it("keeps a background card running when the turn end stopped its launch call", () => {
    const stopped = makeStopped({ toolCallId: "msg-1" });
    const { container } = render(view({ ...child, background: true }, stopped));
    expect(container.textContent).toContain("running");
    expect(container.textContent).not.toMatch(/done|stopped/);
    expect(container.querySelector(".animate-pulse")).not.toBeNull();
    // A child whose state the agent cannot report never resolves, so the stop ends it.
    const unknown = render(view({ ...child, background: true, state: "unknown" }, stopped));
    expect(unknown.container.textContent).toContain("Explore repo stopped");
  });

  it.each([
    ["end_turn", "done"],
    ["cancelled", "stopped"],
  ])("settles a background card from the record, with no duration (%s)", (stop_reason, word) => {
    const stopped = makeStopped({ toolCallId: "msg-1" });
    const { container } = render(view({ ...child, background: true, state: "idle", stop_reason }, stopped));
    expect(container.textContent).toContain(`Explore repo ${word}`);
    expect(container.textContent).not.toMatch(/\d+(ms|s)\b/);
  });

  it("keeps the reply as the card's report", () => {
    const { container, getByRole } = render(
      view({ ...child, state: "idle" }, makeCompletion({ toolCallId: "msg-1", text: "the answer" })),
    );
    fireEvent.click(getByRole("button", { name: /Explore repo/ }));
    expect(container.textContent).toContain("find the bug");
    expect(container.textContent).toContain("the answer");
  });
});

describe("AsyncSubagentCard", () => {
  const tool = makeToolCall({
    id: "task-async",
    kind: "think",
    args_preview: args({ description: "Map backend lifecycle" }),
  });

  it("is a neutral background card before any tailer event, never leaking the launch marker", () => {
    const { container } = render(<AsyncSubagentCard tool={tool} />);
    expect(container.textContent).toContain("Map backend lifecycle");
    expect(container.textContent).toContain("background");
    expect(container.textContent).toContain("running");
    expect(container.textContent).not.toMatch(/agentId|Async agent launched|internal ID/);
  });

  it("reflects the live background-agent record", () => {
    const agent: BackgroundAgent = {
      agentId: "a1",
      toolCallId: "task-async",
      description: "Map backend lifecycle",
      prompt: "do it",
      model: "claude-opus-4-8",
      status: "running",
      startedAt: new Date().toISOString(),
      endedAt: null,
      toolCount: 1,
      tools: [{ name: "Read", title: "a.ts", ok: true }],
      lastTool: "Read",
      lastText: "scanning files",
      result: null,
      warning: null,
    };
    const { container } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [agent] }}>
        <AsyncSubagentCard tool={tool} />
      </BackgroundAgentsContext.Provider>,
    );
    expect(container.textContent).toContain("Read a.ts");
    expect(container.textContent).not.toContain("agentId");
  });

  it("shows Stop only for a cancel-capable active subagent, without opening the pane", () => {
    const openPane = vi.fn();
    const cancelSubagent = vi.fn().mockResolvedValue(undefined);
    const agent: BackgroundAgent = {
      agentId: "a1",
      toolCallId: "task-async",
      description: "d",
      prompt: "",
      model: "",
      status: "running",
      startedAt: new Date().toISOString(),
      endedAt: null,
      toolCount: 0,
      tools: [],
      lastTool: null,
      lastText: null,
      result: null,
      warning: null,
    };
    const record: SubagentRecord = {
      session_id: "child-1",
      parent_session_id: "s",
      parent_tool_call_id: "task-async",
      state: "running",
      cancel_capable: true,
    };
    const view = (a: BackgroundAgent, r: SubagentRecord) => (
      <BackgroundAgentsContext.Provider value={{ agents: [a], subagents: [r], cancelSubagent, openPane }}>
        <AsyncSubagentCard tool={tool} />
      </BackgroundAgentsContext.Provider>
    );
    const { getAllByRole, getByRole, queryByRole, rerender } = render(view(agent, record));
    expect(getAllByRole("button", { name: "Stop" })).toHaveLength(1);
    fireEvent.click(getByRole("button", { name: "Stop" }));
    fireEvent.click(getByRole("button", { name: "Stop sub-agent" }));
    expect(cancelSubagent).toHaveBeenCalledWith("child-1");
    expect(openPane).not.toHaveBeenCalled();
    rerender(view({ ...agent, status: "completed", endedAt: agent.startedAt }, record));
    expect(queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it("settles from the roster before any background-agent record", () => {
    const record: SubagentRecord = {
      session_id: "child-1",
      parent_session_id: "s",
      parent_tool_call_id: "task-async",
      state: "idle",
      stop_reason: "cancelled",
      cancel_capable: true,
    };
    const { container } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [], subagents: [record] }}>
        <AsyncSubagentCard tool={tool} />
      </BackgroundAgentsContext.Provider>,
    );
    expect(container.textContent).toContain("Map backend lifecycle stopped");
    expect(container.textContent).not.toContain("running");
  });

  it("labels a requires_action agent as waiting on the user", () => {
    const agent = {
      agentId: "a1",
      toolCallId: "task-async",
      status: "requires_action",
      startedAt: new Date().toISOString(),
      endedAt: null,
      toolCount: 0,
      tools: [],
    } as unknown as BackgroundAgent;
    const { container } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [agent] }}>
        <AsyncSubagentCard tool={tool} />
      </BackgroundAgentsContext.Provider>,
    );
    expect(container.textContent).toContain("Waiting on you");
  });

  it("opens the Background pane on click", () => {
    const openPane = vi.fn();
    const { getByRole } = render(
      <BackgroundAgentsContext.Provider value={{ agents: [], openPane }}>
        <AsyncSubagentCard tool={tool} />
      </BackgroundAgentsContext.Provider>,
    );
    fireEvent.click(getByRole("button", { name: "Open in side pane" }));
    expect(openPane).toHaveBeenCalledTimes(1);
  });
});

describe("SubagentCard reading", () => {
  const manyCalls = (n: number, errorAt: number[]) =>
    Array.from({ length: n }, (_, i) => ({
      tool: makeToolCall({
        id: `c${i}`,
        kind: i % 2 ? "read" : "execute",
        args_preview: args({ path: `f${i}.ts` }),
      }),
      result: errorAt.includes(i) ? makeError() : makeCompletion(),
    }));

  it("shows the whole prompt and report unclipped, each with a copy button", () => {
    const prompt = Array.from({ length: 30 }, (_, i) => `prompt line ${i}`).join("\n\n");
    const report = Array.from({ length: 30 }, (_, i) => `report line ${i}`).join("\n\n");
    const tool = makeToolCall({ id: "t", name: "Task", args_preview: args({ description: "long", prompt }) });
    const { container, getByRole } = render(
      <SubagentCard tool={tool} result={makeCompletion({ text: report })} children={[]} />,
    );
    fireEvent.click(getByRole("button", { name: /long/ }));
    expect(container.textContent).toContain("Input");
    expect(container.textContent).toContain("Output");
    // 59 lines: the first 40 show, the rest a step away, and the cut says how much is hidden.
    expect(container.textContent).toContain("report line 10");
    expect(container.textContent).not.toContain("report line 29");
    fireEvent.click(getByRole("button", { name: /Show 19 more lines, 19 remaining/ }));
    expect(container.textContent).toContain("report line 29");
    fireEvent.click(getByRole("button", { name: /Show full prompt/ }));
    expect(container.textContent).toContain("prompt line 29");
    expect(getByRole("button", { name: "Copy prompt" })).toBeTruthy();
    expect(getByRole("button", { name: "Copy report" })).toBeTruthy();
  });

  it("folds 54 calls but keeps both errors as rows, each fold saying no errors", () => {
    const tool = makeToolCall({ id: "t", name: "Task", args_preview: args({ description: "big" }) });
    const { container, getByRole } = render(
      <SubagentCard tool={tool} result={makeCompletion()} children={manyCalls(54, [20, 40])} />,
    );
    fireEvent.click(getByRole("button", { name: /big/ }));
    fireEvent.click(getByRole("button", { name: "Activity" }));
    expect(container.querySelectorAll('[data-activity-status="err"]')).toHaveLength(2);
    expect(container.textContent).toContain("2 errors");
    const folds = [...container.querySelectorAll("button[aria-expanded]")].filter((b) =>
      b.textContent?.includes("no errors"),
    );
    expect(folds.length).toBeGreaterThanOrEqual(3);
  });
});

describe("WorkflowToolCard", () => {
  const script = "export const meta = { name: 'drafts' }\nawait agent('x')";
  const tool = makeToolCall({ id: "toolu_wf", name: "Workflow", kind: "other", args_preview: args({ script }) });
  const launched = makeCompletion({ text: "Workflow launched in background. Task ID: wfx" });
  const task = {
    taskId: "wfx",
    command: "issue-drafts",
    status: "running",
    exitCode: null,
    startedAt: null,
    endedAt: null,
  } as const;
  const member = (agentId: string, phase: string, status: BackgroundAgent["status"]): BackgroundAgent => ({
    agentId,
    toolCallId: "toolu_wf",
    workflow: { run_id: "wf_1", name: "drafts", phase },
    description: agentId,
    prompt: "",
    model: "",
    status,
    startedAt: new Date().toISOString(),
    endedAt: status === "running" ? null : new Date().toISOString(),
    toolCount: 0,
    tools: [],
    lastTool: null,
    lastText: null,
    result: null,
    warning: null,
  });

  it("follows the run's agents per phase, keeping the script folded", () => {
    const openPane = vi.fn();
    const value = {
      agents: [member("d1", "Draft", "completed"), member("v1", "Verify", "running")],
      workflowRuns: { toolu_wf: { taskId: "wfx", name: "issue-drafts", summary: "Draft five issues" } },
      backgroundTasks: [task],
      openPane,
    };
    const { container, getByText } = render(
      wrap(
        <BackgroundAgentsContext.Provider value={value}>
          <ToolCard tool={tool} result={launched} />
        </BackgroundAgentsContext.Provider>,
        { toolKey: "claude" },
      ),
    );
    const text = () => container.textContent ?? "";
    expect(text()).toContain("issue-drafts");
    expect(text()).toContain("1 of 2 agents done");
    // The call returned at launch, but the run goes on.
    expect(text()).toContain("running");
    expect(text()).not.toContain("Draft five issues");
    fireEvent.click(container.querySelector("button")!);
    expect(text()).toContain("Draft five issues");
    expect(text()).toContain("Draft1 done");
    expect(text()).toContain("Verify1 running · 0 done");
    expect(text()).toContain("await agent");
    fireEvent.click(getByText("Open Background"));
    expect(openPane).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["before its first agent", [], [task], false, true],
    ["between phases", [member("d1", "Draft", "completed")], [task], false, true],
    ["once its task ends", [member("d1", "Draft", "completed")], [{ ...task, status: "completed" }], false, false],
    ["after it finished, while a later task reuses its id", [], [task], true, false],
  ] as const)("follows the run's task %s", (_label, agents, backgroundTasks, finished, running) => {
    const value = {
      agents: [...agents],
      workflowRuns: { toolu_wf: { taskId: "wfx", name: "issue-drafts", summary: null, finished } },
      backgroundTasks: [...backgroundTasks] as BackgroundTask[],
    };
    const { container } = render(
      wrap(
        <BackgroundAgentsContext.Provider value={value}>
          <ToolCard tool={tool} result={launched} />
        </BackgroundAgentsContext.Provider>,
        { toolKey: "claude" },
      ),
    );
    expect(container.textContent).toContain("issue-drafts");
    expect(container.textContent?.includes("running")).toBe(running);
  });

  it.each([
    ["its last agent ended", [{ ...member("d1", "Draft", "completed"), endedAt: "2026-10-30T10:00:10Z" }]],
    ["it had no agents", []],
  ] as const)("times a run opened after it finished by its task even when %s", (_label, agents) => {
    // The replay window holds neither its launch nor its finish; only the
    // daemon's state and the history rows know the run.
    const state = applyReducedState(emptyAcpState(), {
      agent: "claude",
      model: null,
      mode: "Default",
      current_plan: null,
      in_flight_tool: null,
      pending_approvals: [],
      pending_elicitations: [],
      thinking: null,
      rate_limit: null,
      available_commands: [],
      available_modes: [],
      current_mode_id: null,
      turn_active: false,
      cancelling: false,
      compacting: false,
      workflow_runs: [
        { task_id: "wfx", tool_call_id: "toolu_wf", name: "drafts", finished: true, ended_at: "2026-10-30T10:01:00Z" },
      ],
    });
    const value = { agents: [...agents], workflowRuns: state.workflowRuns, backgroundTasks: state.backgroundTasks };
    const { container } = render(
      wrap(
        <BackgroundAgentsContext.Provider value={value}>
          <ToolCard
            tool={{ ...tool, started_at: "2026-10-30T10:00:00Z" }}
            result={{ ...launched, at: "2026-10-30T10:00:01Z" }}
          />
        </BackgroundAgentsContext.Provider>,
        { toolKey: "claude" },
      ),
    );
    expect(container.textContent).toContain("1m 0s");
  });

  it("names a run with no agents yet, and is the generic card for other agents", () => {
    // The "workflow" label, then the fallback run name.
    expect(renderCard(tool, launched, { toolKey: "claude" }).text()).toContain("workflowWorkflow");
    cleanup();
    expect(renderCard(tool, launched, { toolKey: "codex" }).text()).not.toContain("workflowWorkflow");
  });

  it("stays a workflow card when a permission start retitled it to the fallback name", () => {
    const retitled = makeToolCall({
      id: "toolu_wf",
      name: "tool call",
      raw_name: "Workflow",
      kind: "other",
      args_preview: args({ _aoe_title: "tool call", _aoe_raw_tool_name: "Workflow", script }),
    });
    expect(renderCard(retitled, launched, { toolKey: "claude" }).text()).toContain("workflowWorkflow");
  });

  it("says the script is being prepared until the call returns or a run appears", () => {
    expect(renderCard(tool, undefined, { toolKey: "claude" }).text()).toContain("Preparing workflow script");
    cleanup();
    expect(renderCard(tool, launched, { toolKey: "claude" }).text()).not.toContain("Preparing workflow script");
  });
});

describe("duration formatting", () => {
  it.each([
    [0, "0 ms"],
    [999, "999 ms"],
    [1000, "1.0s"],
    [4231, "4.2s"],
    [59_999, "60.0s"],
    [60_000, "1m 0s"],
    [90_000, "1m 30s"],
    [3_661_000, "61m 1s"],
  ])("formatDurationMs(%i) = %s", (ms, expected) => {
    expect(formatDurationMs(ms)).toBe(expected);
  });

  it.each([
    [45, "45s"],
    [180, "3m"],
    [194, "3m 14s"],
    [3600, "1h"],
    [4020, "1h 7m"],
    [2 * 86400, "2d"],
    [2 * 86400 + 4 * 3600, "2d 4h"],
  ])("formatDurationSeconds(%i) = %s", (s, expected) => {
    expect(formatDurationSeconds(s)).toBe(expected);
  });
});

describe("HighlightedBlock stale-content transitions (#3974)", () => {
  afterEach(() => {
    vi.mocked(highlightSnippet).mockReset();
    vi.mocked(highlightSnippet).mockResolvedValue(null);
    vi.mocked(peekHighlight).mockReset();
    vi.mocked(peekHighlight).mockReturnValue(undefined);
    shikiThemeRef.current = { theme: "dark-plus", appearance: "dark" };
  });

  const readCard = (path: string, body: string) =>
    wrap(
      <ToolCard
        tool={makeToolCall({ kind: "read", args_preview: args({ file_path: path }) })}
        result={makeCompletion({ text: body })}
      />,
    );

  it("keeps a mount-time cache hit while an uncached theme is pending", async () => {
    vi.mocked(peekHighlight).mockImplementation((_code, opts) =>
      opts?.theme === "dark-plus" ? '<pre class="shiki">theme A</pre>' : undefined,
    );
    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });

    const { container, rerender } = render(readCard("/tmp/a.rs", "fn main() {}"));
    fireEvent.click(container.querySelector("button")!);
    expect(container.textContent).toContain("theme A");

    shikiThemeRef.current = { theme: "light-plus", appearance: "light" };
    rerender(readCard("/tmp/a.rs", "fn main() {}"));
    await started.promise;
    expect(container.textContent).toContain("theme A");

    pending.resolve('<pre class="shiki">theme B</pre>');
    await waitFor(() => {
      expect(container.textContent).toContain("theme B");
    });
    expect(container.textContent).not.toContain("theme A");
  });

  it("keeps the second cached highlight while a third theme is pending", async () => {
    const code = "fn main() {}";
    const highlighted = (theme: string) => `<pre class="shiki" data-theme="${theme}">${code}</pre>`;
    const cached = new Map([
      ["dark-plus", highlighted("dark-plus")],
      ["light-plus", highlighted("light-plus")],
    ]);
    vi.mocked(peekHighlight).mockImplementation((_code, { theme }) => cached.get(theme));

    const { container, rerender } = render(readCard("/tmp/a.rs", code));
    fireEvent.click(container.querySelector("button")!);
    const renderedTheme = () => container.querySelector("pre.shiki")?.getAttribute("data-theme");
    expect(renderedTheme()).toBe("dark-plus");

    shikiThemeRef.current = { theme: "light-plus", appearance: "light" };
    rerender(readCard("/tmp/a.rs", code));
    expect(renderedTheme()).toBe("light-plus");

    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });
    shikiThemeRef.current = { theme: "github-dark", appearance: "dark" };
    rerender(readCard("/tmp/a.rs", code));
    await started.promise;
    expect(highlightSnippet).toHaveBeenLastCalledWith(code, {
      langHint: "rs",
      theme: "github-dark",
      appearance: "dark",
    });
    expect(renderedTheme()).toBe("light-plus");

    pending.resolve(highlighted("github-dark"));
    await waitFor(() => expect(renderedTheme()).toBe("github-dark"));
  });

  it("clears highlighted output when a reused read card's file becomes extensionless", async () => {
    vi.mocked(highlightSnippet).mockResolvedValueOnce('<pre class="shiki">highlighted rust</pre>');

    const { container, rerender } = render(readCard("/tmp/a.rs", "fn main() {}"));
    fireEvent.click(container.querySelector("button")!);

    await waitFor(() => {
      expect(container.querySelector("pre.shiki")).toBeTruthy();
    });

    vi.mocked(highlightSnippet).mockResolvedValueOnce(null);
    rerender(readCard("/tmp/README", "plain readme text"));

    expect(container.querySelector("pre.shiki")).toBeNull();
    expect(container.textContent).toContain("plain readme text");
    expect(container.textContent).not.toContain("fn main");
  });

  it("clears highlighted output when a reused read card's highlight rejects", async () => {
    vi.mocked(highlightSnippet).mockResolvedValueOnce('<pre class="shiki">highlighted rust</pre>');

    const { container, rerender } = render(readCard("/tmp/a.rs", "fn main() {}"));
    fireEvent.click(container.querySelector("button")!);

    await waitFor(() => {
      expect(container.querySelector("pre.shiki")).toBeTruthy();
    });

    vi.mocked(highlightSnippet).mockRejectedValueOnce(new Error("boom"));
    rerender(readCard("/tmp/b.rs", "fn other() {}"));

    await waitFor(() => {
      expect(container.textContent).toContain("fn other() {}");
    });
    expect(container.querySelector("pre.shiki")).toBeNull();
    expect(container.textContent).not.toContain("fn main");
  });

  it("ignores a late resolution from a superseded request (pending A \u2192 committed B \u2192 late A)", async () => {
    const pending = Promise.withResolvers<string | null>();
    const started = Promise.withResolvers<void>();
    vi.mocked(highlightSnippet).mockImplementationOnce(() => {
      started.resolve();
      return pending.promise;
    });

    const { html, text } = await renderWithLateResolution({
      a: readCard("/tmp/a.rs", "fn a() {}"),
      b: readCard("/tmp/README", "plain readme text"),
      requestStarted: started.promise,
      resolveStale: () => pending.resolve('<pre class="shiki">OLD_A</pre>'),
      // Expand the card so the highlighted body renders.
      afterMount: (host) => host.querySelector("button")!.dispatchEvent(new MouseEvent("click", { bubbles: true })),
    });

    expect(text).toContain("plain readme text");
    expect(html).not.toContain("OLD_A");
  });
});
