// Session and server lifecycle against a real server: restart on attach, reconnects, peer edits, mode switch.

import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect } from "../helpers/liveTest";
import { listSessions, resolveAoeBinary, seedSessionViaAoeAdd, waitForView } from "../helpers/aoeServe";
import { startAcpSession } from "../helpers/acp";

// Raw tmux calls must use the harness socket; debug builds ignore TMUX_TMPDIR (#2608).
const tmux = (socket: string, ...args: string[]) => spawnSync("tmux", ["-S", socket, ...args]);
const tmuxHasSession = (socket: string, name: string) => tmux(socket, "has-session", "-t", name).status === 0;

test.describe("ensure_session restart flow", () => {
  const title = "e2e-restart";

  test("dead session is restarted by /ensure, live session stays alive", async ({ spawnServe }) => {
    const serve = await spawnServe({ seedFn: seedSessionViaAoeAdd({ title }) });
    const [session] = await listSessions(serve.baseUrl);
    const sessionId = session!.id;
    const tmuxName = `${serve.tmuxPrefix}${title}_${sessionId.slice(0, 8)}`;
    const ensure = async () => {
      const response = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/ensure`, { method: "POST" });
      const body = await response.text();
      expect(response.status, `POST /ensure returned ${response.status}: ${body}`).toBe(200);
      const result: unknown = JSON.parse(body);
      if (typeof result !== "object" || result === null || !("status" in result) || typeof result.status !== "string") {
        throw new Error(`POST /ensure returned an invalid status: ${body}`);
      }
      return result.status;
    };

    expect(session!.status).toBe("Stopped");
    expect(await ensure()).toBe("restarted");
    expect(tmuxHasSession(serve.tmuxSocket, tmuxName)).toBe(true);
    expect(tmux(serve.tmuxSocket, "kill-session", "-t", tmuxName).status).toBe(0);

    // Establish a real lost pane before checking Error recovery.
    await expect.poll(async () => (await listSessions(serve.baseUrl))[0]?.status, { timeout: 10_000 }).toBe("Error");
    expect(tmuxHasSession(serve.tmuxSocket, tmuxName)).toBe(false);
    expect(await ensure()).toBe("restarted");
    expect(tmuxHasSession(serve.tmuxSocket, tmuxName)).toBe(true);

    const hookBase = `/tmp/aoe-hooks-${process.getuid?.() ?? 0}`;
    const hookDir = `${hookBase}/${sessionId}`;
    mkdirSync(hookDir, { recursive: true });
    for (const dir of [hookBase, hookDir]) {
      try {
        chmodSync(dir, 0o700);
      } catch {
        // Not ours to chmod; the hook system would already be unusable.
      }
    }
    writeFileSync(join(hookDir, "status"), "idle");
    try {
      expect(await ensure()).toBe("alive");
      expect(await ensure()).toBe("alive");
      expect(tmux(serve.tmuxSocket, "kill-session", "-t", tmuxName).status).toBe(0);
      expect(await ensure()).toBe("restarted");
    } finally {
      rmSync(hookDir, { recursive: true, force: true });
    }
  });
});

test("SIGTERM surfaces the alert; restart() clears it and flashes reconnected", async ({ serve, page }) => {
  // Filter by text: an unrelated dnd-kit live region is also role=status.
  const alertBanner = page.getByRole("alert").filter({ hasText: /daemon unreachable/i });
  const reconnectedBanner = page.getByRole("status").filter({ hasText: /reconnected/i });
  await page.goto(serve.baseUrl, { waitUntil: "domcontentloaded" });
  // The first successful sessions poll must land before the kill, or "Reconnected" fires early.
  await page.waitForResponse(
    (r) => new URL(r.url()).pathname === "/api/sessions" && r.request().method() === "GET" && r.status() === 200,
    { timeout: 10_000 },
  );
  await expect(alertBanner).toBeHidden();
  await expect(reconnectedBanner).toBeHidden();

  // Kill separately from restart() so the 3s sessions poll can observe the outage.
  serve.proc.kill("SIGTERM");
  await expect(alertBanner).toBeVisible({ timeout: 8_000 });
  await serve.restart();
  await expect
    .poll(
      () =>
        fetch(`${serve.baseUrl}/api/about`).then(
          (r) => r.status,
          () => -1,
        ),
      { timeout: 10_000 },
    )
    .toBe(200);
  await expect(reconnectedBanner).toBeVisible({ timeout: 8_000 });
  // The flash dismisses itself after 3s.
  await expect(reconnectedBanner).toBeHidden({ timeout: 6_000 });
  await expect(alertBanner).toBeHidden();
});

test("peer rename surfaces within the watcher budget", async ({ page, spawnServe }) => {
  const serve = await spawnServe({ seedFn: seedSessionViaAoeAdd({ title: "peer-source" }) });
  await page.goto(`${serve.baseUrl}/`);
  await expect(page.getByText("peer-source")).toBeVisible({ timeout: 10_000 });

  const rename = spawnSync(resolveAoeBinary(), ["session", "rename", "peer-source", "-t", "peer-target"], {
    env: serve.env,
    stdio: "pipe",
  });
  expect(rename.status, rename.stderr.toString()).toBe(0);
  // The file watcher must beat the daemon's 2s status poll.
  await expect
    .poll(async () => (await listSessions(serve.baseUrl)).some((s) => s.title === "peer-target"), { timeout: 1_500 })
    .toBe(true);
  // The UI follows on its own 3s poll, so allow several cycles.
  await expect(page.getByText("peer-target")).toBeVisible({ timeout: 10_000 });
});

test("enabling structured view reaps owned panes and preserves an unverified tool", async ({ spawnServe }) => {
  // #1869: owned panes must not leave unreachable shells after the view switch.
  const title = "modeswitch";
  const { serve, sessionId } = await startAcpSession(spawnServe, { title, tool: "claude", managedClaude: true });
  let session!: Record<string, unknown>;
  // Native readiness can precede publication of the session-list snapshot.
  await expect
    .poll(
      async () => {
        session = (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)!;
        return session?.acp_session_id;
      },
      { timeout: 10_000 },
    )
    .toEqual(expect.stringMatching(/.+/));
  const acpSessionId = session.acp_session_id as string;
  const cwd = realpathSync(session.project_path as string);
  const transcriptDir = join(serve.home, ".claude", "projects", cwd.replace(/[^a-zA-Z0-9-]/g, "-"));
  mkdirSync(transcriptDir, { recursive: true });
  // The actual Native identity needs its transcript in the captured store for terminal handoff.
  writeFileSync(
    join(transcriptDir, `${acpSessionId}.jsonl`),
    `${JSON.stringify({
      type: "user",
      cwd,
      message: { role: "user", content: [{ type: "text", text: "owned-pane handoff" }] },
    })}\n`,
  );
  const disableRes = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp/disable`, { method: "POST" });
  const disableBody = await disableRes.text();
  expect(disableRes.ok, `POST /acp/disable returned ${disableRes.status}: ${disableBody}`).toBe(true);
  await waitForView(serve.baseUrl, sessionId, "terminal");

  const id8 = sessionId.slice(0, 8);
  const names = [
    `${serve.tmuxPrefix}${title}_${id8}`,
    `${serve.tmuxPrefix}term_${title}_${id8}`,
    `${serve.tmuxPrefix}tool_lazygit_${title}_${id8}`,
  ];
  const unverifiedTool = `${serve.tmuxPrefix}tool_unverified_${title}_${id8}`;
  const allNames = [...names, unverifiedTool];
  try {
    const removed = tmux(serve.tmuxSocket, "kill-session", "-t", names[0]!);
    expect(removed.status, removed.stderr.toString()).toBe(0);
    for (const [index, name] of allNames.entries()) {
      // Production stamps kind at creation; tool cleanup also requires the full owner identity.
      const args = [
        "new-session",
        "-d",
        "-s",
        name,
        "-x",
        "80",
        "-y",
        "24",
        "sleep",
        "600",
        ";",
        "set-option",
        "-t",
        `=${name}:`,
        "pane-base-index",
        "0",
        ";",
        "set-option",
        "-t",
        `=${name}:`,
        "@aoe_kind",
        ["agent", "term", "tool", "tool"][index]!,
      ];
      if (name === names[2]) {
        args.push(";", "set-option", "-t", `=${name}:`, "@aoe_tool_owner", JSON.stringify([sessionId, "lazygit"]));
      }
      const created = tmux(serve.tmuxSocket, ...args);
      expect(created.status, created.stderr.toString()).toBe(0);
      expect(tmuxHasSession(serve.tmuxSocket, name)).toBe(true);
    }

    const enableRes = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp/enable`, { method: "POST" });
    expect(enableRes.ok, await enableRes.clone().text()).toBeTruthy();
    const enableBody = (await enableRes.json()) as { session_id: string; view?: string };
    expect(enableBody.session_id).toBe(sessionId);
    expect(enableBody.view === "structured").toBe(true);

    // SIGTERM grace and tmux settling can outlast the response.
    for (const name of names) {
      await expect
        .poll(() => tmuxHasSession(serve.tmuxSocket, name), { timeout: 10_000, intervals: [100, 200, 400] })
        .toBe(false);
    }
    // A matching name and kind are not proof of tool ownership.
    expect(tmuxHasSession(serve.tmuxSocket, unverifiedTool)).toBe(true);
    await waitForView(serve.baseUrl, sessionId, "structured");
    // Killing tmux removes the poller that would settle a stale terminal status, so enable resets it.
    await expect
      .poll(async () => (await listSessions(serve.baseUrl)).find((s) => s.id === sessionId)?.status, {
        timeout: 10_000,
        intervals: [100, 200, 400],
      })
      .toBe("Idle");
  } finally {
    for (const name of allNames) tmux(serve.tmuxSocket, "kill-session", "-t", name);
  }
});
