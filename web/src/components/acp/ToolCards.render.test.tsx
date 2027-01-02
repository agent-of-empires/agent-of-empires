// @vitest-environment jsdom
// Shiki is mocked so HighlightedBlock renders a plain <pre> synchronously.

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
  getSnippetHighlighter: vi.fn().mockResolvedValue(null),
  langHintForPath: () => "",
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark-plus", appearance: "dark" }),
}));

vi.mock("../../hooks/useSkillIndex", () => ({
  useSkillIndex: () => ({ labelsByKey: new Map() }),
}));

import {
  type ActivityRow,
  type BackgroundAgent,
  type SubagentRecord,
  type ToolCall,
  type ToolOutputBlock,
} from "../../lib/acpTypes";
import { highlightSnippet } from "../../lib/snippetHighlighter";
import { asToolPresentation } from "../../lib/toolPresentation";
import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import type { FileRef, FileRefSession } from "../../lib/fileRef";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { BackgroundAgentsContext } from "./backgroundAgentsContext";
import { AsyncSubagentCard, SubagentCard, ToolGroupCard } from "./GroupToolCards";
import { TodoGroupCard } from "./TodoCards";
import { ToolCard } from "./ToolCards";
import { fixtures, makeCompletion, makeError, makeStopped, makeToolCall } from "./__fixtures__/toolCalls";

afterEach(() => {
  cleanup();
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
    ["presentation header", fixtures.monitor, undefined, {}, ["monitor", "errors in deploy.log", "persistent"], []],
    [
      "presentation header without a profile",
      fixtures.scheduleWakeup,
      undefined,
      { toolKey: "codex" },
      ["scheduled wakeup", "in 5m: checking deploy"],
      [],
    ],
    [
      "presentation summary",
      fixtures.sendMessage,
      undefined,
      {},
      ["send message", "ace246fde7e3ac073: Fix graph diff bug"],
      ["Follow-up fix details"],
    ],
    [
      "presentation fallback",
      makeToolCall({
        name: "CronList",
        kind: "other",
        tool_presentation: { icon: "calendar", label: "cron schedules", primary: "list active schedules" },
      }),
      undefined,
      {},
      ["cron schedules", "list active schedules"],
      [],
    ],
    // Only an "other" call draws a header; dedicated kinds keep their cards.
    [
      "presentation header on an execute call",
      makeToolCall({ name: "Run", kind: "execute", tool_presentation: { label: "deploy", primary: "prod" } }),
      undefined,
      {},
      [],
      ["deploy"],
    ],
    [
      "presentation header on an edit call",
      makeToolCall({ name: "Edit", kind: "edit", tool_presentation: { label: "deploy", primary: "prod" } }),
      undefined,
      {},
      [],
      ["deploy"],
    ],
    [
      "workflow role on an edit call",
      makeToolCall({ name: "Edit", kind: "edit", tool_presentation: { role: "workflow" } }),
      undefined,
      {},
      [],
      ["Preparing workflow script"],
    ],
    [
      "presentation error",
      fixtures.sendMessage,
      makeError({ text: "agent not found" }),
      {},
      ["send message", "tool failed", "agent not found"],
      [],
    ],
    // No hint, no special card: a tool with a familiar name is just a generic card.
    [
      "no presentation",
      makeToolCall({ name: "Monitor", kind: "other" }),
      undefined,
      { toolKey: "claude" },
      ["Monitor"],
      ["monitor", "background watch"],
    ],
    [
      "todo_list role",
      makeToolCall({
        name: "Anything",
        kind: "other",
        args_preview: args({ todos: [{ content: "Step one", status: "pending" }] }),
        tool_presentation: { role: "todo_list" },
      }),
      undefined,
      {},
      ["todos", "Step one"],
      [],
    ],
    // A start frame with no todos yet is not a clear.
    [
      "todo_list role without todos",
      makeToolCall({ name: "Anything", kind: "other", tool_presentation: { role: "todo_list" } }),
      undefined,
      {},
      ["Anything"],
      ["todos cleared"],
    ],
    [
      "workflow role",
      makeToolCall({ name: "Anything", kind: "other", tool_presentation: { role: "workflow" } }),
      undefined,
      {},
      ["workflow", "Preparing workflow script"],
      [],
    ],
    // An explicit role outranks the profile's todo opt-in.
    [
      "workflow role with a todos array under a todos profile",
      makeToolCall({
        name: "Anything",
        kind: "other",
        args_preview: args({ todos: [{ content: "Step one", status: "pending" }] }),
        tool_presentation: { role: "workflow" },
      }),
      undefined,
      { toolKey: "claude" },
      ["workflow"],
      ["Step one"],
    ],
  ])("%s", (_label, tool, result, opts, contains, excludes) => {
    const { text } = renderCard(tool, result, opts);
    for (const s of contains) expect(text()).toContain(s);
    for (const s of excludes) expect(text()).not.toContain(s);
  });
});

describe("presented card output", () => {
  it.each<["markdown" | undefined, ActivityRow, boolean]>([
    ["markdown", makeCompletion(), true],
    [undefined, makeCompletion(), false],
    ["markdown", makeStopped(), false],
    ["markdown", makeError(), false],
  ])("output_format %s with %j draws markdown: %s", (output_format, result, drawn) => {
    const tool = makeToolCall({
      kind: "other",
      args_preview: "{}",
      tool_presentation: asToolPresentation({ label: "Consult", output_format }),
    });
    const { container, text, toggle } = renderCard(tool, { ...result, text: "Use a **queue**." });
    if (result.kind !== "tool_error") toggle();
    expect(text()).toContain(drawn ? "Use a queue." : "Use a **queue**.");
    expect(container.querySelector("strong") !== null).toBe(drawn);
  });
});

describe("presentation icon", () => {
  it.each([
    ["clock", "lucide-clock"],
    ["no-such-icon", "lucide-wrench"],
  ])("renders %s as %s", (icon, cls) => {
    const { container } = renderCard(makeToolCall({ kind: "other", tool_presentation: { icon, label: "x" } }));
    expect(container.querySelector(`svg.${cls}`)).not.toBeNull();
  });
});

describe("withheld reply", () => {
  const note = "The agent did not share this reply.";
  it.each<[string, Partial<ToolCall>, string]>([
    ["presented", { kind: "other", tool_presentation: { label: "Consult" } }, "Consult"],
    ["search", { kind: "search", args_preview: args({ pattern: "TODO" }) }, "TODO"],
    ["think", { kind: "think", name: "Reasoning" }, "Reasoning"],
  ])("a collapsed %s card says so once and never counts it as output", (_name, fields, header) => {
    const { text } = renderCard(makeToolCall(fields), makeCompletion({ text: note, outputRedacted: true }));
    expect(text()).toContain(header);
    expect(text().split(note)).toHaveLength(2);
    expect(text()).not.toContain("1 match");
  });
});

describe("ToolCard expanded bodies", () => {
  it.each<[string, ToolCall, ActivityRow | undefined, RenderOpts, string[], string[]]>([
    ["bash output", fixtures.bash, makeCompletion({ text: "hello world\n" }), {}, ["hello world"], []],
    [
      "omitted input args",
      fixtures.scheduleWakeup,
      makeCompletion(),
      {},
      ["checking deploy", "300"],
      ["autonomous-loop"],
    ],
    [
      "monitor timeout chip and body",
      makeToolCall({
        name: "Monitor",
        args_preview: args({ description: "watch", command: "npm run build", timeout_ms: 90000 }),
        tool_presentation: { label: "monitor", primary: "watch", chips: ["1m 30s"] },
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

  /** Each table card's rows as `key=value`. */
  const cards = (block: Element) =>
    [...block.querySelectorAll('[data-testid="payload-fields"]')].map((card) =>
      [...card.querySelectorAll("dt")].map((dt) => `${dt.textContent}=${dt.nextElementSibling?.textContent}`),
    );

  it("puts short arguments together in one table card and renders a prose argument as markdown", () => {
    const { container } = open(ghTool, "done");
    const input = container.querySelector('[data-testid="tool-input"]')!;
    expect(cards(input)).toEqual([["owner=acme", "draft=true"]]);
    const section = input.querySelector('[data-testid="payload-section"]')!;
    expect(section.querySelector("h2")?.textContent).toBe("Why");
    expect(section.querySelector("strong")?.textContent).toBe("bold");
  });

  it("lays out JSON output like an input, a nested object as a titled card laid out the same, and shows the exact text under Raw", () => {
    const { container, getAllByRole } = open(
      ghTool,
      '{"number":7,"labels":["bug","web"],"head":{"ref":"main"},"draft":false}',
    );
    const output = container.querySelector('[data-testid="tool-output"]')!;
    expect(cards(output)).toEqual([["number=7", "labels=bugweb"], ["ref=main"], ["draft=false"]]);
    const head = output.querySelector('[data-testid="payload-group"]')!;
    expect(head.textContent).toBe("headrefmain");
    expect(cards(head)).toEqual([["ref=main"]]);
    expect([...output.querySelectorAll('[data-testid="value-pill"]')].map((n) => n.textContent)).toEqual([
      "bug",
      "web",
    ]);
    fireEvent.click(getAllByRole("button", { name: "Raw" }).at(-1)!);
    expect(output.textContent).toContain('{"number":7,"labels":["bug","web"],"head":{"ref":"main"},"draft":false}');
  });

  it("highlights a nested command, but leaves one too long to highlight cheaply as plain text", () => {
    const files = Array.from({ length: 5000 }, (_, i) => `src/file${i}.c`);
    vi.mocked(highlightSnippet).mockClear();
    const { container } = open(
      fixtures.mcp,
      JSON.stringify({ steps: [{ command: ["cc", "-c", "a.c"] }, { command: ["cc", ...files] }] }),
    );
    const highlighted = vi.mocked(highlightSnippet).mock.calls.map(([code]) => code);
    expect(highlighted).toContain("cc -c a.c");
    expect(highlighted.some((code) => code.includes("src/file4999.c"))).toBe(false);
    expect(container.querySelector('[data-testid="tool-output"]')?.textContent).toContain("src/file4999.c");
  });

  const patch = `diff --git a/message.txt b/message.txt
index 45cf141..c376d89 100644
--- a/message.txt
+++ b/message.txt
@@ -1 +1 @@
-left
+right`;

  const stat = " message.txt | 2 +-";
  const summary = " 1 file changed, 1 insertion(+), 1 deletion(-)";
  const commit =
    "commit b972787\nAuthor: A <a@example.org>\nDate:   Thu Dec 31 17:08:54 2026 +0100\n\n    Edit message";
  const mail =
    "From c66f9f7d4a7537e461961f41a9ce19c0d66884ed Mon Sep 17 00:00:00 2001\nSubject: [PATCH] Edit message\n\n";
  const example = "~~~sh\n$ git status\n";
  const preambles = [
    ["full stat", `${stat}\n${summary}`],
    ["dirstat", "  50.0% web/src/components/acp/\n  50.0% web/src/lib/"],
    ["short stat", summary],
    ["abbreviated stat", stat],
    ["numstat", "1\t1\tmessage.txt\n"],
    ["limited stat", `${stat}\n ...\n 2 files changed, 2 insertions(+), 2 deletions(-)`],
    ["commit metadata", commit],
    ["commit with literal backticks", `${commit}\n    \`\`\`\n`],
    ["oneline commit", "b972787 Edit message"],
    [
      "format-patch",
      `From 9851179dff2711021a571f029753975c0ddac7b2 Mon Sep 17 00:00:00 2001
From: A <a@example.org>
Subject: [PATCH] Edit message

---
${stat}
${summary}
`,
    ],
    ["format-patch with a fenced commit message", `${mail}${example}~~~\n\n---\n${stat}\n${summary}\n`],
    ["format-patch with an unclosed commit-message fence", `${mail}${example}---\n${stat}\n${summary}\n`],
    ["format-patch --no-stat with an unclosed fence", `${mail}${example}`],
    ["format-patch --no-stat with leading blank lines and an unclosed fence", `\n\n${mail}${example}`],
    ["format-patch with an earlier separator", `${mail}Notes\n---\n${example}---\n${stat}\n${summary}\n`],
    ["patch-with-raw", ":100644 100644 45cf141 c376d89 M\tmessage.txt\n"],
  ];

  it.each(preambles)("keeps a Skill patch in the diff view after %s", (_, prefix) => {
    const output = `${prefix}\n${patch}`;
    const { getByTestId, queryByRole } = open(fixtures.skill, output);
    const more = queryByRole("button", { name: /Show \d+ more lines?/ });
    if (more) fireEvent.click(more);
    expect(getByTestId("tool-output").querySelector("pre")?.textContent).toContain("-left\n+right");
    expect(highlightSnippet).toHaveBeenCalledWith(output, expect.objectContaining({ langHint: "diff" }));
  });

  it.each(preambles)("keeps fenced %s and patch inside the Skill's markdown", (_, prefix) => {
    const { getByTestId } = open(fixtures.skill, "````diff\n" + prefix + "\n\n" + patch + "\n````\n\n**Example**");
    const markdown = getByTestId("tool-markdown");
    expect(markdown.querySelector("strong")?.textContent).toBe("Example");
    expect(markdown.querySelector("pre")?.textContent).toContain("+right");
  });

  it.each([
    ["complete hunk and unindented closer", "@@ -1 +1 @@", "~~~"],
    ["complete hunk and indented closer", "@@ -1 +1 @@", " ~~~"],
    ["incomplete hunk and indented closer", "@@ -1,2 +1,3 @@", " ~~~"],
  ])("keeps a mail patch example in Markdown with a %s", (_, hunk, closer) => {
    const excerpt = patch.replace("@@ -1 +1 @@", hunk);
    const { getByTestId } = open(fixtures.skill, `${mail}~~~diff\n${excerpt}\n${closer}\n\n**Example**`);
    const markdown = getByTestId("tool-markdown");
    const code = markdown.querySelector("pre")?.textContent;
    expect(code).toContain("diff --git a/message.txt");
    expect(code).toContain("-left\n+right");
    expect(markdown.querySelector("pre ~ p strong")?.textContent).toBe("Example");
  });

  it("does not close a mail message fence on a hunk context line", () => {
    const output = `${mail}${example}\n${patch.replace("@@ -1 +1 @@", "@@ -1,2 +1,2 @@")}\n ~~~`;
    const { getByTestId } = open(fixtures.skill, output);
    expect(getByTestId("tool-output").querySelector("pre")?.textContent).toContain("-left\n+right\n ~~~");
    expect(highlightSnippet).toHaveBeenCalledWith(output, expect.objectContaining({ langHint: "diff" }));
  });

  const unified = patch.slice(patch.indexOf("--- a/"));

  it("highlights a raw unified diff after prose", () => {
    const output = `Suggested fix:\n\n${unified}`;
    const { getByTestId } = open(fixtures.skill, output);
    expect(getByTestId("tool-output").querySelector("pre")?.textContent).toContain("-left\n+right");
    expect(highlightSnippet).toHaveBeenCalledWith(output, expect.objectContaining({ langHint: "diff" }));
  });

  it("keeps a unified diff quoted across a Markdown separator", () => {
    const { getByTestId } = open(fixtures.skill, `Suggested fix:\n\n~~~diff\n---\n${unified}\n~~~\n\n**Example**`);
    const markdown = getByTestId("tool-markdown");
    expect(markdown.querySelector("pre")?.textContent).toContain("-left\n+right");
    expect(markdown.querySelector("strong")?.textContent).toBe("Example");
  });

  it("highlights a Git summary followed by a new-file patch", () => {
    const output = ` create mode 100644 web/src/lib/reorderTabs.ts

diff --git a/web/src/lib/reorderTabs.ts b/web/src/lib/reorderTabs.ts
new file mode 100644
index 0000000000..7c3b8d6cfe
--- /dev/null
+++ b/web/src/lib/reorderTabs.ts
@@ -0,0 +1,9 @@
+import { arrayMove } from "@dnd-kit/sortable";`;
    const { getByTestId } = open(fixtures.skill, output);
    expect(getByTestId("tool-output").querySelector("pre")?.textContent).toContain("+import { arrayMove }");
    expect(highlightSnippet).toHaveBeenCalledWith(output, expect.objectContaining({ langHint: "diff" }));
  });

  it("keeps a quoted patch inside a fence across an indented literal delimiter", () => {
    const { getByTestId } = open(fixtures.skill, commit + "\n\n```diff\n    ```\n" + patch + "\n```\n\n**Example**");
    const markdown = getByTestId("tool-markdown");
    const blocks = Array.from(markdown.querySelectorAll("pre"), (block) => block.textContent);
    expect(blocks).toContainEqual(expect.stringContaining("-left\n+right"));
    expect(markdown.querySelector("strong")?.textContent).toBe("Example");
  });

  it("does not scan past a fence after commit metadata", () => {
    const { getByTestId } = open(fixtures.skill, commit + "\n\n~~~diff\n" + patch + "\n~~~");
    expect(getByTestId("tool-markdown").textContent).toContain("+right");
  });

  it.each(["--cc", "--combined"])("keeps a Skill's git diff %s in the diff view", (flag) => {
    const patch = `diff ${flag} message.txt
index 45cf141,c376d89..20b117f
--- a/message.txt
+++ b/message.txt
@@@ -1,1 -1,1 +1,1 @@@
- left
 -right
++merged`;
    const { getByTestId } = open(fixtures.skill, patch);
    const output = getByTestId("tool-output");
    expect(output.querySelector("pre")?.textContent).toContain("++merged");
    expect(highlightSnippet).toHaveBeenCalledWith(patch, expect.objectContaining({ langHint: "diff" }));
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
  it("auto-opens a card that fails mid-stream, then respects the user's fold", () => {
    const { text, toggle, rerender } = renderCard(fixtures.bash);
    expect(text()).not.toContain("tool failed");
    rerender(wrap(<ToolCard tool={fixtures.bash} result={makeError({ text: "boom" })} />));
    expect(text()).toContain("tool failed");
    toggle();
    rerender(wrap(<ToolCard tool={fixtures.bash} result={makeError({ text: "boom again" })} />));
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

  it.each(["/icons/a.png", "https://raw.githubusercontent.com/o/r/main/a.png"])(
    "previews and enlarges the image at %s, and links it once the browser refuses it",
    (uri) => {
      const view = withOutput([{ kind: "image", mime_type: "image/png", uri }]);
      const name = "image (image/png)";
      const preview = view.getByRole("img", { name });
      expect(preview.getAttribute("src")).toBe(uri);
      expect(view.queryByRole("link", { name })).toBeNull();
      fireEvent.click(preview);
      expect(view.getByTestId("image-lightbox").querySelector("img")!.getAttribute("src")).toBe(uri);
      fireEvent.click(view.getByRole("button", { name: "Close image" }));

      fireEvent.error(view.getByRole("img", { name }));
      expect(view.container.querySelector("img")).toBeNull();
      expect(view.getByRole("link", { name }).getAttribute("href")).toBe(uri);
    },
  );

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

  it("counts failed children in the header and opens by default, as a failed card does", () => {
    const { container } = render(<ToolGroupCard items={mixed(true)} />);
    expect(container.textContent).toContain("1 error");
    expect(container.textContent).toContain("z.ts");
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
});

describe("AsyncSubagentCard", () => {
  const tool = makeToolCall({
    id: "task-async",
    kind: "think",
    args_preview: args({ description: "Map backend lifecycle" }),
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
});

describe("SubagentCard reading", () => {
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
});

describe("GenericToolCard", () => {
  it("keeps aoe bookkeeping keys out of a generic tool's input", () => {
    const tool = makeToolCall({
      name: "Frobnicate",
      kind: "other",
      args_preview: args({ _aoe_title: "Frobnicate", _aoe_started_at: "2026-01-01", real: "kept" }),
    });
    const { text, toggle } = renderCard(tool, makeCompletion({ text: "ok" }));
    toggle();
    expect(text()).toContain("kept");
    expect(text()).not.toContain("_aoe_");
    cleanup();
    // The header is a button only when the card can expand.
    expect(renderCard(tool).container.querySelector("button")).not.toBeNull();
    cleanup();
    const bare = renderCard({ ...tool, args_preview: args({ _aoe_title: "Frobnicate" }) });
    expect(bare.container.querySelector("button")).toBeNull();
  });
});

describe("HighlightedBlock stale-content transitions (#3974)", () => {
  afterEach(() => {
    vi.mocked(highlightSnippet).mockReset();
    vi.mocked(highlightSnippet).mockResolvedValue(null);
  });

  const readCard = (path: string, body: string) =>
    wrap(
      <ToolCard
        tool={makeToolCall({ kind: "read", args_preview: args({ file_path: path }) })}
        result={makeCompletion({ text: body })}
      />,
    );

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
});
