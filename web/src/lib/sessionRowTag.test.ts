import { describe, expect, it } from "vitest";

import { computeSessionRowTag } from "./sessionRowTag";
import type { SessionResponse, Workspace } from "./types";

function session(overrides: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id: "s1",
    title: "row title",
    project_path: "/repo",
    artifact_dir: "/tmp/artifacts/s1",
    group_path: "/repo",
    tool: "claude",
    status: "Idle",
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
    cleanup_defaults: {
      delete_worktree: false,
      delete_branch: false,
      delete_sandbox: false,
      delete_to_trash: true,
    },
    remote_owner: null,
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
    claude_fullscreen: false,
    workspace_repos: [],
    ...overrides,
  };
}

function workspace(overrides: Partial<Workspace> = {}, sessions = [session()]): Workspace {
  return {
    id: "w1",
    branch: null,
    projectPath: "/repo",
    displayName: "row title",
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions,
    ...overrides,
  };
}

describe("computeSessionRowTag", () => {
  it("uses the row's first session for profile and sandbox tags", () => {
    const ws = workspace({}, [session({ profile: "forit-backup", is_sandboxed: true })]);

    expect(computeSessionRowTag(ws, "profile")?.content).toBe("fb");
    expect(computeSessionRowTag(ws, "auto")?.content).toBe("fb");
    expect(computeSessionRowTag(ws, "sandbox")?.content).toBe("sb");
  });
});
