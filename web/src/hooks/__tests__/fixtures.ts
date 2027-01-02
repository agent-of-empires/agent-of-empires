// Session, workspace, and repo-group builders plus the matchMedia stub shared by the hook tests.

import { vi } from "vitest";
import type { ToastApi } from "../../lib/toastBus";
import type { RepoGroup, SessionResponse, Workspace } from "../../lib/types";

export function mockToastApi(overrides: Partial<ToastApi> = {}): ToastApi {
  return {
    push: vi.fn(),
    error: vi.fn(),
    info: vi.fn(),
    openLink: vi.fn(),
    action: vi.fn(),
    infoAction: vi.fn(() => vi.fn()),
    ...overrides,
  };
}

/** Replace `window.matchMedia` with a stub for `media`. */
export function stubMatchMedia(matches: boolean, media: string) {
  const legacy: Pick<MediaQueryList, "addListener" | "removeListener"> = {
    addListener(listener) {
      if (listener) mql.addEventListener("change", listener);
    },
    removeListener(listener) {
      if (listener) mql.removeEventListener("change", listener);
    },
  };
  const mql: MediaQueryList = Object.assign(new EventTarget(), { matches, media, onchange: null }, legacy);
  window.matchMedia = vi.fn(() => mql);
}

export function session(over: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id: "s1",
    title: "t",
    project_path: "/repo",
    artifact_dir: "/artifacts/s1",
    group_path: "/repo",
    tool: "claude",
    status: "Idle",
    dormant: false,
    yolo_mode: false,
    lifecycle_generation: 0,
    created_at: "2025-01-01T00:00:00Z",
    last_accessed_at: null,
    idle_entered_at: null,
    last_error: null,
    branch: null,
    main_repo_path: null,
    is_sandboxed: false,
    scratch: false,
    has_managed_worktree: false,
    has_terminal: true,
    profile: "default",
    cleanup_defaults: { delete_worktree: false, delete_branch: false, delete_sandbox: false, delete_to_trash: false },
    remote_owner: null,
    remote_owner_key: null,
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
    workspace_repos: [],
    ...over,
  };
}

export function workspace(
  id: string,
  projectPath: string,
  sessions: SessionResponse[],
  over: Partial<Workspace> = {},
): Workspace {
  return {
    id,
    branch: null,
    projectPath,
    displayName: id,
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions,
    ...over,
  };
}

export function repoGroup(over: Partial<RepoGroup> = {}): RepoGroup {
  return {
    id: "repo-1",
    repoPath: "/repo",
    displayName: "repo",
    remoteOwner: null,
    workspaces: [],
    status: "idle",
    collapsed: false,
    registeredProjects: [],
    ...over,
  } as RepoGroup;
}
