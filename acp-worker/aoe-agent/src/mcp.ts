import { createHash } from "node:crypto";
import type * as acp from "@agentclientprotocol/sdk";
import {
	createMCPClient,
	type ListToolsResult,
	type MCPClient,
} from "@ai-sdk/mcp";
import { StdioMCPTransport } from "@ai-sdk/mcp/mcp-stdio";
import type { ToolSet } from "ai";

/** The prefix MCP tools carry so AoE renders MCP cards (see mcpClassify.ts). */
export const MCP_TOOL_PREFIX = "mcp__";

const MAX_TOOL_NAME_LENGTH = 64;
const MAX_TOOL_PAGES = 100;
const MCP_INIT_TIMEOUT_MS = 15_000;
const MCP_SETUP_TIMEOUT_MS = 20_000;
const MCP_CLEANUP_TIMEOUT_MS = 2_000;

/** The wire name: `mcp__<server>__<tool>`, safe for provider tool-name rules. */
export function mcpToolName(server: string, toolName: string): string {
	const raw = `${MCP_TOOL_PREFIX}${server}__${toolName}`;
	const safe = raw.replace(/[^A-Za-z0-9_-]/g, "_");
	if (safe.length <= MAX_TOOL_NAME_LENGTH) return safe;
	const hash = createHash("sha256").update(raw).digest("hex").slice(0, 8);
	return `${safe.slice(0, MAX_TOOL_NAME_LENGTH - hash.length - 1)}_${hash}`;
}

export interface McpAuthorizationRequest {
	server: string;
	tool: string;
	/** The provider-safe wire name exposed to the model. */
	name: string;
	input: unknown;
	toolCallId?: string;
	abortSignal?: AbortSignal;
}

export type AuthorizeMcpTool = (
	request: McpAuthorizationRequest,
) => Promise<boolean>;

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

async function closeClients(clients: readonly MCPClient[]): Promise<void> {
	if (clients.length === 0) return;
	const closing = Promise.allSettled(
		clients.map(async (client) => client.close()),
	);
	let timer: ReturnType<typeof setTimeout> | undefined;
	try {
		await Promise.race([
			closing,
			new Promise<void>((resolve) => {
				timer = setTimeout(resolve, MCP_CLEANUP_TIMEOUT_MS);
			}),
		]);
	} finally {
		if (timer !== undefined) clearTimeout(timer);
	}
}

async function listAllTools(
	client: MCPClient,
	signal: AbortSignal,
): Promise<ToolSet> {
	const definitions: ListToolsResult["tools"] = [];
	const cursors = new Set<string>();
	let cursor: string | undefined;
	for (let page = 0; ; page += 1) {
		if (page >= MAX_TOOL_PAGES) {
			throw new Error(`MCP tools pagination exceeded ${MAX_TOOL_PAGES} pages`);
		}
		const result = await client.listTools({
			params: cursor === undefined ? undefined : { cursor },
			options: {
				signal,
				timeout: MCP_INIT_TIMEOUT_MS,
				maxTotalTimeout: MCP_SETUP_TIMEOUT_MS,
			},
		});
		definitions.push(...result.tools);
		if (result.nextCursor == null) break;
		if (cursors.has(result.nextCursor)) {
			throw new Error("Repeated MCP tools pagination cursor");
		}
		cursors.add(result.nextCursor);
		cursor = result.nextCursor;
	}
	return client.toolsFromDefinitions({ tools: definitions });
}

function authorizeTool(
	definition: ToolSet[string],
	server: string,
	tool: string,
	name: string,
	authorize: AuthorizeMcpTool,
): ToolSet[string] {
	const execute = definition.execute;
	if (!execute) return definition;
	return {
		...definition,
		execute: async (
			input: unknown,
			options?: { toolCallId?: string; abortSignal?: AbortSignal },
		) => {
			const allowed = await authorize({
				server,
				tool,
				name,
				input,
				toolCallId: options?.toolCallId,
				abortSignal: options?.abortSignal,
			});
			if (!allowed) throw new Error(`MCP tool ${name} was not approved`);
			return execute(input, options as never);
		},
	} as ToolSet[string];
}

async function connectServer(
	server: acp.McpServer,
	cwd: string,
	authorize: AuthorizeMcpTool,
): Promise<{ client: MCPClient; tools: ToolSet } | null> {
	const controller = new AbortController();
	const timer = setTimeout(
		() =>
			controller.abort(
				new Error(
					`MCP server "${server.name}" setup timed out after ${MCP_SETUP_TIMEOUT_MS}ms`,
				),
			),
		MCP_SETUP_TIMEOUT_MS,
	);
	let client: MCPClient | undefined;
	try {
		client = await createMCPClient({
			transport: transportFor(server, cwd),
			clientName: "aoe-agent",
			version: "0.0.1",
			protocolVersionDiscovery: false,
			initializationOptions: {
				signal: controller.signal,
				timeout: MCP_INIT_TIMEOUT_MS,
				maxTotalTimeout: MCP_SETUP_TIMEOUT_MS,
			},
		});
		const definitions = await listAllTools(client, controller.signal);
		const tools: ToolSet = {};
		for (const [name, definition] of Object.entries(definitions)) {
			const prefixed = mcpToolName(server.name, name);
			if (prefixed in tools) continue;
			tools[prefixed] = authorizeTool(
				definition as ToolSet[string],
				server.name,
				name,
				prefixed,
				authorize,
			);
		}
		return { client, tools };
	} catch (err) {
		if (client) await closeClients([client]);
		process.stderr.write(
			`[aoe-agent] MCP server "${server.name}" failed: ${err}\n`,
		);
		return null;
	} finally {
		clearTimeout(timer);
	}
}

/**
 * Connect every server forwarded for the session in parallel and expose its
 * tools under `mcp__<server>__<tool>`. Each setup is bounded by one deadline;
 * one unreachable server is logged, closed and skipped so the rest of the
 * session still starts.
 */
export async function connectMcpServers(
	servers: readonly acp.McpServer[],
	cwd: string,
	authorize: AuthorizeMcpTool,
): Promise<McpSession> {
	const connected = await Promise.all(
		servers.map((server) => connectServer(server, cwd, authorize)),
	);
	const clients: MCPClient[] = [];
	const tools: ToolSet = {};
	for (const result of connected) {
		if (!result) continue;
		clients.push(result.client);
		for (const [name, definition] of Object.entries(result.tools)) {
			if (name in tools) continue;
			tools[name] = definition;
		}
	}
	return {
		tools,
		close: () => closeClients(clients),
	};
}
