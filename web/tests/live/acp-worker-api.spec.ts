// Structured view workers: shutdown, the model default, custom agents.

import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect, type ServeHandle } from "../helpers/liveTest";
import { SYSTEMD_OFF, appDirFor, listSessions, resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";
import {
  openSession,
  postAcp,
  sessionIdByTitle,
  startAcpSession,
  waitForAcpReady,
  waitForStructuredView,
} from "../helpers/acp";

const expect2xx = (res: Response) => {
  expect(res.status).toBeGreaterThanOrEqual(200);
  expect(res.status).toBeLessThan(300);
};

const isStructured = async (baseUrl: string, sessionId: string) =>
  (await listSessions(baseUrl)).find((s) => s.id === sessionId)?.view === "structured";

async function seedNativeTranscript(serve: ServeHandle, sessionId: string) {
  let session: Awaited<ReturnType<typeof listSessions>>[number] | undefined;
  // The ACP socket proves the worker is ready; the list publishes its own snapshot.
  await expect
    .poll(
      async () => {
        session = (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId);
        return session?.acp_session_id;
      },
      { timeout: 15_000, message: "the session list publishes the Native conversation ID" },
    )
    .toMatch(/.+/);
  const nativeSessionId = session?.acp_session_id;
  if (typeof nativeSessionId !== "string" || !nativeSessionId || typeof session?.project_path !== "string")
    throw new Error("Cannot seed a Native transcript without the published conversation ID and project path");
  const cwd = realpathSync(session.project_path);
  const dir = join(serve.home, ".claude", "projects", cwd.replace(/[^a-zA-Z0-9-]/g, "-"));
  mkdirSync(dir, { recursive: true });
  const message = { role: "user", content: [{ type: "text", text: "view handoff" }] };
  writeFileSync(join(dir, `${nativeSessionId}.jsonl`), `${JSON.stringify({ type: "user", cwd, message })}\n`);
  return nativeSessionId;
}

test("view switch round-trips between tmux and structured view", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "acp-view",
    tool: "claude",
    managedClaude: true,
  });
  const nativeSessionId = await seedNativeTranscript(serve, sessionId);
  const disable = await postAcp(serve.baseUrl, sessionId, "/disable");
  expect(disable.ok, await disable.text()).toBeTruthy();
  expect(await isStructured(serve.baseUrl, sessionId)).toBeFalsy();

  const spawnBeforeEnable = await postAcp(serve.baseUrl, sessionId, "/spawn", {});
  expect(spawnBeforeEnable.status).toBe(409);
  expect(((await spawnBeforeEnable.json()) as { error?: string }).error).toBe("not_structured");

  // Each switch is checked twice (idempotence); the list poll allows only cache scheduling latency.
  for (const [path, structured] of [
    ["/enable", true],
    ["/disable", false],
  ] as const) {
    const res = await postAcp(serve.baseUrl, sessionId, path);
    expect(res.ok, res.ok ? undefined : await res.text()).toBeTruthy();
    const body = (await res.json()) as { session_id: string; view?: string };
    if (structured) expect(body.session_id).toBe(sessionId);
    expect(body.view === "structured").toBe(structured);
    await expect
      .poll(() => isStructured(serve.baseUrl, sessionId), { timeout: 10_000, intervals: [100, 200, 400] })
      .toBe(structured);

    const again = await postAcp(serve.baseUrl, sessionId, path);
    expect(again.ok, again.ok ? undefined : await again.text()).toBeTruthy();
    expect(((await again.json()) as { view?: string }).view === "structured").toBe(structured);
    if (structured) {
      await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home);
      await expect
        .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)?.acp_session_id, {
          timeout: 10_000,
          intervals: [100, 200, 400],
        })
        .toBe(nativeSessionId);
    }
  }
});

test("DELETE /acp refuses terminal view and durably stops a structured worker", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "acp-shutdown",
    tool: "claude",
    managedClaude: true,
    seedFn: ({ env }) => {
      env.AOE_LOG_LEVEL = "debug";
    },
  });
  const nativeSessionId = await seedNativeTranscript(serve, sessionId);
  expect((await postAcp(serve.baseUrl, sessionId, "/disable")).ok).toBeTruthy();
  const shutdown = () => fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp`, { method: "DELETE" });
  expect((await shutdown()).status).toBe(409);
  expect(await isStructured(serve.baseUrl, sessionId)).toBeFalsy();

  expect((await postAcp(serve.baseUrl, sessionId, "/enable")).ok).toBeTruthy();
  await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home);
  await expect
    .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId), {
      timeout: 15_000,
      message: "structured view publishes the same Native conversation ID",
    })
    .toMatchObject({ view: "structured", acp_session_id: nativeSessionId });
  expect((await shutdown()).status).toBe(204);

  const stoppedState = async () => {
    const session = (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId);
    return { view: session?.view, status: session?.status, worker: session?.acp_worker_state };
  };
  const stopped = { view: "structured", status: "Stopped", worker: "absent" };
  await expect.poll(stoppedState).toEqual(stopped);

  // User stop survives daemon reconstruction; only an explicit start may resume it.
  await serve.restart();
  await expect.poll(stoppedState).toEqual(stopped);
  expect((await shutdown()).status).toBe(204);
  await expect.poll(stoppedState).toEqual(stopped);

  const start = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/start`, { method: "POST" });
  expect(start.ok, `explicit Start: ${start.status} ${await start.text()}`).toBeTruthy();
  await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home);
  await expect
    .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)?.acp_session_id)
    .toBe(nativeSessionId);
  expect((await shutdown()).status).toBe(204);
  await expect.poll(stoppedState).toEqual(stopped);
});

test.describe("config options", () => {
  // #5909: the picker saves to the Session's profile; what the profile inherits stays inherited.
  test("the model picker's checkbox saves the picked model as the Agent's default", async ({ spawnServe, page }) => {
    const title = "config-pickers-default";
    const serve = await spawnServe({ acp: true, seedFn: seedSessionViaAoeAdd({ title, tool: "claude" }) });
    const sessionId = await sessionIdByTitle(serve.baseUrl, title);
    const profile = (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)!.profile as string;
    expect2xx(
      await fetch(`${serve.baseUrl}/api/settings?layer=machine`, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ acp: { acp_defaults: { claude: { effort: "high" } } } }),
      }),
    );
    // Apply the inherited effort on launch, rather than racing the settings write with startup.
    expect((await postAcp(serve.baseUrl, sessionId, "/enable")).ok).toBeTruthy();
    await waitForAcpReady(serve.baseUrl, sessionId, 30_000, serve.home);
    await openSession(page, serve, sessionId);
    await waitForStructuredView(page);
    const effort = page.getByRole("radiogroup", { name: "Reasoning Effort" });
    await expect(effort.getByRole("radio", { name: "High" })).toHaveAttribute("aria-checked", "true");
    const picker = page.getByTestId("config-option-model");
    await expect(picker).toContainText("Claude Opus 4.7");
    await picker.click();
    await page.getByTestId("config-option-model-value-claude-sonnet-4-6").click();
    await expect(picker).toContainText("Claude Sonnet 4.6");
    await expect(effort.getByRole("radio", { name: "High" })).toHaveAttribute("aria-checked", "true");
    await effort.getByRole("radio", { name: "Low" }).click();
    await expect(effort.getByRole("radio", { name: "Low" })).toHaveAttribute("aria-checked", "true");
    await expect(picker).toContainText("Claude Sonnet 4.6");
    await picker.click();
    const box = page.getByRole("menuitemcheckbox", { name: "Default for new Claude Code Sessions in Structured view" });
    await expect(box).toHaveAttribute("aria-checked", "false");
    await expect(box).not.toHaveAttribute("aria-disabled", "true");
    await box.click();
    await expect(page.getByText(/is now the default for new Claude Code Sessions in Structured view/)).toBeVisible();

    const read = async (path: string) => (await (await fetch(`${serve.baseUrl}${path}`)).json()).acp.acp_defaults;
    expect(await read(`/api/profiles/${encodeURIComponent(profile)}/settings`)).toEqual({
      claude: { model: "claude-sonnet-4-6" },
    });
    expect((await read(`/api/settings?profile=${encodeURIComponent(profile)}`)).claude).toMatchObject({
      model: "claude-sonnet-4-6",
      effort: "high",
    });
    await picker.click();
    await expect(box).toHaveAttribute("aria-checked", "true");
  });
});

test("custom agent with agent_acp_cmd runs in structured view", async ({ spawnServe }) => {
  // #1579: only a custom agent with agent_acp_cmd is structured-capable; the server downgrades the other.
  const serve = await spawnServe({
    seedFn: ({ home, xdg }) => {
      const appDir = appDirFor(home, xdg, resolveAoeBinary());
      mkdirSync(appDir, { recursive: true });
      writeFileSync(
        join(appDir, "config.toml"),
        `[session.custom_agents]\n"oc-acp" = "true"\n"oc-terminal" = "true"\n\n[session.agent_acp_cmd]\n"oc-acp" = "true acp"\n\n${SYSTEMD_OFF}`,
      );
    },
  });

  const agentsRes = await fetch(`${serve.baseUrl}/api/agents`);
  expect(agentsRes.ok).toBeTruthy();
  const agents = (await agentsRes.json()) as Array<{ name: string; acp_capable: boolean }>;

  for (const [tool, capable] of [
    ["oc-acp", true],
    ["oc-terminal", false],
  ] as const) {
    const agent = agents.find((a) => a.name === tool);
    expect(agent, `${tool} missing from /api/agents`).toBeTruthy();
    expect(agent!.acp_capable).toBe(capable);

    const res = await fetch(`${serve.baseUrl}/api/sessions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path: "", tool, title: `${tool}-custom`, view: "structured", scratch: true }),
    });
    expect(res.ok, `POST /api/sessions failed: ${res.status} ${await res.clone().text()}`).toBeTruthy();
    const json = await res.json();
    const session = (json.session ?? json) as Record<string, unknown>;
    expect(session.view === "structured").toBe(capable);
    expect(session.acp_capable).toBe(capable);
  }
});
