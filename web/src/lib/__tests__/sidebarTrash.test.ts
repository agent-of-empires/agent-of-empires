// @vitest-environment jsdom

import { expect, it } from "vitest";
import type { SessionResponse } from "../types";
import { workspaceIsTrashed } from "../sidebarSort";
import { session, workspace as makeWorkspace } from "../../hooks/__tests__/fixtures";

const workspace = (sessions: SessionResponse[]) => makeWorkspace("w", "/repo", sessions);

it("workspaceIsTrashed only when every session is trashed (#2489)", () => {
  expect(workspaceIsTrashed(workspace([]))).toBe(false);
  expect(workspaceIsTrashed(workspace([session({ trashed_at: "x" })]))).toBe(true);
  expect(workspaceIsTrashed(workspace([session({ trashed_at: "x" }), session({ trashed_at: null })]))).toBe(false);
  expect(workspaceIsTrashed(workspace([session({ archived_at: "x" })]))).toBe(false);
});
