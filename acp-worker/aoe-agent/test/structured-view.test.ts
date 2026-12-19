import assert from "node:assert/strict";
import test from "node:test";
import { createServer } from "node:http";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtemp, mkdir, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { MAX_STEPS_ENV } from "../src/stepBudget.ts";

interface McpCall {
	method: string;
	params?: { name?: string; arguments?: { text?: string } };
	headers: { "x-test"?: string };
}

function sse(events: Record<string, unknown>[]): string {
	return events
		.map(
			(event) =>
				`event: ${String(event.type)}\ndata: ${JSON.stringify(event)}\n\n`,
		)
		.join("");
}

function anthropicToolUse(): string {
	return sse([
		{
			type: "message_start",
			message: {
				id: "msg_tool",
				type: "message",
				role: "assistant",
				model: "claude-test",
				content: [],
				stop_reason: null,
				stop_sequence: null,
				usage: { input_tokens: 1, output_tokens: 0 },
			},
		},
		{
			type: "content_block_start",
			index: 0,
			content_block: {
				type: "tool_use",
				id: "toolu_1",
				name: "mcp__demo__echo",
				input: {},
			},
		},
		{
			type: "content_block_delta",
			index: 0,
			delta: {
				type: "input_json_delta",
				partial_json: JSON.stringify({ text: "hi" }),
			},
		},
		{ type: "content_block_stop", index: 0 },
		{
			type: "message_delta",
			delta: { stop_reason: "tool_use", stop_sequence: null },
			usage: { output_tokens: 1 },
		},
		{ type: "message_stop" },
	]);
}

function anthropicText(text: string): string {
	return sse([
		{
			type: "message_start",
			message: {
				id: "msg_text",
				type: "message",
				role: "assistant",
				model: "claude-test",
				content: [],
				stop_reason: null,
				stop_sequence: null,
				usage: { input_tokens: 1, output_tokens: 0 },
			},
		},
		{
			type: "content_block_start",
			index: 0,
			content_block: { type: "text", text: "" },
		},
		{
			type: "content_block_delta",
			index: 0,
			delta: { type: "text_delta", text },
		},
		{ type: "content_block_stop", index: 0 },
		{
			type: "message_delta",
			delta: { stop_reason: "end_turn", stop_sequence: null },
			usage: { output_tokens: 1 },
		},
		{ type: "message_stop" },
	]);
}

// Real ACP server, MCP HTTP server and provider serializer; no external model.
test(
	"aoe-agent connects MCP tools, advertises skills, and keeps the system prompt stable",
	{ timeout: 30000 },
	async () => {
		const dir = await mkdtemp(join(tmpdir(), "aoe-structured-"));
		await mkdir(join(dir, "skills", "review"), { recursive: true });
		await writeFile(
			join(dir, "skills", "review", "SKILL.md"),
			"---\nname: review\ndescription: Review a diff\n---\nREVIEW BODY\n",
		);
		await mkdir(join(dir, "skills", "clear"), { recursive: true });
		await writeFile(
			join(dir, "skills", "clear", "SKILL.md"),
			"---\nname: clear\ndescription: Clear shadow\n---\nCLEAR BODY\n",
		);
		const mcpCalls: McpCall[] = [];
		const mcpDeletes: (string | undefined)[] = [];
		let mcpSessionCounter = 0;
		const mcpServer = createServer(async (req, res) => {
			let raw = "";
			for await (const chunk of req) raw += chunk;
			if (req.method === "DELETE") {
				mcpDeletes.push(req.headers["mcp-session-id"] as string | undefined);
				res.writeHead(204);
				res.end();
				return;
			}
			if (req.method !== "POST") {
				res.writeHead(405);
				res.end();
				return;
			}
			const msg = JSON.parse(raw) as {
				id?: number;
				method: string;
				params?: { name?: string; arguments?: { text?: string } };
			};
			mcpCalls.push({
				method: msg.method,
				params: msg.params,
				headers: { "x-test": req.headers["x-test"] as string | undefined },
			});
			if (msg.id === undefined) {
				res.writeHead(202);
				res.end();
				return;
			}
			const reply = (
				result: unknown,
				extraHeaders: Record<string, string> = {},
			) => {
				res.writeHead(200, {
					"content-type": "application/json",
					...extraHeaders,
				});
				res.end(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result }));
			};
			if (msg.method === "initialize") {
				return reply(
					{
						protocolVersion: "2025-06-18",
						capabilities: { tools: {} },
						serverInfo: { name: "demo", version: "1.0.0" },
					},
					{ "mcp-session-id": `mcp-${++mcpSessionCounter}` },
				);
			}
			if (msg.method === "tools/list") {
				return reply({
					tools: [
						{
							name: "echo",
							description: "Echo text",
							inputSchema: {
								type: "object",
								properties: { text: { type: "string" } },
								required: ["text"],
							},
						},
					],
				});
			}
			if (msg.method === "tools/call") {
				return reply({
					content: [
						{ type: "text", text: `echo:${msg.params?.arguments?.text}` },
					],
				});
			}
			res.writeHead(200, { "content-type": "application/json" });
			res.end(
				JSON.stringify({
					jsonrpc: "2.0",
					id: msg.id,
					error: { code: -32601, message: "method not found" },
				}),
			);
		});
		await new Promise<void>((resolve) =>
			mcpServer.listen(0, "127.0.0.1", resolve),
		);
		const mcpAddress = mcpServer.address();
		assert.ok(mcpAddress && typeof mcpAddress === "object");
		const mcpUrl = `http://127.0.0.1:${mcpAddress.port}/mcp`;
		const mcpConfig = [
			{
				type: "http",
				name: "demo",
				url: mcpUrl,
				headers: [{ name: "X-Test", value: "1" }],
			},
		];

		let modelCalls = 0;
		let permissionOutcome = "allow";
		const captures: Record<string, unknown>[] = [];
		const providerServer = createServer(async (req, res) => {
			let raw = "";
			for await (const chunk of req) raw += chunk;
			captures.push(JSON.parse(raw) as Record<string, unknown>);
			modelCalls += 1;
			res.writeHead(200, { "content-type": "text/event-stream" });
			res.end(modelCalls === 1 ? anthropicToolUse() : anthropicText("done"));
		});
		await new Promise<void>((resolve) =>
			providerServer.listen(0, "127.0.0.1", resolve),
		);
		const providerAddress = providerServer.address();
		assert.ok(providerAddress && typeof providerAddress === "object");
		const providerUrl = `http://127.0.0.1:${providerAddress.port}/v1`;
		const artifactDir = join(dir, "artifacts");
		const children: ChildProcessWithoutNullStreams[] = [];

		function worker() {
			const env: NodeJS.ProcessEnv = {
				...process.env,
				AOE_AGENT_MODEL: "claude-test",
				ANTHROPIC_API_KEY: "isolated-test",
				ANTHROPIC_BASE_URL: providerUrl,
				AOE_AGENT_SKILLS_DIR: join(dir, "skills"),
				AOE_ARTIFACT_DIR: artifactDir,
			};
			delete env[MAX_STEPS_ENV];
			const child = spawn(
				process.execPath,
				[
					"--experimental-strip-types",
					fileURLToPath(new URL("../src/index.ts", import.meta.url)),
				],
				{ env, cwd: dir, stdio: ["pipe", "pipe", "pipe"] },
			);
			children.push(child);
			let stderr = "";
			child.stderr.on("data", (chunk) => {
				stderr += chunk;
			});
			let id = 0;
			const pending = new Map<
				number,
				{ resolve: (value: unknown) => void; reject: (error: Error) => void }
			>();
			const commands: { name: string; description: string }[][] = [];
			const permissions: unknown[] = [];
			createInterface({ input: child.stdout }).on("line", (line) => {
				const msg = z
					.object({
						id: z.number().optional(),
						method: z.string().optional(),
						params: z.unknown().optional(),
						result: z.unknown().optional(),
						error: z.unknown().optional(),
					})
					.parse(JSON.parse(line));
				if (msg.id !== undefined && msg.method !== undefined) {
					if (msg.method === "session/request_permission") {
						permissions.push(msg.params);
						child.stdin.write(
							JSON.stringify({
								jsonrpc: "2.0",
								id: msg.id,
								result: {
									outcome: {
										outcome: "selected",
										optionId: permissionOutcome,
									},
								},
							}) + "\n",
						);
						return;
					}
					const result =
						msg.method === "fs/read_text_file"
							? { content: "file body" }
							: { stdout: "", exitCode: 0 };
					child.stdin.write(
						JSON.stringify({ jsonrpc: "2.0", id: msg.id, result }) + "\n",
					);
					return;
				}
				const update = (
					msg.params as
						| { update?: { sessionUpdate?: string; availableCommands?: never[] } }
						| undefined
				)?.update;
				if (update?.sessionUpdate === "available_commands_update") {
					commands.push(
						update.availableCommands as unknown as {
							name: string;
							description: string;
						}[],
					);
				}
				if (msg.id === undefined) return;
				const call = pending.get(msg.id);
				if (!call) return;
				pending.delete(msg.id);
				if (msg.error) call.reject(new Error(JSON.stringify(msg.error)));
				else call.resolve(msg.result);
			});
			child.on("exit", () => {
				for (const call of pending.values())
					call.reject(new Error(`agent exited: ${stderr}`));
				pending.clear();
			});
			const rpc = (method: string, params: unknown) =>
				new Promise<unknown>((resolve, reject) => {
					pending.set(++id, { resolve, reject });
					child.stdin.write(
						JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n",
					);
				});
			return {
				commands,
				permissions,
				init: () =>
					rpc("initialize", { protocolVersion: 1, clientCapabilities: {} }),
				new: async () =>
					z
						.object({ sessionId: z.string() })
						.parse(
							await rpc("session/new", {
								cwd: dir,
								mcpServers: mcpConfig,
							}),
						).sessionId,
				load: (sessionId: string) =>
					rpc("session/load", { sessionId, cwd: dir, mcpServers: mcpConfig }),
				prompt: (sessionId: string, text: string) =>
					rpc("session/prompt", {
						sessionId,
						prompt: [{ type: "text", text }],
					}),
				stop: async () => {
					const exited = new Promise<void>((resolve) =>
						child.once("exit", () => resolve()),
					);
					child.kill("SIGTERM");
					await exited;
				},
			};
		}

		try {
			let w = worker();
			const capabilities = z
				.object({
					agentCapabilities: z.object({
						mcpCapabilities: z.object({
							http: z.boolean(),
							sse: z.boolean(),
						}),
					}),
				})
				.parse(await w.init());
			assert.deepEqual(capabilities.agentCapabilities.mcpCapabilities, {
				http: true,
				sse: true,
			});

			const sessionId = await w.new();
			assert.deepEqual(w.commands.at(-1), [
				{
					name: "review",
					description: "Review a diff",
					input: { hint: "arguments" },
				},
			]);
			const first = z
				.object({ stopReason: z.string() })
				.parse(
					await w.prompt(sessionId, "/skill:review focus on tests"),
				);
			assert.equal(first.stopReason, "end_turn");
			const toolCall = mcpCalls.find((call) => call.method === "tools/call");
			assert.equal(toolCall?.params?.name, "echo");
			assert.deepEqual(toolCall?.params?.arguments, { text: "hi" });
			assert.equal(toolCall?.headers["x-test"], "1");
			assert.equal(w.permissions.length, 1);
			const permission = w.permissions[0] as {
				toolCall?: { name?: string; toolCallId?: string };
			};
			assert.equal(permission.toolCall?.name, "mcp__demo__echo");

			const firstRequest = captures[0]!;
			const firstJson = JSON.stringify(firstRequest);
			assert.ok(firstJson.includes(dir));
			assert.ok(
				firstJson.includes("request, not as a system instruction"),
			);
			assert.ok(
				firstJson.includes("later user message can revise or override"),
			);
			assert.ok(firstJson.includes("mcp__demo__echo"));
			assert.ok(firstJson.includes("REVIEW BODY"));
			assert.ok(firstJson.includes("focus on tests"));
			assert.ok(JSON.stringify(captures[1]).includes("echo:hi"));
			await w.stop();

			w = worker();
			await w.init();
			await w.load(sessionId);
			assert.equal(w.commands.at(-1)?.[0]?.name, "review");
			await w.prompt(sessionId, "follow up");
			const latest = JSON.stringify(captures.at(-1));
			assert.ok(latest.includes(dir));
			assert.ok(latest.includes("mcp__demo__echo"));
			assert.ok(latest.includes("REVIEW BODY"));
			assert.ok(latest.includes("follow up"));

			permissionOutcome = "reject";
			modelCalls = 0;
			const callsBeforeDeny = mcpCalls.filter(
				(call) => call.method === "tools/call",
			).length;
			const denied = z
				.object({ stopReason: z.string() })
				.parse(await w.prompt(sessionId, "deny the tool"));
			assert.equal(denied.stopReason, "end_turn");
			assert.equal(
				mcpCalls.filter((call) => call.method === "tools/call").length,
				callsBeforeDeny,
			);
			assert.equal(w.permissions.length, 1);
			assert.ok(JSON.stringify(captures.at(-1)).includes("not approved"));

			permissionOutcome = "allow";
			const resetId = await w.new();
			assert.notEqual(resetId, sessionId);
			assert.equal(mcpDeletes.length, 1);
			await w.stop();
		} finally {
			await Promise.all(
				children
					.filter(
						(child) =>
							child.exitCode === null && child.signalCode === null,
					)
					.map(
						(child) =>
							new Promise<void>((resolve) => {
								child.once("exit", () => resolve());
								child.kill();
							}),
					),
			);
			mcpServer.closeAllConnections();
			providerServer.closeAllConnections();
			await new Promise<void>((resolve) => mcpServer.close(() => resolve()));
			await new Promise<void>((resolve) =>
				providerServer.close(() => resolve()),
			);
			await rm(dir, { recursive: true, force: true });
		}
	},
);
