// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { forgetCreatingSession, noteCreatingSession } from "../../lib/creatingSessions";
import type { SessionResponse } from "../../lib/types";
import { makeSession as baseSession } from "./fixtures";

vi.mock("../TerminalView", () => ({
  TerminalView: ({
    session,
    active,
    recoveryCurrent,
  }: {
    session: SessionResponse;
    active: boolean;
    recoveryCurrent: boolean;
  }) => (
    <div
      data-testid={`terminal-${session.id}`}
      data-active={String(active)}
      data-recovery-current={String(recoveryCurrent)}
    >
      {session.title}
    </div>
  ),
}));
import { TerminalSessionStack } from "../TerminalSessionStack";

afterEach(() => {
  cleanup();
  forgetCreatingSession("pending");
});

const makeSession = (id: string) => baseSession({ id, title: id, project_path: `/tmp/${id}`, status: "Running" });

describe("TerminalSessionStack", () => {
  it.each([true, false])(
    "shows a missing creating row without evicting retained terminals (persistent: %s)",
    async (persistent) => {
      noteCreatingSession("pending", { key: "key", waitingForUpdate: false, progress: null });
      const sessions = [makeSession("s1")];
      const ui = (id: string, missingCreating = false) => (
        <TerminalSessionStack
          readOnly={false}
          activeSessionId={id}
          missingCreating={missingCreating}
          sessions={sessions}
          persistent={persistent}
          maxPersistentTerminals={1}
        />
      );
      const { rerender } = render(ui("s1"));
      const terminal = screen.getByTestId("terminal-s1");
      await act(async () => {});
      rerender(ui("pending", true));
      expect(screen.getByTestId("creating-session")).toBeDefined();
      if (persistent) {
        expect(screen.getByTestId("terminal-s1")).toBe(terminal);
        expect(terminal.dataset.active).toBe("false");
        expect(terminal.parentElement?.getAttribute("aria-hidden")).toBe("true");
      } else {
        expect(screen.queryByTestId("terminal-s1")).toBeNull();
      }
      await act(async () => {});
      rerender(ui("s1"));
      if (persistent) expect(screen.getByTestId("terminal-s1")).toBe(terminal);
    },
  );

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

  it("only passes current recovery admission to matching live terminals", () => {
    const live = makeSession("live");
    const trashed = { ...makeSession("trashed"), trashed_at: "2026-01-01T00:00:00Z" };
    const props = { readOnly: false, sessions: [live, trashed], persistent: false };
    const { rerender } = render(
      <TerminalSessionStack {...props} activeSessionId="live" recoveryCurrentIds={["live"]} />,
    );
    expect(screen.getByTestId("terminal-live").dataset.recoveryCurrent).toBe("true");

    rerender(<TerminalSessionStack {...props} activeSessionId="live" recoveryCurrentIds={["trashed"]} />);
    expect(screen.getByTestId("terminal-live").dataset.recoveryCurrent).toBe("false");

    rerender(<TerminalSessionStack {...props} activeSessionId="trashed" recoveryCurrentIds={["trashed"]} />);
    expect(screen.queryByTestId("terminal-trashed")).toBeNull();
    expect(screen.getByTestId("acp-trashed-banner-trashed")).toBeDefined();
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
