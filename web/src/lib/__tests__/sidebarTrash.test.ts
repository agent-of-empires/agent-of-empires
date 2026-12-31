// @vitest-environment jsdom

import { expect, it } from "vitest";
import type { SessionResponse, Workspace } from "../types";
import { workspaceIsTrashed } from "../sidebarSort";

function session(over: Partial<SessionResponse>): SessionResponse {
  return { id: "s", title: "t", archived_at: null, snoozed_until: null, trashed_at: null, ...over } as SessionResponse;
}

function workspace(sessions: SessionResponse[]): Workspace {
  return { id: "w", displayName: "w", sessions } as unknown as Workspace;
}

it("workspaceIsTrashed only when every session is trashed (#2489)", () => {
  expect(workspaceIsTrashed(workspace([]))).toBe(false);
  expect(workspaceIsTrashed(workspace([session({ trashed_at: "x" })]))).toBe(true);
  expect(workspaceIsTrashed(workspace([session({ trashed_at: "x" }), session({ trashed_at: null })]))).toBe(false);
  expect(workspaceIsTrashed(workspace([session({ archived_at: "x" })]))).toBe(false);
});
