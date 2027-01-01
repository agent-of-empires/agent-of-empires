// Mocked structured view session: REST stubs plus a WebSocket replaying `{ session_id, seq, event }` frames.
// Reconnect replays only frames and rows newer than the acknowledged sequence.

import { expect, type Page, type WebSocketRoute } from "@playwright/test";
import {
  applyEvent,
  applyReducedState,
  emptyAcpState,
  revokeNativeAuthority,
  type AcpConnectionUnavailability,
  type AcpEvent,
  type AcpState,
  type RateLimitInfo,
} from "../../src/lib/acpTypes";
import { currentControlSnapshot } from "./acpControlSnapshot";
import { profileFor } from "../../src/lib/__tests__/agentProfileFixtures";
import { RUNTIME_PROTOCOL_VERSION } from "../../src/lib/generated/runtimeProtocol";

/** `prompt_id` is the client-minted id echoed on `UserPromptSent`. */
export interface AcpPromptBody {
  text: string;
  prompt_id?: string;
}

export interface AcpSessionMockOptions {
  sessionId?: string;
  title?: string;
  initialEvents?: unknown[];
  /** Events replayed after a prompt POST, standing in for the agent's turn. */
  onPrompt?: (body: AcpPromptBody) => unknown[];
  /** Refuse every prompt POST with this status, before admission; a list is used in order and
   *  its last entry repeats, so each refusal can say something different. */
  refusePrompt?: { status: number; body?: string } | Array<{ status: number; body?: string }>;
  onConfigOption?: (body: { config_id: string; value: string }) => unknown[];
  about?: Record<string, unknown>;
  /** Report the session trashed with a stopped worker (#2529). */
  trashedAt?: string;
  /** Report the session archived with a stopped worker (#4116). */
  archivedAt?: string;
  /** Report the worker as still starting. */
  workerStarting?: boolean;
  /** Overrides the reported `acp_worker_state`. */
  workerState?: "absent" | "resuming" | "running" | "stopping";
  /** The Session's `acp_session_id`, set once its Agent session exists. Defaults to one, so the Session is ready. */
  acpSessionId?: string;
  /** No Agent session yet, as a new or `/new`-cleared Session: the client reads a running Worker as starting. */
  unassigned?: boolean;
  /** The profile's rate-limit auto-resume setting; omitted means unknown. */
  rateLimitAutoResume?: boolean;
  /** Initial daemon control state; native receipts remain independently declared. */
  reducedState?: Record<string, unknown>;
  /** The Session's Agent. Defaults to the neutral `fake-agent`; pass "claude" for a spec that asserts Claude's own behavior. */
  agent?: string;
  /** This fixture's current native receipt, independent of historical events/SIDs. */
  nativeAvailable?: boolean;
  nativeUnavailability?: AcpConnectionUnavailability | null;
  promptWakeEligible?: boolean;
  /** Let a spec hold current authority while the socket/replay is already open. */
  emitNativeSnapshot?: boolean;
  /** Extra `SessionResponse` fields, such as `agent_profile` (the `agent`'s by default). */
  sessionFields?: Record<string, unknown>;
  /** A second listed session, to leave the first one for. */
  otherTitle?: string;
}

export interface AcpSessionMock {
  sessionId: string;
  title: string;
  promptBodies: AcpPromptBody[];
  configOptionBodies: Array<{ config_id: string; value: string }>;
  telemetryPings: Array<{ surface?: string }>;
  /** Deliver events as frames, buffered until the WS connects. */
  pushEvents: (events: unknown[]) => void;
  /** Send a fresh folded snapshot over the open WS, `reducedState` with `patch` over it. */
  sendReducedState: (patch: Record<string, unknown>) => void;
  setRateLimit: (rateLimit: RateLimitInfo | null) => void;
  /** Replace fields on the listed Session row that the next poll returns. */
  setSessionFields: (patch: Record<string, unknown>) => void;
  /** Close the open ACP socket and, while `refuse` holds, close every redial at once. */
  dropSocket: (refuse: boolean) => void;
  /** Redials connect again; counts the connections made since. */
  acceptSockets: () => void;
  /** ACP socket connections made, redials included. */
  socketConnections: () => number;
  setNativeState: (receipt: Parameters<typeof currentControlSnapshot>[1], atSeq?: number) => void;
  /** A delayed transport frame: it cannot mutate the mock daemon's current fold. */
  sendRawFrame: (atSeq: number, event: unknown) => void;
}

/**
 * Minimal stand-in for the daemon's TranscriptModel (src/acp/transcript.rs) so mocked specs have rows to render.
 * Ids mirror the server's so merge-by-id behaves the same; fold correctness is tested in Rust and live specs.
 */
function foldEventToRow(event: unknown, seq: number, nextGroup: () => string, openMessageGroup: { id: string | null }) {
  const now = new Date().toISOString();
  // Unit variants serialize as a bare string.
  if (event === "SessionCleared") {
    openMessageGroup.id = null;
    return {
      id: `cleared-${seq}`,
      group_id: nextGroup(),
      kind: "session_cleared",
      at: now,
      text: "Conversation cleared, the model no longer remembers earlier turns.",
    };
  }
  if (typeof event !== "object" || event === null) return null;
  const ev = event as Record<string, Record<string, unknown>>;
  if (ev.AgentMessageChunk) {
    // Consecutive chunks share one group; any other event closes the run.
    const group = openMessageGroup.id ?? nextGroup();
    openMessageGroup.id = group;
    return {
      id: `msg-${seq}`,
      group_id: group,
      kind: "message",
      at: now,
      text: String(ev.AgentMessageChunk.text ?? ""),
    };
  }
  openMessageGroup.id = null;
  if (ev.ConversationCompactionSummary) {
    return {
      id: `compaction-summary-${String(ev.ConversationCompactionSummary.compaction_id)}`,
      group_id: nextGroup(),
      kind: "compaction_summary",
      at: now,
      text: String(ev.ConversationCompactionSummary.text ?? ""),
    };
  }
  if (ev.AgentThoughtChunk) {
    return {
      id: `think-${seq}`,
      group_id: nextGroup(),
      kind: "thinking",
      at: now,
      text: String(ev.AgentThoughtChunk.text ?? ""),
    };
  }
  if (ev.UserPromptSent) {
    const promptId = ev.UserPromptSent.prompt_id;
    return {
      id: typeof promptId === "string" && promptId ? promptId : `user-seq-${seq}`,
      group_id: nextGroup(),
      kind: "user_prompt",
      at: now,
      text: String(ev.UserPromptSent.text ?? ""),
      prompt_seq: seq,
      attachments: ev.UserPromptSent.attachments ?? [],
    };
  }
  if (ev.ToolCallStarted) {
    const tc = ev.ToolCallStarted.tool_call as Record<string, unknown>;
    return {
      id: `start-${String(tc.id)}`,
      group_id: `tool-${String(tc.id)}`,
      kind: "tool_start",
      at: String(tc.started_at ?? now),
      text: String(tc.name ?? ""),
      tool_call_id: String(tc.id),
      tool: tc,
    };
  }
  if (ev.ToolCallCompleted) {
    const c = ev.ToolCallCompleted;
    const isError = Boolean(c.is_error);
    const content = String(c.content ?? "");
    return {
      id: `done-${String(c.tool_call_id)}`,
      group_id: `tool-${String(c.tool_call_id)}`,
      kind: isError ? "tool_error" : "tool_complete",
      at: String(c.completed_at ?? now),
      text: content || (isError ? "tool failed" : "completed"),
      tool_call_id: String(c.tool_call_id),
      output: c.output ?? [],
    };
  }
  return null;
}

export async function mockAcpSession(page: Page, opts: AcpSessionMockOptions = {}): Promise<AcpSessionMock> {
  const sessionId = opts.sessionId ?? "sess-1";
  const title = opts.title ?? "acp-mock";
  const sessionAgent = opts.sessionFields?.acp_agent;
  const agent = opts.agent ?? (typeof sessionAgent === "string" ? sessionAgent : "fake-agent");
  const sessionFieldPatch: Record<string, unknown> = {};

  let seq = 0;
  let ws: WebSocketRoute | null = null;
  let refuseSockets = false;
  let connections = 0;
  const frameLog: string[] = [];
  const queuedPrompts: Array<{ id: string; seq: number; text: string; created_at: string }> = [];
  // Rows keep their seq so replay pages rows over the same window as frames.
  const rowLog: Array<{ seq: number; row: Record<string, unknown> }> = [];
  let groupCounter = 0;
  const nextGroup = () => `g${++groupCounter}`;
  const openMessageGroup: { id: string | null } = { id: null };
  let controlState: AcpState = { ...emptyAcpState(), agent };
  let nativeReceipt: Parameters<typeof currentControlSnapshot>[1] = {
    ready: opts.nativeAvailable ?? !(opts.workerStarting || opts.trashedAt || opts.archivedAt),
    unavailable: opts.nativeUnavailability ?? null,
    wakeEligible: opts.promptWakeEligible ?? false,
    rateLimitPark:
      opts.reducedState?.rate_limit_park === "armed" || opts.reducedState?.rate_limit_park === "exhausted"
        ? opts.reducedState.rate_limit_park
        : "none",
  };
  const sendNativeSnapshot = (atSeq = seq, patch: Record<string, unknown> = {}) => {
    const snapshot = currentControlSnapshot(controlState, nativeReceipt, atSeq);
    ws?.send(JSON.stringify({ ...snapshot, state: { ...snapshot.state, ...patch } }));
  };
  const retireHistoricalControls = (observation: AcpConnectionUnavailability, atSeq: number) => {
    const snapshot = currentControlSnapshot(controlState, { ready: false, unavailable: observation }, atSeq);
    controlState = revokeNativeAuthority(applyReducedState(controlState, snapshot.state, [], atSeq));
  };
  const pushEvents = (events: unknown[]) => {
    for (const event of events) {
      const at = ++seq;
      const failed = (event as { PromptHandoffFailed?: { row_id: string; failure: Record<string, unknown> } })
        .PromptHandoffFailed;
      const prompt = failed && rowLog.find((r) => r.row.id === failed.row_id)?.row;
      if (failed) failed.failure.attempt = prompt?.prompt_seq;
      const frame = JSON.stringify({ session_id: sessionId, seq: at, event });
      if (typeof event === "string" || (typeof event === "object" && event !== null)) {
        // Specs supply in-process event shapes; delayed raw transport uses sendRawFrame.
        const controlEvent = event as AcpEvent;
        controlState = applyEvent(controlState, { session_id: sessionId, seq: at, event: controlEvent });
        if (typeof controlEvent === "object" && "AcpConnectionUnavailable" in controlEvent) {
          retireHistoricalControls(controlEvent.AcpConnectionUnavailable, at);
        }
      }
      frameLog.push(frame);
      ws?.send(frame);
      if (prompt) {
        prompt.handoff_failure = failed.failure;
        ws?.send(JSON.stringify({ kind: "transcript_delta", delta: { Patch: { id: prompt.id, row: prompt } } }));
      }
      const row = foldEventToRow(event, at, nextGroup, openMessageGroup);
      if (row) {
        rowLog.push({ seq: at, row });
        ws?.send(JSON.stringify({ kind: "transcript_delta", delta: { Append: row } }));
      }
    }
    if (opts.emitNativeSnapshot !== false) sendNativeSnapshot();
  };

  const handle: AcpSessionMock = {
    sessionId,
    title,
    promptBodies: [],
    configOptionBodies: [],
    telemetryPings: [],
    pushEvents,
    sendReducedState: (patch) => sendNativeSnapshot(seq, { ...opts.reducedState, ...patch }),
    setRateLimit: (rateLimit) => {
      controlState = { ...controlState, rateLimit };
      sendNativeSnapshot();
    },
    setSessionFields: (patch) => {
      Object.assign(sessionFieldPatch, patch);
    },
    dropSocket: (refuse) => {
      refuseSockets = refuse;
      void ws?.close();
      ws = null;
    },
    acceptSockets: () => {
      refuseSockets = false;
    },
    socketConnections: () => connections,
    setNativeState: (receipt, atSeq) => {
      if (atSeq !== undefined) seq = Math.max(seq, atSeq);
      nativeReceipt = receipt;
      if (receipt.unavailable) retireHistoricalControls(receipt.unavailable, seq);
      sendNativeSnapshot(atSeq);
    },
    sendRawFrame: (atSeq, event) => ws?.send(JSON.stringify({ session_id: sessionId, seq: atSeq, event })),
  };

  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  for (const path of [
    "settings",
    "themes",
    "agents",
    "profiles",
    "groups",
    "devices",
    "docker/status",
    "system/update-status",
  ]) {
    await page.route(`**/api/${path}`, (r) =>
      r.fulfill({
        json: path === "docker/status" || path === "settings" || path === "system/update-status" ? {} : [],
      }),
    );
  }
  await page.route(
    (url) => url.pathname === "/api/agents",
    (r) =>
      r.fulfill({
        json: [
          {
            name: agent,
            display_name: agent === "claude" ? "Claude Code" : "Fake Agent",
            kind: "builtin",
            binary: agent,
            host_only: false,
            installed: true,
            install_hint: "",
            acp_capable: true,
            acp_installed: true,
          },
        ],
      }),
  );
  await page.route("**/api/about", (r) => r.fulfill({ json: opts.about ?? {} }));
  await page.route("**/api/telemetry/seen", (r) => {
    const body = r.request().postData();
    if (body) {
      try {
        handle.telemetryPings.push(JSON.parse(body));
      } catch {
        // Only well-formed pings are recorded.
      }
    }
    return r.fulfill({ status: 204 });
  });
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() === "POST") return r.fulfill({ status: 400 });
    const session = {
      id: sessionId,
      title,
      project_path: `/tmp/${title}`,
      group_path: "/tmp",
      tool: agent,
      status: opts.trashedAt || opts.archivedAt ? "Stopped" : "Running",
      yolo_mode: false,
      created_at: new Date().toISOString(),
      last_accessed_at: null,
      last_error: null,
      branch: null,
      main_repo_path: null,
      is_sandboxed: false,
      has_terminal: true,
      profile: "default",
      trashed_at: opts.trashedAt ?? null,
      archived_at: opts.archivedAt ?? null,
      workspace_repos: [],
      view: "structured",
      acp_worker_state:
        opts.workerState ??
        (opts.trashedAt || opts.archivedAt ? "stopped" : opts.workerStarting ? "resuming" : "running"),
      ...(opts.workerStarting ? { acp_agent: agent } : {}),
      ...(opts.acpSessionId || !(opts.unassigned || opts.workerStarting)
        ? { acp_session_id: opts.acpSessionId ?? "acp-mock" }
        : {}),
      ...(opts.rateLimitAutoResume === undefined ? {} : { rate_limit_auto_resume: opts.rateLimitAutoResume }),
      agent_profile: profileFor(agent),
      acp_providers: [
        { id: "api", label: "Anthropic API", description: "Direct api.anthropic.com" },
        { id: "bedrock", label: "Bedrock", description: "AWS credentials from the host" },
        { id: "vertex", label: "Vertex AI", description: "GCP credentials from the host" },
      ],
      ...opts.sessionFields,
      ...sessionFieldPatch,
    };
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: [
          session,
          ...(opts.otherTitle ? [{ ...session, id: `${sessionId}-other`, title: opts.otherTitle }] : []),
        ],
        workspace_ordering: [],
      },
    });
  });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  // Registered first: later, more specific routes win.
  await page.route("**/api/sessions/*/acp/**", (r) => r.fulfill({ json: {} }));
  await page.route("**/api/sessions/*/queue", (r) => r.fulfill({ json: queuedPrompts }));
  // Replay pages recent-first like the daemon so cold open and scroll-up paging run for real (#2236).
  // `?view=rows` returns rows with empty frames, as the daemon does.
  const isBoundary = (event: unknown): boolean =>
    typeof event === "object" && event !== null && ("UserPromptSent" in event || "UserDiffCommentsPrompt" in event);
  // Rows covering the same seq window as a frame page. `?view=rows` returns
  // the folded rows with an EMPTY `frames`, exactly like the daemon, so the
  // client's two-projection fetch gets its cursors from the frames leg.
  const rowsForWindow = (page: Array<{ seq: number }>) => {
    if (page.length === 0) return [];
    const lo = page[0]!.seq;
    const hi = page[page.length - 1]!.seq;
    return rowLog.filter((e) => e.seq >= lo && e.seq <= hi).map((e) => e.row);
  };
  await page.route(/\/acp\/replay(\?|$)/, (r) => {
    const url = new URL(r.request().url());
    const wantsRows = url.searchParams.get("view") === "rows";
    const limit = Number(url.searchParams.get("limit") ?? "1000");
    const frames = frameLog.map((f) => JSON.parse(f) as { seq: number; event: unknown });
    const highestSeq = frames.length > 0 ? frames[frames.length - 1]!.seq : 0;
    const lowestSeq = frames.length > 0 ? frames[0]!.seq : null;
    const beforeParam = url.searchParams.get("before");
    if (beforeParam != null) {
      const before = Number(beforeParam);
      const below = frames.filter((f) => f.seq < before);
      const hasMore = below.length > limit;
      let page = below.slice(Math.max(0, below.length - limit));
      if (hasMore) {
        const i = page.findIndex((f) => isBoundary(f.event));
        if (i > 0) page = page.slice(i);
      }
      return r.fulfill({
        json: {
          frames: wantsRows ? [] : page,
          ...(wantsRows ? { rows: rowsForWindow(page) } : {}),
          lost: false,
          highest_seq: highestSeq,
          lowest_seq: lowestSeq,
          next_cursor: page.length > 0 ? page[0]!.seq : null,
          has_more: hasMore,
        },
      });
    }
    const since = Number(url.searchParams.get("since") ?? "0");
    const newer = frames.filter((f) => f.seq > since);
    const page = newer.slice(0, limit);
    return r.fulfill({
      json: {
        frames: wantsRows ? [] : page,
        ...(wantsRows ? { rows: rowsForWindow(page) } : {}),
        lost: false,
        highest_seq: highestSeq,
        lowest_seq: lowestSeq,
        next_cursor: page.length > 0 ? page[page.length - 1]!.seq : null,
        has_more: newer.length > limit,
      },
    });
  });
  await page.route("**/api/sessions/*/acp/prompt", async (r) => {
    const body = JSON.parse(r.request().postData() ?? "{}") as AcpPromptBody;
    handle.promptBodies.push(body);
    if (opts.refusePrompt) {
      // Refused before admission, so nothing is published and the client reads the failure from HTTP alone.
      const refusals = Array.isArray(opts.refusePrompt) ? opts.refusePrompt : [opts.refusePrompt];
      const refusal = refusals[Math.min(handle.promptBodies.length - 1, refusals.length - 1)]!;
      return r.fulfill({ status: refusal.status, body: refusal.body ?? "refused" });
    }
    if (nativeReceipt.unavailable) {
      await r.fulfill({ status: 409, json: { disposition: "unavailable", unavailability: nativeReceipt.unavailable } });
      return;
    }
    if (!nativeReceipt.ready) {
      if (!nativeReceipt.wakeEligible) {
        await r.fulfill({ status: 409, json: { error: "native readiness is unconfirmed" } });
        return;
      }
      const id = body.prompt_id ?? `governed-${queuedPrompts.length + 1}`;
      queuedPrompts.push({ id, seq: queuedPrompts.length + 1, text: body.text, created_at: new Date().toISOString() });
      await r.fulfill({ status: 202, json: { disposition: "queued", queued_id: id } });
      return;
    }
    await r.fulfill({ json: {} });
    // The daemon echoes `UserPromptSent` before the agent replies; without it the composer stays working (#3417).
    pushEvents([{ UserPromptSent: { text: body.text, prompt_id: body.prompt_id ?? null } }]);
    pushEvents(opts.onPrompt?.(body) ?? []);
  });
  await page.route("**/api/sessions/*/acp/config-option", async (r) => {
    const body = JSON.parse(r.request().postData() ?? "{}") as {
      config_id: string;
      value: string;
    };
    handle.configOptionBodies.push(body);
    if (!nativeReceipt.ready || nativeReceipt.unavailable) {
      await r.fulfill({ status: 409, json: { error: "native input is unavailable" } });
      return;
    }
    await r.fulfill({ json: {} });
    pushEvents(opts.onConfigOption?.(body) ?? []);
  });

  await page.routeWebSocket(/\/sessions\/[^/]+\/ws(\?|$)/, () => {
    // no-op
  });
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (route) => {
    connections++;
    if (refuseSockets) {
      void route.close();
      return;
    }
    ws = route;
    route.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
    const since = Number(new URL(route.url()).searchParams.get("since") ?? "0");
    for (const frame of frameLog) {
      // pushEvents owns these serialized sequence envelopes.
      const envelope = JSON.parse(frame) as { seq: number };
      if (envelope.seq > since) route.send(frame);
    }
    route.send(
      JSON.stringify({
        kind: "transcript_snapshot",
        rows: rowLog.filter((entry) => entry.seq > since).map((entry) => entry.row),
        base_seq: since,
        has_more_history: false,
      }),
    );
    if (opts.emitNativeSnapshot !== false) sendNativeSnapshot();
  });

  pushEvents(opts.initialEvents ?? []);
  if (opts.reducedState) {
    const initial = currentControlSnapshot(controlState, nativeReceipt, seq);
    controlState = revokeNativeAuthority(
      applyReducedState(
        controlState,
        {
          ...initial.state,
          ...opts.reducedState,
          connection_ready: initial.state.connection_ready,
          connection_unavailable: initial.state.connection_unavailable,
          prompt_wake_eligible: initial.state.prompt_wake_eligible,
        },
        [],
        seq,
      ),
    );
  }
  return handle;
}

/** Deep link rather than a sidebar click, which fails at mobile widths. */
export async function openStructuredSession(page: Page, mock: AcpSessionMock) {
  await page.goto(`/session/${mock.sessionId}`);
  await expect(page.locator("header")).toBeVisible();
}

/** The Send label requires a current native receipt; socket-open alone grants nothing. */
export async function waitForComposerConnected(page: Page) {
  await expect(page.getByRole("button", { name: "Send message" })).toBeVisible({ timeout: 10_000 });
}

/* ── AcpEvent builders (externally-tagged serde shapes) ──────────── */

export function agentMessageChunk(text: string) {
  return { AgentMessageChunk: { text } };
}

export function stopped(reason = "end_turn") {
  return { Stopped: { reason } };
}

export function toolCallStarted(tc: { id: string; name: string; kind: string; args_preview: string }) {
  return {
    ToolCallStarted: {
      tool_call: { ...tc, started_at: new Date().toISOString() },
    },
  };
}

export function backgroundAgentLaunched(fields: {
  agent_id: string;
  tool_call_id: string;
  description: string;
  prompt: string;
  model: string;
}) {
  return {
    BackgroundAgentLaunched: { ...fields, started_at: new Date().toISOString() },
  };
}

export function configOptionsUpdated(options: unknown[]) {
  return { ConfigOptionsUpdated: { options } };
}

export function usageUpdated(usage: { used: number; size: number; cost: { amount: number; currency: string } | null }) {
  return { UsageUpdated: { usage } };
}
