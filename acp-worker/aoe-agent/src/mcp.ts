import type * as acp from "@agentclientprotocol/sdk";
import { createMCPClient, type MCPClient } from "@ai-sdk/mcp";
import { StdioMCPTransport } from "@ai-sdk/mcp/mcp-stdio";
import type { ToolSet } from "ai";

/** The prefix MCP tools carry so AoE renders MCP cards (see mcpClassify.ts). */
export const MCP_TOOL_PREFIX = "mcp__";

/** The wire name: `mcp__<server>__<tool>`. */
export function mcpToolName(server: string, toolName: string): string {
	return `${MCP_TOOL_PREFIX}${server}__${toolName}`;
}

export interface McpSession {
	tools: ToolSet;
	close: () => Promise<void>;
}

function headersOf(
	headers: acp.McpServerHttp["headers"] | undefined,
): Record<string, string> {
	return Object.fromEntries((headers ?? []).map((h) => [h.name, h.value]));
}

function transportFor(server: acp.McpServer, cwd: string) {
	if ("type" in server && server.type === "http") {
		return {
			type: "http" as const,
			url: server.url,
			headers: headersOf(server.headers),
		};
	}
	if ("type" in server && server.type === "sse") {
		return {
			type: "sse" as const,
			url: server.url,
			headers: headersOf(server.headers),
		};
	}
	const env: Record<string, string> = {};
	for (const variable of server.env ?? []) env[variable.name] = variable.value;
	return new StdioMCPTransport({
		command: server.command,
		args: server.args ?? [],
		env,
		cwd,
	});
}

/**
 * Connect every server forwarded for the session and expose its tools under
 * `mcp__<server>__<tool>`. One unreachable server is logged and skipped so the
 * rest of the session still starts.
 */
export async function connectMcpServers(
	servers: readonly acp.McpServer[],
	cwd: string,
): Promise<McpSession> {
	const clients: MCPClient[] = [];
	const tools: ToolSet = {};
	for (const server of servers) {
		try {
			const client = await createMCPClient({
				transport: transportFor(server, cwd),
				clientName: "aoe-agent",
				version: "0.0.1",
				protocolVersionDiscovery: false,
				initializationOptions: { timeout: 15_000, maxTotalTimeout: 20_000 },
			});
			clients.push(client);
			const serverTools = await client.tools();
			for (const [name, definition] of Object.entries(serverTools)) {
				const prefixed = mcpToolName(server.name, name);
				if (prefixed in tools) continue;
				tools[prefixed] = definition as ToolSet[string];
			}
		} catch (err) {
			process.stderr.write(
				`[aoe-agent] MCP server "${server.name}" failed: ${err}\n`,
			);
		}
	}
	return {
		tools,
		close: async () => {
			await Promise.allSettled(clients.map((client) => client.close()));
		},
	};
}
