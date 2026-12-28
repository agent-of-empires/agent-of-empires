// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { firstRequest, makeSession, makeWorkspace, openRowMenu, stubFetch } from "./fixtures";

const forkable = { view: "structured", acp_session_id: "acp-parent", acp_can_fork: true } as const;
const ws = (over: Partial<SessionResponse>) => makeWorkspace("w", [makeSession(over)]);

let fetchSpy: ReturnType<typeof stubFetch>;
beforeEach(() => {
  fetchSpy = stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("SessionRow Fork session", () => {
  it("offers fork on a structured, fork-capable row and POSTs a structured create with fork_from", async () => {
    openRowMenu(ws({ ...forkable, project_path: "/repo", profile: "work", acp_session_id: "acp-parent-42" }));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-fork"));
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    expect(firstRequest(fetchSpy)).toEqual({
      url: "/api/sessions",
      method: "POST",
      body: {
        path: "/repo",
        tool: "claude",
        view: "structured",
        profile: "work",
        fork_from: "acp-parent-42",
        fork_source_id: "s1",
      },
    });
  });

  it("asks for a sandbox when the source has one, so the fork never lands on the host", async () => {
    openRowMenu(ws({ ...forkable, is_sandboxed: true }));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-fork"));
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    expect(firstRequest(fetchSpy).body).toMatchObject({ sandbox: true });
  });
});
