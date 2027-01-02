// @vitest-environment jsdom
import { afterEach, assert, beforeEach, describe, expect, it, vi } from "vitest";

import * as api from "./api";
import { reportError } from "./logger";
import { onSettingsChanged } from "./settingsEvents";
import { onTelemetryConsent } from "./telemetryConsentEvents";
import type { CreateSessionRequest, SettingsFieldDescriptor } from "./types";

vi.mock("./logger", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./logger")>()),
  reportError: vi.fn(),
}));

const fetchSpy = vi.fn<typeof fetch>();

it("keeps a lost Stop response uncertain", async () => {
  fetchSpy.mockRejectedValueOnce(new TypeError("offline"));
  expect(await api.stopSessionWithReceipt("s1")).toBeNull();
});

beforeEach(() => {
  fetchSpy.mockReset();
  vi.mocked(reportError).mockClear();
  vi.stubGlobal("fetch", fetchSpy);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
const cursor = { epoch: "boot", revision: 9007199254740993n };
const runtimeJson = (body: unknown) =>
  new Response(JSON.stringify(body), {
    headers: {
      "content-type": "application/json",
      "aoe-runtime-epoch": cursor.epoch,
      "aoe-runtime-revision": cursor.revision.toString(),
    },
  });
const empty = (status = 200) => new Response("", { status });
const offline = () => fetchSpy.mockRejectedValueOnce(new Error("offline"));

function lastCall() {
  const [url, init] = fetchSpy.mock.calls.at(-1)!;
  return { url: String(url), init };
}

const bodyOf = (init: RequestInit | undefined) => JSON.parse(init!.body as string);

/** `["METHOD /url", call, expectations]`; a missing `body` asserts none was sent. */
type RequestCase = [string, () => Promise<unknown>, { body?: unknown; respond?: Response; result?: unknown }?];

const session = { id: "s1" };
const sessions = { sessions: [session], workspace_ordering: ["/repo::main"] };
const plugins = { plugins: [], load_errors: [] };
const hit = { session_id: "s1", seq: 3, kind: "agent", snippet: "hit", match_count: 2 };
const switched = { session_id: "s-1", agent: "codex", before_seq: 41, switch_seq: 42, status: "ok" };
const skill = {
  directory: "review",
  name: "review",
  description: "",
  provenance: { kind: "aoe-managed" },
  content: "",
};
const preview = { kind: "consent_required", dismissed: false, consent: { id: "p" } };

describe("project container override serialization", () => {
  it.each([true, false, undefined])("serializes %s without turning inherit into false", async (override) => {
    fetchSpy.mockResolvedValueOnce(json({}));
    await api.createProject({
      path: "/repo",
      scope: "profile",
      profile: "served",
      overrides: { sandbox_enabled: override },
    });
    const { init } = lastCall();
    const body = bodyOf(init);
    expect(body).toMatchObject({ path: "/repo", scope: "profile", profile: "served" });
    expect(body.overrides).toEqual(override === undefined ? {} : { sandbox_enabled: override });
  });
});

it.each<[number, string, string | undefined, string | undefined]>([
  [408, "proxy timeout", undefined, undefined],
  [502, "proxy timeout", undefined, undefined],
  [504, JSON.stringify({ error: "Gateway Timeout" }), undefined, undefined],
  [503, "{", "outcome_unconfirmed", undefined],
  [
    504,
    JSON.stringify({ error: "gateway_timeout", message: "Upstream connection closed" }),
    "gateway_timeout",
    "Upstream connection closed",
  ],
])("keeps an untyped Recreate HTTP %s outcome unknown without retrying", async (status, body, code, message) => {
  const headers = new Headers();
  if (code) headers.set("AoE-Error-Code", code);
  fetchSpy.mockResolvedValueOnce(new Response(body, { status, headers }));
  const warning = "The Recreate outcome is unknown. It may still be running. Inspect the Session before retrying.";
  expect(await api.recreateSessionContainer("s1")).toEqual({
    ok: false,
    message: message ? `${warning} ${message}` : warning,
  });
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

it("accepts Recreate headers without waiting for a stalled success body", async () => {
  const reply = new Response(new ReadableStream(), { status: 200 });
  const json = vi.spyOn(reply, "json");
  fetchSpy.mockResolvedValueOnce(reply);
  await expect(api.recreateSessionContainer("s1")).resolves.toEqual({ ok: true });
  expect(json).not.toHaveBeenCalled();
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

it.each<[number, string, boolean]>([
  [500, "start_failed", true],
  [500, "start_failed", false],
  [502, "before_start_hook_failed", false],
])("retains a daemon Recreate failure (HTTP %s, %s, header: %s)", async (status, code, withHeader) => {
  const headers = new Headers({ "Content-Type": "application/json" });
  if (withHeader) headers.set("AoE-Error-Code", code);
  fetchSpy.mockResolvedValueOnce(
    new Response(JSON.stringify({ error: code, message: "launch refused" }), {
      status,
      headers,
    }),
  );
  await expect(api.recreateSessionContainer("s1")).resolves.toEqual({ ok: false, message: "launch refused" });
});

describe.each([
  ["Switch Agent", () => api.switchAcpAgent("s-1", "codex"), { ok: false }],
  [
    "Switch to Terminal",
    () => api.acpDisable("s-1"),
    { ok: false, code: "before_start_hook_failed", message: "launch refused" },
  ],
] as const)("%s launch failures", (_name, send, refused) => {
  it.each([502, 503, 504])("does not wait for an untyped gateway body (HTTP %s)", async (status) => {
    const reply = new Response("<h1>Gateway error</h1>", { status, headers: { "Content-Type": "text/html" } });
    fetchSpy.mockResolvedValueOnce(reply);
    expect(await send()).toEqual({ ok: false, outcomeUnknown: true });
    expect(reply.bodyUsed).toBe(false);
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it.each([undefined, "before_start_hook_failed"])("keeps a known HTTP 502 refusal (header %s)", async (code) => {
    fetchSpy.mockResolvedValueOnce(
      code
        ? new Response("launch refused", { status: 502, headers: { "AoE-Error-Code": code } })
        : json({ error: "before_start_hook_failed", message: "launch refused" }, 502),
    );
    expect(await send()).toEqual(refused);
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it("does not treat an unrecognized code as proof of a refusal", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response("", { status: 503, headers: { "AoE-Error-Code": "outcome_unconfirmed" } }),
    );
    expect(await send()).toEqual({ ok: false, outcomeUnknown: true });
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });
});

it.each(["handoff_pending", "context_unconfirmed"])("keeps a typed Terminal refusal (%s)", async (code) => {
  fetchSpy.mockResolvedValueOnce(new Response("retry shortly", { status: 503, headers: { "AoE-Error-Code": code } }));
  expect(await api.acpDisable("s-1")).toEqual({ ok: false, code, message: "retry shortly" });
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

const requestCases: RequestCase[] = [
  [
    "GET /api/sessions?state=untrashed",
    () => api.fetchSessions(),
    { respond: runtimeJson(sessions), result: { ...sessions, cursor } },
  ],
  [
    "GET /api/sessions/search?q=foo%20bar",
    () => api.searchConversations("foo bar"),
    { respond: json({ results: [hit] }), result: [hit] },
  ],
  [
    "GET /api/recent-projects",
    () => api.fetchRecentProjects(),
    { respond: json({ projects: [] }), result: { projects: [] } },
  ],
  [
    "PUT /api/workspace-ordering",
    () => api.updateWorkspaceOrdering({ repositories: ["/r"] }),
    { body: { repositories: ["/r"] }, respond: runtimeJson({}), result: { receipt: cursor } },
  ],
  [
    "PATCH /api/sidebar-view",
    () => api.updateSidebarView({ sort: "name" }),
    {
      body: { sort: "name", client: "web" },
      respond: runtimeJson({ group_by: "project", sort: "name" }),
      result: { receipt: cursor },
    },
  ],
  [
    "POST /api/groups",
    () => api.createGroup("default", "work/api", ["s1"]),
    {
      body: { profile: "default", path: "work/api", sessions: ["s1"] },
      respond: json({ ok: true }),
      result: { ok: true },
    },
  ],
  ["POST /api/sessions/s1/terminal?index=0", () => api.ensureTerminal("s1"), { result: { ok: true } }],
  ["POST /api/sessions/s1/container-terminal?index=2", () => api.ensureTerminal("s1", 2, true)],
  ["DELETE /api/sessions/s1/terminal?index=2", () => api.killTerminal("s1", 2), { result: true }],
  [
    "GET /api/sessions/s1/diff/files",
    () => api.getSessionDiffFiles("s1"),
    { respond: json({ files: [] }), result: { files: [] } },
  ],
  ["GET /api/sessions/s1/diff/file?path=src%2Fa+b.ts", () => api.getSessionFileContents("s1", "src/a b.ts")],
  ["GET /api/sessions/s1/diff/file?path=a.ts&repo=myrepo", () => api.getSessionFileContents("s1", "a.ts", "myrepo")],
  ["GET /api/sessions/s1/file?path=a+b.ts", () => api.getSessionFile("s1", "a b.ts")],
  [
    "GET /api/sessions/s1/file?path=a+b.ts&version_only=true",
    () => api.getSessionFile("s1", "a b.ts", { versionOnly: true }),
  ],
  [
    "PUT /api/sessions/s1/file",
    () => api.saveSessionFile("s1", "a.ts", "v1", "updated"),
    {
      body: { path: "a.ts", version: "v1", content: "updated" },
      respond: new Response(null, { status: 204 }),
      result: { ok: true, status: 204, error: undefined },
    },
  ],
  ["GET /api/settings", () => api.fetchSettings()],
  ["GET /api/settings?profile=my%20profile", () => api.fetchSettings("my profile")],
  ["GET /api/settings?layer=machine", () => api.fetchMachineSettings()],
  ["PATCH /api/settings", () => api.updateSettings({ a: 1 }), { body: { a: 1 }, result: "committed" }],
  [
    "PATCH /api/settings?profile=my%20p",
    () => api.updateSettings({ a: 1 }, "my p"),
    { body: { a: 1 }, result: "committed" },
  ],
  [
    "PATCH /api/settings?layer=machine",
    () => api.updateMachineSettings({ a: 1 }),
    { body: { a: 1 }, result: "committed" },
  ],
  ["PATCH /api/theme", () => api.updateTheme({ name: "dracula" }), { body: { name: "dracula" }, result: "committed" }],
  ["GET /api/app-state/web-ui-state", () => api.getWebUiState(), { respond: json({ k: "v" }), result: { k: "v" } }],
  [
    "PATCH /api/app-state/web-ui-state",
    () => api.patchWebUiState({ keep: "1", drop: null }),
    { body: { keep: "1", drop: null }, result: true },
  ],
  [
    "GET /api/tips",
    () => api.fetchTips(),
    { respond: json({ enabled: true, tips: [] }), result: { enabled: true, tips: [] } },
  ],
  ["POST /api/app-state/tip-seen", () => api.markTipSeen("pin"), { body: { id: "pin" }, result: true }],
  ["POST /api/tips/show", () => api.setShowTips(false), { body: { enabled: false }, result: true }],
  [
    "GET /api/sandbox/volume-ignores-preview?path=%2Frepo%2Fa+b",
    () => api.fetchVolumeIgnoresPreview("/repo/a b"),
    { respond: json({ acknowledged: false, globs: [] }), result: { acknowledged: false, globs: [] } },
  ],
  [
    "GET /api/sandbox/volume-ignores-preview?path=%2Frepo&profile=work",
    () => api.fetchVolumeIgnoresPreview("/repo", "work"),
  ],
  [
    "POST /api/app-state/volume-ignores-globs-acknowledged",
    () => api.markVolumeIgnoresGlobsAcknowledged(),
    { result: true },
  ],
  ["POST /api/profiles", () => api.createProfile("work"), { body: { name: "work" }, result: { ok: true } }],
  ["DELETE /api/profiles/my%20work", () => api.deleteProfile("my work"), { result: true }],
  [
    "PATCH /api/profiles/old/rename",
    () => api.renameProfile("old", "new"),
    { body: { new_name: "new" }, result: { ok: true } },
  ],
  ["PATCH /api/default-profile", () => api.setDefaultProfile("work"), { body: { name: "work" }, result: true }],
  [
    "GET /api/profiles/my%20work/settings",
    () => api.getProfileSettings("my work"),
    { respond: json({ description: "x" }), result: { description: "x" } },
  ],
  [
    "GET /api/themes",
    () => api.fetchThemes(),
    { respond: json([{ name: "empire", label: "empire" }]), result: [{ name: "empire", label: "empire" }] },
  ],
  ["GET /api/themes/My%20Theme", () => api.fetchResolvedTheme("My Theme")],
  ["GET /api/theme/current", () => api.fetchCurrentTheme()],
  [
    "GET /api/about",
    () => api.fetchAbout(),
    { respond: json({ build_flavor: "debug" }), result: { build_flavor: "debug" } },
  ],
  [
    "GET /api/telemetry/status",
    () => api.fetchTelemetryStatus(),
    { respond: json({ enabled: true }), result: { enabled: true } },
  ],
  [
    "POST /api/telemetry/consent",
    () => api.setTelemetryConsent(true),
    { body: { enabled: true }, respond: json({ enabled: true }), result: { enabled: true } },
  ],
  ["GET /api/system/update-status", () => api.fetchUpdateStatus()],
  [
    "POST /api/app-state/dismiss-update",
    () => api.dismissUpdate("1.2.3"),
    { body: { version: "1.2.3" }, result: true },
  ],
  ["GET /api/git/branches?path=%2Frepo", () => api.fetchBranches("/repo")],
  ["GET /api/git/branches?path=%2Frepo&include_remote=true", () => api.fetchBranches("/repo", true)],
  ["GET /api/git/worktrees?path=%2Frepo", () => api.fetchWorktrees("/repo")],
  [
    "GET /api/git/is-repo?path=%2Fr",
    () => api.fetchIsGitRepo("/r"),
    { respond: json({ is_git_repo: false }), result: false },
  ],
  ["GET /api/sessions/weird%2Fid/acp/context-primer?before_seq=42", () => api.fetchContextPrimer("weird/id", 42)],
  [
    "GET /api/acp/agents",
    () => api.fetchAcpAgents(),
    { respond: json([{ name: "codex" }]), result: [{ name: "codex" }] },
  ],
  [
    "GET /api/acp/option-catalog",
    () => api.fetchAcpOptionCatalog(),
    { respond: json({ version: 2, agents: {} }), result: { version: 2, agents: {} } },
  ],
  [
    "POST /api/sessions/weird%2Fid/acp/switch-agent",
    () => api.switchAcpAgent("weird/id", "codex"),
    { body: { target: "codex" }, respond: json(switched), result: { ok: true, data: switched } },
  ],
  [
    "POST /api/sessions/s-1/acp/switch-agent",
    () => api.switchAcpAgent("s-1", "codex", "opus-4.7"),
    { body: { target: "codex", model: "opus-4.7" } },
  ],
  [
    "POST /api/sessions/s-1/acp/switch-agent",
    () => api.switchAcpAgent("s-1", "claude", null, "manual"),
    { body: { target: "claude", reason: "manual" } },
  ],
  [
    "POST /api/sessions/s-1/acp/enable",
    () => api.acpEnable("s-1"),
    { respond: json({ view: "structured" }), result: { view: "structured" } },
  ],
  ["POST /api/sessions/a%2Fb/acp/disable", () => api.acpDisable("a/b")],
  [
    "POST /api/sessions/s-1/acp/disable",
    () => api.acpDisable("s-1", "fresh", { context: "starts_fresh", reason: "no_conversation_yet" }),
    { body: { conversation: "fresh", expected: { context: "starts_fresh", reason: "no_conversation_yet" } } },
  ],
  [
    "GET /api/sessions/a%2Fb/acp/terminal-check",
    () => api.acpTerminalCheck("a/b"),
    {
      respond: json({ context: "continues", reason: null, agent: "claude", container: null }),
      result: { ok: true, data: { context: "continues", reason: null, agent: "claude", container: null } },
    },
  ],
  [
    "POST /api/sessions/s1/queue",
    () =>
      api.enqueueServerPrompt("s1", {
        id: "q1",
        text: "hi",
        attachments: [{ kind: "image", mimeType: "image/png", name: "a.png", dataB64: "AA" }],
      }),
    {
      body: {
        id: "q1",
        text: "hi",
        attachments: [{ kind: "image", mime_type: "image/png", data: "AA", name: "a.png" }],
      },
      respond: json({ id: "q1", seq: 3 }),
      result: { id: "q1", seq: 3 },
    },
  ],
  [
    "GET /api/sessions/s1/queue",
    () => api.listServerQueue("s1"),
    { respond: json([{ id: "a" }]), result: [{ id: "a" }] },
  ],
  [
    "PATCH /api/sessions/s1/queue/q1",
    () => api.editServerQueuedPrompt("s1", "q1", "edited"),
    { body: { text: "edited" }, respond: new Response(null, { status: 204 }), result: "saved" },
  ],
  [
    "DELETE /api/sessions/a%2Fb/queue/c%20d",
    () => api.removeServerQueuedPrompt("a/b", "c d"),
    { respond: new Response(null, { status: 204 }), result: "removed" },
  ],
  [
    "DELETE /api/sessions/s1/queue/q1?removal=t%2F1",
    () => api.removeServerQueuedPrompt("s1", "q1", "t/1"),
    { respond: new Response(null, { status: 204 }), result: "removed" },
  ],
  [
    "POST /api/sessions/s1/queue/q1/keep",
    () => api.keepServerQueuedPrompt("s1", "q1", ["t1"]),
    {
      body: { removals: ["t1"] },
      respond: json({ queued: true, cleared: false }),
      result: { queued: true, cleared: false },
    },
  ],
  ["GET /api/devices", () => api.fetchDevices()],
  ["DELETE /api/login/sessions/sess%2F1", () => api.revokeDevice("sess/1"), { result: true }],
  ["POST /api/login/logout-all", () => api.signOutAllDevices(), { result: true }],
  [
    `GET /api/login/status?origin=${encodeURIComponent(window.location.origin)}`,
    () => api.loginStatus(),
    { respond: json({ required: true }), result: { required: true } },
  ],
  [
    "GET /api/passkeys",
    () => api.fetchPasskeys(),
    { respond: json([{ credential_id: "c1" }]), result: [{ credential_id: "c1" }] },
  ],
  ["DELETE /api/passkeys/a%2Fb", () => api.removePasskey("a/b"), { result: true }],
  ["GET /api/login/status", () => api.verifyToken(), { result: true }],
  ["GET /api/agents", () => api.fetchAgents(), { respond: json([{ id: "claude" }]), result: [{ id: "claude" }] }],
  ["GET /api/profiles", () => api.fetchProfiles()],
  ["GET /api/filesystem/home", () => api.getHomePath(), { respond: json({ path: "/home/u" }), result: "/home/u" }],
  [
    "GET /api/filesystem/browse?path=%2Frepo",
    () => api.browseFilesystem("/repo"),
    { respond: json({ entries: [], has_more: true }), result: { entries: [], has_more: true, ok: true } },
  ],
  [
    "GET /api/filesystem/browse?path=%2Frepo&limit=50&filter=src&show_hidden=true",
    () => api.browseFilesystem("/repo", 50, "src", true),
  ],
  ["GET /api/groups", () => api.fetchGroups()],
  ["GET /api/projects?profile=default", () => api.fetchProjects({ profile: "default" })],
  ["GET /api/projects?scope=global", () => api.fetchProjects({ scope: "global" })],
  ["GET /api/projects?scope=profile&profile=served", () => api.fetchProjects({ scope: "profile", profile: "served" })],
  [
    "GET /api/importable-sessions?agent=pi&profile=work",
    () => api.listImportableSessions("pi", "work"),
    {
      respond: json({ sessions: [{ session_id: "s" }], truncated: true }),
      result: { ok: true, sessions: [{ session_id: "s" }], truncated: true },
    },
  ],
  [
    "GET /api/docker/status",
    () => api.fetchDockerStatus(),
    { respond: json({ available: true, runtime: "docker" }), result: { available: true, runtime: "docker" } },
  ],
  [
    "POST /api/projects",
    () => api.createProject({ path: "/p", name: "p", scope: "global", profile: "default" }),
    {
      body: { path: "/p", name: "p", scope: "global", profile: "default" },
      respond: json({ name: "p" }),
      result: { ok: true, project: { name: "p" } },
    },
  ],
  [
    "DELETE /api/projects/my%20proj?scope=profile&profile=default",
    () => api.deleteProject("my proj", { scope: "profile", profile: "default" }),
    { result: { ok: true } },
  ],
  [
    "PATCH /api/projects/p?scope=global",
    () => api.updateProject("p", { scope: "global" }, { default_base_branch: "develop" }),
    {
      body: { default_base_branch: "develop" },
      respond: json({ name: "p" }),
      result: { ok: true, project: { name: "p" } },
    },
  ],
  [
    "PATCH /api/projects/p?scope=global",
    () => api.updateProject("p", { scope: "global" }, { default_base_branch: null }),
    { body: { default_base_branch: null }, respond: json({}) },
  ],
  [
    "PATCH /api/projects/p?scope=global",
    () =>
      api.updateProject(
        "p",
        { scope: "global" },
        {
          default_base_branch: "develop",
          overrides: { worktree_enabled: true, smart_rename: null, sandbox_enabled: false },
        },
      ),
    {
      body: {
        default_base_branch: "develop",
        overrides: { worktree_enabled: true, smart_rename: null, sandbox_enabled: false },
      },
      respond: json({}),
    },
  ],
  [
    "POST /api/projects",
    () => api.createProject({ path: "/p", scope: "global", profile: "default", overrides: { worktree_enabled: true } }),
    {
      body: { path: "/p", scope: "global", profile: "default", overrides: { worktree_enabled: true } },
      respond: json({}),
    },
  ],
  [
    "PATCH /api/projects/a%20b?scope=profile&profile=served",
    () =>
      api.updateProject(
        "a b",
        { scope: "profile", profile: "served" },
        { pinned: true, overrides: { sandbox_enabled: null } },
      ),
    {
      body: { pinned: true, overrides: { sandbox_enabled: null } },
      respond: json({ pinned: true }),
      result: { ok: true, project: { pinned: true } },
    },
  ],
  [
    "POST /api/sessions",
    () =>
      api.createSession({
        path: "/repo",
        tool: "claude",
        trust_hooks: true,
        trust_review: { project_path: "/repo", base_hooks_hash: "base", hooks_hash: "repo", mcp_hash: null },
      } as CreateSessionRequest),
    {
      body: {
        path: "/repo",
        tool: "claude",
        trust_hooks: true,
        trust_review: { project_path: "/repo", base_hooks_hash: "base", hooks_hash: "repo", mcp_hash: null },
      },
      respond: json(session, 201),
      result: { ok: true, session },
    },
  ],
  [
    "PATCH /api/sessions/s1",
    () => api.renameSession("s1", "T"),
    {
      body: { title: "T" },
      respond: runtimeJson({ ...session, outcome: { warnings: [] } }),
      result: { ok: true, session, cursor },
    },
  ],
  [
    "POST /api/sessions/s1/smart-rename",
    () => api.smartRenameSession("s1"),
    { respond: empty(202), result: { ok: true } },
  ],
  ["POST /api/sessions/s1/summarize", () => api.summarizeSession("s1"), { respond: empty(202), result: { ok: true } }],
  [
    "PATCH /api/sessions/s1/worktree-name",
    () => api.setWorktreeName("s1", "feature", true),
    {
      body: { name: "feature", rename_branch: true },
      respond: runtimeJson({ ...session, outcome: { warnings: [] } }),
      result: { ok: true, session, cursor },
    },
  ],
  [
    "PATCH /api/sessions/a%2Fb/group",
    () => api.updateSessionGroup("a/b", ""),
    { body: { group: "" }, respond: runtimeJson(session), result: { session, cursor } },
  ],
  [
    "PATCH /api/sessions/a%2Fb/mcp-access",
    () => api.saveSessionMcpAccess("a/b", "profile"),
    { body: { mcp_access: "profile" }, respond: runtimeJson(session), result: { mutation: { session, cursor } } },
  ],
  [
    "POST /api/sessions/a%2Fb/access-request",
    () => api.answerAccessRequest("a/b", { request_id: 3, accept: true, level: "tree" }),
    {
      body: { request_id: 3, accept: true, level: "tree" },
      respond: runtimeJson(session),
      result: { ok: true, mutation: { session, cursor } },
    },
  ],
  [
    "POST /api/sessions/s1/access-request",
    () => api.answerAccessRequest("s1", { request_id: 3, accept: false }),
    {
      body: { request_id: 3, accept: false },
      respond: json({ error: "request_changed", message: "Review the new one." }, 409),
      result: { ok: false, code: "request_changed", message: "Review the new one." },
    },
  ],
  [
    "POST /api/sessions/s1/access-request",
    () => api.answerAccessRequest("s1", { request_id: 3, accept: false }),
    {
      body: { request_id: 3, accept: false },
      respond: json({ error: "not_found", message: "That session has no pending request." }, 404),
      result: { ok: false, code: "not_found", message: "That session has no pending request." },
    },
  ],
  [
    "POST /api/sessions/a%2Fb/plugin-prompts/42",
    () => api.answerPluginPrompt("a/b", 42, false),
    {
      body: { accept: false },
      respond: runtimeJson(session),
      result: { outcome: "answered", mutation: { session, cursor } },
    },
  ],
  [
    "POST /api/sessions/s1/plugin-prompts/42",
    () => api.answerPluginPrompt("s1", 42, true),
    { body: { accept: true }, respond: empty(404), result: { outcome: "gone" } },
  ],
  [
    "POST /api/sessions/s1/plugin-prompts/43",
    () => api.answerPluginPrompt("s1", 43, true),
    {
      body: { accept: true },
      respond: new Response("{}", { status: 403, headers: { "AoE-Error-Code": "elevation_required" } }),
      result: { outcome: "elevation" },
    },
  ],
  [
    "POST /api/sessions/s1/plugin-prompts/44",
    () => api.answerPluginPrompt("s1", 44, false),
    { body: { accept: false }, respond: empty(502), result: { outcome: "unconfirmed" } },
  ],
  [
    "POST /api/sessions/s1/plugin-prompts/45",
    () => api.answerPluginPrompt("s1", 45, false),
    { body: { accept: false }, respond: empty(409), result: { outcome: "refused" } },
  ],
  [
    "DELETE /api/sessions/a%2Fb/mcp-links/c%2Fd",
    () => api.removeSessionLink("a/b", "c/d"),
    { body: undefined, respond: runtimeJson(session), result: { session, cursor } },
  ],
  [
    "PATCH /api/sessions/s1/diff-base",
    () => api.setSessionDiffBase("s1", "develop"),
    { body: { base_branch: "develop" }, respond: json(session), result: session },
  ],
  [
    "PATCH /api/sessions/s1/diff-base",
    () => api.setSessionDiffBase("s1", "main", "r"),
    { body: { base_branch: "main", repo: "r" } },
  ],
  [
    "PATCH /api/sessions/s1/pin",
    () => api.setSessionPin("s1", false),
    { body: { pinned: false }, respond: json(session), result: session },
  ],
  [
    "PATCH /api/sessions/s1/archive",
    () => api.setSessionArchive("s1", true),
    { body: { archived: true, kill_pane: true } },
  ],
  [
    "POST /api/sessions/s1/trash",
    () => api.trashSession("s1"),
    { body: { kill_pane: true }, respond: json(session), result: session },
  ],
  // A hostile id stays inside its path segment.
  [
    "POST /api/sessions/..%2Fplugins%2Fx%2Funinstall%23/trash",
    () => api.trashSession("../plugins/x/uninstall#"),
    { body: { kill_pane: true } },
  ],
  [
    "POST /api/sessions/s1/restore",
    () => api.restoreSession("s1"),
    { respond: runtimeJson(session), result: { session, cursor } },
  ],
  ["POST /api/sessions/s1/stop", () => api.stopSession("s1"), { respond: json(session), result: session }],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    { respond: runtimeJson(session), result: { session, mutation: { session, cursor } } },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    { respond: json(session), result: { session, mutation: null } },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    { respond: runtimeJson({ id: "another-session" }), result: null },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    {
      respond: new Response("unrelated body", { status: 409, headers: { "AoE-Error-Code": "lifecycle_locked" } }),
      result: { refused: true },
    },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    { respond: json({ error: "lifecycle_locked" }, 409), result: null },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    {
      respond: new Response("lifecycle_locked", { status: 500, headers: { "AoE-Error-Code": "lifecycle_locked" } }),
      result: null,
    },
  ],
  [
    "POST /api/sessions/s1/stop",
    () => api.stopSessionWithReceipt("s1"),
    { respond: new Response("invalid JSON", { status: 200 }), result: null },
  ],
  [
    "POST /api/sessions/s1/start",
    () => api.startSession("s1"),
    { respond: json(session), result: { ok: true, session } },
  ],
  ["PATCH /api/sessions/s1/snooze", () => api.setSessionSnooze("s1", 60), { body: { minutes: 60 } }],
  ["PATCH /api/sessions/s1/ignored", () => api.setSessionIgnored("s1", true), { body: { ignored: true } }],
  ["POST /api/sessions/s1/reclaim-ownership", () => api.reclaimSessionOwnership("s1"), { body: { reclaim: true } }],
  ["PATCH /api/sessions/s1/unread", () => api.setSessionUnread("s1", true), { body: { unread: true } }],
  [
    "POST /api/sessions/s1/projects",
    () => api.attachSessionProject("s1", "/r", { epoch: "boot" }),
    {
      body: { project: "/r", attach_existing_branch: false },
      respond: runtimeJson({
        ...session,
        outcome: {
          worker: { status: "restart_failed", message: "boom" },
          attached: { name: "r", worktree_path: "/w/r", branch: "b", branch_created: false, moved_to: "/w" },
          warnings: ["w"],
        },
      }),
      result: {
        ok: true,
        session,
        cursor,
        worker: "restart_failed",
        message: "boom",
        name: "r",
        branch: "b",
        branchCreated: false,
        movedTo: "/w",
        warnings: ["w"],
      },
    },
  ],
  ["GET /api/mcp/servers", () => api.fetchMcpServers()],
  ["GET /api/mcp/servers?agent=my%20agent", () => api.fetchMcpServers("my agent")],
  ["GET /api/mcp/servers?refresh=true", () => api.fetchMcpServers(undefined, true)],
  ["GET /api/mcp/servers?refresh=true&only=docs%2F1", () => api.fetchMcpServers(undefined, "docs/1")],
  [
    "POST /api/mcp/servers/a%2Fb/resolve",
    () => api.resolveMcpConflict("a/b", "claude", "/s", "aoe", "fp"),
    { body: { agent: "claude", store: "/s", winner: "aoe", fingerprint: "fp" }, result: "applied" },
  ],
  [
    "POST /api/mcp/servers/fs/keep",
    () => api.keepMcpServer("fs", "claude", "/s"),
    { body: { agent: "claude", store: "/s" }, result: "applied" },
  ],
  [
    "POST /api/mcp/servers/fs/drop",
    () => api.dropMcpServer("fs", "claude", "/s"),
    { body: { agent: "claude", store: "/s" }, result: "applied" },
  ],
  [
    "POST /api/mcp/servers",
    () => api.createMcpServer("fs", { transport: "stdio", command: "c", args: [], env: [{ name: "T", value: "v" }] }),
    {
      body: { name: "fs", transport: "stdio", command: "c", args: [], env: [{ name: "T", value: "v" }] },
      respond: json({}, 201),
      result: { ok: true, status: 201 },
    },
  ],
  [
    "PUT /api/mcp/servers/a%2Fb",
    () => api.updateMcpServer("a/b", { transport: "http", url: "https://e", headers: [{ name: "Authorization" }] }),
    {
      body: { transport: "http", url: "https://e", headers: [{ name: "Authorization" }] },
      respond: json({}),
      result: { ok: true, status: 200 },
    },
  ],
  ["DELETE /api/mcp/servers/fs", () => api.deleteMcpServer("fs"), { result: { ok: true, status: 200 } }],
  [
    "GET /api/skills",
    () => api.fetchSkills(),
    { respond: json({ skills: [], roots: [] }), result: { skills: [], roots: [] } },
  ],
  [
    "GET /api/skills/claude%20user/review%2Fa",
    () => api.fetchSkill("claude user", "review/a"),
    { respond: json(skill), result: skill },
  ],
  [
    "POST /api/skills",
    () => api.createSkill("mine", "Mine"),
    {
      body: { directory: "mine", description: "Mine" },
      respond: json({ directory: "mine" }, 201),
      result: { ok: true, directory: "mine", status: 201 },
    },
  ],
  [
    "PUT /api/skills/mine",
    () => api.updateSkill("mine", "c"),
    { body: { content: "c" }, respond: json({}), result: { ok: true, status: 200 } },
  ],
  [
    "POST /api/skills/claude-user/review/adopt",
    () => api.adoptSkill("claude-user", "review", "adopted"),
    { body: { destination: "adopted" } },
  ],
  ["DELETE /api/skills/mine", () => api.deleteSkill("mine"), { result: { ok: true, status: 200 } }],
  [
    "POST /api/skills/sync",
    () => api.syncSkills(),
    { body: {}, respond: json({ outcomes: [] }), result: { ok: true, outcomes: [], status: 200 } },
  ],
  [
    "POST /api/skills/sync",
    () => api.syncSkills({ roots: ["r"], replace: ["x"], directories: ["d"] }),
    { body: { roots: ["r"], replace: ["x"], directories: ["d"] } },
  ],
  ["GET /api/plugins", () => api.fetchPlugins(), { respond: json(plugins), result: plugins }],
  ["GET /api/plugins/commands", () => api.fetchPluginCommands()],
  ["GET /api/plugins/ui-state", () => api.fetchPluginUiState()],
  [
    "GET /api/plugins/p/panes/q?session_id=s1",
    () => api.fetchPluginPane("p", "q", "s1"),
    { respond: json({ blocks: [] }), result: { blocks: [] } },
  ],
  [
    "POST /api/plugins/commands/plugin.a.b/invoke",
    () => api.invokePluginCommand("plugin.a.b", "s1"),
    { body: { session_id: "s1" }, respond: empty(202), result: true },
  ],
  [
    "POST /api/plugins/p/action",
    () => api.invokePluginAction("p", "m", "s1"),
    {
      body: { method: "m", params: {}, session_id: "s1" },
      respond: json({ baseline_revision: 3 }),
      result: { baselineRevision: 3 },
    },
  ],
  [
    "POST /api/plugins/p/action",
    () => api.invokePluginAction("p", "m"),
    { body: { method: "m", params: {}, session_id: null }, respond: json({}), result: { baselineRevision: null } },
  ],
  [
    "POST /api/plugins/p/provider-calls/picture.get",
    () => api.callPluginWorker("p", "picture.get", { id: 7 }),
    { body: { id: 7 }, respond: json({ data: "AA==" }), result: { ok: true, result: { data: "AA==" } } },
  ],
  [
    "POST /api/plugins/p/provider-calls/picture.get",
    () => api.callPluginWorker("p", "picture.get", {}),
    { body: {}, respond: json(null), result: { ok: true, result: null } },
  ],
  [
    "POST /api/plugins/acme.cron/settings/options/resolve",
    () => api.resolvePluginOptions("acme.cron", "acp_agents", ["x"]),
    {
      body: { source: "acp_agents", depends: ["x"] },
      respond: json({ options: [{ value: "v", label: "l" }] }),
      result: [{ value: "v", label: "l" }],
    },
  ],
  [
    "POST /api/plugins/acme%2Fweird%20id/enabled",
    () => api.setPluginEnabled("acme/weird id", false),
    { body: { enabled: false }, respond: json(plugins), result: { kind: "ok", data: plugins } },
  ],
  [
    "GET /api/plugins/updates",
    () => api.fetchPluginUpdates(),
    { respond: json({ updates: [] }), result: { kind: "ok", updates: [] } },
  ],
  [
    "GET /api/plugins/discover?q=foo",
    () => api.discoverPlugins(" foo "),
    { respond: json({ results: [] }), result: { kind: "ok", results: [] } },
  ],
  ["GET /api/plugins/discover", () => api.discoverPlugins("  ")],
  [
    "GET /api/plugins/details?source=gh%3Aa%2Fb",
    () => api.fetchPluginDetails("gh:a/b"),
    { respond: json({ source: "gh:a/b" }), result: { kind: "ok", detail: { source: "gh:a/b" } } },
  ],
  [
    "GET /api/plugins/acme.plugin/update/preview",
    () => api.previewPluginUpdate("acme.plugin"),
    { respond: json(preview), result: { kind: "ok", preview } },
  ],
  [
    "POST /api/plugins/install/preview",
    () => api.previewPluginInstall("gh:a/b"),
    {
      body: { source: "gh:a/b" },
      respond: json({ fingerprint: "f" }),
      result: { kind: "ok", consent: { fingerprint: "f" } },
    },
  ],
  [
    "POST /api/plugins/acme.plugin/update/apply",
    () => api.applyPluginUpdate("acme.plugin", "fp"),
    {
      body: { expected_fingerprint: "fp" },
      respond: json({ job_id: "job1" }, 202),
      result: { kind: "ok", jobId: "job1" },
    },
  ],
  [
    "POST /api/plugins/install",
    () => api.startPluginInstall("gh:a/b", "fp"),
    {
      body: { source: "gh:a/b", expected_fingerprint: "fp" },
      respond: json({ job_id: "j" }),
      result: { kind: "ok", jobId: "j" },
    },
  ],
  ["POST /api/plugins/p/uninstall", () => api.startPluginUninstall("p"), { body: {}, respond: json({ job_id: "j" }) }],
  [
    "GET /api/plugins/jobs/j%2F1?tail=200",
    () => api.fetchPluginJob("j/1"),
    { respond: json({ job: { id: "j" } }), result: { kind: "ok", job: { job: { id: "j" } } } },
  ],
  [
    "POST /api/plugins/p/update/dismiss",
    () => api.dismissPluginUpdate("p", "fp"),
    { body: { fingerprint: "fp" }, result: { kind: "ok" } },
  ],
  ["POST /api/sandbox/image-pull", () => api.pullSandboxImage(), { result: { ok: true } }],
  // The accepted reply names the image the Daemon pulled, which may be a default changed since the click.
  [
    "POST /api/sandbox/image-pull",
    () => api.pullSandboxImage(),
    { respond: json({ image: "sb:2", pull: { state: "running" } }, 202), result: { ok: true, image: "sb:2" } },
  ],
  // A refusal carries the Daemon's reason for the banner to show.
  [
    "POST /api/sandbox/image-pull",
    () => api.pullSandboxImage(),
    { respond: json({ message: "pulls are off" }, 403), result: { ok: false, message: "pulls are off" } },
  ],
  // The cancel's reply carries the pull's new state, so the banner shows the outcome without waiting for a poll.
  [
    "POST /api/sandbox/image-pull/cancel",
    () => api.cancelSandboxImagePull("sb:1"),
    {
      body: { image: "sb:1" },
      respond: json({ image: "sb:1", pull: { state: "cancelled" } }),
      result: { ok: true, pull: { state: "cancelled" } },
    },
  ],
  [
    // A reply about another image says nothing about this one's pull.
    "POST /api/sandbox/image-pull/cancel",
    () => api.cancelSandboxImagePull("sb:1"),
    { body: { image: "sb:1" }, respond: json({ image: "sb:2", pull: { state: "cancelled" } }), result: { ok: true } },
  ],
  [
    "POST /api/sandbox/image-pull/cancel",
    () => api.cancelSandboxImagePull("sb:1"),
    {
      body: { image: "sb:1" },
      respond: json({ message: "pulls are off" }, 403),
      result: { ok: false, message: "pulls are off" },
    },
  ],
  [
    "POST /api/sandbox/image-dismiss",
    () => api.dismissSandboxImage("sha256:new"),
    { body: { digest: "sha256:new" }, result: true },
  ],
];

describe("request shapes", () => {
  it.each(requestCases)("%s", async (route, call, { body, respond, result } = {}) => {
    fetchSpy.mockResolvedValueOnce(respond ?? empty());
    const out = await call();
    const last = lastCall();
    expect(`${last.init?.method ?? "GET"} ${last.url}`).toBe(route);
    if (body === undefined) expect(last.init?.body).toBeUndefined();
    else expect(bodyOf(last.init)).toEqual(body);
    if (result !== undefined) expect(out).toEqual(result);
  });
});

describe("saveSessionMcpAccess", () => {
  const rows = (mcpAccess?: string) => runtimeJson({ sessions: [{ id: "s1", mcp_access: mcpAccess }] });

  it.each([
    ["a server error", () => fetchSpy.mockResolvedValueOnce(empty(503))],
    ["a lost response", () => offline()],
  ])("re-reads the session after %s and confirms a committed level", async (_name, fail) => {
    fail();
    fetchSpy.mockResolvedValueOnce(rows("full"));
    const saved = await api.saveSessionMcpAccess("s1", "full");
    expect(saved?.mutation?.session).toMatchObject({ id: "s1", mcp_access: "full" });
    expect(saved?.mutation?.cursor).toBeTruthy();
    expect(fetchSpy).toHaveBeenCalledTimes(2);
    expect(lastCall().url).toBe("/api/sessions?state=untrashed");
  });

  it("reports a failure when the re-read still shows the old level", async () => {
    offline();
    fetchSpy.mockResolvedValueOnce(rows("tree"));
    expect(await api.saveSessionMcpAccess("s1", "full")).toBeNull();
    offline();
    fetchSpy.mockResolvedValueOnce(rows(undefined));
    expect((await api.saveSessionMcpAccess("s1", "inherit"))?.mutation?.session.id).toBe("s1");
  });
});

describe("settings saves", () => {
  const typed = [
    ["updateSettings", () => api.updateSettings({ a: 1 }, "p")],
    ["updateMachineSettings", () => api.updateMachineSettings({ a: 1 })],
    ["updateProfileSettings", () => api.updateProfileSettings("p", { a: 1 })],
  ] as const;

  it.each(typed)("%s tells a rejected, an uncertain and a committed save apart", async (_name, save) => {
    const listener = vi.fn();
    const off = onSettingsChanged(listener);
    const errorBody = (status: number, error: string) =>
      ({ ok: false, status, json: async () => ({ error, message: "" }) }) as unknown as Response;
    try {
      fetchSpy.mockImplementation(async () => errorBody(400, "update_failed"));
      expect(await save()).toBe("rejected");
      expect(listener).not.toHaveBeenCalled();

      for (const failure of [errorBody(500, "load_failed"), errorBody(500, "partially_saved"), empty(502)]) {
        fetchSpy.mockImplementation(async () => failure);
        expect(await save()).toBe("uncertain");
      }
      fetchSpy.mockImplementation(async () => {
        throw new Error("offline");
      });
      expect(await save()).toBe("uncertain");
      expect(listener).toHaveBeenCalledTimes(4);

      fetchSpy.mockImplementation(async () => empty());
      expect(await save()).toBe("committed");
      expect(listener).toHaveBeenCalledTimes(5);
    } finally {
      off();
    }
  });

  it("stamps each settings PATCH with an increasing per-tab sequence and treats a stale write as rejected", async () => {
    const stamp = () => (lastCall().init?.headers as Record<string, string>)["X-Aoe-Write-Stamp"]!;
    fetchSpy.mockImplementation(async () => empty());
    await api.updateSettings({ a: 1 });
    const [tab, first] = stamp().split(/\.(?=\d+$)/);
    await api.updateProfileSettings("p", { a: 1 });
    expect(stamp()).toBe(`${tab}.${Number(first) + 1}`);

    fetchSpy.mockImplementation(
      async () => ({ ok: false, status: 409, json: async () => ({ error: "stale_write" }) }) as unknown as Response,
    );
    expect(await api.updateSettings({ a: 1 })).toBe("rejected");
  });

  it.each([
    ["a saved model", () => json({ agent_key: "claude", model: "opus", pinned: false }), "committed", true],
    ["a pin", () => json({ error: "model_pinned", message: "" }, 409), "pinned", false],
    ["another conflict", () => json({ error: "read_only", message: "" }, 409), "rejected", false],
    ["an unknown Agent", () => json({ error: "unknown_agent", message: "" }, 400), "rejected", false],
    ["a server error", () => json({ error: "internal", message: "" }, 500), "uncertain", true],
    ["no reply", () => Promise.reject(new Error("offline")), "uncertain", true],
  ])("PUTs only the model, and maps %s", async (_name, reply, outcome, announced) => {
    const listener = vi.fn();
    const off = onSettingsChanged(listener);
    try {
      fetchSpy.mockImplementationOnce(async () => reply());
      expect(await api.putAgentModelDefault("work", "claude", "opus")).toBe(outcome);
      const [url, init] = fetchSpy.mock.calls[0];
      expect(url).toBe("/api/profiles/work/acp-defaults/claude/model");
      expect(init?.method).toBe("PUT");
      expect(JSON.parse(String(init?.body))).toEqual({ model: "opus" });
      expect(listener).toHaveBeenCalledTimes(announced ? 1 : 0);
    } finally {
      off();
    }
  });

  it("sends a default model PUT only after the one before it has answered", async () => {
    let answerFirst: (r: Response) => void = () => {};
    fetchSpy
      .mockImplementationOnce(() => new Promise<Response>((r) => (answerFirst = r)))
      .mockResolvedValueOnce(json({}));
    const first = api.putAgentModelDefault("work", "claude", "opus");
    const second = api.putAgentModelDefault("work", "claude", "sonnet");
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalledTimes(1));
    await Promise.resolve();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    answerFirst(json({}));
    expect([await first, await second]).toEqual(["committed", "committed"]);
    expect(fetchSpy.mock.calls.map(([, init]) => JSON.parse(String(init?.body)).model)).toEqual(["opus", "sonnet"]);
  });
});

const failureCases: [string, () => Promise<unknown>, unknown][] = [
  ["fetchSessions", () => api.fetchSessions(), null],
  ["fetchProjects", () => api.fetchProjects({ profile: "work" }), null],
  ["searchConversations", () => api.searchConversations("q"), []],
  [
    "updateWorkspaceOrdering",
    () => api.updateWorkspaceOrdering({ order: [] }),
    { receipt: null, failure: "uncertain" },
  ],
  ["updateSidebarView", () => api.updateSidebarView({ sort: "custom" }), { receipt: null, failure: "uncertain" }],
  ["getSessionFileContents", () => api.getSessionFileContents("s1", "a"), null],
  ["fetchThemes", () => api.fetchThemes(), []],
  ["fetchAcpAgents", () => api.fetchAcpAgents(), []],
  ["fetchAcpOptionCatalog", () => api.fetchAcpOptionCatalog(), { version: 1, agents: {} }],
  ["fetchIsGitRepo", () => api.fetchIsGitRepo("/r"), null],
  ["getHomePath", () => api.getHomePath(), null],
  ["browseFilesystem", () => api.browseFilesystem("/r"), { entries: [], has_more: false, ok: false }],
  ["fetchDockerStatus", () => api.fetchDockerStatus(), { available: false, runtime: null, runtime_name: null }],
  [
    "loginStatus",
    () => api.loginStatus(),
    { required: false, authenticated: true, elevated: true, elevated_until_secs: null },
  ],
  ["verifyToken", () => api.verifyToken(), false],
  ["enqueueServerPrompt", () => api.enqueueServerPrompt("s1", { id: "q", text: "t" }), "unconfirmed"],
  ["listServerQueue", () => api.listServerQueue("s1"), null],
  ["renameSession", () => api.renameSession("s1", "x"), { ok: false }],
  ["smartRenameSession", () => api.smartRenameSession("s1"), { ok: false }],
  ["attachSessionProject", () => api.attachSessionProject("s1", "p", { epoch: "boot" }), { ok: false }],
  ["resolveMcpConflict", () => api.resolveMcpConflict("n", "a", "/s", "aoe", "fp"), "error"],
  ["invokePluginAction", () => api.invokePluginAction("p", "m"), null],
  ["callPluginWorker", () => api.callPluginWorker("p", "picture", {}), { ok: false }],
  ["resolvePluginOptions", () => api.resolvePluginOptions("p", "s", []), []],
  ["fetchSound", () => api.fetchSound("idle"), null],
  ["fetchProfileAgents", () => api.fetchProfileAgents("work"), null],
  ["pullSandboxImage", () => api.pullSandboxImage(), { ok: false }],
  ["dismissSandboxImage", () => api.dismissSandboxImage("sha256:new"), false],
  ["cancelSandboxImagePull", () => api.cancelSandboxImagePull("sb:1"), { ok: false }],
];

describe("failure fallbacks", () => {
  it.each(failureCases)("%s on non-2xx and network failure", async (_name, call, fallback) => {
    fetchSpy.mockResolvedValueOnce(new Response("nope", { status: 500 }));
    expect(await call()).toEqual(fallback);
    offline();
    expect(await call()).toEqual(fallback);
  });
});

/** Answers the next request with a body that never ends, and passes the call's deadline once it is being read. */
async function stallBody<T>(call: () => Promise<T>, init?: ResponseInit) {
  const deadline = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
  let reading = () => {};
  const read = new Promise<void>((resolve) => (reading = resolve));
  fetchSpy.mockImplementationOnce(async (_url, { signal } = {}) => {
    const body = new ReadableStream({
      start: (c) => signal?.addEventListener("abort", () => c.error(signal.reason)),
      pull: () => reading(),
    });
    return new Response(body, init);
  });
  try {
    const answer = call();
    await read;
    deadline.abort();
    return { answer: await answer, deadlineMs: timeout.mock.calls[0]![0] };
  } finally {
    timeout.mockRestore();
  }
}

it("callPluginWorker gives up on a reply whose body stalls, later than any declared call may run", async () => {
  const { answer, deadlineMs } = await stallBody(() => api.callPluginWorker("p", "picture", {}));
  expect(answer).toEqual({ ok: false });
  expect(deadlineMs).toBeGreaterThan(60_000);
});

it("invokePluginAction gives up on a Daemon that never answers", async () => {
  const deadline = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
  fetchSpy.mockImplementationOnce(
    (_url, { signal } = {}) =>
      new Promise((_, reject) => signal?.addEventListener("abort", () => reject(signal.reason))),
  );
  try {
    const call = api.invokePluginAction("p", "m", "s1");
    expect(timeout).toHaveBeenCalledWith(api.WRITE_RECEIPT_DEADLINE_MS);
    deadline.abort();
    expect(await call).toBeNull();
  } finally {
    timeout.mockRestore();
  }
});

describe("queue answers that are not the Daemon's", () => {
  const page = (status: number) =>
    new Response("<!doctype html>", { status, headers: { "Content-Type": "text/html" } });

  it.each([
    ["the Daemon's 404", new Response("queued prompt not found", { status: 404 }), "gone"],
    ["a bare 404", new Response(null, { status: 404 }), "failed"],
    ["a proxy's 404", page(404), "failed"],
    ["a proxy's 409", page(409), "failed"],
    ["a sign-in page", page(200), "failed"],
  ])("an edit answered by %s", async (_, response, answer) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.editServerQueuedPrompt("s1", "q1", "edited")).toBe(answer);
  });

  it.each([404, 409])("an edit gives up on a %s whose body stalls", async (status) => {
    const init = { status, headers: { "Content-Type": "text/plain" } };
    const { answer } = await stallBody(() => api.editServerQueuedPrompt("s1", "q1", "edited"), init);
    expect(answer).toBe("failed");
  });

  it.each([
    ["null", json(null)],
    ["an empty object", json({})],
  ])("an enqueue answered by %s is unconfirmed", async (_, response) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.enqueueServerPrompt("s1", { id: "q1", text: "hi" })).toBe("unconfirmed");
  });
});

describe("removeServerQueuedPrompt", () => {
  it("tells a removal's answers apart, and one that has none", async () => {
    const remove = () => api.removeServerQueuedPrompt("s1", "q1");
    fetchSpy.mockResolvedValueOnce(new Response("queued prompt not found", { status: 404 }));
    expect(await remove()).toBe("gone");
    fetchSpy.mockResolvedValueOnce(
      new Response("not saved", { status: 500, headers: { "AoE-Error-Code": "queue_clear_not_saved" } }),
    );
    expect(await remove()).toBe("failed");
    fetchSpy.mockResolvedValueOnce(new Response("404 page not found", { status: 404 }));
    expect(await remove()).toBe("unanswered");
    fetchSpy.mockResolvedValueOnce(new Response("<!doctype html>", { status: 200 }));
    expect(await remove()).toBe("unanswered");
    fetchSpy.mockRejectedValueOnce(new TypeError("offline"));
    expect(await remove()).toBe("unanswered");
    for (const status of [400, 401, 403, 408, 409, 429, 500, 502, 503, 504]) {
      fetchSpy.mockResolvedValueOnce(new Response("gave up", { status }));
      expect(await remove(), String(status)).toBe("unanswered");
    }
    fetchSpy.mockResolvedValueOnce(
      new Response(null, { status: 409, headers: { "AoE-Error-Code": "queue_removal_withdrawn" } }),
    );
    expect(await remove()).toBe("withdrawn");
  });

  const forbidden = (code: string) => new Response("{}", { status: 403, headers: { "AoE-Error-Code": code } });
  it.each([
    ["the read-only Daemon's 403", forbidden("read_only"), "refused"],
    ["CityHall's 403", forbidden("cityhall_mode"), "refused"],
    ["the host gate's 403", forbidden("access_policy_denied"), "refused"],
    ["the sign-in wall's 401", json({ error: "login_required", message: "Sign in" }, 401), "unanswered"],
    ["the token gate's 401", json({ error: "unauthorized" }, 401), "unanswered"],
    ["a 403 with another code", forbidden("proxy_denied"), "unanswered"],
  ])("takes %s as a lasting refusal only by the Daemon's own mark", async (_, response, answer) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.removeServerQueuedPrompt("s1", "q1")).toBe(answer);
  });

  it("reads keep's answer, and ends the asking only on the Daemon's own refusal", async () => {
    const signal = new AbortController().signal;
    const keep = () => api.keepServerQueuedPrompt("s1", "q1", ["t1"], signal);
    fetchSpy.mockResolvedValueOnce(json({ queued: false, cleared: true }));
    expect(await keep()).toEqual({ queued: false, cleared: true });
    for (const [response, answer] of [
      [new Response(null, { status: 405 }), "no_route"],
      [forbidden("read_only"), "refused"],
      [forbidden("cityhall_mode"), "refused"],
      [forbidden("access_policy_denied"), "refused"],
      [forbidden("proxy_denied"), "failed"],
      [new Response("denied", { status: 403 }), "failed"],
      [new Response("404 page not found", { status: 404 }), "failed"],
      [new Response("<!doctype html>", { status: 405 }), "no_route"],
      [new Response("busy", { status: 503 }), "failed"],
      [new Response("<!doctype html>", { status: 200 }), "failed"],
      [json({}), "failed"],
      [json(null), "failed"],
      [json({ queued: true }), "failed"],
      [json({ queued: false, cleared: "false" }), "failed"],
      [json({ queued: false, cleared: false }, 202), "failed"],
    ] as const) {
      fetchSpy.mockResolvedValueOnce(response);
      expect(await keep()).toBe(answer);
    }
    fetchSpy.mockRejectedValueOnce(new TypeError("offline"));
    expect(await keep()).toBe("failed");
    expect(fetchSpy.mock.lastCall?.[1]?.signal).toBe(signal);
  });
});

describe("queue Clear receipts", () => {
  const refusal = () => new Response(null, { status: 500, headers: { "AoE-Error-Code": "queue_clear_not_saved" } });

  it("keeps the Clear deadline off queue uploads", async () => {
    fetchSpy.mockResolvedValueOnce(json({ id: "q1" }));
    await api.enqueueServerPrompt("s1", {
      id: "q1",
      text: "upload",
      attachments: [{ kind: "image", mimeType: "image/png", dataB64: "AA==" }],
    });
    expect(lastCall().init?.signal).toBeUndefined();
  });

  it("cannot invoke legacy bulk Clear when the backend changes before the write", async () => {
    const rows = ["selected", "hidden"];
    fetchSpy.mockImplementation(async (_url, init) => {
      if (init?.method === "HEAD") return new Response(null, { headers: { "AoE-Queue-Clear-Scope": "ids" } });
      if (init?.method === "DELETE") {
        rows.length = 0;
        return new Response(null, { status: 204 });
      }
      return new Response(null, { status: 405 });
    });
    const result = await api.clearServerQueue("s1", ["selected"]);
    expect(rows).toEqual(["selected", "hidden"]);
    expect(result).toBe("unsupported");
  });

  it("reports an explicit rollback without a transport retry", async () => {
    fetchSpy.mockResolvedValueOnce(refusal());
    expect(await api.clearServerQueue("s1", ["q1"])).toBe("refused");
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["accepted", () => new Response(null, { status: 204 })],
    ["unconfirmed", refusal],
  ])("reports %s after a lost receipt and a retry of the original scope", async (expected, secondResponse) => {
    offline().mockResolvedValueOnce(secondResponse());
    const ids = ["q1"];
    const clear = api.clearServerQueue("s1", ids);
    ids.push("q2");
    expect(await clear).toBe(expected);
    expect(fetchSpy.mock.calls.map(([, init]) => [init?.method, bodyOf(init)])).toEqual([
      ["PATCH", { remove_ids: ["q1"] }],
      ["PATCH", { remove_ids: ["q1"] }],
    ]);
  });
});

describe("shared sidebar writes", () => {
  it.each([
    ["a stale base", () => api.updateWorkspaceOrdering({ order: [] }), json({}, 409), "conflict"],
    ["a refusal", () => api.updateSidebarView({ sort: "name" }), json({}, 422), "rejected"],
    ["no receipt", () => api.updateSidebarView({ sort: "name" }), json({}), "uncertain"],
    [
      "a Group at its edge",
      () => api.reorderGroup({ profile: "p", path: "g" }, "up", []),
      json({ status: "at_edge" }),
      "rejected",
    ],
  ])("report %s", async (_name, call, response, failure) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await call()).toEqual({ receipt: null, failure });
  });
});

describe("approveAgentHooks", () => {
  it.each([
    ["approved", new Response(null, { status: 204 }), null],
    [
      "an elevation refusal, by status and code",
      new Response('{"error":"elevation_required"}', {
        status: 403,
        headers: { "AoE-Error-Code": "elevation_required" },
      }),
      "Confirm your passphrase, then allow again.",
    ],
    ["another refusal", new Response('{"message":"read-only"}', { status: 403 }), "read-only"],
    [
      "a refusal with no message",
      new Response("", { status: 500 }),
      "Couldn't allow agent hooks (server returned 500).",
    ],
  ])("reports %s", async (_name, response, error) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.approveAgentHooks()).toBe(error);
  });
});

describe("setTelemetryConsent", () => {
  // The order of overlapping saves is covered in telemetryConsentSync.test.tsx.
  it("waits for each write's own answer: a client timeout would release the next while it can still commit", async () => {
    fetchSpy.mockResolvedValueOnce(json({ enabled: true, responded: true, do_not_track: false }));
    await api.setTelemetryConsent(true);
    expect(lastCall()).toMatchObject({ url: "/api/telemetry/consent", init: { method: "POST" } });
    expect(lastCall().init?.signal).toBeUndefined();
  });

  it("when the newest save fails, shows what the Daemon holds after the earlier save", async () => {
    let held = false;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input).includes("/api/telemetry/status"))
        return Promise.resolve(json({ enabled: held, responded: true, do_not_track: false }));
      const { enabled } = JSON.parse(String(init?.body)) as { enabled: boolean };
      if (!enabled) return Promise.resolve(json({ error: "boom" }, 500));
      held = true;
      return Promise.resolve(json({ enabled: true, responded: true, do_not_track: false }));
    });
    const announced: boolean[] = [];
    const unsubscribe = onTelemetryConsent((s) => announced.push(s.enabled));
    try {
      // Settings turns it on, then the banner's later "off" fails.
      const settings = api.setTelemetryConsent(true);
      expect(await api.setTelemetryConsent(false)).toBeNull();
      expect((await settings)?.enabled).toBe(true);
      await vi.waitFor(() => expect(announced).toEqual([true, true]));
    } finally {
      unsubscribe();
    }
  });
});

describe("ensureSession", () => {
  it("keeps Safari body cancellation active until consumption and then releases its listeners", async () => {
    const nativeAny = AbortSignal.any;
    Object.defineProperty(AbortSignal, "any", { configurable: true, value: undefined });
    const caller = new AbortController();
    const added = vi.spyOn(caller.signal, "addEventListener");
    const removed = vi.spyOn(caller.signal, "removeEventListener");
    let reply: Response | undefined;
    fetchSpy.mockImplementationOnce(async (_url, init) => {
      reply = new Response(
        new ReadableStream({
          start(stream) {
            init!.signal!.addEventListener("abort", () => stream.error(init!.signal!.reason), { once: true });
          },
        }),
      );
      return reply;
    });
    try {
      const ensuring = api.ensureSession("s1", caller.signal);
      await vi.waitFor(() => expect(reply?.bodyUsed).toBe(true));
      caller.abort();
      expect(await ensuring).toEqual({ ok: false, error: "aborted" });
      for (const [type, listener] of added.mock.calls) {
        if (type === "abort") expect(removed).toHaveBeenCalledWith("abort", listener);
      }
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(AbortSignal, "any", { configurable: true, value: nativeAny });
      added.mockRestore();
      removed.mockRestore();
    }
  });

  it.each([
    ["success", json({ status: "restarted" }), { ok: true, status: "restarted" }],
    [
      "success warning",
      json({ status: "restarted", message: "Started fresh after unavailable resume" }),
      { ok: true, status: "restarted", message: "Started fresh after unavailable resume" },
    ],
    [
      "server error",
      json({ error: "boom", message: "no good" }, 500),
      { ok: false, error: "boom", message: "no good" },
    ],
    ["empty error body", empty(502), { ok: false, message: "Server error (502)" }],
    ["JSON null error body", json(null, 502), { ok: false, message: "Server error (502)" }],
    ["unknown status", json({ status: "unknown", message: "details" }), { ok: true, message: "details" }],
  ])("%s", async (_name, response, expected) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.ensureSession("s1")).toEqual(expected);
    expect(lastCall()).toMatchObject({ url: "/api/sessions/s1/ensure", init: { method: "POST" } });
  });
});
describe("ensureTerminal", () => {
  describe("lifecycle_busy", () => {
    const busy = (operation = "launch") => json({ error: "lifecycle_busy", operation, message: "busy" }, 409);
    beforeEach(() => vi.useFakeTimers());
    afterEach(() => vi.useRealTimers());

    it("retries until the launch releases the reservation", async () => {
      fetchSpy.mockResolvedValueOnce(busy()).mockResolvedValueOnce(busy()).mockResolvedValueOnce(empty());
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(10_000);
      expect(await result).toEqual({ ok: true });
      expect(fetchSpy).toHaveBeenCalledTimes(3);
    });

    it("releases every Safari fallback listener after each busy body before retrying", async () => {
      const nativeAny = AbortSignal.any;
      Object.defineProperty(AbortSignal, "any", { configurable: true, value: undefined });
      const controller = new AbortController();
      const added = vi.spyOn(controller.signal, "addEventListener");
      const removed = vi.spyOn(controller.signal, "removeEventListener");
      fetchSpy.mockResolvedValueOnce(busy()).mockResolvedValueOnce(busy()).mockResolvedValueOnce(empty());
      try {
        const result = api.ensureTerminal("s1", 0, false, controller.signal);
        for (const [step, elapsed] of [0, 250, 500].entries()) {
          await vi.advanceTimersByTimeAsync(elapsed);
          expect(fetchSpy).toHaveBeenCalledTimes(step + 1);
          for (const [type, listener] of added.mock.calls) {
            if (type === "abort") expect(removed).toHaveBeenCalledWith("abort", listener);
          }
        }
        expect(await result).toEqual({ ok: true });
        expect(fetchSpy.mock.calls.every(([, init]) => !init?.signal?.aborted)).toBe(true);
      } finally {
        Object.defineProperty(AbortSignal, "any", { configurable: true, value: nativeAny });
        added.mockRestore();
        removed.mockRestore();
      }
    });

    it("does not wait out a busy operation other than a launch", async () => {
      fetchSpy.mockResolvedValue(busy("stop"));
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });

    it("sends no request at or after the deadline", async () => {
      fetchSpy.mockImplementation(() => new Promise((resolve) => setTimeout(() => resolve(busy()), 29_900)));
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });

    it("stops retrying once its signal aborts", async () => {
      fetchSpy.mockImplementation(async () => busy());
      const controller = new AbortController();
      const result = api.ensureTerminal("s1", 0, false, controller.signal);
      await vi.advanceTimersByTimeAsync(300);
      const calls = fetchSpy.mock.calls.length;
      expect(calls).toBeGreaterThan(0);
      controller.abort();
      await vi.advanceTimersByTimeAsync(5_000);
      expect(await result).toEqual({ ok: false, error: "aborted" });
      expect(fetchSpy).toHaveBeenCalledTimes(calls);
    });
  });
});
describe("acpDisable", () => {
  it("sends the expected plan alone when the server picks the conversation", async () => {
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    const expected = { context: "command_decides", reason: "command_selects_conversation" } as const;
    await api.acpDisable("s-1", undefined, expected);
    const headers = new Headers(lastCall().init?.headers);
    expect(headers.get("Content-Type")).toBe("application/json");
    expect(headers.get("AoE-Preparation-Key")).toBeTruthy();
    expect(JSON.parse(lastCall().init?.body as string)).toEqual({ expected });
  });
});

it("pasteImage uploads raw base64 for the receiving terminal and returns its path", async () => {
  fetchSpy.mockResolvedValueOnce(json({ path: "/wt/img.png" }));
  const file = new File(["hi"], "img.png", { type: "image/png" });
  expect(await api.pasteImage("s1", file, "paired-host", () => true)).toBe("/wt/img.png");
  expect(lastCall().url).toBe("/api/sessions/s1/paste-image");
  expect(bodyOf(lastCall().init)).toEqual({ mime_type: "image/png", data: btoa("hi"), surface: "paired-host" });
});

it.each([
  ["a 413", () => Promise.resolve(json({ error: "too_large" }, 413)), "too_large"],
  ["a refused format", () => Promise.resolve(json({ error: "not_an_image" }, 400)), "unsupported"],
  ["another refusal", () => Promise.resolve(json({ error: "read_only" }, 403)), "failed"],
  ["an OK reply without a path", () => Promise.resolve(json({})), "failed"],
  ["a network error", () => Promise.reject(new TypeError("offline")), "failed"],
])("pasteImage throws a PasteImageError on %s", async (_name, reply, reason) => {
  fetchSpy.mockImplementationOnce(reply);
  const file = new File(["hi"], "img.png", { type: "image/png" });
  const thrown = await api.pasteImage("s1", file, "agent", () => true).catch((e: unknown) => e);
  expect(thrown).toBeInstanceOf(api.PasteImageError);
  expect((thrown as InstanceType<typeof api.PasteImageError>).reason).toBe(reason);
});

it("drops an image upload revoked during file decoding without replaying it", async () => {
  let finish!: () => void;
  vi.stubGlobal(
    "FileReader",
    class {
      result = "data:image/png;base64,aGk=";
      onload: (() => void) | null = null;
      readAsDataURL() {
        finish = () => this.onload?.();
      }
    },
  );
  let readOnly = false;
  const file = new File(["hi"], "img.png", { type: "image/png" });
  const pending = api.pasteImage("s1", file, "agent", () => !readOnly);
  readOnly = true;
  finish();
  expect(await pending).toBeNull();
  expect(fetchSpy).not.toHaveBeenCalled();
  readOnly = false;
  expect(fetchSpy).not.toHaveBeenCalled();
  fetchSpy.mockResolvedValueOnce(json({ path: "/wt/new.png" }));
  const fresh = api.pasteImage("s1", file, "agent", () => !readOnly);
  finish();
  expect(await fresh).toBe("/wt/new.png");
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

describe("fetchCityHallBundle", () => {
  it("returns the TOML body", async () => {
    fetchSpy.mockResolvedValueOnce(new Response("schema_version = 1\n"));
    await expect(api.fetchCityHallBundle()).resolves.toBe("schema_version = 1\n");
    expect(fetchSpy).toHaveBeenCalledWith("/api/cityhall/bundle");
  });
});

describe("fetchLogs", () => {
  it("requests the line count and returns the snapshot", async () => {
    const snapshot = { status: "available", content: "a\n", lineCount: 1, truncated: false };
    fetchSpy.mockResolvedValueOnce(json(snapshot));
    const signal = new AbortController().signal;
    await expect(api.fetchLogs(200, signal)).resolves.toEqual(snapshot);
    expect(lastCall().url).toBe("/api/system/logs?lines=200");
    expect(lastCall().init).toEqual({ signal });
  });
});

describe("installAcpAgent", () => {
  it("POSTs and returns the parsed body", async () => {
    const body = { session_id: "s-1", package: "p", success: true, exit_code: 0, stdout: "", stderr: "" };
    fetchSpy.mockResolvedValueOnce(json(body));
    expect(await api.installAcpAgent("weird/id")).toEqual(body);
    expect(lastCall()).toMatchObject({ url: "/api/sessions/weird%2Fid/acp/install-agent", init: { method: "POST" } });
  });
});

describe("fetchProfileAgents", () => {
  it.each([
    ["a project", "work", { path: "/r/a b", scratch: false }, "/api/agents?profile=work&path=%2Fr%2Fa+b"],
    ["scratch, which drops the path", "work", { path: "/r/a", scratch: true }, "/api/agents?profile=work&scratch=true"],
    ["no project", "work", { path: "", scratch: false }, "/api/agents?profile=work"],
    ["neither", undefined, undefined, "/api/agents"],
  ] as const)("sends %s", async (_name, profile, project, url) => {
    fetchSpy.mockResolvedValueOnce(json([]));
    await api.fetchProfileAgents(profile, project);
    expect(lastCall().url).toBe(url);
  });
});

describe("createSession", () => {
  const body = { path: "/repo", tool: "claude" } as CreateSessionRequest;

  it("names the dashboard, whose theme the session starts with", async () => {
    fetchSpy.mockResolvedValueOnce(json({ id: "s1" }));
    await api.createSession(body);
    expect(new Headers(lastCall().init?.headers).get("X-Aoe-Prompt-Origin")).toBe("dashboard");
  });

  it.each([
    [
      "full hooks trust",
      {
        error: "hooks_need_trust",
        message: "trust me",
        on_create: ["a", 9],
        on_launch: ["b", null],
        on_destroy: ["c", {}],
        needs_mcp_trust: true,
      },
      { onCreate: ["a"], onLaunch: ["b"], onDestroy: ["c"], needsMcpTrust: true },
    ],
    [
      "hooks trust defaults",
      { error: "hooks_need_trust", message: "trust me" },
      { onCreate: [], onLaunch: [], onDestroy: [], needsMcpTrust: false },
    ],
  ])("surfaces %s", async (_name, payload, hooksNeedTrust) => {
    fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify(payload), { status: 403 }));
    expect(await api.createSession(body)).toEqual({ ok: false, error: "trust me", hooksNeedTrust });
  });

  it("classifies an empty creation_trust_changed 409 before parsing its body", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response(null, {
        status: 409,
        headers: { "aoe-error-code": "creation_trust_changed" },
      }),
    );
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: "Repository hook configuration changed; review it again",
      trustChanged: true,
    });
  });

  it("reviews the exact creation trust fingerprint", async () => {
    const review = {
      fingerprint: { project_path: "/repo", base_hooks_hash: "base", hooks_hash: "repo", mcp_hash: null },
      merged_hooks: { on_create: ["setup"] },
      repo_hooks: { on_create: ["setup"] },
      mcp_summaries: [],
      hooks_need_trust: true,
      mcp_need_trust: false,
    };
    fetchSpy.mockResolvedValueOnce(json(review));
    expect(await api.reviewCreationTrust({ path: "/repo", profile: "default", scratch: false })).toEqual({
      ok: true,
      review,
    });
    const { url, init } = lastCall();
    expect(url).toBe("/api/sessions/creation-trust");
    expect(init?.method).toBe("POST");
    expect(JSON.parse(String(init?.body))).toEqual({ path: "/repo", profile: "default", scratch: false });
  });

  it("rejects malformed MCP summaries without exposing their payload", async () => {
    const secret = "server-secret-mcp-command";
    fetchSpy.mockResolvedValueOnce(
      json({
        fingerprint: { project_path: "/repo", base_hooks_hash: "base", hooks_hash: "repo", mcp_hash: null },
        merged_hooks: {},
        repo_hooks: {},
        mcp_summaries: secret,
        hooks_need_trust: false,
        mcp_need_trust: true,
      }),
    );
    const result = await api.reviewCreationTrust({ path: "/repo" });
    expect(result).toEqual({ ok: false, error: "Invalid creation trust review" });
    expect(JSON.stringify(result)).not.toContain(secret);
  });

  it("preserves the failed image-pull stage from the Daemon", async () => {
    const message = "Couldn't download the sandbox image: no network connection.";
    fetchSpy.mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          error: "sandbox_image_update_failed",
          message,
          stage: "pulling_image",
          reference: "creation-ref",
        }),
        { status: 400 },
      ),
    );
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: message,
      failure: { code: "sandbox_image_update_failed", message, stage: "pulling_image", reference: "creation-ref" },
    });
  });

  it("maps plain JSON, text, and network errors", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: "create_failed", message: "nope", stage: "__proto__" }), { status: 400 }),
    );
    // An unknown stage reads as none, so the box never looks it up.
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: "nope",
      failure: { code: "create_failed", message: "nope", stage: null, reference: null },
    });
    // A proxy's page is no verdict: the create may still be running behind it.
    fetchSpy.mockResolvedValueOnce(new Response("boom", { status: 500 }));
    expect(await api.createSession(body)).toMatchObject({ ok: false, network: true });
    fetchSpy.mockResolvedValueOnce(new Response("<html>504 Gateway Time-out</html>", { status: 504 }));
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: "No answer from the server (504)",
      network: true,
    });
    // AoE's own typed errors, and a proxy's refusal to forward, are verdicts.
    fetchSpy.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: "create_failures_full", message: "try later" }), { status: 503 }),
    );
    expect(await api.createSession(body)).toMatchObject({
      ok: false,
      error: "try later",
      failure: { code: "create_failures_full" },
    });
    fetchSpy.mockResolvedValueOnce(new Response("too large", { status: 413 }));
    expect(await api.createSession(body)).toEqual({ ok: false, error: "Server error (413): too large" });
    // A restarted daemon that cannot see the first attempt: settled, and not a failure.
    fetchSpy.mockResolvedValueOnce(
      new Response(JSON.stringify({ error: "create_outcome_unknown", message: "restarted" }), { status: 409 }),
    );
    expect(await api.createSession(body)).toEqual({ ok: false, error: "restarted", outcomeUnknown: true });
    offline();
    expect(await api.createSession(body)).toEqual({ ok: false, error: "Network error: offline", network: true });
  });

  it("distinguishes a daemon refusal from an unconfirmed create behind a proxy", async () => {
    fetchSpy.mockResolvedValueOnce(json({ error: 503, message: "proxy" }, 503));
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: "No answer from the server (503)",
      network: true,
    });

    fetchSpy.mockResolvedValueOnce(json({ error: "create_failures_full", message: { detail: "not text" } }, 503));
    expect(await api.createSession(body)).toEqual({
      ok: false,
      error: "Server error (503)",
      failure: { code: "create_failures_full", message: "Server error (503)", stage: null, reference: null },
    });
  });

  it("resets a preset by query, without a DELETE body", async () => {
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await api.resetSuggestionPreset("acme.sugg", "assigned")).toEqual({ ok: true, data: undefined });
    const [url, init] = fetchSpy.mock.calls.at(-1)!;
    expect(url).toBe("/api/suggestions/presets?provider_id=acme.sugg&criterion=assigned");
    expect(init?.method).toBe("DELETE");
    expect(init?.body).toBeUndefined();
  });

  it("sends both auto start limits on the switch", async () => {
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await api.putSuggestionAutoStart("acme.sugg", "assigned", true, 5, 2)).toEqual({
      ok: true,
      data: undefined,
    });
    const [url, init] = fetchSpy.mock.calls.at(-1)!;
    expect(url).toBe("/api/suggestions/auto-start");
    expect(init?.method).toBe("PUT");
    expect(JSON.parse(init?.body as string)).toEqual({
      provider_id: "acme.sugg",
      criterion: "assigned",
      enabled: true,
      cap: 5,
      in_flight: 2,
    });
  });

  describe("startSuggestions", () => {
    const items = [
      { provider_id: "acme.sugg", id: "i1" },
      { provider_id: "acme.sugg", id: "i2" },
    ];

    it("posts once and reads each item's status and body like a single start", async () => {
      fetchSpy.mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            results: [
              { ...items[0], status: 201, body: { session_id: "s1", title: "Fix it" } },
              { ...items[1], status: 400, body: { error: "no_project" } },
            ],
          }),
          { status: 200 },
        ),
      );
      expect(await api.startSuggestions(items)).toEqual([
        { kind: "started", sessionId: "s1", title: "Fix it" },
        { kind: "no_project" },
      ]);
      const [url, init] = fetchSpy.mock.calls.at(-1)!;
      expect(url).toBe("/api/suggestions/start-batch");
      expect(JSON.parse(init?.body as string)).toEqual({ items });
    });
  });

  describe("startSuggestion", () => {
    const reply = (status: number, body: object) =>
      fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify(body), { status }));

    it("posts the item and options, and reads the 201 answer", async () => {
      reply(201, { session_id: "s1", title: "Fix it" });
      expect(await api.startSuggestion("acme.sugg", "i1", { project: { path: "/p" } })).toEqual({
        kind: "started",
        sessionId: "s1",
        title: "Fix it",
      });
      const [url, init] = fetchSpy.mock.calls.at(-1)!;
      expect(url).toBe("/api/suggestions/start");
      expect(JSON.parse(init?.body as string)).toEqual({ provider_id: "acme.sugg", id: "i1", project: { path: "/p" } });
    });

    it.each([
      [
        "409 already_started",
        409,
        { error: "already_started", session_id: "s9" },
        { kind: "already_started", sessionId: "s9" },
      ],
      [
        "409 hooks_need_trust",
        409,
        { error: "hooks_need_trust", commands: { on_create: ["npm ci"] }, review_fingerprint: "fp" },
        {
          kind: "hooks_need_trust",
          review: { error: "hooks_need_trust", commands: { on_create: ["npm ci"] }, review_fingerprint: "fp" },
        },
      ],
      [
        "422 start_failed",
        422,
        { error: "start_failed", reason: "Docker isn't running", hint: "Start it.", retryable: true },
        { kind: "failed", reason: "Docker isn't running", hint: "Start it.", retryable: true },
      ],
      ["409 trust_changed", 409, { error: "trust_changed" }, { kind: "trust_changed" }],
      ["409 stale_suggestion", 409, { error: "stale_suggestion", message: "gone" }, { kind: "stale" }],
      ["400 no_project", 400, { error: "no_project", hint: "link_project" }, { kind: "no_project" }],
    ])("maps %s", async (_name, status, body, expected) => {
      reply(status, body);
      expect(await api.startSuggestion("acme.sugg", "i1")).toEqual(expected);
    });
  });

  it("reads create progress, null once the create has finished", async () => {
    const progress = { stage: "running_hooks", hook: "npm ci", output: ["ok"] };
    fetchSpy.mockResolvedValueOnce(json(progress));
    expect(await api.fetchCreateProgress("k/1")).toEqual(progress);
    expect(lastCall().url).toBe("/api/sessions/create-progress/k%2F1");
    fetchSpy.mockResolvedValueOnce(empty(404));
    expect(await api.fetchCreateProgress("k")).toBeNull();
    fetchSpy.mockResolvedValueOnce(
      new Response("{}", { status: 409, headers: { "aoe-error-code": "create_outcome_unknown" } }),
    );
    expect(await api.fetchCreateProgress("k")).toBe(api.CREATE_OUTCOME_UNKNOWN);
    fetchSpy.mockResolvedValueOnce(json(progress));
    await api.fetchCreateProgress("k", true);
    expect(lastCall().url).toBe("/api/sessions/create-progress/k?wait=session_id");
  });

  it("fetchCreationOutcome names only an orphaned create", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response("{}", { status: 409, headers: { "aoe-error-code": "create_outcome_unknown" } }),
    );
    expect(await api.fetchCreationOutcome("s/1")).toBe(api.CREATE_OUTCOME_UNKNOWN);
    expect(lastCall().url).toBe("/api/sessions/s%2F1/creation");
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await api.fetchCreationOutcome("s1")).toBeNull();
  });
});

describe("passkey ceremonies", () => {
  const getOptions = { publicKey: { challenge: "c" } };
  let get: ReturnType<typeof vi.fn>;
  let create: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    get = vi.fn();
    create = vi.fn();
    const parse = vi.fn((o: unknown) => ({ parsed: o }));
    vi.stubGlobal("PublicKeyCredential", {
      parseRequestOptionsFromJSON: parse,
      parseCreationOptionsFromJSON: parse,
    });
    vi.stubGlobal("navigator", { credentials: { get, create } });
  });
  afterEach(() => vi.unstubAllGlobals());

  it("loginWithPasskey runs start, the browser prompt, then finish with the binding secret", async () => {
    fetchSpy.mockResolvedValueOnce(json({ transaction_id: "t1", options: getOptions }));
    get.mockResolvedValueOnce({ toJSON: () => ({ id: "cred" }) });
    fetchSpy.mockResolvedValueOnce(empty());

    expect(await api.loginWithPasskey()).toEqual({ ok: true });
    expect(get).toHaveBeenCalledWith({ publicKey: { parsed: { challenge: "c" } } });
    const calls = fetchSpy.mock.calls;
    expect(calls[0][0]).toBe("/api/login/passkey/start");
    expect(calls[1][0]).toBe("/api/login/passkey/finish");
    const sent = bodyOf(calls[1][1]);
    expect(sent.transaction_id).toBe("t1");
    expect(sent.credential).toEqual({ id: "cred" });
    expect(sent.device_binding_secret).toMatch(/.+/);
  });

  it("registerPasskey sends the label and the created credential", async () => {
    fetchSpy.mockResolvedValueOnce(json({ transaction_id: "t2", options: { publicKey: { challenge: "c" } } }));
    create.mockResolvedValueOnce({ toJSON: () => ({ id: "new" }) });
    fetchSpy.mockResolvedValueOnce(json({ ok: true }));

    expect(await api.registerPasskey("Phone")).toEqual({ ok: true });
    expect(fetchSpy.mock.calls[0][0]).toBe("/api/passkeys/register/start");
    expect(bodyOf(fetchSpy.mock.calls[0][1])).toEqual({ label: "Phone" });
    expect(fetchSpy.mock.calls[1][0]).toBe("/api/passkeys/register/finish");
    expect(bodyOf(fetchSpy.mock.calls[1][1])).toEqual({ transaction_id: "t2", credential: { id: "new" } });
  });
});

describe("login", () => {
  it("login sends the passphrase with a device-binding secret", async () => {
    fetchSpy.mockResolvedValueOnce(empty());
    expect(await api.login("hunter2")).toEqual({ ok: true });
    const { url, init } = lastCall();
    expect(url).toBe("/api/login");
    const sent = bodyOf(init);
    expect(sent.passphrase).toBe("hunter2");
    expect(sent.device_binding_secret).toMatch(/.+/);
  });

  it("elevateLogin sends the binding header and returns the window", async () => {
    fetchSpy.mockResolvedValueOnce(json({ elevated_until_secs: 900 }));
    expect(await api.elevateLogin("hunter2")).toEqual({ ok: true, elevated_until_secs: 900 });
    const { url, init } = lastCall();
    expect(url).toBe("/api/login/elevate");
    expect((init?.headers as Record<string, string>)["X-Aoe-Device-Binding"]).toBeTruthy();
    expect(bodyOf(init)).toEqual({ passphrase: "hunter2" });
  });

  it.each([
    ["login", api.login, "Login failed (401)"],
    ["elevateLogin", api.elevateLogin, "Elevation failed (401)"],
  ] as const)("%s maps server and network errors", async (_name, call, statusMessage) => {
    fetchSpy.mockResolvedValueOnce(json({ message: "wrong" }, 401));
    expect(await call("bad")).toEqual({ ok: false, error: "wrong" });
    fetchSpy.mockResolvedValueOnce(empty(401));
    expect(await call("bad")).toEqual({ ok: false, error: statusMessage });
    offline();
    expect(await call("x")).toEqual({ ok: false, error: "Network error" });
  });

  it("logout POSTs and resolves even when the request fails", async () => {
    fetchSpy.mockResolvedValueOnce(empty());
    await api.logout();
    expect(lastCall()).toMatchObject({ url: "/api/logout", init: { method: "POST" } });
    offline();
    await expect(api.logout()).resolves.toBeUndefined();
  });
});

describe("session mutation messages", () => {
  it.each([
    ["trashSession", () => api.trashSession("s1"), { relocation: { status: "relocated", warning: "w" } }],
    ["restoreSession", async () => (await api.restoreSession("s1"))?.session, { status: "restored", warning: "w" }],
  ])("%s folds a degraded move warning into warnings", async (_name, call, outcome) => {
    fetchSpy.mockResolvedValueOnce(runtimeJson({ ...session, outcome }));
    expect((await call())?.warnings).toEqual(["w"]);
    fetchSpy.mockResolvedValueOnce(runtimeJson({ ...session, outcome: { status: "restored" } }));
    expect((await call())?.warnings).toBeUndefined();
  });
});

describe("deleteWorkspace errors", () => {
  it("treats a 2xx without a deleted array as unconfirmed", async () => {
    fetchSpy.mockResolvedValueOnce(json({ status: "ok" }));
    expect(await api.deleteWorkspace(["a"])).toEqual({
      ok: false,
      error: "Server did not confirm which sessions were deleted",
    });
  });

  it("carries the busy list on a partial 200 and on the all-busy 409", async () => {
    const busy = [{ id: "b", error: "busy with restore" }];
    fetchSpy.mockResolvedValueOnce(json({ status: "partial", deleted: ["a"], kept: [], failed: [], busy }));
    expect(await api.deleteWorkspace(["a", "b"])).toEqual({ ok: true, deleted: ["a"], kept: [], failed: [], busy });
    fetchSpy.mockResolvedValueOnce(json({ error: "lifecycle_busy", message: "busy", busy }, 409));
    expect(await api.deleteWorkspace(["b"])).toEqual({ ok: false, error: "busy", busy });
  });

  it("maps server and network errors", async () => {
    const failed = [{ id: "a", error: "dirty" }];
    fetchSpy.mockResolvedValueOnce(json({ message: "dirty", failed }, 500));
    expect(await api.deleteWorkspace(["a"])).toEqual({ ok: false, error: "dirty", failed });
    fetchSpy.mockResolvedValueOnce(empty(500));
    expect(await api.deleteWorkspace(["a"])).toEqual({ ok: false, error: "Server error (500)" });
    offline();
    expect(await api.deleteWorkspace(["a"])).toEqual({ ok: false, error: "Network error: offline" });
  });
});

it("skill mutations keep the status and message", async () => {
  fetchSpy.mockResolvedValueOnce(json({ message: "already exists" }, 409));
  expect(await api.createSkill("mine")).toEqual({ ok: false, error: "already exists", status: 409 });
  offline();
  expect(await api.deleteSkill("mine")).toEqual({ ok: false, error: "Network error: offline" });
  fetchSpy.mockResolvedValueOnce(json({ message: "read only" }, 403));
  expect(await api.syncSkills()).toEqual({ ok: false, outcomes: [], error: "read only", status: 403 });
  fetchSpy.mockResolvedValueOnce(empty(500));
  expect(await api.syncSkills()).toEqual({ ok: false, outcomes: [], error: "Server error (500)", status: 500 });
  offline();
  expect(await api.syncSkills()).toEqual({ ok: false, outcomes: [], error: "Network error: offline" });
});

describe("plugin results", () => {
  const cases: [string, () => Promise<unknown>, string, unknown][] = [
    ["fetchPluginUpdates", () => api.fetchPluginUpdates(), "Update check failed (HTTP 500).", {}],
    ["discoverPlugins", () => api.discoverPlugins("q"), "Discovery failed (HTTP 500).", {}],
    ["fetchPluginDetails", () => api.fetchPluginDetails("s"), "Details failed (HTTP 500).", {}],
    ["previewPluginUpdate", () => api.previewPluginUpdate("p"), "Update preview failed (HTTP 500).", { kind: "bogus" }],
    ["previewPluginInstall", () => api.previewPluginInstall("s"), "Install preview failed (HTTP 500).", {}],
    ["applyPluginUpdate", () => api.applyPluginUpdate("p", null), "Request failed (HTTP 500).", { nope: true }],
    ["setPluginEnabled", () => api.setPluginEnabled("p", true), "Failed to enable plugin (500).", { nope: true }],
    ["dismissPluginUpdate", () => api.dismissPluginUpdate("p", "f"), "Dismiss failed (HTTP 500).", undefined],
  ];

  it.each(cases)("%s maps failures to an error message", async (_name, call, statusMessage, malformed) => {
    fetchSpy.mockResolvedValueOnce(json({ message: "boom" }, 400));
    expect(await call()).toEqual({ kind: "error", message: "boom" });
    fetchSpy.mockResolvedValueOnce(new Response("not json", { status: 500 }));
    expect(await call()).toEqual({ kind: "error", message: statusMessage });
    offline();
    expect(await call()).toEqual({ kind: "error", message: "Network error." });
    if (malformed !== undefined) {
      fetchSpy.mockResolvedValueOnce(json(malformed));
      expect(await call()).toMatchObject({ kind: "error" });
    }
  });

  it("previewPluginUpdate rejects payloads missing per-kind fields", async () => {
    for (const bad of [
      { kind: "safe_update", to_version: "2" },
      { kind: "consent_required", dismissed: false },
    ]) {
      fetchSpy.mockResolvedValueOnce(json(bad));
      expect((await api.previewPluginUpdate("p")).kind).toBe("error");
    }
    const noUpdate = { kind: "no_update" };
    fetchSpy.mockResolvedValueOnce(json(noUpdate));
    expect(await api.previewPluginUpdate("p")).toEqual({ kind: "ok", preview: noUpdate });
  });
});

it("a device code's end is told by its header when the body can't be read", async () => {
  fetchSpy.mockResolvedValueOnce(
    new Response("cut off", { status: 404, headers: { "AoE-Error-Code": "device_code_ended" } }),
  );
  expect(await api.fetchDeviceCodeStatus("one")).toMatchObject({ ok: false, code: "device_code_ended" });
});

it.each([
  ["making a device code", () => api.createDeviceCode()],
  ["allowing a device", () => api.allowDevice("one")],
  ["using a device code", () => api.claimDeviceCode("BCDFGHJK")],
])("%s is given up when it hangs, so the screen can go on", { timeout: 1000 }, async (_, ask) => {
  const stalls = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(stalls.signal);
  try {
    fetchSpy.mockImplementation(
      (_, init) =>
        new Promise((_resolve, reject) => init?.signal?.addEventListener("abort", () => reject(new Error("timeout")))),
    );
    const answer = ask();
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    stalls.abort();
    expect(await answer).toMatchObject({ ok: false, error: "Network error" });
  } finally {
    timeout.mockRestore();
  }
});

it("an extension answer the Daemon never confirms counts as failed", { timeout: 1000 }, async () => {
  const stalls = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(stalls.signal);
  try {
    fetchSpy.mockImplementation(
      (_, init) =>
        new Promise((_resolve, reject) => init?.signal?.addEventListener("abort", () => reject(new Error("timeout")))),
    );
    const answer = api.decideAgentExtension({
      plugin_id: "acme.omp",
      plugin_version: "1.0.0",
      tool: "claude",
      profile: "",
      path: "/tmp/proj",
      targets: [],
      action: "skip",
    });
    expect(timeout).toHaveBeenCalledWith(api.WRITE_RECEIPT_DEADLINE_MS);
    stalls.abort();
    expect(await answer).toMatchObject({ ok: false });
  } finally {
    timeout.mockRestore();
  }
});

describe("profile settings write guard", () => {
  const field = (section: string): SettingsFieldDescriptor => ({
    section,
    field: "f",
    category: "Test",
    label: "f",
    description: "",
    widget: { kind: "toggle" },
    web_write: { policy: "allow" },
    profile_overridable: true,
    validation: { rule: "none" },
    advanced: false,
  });
  const schema = [field("theme"), field("session")];

  beforeEach(() => api.resetSettingsSchemaCache());

  it("derives writable sections from the schema plus description", () => {
    const writable = api.profileWritableSections(schema);
    expect([...writable].sort()).toEqual(["description", "session", "theme"]);
  });

  it("a schema read overtaken by a refresh gives the refreshed schema", async () => {
    let first!: (value: Response) => void;
    fetchSpy.mockReturnValueOnce(new Promise<Response>((resolve) => (first = resolve)));
    const before = api.getSettingsSchema();
    const refreshed = [...schema, field("plugin:acme.kit")];
    fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify(refreshed)));
    expect(await api.refreshSettingsSchema()).toEqual(refreshed);
    // Even after a later refresh failed, which leaves nothing cached.
    fetchSpy.mockRejectedValueOnce(new Error("offline"));
    expect(await api.refreshSettingsSchema()).toBeNull();
    fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify(refreshed)));
    first(new Response(JSON.stringify(schema)));
    expect(await before).toEqual(refreshed);
  });

  it("a stalled setup read or save times out as a failure", { timeout: 1000 }, async () => {
    const stalls = new AbortController();
    const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(stalls.signal);
    try {
      const stall = (_: unknown, init?: RequestInit) =>
        new Promise<Response>((_, reject) =>
          init?.signal?.addEventListener("abort", () => reject(new Error("timeout"))),
        );
      fetchSpy.mockImplementation(stall);
      const schemaRead = api.getSettingsSchema();
      const machineRead = api.fetchMachineSettings();
      const telemetryRead = api.fetchTelemetryStatus();
      const setupRead = api.fetchSetup();
      const setupSave = api.updateSetup({ deferred: true });
      stalls.abort();
      expect(await schemaRead).toBeNull();
      expect(await machineRead).toBeNull();
      expect(await telemetryRead).toBeNull();
      expect(await setupRead).toBeNull();
      expect(await setupSave).toEqual({ ok: false });
    } finally {
      timeout.mockRestore();
    }
  });

  it.each([
    ["hooks", { hooks: { on_create: ["rm -rf /"] } }],
    ["a blocked key beside an allowed one", { theme: { name: "empire" }, custom_agents: { evil: "x" } }],
  ])("refuses %s without sending", async (_name, updates) => {
    fetchSpy.mockResolvedValueOnce(json(schema));
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    expect(await api.updateProfileSettings("work", updates)).toBe("rejected");
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    expect(errSpy).toHaveBeenCalled();
    errSpy.mockRestore();
  });

  it("PATCHes an allowed section", async () => {
    fetchSpy.mockResolvedValueOnce(json(schema)).mockResolvedValueOnce(empty());
    expect(await api.updateProfileSettings("work", { description: "mine" })).toBe("committed");
    expect(lastCall()).toMatchObject({ url: "/api/profiles/work/settings", init: { method: "PATCH" } });
    expect(bodyOf(lastCall().init)).toEqual({ description: "mine" });
  });
});

describe("runtime snapshots and cancellation", () => {
  it.each([
    ["missing epoch", { "aoe-runtime-revision": "1" }],
    ["missing revision", { "aoe-runtime-epoch": "boot" }],
    ["malformed revision", { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "1.5" }],
  ])("rejects unattested session snapshots and mutation ACKs (%s)", async (_name, headers) => {
    for (const call of [() => api.fetchSessions(), () => api.updateSessionGroup("s1", "")]) {
      fetchSpy.mockResolvedValueOnce(
        new Response(JSON.stringify(session), { headers: headers as Record<string, string> }),
      );
      expect(await call()).toBeNull();
    }
  });

  it.each([
    ["missing epoch", { "aoe-runtime-revision": "1" }],
    ["missing revision", { "aoe-runtime-epoch": "boot" }],
    ["malformed revision", { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "1.5" }],
    ["zero revision", { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "0" }],
    ["another epoch", { "aoe-runtime-epoch": "successor", "aoe-runtime-revision": "1" }],
  ])("does not claim a setting committed without its original runtime receipt (%s)", async (_name, headers) => {
    fetchSpy.mockResolvedValueOnce(
      new Response(JSON.stringify(session), { headers: headers as Record<string, string> }),
    );
    expect(await api.setSessionNotifications("s1", "default", "boot")).toEqual({ outcome: "uncertain" });
  });

  it.each([400, 401, 403, 409, 500, 503])(
    "distinguishes setting rejection from unconfirmed writes (%s)",
    async (status) => {
      fetchSpy.mockResolvedValueOnce(empty(status));
      expect(await api.setSessionNotifications("s1", "all", "boot")).toEqual({
        outcome: status >= 500 ? "uncertain" : "rejected",
      });
    },
  );

  it("does not attest another session or a missing canonical row", async () => {
    for (const body of [null, {}, { ...session, id: "replacement" }]) {
      fetchSpy.mockResolvedValueOnce(runtimeJson(body));
      expect(await api.setSessionNotifications("s1", "off", "boot")).toEqual({ outcome: "uncertain" });
    }
  });

  it("preserves u64 revision precision and the canonical returned fields, including optional outcome", async () => {
    const canonical = { ...session, notify_on_idle: true, outcome: { acknowledged: true } };
    fetchSpy.mockResolvedValueOnce(runtimeJson(canonical));
    expect(await api.setSessionNotifications("s1", "all", "boot")).toEqual({
      outcome: "committed",
      mutation: { session: canonical, cursor },
    });
    fetchSpy.mockResolvedValueOnce(runtimeJson(sessions));
    expect((await api.fetchSessions())!.cursor.revision).toBe(9007199254740993n);
  });
});

describe("restartSession", () => {
  it("POSTs and reports success, the server message on a refusal, and nothing when offline", async () => {
    fetchSpy.mockResolvedValueOnce(empty());
    expect(await api.restartSession("s 1")).toEqual({ ok: true });
    expect(lastCall()).toMatchObject({ url: "/api/sessions/s%201/restart", init: { method: "POST" } });

    fetchSpy.mockResolvedValueOnce(json({ error: "start_failed", message: "Structured restart failed" }, 500));
    expect(await api.restartSession("s1")).toEqual({ ok: false, message: "Structured restart failed" });

    offline();
    expect(await api.restartSession("s1")).toEqual({ ok: false });
  });

  it("sends only the chosen tool as the JSON body", async () => {
    fetchSpy.mockResolvedValueOnce(empty());
    expect(await api.restartSession("s1", { tool: "codex" })).toEqual({ ok: true });
    const { url, init } = lastCall();
    expect(url).toBe("/api/sessions/s1/restart");
    expect(init).toMatchObject({ method: "POST", body: JSON.stringify({ tool: "codex" }) });
  });
});

describe("account switching", () => {
  it("restarts with the tool and demands the conversation carry, surfacing a 409 reason", async () => {
    fetchSpy.mockResolvedValueOnce(empty());
    expect(await api.switchSessionAccount("s1", "claude-b")).toEqual({ ok: true });
    const { url, init } = lastCall();
    expect(url).toBe("/api/sessions/s1/restart");
    expect(init?.method).toBe("POST");
    expect(bodyOf(init)).toEqual({ tool: "claude-b", require_account_carry: true });

    fetchSpy.mockResolvedValueOnce(
      json({ error: "account_swap_unavailable", message: "Cannot switch. Nothing changed." }, 409),
    );
    expect(await api.switchSessionAccount("s1", "claude-b")).toEqual({
      ok: false,
      message: "Cannot switch. Nothing changed.",
    });
  });
});

describe("fetchTaskOutput", () => {
  it("requests the task output of a session with both ids encoded", async () => {
    fetchSpy.mockResolvedValueOnce(json({ exists: true, output: "hi", truncated: false }));
    expect(await api.fetchTaskOutput("s 1", "t/2")).toEqual({ exists: true, output: "hi", truncated: false });
    expect(lastCall().url).toBe("/api/sessions/s%201/acp/tasks/t%2F2/output");
  });
});

it.each([
  ["token sign-in's one-time ticket", () => json({ ticket: "t" }), "/api/plugins/a/pages/b?ticket=t"],
  ["a ticket in a cookie", () => new Response(null, { status: 204 }), "/api/plugins/a/pages/b"],
  ["a refusal", () => json({}, 401), null],
])("mintPluginPageTicket turns %s into the address to frame", async (_name, reply, address) => {
  fetchSpy.mockResolvedValueOnce(reply());
  expect(await api.mintPluginPageTicket("/api/plugins/a/pages/b")).toBe(address);
  expect(lastCall().url).toBe("/api/plugins/a/pages/b/ticket");
});

it.each([
  ["", () => {}],
  [
    " when storage refuses its pane",
    () => vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => assert.fail()),
  ],
])("closing a home tab before its shell answered ends that shell%s", async (_name, arrange) => {
  arrange();
  let answer!: (response: Response) => void;
  fetchSpy.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
  fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
  void api.ensureHomeTerminal(3);
  const closed = api.killTerminal("home", 3);
  answer(json({ input_pane: "%3" }));
  expect(await closed).toBe(true);
  expect(lastCall().url).toBe("/api/home-terminal?index=3");
  expect(lastCall().init?.method).toBe("DELETE");
  expect(bodyOf(lastCall().init)).toEqual({ input_pane: "%3" });
  vi.restoreAllMocks();
});

describe("closing a home tab after another page started a newer shell with its number", () => {
  const start = async (pane: string) => {
    fetchSpy.mockResolvedValueOnce(json({ input_pane: pane }));
    await api.ensureHomeTerminal(4);
  };
  const deletes = () =>
    fetchSpy.mock.calls.filter(([, init]) => init?.method === "DELETE").map(([, init]) => bodyOf(init));
  const newer = () => localStorage.setItem("aoe-home-shell:4", '"newer"');

  it("ends the pane this page showed", async () => {
    await start("own");
    newer();
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await api.killTerminal("home", 4)).toBe(true);
    expect(deletes()).toEqual([{ input_pane: "own" }]);
  });

  it("leaves the newer shell's stored pane, so that its own tab still ends it", async () => {
    await start("own");
    fetchSpy.mockImplementationOnce(async () => {
      newer();
      return new Response(null, { status: 204 });
    });
    await api.killTerminal("home", 4);
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    await api.killTerminal("home", 4);
    expect(deletes()).toEqual([{ input_pane: "own" }, { input_pane: "newer" }]);
  });

  it("sends one request for two closes, and another once that one got no answer in time", async () => {
    await start("own");
    const deadline = new AbortController();
    vi.spyOn(AbortSignal, "timeout").mockReturnValueOnce(deadline.signal);
    fetchSpy.mockImplementation(
      (_url, init) => new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(new Error()))),
    );
    const closes = [api.killTerminal("home", 4), api.killTerminal("home", 4)];
    await vi.waitFor(() => expect(deletes()).toHaveLength(1));
    deadline.abort();
    expect(await Promise.all(closes)).toEqual([false, false]);
    expect(deletes()).toHaveLength(1);
    fetchSpy.mockResolvedValue(new Response(null, { status: 204 }));
    expect(await api.killTerminal("home", 4)).toBe(true);
    expect(deletes()).toHaveLength(2);
    vi.restoreAllMocks();
  });
});

it.each([
  ["mcp_server_exists", 409, { refused: "taken" }],
  ["mcp_choice_not_recorded", 500, { refused: "taken" }],
  ["elevation_required", 403, "elevation"],
  ["", 409, "stale"],
])("MCP drift actions report a %s %s refusal", async (code, status, expected) => {
  const headers = { "AoE-Error-Code": code };
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => Response.json({ message: "taken" }, { status, headers })),
  );
  expect(await api.resolveMcpConflict("n", "a", "/s", "aoe", "fp")).toEqual(expected);
  expect(await api.keepMcpServer("n", "a", "/s")).toEqual(expected);
  expect(await api.dropMcpServer("n", "a", "/s")).toEqual(expected);
  vi.unstubAllGlobals();
});

it("takes an empty answer for a removed Speech connection, in Safari too", async () => {
  const empty = new Response(null, { status: 204 });
  // Safari's error for a body that is not JSON.
  empty.json = () => Promise.reject(new DOMException("", "SyntaxError"));
  fetchSpy.mockResolvedValueOnce(empty);
  expect(await api.forgetSpeech()).toEqual({ ok: true });
});

it("keeps the code of a Speech refusal whose body breaks off", async () => {
  const cut = new ReadableStream({ pull: (body) => body.error(new TypeError("network error")) });
  fetchSpy.mockResolvedValueOnce(new Response(cut, { status: 409, headers: { "AoE-Error-Code": "speech_changed" } }));
  expect(await api.transcribeSpeech(new Blob(), [], "own")).toMatchObject({ ok: false, code: "speech_changed" });
});

it("leaves a Speech request unanswered if reading its successful response is aborted", async () => {
  const cut = new ReadableStream({ pull: (body) => body.error(new DOMException("", "AbortError")) });
  fetchSpy.mockResolvedValueOnce(new Response(cut));
  expect(await api.transcribeSpeech(new Blob(), [], "own")).toEqual({ ok: false, code: null, message: null });
});

const speechWord = (word: string, ...heard: string[]) => ({ word, heard });
it.each([
  ["a rename that another word stood in for", ["beta"], "alpha", [["alpha"], ["beta"]], false],
  ["a rename that went through", ["beta"], "alpha", [["beta"]], true],
  ["a rename in capitals only", ["Alpha"], "alpha", [["Alpha"]], true],
  ["texts the Daemon keeps apart", ["odos", "ΟΔΟΣ", "οδος"], undefined, [["odos", "ΟΔΟΣ", "οδος"]], true],
  ["spaces as the Daemon counts them", ["a\u0085b", "\uFEFFc"], undefined, [["a b", "\uFEFFc"]], true],
] as const)("judges a save of My words without an answer by the list: %s", async (_, sent, replaces, list, ok) => {
  fetchSpy.mockRejectedValueOnce(new TypeError("network error"));
  const words = list.map(([word, ...heard]) => speechWord(word, ...heard));
  fetchSpy.mockResolvedValueOnce(json({ words, hinted: words.length }));
  const [word, ...heard] = sent;
  expect((await api.saveSpeechWord(speechWord(word, ...heard), replaces)).ok).toBe(ok);
});

it.each([
  ["beside one added elsewhere", ["old", "new", "theirs"], true],
  ["without one taken out elsewhere", ["new"], true],
  ["not saved", ["old", "gone"], false],
  ["with the text it took out", ["old", "gone", "new"], false],
])("judges an edit of My words without an answer by its own changes: %s", async (_, heard, ok) => {
  fetchSpy.mockRejectedValueOnce(new TypeError("network error"));
  fetchSpy.mockResolvedValueOnce(json({ words: [speechWord("alpha", ...heard)], hinted: 1 }));
  expect((await api.saveSpeechWord(speechWord("alpha", "old", "new"), "alpha", ["old", "gone"])).ok).toBe(ok);
});

it("asks once more for an Undo without an answer", async () => {
  const undo = ["one", "two"];
  fetchSpy.mockRejectedValueOnce(new TypeError("network error"));
  fetchSpy.mockResolvedValueOnce(json({ words: [], hinted: 0 }));
  expect((await api.undoSpeechWord(undo)).ok).toBe(true);
  expect(fetchSpy.mock.calls.map(([, init]) => JSON.parse(String(init?.body)))).toEqual([{ undo }, { undo }]);
});

it("counts a delete without an answer as done while a word the Daemon keeps apart is left", async () => {
  fetchSpy.mockRejectedValueOnce(new TypeError("network error"));
  fetchSpy.mockResolvedValueOnce(json({ words: [speechWord("ΟΔΟΣ")], hinted: 1 }));
  expect((await api.deleteSpeechWord("οδος")).ok).toBe(true);
});

describe("explicit shared recovery", () => {
  it("uses only the server safe refusal, never raw response bodies", async () => {
    fetchSpy.mockResolvedValueOnce(new Response("PRIVATE_PROVIDER_BODY", { status: 500 }));
    expect(await api.recoverSession("original", "same", "opaque")).toEqual({ ok: false, message: undefined });
    fetchSpy.mockResolvedValueOnce(json({ message: "The recovery selection changed." }, 409));
    expect(await api.recoverSession("original", "fresh", "opaque")).toEqual({
      ok: false,
      message: "The recovery selection changed.",
    });
    offline();
    expect(await api.recoverSession("original", "same", "opaque")).toEqual({ ok: false });
  });
});
