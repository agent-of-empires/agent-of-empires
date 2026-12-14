import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { MAX_STEPS_ENV } from "../src/stepBudget.ts";

/** One scripted model reply: optional preamble text, then `reads` tool calls. */
interface Reply {
  text?: string;
  reads: number;
}

// The endpoint never calls a model: it replays an Anthropic event stream per
// scripted reply, so the real turn loop and prompt handler run.
function anthropicStream(reply: Reply): string {
  type Event = { type: string } & Record<string, unknown>;
  const events: Event[] = [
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
  ];
  let index = 0;
  if (reply.text) {
    events.push(
      {
        type: "content_block_start",
        index,
        content_block: { type: "text", text: "" },
      },
      {
        type: "content_block_delta",
        index,
        delta: { type: "text_delta", text: reply.text },
      },
      { type: "content_block_stop", index },
    );
    index++;
  }
  for (let call = 0; call < reply.reads; call++) {
    events.push(
      {
        type: "content_block_start",
        index,
        content_block: {
          type: "tool_use",
          id: `toolu_${index}`,
          name: "Read",
          input: {},
        },
      },
      {
        type: "content_block_delta",
        index,
        delta: {
          type: "input_json_delta",
          partial_json: JSON.stringify({ path: "/tmp/file.txt" }),
        },
      },
      { type: "content_block_stop", index },
    );
    index++;
  }
  events.push(
    {
      type: "message_delta",
      delta: {
        stop_reason: reply.reads ? "tool_use" : "end_turn",
        stop_sequence: null,
      },
      usage: { output_tokens: 1 },
    },
    { type: "message_stop" },
  );
  return events
    .map(
      (event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`,
    )
    .join("");
}

interface Turn {
  stopReason: string;
  /** Text the client received from `agent_message_chunk` updates. */
  text: string;
  /** Model replies the fake provider served. */
  modelCalls: number;
  stderr: string;
}

/** Runs one prompt against a scripted provider, then tears everything down. */
async function runTurn(
  script: Reply[],
  extraEnv: Record<string, string> = {},
): Promise<Turn> {
  const dir = await mkdtemp(join(tmpdir(), "aoe-budget-"));
  let modelCalls = 0;
  const server = createServer((req, res) => {
    req.resume();
    const reply = script[Math.min(modelCalls, script.length - 1)];
    modelCalls++;
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.end(anthropicStream(reply));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address && typeof address === "object");

  const env: NodeJS.ProcessEnv = {
    ...process.env,
    AOE_AGENT_MODEL: "claude-test",
    ANTHROPIC_API_KEY: "isolated-test",
    ANTHROPIC_BASE_URL: `http://127.0.0.1:${address.port}/v1`,
  };
  delete env.AOE_ARTIFACT_DIR;
  // An inherited budget would cap the cases that expect the default one.
  delete env[MAX_STEPS_ENV];
  Object.assign(env, extraEnv);
  const child: ChildProcessWithoutNullStreams = spawn(
    process.execPath,
    [
      "--experimental-strip-types",
      fileURLToPath(new URL("../src/index.ts", import.meta.url)),
    ],
    { env, cwd: dir, stdio: ["pipe", "pipe", "pipe"] },
  );
  // Registered before any RPC, so cleanup still settles if the child exits
  // while a request is in flight.
  const exited = new Promise<void>((resolve) =>
    child.once("exit", () => resolve()),
  );

  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  let text = "";
  let id = 0;
  const pending = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (error: Error) => void }
  >();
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
    // A request from the agent: the fake client owns the disk and shell.
    // Notifications carry a method but no id and are handled below.
    if (msg.id !== undefined && msg.method !== undefined) {
      const result =
        msg.method === "fs/read_text_file"
          ? { content: "file body" }
          : { stdout: "", exitCode: 0 };
      child.stdin.write(
        JSON.stringify({ jsonrpc: "2.0", id: msg.id, result }) + "\n",
      );
      return;
    }
    const update = (msg as { params?: { update?: unknown } }).params?.update as
      | { sessionUpdate?: string; content?: { text?: string } }
      | undefined;
    if (update?.sessionUpdate === "agent_message_chunk") {
      text += update.content?.text ?? "";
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

  try {
    await rpc("initialize", { protocolVersion: 1, clientCapabilities: {} });
    const sessionId = z
      .object({ sessionId: z.string() })
      .parse(await rpc("session/new", { cwd: dir, mcpServers: [] }))
      .sessionId;
    const response = z
      .object({ stopReason: z.string() })
      .parse(
        await rpc("session/prompt", {
          sessionId,
          prompt: [{ type: "text", text: "do the work" }],
        }),
      );
    return { stopReason: response.stopReason, text, modelCalls, stderr };
  } finally {
    child.kill();
    await exited;
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
    await rm(dir, { recursive: true, force: true });
  }
}

test(
  "a turn cut off after a text preamble reports max_turn_requests",
  { timeout: 30000 },
  async () => {
    const turn = await runTurn(
      [
        { text: "I'll inspect the files.", reads: 1 },
        { reads: 1 },
      ],
      { [MAX_STEPS_ENV]: "2" },
    );
    assert.equal(turn.modelCalls, 2);
    assert.ok(
      turn.text.includes("I'll inspect the files."),
      "the preamble reaches the client",
    );
    assert.ok(
      turn.text.includes(`stopped after 2 steps`) &&
        turn.text.includes(MAX_STEPS_ENV),
      `the cut-off notice reaches the client: ${JSON.stringify(turn.text)}`,
    );
    assert.equal(turn.stopReason, "max_turn_requests");
  },
);

test(
  "a turn past the old sixteen-step limit still ends with the model's reply",
  { timeout: 30000 },
  async () => {
    const script: Reply[] = Array.from({ length: 20 }, () => ({ reads: 1 }));
    script.push({ text: "final answer", reads: 0 });
    const turn = await runTurn(script);
    assert.equal(
      turn.modelCalls,
      script.length,
      `model calls: ${turn.modelCalls}; text: ${JSON.stringify(turn.text)}; stderr: ${turn.stderr}`,
    );
    assert.ok(script.length - 1 > 16, "the old limit would have cut this off");
    assert.ok(turn.text.includes("final answer"), turn.text);
    assert.equal(
      turn.text.includes("stopped after"),
      false,
      "a turn the model finished is not reported as cut off",
    );
    assert.equal(turn.stopReason, "end_turn");
    assert.equal(
      turn.stderr.includes(MAX_STEPS_ENV),
      false,
      "the default budget is not reported as invalid",
    );
  },
);
