import { notifySettingsChanged } from "./settingsEvents";
import { clientFormFactor } from "./formFactor";
import { reportError } from "./logger";
import type { SchemaSettings } from "./generated/settingsKeys";
import type {
  AgentLifecycleInfo,
  SessionResponse,
  RichDiffFilesResponse,
  RichFileContentsResponse,
  AgentInfo,
  ProfileInfo,
  ProfileSettingsResponse,
  HooksOverride,
  BrowseResponse,
  GroupInfo,
  ProjectInfo,
  ProjectOverrides,
  DockerStatusResponse,
  CreateFailure,
  CreateProgress,
  CreateStage,
  CreateSessionRequest,
  AgentExtensionDecision,
  AgentExtensionOffer,
  McpAccessChoice,
  CreationTrustFingerprint,
  ImportableSession,
  SettingsFieldDescriptor,
  SuggestionMapping,
  SuggestionProject,
  SuggestionPrefs,
  SuggestionPrepared,
  SuggestionPreset,
  SuggestionPresetEntry,
  SuggestionsSnapshot,
} from "./types";
import {
  PROMPT_ORIGIN_HEADERS,
  type AcpAttachment,
  type ConfigOptionDescriptor,
  type PromptAttachmentInput,
} from "./acpTypes";
import type { FreeTextOptions } from "./agentProfile";
import type { LivePaneControl } from "./liveControl";
import { homeShellClosed, homeShellPane, rememberHomeShell } from "./homeShells";
import { HOME_OWNER } from "./panes";
import { clearDeviceBindingSecret, getOrCreateDeviceBindingSecret } from "./deviceBinding";
import { scopeParam, type DiffScope } from "./diffScope";
import { notifySuggestionsChanged } from "./suggestionEvents";
import { notifyTelemetryConsent } from "./telemetryConsentEvents";
import { newRandomId } from "./randomId";

type Payload = Record<string, unknown>;

const asPayload = (value: unknown): Payload | null =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Payload) : null;

const readPayload = (res: Response): Promise<Payload | null> => res.json().then(asPayload, () => null);

const isStringList = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((item) => typeof item === "string");

const isNullableString = (value: unknown): value is string | null => value === null || typeof value === "string";

const everyRow = (value: unknown, matches: (row: Payload) => boolean): boolean =>
  Array.isArray(value) &&
  value.every((item: unknown) => {
    const row = asPayload(item);
    return row !== null && matches(row);
  });

const isUiSlot = (row: Payload): boolean => typeof row.slot === "string" && typeof row.id === "string";

interface Reply {
  ok: boolean;
  status: number;
  /** Parsed JSON body, or null when the body is not JSON. */
  payload: Payload | null;
}

type Failure = { kind: "error"; message: string };

async function send(url: string, init?: RequestInit): Promise<Reply> {
  const res = await fetch(url, init);
  return { ok: res.ok, status: res.status, payload: await readPayload(res) };
}

async function fetchOk(url: string, init?: RequestInit): Promise<boolean> {
  try {
    return (await fetch(url, init)).ok;
  } catch {
    return false;
  }
}

const jsonInit = (method: string, body?: unknown, headers: Record<string, string> = {}): RequestInit => ({
  method,
  headers: { "Content-Type": "application/json", ...headers },
  body: JSON.stringify(body),
});

const ACCEPT_JSON = { Accept: "application/json" };

const stringField = (payload: Payload | null | undefined, key: string): string | undefined =>
  typeof payload?.[key] === "string" ? (payload[key] as string) : undefined;

const rawMessage = (payload: Payload | null | undefined) => payload?.message as string | undefined;

const networkError = (e: unknown) => `Network error: ${e instanceof Error ? e.message : "connection failed"}`;

async function kindRequest<Ok>(
  url: string,
  init: RequestInit,
  toOk: (payload: Payload) => Ok | null,
  fallback: string | ((status: number) => string),
): Promise<Ok | Failure> {
  const reply = await send(url, init).catch(() => null);
  if (!reply) return { kind: "error", message: "Network error." };
  const ok = reply.ok && reply.payload ? toOk(reply.payload) : null;
  if (ok) return ok;
  const message =
    stringField(reply.payload, "message") ??
    (typeof fallback === "string" ? `${fallback} (HTTP ${reply.status}).` : fallback(reply.status));
  return { kind: "error", message };
}

async function okWithMessage(
  url: string,
  init: RequestInit,
): Promise<{ ok: boolean; message?: string; code?: string }> {
  try {
    const res = await fetch(url, init);
    if (res.ok) return { ok: true };
    const payload = (await res.json().catch(() => null)) as Payload | null;
    return {
      ok: false,
      message: stringField(payload, "message"),
      code: res.headers.get("AoE-Error-Code") ?? undefined,
    };
  } catch {
    return { ok: false };
  }
}

async function withBindingSecret<T extends { ok: boolean; error?: string }>(
  unavailable: string,
  request: (secret: string) => Promise<T>,
): Promise<T | { ok: false; error: string }> {
  let secret: string;
  try {
    secret = getOrCreateDeviceBindingSecret();
  } catch (err) {
    return { ok: false, error: err instanceof Error ? err.message : unavailable };
  }
  try {
    return await request(secret);
  } catch {
    return { ok: false, error: "Network error" };
  }
}

async function skillRequest<T extends { ok: boolean; error?: string; status?: number }>(
  url: string,
  init: RequestInit,
  onOk: (payload: Payload) => Omit<T, "ok" | "status">,
  failureExtra: Partial<T> = {},
): Promise<T> {
  try {
    const res = await fetch(url, init);
    const payload = (await res.json().catch(() => ({}))) as Payload;
    if (!res.ok) {
      return {
        ...failureExtra,
        ok: false,
        error: (payload.message as string | undefined) ?? `Server error (${res.status})`,
        status: res.status,
      } as T;
    }
    return { ok: true, ...onOk(payload), status: res.status } as T;
  } catch (e) {
    return { ok: false, ...failureExtra, error: networkError(e) } as T;
  }
}

const queuePath = (sessionId: string, promptId?: string) =>
  `/api/sessions/${encodeURIComponent(sessionId)}/queue${promptId === undefined ? "" : `/${encodeURIComponent(promptId)}`}`;

const sessionUpdate = (id: string, action: string, init: RequestInit) =>
  fetchJson<SessionResponse>(`/api/sessions/${encodeURIComponent(id)}/${action}`, init);

/** Folds a degraded worktree move's warning from the mutation `outcome` into `warnings`. */
function withMoveWarning(
  session: SessionResponse | null,
  pick: (outcome: Payload) => string | undefined,
): SessionResponse | null {
  const outcome = (session as (SessionResponse & { outcome?: Payload }) | null)?.outcome;
  const warning = outcome && pick(outcome);
  return session && warning ? { ...session, warnings: [...(session.warnings ?? []), warning] } : session;
}

const mcpPath = (name: string, action: string) => `/api/mcp/servers/${encodeURIComponent(name)}/${action}`;

// GET a JSON endpoint; returns null on non-2xx or network/parse errors.
async function fetchJson<T>(url: string, init?: RequestInit): Promise<T | null> {
  try {
    const res = await fetch(url, init);
    if (!res.ok) return null;
    return (await res.json()) as T;
  } catch {
    return null;
  }
}

// --- Sessions ---

/**
 * `GET /api/sessions/{id}/surfaces`: what this Session's runtime can serve a Client.
 * Each capability is `worker` where the Daemon carries it, `plugin` where the agent's
 * integration observes or answers it, and `none` where nothing does.
 */
export interface SessionSurfaces {
  runtime: "pane" | "worker";
  /** Absent on a worker runtime, whose agent is a piped adapter with no terminal. */
  terminal: { keys: boolean; live_send: string; attachment: string } | null;
  structured: {
    transcript: "worker" | "plugin" | "none";
    prompt: "worker" | "plugin" | "none";
    plan: "worker" | "plugin" | "none";
    approvals: "control" | "plugin" | "none";
    keys: boolean;
  };
}

/** Read-only, so it also works under `--read-only`. Null when the read failed. */
export function fetchSessionSurfaces(id: string, signal?: AbortSignal): Promise<SessionSurfaces | null> {
  return fetchJson<SessionSurfaces>(`/api/sessions/${encodeURIComponent(id)}/surfaces`, { signal });
}

export interface RuntimeCursor {
  epoch: string;
  revision: bigint;
}

export interface SessionReceipt {
  id: string;
  cursor: RuntimeCursor;
}

export interface SessionMutation {
  session: SessionResponse;
  cursor: RuntimeCursor;
}

export type SessionSettingOutcome =
  | { outcome: "committed"; mutation: SessionMutation }
  | { outcome: Exclude<SaveOutcome, "committed"> };

/** The one grouping and sort every Client shows, owned by the Daemon. */
export interface SidebarView {
  group_by: "project" | "group";
  sort: "custom" | "newest" | "last_activity" | "name";
  /** The Client kind that last changed the grouping or the sort. */
  changed_by?: "tui" | "web";
  /** The label of a plugin sort a web dashboard applies in place of `sort`. */
  web_plugin_sort?: string;
}

/** A web change of the shared view; `web_plugin_sort: null` clears the marker. */
export interface SidebarViewPatch {
  group_by?: SidebarView["group_by"];
  sort?: SidebarView["sort"];
  web_plugin_sort?: string | null;
}

export interface SessionsEnvelope {
  sessions: SessionResponse[];
  workspace_ordering: string[];
  /** Repository paths in the shared Custom order of the Repository headers. */
  repository_order?: string[];
  sidebar_view?: SidebarView;
  /** Each profile's Group paths in the Custom order of its Group headers. */
  group_order?: Record<string, string[]>;
  /** Each profile's hidden Groups with no hidden Group above them, those without Sessions included. */
  hidden_groups?: Record<string, string[]>;
  /** Trashed rows in the whole snapshot; the list itself omits them. */
  trashed_count?: number;
  /** The Daemon couldn't read everything, so a Session missing here may still exist. */
  incomplete?: boolean;
  cursor: RuntimeCursor;
}

function runtimeCursor(res: Response): RuntimeCursor | null {
  const epoch = res.headers.get("aoe-runtime-epoch");
  const revision = res.headers.get("aoe-runtime-revision");
  if (!epoch || revision === null || !/^\d+$/.test(revision)) return null;
  return { epoch, revision: BigInt(revision) };
}

async function sessionMutation(res: Response): Promise<SessionMutation | null> {
  if (!res.ok) return null;
  const cursor = runtimeCursor(res);
  if (!cursor) return null;
  return { session: (await res.json()) as SessionResponse, cursor };
}

async function sessionSettingOutcome(res: Response, id: string, expectedEpoch: string): Promise<SessionSettingOutcome> {
  if (!res.ok) return { outcome: res.status >= 500 ? "uncertain" : "rejected" };
  const mutation = await sessionMutation(res);
  if (
    !mutation ||
    mutation.session?.id !== id ||
    mutation.cursor.epoch !== expectedEpoch ||
    mutation.cursor.revision === 0n
  ) {
    return { outcome: "uncertain" };
  }
  return { outcome: "committed", mutation };
}

// The daemon marks these responses `no-cache` with an ETag, so the browser revalidates and an unchanged list costs
// headers only.
async function fetchScopedSessions(scope: "untrashed" | "trashed" | "all", signal?: AbortSignal) {
  try {
    const res = await fetch(`/api/sessions?state=${scope}`, { signal });
    if (!res.ok) return null;
    const cursor = runtimeCursor(res);
    if (!cursor) return null;
    return { ...((await res.json()) as Omit<SessionsEnvelope, "cursor">), cursor };
  } catch {
    return null;
  }
}

/** The sidebar list: everything but the trash, which `fetchTrashedSessions` loads on demand. */
export function fetchSessions(signal?: AbortSignal): Promise<SessionsEnvelope | null> {
  return fetchScopedSessions("untrashed", signal);
}

export function fetchTrashedSessions(signal?: AbortSignal): Promise<SessionsEnvelope | null> {
  return fetchScopedSessions("trashed", signal);
}

/** Every session in one snapshot, for callers that delete against the complete inventory. */
export function fetchAllSessions(signal?: AbortSignal): Promise<SessionsEnvelope | null> {
  return fetchScopedSessions("all", signal);
}

export interface ConversationSearchHit {
  session_id: string;
  seq: number;
  kind: string;
  snippet: string;
  match_count: number;
}

// Full-text search over session conversation content. Returns one hit per
// matching session, newest first. `signal` lets the caller abort a stale
// in-flight search when the query changes.
export async function searchConversations(query: string, signal?: AbortSignal): Promise<ConversationSearchHit[]> {
  const res = await fetchJson<{ results: ConversationSearchHit[] }>(
    `/api/sessions/search?q=${encodeURIComponent(query)}`,
    { signal },
  );
  return res?.results ?? [];
}

// --- Recent projects ---

export interface RecentProjectEntry {
  path: string;
  display_name: string;
  tool: string;
  last_used_at: string;
}

export interface RecentProjectsEnvelope {
  projects: RecentProjectEntry[];
}

// Persisted recent projects (newest first), so a project stays in the wizard
// Recent tab after its last session is deleted. Merged with the live
// session-derived list in ProjectStep.
export function fetchRecentProjects(): Promise<RecentProjectsEnvelope | null> {
  return fetchJson<RecentProjectsEnvelope>("/api/recent-projects");
}

/** An omitted list keeps its value on the Daemon; an empty one clears it. */
export interface WorkspaceOrderingPatch {
  order?: string[];
  repositories?: string[];
  /** The stored orders this write replaces; the Daemon refuses it with 409 once either changed. */
  base?: { order: string[]; repositories: string[] };
  /** With `base`, the sort and each named profile's Group order the write assumes; refused alike once changed. */
  base_sort?: SidebarView["sort"];
  base_groups?: Record<string, string[]>;
}

/** How a shared write ended: its receipt once committed, else `conflict` (refused for a stale `base`), `rejected`
 *  (refused or not sent), or `uncertain` (no answer, a server error or no receipt, so it may have landed). */
export type WriteResult =
  | { receipt: RuntimeCursor; failure?: undefined }
  | { receipt: null; failure: "conflict" | "rejected" | "uncertain" };

export const NOT_SENT: WriteResult = { receipt: null, failure: "rejected" };

// A write that never answers would hold polls off its value forever; past this it counts as failed.
export const WRITE_RECEIPT_DEADLINE_MS = 15_000;

function writeResult(res: Response): WriteResult {
  if (res.ok) {
    const receipt = runtimeCursor(res);
    return receipt ? { receipt } : { receipt: null, failure: "uncertain" };
  }
  if (res.status === 409) return { receipt: null, failure: "conflict" };
  return { receipt: null, failure: res.status >= 500 ? "uncertain" : "rejected" };
}

async function writeReceipt(url: string, init: RequestInit): Promise<WriteResult> {
  try {
    return writeResult(await fetch(url, { ...init, signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS) }));
  } catch {
    return { receipt: null, failure: "uncertain" };
  }
}

export function updateWorkspaceOrdering(patch: WorkspaceOrderingPatch): Promise<WriteResult> {
  return writeReceipt("/api/workspace-ordering", jsonInit("PUT", patch));
}

/** Arranges a Group's siblings as `siblings` lists them, then moves it one slot; a Group that did not move, or whose
 *  profile's Group order no longer has `base`'s sibling order, or whose sort is no longer `baseSort`, is `rejected`. */
export async function reorderGroup(
  group: { profile: string; path: string },
  direction: "up" | "down",
  siblings: string[],
  base?: string[],
  baseSort?: SidebarView["sort"],
): Promise<WriteResult> {
  try {
    const res = await fetch("/api/reorder", {
      ...jsonInit("POST", { target: "group", group, direction, siblings, base, base_sort: baseSort }),
      signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
    });
    const result = writeResult(res);
    if (!res.ok) return result;
    const outcome = (await res.json().catch(() => null)) as { status?: string } | null;
    if (!outcome) return { receipt: null, failure: "uncertain" };
    return outcome.status === "moved" ? result : NOT_SENT;
  } catch {
    return { receipt: null, failure: "uncertain" };
  }
}

/** `base_sort` is the sort the write replaces; it is refused with `conflict` once that changed. */
export function updateSidebarView(patch: SidebarViewPatch & { base_sort?: SidebarView["sort"] }): Promise<WriteResult> {
  return writeReceipt("/api/sidebar-view", jsonInit("PATCH", { ...patch, client: "web" }));
}

/** Clears this browser's plugin sort marker as its page goes away; `keepalive` lets the request outlive the page. */
export function clearWebPluginSortOnUnload(): void {
  void fetch("/api/sidebar-view", {
    ...jsonInit("PATCH", { web_plugin_sort: null, client: "web" }),
    keepalive: true,
  }).catch(() => {});
}

export type CreateGroupResult = { ok: true } | { ok: false; status: number; code: string | null };

/** Creates the Group `path` in `profile` with `sessions` moved into it, in one commit. */
export async function createGroup(profile: string, path: string, sessions: string[]): Promise<CreateGroupResult> {
  try {
    const res = await fetch("/api/groups", {
      ...jsonInit("POST", { profile, path, sessions }),
      signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
    });
    return res.ok ? { ok: true } : { ok: false, status: res.status, code: res.headers.get("aoe-error-code") };
  } catch {
    return { ok: false, status: 0, code: null };
  }
}

export interface EnsureSessionResult {
  ok: boolean;
  status?: "alive" | "restarted";
  error?: string;
  message?: string;
}

export async function ensureSession(id: string, signal?: AbortSignal): Promise<EnsureSessionResult> {
  try {
    const res = await fetch(`/api/sessions/${id}/ensure`, {
      method: "POST",
      signal,
    });
    const body = await readPayload(res);
    const message = stringField(body, "message");
    if (!res.ok) {
      return { ok: false, error: stringField(body, "error"), message: message ?? `Server error (${res.status})` };
    }
    const status = body?.status;
    return { ok: true, status: status === "alive" || status === "restarted" ? status : undefined, message };
  } catch (e) {
    if ((e as { name?: string }).name === "AbortError") {
      return { ok: false, error: "aborted" };
    }
    return {
      ok: false,
      message: e instanceof Error ? e.message : "Network error",
    };
  }
}

const TERMINAL_BUSY_BUDGET_MS = 30_000;

// A launch holds the lifecycle reservation, so a terminal opened meanwhile gets 409 lifecycle_busy until it ends.
// Only a launch is waited out: other busy operations (stop, purge, ...) are refused at once.
export async function ensureTerminal(
  id: string,
  index = 0,
  container = false,
  signal?: AbortSignal,
): Promise<EnsureSessionResult> {
  const path = container ? "container-terminal" : "terminal";
  const deadline = Date.now() + TERMINAL_BUSY_BUDGET_MS;
  for (let delay = 250; ; delay = Math.min(delay * 2, 1000)) {
    if (signal?.aborted) return { ok: false, error: "aborted" };
    let result: EnsureSessionResult;
    let launching: boolean;
    try {
      const res = await fetch(`/api/sessions/${id}/${path}?index=${index}`, {
        method: "POST",
        signal,
      });
      if (res.ok) return { ok: true };
      const body = await readPayload(res);
      if (signal?.aborted) return { ok: false, error: "aborted" };
      launching = body?.error === "lifecycle_busy" && body.operation === "launch";
      result = {
        ok: false,
        error: stringField(body, "error"),
        message: stringField(body, "message") ?? `Server error (${res.status})`,
      };
    } catch (e) {
      if (signal?.aborted) return { ok: false, error: "aborted" };
      return { ok: false, message: e instanceof Error ? e.message : "Network error" };
    }
    const remaining = deadline - Date.now();
    if (!launching || remaining <= 0) return result;
    await new Promise((resolve) => setTimeout(resolve, Math.min(delay, remaining)));
    if (signal?.aborted) return { ok: false, error: "aborted" };
    if (Date.now() >= deadline) return result;
  }
}

// Starts without an answer yet. The Daemon finishes one whose tab is gone, so none is aborted and a close waits for it.
const homeStarts = new Map<number, Promise<EnsureSessionResult>>();

/** Starts shell `index` of the home terminal, or finds the running one. */
export function ensureHomeTerminal(index: number): Promise<EnsureSessionResult> {
  const start = homeStarts.get(index) ?? startHomeTerminal(index).finally(() => homeStarts.delete(index));
  homeStarts.set(index, start);
  return start;
}

async function startHomeTerminal(index: number): Promise<EnsureSessionResult> {
  try {
    const res = await fetch(`/api/home-terminal?index=${index}`, { method: "POST" });
    const body = await readPayload(res);
    if (res.ok) {
      rememberHomeShell(index, body?.input_pane);
      return { ok: true };
    }
    return {
      ok: false,
      error: stringField(body, "error"),
      message: stringField(body, "message") ?? `Server error (${res.status})`,
    };
  } catch (e) {
    return { ok: false, message: e instanceof Error ? e.message : "Network error" };
  }
}

/** The home terminal's running shells, or null when the Daemon didn't say. */
export async function fetchHomeTerminals(): Promise<number[] | null> {
  const body = await fetchJson<{ running?: unknown }>("/api/home-terminal");
  return Array.isArray(body?.running) ? body.running.filter((i): i is number => typeof i === "number") : null;
}

function fileToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(reader.error ?? new Error("read failed"));
    reader.onload = () => {
      const result = reader.result as string;
      // Drop the `data:<mime>;base64,` prefix; the server wants raw base64.
      const comma = result.indexOf(",");
      resolve(comma >= 0 ? result.slice(comma + 1) : result);
    };
    reader.readAsDataURL(blob);
  });
}

/** Reads a sent prompt's stored attachment back as an upload, or null when it is gone. */
export async function loadStoredAttachment(a: AcpAttachment): Promise<PromptAttachmentInput | null> {
  try {
    const res = await fetch(a.url);
    if (!res.ok) return null;
    const dataB64 = await fileToBase64(await res.blob());
    return { kind: a.kind, mimeType: a.mimeType, ...(a.name ? { name: a.name } : {}), dataB64 };
  } catch {
    return null;
  }
}

const PASTE_IMAGE_MAX_BYTES = 5 * 1024 * 1024;

/** An image the Daemon did not store: over its size limit, not a format it accepts, or any other failure. */
export class PasteImageError extends Error {
  readonly reason: "too_large" | "unsupported" | "failed";
  constructor(reason: PasteImageError["reason"]) {
    super(`image upload ${reason}`);
    this.reason = reason;
  }
}

/** Returns the image path visible to the receiving terminal, or null if upload admission was revoked. */
export async function pasteImage(
  id: string,
  file: File,
  surface: LivePaneControl["surface"],
  canUpload: () => boolean,
): Promise<string | null> {
  if (!canUpload()) return null;
  // Refused before it is read and encoded; the Daemon's MAX_PASTE_IMAGE_BYTES still decides.
  if (file.size > PASTE_IMAGE_MAX_BYTES) throw new PasteImageError("too_large");
  let reply: Reply;
  try {
    const data = await fileToBase64(file);
    if (!canUpload()) return null;
    reply = await send(`/api/sessions/${id}/paste-image`, jsonInit("POST", { mime_type: file.type, data, surface }));
  } catch {
    throw new PasteImageError("failed");
  }
  const path = reply.ok ? stringField(reply.payload, "path") : undefined;
  if (path !== undefined) return path;
  if (reply.status === 413) throw new PasteImageError("too_large");
  // The Daemon's 400s for an encoded file are an empty one or bytes that are not an accepted image.
  throw new PasteImageError(reply.status === 400 ? "unsupported" : "failed");
}

/** Kill an extra terminal tab's host + container shells (index >= 1). Index 0
 *  is the primary terminal shared with the native TUI and cannot be killed
 *  from the web UI (the server rejects it); closing that tab only hides it. */
export function killTerminal(id: string, index: number): Promise<boolean> {
  if (id !== HOME_OWNER) return fetchOk(`/api/sessions/${id}/terminal?index=${index}`, { method: "DELETE" });
  const kill = homeKills.get(index) ?? killHomeTerminal(index).finally(() => homeKills.delete(index));
  homeKills.set(index, kill);
  return kill;
}

// Closes without an answer yet. A second one shares it: a later answer of its own could close a new tab with the number.
const homeKills = new Map<number, Promise<boolean>>();

/** Ends shell `index` of the home terminal. One that ended needs no request. */
async function killHomeTerminal(index: number): Promise<boolean> {
  try {
    await homeStarts.get(index);
    const pane = homeShellPane(index);
    if (pane !== null) {
      const init = jsonInit("DELETE", { input_pane: JSON.parse(pane) as unknown });
      const signal = AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS);
      if (!(await fetchOk(`/api/home-terminal?index=${index}`, { ...init, signal }))) return false;
    }
    homeShellClosed(index);
    return true;
  } catch {
    return false;
  }
}

export function getSessionDiffFiles(id: string, scope: DiffScope = "branch"): Promise<RichDiffFilesResponse | null> {
  const param = scopeParam(scope);
  return fetchJson<RichDiffFilesResponse>(`/api/sessions/${id}/diff/files${param ? `?scope=${param}` : ""}`);
}

/**
 * Fetch raw old/new contents plus a server-computed unified patch for a
 * file; the client renders the patch via `@pierre/diffs` without re-diffing.
 * See {@link RichFileContentsResponse}.
 */
export function getSessionFileContents(
  id: string,
  filePath: string,
  repoName?: string,
  scope: DiffScope = "branch",
): Promise<RichFileContentsResponse | null> {
  const params = new URLSearchParams({ path: filePath });
  if (repoName) params.set("repo", repoName);
  const param = scopeParam(scope);
  if (param) params.set("scope", param);
  return fetchJson<RichFileContentsResponse>(`/api/sessions/${id}/diff/file?${params.toString()}`);
}

/** URL of a diffed file's current worktree bytes, for opening in a new tab. */
export function sessionDiffRawFileUrl(id: string, filePath: string, repoName?: string): string {
  const params = new URLSearchParams({ path: filePath });
  if (repoName) params.set("repo", repoName);
  return `/api/sessions/${id}/diff/file/raw?${params.toString()}`;
}

export interface SessionFileResponse {
  content: string;
  is_binary: boolean;
  truncated: boolean;
  version?: string | null;
  edit_disabled_reason?: string | null;
}

export async function saveSessionFile(id: string, path: string, version: string, content: string) {
  const response = await send(`/api/sessions/${id}/file`, jsonInit("PUT", { path, version, content }));
  return { ok: response.ok, status: response.status, error: stringField(response.payload, "message") };
}

/**
 * Read a session file for the file viewer (#3088). Path may be project-relative
 * or an absolute path the agent touched this session; the server enforces
 * provenance confinement. See `GET /api/sessions/{id}/file`.
 */
export function getSessionFile(
  id: string,
  filePath: string,
  options: { editing?: boolean; versionOnly?: boolean } = {},
): Promise<SessionFileResponse | null> {
  const params = new URLSearchParams({ path: filePath });
  if (options.editing) params.set("editing", "true");
  if (options.versionOnly) params.set("version_only", "true");
  return fetchJson<SessionFileResponse>(`/api/sessions/${id}/file?${params.toString()}`);
}

/** URL of a session file's raw bytes, confined like {@link getSessionFile}, for opening in a new tab. */
export function sessionRawFileUrl(id: string, filePath: string): string {
  const params = new URLSearchParams({ path: filePath });
  return `/api/sessions/${id}/file/raw?${params.toString()}`;
}

// --- Settings ---

/** Sections and fields come from the server schema (`SchemaSettings`, generated), so a name the
 *  server lacks fails to compile. `hooks` and plugin sections are outside the schema. */
export type SettingsResponse = SchemaSettings & {
  hooks?: HooksOverride;
} & { [K in `plugin:${string}`]?: Record<string, unknown> };

export interface SystemHealthAgent {
  id: string;
  title: string;
  cpu_fraction: number | null;
  memory_bytes: number | null;
  procs: number | null;
  sandboxed: boolean;
}

export interface SystemHealth {
  status: "ok" | "warn" | "critical";
  cpu_fraction: number | null;
  memory_used_bytes: number;
  memory_total_bytes: number;
  load_average: [number, number, number] | null;
  swap_used_bytes: number;
  swap_total_bytes: number;
  agent_count: number;
  proc_count: number;
  agents: SystemHealthAgent[];
}

export function fetchSystemHealth(): Promise<SystemHealth | null> {
  return fetchJson<SystemHealth>("/api/system/health");
}

/** Settings as they apply: the served profile's overrides over the
 *  machine-wide values, or `profile`'s when named. */
export function fetchSettings(profile?: string, signal?: AbortSignal): Promise<SettingsResponse | null> {
  const params = profile ? `?profile=${encodeURIComponent(profile)}` : "";
  return fetchJson<SettingsResponse>(`/api/settings${params}`, signal && { signal });
}

/** The machine-wide layer alone, for editors that show or set the value a
 *  profile inherits. Anything honoring a setting reads `fetchSettings`. */
export function fetchMachineSettings(): Promise<SettingsResponse | null> {
  return fetchJson<SettingsResponse>("/api/settings?layer=machine", {
    signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS),
  });
}

async function announceSave(save: Promise<boolean>): Promise<boolean> {
  const ok = await save;
  if (ok) notifySettingsChanged();
  return ok;
}

/** `uncertain`: the write may have landed (network error, 5xx, or a failure after the server persisted). */
export type SaveOutcome = "committed" | "rejected" | "uncertain";

const POST_PERSIST_ERRORS = new Set(["partially_saved", "load_failed"]);

// Stamps each settings PATCH so the server can drop one that commits after a newer edit of the same field.
const writeTab = newRandomId();
let writeSeq = 0;

function saveOutcome({ ok, status, payload }: Reply): SaveOutcome {
  if (ok) return "committed";
  if (status >= 500 || POST_PERSIST_ERRORS.has(stringField(payload, "error") ?? "")) return "uncertain";
  return "rejected";
}

async function sendSave(url: string, init: RequestInit): Promise<SaveOutcome> {
  const headers = { ...(init.headers as Record<string, string>), "X-Aoe-Write-Stamp": `${writeTab}.${++writeSeq}` };
  try {
    return saveOutcome(await send(url, { ...init, headers }));
  } catch {
    return "uncertain";
  }
}

async function announceOutcome(save: Promise<SaveOutcome>): Promise<SaveOutcome> {
  const outcome = await save;
  if (outcome !== "rejected") notifySettingsChanged();
  return outcome;
}

/** Fetch this install's CityHall config bundle as TOML text (settings +
 *  projects), for an admin to hand to CityHall. Throws with the server's
 *  message so the Settings page can show why an export failed. */
export async function fetchCityHallBundle(): Promise<string> {
  const res = await fetch("/api/cityhall/bundle");
  if (!res.ok) {
    // The failure body is JSON (`{error, message}`); fall back to the status
    // when it is not, e.g. the 403 CityHall client mode returns.
    const detail = await readPayload(res);
    throw new Error(stringField(detail, "message") ?? `Export failed (HTTP ${res.status})`);
  }
  return res.text();
}

export interface LogsSnapshot {
  status: "available" | "missing" | "stdout" | "unavailable";
  /** Redacted server-side. */
  content: string;
  lineCount: number;
  truncated: boolean;
}

/** Redacted tail of the active log file; throws with the server's message. */
export async function fetchLogs(lines: number, signal?: AbortSignal): Promise<LogsSnapshot> {
  const res = await fetch(`/api/system/logs?lines=${lines}`, { signal });
  if (!res.ok) {
    const detail = await readPayload(res);
    throw new Error(stringField(detail, "message") ?? `Could not load logs (HTTP ${res.status})`);
  }
  return (await res.json()) as LogsSnapshot;
}

// The schema is static for the server's run, and the profile-settings write
// guard (`updateProfileSettings`) derives its section allowlist from it, so we
// cache the first successful fetch and reuse it instead of refetching on every
// save. A failed fetch is not cached, so the next call retries.
let schemaPromise: Promise<SettingsFieldDescriptor[] | null> | null = null;

/** A stalled request fails instead of holding up setup, so the user can retry. */
const SETUP_REQUEST_TIMEOUT_MS = 15_000;

/** Fetch the settings schema (single source of truth, #1692). The generic
 *  settings renderer builds form rows from these descriptors instead of
 *  hand-written per-field JSX. */
export function getSettingsSchema(): Promise<SettingsFieldDescriptor[] | null> {
  if (!schemaPromise) {
    const read: Promise<SettingsFieldDescriptor[] | null> = fetchJson<SettingsFieldDescriptor[]>(
      "/api/settings/schema",
      { signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS) },
    ).then((s) => {
      // A refresh overtook this read, so its schema may be out of date.
      if (schemaPromise !== read) return getSettingsSchema();
      if (!s) schemaPromise = null;
      else for (const listener of schemaListeners) listener(s);
      return s;
    });
    schemaPromise = read;
  }
  return schemaPromise;
}

const schemaListeners = new Set<(schema: SettingsFieldDescriptor[]) => void>();

/** Calls `listener` when a schema fetch succeeds, so a caller whose own fetch failed hears about a later retry.
 *  Returns the unsubscribe. */
export function onSettingsSchemaLoaded(listener: (schema: SettingsFieldDescriptor[]) => void): () => void {
  schemaListeners.add(listener);
  return () => schemaListeners.delete(listener);
}

/** Reads the schema again: turning a plugin on, off or to another version changes the settings it holds. */
export function refreshSettingsSchema(): Promise<SettingsFieldDescriptor[] | null> {
  schemaPromise = null;
  return getSettingsSchema();
}

/** Test-only seam: drop the cached schema so each test starts cold. */
export function resetSettingsSchemaCache(): void {
  schemaPromise = null;
}

// --- Plugins ---

export interface PluginView {
  id: string;
  name: string;
  version: string;
  description: string;
  /** Lucide kebab-case identity icon name, straight from the manifest. */
  icon: string | null;
  /** Resolved URL for the manifest's `icon_asset` (served from the plugin's
   *  install directory), null for a builtin or a plugin with no icon_asset. */
  icon_asset_url: string | null;
  enabled: boolean;
  builtin: boolean;
  /** Validation provenance: "builtin" | "featured" | "community" | "local" | "dev". */
  validation: string;
  source: string | null;
  capabilities: string[];
  /** UI slots the plugin declares it will render into (#2366), disclosed so the
   *  user sees the plugin modifies the dashboard. Not a capability (needs no
   *  grant). `slot` is the kebab-case slot name. */
  ui_contributions: { slot: string; id: string }[];
  granted: boolean;
  needs_reapproval: boolean;
  /** The installed commit or file hash, null when none is recorded. A reinstall can change it but not `version`. */
  revision?: string | null;
}

export interface PluginListResponse {
  plugins: PluginView[];
  load_errors: string[];
}

/** Outcome of a plugin enable/disable toggle. On success the server returns
 *  the refreshed list; on failure it returns the error JSON (403 read_only /
 *  elevation_required, or 400 plugin_error). A 403 `elevation_required` is
 *  handled globally by the fetch interceptor, which pops the passphrase
 *  prompt, the same as any other elevated request. */
export type PluginToggleResult = { kind: "ok"; data: PluginListResponse } | { kind: "error"; message: string };

export function fetchPlugins(): Promise<PluginListResponse | null> {
  return fetchJson<PluginListResponse>("/api/plugins");
}

/** A command's client-executed action (`api_version >= 6`). `open-ui-link` opens
 *  the `href` from the plugin's own per-session UI-state entry at `(slot, id)`. */
export type PluginClientAction = { kind: "open-ui-link"; slot: PluginUiSlot; id: string };

/** One active plugin command (`GET /api/plugins/commands`), normalized for the
 *  command palette and keymap. */
export interface PluginCommand {
  fqid: string;
  plugin_id: string;
  id: string;
  title: string;
  description: string;
  keybinds: string[];
  action: PluginClientAction | null;
}

export interface PluginCommandsResponse {
  commands: PluginCommand[];
}

export function fetchPluginCommands(): Promise<PluginCommandsResponse | null> {
  return fetchJson<PluginCommandsResponse>("/api/plugins/commands");
}

/** One plugin's update status (`GET /api/plugins/updates`). An on-demand
 *  network check, kept off the always-on plugin list. `available` is a short
 *  commit for an outdated GitHub source, "modified" for a changed local tree,
 *  or null when current. `error` is set when the check could not run. */
export interface PluginUpdateStatus {
  id: string;
  source: string;
  current: string;
  available: string | null;
  needs_update: boolean;
  error: string | null;
}

export type PluginUpdatesResult = { kind: "ok"; updates: PluginUpdateStatus[] } | { kind: "error"; message: string };

/** Check installed plugins for updates. Returns a discriminated result (like
 *  discoverPlugins) so this explicit action can report why it failed instead of
 *  silently doing nothing on an HTTP/network/JSON error. */
export async function fetchPluginUpdates(): Promise<PluginUpdatesResult> {
  try {
    return await kindRequest(
      "/api/plugins/updates",
      { headers: ACCEPT_JSON },
      (p) => (Array.isArray(p.updates) ? { kind: "ok" as const, updates: p.updates as PluginUpdateStatus[] } : null),
      "Update check failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** One discovery result (`GET /api/plugins/discover`). Repo-level: the dashboard
 *  has no install path, so it shows `install_command` for the user to copy. */
export interface PluginDiscoveryResult {
  slug: string;
  html_url: string;
  description: string | null;
  stars: number;
  badge: "installed" | "featured" | "unvetted";
  /** The featured index marks the manifest as declaring `[suggestions]`. */
  suggestions: boolean;
  install_command: string;
  /** The repo owner's GitHub avatar; a source-identity affordance, NOT the
   *  plugin's own icon (unknown until a manifest fetch, which discovery
   *  results never do). */
  source_avatar_url: string;
}

export type DiscoverResult = { kind: "ok"; results: PluginDiscoveryResult[] } | { kind: "error"; message: string };

/** Search the `aoe-plugin` GitHub topic. Returns the error message (notably the
 *  unauthenticated rate limit) so the UI can show it rather than failing
 *  silently. */
export async function discoverPlugins(query: string): Promise<DiscoverResult> {
  const qs = query.trim() ? `?q=${encodeURIComponent(query.trim())}` : "";
  try {
    return await kindRequest(
      `/api/plugins/discover${qs}`,
      { headers: ACCEPT_JSON },
      (p) => (Array.isArray(p.results) ? { kind: "ok" as const, results: p.results as PluginDiscoveryResult[] } : null),
      "Discovery failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** A plugin's manifest fields as shown in the detail modal (parsed leniently
 *  server-side, so a plugin targeting a newer api_version still renders). */
export interface PluginDetailManifest {
  id: string;
  name: string;
  version: string;
  description: string;
  api_version: number;
  capabilities: string[];
  ui_contributions: { slot: string; id: string }[];
  /** Screenshot/GIF previews, each resolved server-side to a raw.githubusercontent.com URL. */
  screenshots: { src: string; alt: string; caption: string }[];
  /** Lucide kebab-case identity icon name. */
  icon: string | null;
  /** The manifest's `icon_asset`, resolved server-side to a raw.githubusercontent.com URL. */
  icon_asset_url: string | null;
}

/** On-demand detail for one plugin source (`GET /api/plugins/details`): manifest
 *  fields plus the repo's published release tags (the available versions). */
export interface PluginDetail {
  source: string;
  manifest: PluginDetailManifest | null;
  manifest_error: string | null;
  release_tags: string[];
}

export type PluginDetailResult = { kind: "ok"; detail: PluginDetail } | { kind: "error"; message: string };

function isPluginDetail(payload: Payload): payload is Payload & PluginDetail {
  const manifest = asPayload(payload.manifest);
  return (
    typeof payload.source === "string" &&
    isNullableString(payload.manifest_error) &&
    isStringList(payload.release_tags) &&
    (payload.manifest === null ||
      (manifest !== null &&
        typeof manifest.id === "string" &&
        typeof manifest.name === "string" &&
        typeof manifest.version === "string" &&
        typeof manifest.description === "string" &&
        typeof manifest.api_version === "number" &&
        isStringList(manifest.capabilities) &&
        everyRow(manifest.ui_contributions, isUiSlot) &&
        everyRow(
          manifest.screenshots,
          (image) =>
            typeof image.src === "string" && typeof image.alt === "string" && typeof image.caption === "string",
        ) &&
        isNullableString(manifest.icon) &&
        isNullableString(manifest.icon_asset_url)))
  );
}

/** Fetch a plugin source's detail (manifest + release tags) for the modal.
 *  Only gh:owner/repo sources are supported server-side. */
export async function fetchPluginDetails(source: string): Promise<PluginDetailResult> {
  try {
    return await kindRequest(
      `/api/plugins/details?source=${encodeURIComponent(source)}`,
      { headers: ACCEPT_JSON },
      (p) => (isPluginDetail(p) ? { kind: "ok" as const, detail: p } : null),
      "Details failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** One UI slot disclosed in an update consent (mirrors the engine `UiView`). */
export interface PluginUpdateUiView {
  slot: string;
  id: string;
  /** The command a page's terminal view runs on the host. */
  terminal?: string;
}

/** One changelog item between the installed and target version: a release's
 *  notes, or a single commit subject. Mirrors Rust `ChangelogEntry`. */
export type PluginChangelogEntry =
  | { kind: "release"; tag: string; body: string | null; published_at: string | null }
  | { kind: "commit"; sha: string; subject: string; url: string | null };

/** What changed between the installed version and the update target, mirroring
 *  Rust `UpdateChangelog`. `unavailable_reason` distinguishes "could not load"
 *  from "no entries" (both leave `entries` empty); `truncated` flags that more
 *  existed than are shown. */
export interface PluginUpdateChangelog {
  entries: PluginChangelogEntry[];
  truncated: boolean;
  unavailable_reason: string | null;
  /** GitHub URL for the full history (releases page or compare view), shown when
   *  the changelog is truncated. */
  more_url: string | null;
}

export interface PluginAgentKey {
  kind: "literal" | "named";
  value: string;
}

export type PluginAgentYolo =
  | { kind: "flag"; flag: string }
  | { kind: "always" }
  | { kind: "env"; key: string; value: string }
  | { kind: "either_generation"; legacy_help_flag?: string; legacy: PluginAgentYolo; current: PluginAgentYolo };

export interface PluginAgentLaunch {
  aliases?: string[];
  oneshot_flag?: string;
  oneshot_flag_takes_prompt?: boolean;
  instruction_flag?: string;
  model_flag?: string;
  session_name_flag?: string;
  oneshot_cheap_model?: string;
  resume_command?: string;
  managed_argv?: {
    value_options?: string[];
    switches?: string[];
    forbidden_subcommands?: string[];
    selector_flags?: string[];
    hook_disabling?: string[];
    hook_disabling_unless?: { option: string; contains: string }[];
  };
  startup_turns?: {
    value_options?: string[];
    optional_value_options?: string[];
    switches?: string[];
  };
  fork?: { args: string };
  yolo?: PluginAgentYolo;
  container_env?: Record<string, string>;
  /** Environment the launch adds on the host and in a sandbox, templated over
   *  `cwd`, `home`, `instance_dir`, `instance_id` and `launch_id`. */
  env?: Record<string, string>;
  install_hint?: string;
  host_only?: boolean;
  send_keys_enter_delay_ms?: number;
  resume?:
    | { kind: "flag"; flag: string }
    | { kind: "flag_pair"; existing: string; new_session: string }
    | { kind: "subcommand"; command: string };
  capture?: {
    backend: "omp";
    host: "pane_scoped" | "unsupported";
    sandbox: "pane_scoped" | "unsupported";
  };
}

/** The declared client profile, mirroring the Rust `AgentProfileDeclaration`. */
export interface PluginAgentProfile {
  parent_meta_namespaces?: string[];
  supports_exit_plan_mode?: boolean;
  supports_wakeup_tools?: boolean;
  emits_heartbeat_keepalives?: boolean;
  supports_subagents?: boolean;
  todos?: boolean;
  skills?: boolean;
  subagent_tool_names?: string[];
  mcp_prefixes?: string[];
  mcp_title_separator?: string | null;
  card_aliases?: Partial<Record<"execute" | "read" | "edit" | "delete" | "search" | "fetch" | "think", string[]>>;
  special_titles?: Partial<Record<"skill_names" | "workflow_names", string[]>>;
  memory_path_regex?: string | null;
  mobile_monitor_only?: boolean;
  free_text_options?: FreeTextOptions | null;
  clear_aliases?: string[];
  compact_aliases?: string[];
  clear_requires_driven_reset?: boolean | null;
  yolo_mode_id?: string | null;
  legacy_mode_fallback?: boolean | null;
  use_agent_wording?: boolean | null;
  sign_in?: { command: string; api_key_env: string; sandbox_command?: string | null } | null;
  startup_error_hints?: { match: string; title: string; body: string; docs_url?: string | null }[];
  startup_banner?: { gate?: string | null; lines: string[] } | null;
}

export interface PluginAcpDeclaration {
  id: string;
  aliases?: string[];
  display_name: string;
  proxy: { command: string };
  adapter?: {
    upstream_package: string;
    upstream_pin: string;
    package_dir: string;
    agent_cli?: { binary: string; env: string; display_name?: string };
    binary?: { assets: Record<string, string>; digests: "sha256_asset" | "release_api" };
  };
  adapter_args?: string[];
  structured_fork?: boolean;
  env?: { allowlist?: string[]; host_only?: string[]; defaults?: Record<string, string> };
  compat?: { expected_agent_name?: string; min_version?: string; capability_min_versions?: Record<string, string> };
  profile?: { modes?: { id: string; approval_class: string }[]; initial_mode?: string };
  failure_policy: "neutral_boot" | "refuse";
  transcript_shared_with_cli?: boolean;
}

export interface PluginAgentPaneRule {
  status: "running" | "waiting" | "idle" | "error";
  contains?: string;
  regex?: string;
}

export interface PluginAgentSandboxMount {
  host_dir: string;
  container_dir: string;
  copy_files?: string[];
  copy_dirs?: string[];
  preserve_files?: string[];
  follow_imports_in?: string[];
  home_seed_files?: { name: string; seed: string }[];
}

export interface PluginAgentIntegration {
  tool: string;
  acp?: PluginAcpDeclaration;
  command?: string;
  provider_versions?: string[];
  replies?: boolean;
  launch?: PluginAgentLaunch;
  detection?: { mode: "native_only" | "native_or_pane"; pane?: PluginAgentPaneRule[] };
  profile?: PluginAgentProfile;
  reply_fallback?: { allow: PluginAgentKey[]; deny: PluginAgentKey[]; allow_always?: PluginAgentKey[] };
  sandbox_mounts?: PluginAgentSandboxMount[];
}

/** Structured disclosure for a capability-expanding plugin update, mirroring the
 *  Rust `UpdateConsent`. Drives the consent modal. */
export interface PluginUpdateConsent {
  id: string;
  from_version: string;
  to_version: string;
  prior_capabilities: string[];
  new_capabilities: string[];
  added_capabilities: string[];
  removed_capabilities: string[];
  ui: PluginUpdateUiView[];
  agent_integrations: PluginAgentIntegration[];
  build_steps: string[];
  /** Container path a sandboxed provider's integration reports are read from. */
  sandbox_report_dir: string;
  runtime_change: string | null;
  trust_downgrade: boolean;
  /** Files the plugin runs that were edited since the last approval; the update discards the edits. */
  replaced_files: string[];
  fingerprint: string;
  stays_active_if_declined: boolean;
  changelog: PluginUpdateChangelog;
}

/** Result of `GET /api/plugins/{id}/update/preview`: a tagged union mirroring the
 *  Rust `UpdatePreview`. */
export type PluginUpdatePreview =
  | { kind: "no_update" }
  | { kind: "safe_update"; to_version: string; fingerprint: string; changelog: PluginUpdateChangelog }
  | { kind: "consent_required"; consent: PluginUpdateConsent; dismissed: boolean };

export type PluginUpdatePreviewResult =
  | { kind: "ok"; preview: PluginUpdatePreview }
  | { kind: "error"; message: string };

/** Validate a preview payload against the discriminated union, so a drifted
 *  server response is rejected rather than passed on: a safe_update must carry a
 *  string fingerprint (else the apply would send no pin) and a consent_required
 *  must carry a consent object (else the modal path would blow up). */
function isValidPreview(payload: Payload): payload is PluginUpdatePreview {
  switch (payload.kind) {
    case "no_update":
      return true;
    case "safe_update":
      return typeof payload.fingerprint === "string";
    case "consent_required":
      return typeof payload.consent === "object" && payload.consent !== null;
    default:
      return false;
  }
}

/** Classify the available update for one installed plugin (no install happens).
 *  When consent is required the payload carries the full disclosure. */
export async function previewPluginUpdate(id: string): Promise<PluginUpdatePreviewResult> {
  try {
    return await kindRequest(
      `/api/plugins/${encodeURIComponent(id)}/update/preview`,
      { headers: ACCEPT_JSON },
      (p) => (isValidPreview(p) ? { kind: "ok" as const, preview: p } : null),
      "Update preview failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** Start a host-side update job, pinned to the fingerprint the user saw. The
 *  update runs as a job (like install/uninstall) so its build is observable;
 *  poll the returned job id with `fetchPluginJob`. A fingerprint mismatch (the
 *  remote moved since the preview) surfaces as a failed job, which the UI
 *  recovers from by re-previewing. */
export async function applyPluginUpdate(id: string, expectedFingerprint: string | null): Promise<PluginJobStartResult> {
  return startPluginJob(`/api/plugins/${encodeURIComponent(id)}/update/apply`, {
    expected_fingerprint: expectedFingerprint,
  });
}

/** Structured install disclosure (`POST /api/plugins/install/preview`),
 *  mirroring the Rust `InstallConsent`. Drives the install consent modal. */
export interface PluginInstallConsent {
  id: string;
  version: string;
  source: string;
  /** One line stating what is being installed (resolved release, ref, etc). */
  notice: string;
  /** The source is off the audited-release default path; warn on it. */
  unverified: boolean;
  /** Trust class: "featured" | "community" | "local". */
  validation: string;
  capabilities: string[];
  ui: PluginUpdateUiView[];
  agent_integrations: PluginAgentIntegration[];
  build_steps: string[];
  /** Container path a sandboxed provider's integration reports are read from. */
  sandbox_report_dir: string;
  fingerprint: string;
}

function isPluginInstallConsent(payload: Payload): payload is Payload & PluginInstallConsent {
  return (
    typeof payload.id === "string" &&
    typeof payload.version === "string" &&
    typeof payload.source === "string" &&
    typeof payload.notice === "string" &&
    typeof payload.unverified === "boolean" &&
    typeof payload.validation === "string" &&
    isStringList(payload.capabilities) &&
    everyRow(payload.ui, (row) => isUiSlot(row) && (row.terminal === undefined || typeof row.terminal === "string")) &&
    everyRow(payload.agent_integrations, (row) => typeof row.tool === "string") &&
    isStringList(payload.build_steps) &&
    typeof payload.sandbox_report_dir === "string" &&
    typeof payload.fingerprint === "string"
  );
}

export type PluginInstallPreviewResult =
  | { kind: "ok"; consent: PluginInstallConsent }
  | { kind: "error"; message: string };

/** Classify a gh: install candidate and return its disclosure, without
 *  installing. Backs the install consent modal. */
export async function previewPluginInstall(source: string): Promise<PluginInstallPreviewResult> {
  try {
    return await kindRequest(
      "/api/plugins/install/preview",
      jsonInit("POST", { source }, ACCEPT_JSON),
      (p) => (isPluginInstallConsent(p) ? { kind: "ok" as const, consent: p } : null),
      "Install preview failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** Outcome of starting a lifecycle job: a job id to poll, or an error (403
 *  read_only / elevation_required is handled by the fetch interceptor). */
export type PluginJobStartResult = { kind: "ok"; jobId: string } | { kind: "error"; message: string };

async function startPluginJob(url: string, body: unknown): Promise<PluginJobStartResult> {
  try {
    return await kindRequest(
      url,
      jsonInit("POST", body, ACCEPT_JSON),
      (p) => (typeof p.job_id === "string" ? { kind: "ok" as const, jobId: p.job_id } : null),
      "Request failed",
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** Start a host-side install job for an approved gh: source. Poll the returned
 *  job id with `fetchPluginJob`. */
export async function startPluginInstall(source: string, expectedFingerprint: string): Promise<PluginJobStartResult> {
  return startPluginJob("/api/plugins/install", { source, expected_fingerprint: expectedFingerprint });
}

/** Start a host-side uninstall job for an installed external plugin. */
export async function startPluginUninstall(id: string): Promise<PluginJobStartResult> {
  return startPluginJob(`/api/plugins/${encodeURIComponent(id)}/uninstall`, {});
}

/** A lifecycle job's status, mirroring the Rust `PluginJobStatus` tag. */
export type PluginJobState = { state: "running" } | { state: "succeeded" } | { state: "failed"; error: string };

/** A lifecycle job plus a bounded tail of its host-side log
 *  (`GET /api/plugins/jobs/{id}`). */
export interface PluginJob {
  job: {
    id: string;
    kind: "install" | "update" | "uninstall";
    target: string;
    status: PluginJobState;
    started_at: number;
    finished_at: number | null;
  };
  log: {
    path: string;
    exists: boolean;
    tail: string;
    lines_returned: number;
    truncated: boolean;
  };
}

export type PluginJobResult = { kind: "ok"; job: PluginJob } | { kind: "error"; status: number; message: string };

function isPluginJob(payload: Payload): payload is Payload & PluginJob {
  const job = asPayload(payload.job);
  const log = asPayload(payload.log);
  const status = asPayload(job?.status);
  return (
    job !== null &&
    log !== null &&
    typeof job.id === "string" &&
    (job.kind === "install" || job.kind === "update" || job.kind === "uninstall") &&
    typeof job.target === "string" &&
    (status?.state === "running" ||
      status?.state === "succeeded" ||
      (status?.state === "failed" && typeof status.error === "string")) &&
    typeof job.started_at === "number" &&
    (job.finished_at === null || typeof job.finished_at === "number") &&
    typeof log.path === "string" &&
    typeof log.exists === "boolean" &&
    typeof log.tail === "string" &&
    typeof log.lines_returned === "number" &&
    typeof log.truncated === "boolean"
  );
}

/** Fetch a lifecycle job's status plus a tail of its log. Polled by the
 *  progress modal until the job reaches a terminal state. The HTTP `status` is
 *  preserved so the caller can tell a terminal 404 (the job is gone, e.g. after
 *  a daemon restart) from a transient failure worth retrying. */
export async function fetchPluginJob(jobId: string, tail = 200): Promise<PluginJobResult> {
  try {
    const reply = await send(`/api/plugins/jobs/${encodeURIComponent(jobId)}?tail=${tail}`, {
      headers: ACCEPT_JSON,
    }).catch(() => null);
    if (!reply) return { kind: "error", status: 0, message: "Network error." };
    const { ok, status, payload } = reply;
    if (ok && payload && isPluginJob(payload)) {
      return { kind: "ok", job: payload };
    }
    return { kind: "error", status, message: stringField(payload, "message") ?? `Job status failed (HTTP ${status}).` };
  } catch {
    return { kind: "error", status: 0, message: "Network error." };
  }
}

export type PluginDismissResult = { kind: "ok" } | { kind: "error"; message: string };

/** Record an in-app decline of an available update so it stops nagging until the
 *  next version. */
export async function dismissPluginUpdate(id: string, fingerprint: string): Promise<PluginDismissResult> {
  try {
    const res = await fetch(`/api/plugins/${encodeURIComponent(id)}/update/dismiss`, jsonInit("POST", { fingerprint }));
    if (res.ok) return { kind: "ok" };
    const payload = (await res.json().catch(() => null)) as Payload | null;
    return { kind: "error", message: stringField(payload, "message") ?? `Dismiss failed (HTTP ${res.status}).` };
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

// Plugin UI extension points (#2366).

/** Display tone a plugin attaches to a slot entry or notification. The host
 *  validates it to this closed set; each surface maps it to a color. */
export type PluginUiTone = "neutral" | "info" | "success" | "warn" | "danger";

/** The host-rendered slots, kebab-case as the host serializes them. */
export type PluginUiSlot =
  | "status-bar"
  | "header-start"
  | "row-badge"
  | "row-column"
  | "sort-key"
  | "filter-facet"
  | "card"
  | "pane"
  | "composer-action"
  | "detail-badge"
  | "composer-status"
  | "home-pane"
  | "page"
  | "notification";

/** One piece of UI state a worker pushed. `payload` shape is determined by
 *  `slot`; the dashboard renders it (no plugin code runs here). */
export interface PluginUiEntry {
  plugin_id: string;
  /** The plugin's manifest display name, resolved by the Daemon when present. */
  plugin_name?: string;
  slot: PluginUiSlot;
  id: string;
  session_id?: string;
  /** A pane whose `payload` is a stub; its content is fetched on open. */
  lazy?: boolean;
  payload: Record<string, unknown>;
}

/** A notification pushed via `ui.notify`. `seq` is monotonic so the client
 *  toasts each one exactly once. */
export interface PluginUiNotification {
  seq: number;
  plugin_id: string;
  tone: PluginUiTone;
  title: string;
  body?: string;
  session_id?: string;
  /** A URL a worker asked the surface to open (`ui.open_url`). When present the
   *  toast is rendered as click-to-open: a browser blocks `window.open` from an
   *  async push, so the open happens on the user's click. Always http/https. */
  href?: string;
  /** A dashboard path to a deep-linked plugin page (`ui.notify` `link`). The toast keeps its tone and opens the path on click. */
  link?: string;
}

/** A page an active plugin declares; `url` serves its HTML to a sandboxed frame. */
export interface PluginPage {
  plugin_id: string;
  id: string;
  title: string;
  icon: string | null;
  url: string;
  /** The plugin's granted capabilities; the page bridge gates on them. */
  capabilities: string[];
  /** The page takes the `?link=` value of its dashboard URL over the bridge. Absent on older daemons. */
  deep_link?: boolean;
  /** The page's plugin answers the command palette's search. Absent on older daemons. */
  search?: boolean;
  /** The worker that answers it now, which another start names differently. Absent while none can. */
  search_worker?: string;
  /** Where a wide screen lists the page. Absent on older daemons, which list every page in the header. */
  placement?: "header" | "sidebar";
  /** The page's `openSession` opens a split view with that session. Absent on older daemons. */
  split_view?: boolean;
  /** The page may load `https:` images, as a featured plugin's may. Absent on older daemons. */
  web_images?: boolean;
  /** The page's `visible_when` setting is off: no list shows it, and its URL still opens it. Absent on older daemons. */
  hidden?: boolean;
  /** Changes when an update replaces the page's file. Absent on older daemons, or when the file can't be read. */
  revision?: string | null;
}

/** What a page's plugin found, best first; the Daemon has checked and cut it. */
export interface PluginSearchResults {
  /** How many the plugin has, which can be more than `results`. */
  total: number;
  results: {
    title: string;
    /** The page's `?link=` value. */
    link: string;
    detail?: string;
    meta?: string;
    status?: { text: string; tone?: PluginUiTone; icon?: string };
    at?: string;
  }[];
}

/** Null when the plugin gave no answer. */
export function searchPluginPage(
  pageUrl: string,
  query: string,
  signal?: AbortSignal,
): Promise<PluginSearchResults | null> {
  return fetchJson<PluginSearchResults>(`${pageUrl}/search?q=${encodeURIComponent(query)}`, { signal });
}

export interface PluginUiState {
  entries: PluginUiEntry[];
  notifications: PluginUiNotification[];
  /** Absent on older daemons. */
  pages?: PluginPage[];
  /** Mutation counter per plugin, then per scope (session id, or `""` for global). Absent on older daemons. */
  revisions?: Record<string, Record<string, number>>;
  /** Changes when the active plugin registry changes, even without new entries. Absent on older daemons. */
  registry_revision?: number;
  /** Changes when the effective configuration changes, even without new entries. Absent on older daemons. */
  config_revision?: number;
}

/** A plugin's sessions in its worker's `sessions.list` row shape; null unless it declares `session.read`. */
export function fetchPluginSessions(
  pluginId: string,
  init?: RequestInit,
): Promise<{ sessions: Record<string, unknown>[] } | null> {
  return fetchJson(`/api/plugins/${encodeURIComponent(pluginId)}/sessions`, init);
}

/** The host's aggregated UI-state snapshot. Returns an empty state (not null)
 *  shape on the server when no plugin host is running. */
export function fetchPluginUiState(init?: RequestInit): Promise<PluginUiState | null> {
  return fetchJson<PluginUiState>("/api/plugins/ui-state", init);
}

/** The content of a lazy pane, rendered by its worker on request; null when it cannot be rendered. */
export function fetchPluginPane(
  pluginId: string,
  paneId: string,
  sessionId: string,
  signal?: AbortSignal,
): Promise<Record<string, unknown> | null> {
  const query = new URLSearchParams({ session_id: sessionId });
  return fetchJson(`/api/plugins/${encodeURIComponent(pluginId)}/panes/${encodeURIComponent(paneId)}?${query}`, {
    signal,
  });
}

/** The address to frame a page's `url` at, or null when refused. With token sign-in it carries a one-time ticket; with device binding the ticket rides an HttpOnly cookie. */
export async function mintPluginPageTicket(url: string): Promise<string | null> {
  const reply = await send(`${url}/ticket`, { method: "POST" }).catch(() => null);
  if (!reply?.ok) return null;
  const ticket = stringField(reply.payload, "ticket");
  return ticket ? `${url}?ticket=${ticket}` : url;
}

function isPluginList(payload: Payload): payload is Payload & PluginListResponse {
  return (
    isStringList(payload.load_errors) &&
    everyRow(
      payload.plugins,
      (row) =>
        typeof row.id === "string" &&
        typeof row.name === "string" &&
        typeof row.version === "string" &&
        typeof row.description === "string" &&
        isNullableString(row.icon) &&
        isNullableString(row.icon_asset_url) &&
        typeof row.enabled === "boolean" &&
        typeof row.builtin === "boolean" &&
        typeof row.validation === "string" &&
        isNullableString(row.source) &&
        isStringList(row.capabilities) &&
        everyRow(row.ui_contributions, isUiSlot) &&
        typeof row.granted === "boolean" &&
        typeof row.needs_reapproval === "boolean" &&
        (row.revision === undefined || isNullableString(row.revision)),
    )
  );
}

export async function setPluginEnabled(id: string, enabled: boolean): Promise<PluginToggleResult> {
  try {
    return await kindRequest(
      `/api/plugins/${encodeURIComponent(id)}/enabled`,
      jsonInit("POST", { enabled }),
      (p) => (isPluginList(p) ? { kind: "ok" as const, data: p } : null),
      (status) => `Failed to ${enabled ? "enable" : "disable"} plugin (${status}).`,
    );
  } catch {
    return { kind: "error", message: "Network error." };
  }
}

/** A worker accepted an action. `baselineRevision` is the scope's UI mutation
 *  counter the host read before forwarding; the UI action can hold its spinner
 *  until the polled counter moves off this value. `null` means the daemon did
 *  not report a baseline (older daemon), so the caller skips the wait and just
 *  clears when the POST settles. */
export interface PluginActionAccepted {
  baselineRevision: number | null;
}

/**
 * Forward a plugin UI action (e.g. a "Refresh" or composer button) to the
 * plugin's worker. Fire-and-forget at the worker: the worker runs the named
 * method and re-pushes its UI state, which a later ui-state poll renders.
 * `sessionId` scopes the baseline revision to the firing UI's session. Returns the
 * accepted baseline (or null if the daemon omitted one), or null on read-only
 * (403), no running worker (404), or network failure.
 */
export async function invokePluginAction(
  pluginId: string,
  method: string,
  sessionId?: string,
  params: Record<string, unknown> = {},
): Promise<PluginActionAccepted | null> {
  try {
    // The Daemon answers without waiting for the worker, so a slow action never runs into this.
    const res = await fetch(`/api/plugins/${encodeURIComponent(pluginId)}/action`, {
      ...jsonInit("POST", { method, params, session_id: sessionId ?? null }),
      signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
    });
    if (!res.ok) return null;
    const payload = (await res.json().catch(() => null)) as Payload | null;
    // A missing baseline is a sentinel, not revision 0, which would wedge the spinner.
    const revision = payload?.baseline_revision;
    return { baselineRevision: typeof revision === "number" ? revision : null };
  } catch {
    return null;
  }
}

/** A declared call may run for 60 s; the rest is for moving up to 16 MiB each way. */
const PLUGIN_WORKER_CALL_TIMEOUT_MS = 180_000;

/** Calls a worker method the plugin's manifest lists in `provider_calls` and returns its reply. A failure carries
 *  the Daemon's reason, or none when the Daemon gave no readable answer. */
export async function callPluginWorker(
  pluginId: string,
  name: string,
  params: Record<string, unknown>,
): Promise<{ ok: true; result: unknown } | { ok: false; message?: string }> {
  try {
    const res = await fetch(`/api/plugins/${encodeURIComponent(pluginId)}/provider-calls/${encodeURIComponent(name)}`, {
      ...jsonInit("POST", params),
      signal: AbortSignal.timeout(PLUGIN_WORKER_CALL_TIMEOUT_MS),
    });
    if (res.ok) return { ok: true, result: await res.json() };
    return { ok: false, message: stringField((await res.json()) as Payload | null, "message") };
  } catch {
    return { ok: false };
  }
}

/**
 * Invoke an action-less plugin command (`POST /api/plugins/commands/{fqid}/invoke`).
 * These commands (e.g. the GitHub plugin's `status` / `refresh`) carry no client
 * `action`, so the host dispatches a fixed `plugin.command.invoke` notification
 * to the worker. Fire-and-forget: `true` means the daemon accepted and
 * dispatched it, `false` on read-only, unknown command/session, no worker, or
 * network failure.
 */
export async function invokePluginCommand(fqid: string, sessionId: string): Promise<boolean> {
  try {
    return await fetchOk(
      `/api/plugins/commands/${encodeURIComponent(fqid)}/invoke`,
      jsonInit("POST", { session_id: sessionId }),
    );
  } catch {
    return false;
  }
}

/** Save settings; the server puts each field in the layer `fetchSettings`
 *  reads it from: `profile` (default: the served one) where it may override,
 *  machine-wide otherwise. */
export function updateSettings(
  updates: Record<string, unknown>,
  profile?: string,
  signal?: AbortSignal,
): Promise<SaveOutcome> {
  const params = profile ? `?profile=${encodeURIComponent(profile)}` : "";
  return announceOutcome(sendSave(`/api/settings${params}`, { ...jsonInit("PATCH", updates), signal }));
}

/** An Agent's default model for new Structured view Sessions in a profile, as the Daemon resolves it. */
export interface AgentModelDefault {
  profile: string;
  /** The `acp_defaults` key it reads from: `claude` for a legacy `claude-code` Session. */
  agent_key: string;
  /** Null when the Agent picks its own. */
  model: string | null;
  pinned: boolean;
}

const agentModelUrl = (profile: string, agent: string) =>
  `/api/profiles/${encodeURIComponent(profile)}/acp-defaults/${encodeURIComponent(agent)}/model`;

/** The default a Session's next Structured view spawn reads, under the profile and Agent key the Daemon resolves for it. */
export function fetchSessionModelDefault(sessionId: string): Promise<AgentModelDefault | null> {
  return fetchJson<AgentModelDefault>(`/api/sessions/${encodeURIComponent(sessionId)}/acp-default-model`);
}

/** Chains the PUTs so an earlier save still in flight can't land after, and overwrite, a later one. */
let agentModelSaves: Promise<unknown> = Promise.resolve();

/** Sets only `agent`'s default model in `profile`. `pinned`: the profile's resolved settings pin it, so nothing changed. */
export async function putAgentModelDefault(
  profile: string,
  agent: string,
  model: string,
): Promise<SaveOutcome | "pinned"> {
  const request = agentModelSaves.then(() =>
    send(agentModelUrl(profile, agent), jsonInit("PUT", { model })).catch(() => null),
  );
  agentModelSaves = request;
  const reply = await request;
  if (reply?.status === 409 && stringField(reply.payload, "error") === "model_pinned") return "pinned";
  const outcome = reply ? saveOutcome(reply) : "uncertain";
  if (outcome !== "rejected") notifySettingsChanged();
  return outcome;
}

/** Set the machine-wide value of every field in `updates`, for editors that
 *  set the value a profile inherits. */
export function updateMachineSettings(updates: Record<string, unknown>): Promise<SaveOutcome> {
  return announceOutcome(sendSave("/api/settings?layer=machine", jsonInit("PATCH", updates)));
}

/**
 * Sets the global theme, the web's own theme and/or the color mode. Dedicated endpoint, not
 * `PATCH /api/settings`: the theme is a global preference but cosmetic, so it
 * must not trip the passphrase/elevation wall the general settings surface
 * carries. `rejected` on read-only servers (403); `uncertain` on a network
 * failure or 5xx, where the write may still have landed.
 */
export function updateTheme(patch: { name?: string; web_name?: string; color_mode?: string }): Promise<SaveOutcome> {
  return announceOutcome(sendSave("/api/theme", jsonInit("PATCH", patch)));
}

// --- Tips ---

export interface TipDto {
  id: string;
  title: string;
  body: string;
  seen: boolean;
}

export interface TipsResponse {
  /** Mirror of `session.show_tips`; the badge and panel hide when false. */
  enabled: boolean;
  /** Web-eligible tips in catalog order, each flagged with its seen state. */
  tips: TipDto[];
  /** Sessions ever created, across profiles. */
  sessions_created: number;
}

/** Fetch the web-surface tips and whether tips are enabled. Null on failure so
 *  the caller simply shows no badge. */
export function fetchTips(): Promise<TipsResponse | null> {
  return fetchJson<TipsResponse>("/api/tips");
}

/** Mark one tip seen (mark-seen-on-view). Best-effort; returns success. Off the
 *  elevation wall, blocked on read-only. */
export async function markTipSeen(id: string): Promise<boolean> {
  try {
    return await fetchOk("/api/app-state/tip-seen", jsonInit("POST", { id }));
  } catch {
    return false;
  }
}

/** Set "Show tips on startup" (`session.show_tips`). Dedicated endpoint, not
 *  `PATCH /api/settings`, so this cosmetic toggle stays off the passphrase/
 *  elevation wall. Returns false on read-only (403) or network failure. */
export async function setShowTips(enabled: boolean): Promise<boolean> {
  try {
    return await fetchOk("/api/tips/show", jsonInit("POST", { enabled }));
  } catch {
    return false;
  }
}

// --- Web UI state sync (server-side mirror of synced localStorage keys) ---

/** Fetch the server-side UI-state blob: a flat map of localStorage key ->
 *  stored string value. Null on failure so the caller falls back to its local
 *  cache. Single-tenant: this is the one user's synced preferences. */
export async function getWebUiState(): Promise<Record<string, string> | null> {
  return fetchJson<Record<string, string>>("/api/app-state/web-ui-state");
}

/** Merge a partial update into the server UI-state blob. Values are strings to
 *  set, or `null` to delete the key. Best-effort; returns success. */
export async function patchWebUiState(patch: Record<string, string | null>): Promise<boolean> {
  try {
    return await fetchOk("/api/app-state/web-ui-state", jsonInit("PATCH", patch));
  } catch {
    return false;
  }
}

// --- Sandbox volume_ignores glob expansion (#2045) ---

export interface VolumeIgnoresGlobPreview {
  pattern: string;
  /** Container-side paths the pattern matches in the workspace right now. */
  matched_paths: string[];
}

export interface VolumeIgnoresPreviewResponse {
  /** True once the snapshot-expansion behavior has been acknowledged. */
  acknowledged: boolean;
  /** One entry per configured glob pattern; empty when none are configured. */
  globs: VolumeIgnoresGlobPreview[];
}

/**
 * Dry-run how glob `volume_ignores` entries (recursive `**` patterns) expand for a
 * sandbox session rooted at `path`. The wizard calls this before creating to
 * decide whether to show the one-time snapshot-expansion confirm modal (#2045).
 * Returns null on failure; callers treat that as "nothing to confirm".
 */
export async function fetchVolumeIgnoresPreview(
  path: string,
  profile?: string,
): Promise<VolumeIgnoresPreviewResponse | null> {
  try {
    const params = new URLSearchParams({ path });
    if (profile) params.set("profile", profile);
    return await fetchJson<VolumeIgnoresPreviewResponse>(`/api/sandbox/volume-ignores-preview?${params.toString()}`);
  } catch {
    return null;
  }
}

/**
 * Records that the user acknowledged glob `volume_ignores` snapshot expansion,
 * so the confirm modal shows once and never again. Single-purpose endpoint
 * (not PATCH /api/settings) so the flag stays off the passphrase/elevation
 * wall. Returns false on read-only servers (403) or network failure.
 */
export async function markVolumeIgnoresGlobsAcknowledged(): Promise<boolean> {
  try {
    return await fetchOk("/api/app-state/volume-ignores-globs-acknowledged", { method: "POST" });
  } catch {
    return false;
  }
}

// --- Profile management ---

/** A Profile Create or rename: taken, or why not, as the Daemon said it (trimmed), its bare status, or no answer. */
export type ProfileWrite = { ok: true } | { ok: false; message?: string; status?: number };

async function profileWrite(url: string, init: RequestInit): Promise<ProfileWrite> {
  try {
    const reply = await send(url, init);
    if (reply.ok) return { ok: true };
    const message = stringField(reply.payload, "message")?.trim().slice(0, 200);
    return { ok: false, message: message || undefined, status: reply.status };
  } catch {
    return { ok: false };
  }
}

export function createProfile(name: string): Promise<ProfileWrite> {
  return profileWrite("/api/profiles", jsonInit("POST", { name }));
}

export async function deleteProfile(name: string): Promise<boolean> {
  try {
    return await fetchOk(`/api/profiles/${encodeURIComponent(name)}`, { method: "DELETE" });
  } catch {
    return false;
  }
}

export function renameProfile(name: string, newName: string): Promise<ProfileWrite> {
  return profileWrite(`/api/profiles/${encodeURIComponent(name)}/rename`, jsonInit("PATCH", { new_name: newName }));
}

export function setDefaultProfile(name: string): Promise<boolean> {
  // Without `--profile` the server serves the default, so its settings change too.
  return announceSave(fetchOk("/api/default-profile", jsonInit("PATCH", { name })));
}

export function getProfileSettings(name: string): Promise<ProfileSettingsResponse | null> {
  return fetchJson<ProfileSettingsResponse>(`/api/profiles/${encodeURIComponent(name)}/settings`);
}

/** Profile-settings sections the dashboard is allowed to PATCH, derived from
 *  the live settings schema (single source of truth, #1692) so the client
 *  guard cannot drift from the server. Every schema section is profile-
 *  writable; `description` is the profile-only top-level field that carries no
 *  schema descriptor. Sections absent from the schema, notably `hooks` plus the
 *  agent-command and env fields, are remote-code-execution surfaces the server
 *  rejects (`validate_patch` in src/session/config/settings_schema/policy.rs); we
 *  reject them client side too as defense in depth. Because both sides read the
 *  same schema, there is no hand-kept list to keep in sync. */
export function profileWritableSections(schema: SettingsFieldDescriptor[]): Set<string> {
  const sections = new Set(schema.map((d) => d.section));
  sections.add("description");
  return sections;
}

/** PATCH profile settings, refusing blocked sections. Without a schema, defers to the server's guard. */
export async function updateProfileSettings(name: string, updates: Record<string, unknown>): Promise<SaveOutcome> {
  const schema = await getSettingsSchema();
  // With the schema in hand, refuse a blocked section before sending. If the
  // schema fetch failed, defer to the server's authoritative guard rather than
  // blocking a legitimate save on a transient network error.
  if (schema) {
    const writable = profileWritableSections(schema);
    const blocked = Object.keys(updates).find((key) => !writable.has(key));
    if (blocked !== undefined) {
      console.error(`updateProfileSettings: refusing to send blocked profile section "${blocked}"`);
      return "rejected";
    }
  }
  return announceOutcome(sendSave(`/api/profiles/${encodeURIComponent(name)}/settings`, jsonInit("PATCH", updates)));
}

// --- Themes & Sounds ---

import type { ResolvedTheme } from "./theme";

/** A theme the pickers offer: its config name, and what to call it ("dark" for zinc). */
export interface ThemeChoice {
  name: string;
  label: string;
}

export async function fetchThemes(): Promise<ThemeChoice[]> {
  return (await fetchJson<ThemeChoice[]>("/api/themes")) ?? [];
}

/** Fetch the resolved theme projection (web CSS vars, terminal CSS
 *  vars, syntax highlighter selection) for a named theme. The server
 *  falls back to Empire for unknown names; check `source` to detect. */
export function fetchResolvedTheme(name: string): Promise<ResolvedTheme | null> {
  return fetchJson<ResolvedTheme>(`/api/themes/${encodeURIComponent(name)}`);
}

/** The theme the dashboard paints: its own (`theme.web_name`), else the one it shares with the terminal app. */
export function fetchCurrentTheme(): Promise<ResolvedTheme | null> {
  return fetchJson<ResolvedTheme>("/api/theme/current");
}

/** A built-in sound's bytes, fetched (not loaded by a media element) so the auth interceptor covers it. */
export async function fetchSound(event: string): Promise<ArrayBuffer | null> {
  try {
    const res = await fetch(`/api/sounds/${encodeURIComponent(event)}`);
    if (!res.ok) return null;
    return await res.arrayBuffer();
  } catch {
    return null;
  }
}

// --- About / server info ---

export interface ReplacedBinaryStatus {
  report_id: number;
  app_version: string;
  build_version: string;
  schema_version: number;
  daemon_build_version: string;
  daemon_schema_version: number;
  can_restart: boolean;
  restarting: boolean;
  restart_failure: string | null;
}

export interface ServerAbout {
  version: string;
  auth_required: boolean;
  passphrase_enabled: boolean;
  /** Resolved `--auth` mode. `"token"` means the URL token gates
   *  requests; `"passphrase"` means the passphrase login wall is the
   *  only human gate; `"none"` means no authentication at all. The
   *  Security panel renders an accurate label off this instead of
   *  guessing "--no-auth" from `auth_required === false`. */
  auth_mode: "token" | "passphrase" | "none";
  read_only: boolean;
  behind_tunnel: boolean;
  /** CityHall client mode (`AOE_CITYHALL_MODE`). Locks the dashboard
   *  down to a composer + structured-view end-user client: name-only
   *  session creation, theme-only settings, no terminal / diff /
   *  project-management. Enforced server-side too. See #7. */
  cityhall_mode: boolean;
  profile: string;
  /** Resolved `acp.show_tool_durations` from the active profile's
   *  config. Drives the per-tool elapsed-time label in the acp
   *  web UI; cross-device since it lives in config.toml. */
  acp_show_tool_durations: boolean;
  acp_wrap_tool_output: boolean;
  /** Resolved `acp.show_message_times`: whether the Structured view shows when each message was sent. */
  acp_show_message_times: boolean;
  /** Active-profile event retention cap; 0 is unlimited. Also bounds client activity. */
  acp_replay_events: number;
  /** Resolved `acp.compaction_reminder` from the active profile's
   *  config; gates the structured view's compaction reminder (#3253). */
  acp_compaction_reminder: boolean;
  /** Resolved `acp.compaction_reminder_percent` from the active
   *  profile's config. */
  acp_compaction_reminder_percent: number;
  acp_notice_display: "persistent" | "timeout" | "hidden";
  acp_notice_timeout_secs: number;
  build_flavor: "debug" | "release";
  /** Entry bundle name, compared against this page's own to detect a stale client. */
  web_build_id?: string | null;
  /** Read-only runtime state of the daemon's sleep-inhibit reconciler.
   *  Always present: `get_about` emits it unconditionally
   *  (`SleepInhibitStatus`, not `Option`). Informational only; no dashboard
   *  flow consumes it yet. */
  sleep_inhibit: {
    /** The `session.prevent_sleep_when_active` toggle as the reconciler
     *  last read it: the raw config toggle, not whether an assertion is
     *  held. */
    prevent_sleep_enabled: boolean;
    /** Whether the daemon holds an OS sleep assertion as of the last
     *  reconcile; can trail the backing child's death by up to one poll
     *  interval. */
    currently_held: boolean;
    /** Whether a real OS backend is still believed able to hold the
     *  assertion. Optimistic: `true` means no failure latched yet, not
     *  verified working. */
    backend_available: boolean;
  };
  /** This daemon run's id; a create's retries send it back as `retry_origin`. */
  create_boot_id?: string;
  /** The Daemon's OS from its build target, as Rust's `std::env::consts::OS` names it (`"linux"`, `"macos"`).
   *  Optional so a mocked payload can leave it out. */
  platform?: string;
  replaced_binary?: ReplacedBinaryStatus | null;
}

export type RestartDaemonResult = { ok: true } | { ok: false; status: number; code: string | null };

const RESTART_REQUEST_DEADLINE_MS = 10_000;

export async function restartDaemon(reportId: number): Promise<RestartDaemonResult> {
  try {
    const res = await fetch("/api/daemon/restart", {
      ...jsonInit("POST", { report_id: reportId }),
      signal: AbortSignal.timeout(RESTART_REQUEST_DEADLINE_MS),
    });
    return res.ok ? { ok: true } : { ok: false, status: res.status, code: res.headers.get("aoe-error-code") };
  } catch {
    return { ok: false, status: 0, code: null };
  }
}

export function fetchAbout(signal?: AbortSignal): Promise<ServerAbout | null> {
  return fetchJson<ServerAbout>("/api/about", { signal });
}

/** The current daemon run and the Profile it serves, read fresh right before a create's first send. */
export async function fetchCreateOrigin(): Promise<{ bootId: string | null; profile?: string }> {
  const about = await fetchAbout();
  return { bootId: about?.create_boot_id ?? null, profile: about?.profile };
}

export interface TelemetryStatus {
  enabled: boolean;
  responded: boolean;
  do_not_track: boolean;
}

export function fetchTelemetryStatus(): Promise<TelemetryStatus | null> {
  return fetchJson<TelemetryStatus>("/api/telemetry/status", {
    signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS),
  });
}

/// Set the opt-in state. The daemon owns the anonymous install id; the
/// browser never posts to the telemetry backend itself. Returns the updated
/// status, or null on failure.
export function setTelemetryConsent(enabled: boolean): Promise<TelemetryStatus | null> {
  const save = ++telemetryConsentSaves;
  // One write at a time, in the order the user chose, so the Daemon keeps the latest choice.
  const sent = telemetryConsentQueue.then(() => sendTelemetryConsent(enabled, save));
  telemetryConsentQueue = sent;
  return sent;
}
let telemetryConsentSaves = 0;
let telemetryConsentQueue: Promise<unknown> = Promise.resolve();

async function sendTelemetryConsent(enabled: boolean, save: number): Promise<TelemetryStatus | null> {
  // Not timed out: an abandoned write can still commit at the Daemon after the next choice.
  const status = await fetchJson<TelemetryStatus>("/api/telemetry/consent", jsonInit("POST", { enabled }));
  if (status) {
    notifyTelemetryConsent(status);
    return status;
  }
  // The newest save failed: show what the Daemon holds, which an earlier save may have set.
  if (save === telemetryConsentSaves) {
    void fetchTelemetryStatus().then((held) => {
      // A save made during the read is newer than what it returned.
      if (held && save === telemetryConsentSaves) notifyTelemetryConsent(held);
    });
  }
  return null;
}

/// Allowlisted usage-signal names the daemon accepts on `/api/telemetry/seen`.
/// Mirrors `USAGE_SIGNALS` in `src/telemetry/usage_signals.rs`; an off-list
/// name is rejected with a 400 server-side. `web` / `structured_view` are whole-UI
/// opens; the rest are feature-level opens within the dashboard (#1881).
export type TelemetrySignal = "web" | "structured_view" | "diff_panel" | "diff_comments" | "web_terminal";

/// Tell the daemon an allowlisted surface or feature was opened, so its next
/// opt-in snapshot can carry the `usage_seen` open-count map plus the coarse
/// client form-factor class (#1883). Best-effort; the daemon only forwards the
/// count when the install is opted in. The browser never posts to the telemetry
/// backend; it pings the local daemon, which folds both into its own snapshot.
export function reportTelemetrySeen(surface: TelemetrySignal): void {
  void fetch("/api/telemetry/seen", jsonInit("POST", { surface, form_factor: clientFormFactor() })).catch(() => {});
}

/// Report a browser ACP interaction for the daemon's next opt-in snapshot.
/// Best-effort; the daemon only sends counts when the user is opted in.
export function reportAcpInteraction(kind: "prompt_queued"): void {
  void fetch("/api/telemetry/structured-interaction", jsonInit("POST", { kind })).catch(() => {});
}

/** Runtime helper around `ServerAbout.build_flavor`. See #1055. */
export function isDebugBuild(about: ServerAbout | null | undefined): boolean {
  if (!about) return false;
  return about.build_flavor === "debug";
}
export type UpdateCheckMode = "auto" | "notify" | "off";

/** How the Daemon's own binary was installed. */
export type InstallMethod = "homebrew" | "release" | "cargo" | "nix" | "unknown";

export interface UpdateStatus {
  update_check_mode: UpdateCheckMode;
  current_version: string;
  latest_version: string | null;
  update_available: boolean;
  release_url: string | null;
  error: string | null;
  /** Version the user already dismissed the banner for, persisted server-side
   *  in app_state so the acknowledgement is once-per-account, not per device. */
  dismissed_version: string | null;
  /** Absent from an older Daemon; treated as "unknown". */
  install_method?: InstallMethod;
  /** What to run on the Daemon's machine to update; absent alongside `install_method`. */
  update_command?: string;
}

export function fetchUpdateStatus(init?: RequestInit): Promise<UpdateStatus | null> {
  return fetchJson<UpdateStatus>("/api/system/update-status", init);
}

/** Persist that the update banner was dismissed for `version`, server-side, so
 *  it stays dismissed across devices (and matches the TUI). Returns true on
 *  success; the banner optimistically hides regardless. */
export async function dismissUpdate(version: string): Promise<boolean> {
  try {
    return await fetchOk("/api/app-state/dismiss-update", jsonInit("POST", { version }));
  } catch {
    return false;
  }
}

// --- Sandbox image ---

/** Where a running pull is; each count is left out until the runtime's output shows it. */
export interface SandboxImagePullProgress {
  phase?: "downloading" | "unpacking";
  layers_done?: number;
  layers_known?: number;
}

export type SandboxImagePullFailure = "timeout" | "network" | "disk_space" | "auth" | "other";

/** The Daemon's last pull of an image, kept until the next one starts. `cancelled` is an explicit
 *  Cancel; `message` is the failure's shared wording and `error` the runtime's output. */
export type SandboxImagePull =
  | { state: "idle" | "done" | "cancelled" }
  | ({ state: "running" } & SandboxImagePullProgress)
  | { state: "failed"; reason: SandboxImagePullFailure; message: string; error: string };

export type SandboxImageState =
  | { state: "available"; remote_digest: string }
  | { state: "current" }
  /** `pinned`, `not_pulled`, `no_local_digest`, `runtime_unavailable`, `unparseable` or `checks_off`: the Daemon can't tell. */
  | { state: "unknown"; reason: string }
  | { state: "check_failed"; error: string };

export type SandboxImageStatus = SandboxImageState & {
  image: string;
  dismissed: boolean;
  checks_enabled: boolean;
  sandbox_in_use: boolean;
  pull: SandboxImagePull;
  /** Why the dashboard can't pull; `pull_command` is then what to run instead. */
  pull_blocked: "read_only" | "cityhall" | "disabled" | null;
  pull_command: string;
  runtime: string;
};

/** The status of `image` (default: the configured default image), `{ error }` when the Daemon
 *  refuses (`config_unreadable`, or `unknown_image` for one that isn't configured), or null
 *  offline. `fresh` skips the Daemon's cache. */
export async function fetchSandboxImageStatus(
  image?: string,
  opts: { fresh?: boolean; profile?: string } = {},
): Promise<SandboxImageStatus | { error: string } | null> {
  const query = new URLSearchParams();
  if (image) query.set("image", image);
  if (opts.profile) query.set("profile", opts.profile);
  if (opts.fresh) query.set("fresh", "true");
  const qs = query.toString();
  const reply = await send(`/api/sandbox/image-status${qs ? `?${qs}` : ""}`).catch(() => null);
  if (!reply) return null;
  if (reply.ok) return reply.payload as SandboxImageStatus | null;
  return { error: stringField(reply.payload, "error") ?? `http_${reply.status}` };
}

/** Pulls the default image as of the request's arrival; `image` is the one the Daemon took. `message`
 *  explains a refusal: the gate is off, read-only, or the configuration is unreadable. */
export async function pullSandboxImage(): Promise<{ ok: boolean; image?: string; message?: string }> {
  const reply = await send("/api/sandbox/image-pull", { method: "POST" }).catch(() => null);
  if (!reply) return { ok: false };
  if (!reply.ok) return { ok: false, message: stringField(reply.payload, "message") };
  const image = stringField(reply.payload, "image");
  return image === undefined ? { ok: true } : { ok: true, image };
}

/** Cancels `image`'s pull for every client; `pull` is the state it ended in, only when the reply is
 *  about that image. */
export async function cancelSandboxImagePull(
  image: string,
): Promise<{ ok: boolean; pull?: SandboxImagePull; message?: string }> {
  const reply = await send("/api/sandbox/image-pull/cancel", jsonInit("POST", { image })).catch(() => null);
  if (!reply) return { ok: false };
  if (!reply.ok) return { ok: false, message: stringField(reply.payload, "message") };
  const payload = reply.payload as { image?: string; pull?: SandboxImagePull } | null;
  return payload?.pull && payload.image === image ? { ok: true, pull: payload.pull } : { ok: true };
}

export function dismissSandboxImage(digest: string): Promise<boolean> {
  return fetchOk("/api/sandbox/image-dismiss", jsonInit("POST", { digest }));
}

// --- Branches ---

export interface BranchInfo {
  name: string;
  is_current: boolean;
  remote_only?: boolean;
}

/** Lists branches for a repo path. When `includeRemote` is true the
 *  response includes branches that only exist on the remote (with
 *  `remote_only: true`); selecting one bases the new worktree off the
 *  remote tip. See #948. */
export function fetchBranches(path: string, includeRemote = false): Promise<BranchInfo[] | null> {
  const params = new URLSearchParams({ path });
  if (includeRemote) params.set("include_remote", "true");
  return fetchJson<BranchInfo[]>(`/api/git/branches?${params.toString()}`);
}

export interface WorktreeInfo {
  branch: string;
  path: string;
}

export function fetchWorktrees(path: string): Promise<WorktreeInfo[] | null> {
  return fetchJson<WorktreeInfo[]>(`/api/git/worktrees?${new URLSearchParams({ path }).toString()}`);
}

/** Whether `path` is a git repository, per the same gate the session builder
 *  enforces. Returns the boolean, or null on a transient failure so callers
 *  can stay optimistic rather than misreport a repo as a non-repo. Used by the
 *  new-session wizard to disable the worktree toggle for a plain folder. */
export async function fetchIsGitRepo(path: string): Promise<boolean | null> {
  const params = new URLSearchParams({ path });
  const res = await fetchJson<{ is_git_repo: boolean }>(`/api/git/is-repo?${params.toString()}`);
  return res ? res.is_git_repo : null;
}

// --- Acp context primer ---

export interface ContextPrimerResponse {
  primer: string;
  included_event_count: number;
  included_turn_count: number;
  truncated: boolean;
  max_chars: number;
  /** When the recap was built from a session that ended in a non-
   *  success terminal (rate-limit park or AgentStartupError), the
   *  user's most recent UserPromptSent never reached the agent. The
   *  backend pops it from the primer body and surfaces it here so the
   *  recovery UI can drop it back into the composer as the user's
   *  pending request. See #1281 / #1282. */
  unprocessed_prompt?: string | null;
}

// --- Acp ACP registry ---

export interface AcpAgentInfo {
  name: string;
  description: string;
  command: string;
  /** Registry lifecycle state, same contract as `/api/agents`: omitted
   *  while Active so older daemons and existing consumers read as active.
   *  Mirrors `AgentLifecycle` in src/agents.rs. */
  lifecycle?: AgentLifecycleInfo;
}

/** List ACP registry entries the acp supervisor knows about.
 *  Distinct from `/api/agents` (session-tool agents for the wizard);
 *  this is the *acp* registry used by the rate-limit recovery
 *  modal to populate the handoff target list. See #1282. */
export async function fetchAcpAgents(): Promise<AcpAgentInfo[]> {
  return (await fetchJson<AcpAgentInfo[]>("/api/acp/agents")) ?? [];
}

/** One agent's last-observed config options, from the recall cache. */
export interface AgentOptionEntry {
  /** RFC 3339 timestamp of the last observation, for freshness display. */
  updated_at: string;
  options: ConfigOptionDescriptor[];
}

/** Recall cache of the config options each agent last advertised, keyed by
 *  agent name. Feeds the per-agent defaults settings page dropdowns without a
 *  live session; empty until an agent has run at least once. See #2631. */
export interface AcpOptionCatalog {
  version: number;
  agents: Record<string, AgentOptionEntry>;
}

export async function fetchAcpOptionCatalog(): Promise<AcpOptionCatalog> {
  return (await fetchJson<AcpOptionCatalog>("/api/acp/option-catalog")) ?? { version: 1, agents: {} };
}

// --- Acp switch agent ---

export interface SwitchAgentResponse {
  session_id: string;
  agent: string;
  /** Highest seq BEFORE AgentSwitched was emitted. Pass to
   *  fetchContextPrimer so the recap excludes the handoff event. */
  before_seq: number;
  /** Seq assigned to the AgentSwitched event. The frontend awaits the
   *  reducer reaching this seq before prefilling so the divider and
   *  composer prefill arrive in order. */
  switch_seq: number;
  status: string;
}

/** Hand off an acp session from its current ACP backend to
 *  `target` (registry key, e.g. "codex"). Backend stops the old
 *  worker, spawns the new one, persists the agent change, and emits
 *  an AgentSwitched event. On failure (unknown target, spawn error)
 *  the instance is left untouched. `reason` is recorded on the event
 *  and shown in the transcript divider: "rate_limited" for the
 *  recovery flow, "manual" for an explicit user switch. See #1282. */
export async function switchAcpAgent(
  sessionId: string,
  target: string,
  model?: string | null,
  reason?: string | null,
): Promise<SwitchAgentResponse | null> {
  const body: { target: string; model?: string; reason?: string } = { target };
  if (model) body.model = model;
  if (reason) body.reason = reason;
  return fetchJson<SwitchAgentResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/acp/switch-agent`,
    jsonInit("POST", body),
  );
}

export interface SwitchProviderResponse {
  session_id: string;
  provider: string;
  /** Whether a model pick was replaced by the new provider's default. */
  model_cleared: boolean;
  status: string;
}

/** Re-route a Claude session to `provider`, keeping the transcript. Throws with
 *  the server's reason rather than collapsing to null: the refusals worth
 *  reading (an agent that does not route through a provider, a respawn that
 *  failed after the worker stopped) exist only in the body, and the second kind
 *  leaves the session changed, so the caller must not read a failure as a
 *  no-op. */
export async function switchAcpProvider(sessionId: string, provider: string): Promise<SwitchProviderResponse> {
  const res = await fetch(
    `/api/sessions/${encodeURIComponent(sessionId)}/acp/switch-provider`,
    jsonInit("POST", { provider }),
  );
  const body = await res.text();
  if (!res.ok) {
    // Structured refusals carry `message`; the respawn failures are plain text.
    let message: string | undefined;
    try {
      message = stringField(JSON.parse(body) as Payload, "message");
    } catch {
      message = undefined;
    }
    throw new Error(message || body.slice(0, 200) || `request failed (${res.status})`);
  }
  return JSON.parse(body) as SwitchProviderResponse;
}

/** Response from the view-switch endpoints. `view` is the session's view
 *  after the swap. */
export interface ViewSwitchResponse {
  session_id: string;
  view?: "structured" | "terminal";
}

/** Switch a session into structured view (POST /acp/enable). For a claude
 *  session with a resumable transcript the conversation is carried over; other
 *  agents restart fresh. Resolves with the updated view or null on non-2xx. */
export async function acpEnable(sessionId: string): Promise<ViewSwitchResponse | null> {
  return fetchJson<ViewSwitchResponse>(`/api/sessions/${encodeURIComponent(sessionId)}/acp/enable`, { method: "POST" });
}

/** Mirrors `TerminalSwitchReason` in src/acp/protocol.rs. */
export type TerminalSwitchReason =
  | "agent_not_resumable"
  | "no_conversation_yet"
  | "earlier_conversation"
  | "conversation_not_bound"
  | "sandboxed"
  | "handoff_pending"
  | "no_terminal_tool"
  | "context_unconfirmed"
  | "session_changed"
  | "plan_changed"
  | "not_structured"
  | "command_selects_conversation"
  | "command_selector_conflict"
  | "sandbox_start_failed"
  | "resume_unverifiable";

/** `GET /acp/terminal-check` response. */
export interface TerminalCheck {
  context: "continues" | "starts_fresh" | "blocked" | "command_decides";
  reason: TerminalSwitchReason | null;
  agent: string;
  container: "running" | "stopped" | null;
}

/** What a switch to Terminal view would do with the conversation. */
export async function acpTerminalCheck(
  sessionId: string,
  signal?: AbortSignal,
): Promise<{ ok: true; data: TerminalCheck } | { ok: false; message?: string }> {
  try {
    const response = await fetch("/api/sessions/" + encodeURIComponent(sessionId) + "/acp/terminal-check", { signal });
    if (response.ok) return { ok: true, data: (await response.json()) as TerminalCheck };
    const message = (await response.text()).trim();
    return message ? { ok: false, message } : { ok: false };
  } catch {
    return { ok: false };
  }
}

/** Switch a session into terminal view. Without `conversation` the server picks. `expected` is the
 *  plan the user confirmed; the server refuses with `plan_changed` when it no longer holds. A body is
 *  sent only when `conversation` or `expected` is given. Fresh recovery can require native
 *  history preservation. Refusals include their typed headers. */
export async function acpDisable(
  sessionId: string,
  conversation?: "continue" | "fresh",
  expected?: Pick<TerminalCheck, "context" | "reason">,
  preserveNativeHistory?: boolean,
): Promise<
  { ok: true; data: ViewSwitchResponse } | { ok: false; message?: string; code?: string; managedResumeCause?: string }
> {
  try {
    const response = await fetch("/api/sessions/" + encodeURIComponent(sessionId) + "/acp/disable", {
      method: "POST",
      ...((conversation || expected) && {
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          conversation,
          expected,
          ...(preserveNativeHistory && { preserve_native_history: true }),
        }),
      }),
    });
    if (response.ok) return { ok: true, data: (await response.json()) as ViewSwitchResponse };
    const message = (await response.text()).trim();
    const code = response.headers.get("AoE-Error-Code");
    const managedResumeCause = response.headers.get("AoE-Managed-Resume-Cause");
    return {
      ok: false,
      ...(message && { message }),
      ...(code && { code }),
      ...(managedResumeCause && { managedResumeCause }),
    };
  } catch {
    return { ok: false };
  }
}

/** Stop one subagent without ending the root turn. Resolves to an error message, or null on success. */
export async function cancelSubagent(sessionId: string, childId: string): Promise<string | null> {
  const url = `/api/sessions/${encodeURIComponent(sessionId)}/acp/subagents/${encodeURIComponent(childId)}/cancel`;
  try {
    const res = await fetch(url, { method: "POST" });
    if (res.ok) return null;
    const detail = (await res.text().catch(() => "")).slice(0, 200);
    return `Could not stop subagent (${res.status}). ${detail}`.trim();
  } catch (e) {
    return `Network error stopping subagent: ${e instanceof Error ? e.message : String(e)}`;
  }
}

// The daemon owns the structured-view prompt queue; /queue reads it on demand.
// Queued follow-ups survive client reloads and drain server-side.

/** Metadata-only view of one queued-prompt attachment. The bytes live
 *  server-side (the pending-attachment store) and are delivered on drain, so
 *  the client only receives id/kind/mime/name/size for display. */
export interface ServerQueuedAttachmentRef {
  id: string;
  kind: "image" | "audio" | "resource";
  mime_type: string;
  name?: string | null;
  size: number;
}

/** One entry of a session's server-owned queue, as the API returns it. */
export interface ServerQueuedPrompt {
  id: string;
  seq: number;
  text: string;
  held?: boolean;
  attachments?: ServerQueuedAttachmentRef[];
  created_at: string;
  origin_device?: string | null;
}

/** Attachment upload shape for the queue enqueue, matching `/acp/prompt`'s
 *  `PromptAttachmentUpload` (base64 `data`, no `data:` prefix). */
export interface QueueAttachmentUpload {
  kind: "image" | "audio" | "resource";
  mimeType: string;
  name?: string;
  dataB64: string;
}

const stringList = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : [];

type QueueWriteOutcome = "accepted" | "refused" | "unconfirmed";

/** The Daemon's own word that a removal changed nothing. A 500 without it can come from a proxy, with the request still running. */
const removalNotSaved = (response: Response) =>
  response.status === 500 && response.headers.get("AoE-Error-Code") === "queue_clear_not_saved";

async function queueWrite<T>(
  sessionId: string,
  init: RequestInit,
  read: (response: Response) => T | Promise<T> | undefined,
): Promise<T | "unconfirmed" | "refused"> {
  try {
    const response = await fetch(queuePath(sessionId), init);
    const result = read(response);
    if (result !== undefined) return await result;
    if ((response.status >= 400 && response.status < 500 && response.status !== 408) || removalNotSaved(response)) {
      return "refused";
    }
  } catch {
    // The request may have reached the Daemon.
  }
  return "unconfirmed";
}

/** Every answer the Daemon gives to an enqueue has an id; any other body says nothing about the queue. */
async function enqueueReceipt<T extends { id: string }>(response: Response): Promise<T> {
  const receipt = (await response.json()) as T | null;
  if (typeof receipt?.id !== "string") throw new TypeError("not an enqueue receipt");
  return receipt;
}

/** Enqueue a prompt server-side (POST /queue). `id` is the client-minted stable
 *  id so a retry returns the existing row or its durable outcome. */
export async function enqueueServerPrompt(
  sessionId: string,
  prompt: {
    id: string;
    text: string;
    originDevice?: string;
    attachments?: QueueAttachmentUpload[];
  },
  signal?: AbortSignal,
) {
  const request = jsonInit(
    "POST",
    {
      id: prompt.id,
      text: prompt.text,
      origin_device: prompt.originDevice,
      attachments: (prompt.attachments ?? []).map((a) => ({
        kind: a.kind,
        mime_type: a.mimeType,
        data: a.dataB64,
        name: a.name,
      })),
    },
    PROMPT_ORIGIN_HEADERS,
  );
  request.signal = signal;
  return queueWrite<ServerQueuedPrompt | { id: string; delivered?: true; cleared?: true; delivery_unknown?: true }>(
    sessionId,
    request,
    (response) => (response.status === 200 ? enqueueReceipt(response) : undefined),
  );
}

/** The session's server queue, ordered by `seq` (GET /queue), or `null` when the request fails or
 *  the body isn't an array, so a failure is never mistaken for an empty queue. */
export async function listServerQueue(sessionId: string): Promise<ServerQueuedPrompt[] | null> {
  const rows = await fetchJson<ServerQueuedPrompt[]>(queuePath(sessionId), {
    cache: "no-store",
    signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
  });
  return Array.isArray(rows) ? rows : null;
}

const isQueuedPromptGone = async (response: Response) =>
  response.status === 404 && (await response.text()) === "queued prompt not found";

/** Replace a queued prompt's text (PATCH /queue/{id}). "saved" and "gone" are the Daemon's own answers; a proxy can
 *  give the same status class. */
export async function editServerQueuedPrompt(
  sessionId: string,
  promptId: string,
  text: string,
): Promise<"saved" | "gone" | "failed" | { conflict: string }> {
  try {
    const response = await fetch(queuePath(sessionId, promptId), {
      ...jsonInit("PATCH", { text }),
      signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
    });
    if (response.status === 204) return "saved";
    // The Daemon's reason is plain text; a proxy's page is not one to show.
    if (response.status === 409 && response.headers.get("Content-Type")?.startsWith("text/plain"))
      return { conflict: (await response.text()).slice(0, 200) };
    return (await isQueuedPromptGone(response)) ? "gone" : "failed";
  } catch {
    return "failed";
  }
}

/** Whether the Daemon itself refuses to change the queue: every code of a 403 it gives on these routes. */
const refusesQueueChange = (response: Response) =>
  response.status === 403 &&
  ["read_only", "cityhall_mode", "access_policy_denied"].includes(response.headers.get("AoE-Error-Code") ?? "");

/**
 * Remove one queued prompt (DELETE /queue/{id}); `removal` names it for `keepServerQueuedPrompt`.
 * "refused": this dashboard may not remove rows, now or on a retry.
 * "unanswered": anything else, as a status alone can come from a proxy while the request still runs, and a 401
 * lasts only until the next sign-in.
 */
export async function removeServerQueuedPrompt(
  sessionId: string,
  promptId: string,
  removal?: string,
  signal?: AbortSignal,
): Promise<"removed" | "gone" | "withdrawn" | "refused" | "failed" | "unanswered"> {
  const query = removal === undefined ? "" : `?removal=${encodeURIComponent(removal)}`;
  try {
    const response = await fetch(`${queuePath(sessionId, promptId)}${query}`, { method: "DELETE", signal });
    if (response.status === 204) return "removed";
    if (await isQueuedPromptGone(response)) return "gone";
    if (response.status === 409 && response.headers.get("AoE-Error-Code") === "queue_removal_withdrawn") {
      return "withdrawn";
    }
    if (refusesQueueChange(response)) return "refused";
    return removalNotSaved(response) ? "failed" : "unanswered";
  } catch {
    return "unanswered";
  }
}

/**
 * Withdraw unanswered removals of one row (POST /queue/{id}/keep). Once it answers, none of
 * them can take the row while it is queued; `cleared` says a removal took the row out of the queue.
 * "refused": this dashboard may not change the queue. Anything else is to ask again, "no_route" too: a Daemon
 * without the route answers 405, but so can a proxy.
 */
export async function keepServerQueuedPrompt(
  sessionId: string,
  promptId: string,
  removals: readonly string[],
  signal?: AbortSignal,
): Promise<{ queued: boolean; cleared: boolean } | "refused" | "no_route" | "failed"> {
  try {
    const init = { ...jsonInit("POST", { removals }), signal };
    const response = await fetch(`${queuePath(sessionId, promptId)}/keep`, init);
    if (refusesQueueChange(response)) return "refused";
    if (response.status === 405) return "no_route";
    if (response.status !== 200) return "failed";
    const { queued, cleared } = (await response.json()) as { queued?: unknown; cleared?: unknown };
    return typeof queued === "boolean" && typeof cleared === "boolean" ? { queued, cleared } : "failed";
  } catch {
    return "failed";
  }
}

/** Retry an unconfirmed Clear once with its original scope. */
export async function clearServerQueue(
  sessionId: string,
  ids: readonly string[],
): Promise<QueueWriteOutcome | "unsupported"> {
  // Legacy Daemons implement unscoped DELETE on this URL. Never fall back to it.
  const request = jsonInit("PATCH", { remove_ids: ids });
  const sendClear = () =>
    queueWrite<"accepted" | "unsupported">(
      sessionId,
      { ...request, signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS) },
      (response) => {
        if (response.status === 405) return "unsupported";
        if (response.status === 204) return "accepted";
      },
    );
  const first = await sendClear();
  if (first !== "unconfirmed") return first;
  return (await sendClear()) === "accepted" ? "accepted" : "unconfirmed";
}

// --- Acp install agent (Tier 2 of #2109) ---

export interface InstallAgentResponse {
  session_id: string;
  package: string;
  success: boolean;
  exit_code: number | null;
  stdout: string;
  stderr: string;
  /** Other sessions blocked on the same adapter that were queued for an
   *  automatic respawn (the install is global). See #2109. */
  recovered_sessions: number;
}

/** A refused install; `code` is the server's error code, such as `npm_missing`. */
export class InstallAgentError extends Error {
  readonly code: string | undefined;
  constructor(message: string, code: string | undefined) {
    super(message);
    this.code = code;
  }
}

/** Run `npm install -g` for the session's agent where it runs; throws `InstallAgentError` when refused. */
export async function installAcpAgent(sessionId: string): Promise<InstallAgentResponse> {
  const { ok, status, payload } = await send(`/api/sessions/${encodeURIComponent(sessionId)}/acp/install-agent`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
  });
  if (!ok) {
    const code = stringField(payload, "error");
    throw new InstallAgentError(rawMessage(payload) || code || `Server returned ${status}`, code);
  }
  if (
    !payload ||
    typeof payload.session_id !== "string" ||
    typeof payload.package !== "string" ||
    typeof payload.success !== "boolean" ||
    (payload.exit_code !== null && typeof payload.exit_code !== "number") ||
    typeof payload.stdout !== "string" ||
    typeof payload.stderr !== "string" ||
    typeof payload.recovered_sessions !== "number"
  ) {
    throw new Error("Server returned an invalid or empty response");
  }
  return {
    session_id: payload.session_id,
    package: payload.package,
    success: payload.success,
    exit_code: payload.exit_code,
    stdout: payload.stdout,
    stderr: payload.stderr,
    recovered_sessions: payload.recovered_sessions,
  };
}

/** How to install a session's ACP adapter, from `GET /acp/install-info`. */
export interface AgentInstallInfo {
  agent: string;
  display_name: string;
  install_command: string | null;
  npm_installable: boolean;
  /** Whether `install-agent` would accept a request now. */
  install_allowed: boolean;
  /** Why it wouldn't: read-only and CityHall dashboards also can't respawn. */
  install_blocked:
    | "read_only"
    | "cityhall"
    | "setting_off"
    | "container_not_running"
    | "managed"
    | "auto_install_off"
    | "prebuilt"
    | null;
  sandboxed: boolean;
  /** `<runtime> exec <container> npm install -g <pkg>` for a sandboxed npm adapter. */
  container_install_command: string | null;
  /** How AoE supplies this Session's pinned adapter, whatever this dashboard may do; null for others. */
  managed_by: "managed" | "auto_install_off" | "prebuilt" | null;
  /** How to install AoE's copy of a pinned adapter while automatic installs are off. */
  doctor_command: string | null;
}

export function fetchAgentInstallInfo(sessionId: string): Promise<AgentInstallInfo | null> {
  return fetchJson<AgentInstallInfo>(`/api/sessions/${encodeURIComponent(sessionId)}/acp/install-info`);
}

/** Markdown recap of events `seq < beforeSeq`, offered after a `session/load` failure. */
export function fetchContextPrimer(
  sessionId: string,
  beforeSeq: number,
  signal?: AbortSignal,
): Promise<ContextPrimerResponse | null> {
  const params = new URLSearchParams({ before_seq: String(beforeSeq) });
  return fetchJson<ContextPrimerResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/acp/context-primer?${params.toString()}`,
    signal ? { signal } : undefined,
  );
}

// --- Devices ---

/** A persisted login session, surfaced as a connected device. Backed by
 *  the server's login-session store (#1235), so it survives a daemon
 *  restart. `current` flags the session making the request. */
export interface DeviceSession {
  session_id: string;
  user_agent: string;
  created_ip: string;
  created_at: string;
  last_seen: string;
  current: boolean;
}

export function fetchDevices(): Promise<DeviceSession[] | null> {
  return fetchJson<DeviceSession[]>("/api/devices");
}

/** Revoke a single device's login session. Elevation-gated: a 403
 *  elevation_required pops the global passphrase prompt (handled by the
 *  fetch interceptor) and this resolves false so the caller can ask the
 *  user to retry after confirming. */
export async function revokeDevice(sessionId: string): Promise<boolean> {
  try {
    return await fetchOk(`/api/login/sessions/${encodeURIComponent(sessionId)}`, { method: "DELETE" });
  } catch {
    return false;
  }
}

/** Sign every device out (the escape hatch that replaces "restart logs
 *  everyone out"). Ends this session too. Elevation-gated. */
export async function signOutAllDevices(): Promise<boolean> {
  try {
    return await fetchOk("/api/login/logout-all", { method: "POST" });
  } catch {
    return false;
  }
}

/**
 * `aoe hooks approve` from the dashboard. Resolves to null once approved, or the sentence to show;
 * on `elevation_required` the passphrase prompt opens and the sentence asks for a retry.
 */
export async function approveAgentHooks(): Promise<string | null> {
  try {
    const res = await fetch("/api/hooks/approve", { method: "POST" });
    if (res.ok) return null;
    if (res.status === 403 && res.headers.get("AoE-Error-Code") === "elevation_required")
      return "Confirm your passphrase, then allow again.";
    const payload = (await res.json().catch(() => null)) as Payload | null;
    return rawMessage(payload) || `Couldn't allow agent hooks (server returned ${res.status}).`;
  } catch {
    return "Couldn't reach the server.";
  }
}

// --- Wizard APIs ---

/** Null when the request failed, so callers can tell "no agents" from "unknown". */
export async function fetchAgents(profile?: string): Promise<AgentInfo[] | null> {
  const agents = await fetchProfileAgents(profile);
  return Array.isArray(agents) ? agents : null;
}

/** Like `fetchAgents`, but says when the Daemon has no such profile, which no retry fixes.
 *  With a `project`, `acp_create_ready` also counts that project's repository config and hooks. */
export async function fetchProfileAgents(
  profile?: string,
  project?: { path: string; scratch: boolean },
): Promise<AgentInfo[] | "profile_not_found" | null> {
  const params = new URLSearchParams();
  if (profile) params.set("profile", profile);
  if (project?.scratch) params.set("scratch", "true");
  else if (project?.path) params.set("path", project.path);
  const query = params.toString();
  try {
    const res = await fetch(`/api/agents${query ? `?${query}` : ""}`);
    if (res.ok) return (await res.json()) as AgentInfo[];
    if (res.status !== 404) return null;
    const body = (await res.json().catch(() => null)) as { error?: unknown } | null;
    return body?.error === "profile_not_found" ? "profile_not_found" : null;
  } catch {
    return null;
  }
}

export async function fetchProfiles(): Promise<ProfileInfo[]> {
  return (await fetchJson<ProfileInfo[]>("/api/profiles")) ?? [];
}

export async function getHomePath(): Promise<string | null> {
  const data = await fetchJson<{ path?: string }>("/api/filesystem/home");
  return data?.path ?? null;
}

export async function browseFilesystem(
  path: string,
  limit?: number,
  filter?: string,
  showHidden = false,
): Promise<BrowseResponse & { ok: boolean }> {
  const params = new URLSearchParams({ path });
  if (limit != null) params.set("limit", String(limit));
  if (filter) params.set("filter", filter);
  if (showHidden) params.set("show_hidden", "true");
  const data = await fetchJson<BrowseResponse>(`/api/filesystem/browse?${params}`);
  if (!data) return { entries: [], has_more: false, ok: false };
  return { ...data, ok: true };
}

/** The profile's groups, sorted by path; the served profile when omitted. */
export async function fetchGroups(profile?: string): Promise<GroupInfo[]> {
  const query = profile ? `?profile=${encodeURIComponent(profile)}` : "";
  return (await fetchJson<GroupInfo[]>(`/api/groups${query}`)) ?? [];
}

/** Resolve a plugin `dynamic_select` widget's options from the host (#2897).
 *  `depends` carries the current values of the widget's `depends_on` siblings
 *  in declaration order (for acp_models/acp_modes the first entry is the
 *  selected agent). Returns [] on any failure so the picker degrades to an
 *  empty list rather than throwing. */
export async function resolvePluginOptions(
  pluginId: string,
  source: string,
  depends: string[],
): Promise<{ value: string; label: string }[]> {
  try {
    const body = await fetchJson<{ options?: { value: string; label: string }[] }>(
      `/api/plugins/${encodeURIComponent(pluginId)}/settings/options/resolve`,
      jsonInit("POST", { source, depends }),
    );
    return body?.options ?? [];
  } catch {
    return [];
  }
}

export type ProjectTarget = { scope: "global" } | { scope: "profile"; profile: string };
export type ProjectReadContext = ProjectTarget | { scope?: never; profile?: string };

export function projectTarget(scope: ProjectInfo["scope"], profile: string): ProjectTarget {
  return scope === "profile" ? { scope, profile } : { scope };
}

function projectQuery(context: ProjectReadContext): string {
  const query = new URLSearchParams();
  if (context.scope) query.set("scope", context.scope);
  if ("profile" in context && context.profile) query.set("profile", context.profile);
  return query.toString();
}

export async function fetchProjects(context: ProjectReadContext, signal?: AbortSignal): Promise<ProjectInfo[] | null> {
  return fetchJson<ProjectInfo[]>(`/api/projects?${projectQuery(context)}`, { signal });
}

export type ImportableSessionsResult =
  | { ok: true; sessions: ImportableSession[]; truncated: boolean }
  | { ok: false; error: string; message: string };

/** Native sessions `agent` can import under `profile`, newest first, for the import picker. */
export async function listImportableSessions(agent: string, profile?: string): Promise<ImportableSessionsResult> {
  const params = new URLSearchParams({ agent });
  if (profile) params.set("profile", profile);
  const reply = await send(`/api/importable-sessions?${params}`).catch(() => null);
  if (!reply) return { ok: false, error: "network", message: "Network error" };
  const payload = reply.payload ?? {};
  if (!reply.ok) {
    return {
      ok: false,
      error: typeof payload.error === "string" ? payload.error : "server_error",
      message: typeof payload.message === "string" ? payload.message : `Server error (${reply.status})`,
    };
  }
  return {
    ok: true,
    sessions: (payload.sessions as ImportableSession[] | undefined) ?? [],
    truncated: payload.truncated === true,
  };
}

/** Error bodies may be JSON `{message}` or plain text. */
function parseApiErrorText(text: string, status: number): string {
  const fallback = `Server error (${status})`;
  try {
    return stringField(asPayload(JSON.parse(text)), "message") || fallback;
  } catch {
    return text || fallback;
  }
}

export async function createProject(body: {
  path: string;
  name?: string;
  scope: "global" | "profile";
  profile: string;
  allow_override?: boolean;
  default_base_branch?: string;
  pinned?: boolean;
  overrides?: ProjectOverrides;
}): Promise<{ ok: boolean; error?: string; project?: ProjectInfo }> {
  try {
    const res = await fetch("/api/projects", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      return { ok: false, error: parseApiErrorText(await res.text(), res.status) };
    }
    const project = (await res.json()) as ProjectInfo;
    return { ok: true, project };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

export async function deleteProject(name: string, target: ProjectTarget): Promise<{ ok: boolean; error?: string }> {
  try {
    const res = await fetch(`/api/projects/${encodeURIComponent(name)}?${projectQuery(target)}`, { method: "DELETE" });
    if (!res.ok) return { ok: false, error: parseApiErrorText(await res.text(), res.status) };
    return { ok: true };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

/** Omitted fields are preserved. Null clears a base branch or individual override. */
export async function updateProject(
  name: string,
  target: ProjectTarget,
  patch: {
    default_base_branch?: string | null;
    pinned?: boolean;
    overrides?: { [K in keyof ProjectOverrides]?: ProjectOverrides[K] | null };
  },
): Promise<{ ok: boolean; error?: string; project?: ProjectInfo }> {
  try {
    const res = await fetch(`/api/projects/${encodeURIComponent(name)}?${projectQuery(target)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(patch),
    });
    if (!res.ok) return { ok: false, error: parseApiErrorText(await res.text(), res.status) };
    const project = (await res.json()) as ProjectInfo;
    return { ok: true, project };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

export async function fetchDockerStatus(): Promise<DockerStatusResponse> {
  return (
    (await fetchJson<DockerStatusResponse>("/api/docker/status")) ?? {
      available: false,
      runtime: null,
      runtime_name: null,
    }
  );
}

/** The repo's hooks need approval before this session can be created
 *  (#2066). The `hooks_need_trust` 403 triggers a canonical review; approval
 *  then carries that review's exact fingerprint. */
export interface HooksNeedTrust {
  /** The `on_create` commands that will run once approved. */
  onCreate: string[];
  /** The `on_launch` commands the same approval trusts (run on every later
   *  session start, including TUI/CLI ones). */
  onLaunch: string[];
  /** The `on_destroy` commands the same approval trusts (run on delete). */
  onDestroy: string[];
  /** Whether the repo's `.mcp.json` also needs approval at this fingerprint. */
  needsMcpTrust: boolean;
}

export interface CreationTrustRequest {
  path: string;
  profile?: string;
  scratch?: boolean;
}

export interface CreationTrustReview {
  fingerprint: CreationTrustFingerprint;
  merged_hooks: {
    on_create?: string[];
    on_launch?: string[];
    on_destroy?: string[];
  };
  repo_hooks: {
    on_create?: string[];
    on_launch?: string[];
    on_destroy?: string[];
  };
  mcp_summaries: string[];
  hooks_need_trust: boolean;
  mcp_need_trust: boolean;
}

function isCreationTrustFingerprint(value: unknown): value is CreationTrustFingerprint {
  const fingerprint = asPayload(value);
  return (
    fingerprint !== null &&
    typeof fingerprint.project_path === "string" &&
    typeof fingerprint.base_hooks_hash === "string" &&
    isNullableString(fingerprint.hooks_hash) &&
    isNullableString(fingerprint.mcp_hash)
  );
}

function parseCreationTrustReview(value: unknown): CreationTrustReview {
  const invalid = () => {
    throw new Error("Invalid creation trust review");
  };
  if (!value || typeof value !== "object") invalid();
  const review = value as Record<string, unknown>;
  if (
    !isCreationTrustFingerprint(review.fingerprint) ||
    typeof review.hooks_need_trust !== "boolean" ||
    typeof review.mcp_need_trust !== "boolean" ||
    !Array.isArray(review.mcp_summaries) ||
    !review.mcp_summaries.every((summary) => typeof summary === "string")
  ) {
    invalid();
  }
  for (const field of ["merged_hooks", "repo_hooks"]) {
    const hooks = review[field];
    if (!hooks || typeof hooks !== "object") invalid();
    for (const hook of ["on_create", "on_launch", "on_destroy"]) {
      const commands = (hooks as Record<string, unknown>)[hook];
      if (
        commands !== undefined &&
        (!Array.isArray(commands) || !commands.every((command) => typeof command === "string"))
      ) {
        invalid();
      }
    }
  }
  return value as CreationTrustReview;
}

export async function reviewCreationTrust(
  body: CreationTrustRequest,
): Promise<{ ok: true; review: CreationTrustReview } | { ok: false; error: string }> {
  try {
    const res = await fetch("/api/sessions/creation-trust", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    const text = await res.text();
    if (!res.ok) {
      return { ok: false, error: text || `Server error (${res.status})` };
    }
    return { ok: true, review: parseCreationTrustReview(JSON.parse(text) as unknown) };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

/** The companion extension the Daemon offers the tool, if any. A failed read is no offer. */
export async function fetchAgentExtensionOffer(query: {
  tool: string;
  profile: string;
  path: string;
  sandbox: boolean;
}): Promise<{ ok: boolean; offer: AgentExtensionOffer | null; message?: string }> {
  try {
    const params = new URLSearchParams({
      tool: query.tool,
      profile: query.profile,
      path: query.path,
      sandbox: String(query.sandbox),
    });
    const reply = await send(`/api/plugins/agent-extensions/offer?${params.toString()}`, {
      headers: ACCEPT_JSON,
    });
    if (!reply.ok || !reply.payload) {
      return { ok: false, offer: null, message: stringField(reply.payload, "message") };
    }
    const offer = reply.payload.offer as AgentExtensionOffer | null | undefined;
    return { ok: true, offer: offer ?? null };
  } catch (e) {
    return { ok: false, offer: null, message: networkError(e) };
  }
}

/** Record the user's companion extension answer with the Daemon. */
export async function decideAgentExtension(
  decision: AgentExtensionDecision,
): Promise<{ ok: boolean; code?: string; message?: string }> {
  // The create waits on this answer, so one that never comes must count as failed.
  const result = await okWithMessage("/api/plugins/agent-extensions/decision", {
    ...jsonInit("POST", decision),
    signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
  });
  return { ok: result.ok, code: result.code, message: result.message };
}

// The Daemon's create stages; anything else from the wire is no stage.
const CREATE_STAGES: readonly CreateStage[] = [
  "preparing",
  "pulling_image",
  "starting_container",
  "running_hooks",
  "starting",
];

export async function createSession(body: CreateSessionRequest): Promise<{
  ok: boolean;
  error?: string;
  session?: SessionResponse;
  hooksNeedTrust?: HooksNeedTrust;
  /** The repository's hook configuration changed since the trust review; review it again. */
  trustChanged?: boolean;
  /** No definite answer (dropped request, or a proxy timeout page), so the create may still be running. */
  network?: boolean;
  /** A restarted daemon cannot tell whether the first attempt ran; retrying stops here. */
  outcomeUnknown?: boolean;
  /** Set for any typed refusal other than the ones flagged above. */
  failure?: CreateFailure;
}> {
  try {
    const res = await fetch("/api/sessions", jsonInit("POST", body, PROMPT_ORIGIN_HEADERS));
    if (res.status === 409 && res.headers.get("aoe-error-code") === "creation_trust_changed") {
      return {
        ok: false,
        error: "Repository hook configuration changed; review it again",
        trustChanged: true,
      };
    }
    if (res.ok) {
      const session = (await res.json()) as SessionResponse;
      // The linked item now shows as started in every mounted suggestions view.
      if (body.suggestion) notifySuggestionsChanged();
      return { ok: true, session };
    }
    const text = await res.text();
    let data: Payload | null = null;
    try {
      data = asPayload(JSON.parse(text));
    } catch {
      // A proxy can answer with plain text.
    }
    const code = stringField(data, "error");
    // Only a typed error is a verdict; a proxy failure can leave create running.
    if (code === undefined && (res.status === 408 || res.status >= 500)) {
      return { ok: false, error: `No answer from the server (${res.status})`, network: true };
    }
    if (!data) return { ok: false, error: `Server error (${res.status}): ${text.slice(0, 200)}` };
    const message = stringField(data, "message");
    if (code === "create_outcome_unknown") {
      return { ok: false, error: message || "Whether the session was created is unknown.", outcomeUnknown: true };
    }
    if (code !== "hooks_need_trust") {
      const error = message || `Server error (${res.status})`;
      if (code === undefined) return { ok: false, error };
      const stage = CREATE_STAGES.find((known) => known === data.stage) ?? null;
      const reference = stringField(data, "reference") ?? res.headers.get("x-request-id");
      return { ok: false, error, failure: { code, message: error, stage, reference } };
    }
    return {
      ok: false,
      error: message || "Repository hooks require trust",
      hooksNeedTrust: {
        onCreate: stringList(data.on_create),
        onLaunch: stringList(data.on_launch),
        onDestroy: stringList(data.on_destroy),
        needsMcpTrust: data.needs_mcp_trust === true,
      },
    };
  } catch (e) {
    return { ok: false, error: networkError(e), network: true };
  }
}

/** The Daemon's answer for a `Creating` row with no create behind it, as a restart leaves one. */
export const CREATE_OUTCOME_UNKNOWN = "create_outcome_unknown";

/** Progress of an in-flight create sent with `key`; null once it has finished, or before it
 *  is registered. `untilNamed` holds the answer until the Daemon names the Session, for at
 *  most 10s: an answer without `session_id` means ask again. */
export async function fetchCreateProgress(
  key: string,
  untilNamed = false,
): Promise<CreateProgress | typeof CREATE_OUTCOME_UNKNOWN | null> {
  try {
    const res = await fetch(
      `/api/sessions/create-progress/${encodeURIComponent(key)}${untilNamed ? "?wait=session_id" : ""}`,
    );
    if (res.ok) return (await res.json()) as CreateProgress;
    return res.headers.get("aoe-error-code") === CREATE_OUTCOME_UNKNOWN ? CREATE_OUTCOME_UNKNOWN : null;
  } catch {
    return null;
  }
}

/** Whether a Creating row has a create behind it, for a row with no `idempotency_key` to poll. */
export async function fetchCreationOutcome(sessionId: string): Promise<typeof CREATE_OUTCOME_UNKNOWN | null> {
  try {
    const res = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/creation`);
    return res.headers.get("aoe-error-code") === CREATE_OUTCOME_UNKNOWN ? CREATE_OUTCOME_UNKNOWN : null;
  } catch {
    return null;
  }
}

// --- Login ---

export interface LoginStatus {
  required: boolean;
  authenticated: boolean;
  /** Whether the session currently sits inside the 15-minute step-up
   *  window. Sensitive routes (terminal attach, acp prompt /
   *  approval / file mutations) only execute while this is true.
   *  See #1131. */
  elevated: boolean;
  /** Seconds remaining on the current elevation window, or null when
   *  not elevated. */
  elevated_until_secs: number | null;
  /** This origin has an enrolled passkey. */
  passkey_available?: boolean;
}

export async function loginStatus(): Promise<LoginStatus> {
  return (
    (await fetchJson<LoginStatus>(`/api/login/status?origin=${encodeURIComponent(window.location.origin)}`)) ?? {
      required: false,
      authenticated: true,
      elevated: true,
      elevated_until_secs: null,
    }
  );
}

/** Verify the auth token via a session-exempt endpoint (`/api/login/status`).
 *  Returning `true` means the token authenticated; the caller still has to
 *  consult `loginStatus()` to decide between the main app and LoginPage.
 *  Used by the token entry page so a valid-token-but-needs-passphrase paste
 *  is accepted instead of being misread as a token rejection. */
export async function verifyToken(): Promise<boolean> {
  try {
    return await fetchOk("/api/login/status");
  } catch {
    return false;
  }
}

export async function login(passphrase: string): Promise<{ ok: boolean; error?: string }> {
  return withBindingSecret("Could not create device binding for this browser", async (secret) => {
    const res = await fetch("/api/login", jsonInit("POST", { passphrase, device_binding_secret: secret }));
    if (res.ok) return { ok: true };
    const payload = (await res.json().catch(() => null)) as Payload | null;
    return { ok: false, error: rawMessage(payload) ?? `Login failed (${res.status})` };
  });
}

export { passkeysSupported } from "./passkeySupport";

type PasskeyResult = { ok: boolean; error?: string; cancelled?: boolean };

/** Start a ceremony, let the browser run it, and finish it. `finishExtra` adds fields to the finish request. */
async function runPasskeyCeremony<Options>(
  startUrl: string,
  startBody: unknown,
  finishUrl: string,
  finishExtra: Record<string, unknown>,
  prompt: (options: Options) => Promise<Credential | null>,
  failure: string,
): Promise<PasskeyResult> {
  const start = await send(startUrl, jsonInit("POST", startBody));
  if (!start.ok) return { ok: false, error: rawMessage(start.payload) ?? `${failure} (${start.status})` };
  const transactionId = stringField(start.payload, "transaction_id");
  const options = asPayload(start.payload?.options)?.publicKey;
  if (!transactionId || !asPayload(options)) return { ok: false, error: failure };
  let credential: unknown;
  try {
    // The browser's JSON parser validates the WebAuthn options.
    const result = await prompt(options as Options);
    if (!result) return { ok: false, cancelled: true };
    credential = (result as PublicKeyCredential).toJSON();
  } catch (err) {
    if (err instanceof DOMException && err.name === "NotAllowedError") return { ok: false, cancelled: true };
    return { ok: false, error: err instanceof Error ? err.message : failure };
  }
  const finish = await send(finishUrl, jsonInit("POST", { transaction_id: transactionId, credential, ...finishExtra }));
  return finish.ok ? { ok: true } : { ok: false, error: rawMessage(finish.payload) ?? `${failure} (${finish.status})` };
}

/** Sign in with an enrolled passkey. `cancelled` means the user dismissed the browser prompt. */
export function loginWithPasskey(): Promise<PasskeyResult> {
  return withBindingSecret("Could not create device binding for this browser", (secret) =>
    runPasskeyCeremony<PublicKeyCredentialRequestOptionsJSON>(
      "/api/login/passkey/start",
      undefined,
      "/api/login/passkey/finish",
      { device_binding_secret: secret },
      (options) => navigator.credentials.get({ publicKey: PublicKeyCredential.parseRequestOptionsFromJSON(options) }),
      "Passkey sign-in failed",
    ).catch(() => ({ ok: false as const, error: "Network error" })),
  );
}

/** Enrol a passkey for this origin. Elevation-gated; a 403 pops the passphrase prompt (fetch interceptor). */
export function registerPasskey(label: string): Promise<PasskeyResult> {
  return runPasskeyCeremony<PublicKeyCredentialCreationOptionsJSON>(
    "/api/passkeys/register/start",
    { label },
    "/api/passkeys/register/finish",
    {},
    (options) => navigator.credentials.create({ publicKey: PublicKeyCredential.parseCreationOptionsFromJSON(options) }),
    "Could not add passkey",
  ).catch(() => ({ ok: false, error: "Network error" }));
}

export interface PasskeyInfo {
  credential_id: string;
  label: string;
  origin: string;
  created_at_ms: number;
  last_used_at_ms: number | null;
}

export function fetchPasskeys(): Promise<PasskeyInfo[] | null> {
  return fetchJson<PasskeyInfo[]>("/api/passkeys");
}

/** Elevation-gated; resolves false when the interceptor pops the passphrase prompt. */
export function removePasskey(credentialId: string): Promise<boolean> {
  return fetchOk(`/api/passkeys/${encodeURIComponent(credentialId)}`, { method: "DELETE" });
}

export interface NewDeviceCode {
  id: string;
  code: string;
  address: string;
  /** What the QR code holds. */
  link: string;
  /** Null from a Daemon built without the dashboard. */
  qr_svg: string | null;
  expires_in_secs: number;
}

export type DeviceCodeStatus =
  | { state: "open"; expires_in_secs: number }
  | {
      state: "claimed";
      number: number;
      user_agent: string;
      ip: string;
      expires_in_secs: number;
    }
  | { state: "allowed" }
  | { state: "signed_in" }
  | { state: "too_many_guesses" };

type DeviceCodeRefusal = { ok: false; code: string | null; error: string };

/** For a question whose answer the screen cannot go on without: one that hangs is given up. */
const withDeadline = (init: RequestInit): RequestInit => ({ ...init, signal: AbortSignal.timeout(10_000) });

async function deviceCodeCall<T>(
  path: string,
  init: RequestInit = {},
): Promise<{ ok: true; value: T } | DeviceCodeRefusal> {
  try {
    const res = await fetch(path, withDeadline(init));
    const payload = (await res.json().catch(() => null)) as Payload | null;
    if (res.ok && payload) return { ok: true, value: payload as T };
    return {
      ok: false,
      code: res.headers.get("AoE-Error-Code") ?? stringField(payload, "error") ?? null,
      error: rawMessage(payload) ?? `The Daemon answered ${res.status}`,
    };
  } catch {
    return { ok: false, code: null, error: "Network error" };
  }
}

/** Make a one-time code for a new device. Elevation-gated; a 403 pops the passphrase prompt (fetch interceptor). */
export const createDeviceCode = () => deviceCodeCall<NewDeviceCode>("/api/login/device-codes", jsonInit("POST"));

export const fetchDeviceCodeStatus = (id: string) =>
  deviceCodeCall<DeviceCodeStatus>(`/api/login/device-codes/${encodeURIComponent(id)}`);

/** Sign in the device that used the code. Elevation-gated, like making the code. */
export const allowDevice = (id: string) =>
  deviceCodeCall<unknown>(`/api/login/device-codes/${encodeURIComponent(id)}/allow`, jsonInit("POST"));

export const closeDeviceCode = (id: string) =>
  deviceCodeCall<unknown>(`/api/login/device-codes/${encodeURIComponent(id)}`, jsonInit("DELETE"));

/** Use a code on the new device. The number shows on both devices, for the person to compare. */
export function claimDeviceCode(code: string): Promise<{ ok: true; number: number } | { ok: false; error: string }> {
  return withBindingSecret("Could not create device binding for this browser", async (secret) => {
    const claimed = await deviceCodeCall<{ number: number }>(
      "/api/login/device/claim",
      jsonInit("POST", { code, device_binding_secret: secret }),
    );
    return claimed.ok
      ? { ok: true as const, number: claimed.value.number }
      : { ok: false as const, error: claimed.error };
  });
}

/** Ask, on the new device, whether the code it used was allowed. Only with `finish` does an ok answer sign in, and then
 *  every tab of this browser. A failure to reach the Daemon, as when a phone sleeps, keeps it waiting: only the Daemon's
 *  own refusal ends the wait. */
export function collectDeviceSignIn(
  code: string,
  finish: boolean,
): Promise<{ ok: boolean; waiting?: boolean; error?: string }> {
  return withBindingSecret("Could not access device binding for this browser", async (secret) => {
    const reply = await send(
      "/api/login/device/collect",
      withDeadline(jsonInit("POST", { code, device_binding_secret: secret, finish })),
    ).catch(() => null);
    if (!reply) return { ok: false, waiting: true };
    const { ok, status, payload } = reply;
    if (status === 202) return { ok: false, waiting: true };
    if (ok) return { ok: true };
    return { ok: false, waiting: status >= 500, error: rawMessage(payload) ?? "The sign-in ended" };
  });
}

/**
 * Re-verify the passphrase to open a fresh 15-minute elevation
 * window. Required before the acp/terminal can perform
 * SSH-equivalent actions when the prior window has lapsed. See
 * #1131.
 *
 * Attaches the device-binding header explicitly rather than relying
 * on the global fetch interceptor; auth-sensitive endpoints should
 * not depend on monkey-patching to carry their second factor.
 */
export async function elevateLogin(
  passphrase: string,
): Promise<{ ok: boolean; error?: string; elevated_until_secs?: number }> {
  return withBindingSecret("Could not access device binding for this browser", async (secret) => {
    const { ok, status, payload } = await send(
      "/api/login/elevate",
      jsonInit("POST", { passphrase }, { "X-Aoe-Device-Binding": secret }),
    );
    if (ok) return { ok: true, elevated_until_secs: payload?.elevated_until_secs as number | undefined };
    return { ok: false, error: rawMessage(payload) ?? `Elevation failed (${status})` };
  });
}

export async function logout(): Promise<void> {
  try {
    await fetch("/api/logout", { method: "POST" });
  } catch {
    // Best effort
  } finally {
    // Drop the per-device binding secret so a future login generates
    // a fresh one alongside the new session cookie. Without this, an
    // attacker who later obtains a stale localStorage snapshot still
    // holds a valid binding for the next session created on this
    // browser. See #1131.
    try {
      clearDeviceBindingSecret();
    } catch {
      // ignore
    }
    // Drop the cached sound settings so a future user on the same tab
    // does not inherit the previous user's.
    try {
      const { clearSoundCache } = await import("./soundPlayer");
      clearSoundCache();
    } catch {
      // ignore
    }
  }
}

/**
 * Rename a session's title. When the session is a tied aoe-managed worktree
 * (session.tie_workdir_to_name), the server also moves the worktree directory
 * to match and returns 409 if the session is running, so the message is
 * surfaced to the caller. See #1927.
 */
export type SessionEditResult =
  | (SessionMutation & { ok: true; warnings?: string[] })
  | { ok: false; message?: string; warnings?: never; session?: never; cursor?: never };

export async function renameSession(id: string, title: string): Promise<SessionEditResult> {
  try {
    const res = await fetch("/api/sessions/" + id, jsonInit("PATCH", { title }));
    if (!res.ok) {
      const payload = (await res.json().catch(() => null)) as Payload | null;
      return { ok: false, message: stringField(payload, "message") };
    }
    const mutation = await sessionMutation(res);
    if (!mutation)
      return { ok: false, message: "Session rename acknowledgment is unavailable; its outcome may be unknown." };
    const { outcome, ...session } = mutation.session as SessionResponse & { outcome?: Payload };
    const receipt = { session, cursor: mutation.cursor };
    if (!outcome) return { ok: false, message: "Session rename outcome is unavailable; its outcome may be unknown." };
    const warnings = stringList(outcome.warnings);
    return warnings.length > 0 ? { ok: true, ...receipt, warnings } : { ok: true, ...receipt };
  } catch {
    return { ok: false };
  }
}

/**
 * Manually re-run smart rename ("Auto-name now") for a still-default-named
 * structured-view session whose automatic rename never landed. Best-effort and
 * async: a 202 means the one-shot was re-triggered, not that the title changed.
 * Returns the server message on failure (409 when the session already has a
 * custom name or has no prompt yet) so the caller can surface it.
 */
export async function smartRenameSession(id: string): Promise<{ ok: boolean; message?: string }> {
  try {
    return await okWithMessage(`/api/sessions/${encodeURIComponent(id)}/smart-rename`, { method: "POST" });
  } catch {
    return { ok: false };
  }
}

/**
 * Request an on-demand "summary of the conversation so far" for a
 * structured-view session (see #2808). Best-effort: a 202 means the summary
 * one-shot started, and the result arrives later as a ConversationSummary
 * event over the structured-view WS. Returns the server's message on a gate
 * failure (not structured, no one-shot agent, sandboxed) so the caller can
 * surface it.
 */
export async function summarizeSession(id: string): Promise<{ ok: boolean; message?: string }> {
  try {
    return await okWithMessage(`/api/sessions/${encodeURIComponent(id)}/summarize`, { method: "POST" });
  } catch {
    return { ok: false };
  }
}

/** Restarts a sandboxed session on a new container from the current local image. */
export async function recreateSessionContainer(id: string): Promise<{ ok: boolean; message?: string }> {
  return okWithMessage(`/api/sessions/${encodeURIComponent(id)}/recreate-container`, { method: "POST" });
}

/** Restarts a session's Agent, replacing a running structured worker; the conversation resumes.
 *  With `tool`, the session restarts on that tool instead. */
export async function restartSession(
  id: string,
  opts?: { tool?: string },
): Promise<{ ok: boolean; message?: string; code?: string }> {
  try {
    return await okWithMessage(
      `/api/sessions/${encodeURIComponent(id)}/restart`,
      opts?.tool ? jsonInit("POST", { tool: opts.tool }) : { method: "POST" },
    );
  } catch {
    return { ok: false };
  }
}

/** Tool names this session can swap to without losing its conversation; null when they can't be listed. */
export async function fetchAccountTargets(id: string): Promise<string[] | null> {
  const body = await fetchJson<{ targets?: string[] }>(`/api/sessions/${encodeURIComponent(id)}/account-targets`);
  if (!body?.targets) {
    reportError("could not list the accounts a session can switch to", {
      level: "warn",
      target: "web.client.api",
      sessionId: id,
    });
  }
  return body?.targets ?? null;
}

/** Restarts the session as another account of the same agent. The server refuses with a message, changing nothing, when the conversation would not carry over. */
export async function switchSessionAccount(id: string, tool: string): Promise<{ ok: boolean; message?: string }> {
  return okWithMessage(
    `/api/sessions/${encodeURIComponent(id)}/restart`,
    jsonInit("POST", { tool, require_account_carry: true }),
  );
}

/** Explicit shared recovery. Never replay a prompt or reinterpret the server's selection token. */
export async function recoverSession(
  id: string,
  action: "same" | "fresh",
  expected: string,
): Promise<{ ok: boolean; message?: string }> {
  return okWithMessage(
    `/api/sessions/${encodeURIComponent(id)}/restart`,
    jsonInit("POST", { recovery: { action, expected } }),
  );
}

/**
 * Edit a managed worktree session's workdir name: move the worktree
 * directory and, optionally, rename its git branch. The session must not be
 * running. Returns the server's validation message on failure so the caller
 * can surface it. See #1723.
 */
export async function setWorktreeName(id: string, name: string, renameBranch: boolean): Promise<SessionEditResult> {
  try {
    const res = await fetch(
      "/api/sessions/" + id + "/worktree-name",
      jsonInit("PATCH", { name, rename_branch: renameBranch }),
    );
    if (!res.ok) {
      const payload = (await res.json().catch(() => null)) as Payload | null;
      return { ok: false, message: stringField(payload, "message") };
    }
    const mutation = await sessionMutation(res);
    if (!mutation)
      return { ok: false, message: "Worktree edit acknowledgment is unavailable; its outcome may be unknown." };
    const { outcome, ...session } = mutation.session as SessionResponse & { outcome?: Payload };
    const receipt = { session, cursor: mutation.cursor };
    if (!outcome) return { ok: false, message: "Worktree edit outcome is unavailable; its outcome may be unknown." };
    const warnings = stringList(outcome.warnings);
    return warnings.length > 0 ? { ok: true, ...receipt, warnings } : { ok: true, ...receipt };
  } catch {
    return { ok: false };
  }
}

/** What happened to the session's agent after a repo was attached. */
export type AttachProjectWorker = "restarted" | "not_running" | "restart_failed";

export interface AttachProjectResult {
  ok: boolean;
  /** Canonical session and cursor are present on every acknowledged success. */
  session?: SessionResponse;
  cursor?: RuntimeCursor;
  /** Server validation message on failure, or the worker message on a failed restart. */
  message?: string;
  worker?: AttachProjectWorker;
  /** Directory leaf the repo was attached under. */
  name?: string;
  branch?: string;
  /** False when aoe checked out a branch the repo already had. */
  branchCreated?: boolean;
  /** New working directory when the attach converted the session into a
   *  workspace; absent when it already was one and nothing moved. */
  movedTo?: string;
  warnings?: string[];
}

/**
 * Attach another repo to a session that already exists, so an agent that turns
 * out to need a second repo keeps its conversation instead of the session being
 * recreated. Converts the session into a multi-repo workspace, which moves its
 * working directory unless it already was one, and restarts it there. See #3103.
 *
 * `project` is a path or the name of a registered project.
 *
 * A 200 with `outcome.worker.status: "restart_failed"` means the repo is attached and durable
 * but the session did not come back, so the caller must surface that rather than
 * treating the call as a plain success.
 */
export async function attachSessionProject(
  id: string,
  project: string,
  opts: { epoch: string; attachExistingBranch?: boolean },
): Promise<AttachProjectResult> {
  try {
    const res = await fetch(
      "/api/sessions/" + id + "/projects",
      jsonInit(
        "POST",
        { project, attach_existing_branch: opts.attachExistingBranch ?? false },
        { "aoe-runtime-epoch": opts.epoch },
      ),
    );
    if (!res.ok) {
      const payload = (await res.json().catch(() => null)) as Payload | null;
      return { ok: false, message: stringField(payload, "message") };
    }
    const mutation = await sessionMutation(res);
    if (!mutation)
      return { ok: false, message: "Project attachment acknowledgment is unavailable; its outcome may be unknown." };
    const { outcome, ...session } = mutation.session as SessionResponse & { outcome?: Payload };
    const receipt = { session, cursor: mutation.cursor };
    if (!outcome)
      return { ok: false, message: "Project attachment outcome is unavailable; its outcome may be unknown." };
    const attached = outcome.attached as Payload | undefined;
    const worker = outcome.worker as Payload | undefined;
    const status = worker?.status;
    if (!attached || !worker || (status !== "restarted" && status !== "not_running" && status !== "restart_failed")) {
      return { ok: false, message: "Project attachment outcome is invalid; its outcome may be unknown." };
    }
    return {
      ok: true,
      ...receipt,
      worker: status,
      message: stringField(worker, "message"),
      name: stringField(attached, "name"),
      branch: stringField(attached, "branch"),
      branchCreated: typeof attached.branch_created === "boolean" ? attached.branch_created : undefined,
      movedTo: stringField(attached, "moved_to"),
      warnings: Array.isArray(outcome.warnings) ? (outcome.warnings as string[]) : undefined,
    };
  } catch {
    return { ok: false };
  }
}

/** Move an existing session to another group, create a new group by
 *  passing a path that does not exist yet, or clear the group with an
 *  empty string (the ungroup sentinel, matching session creation and the
 *  TUI). Hits the dedicated `PATCH /api/sessions/:id/group` sub-route. */
export async function updateSessionGroup(id: string, group: string): Promise<SessionMutation | null> {
  try {
    const res = await fetch(`/api/sessions/${encodeURIComponent(id)}/group`, jsonInit("PATCH", { group }));
    return await sessionMutation(res);
  } catch {
    return null;
  }
}

/** A saved level: the daemon's mutation, or the re-read session and snapshot cursor when only a re-read confirmed it. */
export type McpAccessSave = { mutation: SessionMutation };

/** Set a session's own aoe tools reach (`inherit` clears it). A 403 `elevation_required`
 *  pops the global passphrase prompt (handled by the fetch interceptor). A 5xx, an unreadable
 *  success or a lost response may follow a committed write, so the session is re-read before
 *  the save is called failed; a 4xx rejected it before anything was stored. */
export async function saveSessionMcpAccess(id: string, mcpAccess: McpAccessChoice): Promise<McpAccessSave | null> {
  let uncertain: boolean;
  try {
    const res = await fetch(
      `/api/sessions/${encodeURIComponent(id)}/mcp-access`,
      jsonInit("PATCH", { mcp_access: mcpAccess }),
    );
    const mutation = await sessionMutation(res);
    if (mutation) return { mutation };
    uncertain = res.ok || res.status >= 500;
  } catch {
    uncertain = true;
  }
  if (!uncertain) return null;
  const sessions = await fetchSessions();
  const row = sessions?.sessions.find((session) => session.id === id);
  return sessions && row && (row.mcp_access ?? "inherit") === mcpAccess
    ? { mutation: { session: row, cursor: sessions.cursor } }
    : null;
}

/** A refusal carries the Daemon's code and message, e.g. `request_changed` when the Session
 *  replaced its request or `not_found` when none is pending. */
export type AccessAnswerResult =
  | { ok: true; mutation: SessionMutation | null }
  | { ok: false; code?: string; message?: string };

/** Answer a Session's pending aoe access request; `request_id` is the id of the request shown, so a
 *  request the Session replaced meanwhile is refused (409) instead of answered. Accepting needs a recent passphrase: a 403
 *  `elevation_required` pops the global prompt (handled by the fetch interceptor).
 *  `level` lowers an accepted escalation. */
export async function answerAccessRequest(
  id: string,
  answer: { request_id: number; accept: boolean; level?: Exclude<McpAccessChoice, "inherit"> },
): Promise<AccessAnswerResult> {
  try {
    const res = await fetch(`/api/sessions/${encodeURIComponent(id)}/access-request`, jsonInit("POST", answer));
    if (res.ok) return { ok: true, mutation: await sessionMutation(res) };
    const body = (await res.json().catch(() => null)) as { error?: string; message?: string } | null;
    return { ok: false, code: res.headers.get("AoE-Error-Code") ?? body?.error, message: body?.message };
  } catch {
    return { ok: false };
  }
}

/** How an answer to a plugin prompt ended. `gone`: no longer open (answered elsewhere, expired
 *  or withdrawn). `elevation`: Allow needs the passphrase, which the fetch interceptor asks for.
 *  `refused`: the daemon refused it, the prompt is still open. `unconfirmed`: no receipt came
 *  back, so the daemon may have passed the answer on. */
export type PluginPromptAnswer =
  | { outcome: "answered"; mutation: SessionMutation | null }
  | { outcome: "gone" | "elevation" | "refused" | "unconfirmed" };

export async function answerPluginPrompt(id: string, promptId: number, accept: boolean): Promise<PluginPromptAnswer> {
  let res: Response;
  try {
    res = await fetch(
      `/api/sessions/${encodeURIComponent(id)}/plugin-prompts/${encodeURIComponent(String(promptId))}`,
      jsonInit("POST", { accept }),
    );
  } catch {
    return { outcome: "unconfirmed" };
  }
  if (res.status === 404) return { outcome: "gone" };
  if (res.status === 403 && res.headers.get("AoE-Error-Code") === "elevation_required") return { outcome: "elevation" };
  if (res.status >= 500) return { outcome: "unconfirmed" };
  if (!res.ok) return { outcome: "refused" };
  try {
    return { outcome: "answered", mutation: await sessionMutation(res) };
  } catch {
    return { outcome: "answered", mutation: null };
  }
}

/** End a link between two Sessions, from either side. */
export async function removeSessionLink(id: string, peer: string): Promise<SessionMutation | null> {
  try {
    const res = await fetch(
      `/api/sessions/${encodeURIComponent(id)}/mcp-links/${encodeURIComponent(peer)}`,
      jsonInit("DELETE"),
    );
    return await sessionMutation(res);
  } catch {
    return null;
  }
}

/** Three-preset helper for the sidebar context menu:
 *  - "off":     set all three overrides to false (silence this session)
 *  - "default": clear all three overrides (inherit server defaults)
 *  - "all":     set all three overrides to true (notify on any event)
 *  Sends all three fields in one PATCH to avoid multi-request ordering. */
export async function setSessionNotifications(
  id: string,
  preset: "off" | "default" | "all",
  expectedEpoch: string,
): Promise<SessionSettingOutcome> {
  const value = preset === "off" ? false : preset === "all" ? true : null;
  try {
    const res = await fetch(
      `/api/sessions/${id}/notifications`,
      jsonInit(
        "PATCH",
        { notify_on_waiting: value, notify_on_idle: value, notify_on_error: value },
        { "aoe-runtime-epoch": expectedEpoch },
      ),
    );
    return await sessionSettingOutcome(res, id, expectedEpoch);
  } catch {
    return { outcome: "uncertain" };
  }
}

/** Set or clear (`null`) one repo's diff base; omit `repo` for a single-repo session. */
export async function setSessionDiffBase(
  id: string,
  baseBranch: string | null,
  repo?: string | null,
): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(
      id,
      "diff-base",
      jsonInit("PATCH", repo ? { base_branch: baseBranch, repo } : { base_branch: baseBranch }),
    );
  } catch {
    return null;
  }
}

/** Pin or unpin a session; every Client lifts a pinned row to the top of its header. */
export async function setSessionPin(id: string, pinned: boolean): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "pin", jsonInit("PATCH", { pinned }));
  } catch {
    return null;
  }
}

/** Archive or unarchive a session. On archive (with `killPane` true or
 *  omitted), the server tears down all tmux sessions and shuts down the
 *  ACP worker for acp-mode sessions. Sending a message auto-unarchives.
 *  See #1581, #1868. */
export async function setSessionArchive(
  id: string,
  archived: boolean,
  killPane = true,
): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "archive", jsonInit("PATCH", { archived, kill_pane: killPane }));
  } catch {
    return null;
  }
}

/** Archives these unused Sessions. One used in the meantime is in neither list. */
export const archiveUnusedSessions = (ids: string[]) =>
  fetchJson<{ archived: string[]; failed: string[]; automatic: boolean }>(
    "/api/sessions/archive-unused",
    jsonInit("POST", { ids }),
  );

/** Move a session to the trash (#2489): stops the live session (ACP
 *  shutdown, which preserves the transcript, plus optional tmux teardown)
 *  and hides it from the normal list while keeping every durable artifact so
 *  it can be restored. NOT a permanent delete; use `deleteWorkspace` for that. */
export async function trashSession(id: string, killPane = true): Promise<SessionResponse | null> {
  try {
    return withMoveWarning(await sessionUpdate(id, "trash", jsonInit("POST", { kill_pane: killPane })), (o) =>
      stringField(o.relocation as Payload | undefined, "warning"),
    );
  } catch {
    return null;
  }
}

export interface TrashRetryConsent {
  expected_profile: string;
  expected_generation: number;
}

export async function retryTrashSession(
  id: string,
  consent: TrashRetryConsent,
  expectedEpoch: string,
): Promise<SessionSettingOutcome & { message?: string }> {
  try {
    const response = await fetch(
      `/api/sessions/${encodeURIComponent(id)}/trash`,
      jsonInit(
        "POST",
        {
          kill_pane: true,
          expected_profile: consent.expected_profile,
          expected_generation: consent.expected_generation,
        },
        { "aoe-runtime-epoch": expectedEpoch },
      ),
    );
    if (!response.ok) {
      const payload = (await response.json().catch(() => null)) as Payload | null;
      return {
        outcome: response.status >= 500 ? "uncertain" : "rejected",
        message: stringField(payload, "message") ?? `Trash retry failed (HTTP ${response.status})`,
      };
    }
    const result = await sessionSettingOutcome(response, id, expectedEpoch);
    if (result.outcome !== "committed") {
      return { ...result, message: "Trash retry was not confirmed. Refresh before retrying." };
    }
    const session = result.mutation.session;
    let message: string | undefined;
    if (
      "outcome" in session &&
      session.outcome &&
      typeof session.outcome === "object" &&
      "relocation" in session.outcome
    ) {
      const relocation = session.outcome.relocation;
      if (relocation && typeof relocation === "object") {
        if ("reason" in relocation && typeof relocation.reason === "string") message = relocation.reason;
        else if ("warning" in relocation && typeof relocation.warning === "string") message = relocation.warning;
      }
    }
    return { ...result, message };
  } catch (error) {
    return { outcome: "uncertain", message: networkError(error) };
  }
}

/** Restore a trashed session (#2489): clears `trashed_at`, returning it to
 *  its prior bucket with its transcript and metadata intact. */
export async function restoreSession(id: string): Promise<SessionMutation | null> {
  try {
    const response = await fetch(`/api/sessions/${encodeURIComponent(id)}/restore`, jsonInit("POST"));
    const mutation = await sessionMutation(response);
    if (!mutation) return null;
    return {
      ...mutation,
      session: withMoveWarning(mutation.session, (outcome) => stringField(outcome, "warning"))!,
    };
  } catch {
    return null;
  }
}

/** Stop a session, matching the TUI's `x` keybind: kills the tmux pane and
 *  stops (but does not remove) the Docker container for plain sessions, or
 *  shuts down the worker for structured-view sessions. The session record is
 *  preserved with status `Stopped` and can be resumed later. NOT a delete. */
export async function stopSessionWithReceipt(
  id: string,
): Promise<{ session: SessionResponse; mutation: SessionMutation | null } | { refused: true } | null> {
  try {
    const response = await fetch(`/api/sessions/${encodeURIComponent(id)}/stop`, jsonInit("POST"));
    if (!response.ok) {
      // Only the structured Stop path can use this code as a pre-admission refusal.
      return response.status === 409 && response.headers.get("AoE-Error-Code") === "lifecycle_locked"
        ? { refused: true }
        : null;
    }
    const session = (await response.json()) as SessionResponse;
    if (session?.id !== id) return null;
    const cursor = runtimeCursor(response);
    return { session, mutation: cursor && cursor.revision > 0n ? { session, cursor } : null };
  } catch {
    return null;
  }
}

export async function stopSession(id: string): Promise<SessionResponse | null> {
  const result = await stopSessionWithReceipt(id);
  return result && "session" in result ? result.session : null;
}

/** A 409 code for a start refused because the session is archived or trashed. */
export const isStartRefusal = (code: string | undefined) => code === "session_archived" || code === "session_trashed";

export type StartSessionResult =
  | { ok: true; session: SessionResponse }
  | { ok: false; refused: boolean; message?: string };

/**
 * Start (resume) a stopped session, the inverse of stopSession: restarts a
 * plain session's pane or un-parks a structured session so its worker
 * respawns. `refused` marks a 409 for an archived or trashed session, which
 * the server left untouched.
 */
export async function startSession(id: string): Promise<StartSessionResult> {
  try {
    const res = await fetch(`/api/sessions/${id}/start`, { method: "POST" });
    if (res.ok) return { ok: true, session: (await res.json()) as SessionResponse };
    const body = await readPayload(res);
    return { ok: false, refused: isStartRefusal(stringField(body, "error")), message: stringField(body, "message") };
  } catch (e) {
    return { ok: false, refused: false, message: e instanceof Error ? e.message : "Network error" };
  }
}

/** Snooze or unsnooze a session. Pass `null` to unsnooze, or a positive
 *  number of minutes between 1 and 43200 (30 days) to snooze. The server
 *  validates against the shared `validate_snooze_duration` so the bounds
 *  match the TUI dialog presets and the CLI's `aoe session snooze`. See
 *  #1581. */
export async function setSessionSnooze(id: string, minutes: number | null): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "snooze", jsonInit("PATCH", { minutes }));
  } catch {
    return null;
  }
}

/** Ignore or unignore a session managed by another session. The row stays present and live. */
export async function setSessionIgnored(id: string, ignored: boolean): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "ignored", jsonInit("PATCH", { ignored }));
  } catch {
    return null;
  }
}

/** Hide or unhide a Session in the Hidden section. It still runs and takes sends, but goes quiet (CONTEXT.md **Hidden**). */
export async function setSessionHidden(id: string, hidden: boolean): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "hidden", jsonInit("PATCH", { hidden }));
  } catch {
    return null;
  }
}

/** Hides or unhides the Group `path` in `profile`, with every Session under it. */
export async function setGroupHidden(profile: string, path: string, hidden: boolean): Promise<boolean> {
  try {
    const res = await fetch("/api/groups/hide", {
      ...jsonInit("PATCH", { group: { profile, path }, hidden }),
      signal: AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS),
    });
    return res.ok;
  } catch {
    return false;
  }
}

/** Take ownership back from a managing session: clears its manager link and ignore marker. */
export async function reclaimSessionOwnership(id: string): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "reclaim-ownership", jsonInit("POST", { reclaim: true }));
  } catch {
    return null;
  }
}

/** Flag a session manually unread (`true`) or mark it read (`false`, clearing
 *  both auto and manual markers). Mirrors the TUI `u` toggle; the caller
 *  computes the target from the current state so an optimistic update stays in
 *  sync with the server. */
export async function setSessionUnread(id: string, unread: boolean): Promise<SessionResponse | null> {
  try {
    return await sessionUpdate(id, "unread", jsonInit("PATCH", { unread }));
  } catch {
    return null;
  }
}

export interface TrashPurgeConsent {
  expected_trashed_at: string;
  expected_trash_lifecycle_id: string;
  expected_generation: number;
}

export interface DeleteSessionOptions {
  delete_worktree?: boolean;
  delete_branch?: boolean;
  delete_sandbox?: boolean;
  force_delete?: boolean;
  /** For scratch sessions, keep the scratch directory on disk instead of
   *  removing it. The session record is still deleted. No effect on
   *  non-scratch sessions. */
  keep_scratch?: boolean;
  expected_trash?: boolean;
  trash_consents?: Record<string, TrashPurgeConsent>;
}

export interface WorkspaceDeleteFailure {
  id: string;
  error: string;
}

/** Another lifecycle operation holds the session; nothing changed, retry later. */
export type WorkspaceDeleteBusy = WorkspaceDeleteFailure;

export interface DeleteWorkspaceResult {
  ok: boolean;
  error?: string;
  messages?: string[];
  /** Ids the server actually deleted. */
  deleted?: string[];
  kept?: string[];
  /** Sessions that could not be deleted, with their error. */
  failed?: WorkspaceDeleteFailure[];
  /** Sessions skipped because another operation holds them. */
  busy?: WorkspaceDeleteBusy[];
}

/** Delete siblings before their shared-worktree owner under the selected consent. */
export async function deleteWorkspace(
  sessionIds: string[],
  options: DeleteSessionOptions = {},
): Promise<DeleteWorkspaceResult> {
  try {
    const res = await fetch(`/api/workspaces`, jsonInit("DELETE", { session_ids: sessionIds, ...options }));
    const data = (await res.json().catch(() => ({}))) as {
      message?: string;
      messages?: string[];
      deleted?: string[];
      kept?: string[];
      failed?: WorkspaceDeleteFailure[];
      busy?: WorkspaceDeleteBusy[];
    };
    if (!res.ok) {
      return {
        ok: false,
        error: data.message || `Server error (${res.status})`,
        failed: data.failed,
        busy: data.busy,
      };
    }
    // The endpoint always reports which sessions it removed. A 2xx without a
    // `deleted` array is not a confirmed deletion, so treat it as a failure
    // rather than dropping local state (drafts, caches) for sessions the
    // server may not have touched.
    if (!Array.isArray(data.deleted)) {
      return { ok: false, error: "Server did not confirm which sessions were deleted" };
    }
    return {
      ok: true,
      messages: data.messages,
      deleted: data.deleted,
      kept: data.kept,
      failed: data.failed,
      busy: data.busy,
    };
  } catch (e) {
    return {
      ok: false,
      error: `Network error: ${e instanceof Error ? e.message : "connection failed"}`,
    };
  }
}

// --- MCP servers (#1996) ---

export interface McpServerView {
  name: string;
  transport: string;
  command?: string;
  args?: string[];
  url?: string;
  envNames?: string[];
  headerNames?: string[];
  provenance: string;
  shadowed?: string[];
  loginId?: string;
  loginAction?: McpLoginAction;
  loginSupport?: "required" | "not_required" | "unknown";
  loginSupportReason?: string;
  /** On a kept server: what the global mcp.json holds under this name. */
  globalEntry?: McpGlobalEntry | null;
}

/** Keeping a server is refused unless the global entry is absent or `same`. */
export type McpGlobalEntry = "same" | "differs" | "bundle";

export type McpLoginAction = "log_in" | "log_in_again" | "check_login" | "none";

export interface McpConflictView {
  name: string;
  agent: string;
  previous: string;
  current: string;
  fingerprint: string;
  /** `global`, `profile:<name>` or `project-local` when that layer, not the native file, supplies this name. */
  shadowedBy?: string | null;
  globalEntry?: McpGlobalEntry | null;
}

export interface McpServersResponse {
  agent: string;
  profile?: string | null;
  effective: McpServerView[];
  keptOnRemoval: McpServerView[];
  disabled: McpServerView[];
  conflicts: McpConflictView[];
  driftPaused: boolean;
  /** The native config file the drift is about; keep, drop and resolve send it back. */
  nativeStore: string;
}

export function fetchMcpServers(agent?: string, refresh: boolean | string = false): Promise<McpServersResponse | null> {
  const params = [
    agent ? `agent=${encodeURIComponent(agent)}` : "",
    refresh ? "refresh=true" : "",
    typeof refresh === "string" ? `only=${encodeURIComponent(refresh)}` : "",
  ].filter(Boolean);
  const q = params.length ? `?${params.join("&")}` : "";
  return fetchJson<McpServersResponse>(`/api/mcp/servers${q}`);
}

/** A refusal the Daemon explains in a sentence for the user. */
export interface McpRefusal {
  refused: string;
}

/** `elevation`: the passphrase prompt is up and nothing was changed. */
async function mcpRefusal(res: Response): Promise<McpRefusal | "elevation" | null> {
  const code = res.headers.get("AoE-Error-Code");
  if (code === "elevation_required") return "elevation";
  if (code !== "mcp_server_exists" && code !== "mcp_choice_not_recorded") return null;
  const body = (await res.json()) as { message: string };
  return { refused: body.message };
}

export type McpResolveResult = "applied" | "stale" | "error" | "elevation" | McpRefusal;

/** Resolve, keep and drop answer alike: a 409 without a code means the list is out of date. */
async function mcpDriftAction(url: string, body: unknown): Promise<McpResolveResult> {
  try {
    const res = await fetch(url, jsonInit("POST", body));
    if (res.ok) return "applied";
    return (await mcpRefusal(res)) ?? (res.status === 409 ? "stale" : "error");
  } catch {
    return "error";
  }
}

export function resolveMcpConflict(
  name: string,
  agent: string,
  store: string,
  winner: "aoe" | "native",
  fingerprint: string,
): Promise<McpResolveResult> {
  return mcpDriftAction(mcpPath(name, "resolve"), { agent, store, winner, fingerprint });
}

export function keepMcpServer(name: string, agent: string, store: string): Promise<McpResolveResult> {
  return mcpDriftAction(mcpPath(name, "keep"), { agent, store });
}

export function dropMcpServer(name: string, agent: string, store: string): Promise<McpResolveResult> {
  return mcpDriftAction(mcpPath(name, "drop"), { agent, store });
}

/** `value` omitted keeps the stored secret on edit. */
export interface McpSecretEntry {
  name: string;
  value?: string;
}

export type McpServerInput =
  | { transport: "stdio"; command: string; args: string[]; env: McpSecretEntry[] }
  | { transport: "http" | "sse"; url: string; headers: McpSecretEntry[] };

export interface McpMutationResult {
  ok: boolean;
  error?: string;
  status?: number;
}

function mcpMutation(url: string, method: string, body?: unknown): Promise<McpMutationResult> {
  return skillRequest<McpMutationResult>(url, body === undefined ? { method } : jsonInit(method, body), () => ({}));
}

export function createMcpServer(name: string, input: McpServerInput): Promise<McpMutationResult> {
  return mcpMutation("/api/mcp/servers", "POST", { name, ...input });
}

export function updateMcpServer(name: string, input: McpServerInput): Promise<McpMutationResult> {
  return mcpMutation(`/api/mcp/servers/${encodeURIComponent(name)}`, "PUT", input);
}

export function deleteMcpServer(name: string): Promise<McpMutationResult> {
  return mcpMutation(`/api/mcp/servers/${encodeURIComponent(name)}`, "DELETE");
}

export interface McpLoginSummary {
  id: string;
  server: string;
  provenance: string;
  project: string | null;
  resource_origin: string;
  needs_login: boolean;
  expires_at: number | null;
}

export interface McpLoginRefusal {
  ok: false;
  status: number;
  code: string | null;
}

export type McpLoginStartResult =
  | { ok: true; attemptId: string; authorizationUrl: string; redirectMode: "daemon" | "paste" }
  | McpLoginRefusal;
export type McpLoginAttemptResult =
  | { ok: true; status: "pending" | "logged_in" | "failed" | "expired" | "cancelled"; verified: boolean }
  | McpLoginRefusal;
export type McpLoginCompleteResult = { ok: true; verified: boolean } | McpLoginRefusal;
export type McpLogoutResult = { ok: true; revocationFailed: boolean } | McpLoginRefusal;

export async function fetchMcpLogins(): Promise<McpLoginSummary[] | null> {
  const list = await fetchJson<{ logins?: unknown } | null>("/api/mcp/auth");
  return list && Array.isArray(list.logins) ? (list.logins as McpLoginSummary[]) : null;
}

async function mcpLoginRequest(
  url: string,
  init: RequestInit,
): Promise<{ ok: true; payload: Payload } | McpLoginRefusal> {
  try {
    const reply = await fetch(url, init);
    const payload = ((await reply.json().catch(() => null)) as Payload | null) ?? {};
    if (reply.ok) return { ok: true, payload };
    const code = reply.headers.get("aoe-error-code") ?? stringField(payload, "error") ?? null;
    return { ok: false, status: reply.status, code };
  } catch {
    return { ok: false, status: 0, code: null };
  }
}

export async function startMcpLogin(server: string, provenance?: string): Promise<McpLoginStartResult> {
  const reply = await mcpLoginRequest(
    "/api/mcp/auth/start",
    jsonInit("POST", { server, ...(provenance ? { provenance } : {}) }),
  );
  if (!reply.ok) return reply;
  const attemptId = stringField(reply.payload, "attempt_id");
  const authorizationUrl = stringField(reply.payload, "authorization_url");
  if (!attemptId || !authorizationUrl) return { ok: false, status: 200, code: null };
  const redirectMode = stringField(reply.payload, "redirect_mode") === "daemon" ? "daemon" : "paste";
  return { ok: true, attemptId, authorizationUrl, redirectMode };
}

const ATTEMPT_STATES = new Set(["pending", "logged_in", "failed", "expired", "cancelled"]);

export async function cancelMcpLoginAttempt(attemptId: string): Promise<void> {
  await mcpLoginRequest(`/api/mcp/auth/attempts/${encodeURIComponent(attemptId)}`, { method: "DELETE" });
}

export async function fetchMcpLoginAttempt(attemptId: string): Promise<McpLoginAttemptResult> {
  const reply = await mcpLoginRequest(`/api/mcp/auth/attempts/${encodeURIComponent(attemptId)}`, { method: "GET" });
  if (!reply.ok) return reply;
  const status = stringField(reply.payload, "status");
  if (!status || !ATTEMPT_STATES.has(status)) return { ok: false, status: 200, code: null };
  return {
    ok: true,
    status: status as "pending" | "logged_in" | "failed" | "expired" | "cancelled",
    verified: reply.payload.verified === true,
  };
}

export async function completeMcpLogin(attemptId: string, redirectUrl: string): Promise<McpLoginCompleteResult> {
  const reply = await mcpLoginRequest(
    "/api/mcp/auth/complete",
    jsonInit("POST", { attempt_id: attemptId, redirect_url: redirectUrl }),
  );
  return reply.ok ? { ok: true, verified: reply.payload.verified === true } : reply;
}

export async function deleteMcpLogin(id: string): Promise<McpLogoutResult> {
  const reply = await mcpLoginRequest(`/api/mcp/auth/${encodeURIComponent(id)}`, { method: "DELETE" });
  return reply.ok ? { ok: true, revocationFailed: reply.payload.revocation_failed === true } : reply;
}

export type McpToggleLayer = "global" | "profile" | "project" | "session";

export type McpPluginListStatus = "offered" | "no_answer" | "not_running";

export interface McpToggleRow {
  key: string;
  plugin_id: string | null;
  builtin?: boolean;
  enabled: boolean;
  decided_by: McpToggleLayer | "default";
  shadowed_by: string | null;
  unknown: boolean;
  plugin_status: McpPluginListStatus | null;
  loses_collision?: boolean;
  inherited?: { enabled: boolean; decided_by: McpToggleLayer | "default" };
  stored?: { enabled: boolean; decided_by: McpToggleLayer | "default" };
}

export interface McpToggleList {
  rows: McpToggleRow[];
  plugins: { plugin_id: string; status: McpPluginListStatus }[];
  layers_unreadable: boolean;
}

export interface McpToggleTarget {
  profile?: string;
  project?: string;
  session?: string;
}

export type McpToggleWriteResult = { ok: true } | { ok: false; code: string | null; message: string };

export async function fetchMcpToggles(target: McpToggleTarget): Promise<McpToggleList | null> {
  const query = new URLSearchParams(
    Object.entries(target).filter((entry): entry is [string, string] => !!entry[1]),
  ).toString();
  const list = await fetchJson<Partial<McpToggleList> | null>(`/api/mcp/toggles${query ? `?${query}` : ""}`);
  return list && Array.isArray(list.rows) && Array.isArray(list.plugins)
    ? { rows: list.rows, plugins: list.plugins, layers_unreadable: list.layers_unreadable === true }
    : null;
}

export async function setMcpToggle(
  layer: McpToggleLayer,
  key: string,
  enabled: boolean | null,
  target: McpToggleTarget,
): Promise<McpToggleWriteResult> {
  try {
    const reply = await fetch(`/api/mcp/toggles/${layer}`, jsonInit("PUT", { key, enabled, ...target }));
    if (reply.ok) return { ok: true };
    const payload = (await reply.json().catch(() => null)) as Payload | null;
    return {
      ok: false,
      code: reply.headers.get("aoe-error-code") ?? stringField(payload, "error") ?? null,
      message: stringField(payload, "message") ?? `Server error (${reply.status})`,
    };
  } catch (e) {
    return { ok: false, code: null, message: networkError(e) };
  }
}

// --- Skills (#3050) ---

export type SkillProvenance = { kind: "aoe-managed" } | { kind: "external"; root: string };

export interface SkillSummary {
  directory: string;
  name: string;
  description: string;
  provenance: SkillProvenance;
  provenanceLabel: string;
  writable: boolean;
}

export interface SkillDetail {
  directory: string;
  name: string;
  description: string;
  provenance: SkillProvenance;
  content: string;
}

export interface SkillRoot {
  id: string;
  label: string;
  relativePath: string;
  consumers: string[];
  legacy: boolean;
}

export interface SkillsResponse {
  skills: SkillSummary[];
  roots: SkillRoot[];
}

export interface SkillMutationResult {
  ok: boolean;
  directory?: string;
  error?: string;
  status?: number;
}

export function fetchSkills(): Promise<SkillsResponse | null> {
  return fetchJson<SkillsResponse>("/api/skills");
}

export function fetchSkill(source: string, directory: string): Promise<SkillDetail | null> {
  return fetchJson<SkillDetail>(`/api/skills/${encodeURIComponent(source)}/${encodeURIComponent(directory)}`);
}

async function skillMutation(url: string, method: string, body?: unknown): Promise<SkillMutationResult> {
  try {
    return await skillRequest<SkillMutationResult>(
      url,
      body === undefined ? { method } : jsonInit(method, body),
      (p) => ({
        directory: (p.directory as string | null | undefined) ?? undefined,
      }),
    );
  } catch (error) {
    return {
      ok: false,
      error: `Network error: ${error instanceof Error ? error.message : "connection failed"}`,
    };
  }
}

export function createSkill(directory: string, description?: string): Promise<SkillMutationResult> {
  return skillMutation("/api/skills", "POST", { directory, description });
}

export function updateSkill(directory: string, content: string): Promise<SkillMutationResult> {
  return skillMutation(`/api/skills/${encodeURIComponent(directory)}`, "PUT", { content });
}

export function deleteSkill(directory: string): Promise<SkillMutationResult> {
  return skillMutation(`/api/skills/${encodeURIComponent(directory)}`, "DELETE");
}

export function adoptSkill(source: string, directory: string, destination?: string): Promise<SkillMutationResult> {
  return skillMutation(`/api/skills/${encodeURIComponent(source)}/${encodeURIComponent(directory)}/adopt`, "POST", {
    destination,
  });
}

export type SkillSyncStatus = "created" | "updated" | "unchanged" | "removed" | "conflict" | "error";

/** One skill's sync outcome for one agent root. `message` is populated for
 *  `conflict` (the user's own skill, or an edited propagated copy, was left
 *  alone) and `error`. */
export interface SkillSyncOutcome {
  root: string;
  directory: string;
  status: SkillSyncStatus;
  message: string | null;
}

export interface SkillSyncResult {
  ok: boolean;
  outcomes: SkillSyncOutcome[];
  error?: string;
  status?: number;
}

/** Copy AoE-managed skills into each agent's own skills directory
 *  (`POST /api/skills/sync`). Omitting `roots` (or passing an empty array)
 *  syncs every root. Never overwrites or deletes anything AoE did not itself
 *  deploy and that is not still byte-identical to what AoE deployed; such
 *  cases come back as a `conflict` outcome instead. `replace` names skills
 *  the user has explicitly asked AoE to take over, so a conflict for that
 *  directory is overwritten instead of left alone; omitting it (or passing an
 *  empty array) overwrites nothing. `directories`, when non-empty, reconciles
 *  only those skills and skips orphan removal for everything else, so a
 *  single-skill share cannot touch unrelated skills. Distinct shape from
 *  {@link skillMutation} (outcomes array, not a single directory), so this is
 *  a sibling rather than a reuse. */
export async function syncSkills(options?: {
  roots?: string[];
  replace?: string[];
  directories?: string[];
}): Promise<SkillSyncResult> {
  try {
    return await skillRequest<SkillSyncResult>(
      "/api/skills/sync",
      jsonInit("POST", { roots: options?.roots, replace: options?.replace, directories: options?.directories }),
      (p) => ({ outcomes: (p.outcomes as SkillSyncOutcome[] | undefined) ?? [] }),
      { outcomes: [] },
    );
  } catch (error) {
    return {
      ok: false,
      outcomes: [],
      error: `Network error: ${error instanceof Error ? error.message : "connection failed"}`,
    };
  }
}

export interface TaskOutput {
  exists: boolean;
  output: string;
  truncated: boolean;
}

const TASK_OUTPUT_TIMEOUT_MS = 10_000;

/** Tail of a background shell's output; null when the request fails or times out. */
export async function fetchTaskOutput(sessionId: string, taskId: string): Promise<TaskOutput | null> {
  return fetchJson<TaskOutput>(
    `/api/sessions/${encodeURIComponent(sessionId)}/acp/tasks/${encodeURIComponent(taskId)}/output`,
    { signal: AbortSignal.timeout(TASK_OUTPUT_TIMEOUT_MS) },
  );
}

// --- First run ---

export interface SetupStatus {
  finished: boolean;
  /** First run was skipped from the TUI welcome. */
  deferred: boolean;
  /** Where the first session starts, from the TUI welcome. */
  project_path?: string;
  /** The served Profile has an Agent to start a session with. */
  agent_installed: boolean;
}

export type SetupPatch = Partial<{ finished: boolean; deferred: boolean }>;

export function fetchSetup(): Promise<SetupStatus | null> {
  return fetchJson<SetupStatus>("/api/setup", { signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS) });
}

export function updateSetup(patch: SetupPatch): Promise<{ ok: boolean; message?: string }> {
  return okWithMessage("/api/setup", {
    ...jsonInit("PATCH", patch),
    signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS),
  });
}

// --- Suggested sessions ---

export type SuggestionResult<T = undefined> = { ok: true; data: T } | { ok: false; error: string; stale: boolean };

export function fetchSuggestions(): Promise<SuggestionsSnapshot | null> {
  return fetchJson<SuggestionsSnapshot>("/api/suggestions");
}

/** A save the server may take a while on, such as one mapping among many; past this the caller reloads to see what stuck. */
const SUGGESTION_SAVE_TIMEOUT_MS = 15_000;

async function suggestionRequest<T>(
  url: string,
  method: string,
  body?: unknown,
  timeoutMs?: number,
): Promise<SuggestionResult<T>> {
  let res: Response;
  let text: string;
  try {
    const init = jsonInit(method, body);
    res = await fetch(url, timeoutMs ? { ...init, signal: AbortSignal.timeout(timeoutMs) } : init);
    text = await res.text();
  } catch (error) {
    if (error instanceof DOMException && error.name === "TimeoutError") {
      return { ok: false, error: "Timed out. It may have saved; reload to check.", stale: false };
    }
    return {
      ok: false,
      error: `Network error: ${error instanceof Error ? error.message : "connection failed"}`,
      stale: false,
    };
  }
  if (!res.ok) return { ok: false, error: parseApiErrorText(text, res.status), stale: res.status === 409 };
  if (!text) return { ok: true, data: undefined as T };
  // The request reached a server and a change may have applied, so this is not a network error.
  try {
    return { ok: true, data: JSON.parse(text) as T };
  } catch {
    return { ok: false, error: "Unexpected response from the server. Reload to see the current state.", stale: false };
  }
}

/** A change other mounted suggestion views must reload for, such as the sidebar section. */
async function suggestionMutation(url: string, method: string, body?: unknown): Promise<SuggestionResult<unknown>> {
  const result = await suggestionRequest(url, method, body);
  if (result.ok) notifySuggestionsChanged();
  return result;
}

export const refreshSuggestions = () => suggestionMutation("/api/suggestions/refresh", "POST");

export const runSuggestionFix = (providerId: string) =>
  suggestionRequest("/api/suggestions/fix", "POST", { provider_id: providerId });

/** Asks every provider to re-run its setup checks; results arrive on the next snapshot. */
export const runSuggestionChecks = () => suggestionRequest("/api/suggestions/checks/run", "POST");

/** `scope` is `trigger` to hide only the published occurrence, `item` to hide it for good.
 * `item` is left off, which older daemons read as their default. */
export const dismissSuggestion = (providerId: string, id: string, scope: "item" | "trigger", trigger?: string) =>
  suggestionMutation("/api/suggestions/dismiss", "POST", {
    provider_id: providerId,
    id,
    ...(scope === "trigger" ? { scope, trigger } : {}),
  });

/** Restores an item hidden by either scope. */
export const restoreSuggestion = (providerId: string, id: string) =>
  suggestionMutation("/api/suggestions/undismiss", "POST", { provider_id: providerId, id });

export const updateSuggestionSource = (providerId: string, criterion: string, enabled: boolean) =>
  suggestionMutation("/api/suggestions/sources", "PATCH", { provider_id: providerId, criterion, enabled });

/** Turns auto start on for a kind (at most `cap` items per refresh, `inFlight` running per Project) or off. */
export const putSuggestionAutoStart = (
  providerId: string,
  criterion: string,
  enabled: boolean,
  cap?: number,
  inFlight?: number,
) =>
  suggestionMutation("/api/suggestions/auto-start", "PUT", {
    provider_id: providerId,
    criterion,
    enabled,
    cap,
    in_flight: inFlight,
  });

/** Resolves the wizard prefill. Creates nothing. */
export const prepareSuggestion = (providerId: string, id: string) =>
  suggestionRequest<SuggestionPrepared>("/api/suggestions/prepare", "POST", { provider_id: providerId, id });

export type SuggestionPrefsPatch = Partial<Omit<SuggestionPrefs, "provider_order">> & {
  provider_order?: string[];
  provider_enabled?: Record<string, boolean>;
};

export const updateSuggestionPrefs = (patch: SuggestionPrefsPatch) =>
  suggestionMutation("/api/suggestions/prefs", "PATCH", patch);

export async function fetchSuggestionPresets(): Promise<SuggestionPresetEntry[] | null> {
  const body = await fetchJson<{ presets: SuggestionPresetEntry[] }>("/api/suggestions/presets");
  return body?.presets ?? null;
}

export const putSuggestionPreset = (providerId: string, criterion: string, preset: SuggestionPreset) =>
  suggestionMutation("/api/suggestions/presets", "PUT", { provider_id: providerId, criterion, preset });

/** Drops the edits, so the kind follows the Profile's defaults and the provider's prompt again. */
export const resetSuggestionPreset = (providerId: string, criterion: string) =>
  suggestionMutation(
    `/api/suggestions/presets?${new URLSearchParams({ provider_id: providerId, criterion })}`,
    "DELETE",
  );

/** The repo's hooks, as `POST /start` returns them with a 409 `hooks_need_trust`. */
export interface StartHooksReview {
  commands: { on_create?: string[]; on_launch?: string[]; on_destroy?: string[] };
  needs_mcp_trust?: boolean;
  /** Redacted one-line summaries of the repo's MCP servers. */
  mcp_summaries?: string[];
  review_fingerprint: CreationTrustFingerprint;
}

export interface StartOptions {
  /** Links the item's repo to this registered Project, then starts. */
  project?: { path: string };
  approve_hooks?: boolean;
  review_fingerprint?: CreationTrustFingerprint;
}

export type StartResult =
  | { kind: "started"; sessionId: string; title: string }
  | { kind: "already_started"; sessionId: string }
  | { kind: "hooks_need_trust"; review: StartHooksReview }
  /** The approved review no longer matches the repo: ask again, without approval. */
  | { kind: "trust_changed" }
  /** The server said no: `reason` is what went wrong, `hint` what to do. */
  | { kind: "failed"; reason: string; hint?: string; retryable: boolean }
  | { kind: "stale" }
  /** The repo has no linked Project: pick one with "Start in…". */
  | { kind: "no_project" }
  | { kind: "error"; error: string };

/** What `POST /api/suggestions/start` answered (or `start-batch` for one item), as a {@link StartResult}. */
function startResult(status: number, text: string): StartResult {
  let body: Record<string, unknown> = {};
  try {
    body = text ? (JSON.parse(text) as Record<string, unknown>) : {};
  } catch {
    // Handled below by status.
  }
  const str = (v: unknown) => (typeof v === "string" ? v : undefined);
  if (status >= 200 && status < 300) {
    const sessionId = str(body.session_id);
    if (!sessionId)
      return { kind: "error", error: "Unexpected response from the server. Reload to see the current state." };
    notifySuggestionsChanged();
    return { kind: "started", sessionId, title: str(body.title) ?? "" };
  }
  const code = str(body.error);
  if (status === 409 && code === "already_started") {
    notifySuggestionsChanged();
    return { kind: "already_started", sessionId: str(body.session_id) ?? "" };
  }
  if (status === 409 && code === "hooks_need_trust") {
    const commands = asPayload(body.commands);
    const { review_fingerprint, needs_mcp_trust, mcp_summaries } = body;
    const { on_create, on_launch, on_destroy } = commands ?? {};
    if (
      !commands ||
      !isCreationTrustFingerprint(review_fingerprint) ||
      (on_create !== undefined && !isStringList(on_create)) ||
      (on_launch !== undefined && !isStringList(on_launch)) ||
      (on_destroy !== undefined && !isStringList(on_destroy)) ||
      (needs_mcp_trust !== undefined && typeof needs_mcp_trust !== "boolean") ||
      (mcp_summaries !== undefined && !isStringList(mcp_summaries))
    ) {
      return {
        kind: "error",
        error:
          "The Session did not start because the approval review was invalid. Try starting the suggestion again to request a new review.",
      };
    }
    return {
      kind: code,
      review: {
        commands: {
          ...(on_create !== undefined ? { on_create } : {}),
          ...(on_launch !== undefined ? { on_launch } : {}),
          ...(on_destroy !== undefined ? { on_destroy } : {}),
        },
        ...(needs_mcp_trust !== undefined ? { needs_mcp_trust } : {}),
        ...(mcp_summaries !== undefined ? { mcp_summaries } : {}),
        review_fingerprint,
      },
    };
  }
  if (status === 409 && code === "trust_changed") return { kind: "trust_changed" };
  if (status === 409 && code === "stale_suggestion") return { kind: "stale" };
  if (status === 422 && code === "start_failed") {
    return {
      kind: "failed",
      reason: str(body.reason) ?? str(body.message) ?? "The Session could not be started.",
      hint: str(body.hint),
      retryable: body.retryable !== false,
    };
  }
  if (status === 400 && code === "no_project") return { kind: "no_project" };
  return { kind: "error", error: parseApiErrorText(text, status) };
}

/** Starts a Session from a suggestion with its kind's preset; the server answers 201 once it exists. */
export async function startSuggestion(
  providerId: string,
  id: string,
  options: StartOptions = {},
): Promise<StartResult> {
  try {
    const res = await fetch("/api/suggestions/start", jsonInit("POST", { provider_id: providerId, id, ...options }));
    return startResult(res.status, await res.text());
  } catch (error) {
    return { kind: "error", error: `Network error: ${error instanceof Error ? error.message : "connection failed"}` };
  }
}

/** Most items the daemon takes in one batch start. */
export const START_BATCH_MAX = 25;

/**
 * Starts the items in one request, one after another on the daemon, never approving hooks.
 * The results come back in the order sent, each as `startSuggestion` would have answered it.
 */
export async function startSuggestions(items: { provider_id: string; id: string }[]): Promise<StartResult[]> {
  const failAll = (error: string): StartResult[] => items.map(() => ({ kind: "error", error }));
  let res: Response;
  let text: string;
  try {
    res = await fetch("/api/suggestions/start-batch", jsonInit("POST", { items }));
    text = await res.text();
  } catch (error) {
    return failAll(`Network error: ${error instanceof Error ? error.message : "connection failed"}`);
  }
  let results: { status?: unknown; body?: unknown }[] | undefined;
  try {
    results = res.ok ? (JSON.parse(text) as { results: typeof results }).results : undefined;
  } catch {
    // Handled below.
  }
  if (!results || results.length !== items.length) {
    return failAll(
      res.ok
        ? "Unexpected response from the server. Reload to see the current state."
        : parseApiErrorText(text, res.status),
    );
  }
  return results.map((r) => startResult(typeof r.status === "number" ? r.status : 0, JSON.stringify(r.body ?? {})));
}

export async function fetchSuggestionMappings(): Promise<SuggestionMapping[] | null> {
  const body = await fetchJson<{ mappings: SuggestionMapping[] }>("/api/suggestions/mappings");
  return body?.mappings ?? null;
}

export const putSuggestionMapping = (providerId: string, mappingKey: string, projects: string[]) =>
  suggestionRequest(
    "/api/suggestions/mappings",
    "PUT",
    {
      provider_id: providerId,
      mapping_key: mappingKey,
      projects,
    },
    SUGGESTION_SAVE_TIMEOUT_MS,
  );

export async function fetchSuggestionProjects(): Promise<SuggestionProject[] | null> {
  const body = await fetchJson<{ projects: SuggestionProject[] }>("/api/suggestions/projects");
  return body?.projects ?? null;
}

export const deleteSuggestionMapping = (providerId: string, mappingKey: string) =>
  suggestionRequest(
    `/api/suggestions/mappings?${new URLSearchParams({ provider_id: providerId, mapping_key: mappingKey })}`,
    "DELETE",
  );

// --- Sandbox login ---

export type SandboxLoginState = "needed" | "ok" | "not_applicable";

export interface SandboxLoginStatus {
  state: SandboxLoginState;
  running: boolean;
  heldSessions: number;
}

/**
 * Null when the status cannot be read. Needs no elevation and never carries the link.
 * `tool` is the agent whose shared credential file to read; the server picks the profile's default login tool when omitted.
 * `command` is the one a session's launch runs for `tool` when it overrides the profile's, as the server named it.
 * `profile` is the session's profile as the server named it in its error; the daemon's profile when omitted.
 */
export async function getSandboxLoginStatus(
  tool?: string,
  command?: string,
  profile?: string,
): Promise<SandboxLoginStatus | null> {
  const params = new URLSearchParams();
  if (tool) params.set("tool", tool);
  // Only with its tool: the server refuses a command for no tool.
  if (tool && command) params.set("command", command);
  if (profile) params.set("profile", profile);
  const query = params.toString() ? `?${params}` : "";
  const body = await fetchJson<{
    status?: { state?: SandboxLoginState };
    running?: { login_id?: string } | null;
    held_sessions?: number;
  }>(`/api/sandbox/login${query}`, { headers: ACCEPT_JSON });
  const state = body?.status?.state;
  if (!state) return null;
  return { state, running: Boolean(body?.running), heldSessions: body?.held_sessions ?? 0 };
}

/** A failed call: the server's `error` code and `message`, or only `message` on a network failure. */
export interface SandboxLoginFailure {
  kind: "error";
  status: number;
  code?: string;
  message: string;
}

function sandboxLoginFailure(reply: Reply | null, fallback: string): SandboxLoginFailure {
  if (!reply) return { kind: "error", status: 0, message: "Network error." };
  return {
    kind: "error",
    status: reply.status,
    code: stringField(reply.payload, "error"),
    message: stringField(reply.payload, "message") ?? `${fallback} (HTTP ${reply.status}).`,
  };
}

/**
 * Start a login, or get the running one. `force` logs in although the credential is usable;
 * `tool` names the agent whose shared credential file to log in (the server picks the profile's default login tool when omitted);
 * `command` is the one a session's launch runs for `tool` when it overrides the profile's, as the server named it in its error;
 * `profile` is the session's profile, as the server named it too (the daemon's profile when omitted);
 * `lease` is the dialog's own, the same for every start it repeats, so a lost answer still leaves it a lease to leave by.
 */
export async function startSandboxLogin(
  force = false,
  tool?: string,
  command?: string,
  profile?: string,
  lease?: string,
): Promise<{ kind: "started"; loginId: string; lease?: string; url: string } | SandboxLoginFailure> {
  const reply = await send("/api/sandbox/login", jsonInit("POST", { force, tool, command, profile, lease })).catch(
    () => null,
  );
  const loginId = stringField(reply?.payload, "login_id");
  const url = stringField(reply?.payload, "url");
  if (reply?.ok && loginId && url) return { kind: "started", loginId, lease: stringField(reply.payload, "lease"), url };
  return sandboxLoginFailure(reply, "Could not start the login");
}

/** Hand the code to the login client. `invalid_code` (400) leaves the login running; every other failure ended it. */
export async function submitSandboxLoginCode(
  loginId: string,
  code: string,
): Promise<{ kind: "ok" } | SandboxLoginFailure> {
  const reply = await send(`/api/sandbox/login/${encodeURIComponent(loginId)}/code`, jsonInit("POST", { code })).catch(
    () => null,
  );
  if (reply?.ok) return { kind: "ok" };
  return sandboxLoginFailure(reply, "Could not submit the code");
}

/**
 * What the code exchange of a login came to, for a client that lost the answer to its code.
 * `null` when the server could not be asked.
 */
export async function getSandboxLoginOutcome(
  loginId: string,
): Promise<"succeeded" | "failed" | "pending" | "unknown" | null> {
  const body = await fetchJson<{ outcome?: string }>(`/api/sandbox/login/${encodeURIComponent(loginId)}`, {
    headers: ACCEPT_JSON,
  });
  const outcome = body?.outcome;
  return outcome === "succeeded" || outcome === "failed" || outcome === "pending" || outcome === "unknown"
    ? outcome
    : null;
}

/** Best effort, like `cancelSandboxLogin`, for a dialog that never learned the login id of its start. */
export async function leaveSandboxLogin(lease: string): Promise<void> {
  await fetchOk(`/api/sandbox/login?lease=${encodeURIComponent(lease)}`, { method: "DELETE" });
}

/**
 * Best effort: the server also answers 204 for a login that already ended. The login is shared by
 * the dialogs for one credential, so `lease` (from the start) leaves only this dialog's part of it.
 */
export async function cancelSandboxLogin(loginId: string, lease?: string): Promise<void> {
  const query = lease ? `?lease=${encodeURIComponent(lease)}` : "";
  await fetchOk(`/api/sandbox/login/${encodeURIComponent(loginId)}${query}`, { method: "DELETE" });
}

export interface SpeechConnection {
  provider: string;
  address: string;
  model: string;
  signed_in: boolean;
  /** Whether to send the words still being said about every second; a cloud provider hears each second once. */
  live_drafts: boolean;
}

export interface SpeechCloudProvider {
  id: string;
  name: string;
  /** Where the user gets a key. */
  keys_at: string;
  /** What it costs beyond other providers. */
  note?: string;
}

export interface SpeechStatus {
  connection: SpeechConnection | null;
  /** A Speech server that answered on the Daemon's own computer. */
  local_server: string | null;
  cloud_providers: SpeechCloudProvider[];
  /** Correction suggestions. Unset without an own server, where none are made. */
  suggestions?: {
    on: boolean;
    waiting: number;
    /** Known words of more than one word, such as "pull request". */
    phrases: string[];
  } | null;
}

export type SpeechSignIn =
  | { kind: "key"; key: string }
  | { kind: "basic"; user: string; password: string }
  | { kind: "header"; name: string; value: string };

export interface SpeechConnectRequest {
  provider: string;
  address?: string;
  model?: string;
  /** Left out, the Daemon keeps the saved one while provider and address stay the same. */
  sign_in?: SpeechSignIn;
}

export type SpeechRefusal = { ok: false; code: string | null; message: string | null };
export type SpeechConnectResult = { ok: true; connection: SpeechConnection; seconds: number } | SpeechRefusal;

/** `"refused"` where this Daemon offers no speech, as in CityHall mode; `null` when it did not answer. */
export async function fetchSpeech(): Promise<SpeechStatus | "refused" | null> {
  try {
    const reply = await fetch("/api/speech", { signal: AbortSignal.timeout(SETUP_REQUEST_TIMEOUT_MS) });
    if (reply.status === 403) return "refused";
    return reply.ok ? ((await reply.json()) as SpeechStatus) : null;
  } catch {
    return null;
  }
}

export async function fetchSpeechModels(): Promise<string[] | null> {
  return (await fetchJson<{ models: string[] }>("/api/speech/models"))?.models ?? null;
}

/** Tests the connection; the Daemon saves it only when it works. */
export function connectSpeech(request: SpeechConnectRequest): Promise<SpeechConnectResult> {
  return askSpeech("/api/speech", jsonInit("PUT", request), (payload) => {
    const connection = asPayload(payload?.connection);
    if (
      !connection ||
      typeof connection.provider !== "string" ||
      typeof connection.address !== "string" ||
      typeof connection.model !== "string" ||
      typeof connection.signed_in !== "boolean" ||
      typeof connection.live_drafts !== "boolean" ||
      typeof payload?.seconds !== "number"
    ) {
      return null;
    }
    return {
      connection: {
        provider: connection.provider,
        address: connection.address,
        model: connection.model,
        signed_in: connection.signed_in,
        live_drafts: connection.live_drafts,
      },
      seconds: payload.seconds,
    };
  });
}

export function forgetSpeech(): Promise<{ ok: true } | SpeechRefusal> {
  return askSpeech("/api/speech", { method: "DELETE" }, () => ({}));
}

/** The Daemon words what went wrong with speech, the same for every Client. */
export function explainSpeech({ code, message }: SpeechRefusal): string {
  if (code === "elevation_required") return "Confirm your passphrase, then try again.";
  if (code === null) return "Could not reach the Daemon.";
  return message ?? "That did not work.";
}

export interface SpeechWord {
  word: string;
  /** What is always replaced by it. */
  heard: string[];
}

export interface SpeechWords {
  /** Newest first. */
  words: SpeechWord[];
  /** How many of them go to the Speech server as hints: the ones used last. */
  hinted: number;
  /** Only in the answer to a save that changed something. */
  saved?: SavedWord;
}

/** One save, to name it for Undo. `new` when it made the word. */
export interface SavedWord {
  id: string;
  new: boolean;
}

function isSpeechWords(payload: Payload | null): payload is Payload & SpeechWords {
  if (
    !payload ||
    typeof payload.hinted !== "number" ||
    !everyRow(payload.words, (row) => typeof row.word === "string" && isStringList(row.heard))
  ) {
    return false;
  }
  const saved = asPayload(payload.saved);
  return (
    payload.saved === undefined || (saved !== null && typeof saved.id === "string" && typeof saved.new === "boolean")
  );
}

function askWords(init: RequestInit): Promise<({ ok: true } & SpeechWords) | SpeechRefusal> {
  return askSpeech("/api/speech/words", init, (payload) => (isSpeechWords(payload) ? payload : null), {
    ok: false,
    code: "no_words",
    message: "This Daemon does not have My words.",
  });
}

let lastAsked: Promise<unknown> = Promise.resolve();
/** One at a time: each answer is the whole list, so a late one would bring an old list back. */
function inTurn<T>(
  ask: (init: RequestInit) => Promise<T>,
  init: RequestInit,
  deadline = SETUP_REQUEST_TIMEOUT_MS,
): Promise<T> {
  // With a deadline, so that one without an answer cannot hold back the rest.
  const asked = lastAsked.then(() => ask({ ...init, signal: AbortSignal.timeout(deadline) }));
  lastAsked = asked;
  return asked;
}
const askWordsInTurn = (init: RequestInit, deadline?: number) => inTurn(askWords, init, deadline);

export const fetchSpeechWords = () => askWordsInTurn({});

/** A change that depends on the list as it is once its turn comes. */
type WordsChange = (words: SpeechWord[]) => RequestInit;

/** Without an answer a change may still be saved, so `saved` looks for it in the list. */
async function changeWords(change: RequestInit | WordsChange, saved: (words: SpeechWord[]) => boolean) {
  const answer = await (typeof change === "function"
    ? inTurn(async (init) => {
        const now = await askWords(init);
        return now.ok ? askWords({ ...change(now.words), ...init }) : now;
      }, {})
    : askWordsInTurn(change));
  if (answer.ok || answer.code !== null) return answer;
  // Shorter, since the user has waited for one deadline already.
  const now = await askWordsInTurn({}, 5_000);
  return now.ok && saved(now.words) ? now : answer;
}

/** Letter by letter, as the Daemon does: a whole word would turn a final Σ into another letter. */
export const lower = (text: string) => Array.from(text, (letter) => letter.toLowerCase()).join("");
export const sameText = (a: string, b: string) => lower(a) === lower(b);
/** The same for two fixes that the Daemon counts as one. */
export const fixKey = ({ heard, wanted }: SpeechFix) => lower(`${heard}\n${wanted}`);

/** Spaces as the Daemon keeps them. `\s` differs from it in U+0085 and U+FEFF. */
export const cleanSpeechWord = (text: string) => text.replace(/\p{White_Space}+/gu, " ").replace(/^ | $/g, "");

/** `replaces` is the word as it was before an edit, and `was` its texts: the Daemon keeps what others changed since. */
export const saveSpeechWord = (entry: SpeechWord, replaces?: string, was: string[] = []) =>
  changeWords(jsonInit("PUT", { ...entry, replaces, ...(replaces && { was }) }), (words) => {
    // The Daemon drops extra spaces, repeats and the word itself.
    const word = cleanSpeechWord(entry.word);
    const heard = entry.heard.map(cleanSpeechWord).filter((text) => text !== word);
    const kept = heard.filter((text, index) => heard.findIndex((other) => sameText(other, text)) === index);
    // The new name can also be another word of the list, and then the rename was not saved.
    if (replaces && !sameText(replaces, word) && words.some((known) => sameText(known.word, replaces))) return false;
    // After an edit, the texts another Client added stay beside these.
    return words.some(
      (known) =>
        known.word === word &&
        (replaces !== undefined || known.heard.length === kept.length) &&
        kept.every((text) => known.heard.includes(text) || was.includes(text)) &&
        !was.some((text) => !has(kept, text) && has(known.heard, text)),
    );
  });

export const deleteSpeechWord = (word: string) =>
  changeWords(jsonInit("DELETE", { word }), (words) => !words.some((known) => sameText(known.word, word)));

/** What the server wrote, and what the user made of it. */
export interface SpeechFix {
  heard: string;
  wanted: string;
}

const has = (texts: string[], text: string) => texts.some((other) => sameText(other, text));

/** Adds the fix to its word, or as a new one. */
export async function addSpeechFix({ heard, wanted }: SpeechFix) {
  let sent = { word: wanted, heard: [heard] };
  const result = await changeWords(
    (words) => {
      const before = words.find((known) => sameText(known.word, wanted));
      // Only the capitals were fixed: the word in the list gets the user's.
      if (before) sent = { word: sameText(heard, wanted) ? wanted : before.word, heard: [...before.heard, heard] };
      return jsonInit("PUT", { ...sent, replaces: before?.word, was: before?.heard });
    },
    (words) => words.some((known) => sameText(known.word, wanted) && has(known.heard, heard)),
  );
  return { result, sent };
}

/** Takes back saves by their ids. */
export async function undoSpeechWord(undo: string[]) {
  const ask = (deadline?: number) => askWordsInTurn(jsonInit("DELETE", { undo }), deadline);
  const answer = await ask();
  // Without an answer it may be done already, and then the Daemon no longer knows the saves.
  return answer.ok || answer.code !== null ? answer : ask(5_000);
}

export interface SpeechSuggestions {
  on: boolean;
  /** Made in at least two messages; `times` counts them. Most often first. */
  waiting: (SpeechFix & { times: number })[];
  dismissed: SpeechFix[];
}

function isSpeechSuggestions(payload: Payload | null): payload is Payload & SpeechSuggestions {
  const isFix = (row: Payload) => typeof row.heard === "string" && typeof row.wanted === "string";
  return (
    payload !== null &&
    typeof payload.on === "boolean" &&
    everyRow(payload.waiting, (row) => isFix(row) && typeof row.times === "number") &&
    everyRow(payload.dismissed, isFix)
  );
}

function askSuggestions(init: RequestInit): Promise<({ ok: true } & SpeechSuggestions) | SpeechRefusal> {
  return askSpeech("/api/speech/suggestions", init, (payload) => (isSpeechSuggestions(payload) ? payload : null), {
    ok: false,
    code: "no_suggestions",
    message: "This Daemon does not suggest words.",
  });
}

export const fetchSpeechSuggestions = () => inTurn(askSuggestions, {});

export const changeSpeechSuggestions = (change: { on: boolean } | { dismiss: SpeechFix } | { bring_back: SpeechFix }) =>
  inTurn(askSuggestions, jsonInit("PATCH", change));

/** The fixes in one sent message. A failure only means that they do not count. */
export const sendSpeechFixes = (fixes: SpeechFix[]) =>
  askSpeech("/api/speech/suggestions", jsonInit("POST", { fixes }), () => ({}));

export type SpeechText = { ok: true; text: string } | SpeechRefusal;

/** The first hints that make a short header, since a proxy may refuse 8 KB. The Daemon uses 50 characters of each and
 *  1,000 in all. */
function hintHeader(hints: string[]): string {
  let header = "";
  for (const hint of hints) {
    // Without half characters, as a cut label can end in: encoding throws on one.
    const next = `${header}${header && "%0A"}${encodeURIComponent(hint.slice(0, 100).replace(/\p{Surrogate}/gu, ""))}`;
    if (next.length > 4000) break;
    header = next;
  }
  return header;
}

/** `hints` are words to expect, such as names. The Daemon refuses it once `provider` is not the connected one. */
export function transcribeSpeech(wav: Blob, hints: string[], provider: string): Promise<SpeechText> {
  return askSpeech(
    "/api/speech/transcriptions",
    {
      method: "POST",
      headers: {
        "Content-Type": "audio/wav",
        "AoE-Speech-Hints": hintHeader(hints),
        "AoE-Speech-Provider": provider,
      },
      body: wav,
    },
    (payload) => (typeof payload?.text === "string" ? { text: payload.text } : null),
  );
}

async function askSpeech<T extends object>(
  url: string,
  init: RequestInit,
  parse: (payload: Payload | null) => T | null,
  invalid: SpeechRefusal = { ok: false, code: null, message: null },
): Promise<({ ok: true } & T) | SpeechRefusal> {
  try {
    const reply = await fetch(url, init);
    const body: unknown = await reply.json().catch((error: Error) => {
      // By name, since Safari's error for a body that is not JSON is no `SyntaxError` object.
      if (error.name === "SyntaxError" || !reply.ok) return null;
      // The deadline passed or the connection broke while the body was read.
      throw error;
    });
    const payload = asPayload(body);
    if (reply.ok) {
      const result = parse(payload);
      return result ? { ok: true, ...result } : invalid;
    }
    // A 4xx is a refusal, whatever became of its body. A 5xx can come from a proxy after the Daemon did the work.
    const unnamed = reply.status < 500 ? "refused" : null;
    const code = reply.headers.get("aoe-error-code") ?? stringField(payload, "error") ?? unnamed;
    return { ok: false, code, message: stringField(payload, "message") ?? null };
  } catch {
    return { ok: false, code: null, message: null };
  }
}
