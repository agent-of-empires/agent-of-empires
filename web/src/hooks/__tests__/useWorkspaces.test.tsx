// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { renderHook } from "@testing-library/react";

import { useWorkspaces } from "../useWorkspaces";
import type { SessionResponse } from "../../lib/types";
import { session } from "./fixtures";

const workspacesOf = (sessions: SessionResponse[]) => renderHook(() => useWorkspaces(sessions)).result.current;

describe("useWorkspaces", () => {
  it("collapses sessions on the same repo+branch into one workspace", () => {
    const [ws, ...rest] = workspacesOf([
      session({ id: "a", branch: "feat", main_repo_path: "/repo/" }),
      session({ id: "b", branch: "feat", main_repo_path: "/repo", tool: "codex" }),
    ]);
    expect(rest).toHaveLength(0);
    expect(ws!.sessions.map((s) => s.id).sort()).toEqual(["a", "b"]);
    expect(ws).toMatchObject({
      projectPath: "/repo",
      branch: "feat",
      agents: ["claude", "codex"],
      primaryAgent: "claude",
      displayName: "feat",
    });
  });

  it("gives each branch-less session its own workspace (#956)", () => {
    const sessions = ["a", "b"].map((id) => session({ id, main_repo_path: "/repo" }));
    expect(workspacesOf(sessions)).toHaveLength(2);
  });
});
