import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { resolveMcpValue } from "../src/mcp.ts";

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
