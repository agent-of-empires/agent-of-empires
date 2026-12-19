import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { formatToolResult, resolveMcpValue, toolKey } from "../src/mcp.ts";

test(
  "resolves literal and command MCP values and omits empty or failed ones",
  { timeout: 10000 },
  async () => {
    const dir = await mkdtemp(join(tmpdir(), "aoe-mcp-value-"));
    try {
      await writeFile(join(dir, "value.txt"), "from-cwd\n");
      assert.equal(await resolveMcpValue("plain value", dir), "plain value");
      assert.equal(
        await resolveMcpValue("!cat value.txt", dir),
        "from-cwd",
      );
      assert.equal(
        await resolveMcpValue("!printf ' Bearer %s  \\n' token", dir),
        "Bearer token",
      );
      assert.equal(await resolveMcpValue("!printf ''", dir), null);
      assert.equal(await resolveMcpValue("!exit 7", dir), null);
      const previousSecret = process.env.AOE_MCP_TEST_SECRET;
      process.env.AOE_MCP_TEST_SECRET = "must-not-leak";
      try {
        assert.equal(
          await resolveMcpValue(
            "!printf '%s' \"${AOE_MCP_TEST_SECRET:-safe}\"",
            dir,
          ),
          "safe",
        );
      } finally {
        if (previousSecret === undefined) delete process.env.AOE_MCP_TEST_SECRET;
        else process.env.AOE_MCP_TEST_SECRET = previousSecret;
      }
      assert.equal(
        await resolveMcpValue("!sleep 5", dir, 50),
        null,
        "a slow helper is bounded by the timeout",
      );
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  },
);

test(
  "resolves helper descendants when a command value times out",
  { timeout: 10000 },
  async () => {
    const dir = await mkdtemp(join(tmpdir(), "aoe-mcp-timeout-"));
    try {
      const pidFile = join(dir, "child.pid");
      assert.equal(
        await resolveMcpValue(
          `!sleep 30 & echo $! > "${pidFile}"; wait`,
          dir,
          1000,
        ),
        null,
      );
      const pid = Number((await readFile(pidFile, "utf8")).trim());
      assert.ok(Number.isInteger(pid) && pid > 0);
      const deadline = Date.now() + 2000;
      for (;;) {
        try {
          process.kill(pid, 0);
        } catch {
          break;
        }
        if (Date.now() > deadline) {
          assert.fail(`descendant ${pid} survived the timeout`);
        }
        await new Promise((resolve) => setTimeout(resolve, 20));
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  },
);

test("formatToolResult keeps structuredContent alongside text", () => {
  assert.equal(
    formatToolResult({
      content: [{ type: "text", text: "summary" }],
      structuredContent: { count: 2 },
    }),
    'summary\n{"count":2}',
  );
  assert.equal(
    formatToolResult({ content: [{ type: "text", text: "only" }] }),
    "only",
  );
  assert.equal(
    formatToolResult({ structuredContent: { count: 2 } }),
    '{"count":2}',
  );
});

test("toolKey sanitizes names, caps length, and suffixes collisions", () => {
  const taken: Record<string, unknown> = {};
  const first = toolKey("my.server", "do.thing", taken);
  assert.equal(first, "mcp__my_server__do_thing");
  taken[first] = true;
  assert.equal(
    toolKey("my.server", "do.thing", taken),
    "mcp__my_server__do_thing_2",
  );
  const long = toolKey("s", "t".repeat(100), {});
  assert.equal(long.length, 64);
  assert.match(long, /^[a-zA-Z0-9_-]{1,64}$/);
});
