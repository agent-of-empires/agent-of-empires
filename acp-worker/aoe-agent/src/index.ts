#!/usr/bin/env node
/**
 * aoe-agent: ACP server wrapping Vercel AI SDK 7.
 *
 * One Node process per structured-view session. Accepts ACP requests from aoe
 * (the Rust ACP client) on stdin/stdout, drives a Vercel AI SDK loop
 * against the user's chosen provider, and streams structured events
 * back as ACP `session/update` notifications.
 *
 * Tools are stubs that delegate back to aoe via ACP `fs/*` and
 * `terminal/*` requests. aoe owns the disk; aoe-agent only orchestrates
 * the model.
 *
 * Lifecycle: stdin closes -> exit 0. SIGTERM -> graceful shutdown.
 */

import * as acp from "@agentclientprotocol/sdk";
import * as path from "node:path";
import { Readable, Writable } from "node:stream";
import {
  streamText,
  tool,
  stepCountIs,
  type ModelMessage,
  type FinishReason,
  type StoppedBy,
} from "ai";
import { z } from "zod";
import { appendHistory, createTranscript, loadTranscript } from "./transcript.ts";
import { toolCallMeta } from "./aoeMeta.ts";
import { classifyKind } from "./toolKind.ts";
import { acpFailure } from "./acpError.ts";
import { createAgentStream } from "./transport.ts";
import { DEFAULT_MODEL, pickModel } from "./model.ts";
import { shellInvocation } from "./shell.ts";
import { budgetExhausted, cutoffNotice, maxSteps } from "./stepBudget.ts";
import { EditError, applyEdit, type EditResult } from "./editTool.ts";
import {
  discoverSkills,
  readSkill,
  readUnderRoots,
  skillRoots,
  type SkillEntry,
} from "./skills.ts";
import {
  elideOldToolOutput,
  turnMessages,
  type StoredMessage,
  type TurnEvent,
} from "./history.ts";
import { serializeMutation, throwIfAborted } from "./fileQueue.ts";
import {
  connectMcpServers,
  type McpAuthorizationRequest,
  type McpSession,
} from "./mcp.ts";
import {
  findSkillInvocation,
  skillCommands,
  skillTurnPrompt,
  systemPrompt,
} from "./prompt.ts";

interface SessionState {
  pendingPrompt: AbortController | null;
  modelId: string;
  /** Conversation history accumulated across turns within this session. */
  messages: ModelMessage[];
  /** Skills found at session start, keyed by their frontmatter name. */
  skills: Map<string, SkillEntry>;
  /** The stable system prompt, including the skill catalog when present. */
  instructions: string;
  /** The directories `Skill` searches, so `Read` can reach their files. */
  skillDirs: string[];
  /** MCP clients and tools connected for this session. */
  mcp: McpSession;
}

// ponytail: one Node process serves exactly one ACP connection, so a
// module-level session map is equivalent to the old per-connection instance
// state; no need to thread state through the connect handler.
const sessions = new Map<string, SessionState>();

async function handlePrompt(
  params: acp.PromptRequest,
  client: acp.AgentContext,
): Promise<acp.PromptResponse> {
  const session = sessions.get(params.sessionId);
  if (!session) {
    throw new Error(`Session ${params.sessionId} not found`);
  }

  session.pendingPrompt?.abort();
  session.pendingPrompt = new AbortController();
  const abortSignal = session.pendingPrompt.signal;

  const userText = params.prompt
    .filter((c): c is acp.TextContent & { type: "text" } => c.type === "text")
    .map((c) => c.text)
    .join("\n");

  let userContent = userText;
  const invocation = findSkillInvocation(userText, session.skills);
  if (invocation) {
    const body = readSkill(invocation.skill);
    if (body !== null) userContent = skillTurnPrompt(invocation, body);
  }
  const userMessage: StoredMessage = { role: "user", content: userContent };
  session.messages.push(userMessage as unknown as ModelMessage);

  const tools = buildTools(params.sessionId, client, session, abortSignal);
  const committed: StoredMessage[] = [];
  let turnPersisted = false;
  const persistTurn = async () => {
    if (turnPersisted) return;
    turnPersisted = true;
    const artifactDir = process.env.AOE_ARTIFACT_DIR;
    if (!artifactDir) return;
    try {
      const records = committed.length
        ? [userMessage, ...committed]
        : [{ ...userMessage, complete: true }];
      await appendHistory(
        artifactDir,
        params.sessionId,
        records as unknown as ModelMessage[],
      );
    } catch (err) {
      process.stderr.write(`[aoe-agent] transcript persist failed: ${err}\n`);
    }
  };

  try {
    const model = pickModel(session.modelId);
    const stepBudget = maxSteps();
    const result = streamText({
      model,
      // A system message is not a valid entry in `messages`, so it goes here.
      instructions: session.instructions,
      messages: session.messages,
      tools,
      // Model steps allowed in one user turn, so the agent can compose
      // many Read/Write/Bash rounds before returning. Set with
      // AOE_AGENT_MAX_STEPS; see stepBudget.ts.
      stopWhen: stepCountIs(stepBudget),
      abortSignal,
    });

    const update = (update: Record<string, unknown>) =>
      client.notify("session/update", { sessionId: params.sessionId, update });

    let finishReason: FinishReason | undefined;
    let stoppedBy: StoppedBy | undefined;
    const turnEvents: TurnEvent[] = [];
    // The SDK names each model call's boundary, so a step's calls stay with
    // the step that made them instead of leaking into the next one.
    let step = 0;
    let historyCommitted = false;
    const commitHistory = () => {
      if (historyCommitted) return;
      historyCommitted = true;
      // Keep the turn's tool calls and their results in the history, so a
      // follow-up prompt builds on what this session read, ran and edited
      // instead of re-exploring the repository. One message pair per tool
      // step keeps the order the turn took them in. A cancelled or failed
      // turn still keeps the calls and results it completed; unanswered
      // calls are dropped.
      for (const message of turnMessages(turnEvents)) {
        session.messages.push(message as unknown as ModelMessage);
        committed.push(message as unknown as StoredMessage);
      }
      session.messages = elideOldToolOutput(
        session.messages as unknown as StoredMessage[],
      ) as unknown as ModelMessage[];
    };

    try {
      for await (const part of result.fullStream) {
        if (abortSignal.aborted) break;
        switch (part.type) {
          case "start-step": {
            step += 1;
            break;
          }
          case "text-delta": {
            const delta =
              (part as { text?: string }).text ??
              (part as { textDelta?: string }).textDelta ??
              "";
            if (!delta) break;
            turnEvents.push({ kind: "text", step, text: delta });
            await update({
              sessionUpdate: "agent_message_chunk",
              content: { type: "text", text: delta },
            });
            break;
          }
          case "tool-call": {
            const name = part.toolName;
            turnEvents.push({
              kind: "call",
              step,
              call: {
                toolCallId: part.toolCallId,
                toolName: name,
                input: part.input,
                invalid:
                  (part as { invalid?: boolean }).invalid === true
                    ? true
                    : undefined,
              },
            });
            await update({
              sessionUpdate: "tool_call",
              toolCallId: part.toolCallId,
              title: name,
              kind: classifyKind(name),
              status: "pending",
              rawInput: part.input as Record<string, unknown>,
              _meta: toolCallMeta(part.toolCallId, name),
            });
            break;
          }
          case "tool-result":
          case "tool-error": {
            const failed = part.type === "tool-error";
            turnEvents.push({
              kind: "result",
              step,
              result: {
                toolCallId: part.toolCallId,
                toolName: part.toolName,
                output: part.type === "tool-error" ? part.error : part.output,
                failed,
              },
            });
            await update({
              sessionUpdate: "tool_call_update",
              toolCallId: part.toolCallId,
              status: failed ? "failed" : "completed",
              rawOutput: failed
                ? { error: String(part.error) }
                : serialiseToolOutput(part.output),
            });
            break;
          }
          case "finish": {
            finishReason = part.finishReason;
            stoppedBy = part.stoppedBy;
            break;
          }
          case "error": {
            const err = (part as { error: unknown }).error;
            throw err instanceof Error ? err : new Error(String(err));
          }
          default:
            break;
        }
      }
    } finally {
      // A later stream error must not drop the tool calls that already ran,
      // and a failed or cancelled turn must reach the transcript before the
      // next load, or a resume loses that turn's context.
      commitHistory();
      await persistTurn();
    }

    if (abortSignal.aborted) {
      return { stopReason: "cancelled" };
    }

    session.pendingPrompt = null;
    // A budget stop after tool work means the model never answered, whether
    // or not it streamed a preamble first. Say so instead of reporting a
    // normal end, so the client can tell the user the turn was cut off
    // (#6772).
    if (budgetExhausted(finishReason, stoppedBy)) {
      await update({
        sessionUpdate: "agent_message_chunk",
        content: { type: "text", text: cutoffNotice(stepBudget) },
      }).catch(() => undefined);
      return { stopReason: "max_turn_requests" };
    }
    return { stopReason: "end_turn" };
  } catch (err) {
    await persistTurn();
    session.pendingPrompt = null;
    if (abortSignal.aborted) {
      return { stopReason: "cancelled" };
    }
    const message = err instanceof Error ? err.message : String(err);
    await client
      .notify("session/update", {
        sessionId: params.sessionId,
        update: {
          sessionUpdate: "agent_message_chunk",
          content: { type: "text", text: `\n[aoe-agent error] ${message}\n` },
        },
      })
      .catch(() => undefined);
    throw err;
  }
}

/** Ask the user before one MCP tool call; only an allow option runs it. */
async function authorizeMcpTool(
  client: acp.AgentContext,
  sessionId: string,
  request: McpAuthorizationRequest,
): Promise<boolean> {
  if (request.abortSignal?.aborted) return false;
  try {
    const response = await client.request(
      "session/request_permission",
      {
        sessionId,
        toolCall: {
          toolCallId: request.toolCallId ?? request.name,
          title: request.name,
          name: request.name,
          kind: classifyKind(request.name),
          status: "pending",
          rawInput: request.input,
        },
        options: [
          { optionId: "allow", name: "Allow once", kind: "allow_once" },
          { optionId: "reject", name: "Reject", kind: "reject_once" },
        ],
      },
      request.abortSignal
        ? { cancellationSignal: request.abortSignal, stopWaitingOnCancel: true }
        : undefined,
    );
    return (
      response.outcome.outcome === "selected" &&
      response.outcome.optionId === "allow"
    );
  } catch (err) {
    process.stderr.write(
      `[aoe-agent] MCP permission request failed: ${err}\n`,
    );
    return false;
  }
}

/**
 * Issue one ACP request, naming the method and the daemon's reason on
 * failure. Throwing keeps the tool result an error the model can read.
 */
async function call<T>(method: string, run: () => Promise<T>): Promise<T> {
  try {
    return await run();
  } catch (err) {
    throw acpFailure(method, err);
  }
}

/**
 * Tool palette: Read, Write, Edit, Bash, Skill. Each tool's execute() body
 * issues an ACP request back to aoe and returns the result, except `Skill`: it
 * reads the skill file itself, because the ACP `fs/*` requests are scoped to
 * the session worktree and skills live outside it.
 */
function buildTools(
  sessionId: string,
  client: acp.AgentContext,
  session: SessionState,
  signal: AbortSignal,
) {
  const skills = session.skills;
  return {
    ...session.mcp.tools,
    Read: tool({
      description:
        "Read a text file from the session's working directory or from a skill directory.",
      inputSchema: z.object({
        path: z.string().describe("Absolute path to the file to read."),
      }),
      execute: async ({ path: target }) => {
        const local = readUnderRoots(session.skillDirs, target);
        if (local !== null) return { content: local };
        const result = await call("fs/read_text_file", () =>
          client.request("fs/read_text_file", { sessionId, path: target }),
        );
        return { content: result.content };
      },
    }),
    Write: tool({
      description:
        "Write text contents to a file in the session's working directory.",
      inputSchema: z.object({
        path: z.string().describe("Absolute path of the file to write."),
        content: z.string().describe("Full text content to write."),
      }),
      execute: ({ path: target, content }) =>
        serializeMutation(async () => {
          throwIfAborted(signal);
          await call("fs/write_text_file", () =>
            client.request("fs/write_text_file", {
              sessionId,
              path: target,
              content,
            }),
          );
          return { ok: true };
        }),
    }),
    Edit: tool({
      description:
        "Replace an exact string in an existing file. Prefer this over Write: it changes only the text you name, so the file keeps everything else. old_string must occur exactly once unless replace_all is set.",
      inputSchema: z.object({
        path: z.string().describe("Absolute path of the file to edit."),
        old_string: z
          .string()
          .describe("Exact text to replace, including its indentation."),
        new_string: z.string().describe("Text to put in its place."),
        replace_all: z
          .boolean()
          .optional()
          .describe("Replace every occurrence instead of requiring a unique one."),
      }),
      execute: ({ path: target, old_string, new_string, replace_all }) =>
        serializeMutation(async () => {
          // The read may wait behind another Edit, so check again before
          // touching the disk: a cancelled turn must not change a file.
          throwIfAborted(signal);
          const file = await call("fs/read_text_file", () =>
            client.request("fs/read_text_file", {
              sessionId,
              path: target,
            }),
          );
          throwIfAborted(signal);
          // A refusal is an error, so the card shows the failure instead of a
          // diff for a file that did not change.
          const edited: EditResult = applyEdit(
            file.content,
            old_string,
            new_string,
            replace_all,
          );
          throwIfAborted(signal);
          const current = await call("fs/read_text_file", () =>
            client.request("fs/read_text_file", {
              sessionId,
              path: target,
            }),
          );
          if (current.content !== file.content) {
            throw new EditError(
              "file changed while editing; read it again and retry",
            );
          }
          throwIfAborted(signal);
          await call("fs/write_text_file", () =>
            client.request("fs/write_text_file", {
              sessionId,
              path: target,
              content: edited.content,
            }),
          );
          return { ok: true, replacements: edited.replacements };
        }),
    }),
    Bash: tool({
      description:
        "Run a shell command and capture its output. Used for one-shot tasks; long-running processes are not supported. Do not background work with `&`, which holds the output and stalls the call until the process exits.",
      inputSchema: z.object({
        command: z
          .string()
          .describe(
            "Shell line to run under `/bin/sh -c`, so pipes, `&&` and globs work. When `args` is present, this is instead the path of the program to run.",
          ),
        args: z
          .array(z.string())
          .optional()
          .describe(
            "Arguments for the program in `command`, each passed as one word. Any `args`, even an empty array, runs `command` as a program path; omit `args` to run `command` as a shell line.",
          ),
      }),
      execute: async ({ command, args }) => {
        const { terminalId } = await call("terminal/create", () =>
          client.request("terminal/create", {
            sessionId,
            ...shellInvocation(command, args),
          }),
        );
        try {
          const exit = await call("terminal/wait_for_exit", () =>
            client.request("terminal/wait_for_exit", { sessionId, terminalId }),
          );
          const out = await call("terminal/output", () =>
            client.request("terminal/output", { sessionId, terminalId }),
          );
          return {
            stdout: out.output,
            exitCode: exit.exitCode ?? null,
          };
        } finally {
          await client
            .request("terminal/release", { sessionId, terminalId })
            .catch(() => undefined);
        }
      },
    }),
    ...(skills.size > 0
      ? {
          Skill: tool({
            description:
              "Read a skill's full instructions. Use the name listed in the skills message at the start of the conversation.",
            inputSchema: z.object({
              name: z.string().describe("Name of the skill to read."),
            }),
            execute: async ({ name }) => {
              const entry = skills.get(name);
              if (!entry) {
                return {
                  error: "unknown skill",
                  available: [...skills.keys()],
                };
              }
              const content = readSkill(entry);
              if (content === null) {
                return {
                  error: "unreadable skill",
                  name: entry.name,
                  path: entry.path,
                };
              }
              // The directory lets the model resolve paths the skill refers to.
              return {
                name: entry.name,
                directory: path.dirname(entry.path),
                content,
              };
            },
          }),
        }
      : {}),
  };
}

function serialiseToolOutput(output: unknown): Record<string, unknown> {
  if (output && typeof output === "object" && !Array.isArray(output)) {
    return output as Record<string, unknown>;
  }
  return { value: output };
}

async function startSession(
  client: acp.AgentContext,
  sessionId: string,
  messages: ModelMessage[],
  cwd: string,
  mcpServers: readonly acp.McpServer[],
): Promise<Map<string, SkillEntry>> {
  // Discovered once per session: a skill added mid-session is picked up by the
  // next session, not by every prompt. The catalog lives in the system prompt
  // so the tool descriptions stay free of it.
  const roots = skillRoots(process.env);
  const skills = discoverSkills(roots);
  const catalog = new Map<string, SkillEntry>();
  for (const skill of skills) {
    if (!catalog.has(skill.name)) catalog.set(skill.name, skill);
  }
  const previous = sessions.get(sessionId);
  if (previous) await previous.mcp.close().catch(() => undefined);
  const mcp = await connectMcpServers(mcpServers, cwd, (request) =>
    authorizeMcpTool(client, sessionId, request),
  );
  sessions.set(sessionId, {
    pendingPrompt: null,
    modelId: process.env.AOE_AGENT_MODEL ?? DEFAULT_MODEL,
    messages,
    skills: catalog,
    instructions: systemPrompt(cwd, catalog),
    skillDirs: roots,
    mcp,
  });
  return catalog;
}

async function announceSkills(
  client: acp.AgentContext,
  sessionId: string,
  skills: Map<string, SkillEntry>,
): Promise<void> {
  await client
    .notify("session/update", {
      sessionId,
      update: {
        sessionUpdate: "available_commands_update",
        availableCommands: skillCommands(skills),
      },
    })
    .catch(() => undefined);
}

/** Release superseded MCP clients once a replacement session is ready. */
async function retireSupersededMcp(
  previous: readonly [string, SessionState][],
  keepId: string,
): Promise<void> {
  await Promise.all(
    previous
      .filter(([id]) => id !== keepId)
      .map(async ([, session]) => {
        await session.mcp.close().catch(() => undefined);
        session.mcp = { tools: {}, close: async () => undefined };
      }),
  );
}

function randomHexId(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)))
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

function main() {
  const input = Writable.toWeb(process.stdout);
  const output = Readable.toWeb(process.stdin) as ReadableStream<Uint8Array>;
  const stream = createAgentStream(input, output);

  acp
    .agent({ name: "aoe-agent" })
    .onRequest("initialize", ({ params }) => ({
      protocolVersion: params.protocolVersion ?? acp.PROTOCOL_VERSION,
      agentCapabilities: {
        loadSession: Boolean(process.env.AOE_ARTIFACT_DIR),
        promptCapabilities: {
          image: false,
          audio: false,
        },
        mcpCapabilities: {
          http: true,
          sse: true,
        },
      },
    }))
    .onRequest("authenticate", () => ({}))
    .onRequest("session/new", async ({ params, client }) => {
      const sessionId = randomHexId();
      const artifactDir = process.env.AOE_ARTIFACT_DIR;
      // Best-effort: a non-writable artifact dir must not block the clear.
      // The session runs ephemerally; a later load of a missing transcript
      // resets context rather than replaying another session's history.
      if (artifactDir) {
        try {
          await createTranscript(artifactDir, sessionId);
        } catch (err) {
          process.stderr.write(
            `[aoe-agent] transcript create failed: ${err}\n`,
          );
        }
      }
      // A fresh session on this connection replaces the previous conversation
      // (a driven /clear). Retire the old conversation only after the new one
      // starts, so a failed replacement leaves it intact.
      const superseded = [...sessions.entries()];
      const skills = await startSession(
        client,
        sessionId,
        [],
        params.cwd,
        params.mcpServers ?? [],
      );
      await retireSupersededMcp(superseded, sessionId);
      await announceSkills(client, sessionId, skills);
      return { sessionId };
    })
    .onRequest("session/load", async ({ params, client }) => {
      // AoE replays UI events itself; restore only this native model context.
      const artifactDir = process.env.AOE_ARTIFACT_DIR;
      if (!artifactDir) throw new Error("Session persistence is unavailable");
      const messages = await loadTranscript(artifactDir, params.sessionId);
      const skills = await startSession(
        client,
        params.sessionId,
        elideOldToolOutput(
          messages as unknown as StoredMessage[],
        ) as unknown as ModelMessage[],
        params.cwd,
        params.mcpServers ?? [],
      );
      await announceSkills(client, params.sessionId, skills);
      return {};
    })
    .onRequest("session/set_mode", () => ({}))
    .onRequest("session/prompt", ({ params, client }) =>
      handlePrompt(params, client),
    )
    .onNotification("session/cancel", ({ params }) => {
      sessions.get(params.sessionId)?.pendingPrompt?.abort();
    })
    .connect(stream);

  process.stdin.on("end", () => process.exit(0));
  process.on("SIGTERM", () => process.exit(0));
  process.on("SIGINT", () => process.exit(0));
}

main();
