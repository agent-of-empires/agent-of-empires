// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { attachSessionProject, renameSession, setWorktreeName } from "../../lib/api";
import { trashSessions } from "../../lib/trashActions";
import { toastBus } from "../../lib/toastBus";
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
async function answer(button: string) {
  const target = await screen.findByRole("button", { name: button });
  expect(screen.getByRole("dialog").textContent).toContain(REASON);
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
  expect(await kept).toEqual({ ok: false, message: "Container kept, so nothing changed." });
  expect(bodies()).toHaveLength(1);
  expect(bodies()[0]).not.toHaveProperty("remove_container");

  vi.restoreAllMocks();
  fetchSpy.mockResolvedValueOnce(refusal()).mockResolvedValueOnce(reply({ ...makeSession({ id: "s1" }), outcome }));
  const removed = send();
  await answer("Remove container");
  expect((await removed).ok).toBe(true);
  expect(bodies()[2]).toEqual({ ...bodies()[1], remove_container: true });
});

it("asks once for all the Sessions of a bulk trash and moves only the worktrees left behind", async () => {
  const session = (id: string) => makeSession({ id, title: id, lifecycle_generation: 4, profile: "default" });
  const failed = { status: "failed", reason: REASON, container_removal_required: true };
  fetchSpy.mockImplementation(async (url, init) => {
    const id = String(url).split("/")[3]!;
    const consent = String(init?.body).includes("remove_container");
    const relocation = id === "free" || consent ? { status: "relocated" } : failed;
    return reply({ ...session(id), outcome: { relocation } });
  });
  const applySession = vi.fn();
  const done = trashSessions(["a", "free", "b"], { applySession, onError: vi.fn(), notify: null });
  await answer("Remove containers");
  expect(await done).toBe(true);
  const consented = fetchSpy.mock.calls.slice(3).map(([url]) => String(url));
  expect(consented).toEqual(["/api/sessions/a/trash", "/api/sessions/b/trash"]);
  expect(bodies()[3]).toEqual({
    kill_pane: true,
    expected_profile: "default",
    expected_generation: 4,
    remove_container: true,
  });
});

it.each([
  [
    "a move that still fails",
    () =>
      reply({
        ...makeSession({ id: "a", title: "a" }),
        outcome: { relocation: { status: "failed", reason: "The Daemon's text." } },
      }),
    "a is in the trash. The Daemon's text.",
  ],
  ["a refusal", () => reply({ message: "raw" }, 409), "so its worktree was not moved"],
  [
    "a lost answer",
    () => Promise.reject(new TypeError("raw")),
    "could not confirm whether the container of a was removed",
  ],
])("says after the consent what became of the container: %s", async (_name, second, text) => {
  const error = vi.fn();
  toastBus.handler = { error, info: vi.fn() } as unknown as typeof toastBus.handler;
  const relocation = { status: "failed", reason: REASON, container_removal_required: true };
  fetchSpy
    .mockResolvedValueOnce(reply({ ...makeSession({ id: "a", title: "a" }), outcome: { relocation } }))
    .mockImplementationOnce(async () => second());
  const done = trashSessions(["a"], { applySession: vi.fn(), onError: vi.fn(), notify: null });
  await answer("Remove container");
  await done;
  toastBus.handler = null;
  expect(error).toHaveBeenCalledTimes(1);
  expect(error.mock.calls[0]![0]).toContain(text);
});
