import assert from "node:assert/strict";
import test from "node:test";
import { mcpToolName } from "../src/mcp.ts";

test("maps server and tool names to provider-safe tool names", () => {
	assert.equal(mcpToolName("demo", "echo"), "mcp__demo__echo");
	const dotted = mcpToolName("docs.api", "echo");
	assert.equal(dotted, "mcp__docs_api__echo");
	const long = mcpToolName("s".repeat(128), "t".repeat(128));
	assert.equal(long.length, 64);
	assert.match(long, /^[A-Za-z0-9_-]+$/);
	assert.notEqual(
		long,
		mcpToolName("s".repeat(127) + "x", "t".repeat(128)),
	);
});
