// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen } from "@testing-library/react";

import { OPEN_SESSION_EVENT } from "../../lib/sessionRoute";
import { reportError } from "../../lib/toastBus";
import type { SessionResponse } from "../../lib/types";
import { firstRequest, jsonResponse, makeSession, makeWorkspace, openRowMenu, stubFetch } from "./fixtures";

vi.mock("../../lib/toastBus", () => ({ reportError: vi.fn(), reportInfo: vi.fn() }));

const forkable = { view: "structured", acp_session_id: "acp-parent", acp_can_fork: true } as const;
const ws = (over: Partial<SessionResponse>) => makeWorkspace("w", [makeSession(over)]);

let fetchSpy: ReturnType<typeof stubFetch>;
beforeEach(() => {
  vi.mocked(reportError).mockClear();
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

  it("reports a refused fork create without opening a child session", async () => {
    const message = "The source session is no longer available to fork.";
    fetchSpy.mockResolvedValueOnce(jsonResponse({ message }, 409));
    const onOpenSession = vi.fn();
    window.addEventListener(OPEN_SESSION_EVENT, onOpenSession);
    try {
      openRowMenu(ws(forkable));
      fireEvent.click(screen.getByTestId("sidebar-context-menu-fork"));
      await vi.waitFor(() => expect(reportError).toHaveBeenCalledWith(message));
      expect(firstRequest(fetchSpy)).toMatchObject({ url: "/api/sessions", method: "POST" });
      expect(onOpenSession).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(OPEN_SESSION_EVENT, onOpenSession);
    }
  });
});
