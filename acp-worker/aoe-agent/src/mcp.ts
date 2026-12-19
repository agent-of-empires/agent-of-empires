/**
 * MCP client connections for the bundled adapter.
 *
 * Connects the servers AoE forwards in `session/new` and `session/load`.
 * Each server is independent: a slow or broken server is logged and skipped
 * so the session still starts with the tools it could reach.
 */

import { spawn } from "node:child_process";
import type * as acp from "@agentclientprotocol/sdk";
import { jsonSchema, tool, type ToolSet } from "ai";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import type { Transport } from "@modelcontextprotocol/sdk/shared/transport.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { SSEClientTransport } from "@modelcontextprotocol/sdk/client/sse.js";

/** How long one MCP server may take to connect and list its tools. */
export const MCP_CONNECT_TIMEOUT_MS = 10_000;

/** How long one `!command` MCP config value may take to resolve. */
export const MCP_VALUE_TIMEOUT_MS = 10_000;

export interface McpInstruction {
  server: string;
  text: string;
}

export interface McpConnection {
  /** Every server's tools keyed by `mcp__<server>__<tool>`. */
  tools: ToolSet;
  instructions: McpInstruction[];
  close: () => Promise<void>;
}

async function runShellValue(
  command: string,
  cwd: string,
  timeoutMs: number,
): Promise<string | null> {
  return await new Promise((resolve) => {
    let stdout = "";
    let done = false;
    let timer: NodeJS.Timeout | undefined;
    const finish = (value: string | null) => {
      if (done) return;
      done = true;
      if (timer) clearTimeout(timer);
      resolve(value);
    };
    let child: ReturnType<typeof spawn>;
    try {
      child = spawn("/bin/sh", ["-c", command], {
        cwd,
        stdio: ["ignore", "pipe", "ignore"],
      });
    } catch {
      resolve(null);
      return;
    }
    timer = setTimeout(() => {
      child.kill("SIGKILL");
      finish(null);
    }, timeoutMs);
    child.stdout?.on("data", (chunk: Buffer) => {
      if (stdout.length < 1024 * 1024) stdout += chunk.toString("utf8");
    });
    child.on("error", () => finish(null));
    child.on("close", (code) => {
      if (code !== 0) {
        finish(null);
        return;
      }
      const trimmed = stdout.trim();
      finish(trimmed.length > 0 ? trimmed : null);
    });
  });
}

/**
 * Resolve one MCP header or env value. A value starting with `!` runs the
 * remainder through `/bin/sh -c`; failures and empty output omit the entry.
 * Other values are returned unchanged.
 */
export async function resolveMcpValue(
  value: string,
  cwd: string,
  timeoutMs: number = MCP_VALUE_TIMEOUT_MS,
): Promise<string | null> {
  if (!value.startsWith("!")) return value;
  return await runShellValue(value.slice(1), cwd, timeoutMs);
}

async function resolveEntries(
  entries: Array<{ name: string; value: string }>,
  cwd: string,
  timeoutMs: number,
): Promise<Record<string, string>> {
  const resolved = await Promise.all(
    entries.map(async (entry) => ({
      name: entry.name,
      value: await resolveMcpValue(entry.value, cwd, timeoutMs),
    })),
  );
  const result: Record<string, string> = {};
  for (const entry of resolved) {
    if (entry.value !== null) result[entry.name] = entry.value;
  }
  return result;
}

async function createTransport(
  server: acp.McpServer,
  cwd: string,
  timeoutMs: number,
): Promise<Transport> {
  if ("command" in server) {
    const env: Record<string, string> = {};
    for (const [name, value] of Object.entries(process.env)) {
      if (value !== undefined) env[name] = value;
    }
    const resolved = await resolveEntries(server.env ?? [], cwd, timeoutMs);
    Object.assign(env, resolved);
    return new StdioClientTransport({
      command: server.command,
      args: server.args ?? [],
      env,
    });
  }
  const headers = await resolveEntries(server.headers ?? [], cwd, timeoutMs);
  if (server.type === "sse") {
    return new SSEClientTransport(new URL(server.url), {
      requestInit: { headers },
    });
  }
  return new StreamableHTTPClientTransport(new URL(server.url), {
    requestInit: { headers },
  });
}

async function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  label: string,
): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(
          () => reject(new Error(`${label} timed out after ${timeoutMs}ms`)),
          timeoutMs,
        );
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

/** Readable text for an MCP tool result, covering text and resource blocks. */
export function formatToolResult(result: unknown): string {
  if (result && typeof result === "object") {
    const record = result as Record<string, unknown>;
    if (Array.isArray(record.content)) {
      const parts = record.content.map((item) => {
        if (!item || typeof item !== "object") return String(item);
        const block = item as Record<string, unknown>;
        if (block.type === "text" && typeof block.text === "string") {
          return block.text;
        }
        if (
          block.type === "resource" &&
          block.resource &&
          typeof block.resource === "object"
        ) {
          const resource = block.resource as Record<string, unknown>;
          if (typeof resource.text === "string") return resource.text;
          if (typeof resource.uri === "string") return resource.uri;
        }
        if (block.type === "resource_link") {
          return [block.name, block.uri]
            .filter((value): value is string => typeof value === "string")
            .join(" ");
        }
        return JSON.stringify(block);
      });
      const text = parts.filter((part) => part.length > 0).join("\n");
      if (text.length > 0) return text;
    }
    if (record.structuredContent !== undefined) {
      return JSON.stringify(record.structuredContent);
    }
  }
  if (typeof result === "string") return result;
  return JSON.stringify(result ?? null);
}

function buildMcpTool(
  client: Client,
  serverName: string,
  name: string,
  description: string | undefined,
  inputSchema: Record<string, unknown>,
) {
  return tool({
    description:
      description ?? `MCP tool ${name} from server ${serverName}.`,
    inputSchema: jsonSchema(
      (inputSchema && typeof inputSchema === "object"
        ? inputSchema
        : { type: "object", properties: {} }) as Parameters<typeof jsonSchema>[0],
    ),
    execute: async (input) => {
      const result = await client.callTool({
        name,
        arguments: (input ?? {}) as Record<string, unknown>,
      });
      const text = formatToolResult(result);
      if (
        result &&
        typeof result === "object" &&
        (result as { isError?: unknown }).isError === true
      ) {
        throw new Error(text || `MCP tool ${name} reported an error`);
      }
      return text;
    },
  });
}

async function connectServer(
  server: acp.McpServer,
  cwd: string,
  timeoutMs: number,
): Promise<{
  tools: ToolSet;
  instructions: McpInstruction | null;
  close: () => Promise<void>;
} | null> {
  const client = new Client(
    { name: "aoe-agent", version: "0.0.1" },
    { capabilities: {} },
  );
  let transport: Transport | null = null;
  const close = async () => {
    await client.close().catch(() => undefined);
    if (transport) await transport.close().catch(() => undefined);
  };
  try {
    const tools = await withTimeout(
      (async () => {
        transport = await createTransport(server, cwd, timeoutMs);
        await client.connect(transport);
        const built: ToolSet = {};
        let cursor: string | undefined;
        do {
          const listed = await client.listTools(
            cursor ? { cursor } : undefined,
          );
          for (const entry of listed.tools) {
            const schema = (entry.inputSchema ??
              { type: "object", properties: {} }) as Record<string, unknown>;
            built[`mcp__${server.name}__${entry.name}`] = buildMcpTool(
              client,
              server.name,
              entry.name,
              entry.description,
              schema,
            );
          }
          const next = (listed as { nextCursor?: unknown }).nextCursor;
          cursor = typeof next === "string" && next.length > 0 ? next : undefined;
        } while (cursor);
        return built;
      })(),
      timeoutMs,
      `MCP server ${server.name}`,
    );
    const raw = client.getInstructions();
    const instructions =
      typeof raw === "string" && raw.trim().length > 0
        ? { server: server.name, text: raw.trim() }
        : null;
    return { tools, instructions, close };
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    process.stderr.write(
      `[aoe-agent] MCP server ${server.name} failed: ${message}\n`,
    );
    await close();
    return null;
  }
}

/**
 * Connect all servers in parallel. A failing server is logged to stderr and
 * skipped, so this always resolves.
 */
export async function connectMcpServers(
  servers: acp.McpServer[],
  cwd: string,
  timeoutMs: number = MCP_CONNECT_TIMEOUT_MS,
): Promise<McpConnection> {
  const results = await Promise.all(
    servers.map((server) => connectServer(server, cwd, timeoutMs)),
  );
  const tools: ToolSet = {};
  const instructions: McpInstruction[] = [];
  const closers: Array<() => Promise<void>> = [];
  for (const result of results) {
    if (!result) continue;
    Object.assign(tools, result.tools);
    if (result.instructions) instructions.push(result.instructions);
    closers.push(result.close);
  }
  return {
    tools,
    instructions,
    close: async () => {
      await Promise.allSettled(closers.map((close) => close()));
    },
  };
}
