// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { jsonResponse, makeSession, makeWorkspace, openRowMenu, renderRow, stubFetch } from "./fixtures";

const ws = (over: Partial<SessionResponse> = {}) => makeWorkspace("w1", [makeSession({ id: "sess-9", ...over })]);
const ATTACH_URL = "/api/sessions/sess-9/projects";

function attachOk(worker: string) {
  return {
    ...makeSession({ id: "sess-9" }),
    outcome: {
      attached: {
        name: "frontend",
        worktree_path: "/src/workspace/frontend",
        branch: "feature/abc",
        branch_created: true,
        moved_to: "/src/feature-abc-workspace-abcd1234",
      },
      warnings: [],
      worker: { status: worker },
    },
  };
}

let fetchSpy: ReturnType<typeof stubFetch>;
/** Answers the picker's fetches, and every attach POST with `attach()`. */
function mockAttach(attach: () => Response | Promise<Response>) {
  fetchSpy.mockImplementation(async (input) => {
    const url = String(input);
    if (url.includes(ATTACH_URL)) return attach();
    if (url.includes("/api/projects"))
      return jsonResponse([{ name: "frontend", path: "/src/frontend", pinned: false, scope: "global" }]);
    return jsonResponse(url.includes("/api/recent-projects") ? { projects: [] } : { sessions: [] });
  });
}
const attachCalls = () => fetchSpy.mock.calls.filter(([url]) => String(url).includes(ATTACH_URL));

beforeEach(() => {
  fetchSpy = stubFetch();
  mockAttach(() => jsonResponse(attachOk("restarted")));
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

async function submit(value: string | null, { reuseBranch = false } = {}) {
  openRowMenu(ws());
  fireEvent.click(screen.getByTestId("sidebar-context-menu-add-project"));
  await waitFor(() => expect(screen.queryByTestId("add-project-modal")).not.toBeNull());
  if (value != null) fireEvent.change(screen.getByTestId("add-project-modal-input"), { target: { value } });
  if (reuseBranch) fireEvent.click(screen.getByTestId("add-project-modal-attach-existing-branch"));
  fireEvent.click(screen.getByTestId("add-project-modal-submit"));
}

describe("SessionRow Add project entry", () => {
  it.each([
    // Running is decided by the server's turn probe; a 409 surfaces in the modal.
    ["a Running row", { status: "Running" }, {}, true],
    ["a read-only row", {}, { readOnly: true }, false],
    // The rest are refused by `attach_project::plan`.
    ["a scratch session", { scratch: true }, {}, false],
    ["a mid-create session", { status: "Creating" }, {}, false],
    ["an archived session", { archived_at: "2025-01-02T00:00:00Z" }, {}, false],
    ["a trashed session", { trashed_at: "2025-01-02T00:00:00Z" }, {}, false],
  ] as [string, Partial<SessionResponse>, { readOnly?: boolean }, boolean][])(
    "on %s: offered=%s",
    (_n, over, options, offered) => {
      openRowMenu(ws(over), options);
      expect(screen.queryByTestId("sidebar-context-menu-add-project") != null).toBe(offered);
      // The menu opened, so a hidden entry is the per-entry gate.
      expect(screen.queryByTestId("sidebar-context-menu")).not.toBeNull();
    },
  );
});

describe("AddProjectModal", () => {
  it.each([
    ["frontend", false],
    ["/src/frontend", true],
    ["/tmp/unlisted-project", false],
  ])("posts %j with attach_existing_branch=%s", async (project, reuseBranch) => {
    await submit(project, { reuseBranch });
    await waitFor(() => expect(attachCalls()).toHaveLength(1));
    const init = attachCalls()[0]![1] as RequestInit;
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body as string)).toEqual({ project, attach_existing_branch: reuseBranch });
  });

  it.each([
    ["keyCode 229", { key: "Enter", keyCode: 229 }],
    ["isComposing", { key: "Enter", isComposing: true }],
  ])("does not submit on Enter while an IME composes (%s)", async (_n, init) => {
    await submit(null);
    const input = screen.getByTestId("add-project-modal-input");
    fireEvent.change(input, { target: { value: "frontend" } });
    fireEvent.keyDown(input, init);
    await act(async () => {});
    expect(attachCalls()).toHaveLength(0);
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(attachCalls()).toHaveLength(1));
  });

  it("reads saved projects in the session profile, not the machine default", async () => {
    openRowMenu(ws({ profile: "work" }));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-add-project"));
    await screen.findByTitle("/src/frontend");
    const reads = fetchSpy.mock.calls.filter(([url]) => String(url).includes("/api/projects"));
    expect(reads.map(([url]) => String(url))).toEqual(["/api/projects?profile=work"]);
  });

  it("retains an unconfirmed result when the captured target is replaced before ACK", async () => {
    const response = Promise.withResolvers<Response>();
    const entered = Promise.withResolvers<void>();
    mockAttach(() => {
      entered.resolve();
      return response.promise;
    });
    const view = renderRow(ws());
    fireEvent.contextMenu(screen.getByTestId("sidebar-session-row"));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-more"));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-add-project"));
    fireEvent.change(screen.getByTestId("add-project-modal-input"), { target: { value: "frontend" } });
    fireEvent.click(screen.getByTestId("add-project-modal-submit"));
    await entered.promise;
    view.rerenderRow(ws({ id: "replacement", title: "replacement target" }));
    response.resolve(jsonResponse(attachOk("restarted")));
    await waitFor(() => expect(screen.getByTestId("add-project-modal-error").textContent).toContain("unconfirmed"));
    expect(screen.getByTestId("sidebar-session-row").textContent).toContain("replacement target");
    expect(screen.queryByTestId("add-project-modal-result")).toBeNull();
  });
});
