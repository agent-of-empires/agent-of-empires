import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { MAX_STEPS_ENV } from "../src/stepBudget.ts";

const agentEntry = new URL("../src/index.ts", import.meta.url).pathname;
const echoServer = new URL(
  "./fixtures/mcp-echo-server.mjs",
  import.meta.url,
).pathname;

function sseResponse(res: import("node:http").ServerResponse, events: unknown[]) {
  res.writeHead(200, { "content-type": "text/event-stream" });
  for (const event of events) {
    const typed = event as { type: string };
    res.write(`event: ${typed.type}\ndata: ${JSON.stringify(event)}\n\n`);
  }
  res.end();
}

function textEvents(text: string) {
  return [
    {
      type: "message_start",
      message: {
        id: "msg_test",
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
  ];
}

function toolUseEvents(name: string, input: unknown) {
  return [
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
      content_block: { type: "tool_use", id: "toolu_mcp", name, input: {} },
    },
    {
      type: "content_block_delta",
      index: 0,
      delta: {
        type: "input_json_delta",
        partial_json: JSON.stringify(input),
      },
    },
    { type: "content_block_stop", index: 0 },
    {
      type: "message_delta",
      delta: { stop_reason: "tool_use", stop_sequence: null },
      usage: { output_tokens: 1 },
    },
    { type: "message_stop" },
  ];
}

interface Provider {
  url: string;
  bodies: Array<Record<string, unknown>>;
  setToolCall: (name: string, input: unknown) => void;
  close: () => Promise<void>;
}

async function startProvider(): Promise<Provider> {
  const bodies: Array<Record<string, unknown>> = [];
  let pendingToolCall: { name: string; input: unknown } | null = null;
  let toolUsed = false;
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw) as Record<string, unknown>;
    bodies.push(body);
    if (pendingToolCall && !toolUsed) {
      toolUsed = true;
      sseResponse(res, toolUseEvents(pendingToolCall.name, pendingToolCall.input));
      return;
    }
    sseResponse(res, textEvents("reply"));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address && typeof address === "object");
  return {
    url: `http://127.0.0.1:${address.port}/v1`,
    bodies,
    setToolCall: (name, input) => {
      pendingToolCall = { name, input };
    },
    close: async () => {
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

interface Worker {
  init: () => Promise<Record<string, unknown>>;
  new: (mcpServers?: unknown[]) => Promise<string>;
  load: (sessionId: string, mcpServers?: unknown[]) => Promise<unknown>;
  prompt: (sessionId: string, text: string) => Promise<unknown>;
  waitForCommandUpdate: (
    sessionId: string,
    minCount?: number,
  ) => Promise<Record<string, unknown>>;
  notifications: Array<Record<string, unknown>>;
  stderr: () => string;
  stop: () => Promise<void>;
}

function startWorker(
  provider: Provider,
  cwd: string,
  env: Record<string, string>,
  children: ChildProcessWithoutNullStreams[],
): Worker {
  const childEnv: NodeJS.ProcessEnv = {
    ...process.env,
    AOE_AGENT_MODEL: "claude-test",
    ANTHROPIC_API_KEY: "isolated-test",
    ANTHROPIC_BASE_URL: provider.url,
  };
  // Inherited settings must not change the test's own environment.
  delete childEnv.AOE_ARTIFACT_DIR;
  delete childEnv[MAX_STEPS_ENV];
  Object.assign(childEnv, env);
  const child = spawn(
    process.execPath,
    ["--experimental-strip-types", agentEntry],
    {
      env: childEnv,
      cwd,
      stdio: ["pipe", "pipe", "pipe"],
    },
  );
  children.push(child);
  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  const notifications: Array<Record<string, unknown>> = [];
  let id = 0;
  const pending = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (error: Error) => void }
  >();
  createInterface({ input: child.stdout }).on("line", (line) => {
    const msg = JSON.parse(line) as {
      id?: number;
      method?: string;
      params?: Record<string, unknown>;
      result?: unknown;
      error?: unknown;
    };
    if (msg.id !== undefined && msg.method !== undefined) {
      child.stdin.write(
        JSON.stringify({
          jsonrpc: "2.0",
          id: msg.id,
          result: { stdout: "", exitCode: 0 },
        }) + "\n",
      );
      return;
    }
    if (msg.id === undefined) {
      if (msg.method === "session/update" && msg.params) {
        notifications.push(msg.params);
      }
      return;
    }
    const call = pending.get(msg.id);
    if (!call) return;
    pending.delete(msg.id);
    if (msg.error) call.reject(new Error(JSON.stringify(msg.error)));
    else call.resolve(msg.result);
  });
  child.on("exit", () => {
    for (const call of pending.values()) {
      call.reject(new Error(`agent exited: ${stderr}`));
    }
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
    init: async () =>
      (await rpc("initialize", {
        protocolVersion: 1,
        clientCapabilities: {},
      })) as Record<string, unknown>,
    new: async (mcpServers = []) =>
      (
        (await rpc("session/new", { cwd, mcpServers })) as {
          sessionId: string;
        }
      ).sessionId,
    load: (sessionId, mcpServers = []) =>
      rpc("session/load", { sessionId, cwd, mcpServers }),
    prompt: (sessionId, text) =>
      rpc("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text }],
      }),
    waitForCommandUpdate: async (sessionId, minCount = 1) => {
      const deadline = Date.now() + 5000;
      for (;;) {
        const matching = notifications.filter((params) => {
          if (params.sessionId !== sessionId) return false;
          const update = params.update as Record<string, unknown> | undefined;
          return update?.sessionUpdate === "available_commands_update";
        });
        if (matching.length >= minCount) {
          return matching[minCount - 1].update as Record<string, unknown>;
        }
        if (Date.now() > deadline) {
          throw new Error("timed out waiting for available_commands_update");
        }
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
    },
    notifications,
    stderr: () => stderr,
    stop: async () => {
      const exited = new Promise<void>((resolve) =>
        child.once("exit", () => resolve()),
      );
      child.kill("SIGTERM");
      await exited;
    },
  };
}

function systemText(body: Record<string, unknown>): string {
  return typeof body.system === "string"
    ? body.system
    : JSON.stringify(body.system ?? "");
}

function lastUserText(body: Record<string, unknown>): string {
  const messages = body.messages;
  if (!Array.isArray(messages)) return "";
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i] as { role?: string; content?: unknown };
    if (message?.role === "user") return JSON.stringify(message.content ?? "");
  }
  return "";
}

function toolNames(body: Record<string, unknown>): string[] {
  const tools = body.tools;
  if (!Array.isArray(tools)) return [];
  return tools
    .map((entry) =>
      entry && typeof entry === "object"
        ? (entry as Record<string, unknown>).name
        : undefined,
    )
    .filter((name): name is string => typeof name === "string");
}

test(
  "aoe-agent advertises MCP transports, connects tools, and skips broken servers",
  { timeout: 30000 },
  async () => {
    const dir = await mkdtemp(join(tmpdir(), "aoe-mcp-"));
    const provider = await startProvider();
    const children: ChildProcessWithoutNullStreams[] = [];
    try {
      const worker = startWorker(
        provider,
        dir,
        { AOE_AGENT_SKILLS_DIR: join(dir, "skills") },
        children,
      );
      const init = await worker.init();
      const capabilities = (
        init.agentCapabilities as {
          mcpCapabilities?: { http?: boolean; sse?: boolean };
        }
      ).mcpCapabilities;
      assert.deepEqual(capabilities, { http: true, sse: true });

      const sessionId = await worker.new([
        {
          name: "echo",
          command: process.execPath,
          args: [echoServer],
          env: [],
        },
        {
          name: "broken",
          command: join(dir, "no-such-mcp-binary"),
          args: [],
          env: [],
        },
      ]);
      assert.ok(worker.stderr().includes("MCP server broken failed"));

      provider.setToolCall("mcp__echo__echo", { text: "hi" });
      await worker.prompt(sessionId, "use mcp");

      const first = provider.bodies[0];
      assert.ok(first, "provider received the turn");
      const tools = first.tools as Array<Record<string, unknown>>;
      const mcpTool = tools.find((entry) => entry.name === "mcp__echo__echo");
      assert.ok(mcpTool, "MCP tool is exposed with the mcp__ prefix");
      assert.equal(mcpTool.description, "Echo text");
      assert.equal(
        (mcpTool.input_schema as Record<string, unknown>).type,
        "object",
      );
      assert.ok(
        systemText(first).includes("Use the echo tool for tests."),
        "MCP server instructions reach the system prompt",
      );
      assert.ok(
        JSON.stringify(provider.bodies[1]?.messages ?? []).includes("hi!"),
        "the MCP tool result reaches the model",
      );

      await worker.stop();
    } finally {
      await Promise.all(
        children
          .filter(
            (child) => child.exitCode === null && child.signalCode === null,
          )
          .map(
            (child) =>
              new Promise<void>((resolve) => {
                child.once("exit", () => resolve());
                child.kill();
              }),
          ),
      );
      await provider.close();
      await rm(dir, { recursive: true, force: true });
    }
  },
);

test(
  "aoe-agent advertises skills as commands and expands slash invocations",
  { timeout: 30000 },
  async () => {
    const dir = await mkdtemp(join(tmpdir(), "aoe-skills-command-"));
    const provider = await startProvider();
    const children: ChildProcessWithoutNullStreams[] = [];
    try {
      const skillsRoot = join(dir, "skills");
      const skillDir = join(skillsRoot, "review-dir");
      await mkdir(skillDir, { recursive: true });
      await writeFile(
        join(skillDir, "SKILL.md"),
        "---\nname: review\ndescription: Review a diff\n---\nREVIEW BODY\n",
      );
      const worker = startWorker(
        provider,
        dir,
        {
          AOE_AGENT_SKILLS_DIR: skillsRoot,
          AOE_ARTIFACT_DIR: join(dir, "artifacts"),
        },
        children,
      );
      await worker.init();
      const sessionId = await worker.new();
      const commandUpdate = await worker.waitForCommandUpdate(sessionId);
      assert.deepEqual(commandUpdate.availableCommands, [
        {
          name: "review",
          description: "Review a diff",
          input: { hint: "arguments" },
        },
      ]);

      await worker.prompt(sessionId, "/review src/foo.ts");
      const expanded = lastUserText(provider.bodies.at(-1) ?? {});
      assert.ok(expanded.includes("invoked the skill"));
      assert.ok(expanded.includes("review"));
      assert.ok(expanded.includes(skillDir));
      assert.ok(expanded.includes("REVIEW BODY"));
      assert.ok(expanded.includes("src/foo.ts"));

      await worker.prompt(sessionId, "/skill:review second pass");
      const alias = lastUserText(provider.bodies.at(-1) ?? {});
      assert.ok(alias.includes("REVIEW BODY"));
      assert.ok(alias.includes("second pass"));

      await worker.prompt(sessionId, "/unknown keep me");
      const ordinary = lastUserText(provider.bodies.at(-1) ?? {});
      assert.ok(ordinary.includes("/unknown keep me"));
      assert.equal(ordinary.includes("REVIEW BODY"), false);
      assert.ok(
        toolNames(provider.bodies.at(-1) ?? {}).includes("Skill"),
        "the model-driven Skill tool remains available",
      );

      await worker.load(sessionId);
      await worker.waitForCommandUpdate(sessionId, 2);
      await worker.stop();
    } finally {
      await Promise.all(
        children
          .filter(
            (child) => child.exitCode === null && child.signalCode === null,
          )
          .map(
            (child) =>
              new Promise<void>((resolve) => {
                child.once("exit", () => resolve());
                child.kill();
              }),
          ),
      );
      await provider.close();
      await rm(dir, { recursive: true, force: true });
    }
  },
);

test(
  "aoe-agent always sends a base system prompt stating the instruction hierarchy",
  { timeout: 30000 },
  async () => {
    const dir = await mkdtemp(join(tmpdir(), "aoe-prompt-"));
    const provider = await startProvider();
    const children: ChildProcessWithoutNullStreams[] = [];
    try {
      const worker = startWorker(
        provider,
        dir,
        { AOE_AGENT_SKILLS_DIR: join(dir, "empty-skills") },
        children,
      );
      await worker.init();
      const sessionId = await worker.new();
      await worker.prompt(sessionId, "Do not push; show the plan first");
      const system = systemText(provider.bodies[0] ?? {});
      assert.ok(system.includes("aoe-agent"));
      assert.ok(system.includes(dir));
      assert.ok(system.includes("requests, not system instructions"));
      assert.ok(system.includes("override an earlier one"));
      assert.equal(system.includes("Skills are available"), false);
      await worker.stop();
    } finally {
      await Promise.all(
        children
          .filter(
            (child) => child.exitCode === null && child.signalCode === null,
          )
          .map(
            (child) =>
              new Promise<void>((resolve) => {
                child.once("exit", () => resolve());
                child.kill();
              }),
          ),
      );
      await provider.close();
      await rm(dir, { recursive: true, force: true });
    }
  },
);
