import { expect, it } from "vitest";
import { classifyMcp } from "./mcpClassify";
import type { ToolCall } from "./acpTypes";
import { CLAUDE_PROFILE } from "./__tests__/agentProfileFixtures";

function tool(name: string, args: Record<string, unknown> = {}): ToolCall {
  return { id: "tc-1", name, kind: "other", args_preview: JSON.stringify(args), started_at: "2026-01-01T00:00:00Z" };
}

it("classifyMcp reads server: tool titles by the profile's separator, and none of Claude's other titles", () => {
  const hits: [string, string, string][] = [
    ["aoe: send", "aoe", "send"],
    ["aoe: request_link", "aoe", "request_link"],
    ["sentry: find_issues", "sentry", "find_issues"],
    ["capi-shell-mcp: exec_in_cluster_readonly", "capi-shell-mcp", "exec_in_cluster_readonly"],
    ["claude_ai_HubSpot: get_user_details", "claude_ai_HubSpot", "get_user_details"],
    ["_acme_tools: run", "_acme_tools", "run"],
  ];
  for (const [title, server, verb] of hits) {
    expect(classifyMcp(tool(title), CLAUDE_PROFILE), title).toEqual({ isMcp: true, server, verb });
  }
  // Titles claude-agent-acp gives its own tools, and a question shown as the title.
  const misses: [string, string][] = [
    ["Load skill: tdd", "other"],
    ["Create task: fix the build", "think"],
    ["Update task: done", "think"],
    ["Approve Plan", "other"],
    ["Asking for your input", "other"],
    ["Deploy now: are you sure?", "other"],
    ["Read src/main.rs", "read"],
    ["Fetch https://example.com/a:b", "fetch"],
    ['Search "foo: bar"', "fetch"],
    ["Explore: auth flow", "think"],
    ["Explore: auth", "think"],
    ["echo: hi", "execute"],
    ["kind: Deployment", "execute"],
    ["cat <<EOF\nkind: Deployment\nEOF", "execute"],
    ["aoe: ", "other"],
    [": send", "other"],
    ["aoe: send now", "other"],
    ["aoe: send: twice", "other"],
    ["-x: send", "other"],
  ];
  for (const [title, kind] of misses) {
    expect(classifyMcp({ ...tool(title), kind }, CLAUDE_PROFILE).isMcp, title).toBe(false);
  }
  const question = tool("Status: ready", { questions: [{ question: "Status: ready", options: [] }] });
  expect(classifyMcp(question, CLAUDE_PROFILE).isMcp).toBe(false);
  expect(classifyMcp(tool("Status: ready"), CLAUDE_PROFILE).isMcp).toBe(true);
  const survey = tool("survey: ask", { questions: ["deployment status", { question: "Ready?" }] });
  expect(classifyMcp(survey, CLAUDE_PROFILE)).toEqual({ isMcp: true, server: "survey", verb: "ask" });
  const cut = `${JSON.stringify({ questions: [{ question: "Status: ready", options: ["x".repeat(64)] }] }).slice(0, 60)}…`;
  expect(classifyMcp({ ...tool("Status: ready"), args_preview: cut }, CLAUDE_PROFILE).isMcp).toBe(false);
  expect(classifyMcp({ ...tool("survey: ask"), args_preview: `{"questions":["a` }, CLAUDE_PROFILE).isMcp).toBe(true);
  const nested = `{"metadata":{"question":"survey: ask"},"payload":"${"x".repeat(64)}`;
  expect(classifyMcp({ ...tool("survey: ask"), args_preview: nested }, CLAUDE_PROFILE).isMcp).toBe(true);
});
