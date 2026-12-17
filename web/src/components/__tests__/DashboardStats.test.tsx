// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { Dashboard } from "../Dashboard";
import type { SessionResponse } from "../../lib/types";

function session(over: Partial<SessionResponse>): SessionResponse {
  return {
    id: "s",
    title: "t",
    project_path: "/repo",
    main_repo_path: "/repo",
    status: "Idle",
    archived_at: null,
    snoozed_until: null,
    trashed_at: null,
    ...over,
  } as SessionResponse;
}

function renderDashboard(sessions: SessionResponse[], onNewSession = vi.fn()) {
  return render(<Dashboard sessions={sessions} onNewSession={onNewSession} />);
}

describe("Dashboard empty state", () => {
  it("is one line with a New session button until a session exists, and never offers Clone URL", () => {
    const onNewSession = vi.fn();
    renderDashboard([], onNewSession);
    expect(screen.getByText("No sessions yet.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "New session" }));
    expect(onNewSession).toHaveBeenCalledOnce();
    expect(screen.queryByText("Docs")).toBeNull();
    expect(screen.queryByText("Clone URL")).toBeNull();
    cleanup();

    renderDashboard([session({ id: "a" })]);
    expect(screen.queryByText("No sessions yet.")).toBeNull();
    expect(screen.getByText("Docs")).toBeTruthy();
    expect(screen.queryByText("Clone URL")).toBeNull();
    cleanup();

    // Before the list answers, neither state shows, so a returning user sees no empty state flash.
    render(<Dashboard sessions={[]} sessionsLoaded={false} onNewSession={vi.fn()} />);
    expect(screen.queryByText("No sessions yet.")).toBeNull();
    expect(screen.queryByText("Docs")).toBeNull();
  });
});
