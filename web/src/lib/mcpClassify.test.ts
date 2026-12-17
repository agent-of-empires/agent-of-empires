import { expect, it } from "vitest";
import { classifyMcp, humanizeServer, humanizeVerb } from "./mcpClassify";
import type { ToolCall } from "./acpTypes";
import { CLAUDE_PROFILE, makeAgentProfile } from "./__tests__/agentProfileFixtures";

function tool(name: string, args: Record<string, unknown> = {}): ToolCall {
  return { id: "tc-1", name, kind: "other", args_preview: JSON.stringify(args), started_at: "2026-01-01T00:00:00Z" };
}

it("classifyMcp splits mcp__server__verb names and rejects everything else", () => {
  const cases: [ToolCall, { server: string; verb: string } | null][] = [
    [tool("mcp__sentry__get_sentry_resource"), { server: "sentry", verb: "get_sentry_resource" }],
    [tool("mcp__claude_ai_HubSpot__get_user_details"), { server: "claude_ai_HubSpot", verb: "get_user_details" }],
    [tool("mcp__db-toolbox-preprod__preprod_dbsize"), { server: "db-toolbox-preprod", verb: "preprod_dbsize" }],
    [tool("", { _aoe_title: "mcp__sentry__find_issues" }), { server: "sentry", verb: "find_issues" }],
    ...["Bash", "", "aoe: send", "mcp__sentry", "mcp____foo", "mcp__sentry__"].map((n): [ToolCall, null] => [
      tool(n),
      null,
    ]),
  ];
  for (const [t, expected] of cases) {
    const r = classifyMcp(t);
    expect(r.isMcp ? { server: r.server, verb: r.verb } : null, t.name || t.args_preview).toEqual(expected);
  }
});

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

it("classifyMcp parses titles only with a declared separator, and with the one declared", () => {
  expect(classifyMcp(tool("aoe: send"), makeAgentProfile()).isMcp).toBe(false);
  expect(classifyMcp(tool("aoe: send"), makeAgentProfile({ mcp_title_separator: null })).isMcp).toBe(false);
  const piped = makeAgentProfile({ mcp_title_separator: " | " });
  expect(classifyMcp(tool("sentry | find_issues"), piped)).toEqual({
    isMcp: true,
    server: "sentry",
    verb: "find_issues",
  });
  expect(classifyMcp(tool("sentry: find_issues"), piped).isMcp).toBe(false);
});

it("humanizes server and verb names", () => {
  expect(humanizeServer("sentry")).toBe("Sentry");
  expect(humanizeServer("db-toolbox-preprod")).toBe("Db Toolbox Preprod");
  expect(humanizeServer("claude_ai_HubSpot")).toBe("Claude Ai HubSpot");
  expect(humanizeVerb("get_sentry_resource")).toBe("Get sentry resource");
  expect(humanizeVerb("whoami")).toBe("Whoami");
});
