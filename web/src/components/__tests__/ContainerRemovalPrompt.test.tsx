// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { attachSessionProject, renameSession, setWorktreeName } from "../../lib/api";
import { trashSessions } from "../../lib/trashActions";
import { ContainerRemovalPrompt } from "../ContainerRemovalPrompt";
import { ANSWER_DELAY_MS } from "../dialogHooks";
import { makeSession } from "./fixtures";

const REASON = "That deletes the files the session wrote outside its mounted folders.";
const fetchSpy = vi.fn<typeof fetch>();
const bodies = () => fetchSpy.mock.calls.map(([, init]) => JSON.parse(String(init?.body)) as Record<string, unknown>);
const reply = (body: unknown, status = 200, headers = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "aoe-runtime-epoch": "boot", "aoe-runtime-revision": "7", ...headers },
  });

/** The dialog ignores an answer right after it opens. */
async function answer(button: string, reason = REASON) {
  const target = await screen.findByRole("button", { name: button });
  expect(screen.getByRole("dialog").textContent).toContain(reason);
  const now = performance.now();
  vi.spyOn(performance, "now").mockReturnValue(now + 2 * ANSWER_DELAY_MS);
  act(() => void fireEvent.click(target));
}

beforeEach(() => {
  fetchSpy.mockReset();
  vi.stubGlobal("fetch", fetchSpy);
  render(<ContainerRemovalPrompt />);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it.each([
  ["a rename", () => renameSession("s1", "T"), { warnings: [] }],
  ["a worktree name", () => setWorktreeName("s1", "n", false), { warnings: [] }],
  [
    "an attached project",
    () => attachSessionProject("s1", "/r", { epoch: "boot" }),
    { attached: { name: "r" }, worker: { status: "not_running" } },
  ],
])("sends %s again only with consent to remove the container", async (_name, send, outcome) => {
  const refusal = () => reply({ message: REASON }, 409, { "AoE-Error-Code": "container_removal_required" });
  fetchSpy.mockResolvedValueOnce(refusal());
  const kept = send();
  await answer("Keep container");
  expect(await kept).toMatchObject({ ok: false, message: "Container kept, so nothing changed." });
  expect(bodies()).toHaveLength(1);
  expect(bodies()[0]).not.toHaveProperty("remove_container");

  vi.restoreAllMocks();
  fetchSpy.mockResolvedValueOnce(refusal()).mockResolvedValueOnce(reply({ ...makeSession({ id: "s1" }), outcome }));
  const removed = send();
  await answer("Remove container");
  expect((await removed).ok).toBe(true);
  expect(bodies()[2]).toEqual({ ...bodies()[1], remove_container: true });
});

it.each([
  {
    code: "container_removal_required",
    button: "Remove container",
    consent: { remove_container: true },
    reason: "Removing the container deletes the files the session wrote outside its mounted folders.",
  },
  {
    code: "container_leave_required",
    button: "Leave container",
    consent: { leave_container: true },
    reason:
      "Files written outside mounted folders stay in the old container. If it is still running, its programs can keep changing the checkout.",
  },
])("warns before retrying a typed 409 for $code with an unusable body", async ({ code, button, consent, reason }) => {
  for (const body of [null, "not JSON", '{"message":', "{}", '{"message":42}', '{"message":""}', '{"message":"  "}']) {
    fetchSpy.mockClear();
    fetchSpy
      .mockResolvedValueOnce(new Response(body, { status: 409, headers: { "AoE-Error-Code": code } }))
      .mockResolvedValueOnce(reply({ ...makeSession({ id: "s1" }), outcome: { warnings: [] } }));
    const renamed = renameSession("s1", "T");
    await screen.findByText(reason);
    expect(bodies()).toEqual([{ title: "T" }]);

    await answer(button, reason);
    expect((await renamed).ok).toBe(true);
    expect(bodies()).toEqual([{ title: "T" }, { title: "T", ...consent }]);
    vi.restoreAllMocks();
  }
});

it.each(["container_removal_required", "container_leave_required"])(
  "does not ask for consent on a non-409 response tagged %s",
  async (code) => {
    fetchSpy.mockResolvedValueOnce(reply({ message: REASON }, 500, { "AoE-Error-Code": code }));
    const renamed = renameSession("s1", "T");
    await act(async () => {});
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(await renamed).toMatchObject({ ok: false, message: REASON });
    expect(bodies()).toEqual([{ title: "T" }]);
  },
);

it("says once, as information, that worktrees stay for their containers", async () => {
  const relocation = { status: "skipped", reason: "The worktree stays." };
  fetchSpy.mockImplementation(async () => reply({ ...makeSession({ id: "a" }), outcome: { relocation } }));
  const notify = { info: vi.fn(), error: vi.fn() };
  expect(await trashSessions(["a", "b"], { applySession: vi.fn(), onError: vi.fn(), notify })).toBe(true);
  expect(notify.info.mock.calls).toEqual([["The worktree stays."], ["Moved to trash"]]);
  expect(notify.error).not.toHaveBeenCalled();
});
