import assert from "node:assert/strict";
import test from "node:test";
import { findSkillInvocation } from "../src/prompt.ts";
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
