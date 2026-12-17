// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as api from "./api";
import type { ServerAbout } from "./api";
import { reportError } from "./logger";
import { onSettingsChanged } from "./settingsEvents";
import { onTelemetryConsent } from "./telemetryConsentEvents";
import type { CreateSessionRequest, SettingsFieldDescriptor } from "./types";

vi.mock("./logger", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./logger")>()),
  reportError: vi.fn(),
}));

const fetchSpy = vi.fn<typeof fetch>();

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
    { body: { target: "codex" }, respond: json(switched), result: switched },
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
    { body: { text: "edited" }, result: "saved" },
  ],
  ["DELETE /api/sessions/a%2Fb/queue/c%20d", () => api.removeServerQueuedPrompt("a/b", "c d"), { result: true }],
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
    () => api.resolveMcpConflict("a/b", "claude", "aoe", "fp"),
    { body: { agent: "claude", winner: "aoe", fingerprint: "fp" }, result: "applied" },
  ],
  [
    "POST /api/mcp/servers/fs/keep",
    () => api.keepMcpServer("fs", "claude"),
    { body: { agent: "claude" }, result: true },
  ],
  [
    "POST /api/mcp/servers/fs/drop",
    () => api.dropMcpServer("fs", "claude"),
    { body: { agent: "claude" }, result: true },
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

  it("treats a 4xx as a rejection without re-reading", async () => {
    fetchSpy.mockResolvedValueOnce(json({ error: "elevation_required" }, 403));
    expect(await api.saveSessionMcpAccess("s1", "full")).toBeNull();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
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

  it("reads a Session's default model from the Daemon, and gives null when it can't", async () => {
    const reply = { profile: "my work", agent_key: "cursor", model: "opus", pinned: false };
    fetchSpy.mockResolvedValueOnce(json(reply)).mockResolvedValueOnce(json({ error: "not_found" }, 404));
    expect(await api.fetchSessionModelDefault("s/1")).toEqual(reply);
    expect(fetchSpy.mock.calls[0][0]).toBe("/api/sessions/s%2F1/acp-default-model");
    expect(await api.fetchSessionModelDefault("s/1")).toBeNull();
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

  it("setDefaultProfile announces a landed save and stays quiet on a rejected one", async () => {
    const listener = vi.fn();
    const off = onSettingsChanged(listener);
    try {
      fetchSpy.mockImplementation(async () => empty(500));
      expect(await api.setDefaultProfile("p")).toBe(false);
      expect(listener).not.toHaveBeenCalled();

      fetchSpy.mockImplementation(async () => empty());
      expect(await api.setDefaultProfile("p")).toBe(true);
      expect(listener).toHaveBeenCalledTimes(1);
    } finally {
      off();
    }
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
  ["resolveMcpConflict", () => api.resolveMcpConflict("n", "a", "aoe", "fp"), "error"],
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

it("callPluginWorker keeps the Daemon's reason for a refused or failed call", async () => {
  fetchSpy.mockResolvedValueOnce(
    new Response(JSON.stringify({ error: "provider_timeout", message: "timed out" }), { status: 504 }),
  );
  expect(await api.callPluginWorker("p", "picture", {})).toEqual({ ok: false, message: "timed out" });
});

it("callPluginWorker gives up on a reply whose body stalls, later than any declared call may run", async () => {
  const deadline = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
  let reading = () => {};
  const read = new Promise<void>((resolve) => (reading = resolve));
  fetchSpy.mockImplementationOnce(async (_url, init) => {
    const body = new ReadableStream({
      start: (c) => init?.signal?.addEventListener("abort", () => c.error(init.signal?.reason)),
      pull: () => reading(),
    });
    return new Response(body);
  });
  try {
    const call = api.callPluginWorker("p", "picture", {});
    await read;
    deadline.abort();
    expect(await call).toEqual({ ok: false });
    expect(timeout.mock.calls[0]![0]).toBeGreaterThan(60_000);
  } finally {
    timeout.mockRestore();
  }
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

  it("sends an explicit scope to the encoded queue URL in a single write", async () => {
    fetchSpy.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await api.clearServerQueue("a/b", ["q/1", "q 2"])).toBe("accepted");
    expect(fetchSpy).toHaveBeenCalledExactlyOnceWith(
      "/api/sessions/a%2Fb/queue",
      expect.objectContaining({
        method: "PATCH",
        signal: expect.any(AbortSignal),
      }),
    );
    expect(bodyOf(lastCall().init)).toEqual({ remove_ids: ["q/1", "q 2"] });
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

describe("createGroup", () => {
  it("reports the refusal's status and error code, and a network failure as status 0", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response("{}", { status: 400, headers: { "AoE-Error-Code": "group_sessions_required" } }),
    );
    expect(await api.createGroup("default", "g", [])).toEqual({
      ok: false,
      status: 400,
      code: "group_sessions_required",
    });
    offline();
    expect(await api.createGroup("default", "g", ["s1"])).toEqual({ ok: false, status: 0, code: null });
  });
});

describe("ensureSession", () => {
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
  ])("%s", async (_name, response, expected) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.ensureSession("s1")).toEqual(expected);
    expect(lastCall()).toMatchObject({ url: "/api/sessions/s1/ensure", init: { method: "POST" } });
  });

  it("distinguishes an abort from a network failure", async () => {
    fetchSpy.mockRejectedValueOnce(Object.assign(new Error("x"), { name: "AbortError" }));
    expect(await api.ensureSession("s1")).toEqual({ ok: false, error: "aborted" });
    offline();
    expect(await api.ensureSession("s1")).toEqual({ ok: false, message: "offline" });
  });
});
describe("ensureTerminal", () => {
  it.each([
    [
      "container refusal",
      json({ error: "session_archived", message: "session is archived; unarchive it first" }, 409),
      { ok: false, error: "session_archived", message: "session is archived; unarchive it first" },
    ],
    ["empty error body", empty(500), { ok: false, message: "Server error (500)" }],
  ])("%s", async (_name, response, expected) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.ensureTerminal("s1", 0, true)).toEqual(expected);
  });

  it("reports a network failure", async () => {
    offline();
    expect(await api.ensureTerminal("s1")).toEqual({ ok: false, message: "offline" });
  });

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

    it("does not wait out a busy operation other than a launch", async () => {
      fetchSpy.mockResolvedValue(busy("stop"));
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });

    it("gives the busy error back once the budget is spent", async () => {
      fetchSpy.mockImplementation(async () => busy());
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      const calls = fetchSpy.mock.calls.length;
      await vi.advanceTimersByTimeAsync(60_000);
      expect(fetchSpy).toHaveBeenCalledTimes(calls);
    });

    // The budget bounds when retries start; a request already in flight is not aborted.
    it("starts no retry once slow busy responses have spent the budget", async () => {
      fetchSpy.mockImplementation(() => new Promise((resolve) => setTimeout(() => resolve(busy()), 20_000)));
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      expect(fetchSpy).toHaveBeenCalledTimes(2);
    });

    it("sends no request at or after the deadline", async () => {
      fetchSpy.mockImplementation(() => new Promise((resolve) => setTimeout(() => resolve(busy()), 29_900)));
      const result = api.ensureTerminal("s1");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(await result).toEqual({ ok: false, error: "lifecycle_busy", message: "busy" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });

    it("reports an abort that lands during the final wait", async () => {
      fetchSpy.mockImplementation(() => new Promise((resolve) => setTimeout(() => resolve(busy()), 29_900)));
      const controller = new AbortController();
      const result = api.ensureTerminal("s1", 0, false, controller.signal);
      await vi.advanceTimersByTimeAsync(29_950);
      controller.abort();
      await vi.advanceTimersByTimeAsync(5_000);
      expect(await result).toEqual({ ok: false, error: "aborted" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });

    it("reports an abort that lands during the body read", async () => {
      const controller = new AbortController();
      fetchSpy.mockResolvedValueOnce({
        ok: false,
        status: 409,
        json: () =>
          new Promise((_, reject) =>
            controller.signal.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError"))),
          ),
      } as Response);
      const result = api.ensureTerminal("s1", 0, false, controller.signal);
      await vi.advanceTimersByTimeAsync(0);
      controller.abort();
      expect(await result).toEqual({ ok: false, error: "aborted" });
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

    it("does not retry other refusals", async () => {
      fetchSpy.mockResolvedValueOnce(empty(500));
      expect(await api.ensureTerminal("s1")).toEqual({ ok: false, message: "Server error (500)" });
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    });
  });
});
describe("startSession", () => {
  it.each([
    [
      "archived refusal",
      json({ error: "session_archived", message: "session is archived; unarchive it first" }, 409),
      { ok: false, refused: true, message: "session is archived; unarchive it first" },
    ],
    [
      "trashed refusal",
      json({ error: "session_trashed", message: "session is in trash; restore it first" }, 409),
      { ok: false, refused: true, message: "session is in trash; restore it first" },
    ],
    [
      "restart failure",
      json({ error: "restart_failed", message: "boom" }, 500),
      { ok: false, refused: false, message: "boom" },
    ],
  ])("%s", async (_name, response, expected) => {
    fetchSpy.mockResolvedValueOnce(response);
    expect(await api.startSession("s1")).toEqual(expected);
  });
});
describe("acpDisable", () => {
  it("returns the updated terminal view", async () => {
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    expect(await api.acpDisable("s-1")).toEqual({
      ok: true,
      data: { session_id: "s-1", view: "terminal" },
    });
  });

  it("sends no body without a conversation or an expected plan", async () => {
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    await api.acpDisable("s-1");
    expect(lastCall().init?.body).toBeUndefined();
    expect(lastCall().init?.headers).toBeUndefined();
  });

  it("sends the expected plan alone when the server picks the conversation", async () => {
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    const expected = { context: "command_decides", reason: "command_selects_conversation" } as const;
    await api.acpDisable("s-1", undefined, expected);
    expect(lastCall().init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(lastCall().init?.body as string)).toEqual({ expected });
  });

  it("surfaces recovery guidance and the error code from a refusal", async () => {
    fetchSpy.mockResolvedValueOnce(
      new Response("Run set-session-id --store /path to pin the native store", {
        status: 409,
        headers: { "AoE-Error-Code": "conversation_not_bound" },
      }),
    );
    expect(await api.acpDisable("s-1", "continue")).toEqual({
      ok: false,
      message: "Run set-session-id --store /path to pin the native store",
      code: "conversation_not_bound",
    });
    expect(lastCall().init?.headers).toEqual({ "Content-Type": "application/json" });
  });

  it("returns a message-less failure for an empty or unreachable response", async () => {
    fetchSpy.mockResolvedValueOnce(empty(500));
    expect(await api.acpDisable("s-1")).toEqual({ ok: false });
    offline();
    expect(await api.acpDisable("s-1")).toEqual({ ok: false });
  });
});

describe("acpTerminalCheck", () => {
  it("returns the server message for a refused or unreachable check", async () => {
    fetchSpy.mockResolvedValueOnce(new Response("This Session isn't in Structured view", { status: 409 }));
    expect(await api.acpTerminalCheck("s-1")).toEqual({ ok: false, message: "This Session isn't in Structured view" });
    fetchSpy.mockResolvedValueOnce(empty(500));
    expect(await api.acpTerminalCheck("s-1")).toEqual({ ok: false });
    offline();
    expect(await api.acpTerminalCheck("s-1")).toEqual({ ok: false });
  });
});

it("forwards abort signals", async () => {
  const { signal } = new AbortController();
  fetchSpy.mockResolvedValueOnce(json({ results: [] }));
  await api.searchConversations("q", signal);
  expect(lastCall().init?.signal).toBe(signal);
  fetchSpy.mockResolvedValueOnce(json({}));
  await api.fetchContextPrimer("s1", 1, signal);
  expect(lastCall().init?.signal).toBe(signal);
});

it("pasteImage uploads raw base64 and returns the host path", async () => {
  fetchSpy.mockResolvedValueOnce(json({ path: "/wt/img.png" }));
  const file = new File(["hi"], "img.png", { type: "image/png" });
  expect(await api.pasteImage("s1", file, () => true)).toBe("/wt/img.png");
  expect(lastCall().url).toBe("/api/sessions/s1/paste-image");
  expect(bodyOf(lastCall().init)).toEqual({ mime_type: "image/png", data: btoa("hi") });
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
  const thrown = await api.pasteImage("s1", file, () => true).catch((e: unknown) => e);
  expect(thrown).toBeInstanceOf(api.PasteImageError);
  expect((thrown as InstanceType<typeof api.PasteImageError>).reason).toBe(reason);
});

it("pasteImage refuses an image over 5 MiB without reading or sending it", async () => {
  const file = new File([new Uint8Array(5 * 1024 * 1024 + 1)], "big.png", { type: "image/png" });
  const thrown = await api.pasteImage("s1", file, () => true).catch((e: unknown) => e);
  expect((thrown as InstanceType<typeof api.PasteImageError>).reason).toBe("too_large");
  expect(fetchSpy).not.toHaveBeenCalled();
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
  const pending = api.pasteImage("s1", file, () => !readOnly);
  readOnly = true;
  finish();
  expect(await pending).toBeNull();
  expect(fetchSpy).not.toHaveBeenCalled();
  readOnly = false;
  expect(fetchSpy).not.toHaveBeenCalled();
  fetchSpy.mockResolvedValueOnce(json({ path: "/wt/new.png" }));
  const fresh = api.pasteImage("s1", file, () => !readOnly);
  finish();
  expect(await fresh).toBe("/wt/new.png");
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

it("keeps a dispatched image upload result after write policy is revoked", async () => {
  vi.stubGlobal(
    "FileReader",
    class {
      result = "data:image/png;base64,aGk=";
      onload: (() => void) | null = null;
      readAsDataURL() {
        this.onload?.();
      }
    },
  );
  let readOnly = false;
  let finish!: (response: Response) => void;
  let started!: () => void;
  const dispatched = new Promise<void>((resolve) => {
    started = resolve;
  });
  fetchSpy.mockImplementationOnce(() => {
    started();
    return new Promise<Response>((resolve) => {
      finish = resolve;
    });
  });
  const file = new File(["hi"], "img.png", { type: "image/png" });
  const pending = api.pasteImage("s1", file, () => !readOnly);
  await dispatched;
  readOnly = true;
  finish(json({ path: "/wt/accepted.png" }));
  expect(await pending).toBe("/wt/accepted.png");
  expect(fetchSpy).toHaveBeenCalledTimes(1);
});

it("fetchSound returns the event's bytes", async () => {
  fetchSpy.mockResolvedValueOnce(new Response("bytes"));
  expect(new TextDecoder().decode((await api.fetchSound("idle"))!)).toBe("bytes");
  expect(lastCall().url).toBe("/api/sounds/idle");
});

describe("fetchCityHallBundle", () => {
  it("returns the TOML body", async () => {
    fetchSpy.mockResolvedValueOnce(new Response("schema_version = 1\n"));
    await expect(api.fetchCityHallBundle()).resolves.toBe("schema_version = 1\n");
    expect(fetchSpy).toHaveBeenCalledWith("/api/cityhall/bundle");
  });

  it.each([
    [json({ message: "disabled in CityHall client mode" }, 403), "disabled in CityHall client mode"],
    [new Response("<html>502</html>", { status: 502 }), "Export failed (HTTP 502)"],
  ])("throws the server message or status", async (response, message) => {
    fetchSpy.mockResolvedValueOnce(response);
    await expect(api.fetchCityHallBundle()).rejects.toThrow(message);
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

  it.each([
    [json({ message: "Server is in read-only mode" }, 403), "Server is in read-only mode"],
    [new Response("<html>502</html>", { status: 502 }), "Could not load logs (HTTP 502)"],
  ])("throws the server message or status", async (response, message) => {
    fetchSpy.mockResolvedValueOnce(response);
    await expect(api.fetchLogs(500)).rejects.toThrow(message);
  });
});

describe("installAcpAgent", () => {
  it("POSTs and returns the parsed body", async () => {
    const body = { session_id: "s-1", package: "p", success: true, exit_code: 0, stdout: "", stderr: "" };
    fetchSpy.mockResolvedValueOnce(json(body));
    expect(await api.installAcpAgent("weird/id")).toEqual(body);
    expect(lastCall()).toMatchObject({ url: "/api/sessions/weird%2Fid/acp/install-agent", init: { method: "POST" } });
  });

  it.each([
    ["server message", json({ error: "install_disabled", message: "Installing is off." }, 403), "Installing is off."],
    ["error code", json({ error: "install_disabled" }, 403), "install_disabled"],
    ["status fallback", new Response("boom", { status: 500 }), "Server returned 500"],
    ["invalid 2xx body", new Response("not json"), "invalid or empty response"],
  ])("throws on %s", async (_name, response, message) => {
    fetchSpy.mockResolvedValueOnce(response);
    await expect(api.installAcpAgent("s-1")).rejects.toThrow(message);
  });
});

describe("project mutations", () => {
  const calls: [string, () => Promise<{ ok: boolean; error?: string }>][] = [
    ["createProject", () => api.createProject({ path: "/p", scope: "global", profile: "default" })],
    ["deleteProject", () => api.deleteProject("p", { scope: "global" })],
    ["updateProject", () => api.updateProject("p", { scope: "global" }, { default_base_branch: "x" })],
  ];

  it.each(calls)("%s maps JSON, text, and network errors", async (_name, call) => {
    fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify({ message: "dup" }), { status: 409 }));
    expect(await call()).toEqual({ ok: false, error: "dup" });
    fetchSpy.mockResolvedValueOnce(new Response("boom", { status: 500 }));
    expect(await call()).toEqual({ ok: false, error: "boom" });
    fetchSpy.mockResolvedValueOnce(empty(500));
    expect(await call()).toEqual({ ok: false, error: "Server error (500)" });
    offline();
    expect(await call()).toEqual({ ok: false, error: "offline" });
  });
});

describe("fetchProfileAgents", () => {
  it.each([
    ["a list", () => json([{ id: "claude" }]), [{ id: "claude" }]],
    ["an unknown profile", () => json({ error: "profile_not_found", message: "no" }, 404), "profile_not_found"],
    ["another 404", () => json({ error: "not_found" }, 404), null],
    ["a 404 without JSON", () => new Response("gone", { status: 404 }), null],
    ["a server error", () => json({ error: "profile_not_found" }, 500), null],
  ])("reads %s", async (_name, respond, result) => {
    fetchSpy.mockResolvedValueOnce(respond());
    expect(await api.fetchProfileAgents("work")).toEqual(result);
    expect(lastCall().url).toBe("/api/agents?profile=work");
  });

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

  it("is null for fetchAgents when the profile is unknown", async () => {
    fetchSpy.mockResolvedValueOnce(json({ error: "profile_not_found" }, 404));
    expect(await api.fetchAgents("work")).toBeNull();
  });
});

describe("fetchSandboxImageStatus", () => {
  it.each([
    ["the default image, cached", undefined, {}, "/api/sandbox/image-status"],
    [
      "an image, fresh",
      "ghcr.io/x/sb:1",
      { fresh: true },
      "/api/sandbox/image-status?image=ghcr.io%2Fx%2Fsb%3A1&fresh=true",
    ],
    [
      "the launching profile's automatic image",
      undefined,
      { profile: "work" },
      "/api/sandbox/image-status?profile=work",
    ],
  ] as const)("asks for %s", async (_name, image, opts, url) => {
    fetchSpy.mockResolvedValueOnce(json({ state: "current" }));
    await api.fetchSandboxImageStatus(image, opts);
    expect(lastCall().url).toBe(url);
  });

  it("names a refusal such as an image that isn't configured", async () => {
    fetchSpy.mockResolvedValueOnce(json({ error: "unknown_image", message: "no" }, 400));
    expect(await api.fetchSandboxImageStatus("mine:latest")).toEqual({ error: "unknown_image" });
  });
});

describe("createSession errors", () => {
  const body = { path: "/repo", tool: "claude" } as CreateSessionRequest;

  it.each([
    [
      "full hooks trust",
      {
        error: "hooks_need_trust",
        message: "trust me",
        on_create: ["a"],
        on_launch: ["b"],
        on_destroy: ["c"],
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

  it.each([
    ["the body's reference", { reference: "body-ref" }, { "x-request-id": "header-ref" }, "body-ref"],
    ["the echoed request id without one", {}, { "x-request-id": "header-ref" }, "header-ref"],
  ])("keeps the failure's code, stage and %s", async (_label, extra, headers, reference) => {
    const failed = { error: "sandbox_unavailable", message: "Podman isn't running.", stage: "starting_container" };
    fetchSpy.mockResolvedValueOnce(new Response(JSON.stringify({ ...failed, ...extra }), { status: 400, headers }));
    expect((await api.createSession(body)).failure).toEqual({
      code: "sandbox_unavailable",
      message: "Podman isn't running.",
      stage: "starting_container",
      reference,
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

    it("answers every item with the error when the request itself fails", async () => {
      fetchSpy.mockResolvedValueOnce(
        new Response(JSON.stringify({ error: "read_only", message: "Read-only mode" }), { status: 403 }),
      );
      const results = await api.startSuggestions(items);
      expect(results.map((r) => r.kind)).toEqual(["error", "error"]);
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

    it("reports anything else as an error, including no answer", async () => {
      reply(500, { error: "boom", message: "server broke" });
      expect(await api.startSuggestion("acme.sugg", "i1")).toMatchObject({ kind: "error" });
      offline();
      expect(await api.startSuggestion("acme.sugg", "i1")).toMatchObject({
        kind: "error",
        error: "Network error: offline",
      });
    });
  });

  it("tells a 2xx with an unreadable body apart from a network error on suggestion requests", async () => {
    fetchSpy.mockResolvedValueOnce(new Response("<html>proxy</html>", { status: 200 }));
    expect(await api.refreshSuggestions()).toEqual({
      ok: false,
      error: "Unexpected response from the server. Reload to see the current state.",
      stale: false,
    });
    fetchSpy.mockResolvedValueOnce(new Response("", { status: 200 }));
    expect(await api.refreshSuggestions()).toEqual({ ok: true, data: undefined });
    offline();
    expect(await api.refreshSuggestions()).toMatchObject({ ok: false, error: "Network error: offline" });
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

  it("passkeysSupported needs both JSON parsers", () => {
    expect(api.passkeysSupported()).toBe(true);
    vi.stubGlobal("PublicKeyCredential", { parseRequestOptionsFromJSON: () => {} });
    expect(api.passkeysSupported()).toBe(false);
    vi.stubGlobal("PublicKeyCredential", undefined);
    expect(api.passkeysSupported()).toBe(false);
  });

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

  it("a dismissed prompt is cancelled and never reaches finish", async () => {
    fetchSpy.mockResolvedValueOnce(json({ transaction_id: "t1", options: getOptions }));
    get.mockRejectedValueOnce(new DOMException("denied", "NotAllowedError"));
    expect(await api.loginWithPasskey()).toEqual({ ok: false, cancelled: true });
    expect(fetchSpy).toHaveBeenCalledTimes(1);
  });

  it("maps start, finish and network failures", async () => {
    fetchSpy.mockResolvedValueOnce(json({ message: "no passkey" }, 404));
    expect(await api.loginWithPasskey()).toEqual({ ok: false, error: "no passkey" });

    fetchSpy.mockResolvedValueOnce(json({ transaction_id: "t1", options: getOptions }));
    get.mockResolvedValueOnce({ toJSON: () => ({}) });
    fetchSpy.mockResolvedValueOnce(empty(401));
    expect(await api.loginWithPasskey()).toEqual({ ok: false, error: "Passkey sign-in failed (401)" });

    offline();
    expect(await api.loginWithPasskey()).toEqual({ ok: false, error: "Network error" });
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

  it("listImportableSessions maps server and network errors", async () => {
    fetchSpy.mockResolvedValueOnce(json({ error: "agent_not_allowed", message: "denied" }, 403));
    expect(await api.listImportableSessions("pi")).toEqual({
      ok: false,
      error: "agent_not_allowed",
      message: "denied",
    });
    fetchSpy.mockResolvedValueOnce(empty(502));
    expect(await api.listImportableSessions("pi")).toEqual({
      ok: false,
      error: "server_error",
      message: "Server error (502)",
    });
    offline();
    expect(await api.listImportableSessions("pi")).toEqual({ ok: false, error: "network", message: "Network error" });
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

  it("renameSession keeps only string warnings", async () => {
    fetchSpy.mockResolvedValueOnce(runtimeJson({ ...session, outcome: { warnings: ["kept", 3, null] } }));
    expect(await api.renameSession("s1", "T")).toEqual({ ok: true, session, cursor, warnings: ["kept"] });
  });

  it.each([
    ["renameSession", () => api.renameSession("s1", "x")],
    ["smartRenameSession", () => api.smartRenameSession("s1")],
    ["attachSessionProject", () => api.attachSessionProject("s1", "p", { epoch: "boot" })],
  ])("%s surfaces the server message", async (_name, call) => {
    fetchSpy.mockResolvedValueOnce(json({ message: "running" }, 409));
    expect(await call()).toEqual({ ok: false, message: "running" });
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

it("resolveMcpConflict maps 409 to stale", async () => {
  fetchSpy.mockResolvedValueOnce(empty(409));
  expect(await api.resolveMcpConflict("n", "a", "native", "fp")).toBe("stale");
});

it("mcp mutations keep the status and message", async () => {
  fetchSpy.mockResolvedValueOnce(json({ message: "already exists" }, 409));
  expect(await api.createMcpServer("fs", { transport: "sse", url: "u", headers: [] })).toEqual({
    ok: false,
    error: "already exists",
    status: 409,
  });
  offline();
  expect(await api.deleteMcpServer("fs")).toEqual({ ok: false, error: "Network error: offline" });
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

  it("fetchPluginJob keeps the HTTP status on failure", async () => {
    fetchSpy.mockResolvedValueOnce(json({ message: "gone" }, 404));
    expect(await api.fetchPluginJob("j")).toEqual({ kind: "error", status: 404, message: "gone" });
    fetchSpy.mockResolvedValueOnce(json({}, 200));
    expect(await api.fetchPluginJob("j")).toEqual({
      kind: "error",
      status: 200,
      message: "Job status failed (HTTP 200).",
    });
    offline();
    expect(await api.fetchPluginJob("j")).toEqual({ kind: "error", status: 0, message: "Network error." });
  });
});

describe("telemetry pings", () => {
  it.each([
    ["reportTelemetrySeen", () => api.reportTelemetrySeen("web"), "/api/telemetry/seen", { surface: "web" }],
    [
      "reportAcpInteraction",
      () => api.reportAcpInteraction("prompt_queued"),
      "/api/telemetry/structured-interaction",
      { kind: "prompt_queued" },
    ],
  ])("%s POSTs fire-and-forget and swallows failures", (_name, call, url, body) => {
    fetchSpy.mockResolvedValueOnce(empty());
    call();
    expect(lastCall()).toMatchObject({ url, init: { method: "POST" } });
    expect(bodyOf(lastCall().init)).toMatchObject(body);
    offline();
    expect(call).not.toThrow();
  });

  it("reportTelemetrySeen includes the form factor", () => {
    fetchSpy.mockResolvedValueOnce(empty());
    api.reportTelemetrySeen("diff_panel");
    expect(bodyOf(lastCall().init)).toHaveProperty("form_factor");
  });
});

it.each([
  [{ build_flavor: "debug" }, true],
  [{ build_flavor: "release" }, false],
  [null, false],
  [undefined, false],
])("isDebugBuild(%o) is %s", (about, expected) => {
  expect(api.isDebugBuild(about as ServerAbout | null | undefined)).toBe(expected);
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

  it("caches a successful schema fetch and retries a failed one", async () => {
    fetchSpy.mockResolvedValueOnce(empty(503));
    expect(await api.getSettingsSchema()).toBeNull();
    fetchSpy.mockResolvedValueOnce(json(schema));
    expect(await api.getSettingsSchema()).toEqual(schema);
    expect(await api.getSettingsSchema()).toEqual(schema);
    expect(fetchSpy).toHaveBeenCalledTimes(2);
    expect(lastCall().url).toBe("/api/settings/schema");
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

  it("defers to the server when the schema is unavailable", async () => {
    fetchSpy.mockResolvedValueOnce(empty(503)).mockResolvedValueOnce(empty());
    expect(await api.updateProfileSettings("work", { hooks: {} })).toBe("committed");
    expect(fetchSpy).toHaveBeenCalledTimes(2);
    expect(lastCall().url).toBe("/api/profiles/work/settings");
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

  it.each(["sessions", "about", "projects"])(
    "passes the caller's AbortSignal to %s and settles abort as null",
    async (endpoint) => {
      const controller = new AbortController();
      fetchSpy.mockImplementationOnce(
        (_url, init) =>
          new Promise((_resolve, reject) => {
            expect(init?.signal).toBe(controller.signal);
            init!.signal!.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")), {
              once: true,
            });
          }),
      );
      const request =
        endpoint === "sessions"
          ? api.fetchSessions(controller.signal)
          : endpoint === "about"
            ? api.fetchAbout(controller.signal)
            : api.fetchProjects({ profile: "alpha" }, controller.signal);
      controller.abort();
      expect(await request).toBeNull();
    },
  );
});

describe("header-complete operations", () => {
  it.each([
    ["login", () => api.login("fixture"), { ok: true }],
    ["terminal", () => api.ensureTerminal("s1"), { ok: true }],
    ["summary", () => api.summarizeSession("s1"), { ok: true }],
    ["smart rename", () => api.smartRenameSession("s1"), { ok: true }],
    ["dismiss plugin update", () => api.dismissPluginUpdate("p", "fingerprint"), { kind: "ok" }],
    ["refused plugin action", () => api.invokePluginAction("p.action", "s1"), null, 403],
  ] as const)("settles %s without waiting for an open response body", async (_name, call, expected, status = 200) => {
    let controller!: ReadableStreamDefaultController<Uint8Array>;
    const stream = new ReadableStream<Uint8Array>({
      start(value) {
        controller = value;
      },
    });
    fetchSpy.mockResolvedValueOnce(new Response(stream, { status }));
    let timer!: ReturnType<typeof setTimeout>;
    const deadline = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => reject(new Error("Operation waited for an irrelevant body")), 1000);
    });
    try {
      expect(await Promise.race([call(), deadline])).toEqual(expected);
    } finally {
      clearTimeout(timer);
      controller.close();
    }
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
  it("lists target names and null when they can't be read", async () => {
    fetchSpy.mockResolvedValueOnce(json({ targets: ["claude-b"] }));
    expect(await api.fetchAccountTargets("s 1")).toEqual(["claude-b"]);
    expect(lastCall().url).toBe("/api/sessions/s%201/account-targets");

    expect(reportError).not.toHaveBeenCalled();

    fetchSpy.mockResolvedValueOnce(json({ error: "read_only" }, 403));
    expect(await api.fetchAccountTargets("s1")).toBeNull();
    expect(reportError).toHaveBeenCalledWith(expect.any(String), {
      level: "warn",
      target: "web.client.api",
      sessionId: "s1",
    });
  });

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

  it("is null on a non-2xx answer", async () => {
    fetchSpy.mockResolvedValueOnce(json({}, 404));
    expect(await api.fetchTaskOutput("s", "t")).toBeNull();
  });
});
