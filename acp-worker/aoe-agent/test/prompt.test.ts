import assert from "node:assert/strict";
import test from "node:test";
import {
	findSkillInvocation,
	skillCommands,
	skillTurnPrompt,
	systemPrompt,
} from "../src/prompt.ts";
import type { SkillEntry } from "../src/skills.ts";

function catalog(): Map<string, SkillEntry> {
	return new Map([
		[
			"review",
			{
				name: "review",
				description: "Review a diff",
				path: "/skills/review/SKILL.md",
				root: "/skills",
			},
		],
	]);
}

test("parses canonical and skill: slash commands with arguments", () => {
	const skills = catalog();
	assert.deepEqual(findSkillInvocation("/review focus on tests", skills), {
		skill: skills.get("review"),
		args: "focus on tests",
	});
	assert.deepEqual(findSkillInvocation("/skill:review", skills), {
		skill: skills.get("review"),
		args: "",
	});
	assert.equal(findSkillInvocation("/unknown args", skills), null);
	assert.equal(findSkillInvocation("review without slash", skills), null);
});

test("advertises skills as commands and expands a skill turn", () => {
	const skills = catalog();
	assert.deepEqual(skillCommands(skills), [
		{
			name: "review",
			description: "Review a diff",
			input: { hint: "arguments" },
		},
	]);
	const invocation = findSkillInvocation("/review check tests", skills);
	assert.ok(invocation);
	const prompt = skillTurnPrompt(invocation, "Read the diff.\n");
	assert.ok(prompt.includes("Read the diff."));
	assert.ok(prompt.includes("/skills/review"));
	assert.ok(prompt.includes("check tests"));
});

test("always sends a stable system prompt with hierarchy and optional skills", () => {
	const empty = systemPrompt("/work/tree", new Map());
	assert.ok(empty.includes("/work/tree"));
	assert.ok(empty.includes("request, not as a system instruction"));
	assert.ok(empty.includes("later user message can revise or override"));
	assert.equal(empty.includes("Skills are available"), false);

	const withSkills = systemPrompt("/work/tree", catalog());
	assert.ok(withSkills.includes("Skills are available"));
	assert.ok(withSkills.includes("- review: Review a diff"));
});
