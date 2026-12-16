// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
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

/** Three sessions with a keep-alive limit of 2, activated s1 then s2 so both stay mounted. */
async function mountThreeKeepingTwo() {
  const sessions = [makeSession("s1"), makeSession("s2"), makeSession("s3")];
  const activate = (id: string, limit: number) =>
    rerender(
      <TerminalSessionStack
        readOnly={false}
        activeSessionId={id}
        sessions={sessions}
        persistent={true}
        maxPersistentTerminals={limit}
      />,
    );
  const { rerender } = render(
    <TerminalSessionStack
      readOnly={false}
      activeSessionId="s1"
      sessions={sessions}
      persistent={true}
      maxPersistentTerminals={2}
    />,
  );
  await waitFor(() => {
    expect(screen.getByTestId("terminal-s1")).toBeDefined();
  });
  activate("s2", 2);
  await waitFor(() => {
    expect(screen.getByTestId("terminal-s1")).toBeDefined();
    expect(screen.getByTestId("terminal-s2")).toBeDefined();
  });
  return activate;
}

describe("TerminalSessionStack", () => {
  it("counts the configured limit as the total mounted terminal count", async () => {
    const activate = await mountThreeKeepingTwo();

    activate("s3", 2);
    await waitFor(() => {
      expect(screen.queryByTestId("terminal-s1")).toBeNull();
      expect(screen.getByTestId("terminal-s2").dataset.active).toBe("false");
      expect(screen.getByTestId("terminal-s3").dataset.active).toBe("true");
    });
  });

  it("never detaches a kept terminal when switching, which would reset its scroll to the top", async () => {
    const activate = await mountThreeKeepingTwo();
    const stack = screen.getByTestId("terminal-s1").parentElement!.parentElement!;
    const detached: Node[] = [];
    const record = (records: MutationRecord[]) => detached.push(...records.flatMap((r) => [...r.removedNodes]));
    const observer = new MutationObserver(record);
    observer.observe(stack, { childList: true });
    for (const id of ["s1", "s2", "s1"]) {
      activate(id, 2);
      await waitFor(() => expect(screen.getByTestId(`terminal-${id}`).dataset.active).toBe("true"));
      await act(async () => {});
    }

    record(observer.takeRecords());
    observer.disconnect();
    expect(detached).toEqual([]);
  });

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
