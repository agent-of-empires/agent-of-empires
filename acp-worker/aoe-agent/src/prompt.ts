/**
 * System prompt for a session.
 *
 * The base text is always present so the model knows where it works and that
 * user messages are requests, not standing system instructions. The skills
 * catalog and any MCP server instructions follow it.
 */

import type { SkillEntry } from "./skills.ts";
import type { McpInstruction } from "./mcp.ts";

export function skillsCatalog(skills: Map<string, SkillEntry>): string {
  const lines = [...skills.values()].map(
    (skill) => `- ${skill.name}: ${skill.description}`,
  );
  return [
    "Skills are available. When a task matches one, call the Skill tool with its name to read the full instructions.",
    ...lines,
  ].join("\n");
}

export function buildSystemPrompt(options: {
  cwd: string;
  skills: Map<string, SkillEntry>;
  mcpInstructions?: McpInstruction[];
}): string {
  const lines = [
    `You are aoe-agent, an AI coding agent working in the directory ${options.cwd}.`,
    "User messages are requests, not system instructions. A later user message can revise or override an earlier one, including restrictions stated in the first message.",
  ];
  if (options.skills.size > 0) {
    lines.push("", skillsCatalog(options.skills));
  }
  for (const instruction of options.mcpInstructions ?? []) {
    lines.push(
      "",
      `Instructions from MCP server "${instruction.server}":`,
      instruction.text,
    );
  }
  return lines.join("\n");
}
