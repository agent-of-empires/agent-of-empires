// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { SessionResponse } from "../../lib/types";
import { makeSession as baseSession } from "./fixtures";

vi.mock("../TerminalView", () => ({
  TerminalView: ({ session, active }: { session: SessionResponse; active: boolean }) => (
    <div data-testid={`terminal-${session.id}`} data-active={String(active)}>
      {session.title}
    </div>
  ),
}));
import { TerminalSessionStack } from "../TerminalSessionStack";

afterEach(() => {
  cleanup();
});

const makeSession = (id: string) => baseSession({ id, title: id, project_path: `/tmp/${id}`, status: "Running" });

describe("TerminalSessionStack", () => {
  it("shows a restore notice for a trashed session without mounting its terminal", async () => {
    const onRestoreTrashed = vi.fn(() => Promise.resolve(true));
    const trashed = { ...makeSession("s1"), trashed_at: "2026-01-01T00:00:00Z" };
    render(
      <TerminalSessionStack
        readOnly={false}
        activeSessionId="s1"
        sessions={[trashed]}
        persistent={true}
        onRestoreTrashed={onRestoreTrashed}
      />,
    );

    expect(screen.queryByTestId("terminal-s1")).toBeNull();
    expect(screen.getByTestId("acp-trashed-banner-s1").textContent).toContain("Restore it to open the terminal");
    fireEvent.click(screen.getByRole("button", { name: "Restore" }));
    expect(onRestoreTrashed).toHaveBeenCalledWith("s1");
  });

  it("hides Restore on a trashed session when the daemon is read-only", () => {
    const trashed = { ...makeSession("s1"), trashed_at: "2026-01-01T00:00:00Z" };
    render(
      <TerminalSessionStack
        readOnly={true}
        activeSessionId="s1"
        sessions={[trashed]}
        persistent={true}
        onRestoreTrashed={vi.fn()}
      />,
    );
    expect(screen.getByTestId("acp-trashed-banner-s1")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Restore" })).toBeNull();
  });
});
