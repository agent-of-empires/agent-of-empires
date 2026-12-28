// @vitest-environment jsdom
// The Session menu's managed-session actions dispatch to the triage hook.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { firstRequest, makeSession, makeWorkspace, openRowMenu, stubFetch } from "./fixtures";

const PAST = "2026-01-01T00:00:00Z";
const managed = () => makeWorkspace("w", [makeSession({ parent_session_id: "manager" })]);

let fetchSpy: ReturnType<typeof stubFetch>;
beforeEach(() => {
  fetchSpy = stubFetch();
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("Session menu managed-session actions", () => {
  it("labels each sibling in the picker and toggles only the one picked", async () => {
    const ws = makeWorkspace("w", [
      makeSession({ id: "a", title: "alpha", parent_session_id: "manager" }),
      makeSession({ id: "b", title: "beta", parent_session_id: "manager", ignored_at: PAST }),
    ]);
    // (picker index, its own label, the flag the PATCH must carry)
    const cases: [number, string, boolean][] = [
      [0, "not ignored", true],
      [1, "ignored", false],
    ];
    for (const [index, label, ignored] of cases) {
      openRowMenu(ws);
      fireEvent.click(screen.getByRole("button", { name: "Ignore managed session…" }));
      const targets = screen.getAllByTestId("sidebar-context-menu-ignore-target");
      expect(targets.map((target) => within(target).getByText(/^(not )?ignored$/).textContent)).toEqual([
        "not ignored",
        "ignored",
      ]);
      fireEvent.click(targets[index]!);
      await waitFor(() => expect(fetchSpy).toHaveBeenCalled());
      expect(firstRequest(fetchSpy), label).toEqual({
        url: `/api/sessions/${index === 0 ? "a" : "b"}/ignored`,
        method: "PATCH",
        body: { ignored },
      });
      cleanup();
      fetchSpy.mockClear();
    }
  });

  it.each<[string, Partial<SessionResponse>, string, { url: string; body: unknown }]>([
    ["hides a shown row", {}, "Hide", { url: "/api/sessions/s1/hidden", body: { hidden: true } }],
    [
      "unhides the Group that hides the row",
      { hidden: true, hidden_group: "old", group_path: "old/x" },
      "Unhide group",
      { url: "/api/groups/hide", body: { group: { profile: "default", path: "old" }, hidden: false } },
    ],
  ])("%s", async (_, over, label, request) => {
    openRowMenu(makeWorkspace("w", [makeSession(over)]));
    const hide = screen.getByTestId("sidebar-context-menu-hide");
    expect(hide.textContent).toContain(label);
    fireEvent.click(hide);
    await waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    expect(firstRequest(fetchSpy)).toEqual({ ...request, method: "PATCH" });
  });

  it("reclaims ownership of a managed row", async () => {
    openRowMenu(managed());
    fireEvent.click(screen.getByRole("button", { name: "Take ownership back" }));
    await waitFor(() => expect(fetchSpy).toHaveBeenCalled());
    expect(firstRequest(fetchSpy)).toEqual({
      url: "/api/sessions/s1/reclaim-ownership",
      method: "POST",
      body: { reclaim: true },
    });
  });
});
