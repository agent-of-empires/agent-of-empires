// @vitest-environment jsdom
import { expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import { emptyAcpState, type QueuedPrompt } from "../../lib/acpTypes";

const rows = vi.hoisted(() => ({ current: [] as QueuedPrompt[] }));
vi.mock("../../hooks/useAcpSession", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../hooks/useAcpSession")>();
  return {
    ...actual,
    useAcpSession: (...args: Parameters<typeof actual.useAcpSession>) => ({
      ...actual.useAcpSession(...args),
      state: { ...emptyAcpState(), queuedPrompts: rows.current },
    }),
  };
});

import { StructuredView } from "./StructuredView";

it.each([
  { name: "a row this browser still has to re-send", waiting: false, reconnects: true },
  { name: "a row waiting for an earlier message", waiting: true, reconnects: false },
])("while disconnected, says $name sends on reconnect: $reconnects", ({ waiting, reconnects }) => {
  rows.current = [{ id: "q1", text: "second", queuedAt: "2026-01-01T00:00:00Z", pending: true, waiting }];
  const { unmount } = render(
    <StructuredView
      sessionId="s1"
      acpWorkerState="running"
      tool="claude"
      archivedAt={null}
      snoozedUntil={null}
      fileRefSession={{ id: "s1", project_path: "/p", main_repo_path: null, workspace_repos: [] }}
    />,
  );
  const header = screen.getByTestId("queued-strip-header").textContent;
  expect(header?.includes("sends when this dashboard reconnects")).toBe(reconnects);
  unmount();
});
