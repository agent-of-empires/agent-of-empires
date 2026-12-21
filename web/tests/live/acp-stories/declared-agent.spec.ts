// Banners for an Agent core does not know, driven by `_meta.aoe` primitives and the profile its plugin declares.

import { appendFileSync, chmodSync, copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { test, expect, type ServeOptions } from "../../helpers/liveTest";
import {
  chunk,
  openSession,
  openStructuredView,
  postAcp,
  script,
  seedAcpSession,
  startAcpSession,
  waitForReplayContains,
} from "../../helpers/acp";
import { appDirFor, resolveAoeBinary } from "../../helpers/aoeServe";

const MANIFEST = `id = "acme.zeta-runner"
name = "Zeta Runner"
version = "1.0.0"
api_version = 76

[[agent_integrations]]
tool = "zeta-runner"
display_name = "Zeta Runner"
command = "zeta-runner"

[agent_integrations.profile]
use_agent_wording = false
sign_in = { command = "zeta-runner login", api_key_env = "ZETA_RUNNER_KEY" }
startup_error_hints = [{ match = "fake backend unreachable", title = "The fake backend is down.", body = "Start it, then Retry." }]
`;

type SeedEnv = Parameters<NonNullable<ServeOptions["seedFn"]>>[0];

/** Installs the plugin declaring `zeta-runner`, runs that Agent on the fake ACP agent, and adds one Session of it. */
const seedDeclaredAgent =
  (title: string) =>
  ({ home, shimBin, xdg, env }: SeedEnv) => {
    const aoe = (...args: string[]) => {
      const res = spawnSync(resolveAoeBinary(), args, { env });
      if (res.status !== 0) throw new Error(`aoe ${args[0]} failed: ${res.stderr?.toString()}`);
    };
    const agent = join(shimBin, "zeta-runner");
    copyFileSync(join(shimBin, "claude-agent-acp"), agent);
    chmodSync(agent, 0o755);
    const config = join(appDirFor(home, xdg, resolveAoeBinary()), "config.toml");
    appendFileSync(config, `\n[session.agent_acp_cmd]\n"zeta-runner" = ${JSON.stringify(agent)}\n`);
    const plugin = join(home, "zeta-runner-plugin");
    mkdirSync(plugin);
    writeFileSync(join(plugin, "aoe-plugin.toml"), MANIFEST);
    aoe("plugin", "install", plugin, "--yes");
    const project = join(home, "project");
    mkdirSync(project);
    aoe("add", project, "-t", title, "--tool", "zeta-runner");
  };

/** A turn that sends `turn_error` and then fails, from an Agent whose proxy handles turn errors. */
const failingTurn = (turnError: object) => ({
  ...script({
    updates: [
      { ...chunk("Working."), _meta: { aoe: { v: 4, key: "turn-error-1", ephemeral: true, turn_error: turnError } } },
    ],
    error: { code: -32603, message: "Internal error" },
  }),
  proxy: { handles: ["ephemeral", "turn_error"] },
});

test("a rate_limit turn_error with no reset shows the declared wording, not the Agent's", async ({
  page,
  spawnServe,
}) => {
  const title = "declared-limit";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title,
    fakeAcpScript: failingTurn({ kind: "rate_limit", message: "Weekly quota spent" }),
    seedFn: seedDeclaredAgent(title),
  });
  await openStructuredView(page, serve, sessionId, "keep working on the task");
  await expect(page.getByTestId("usage-limit-banner")).toContainText("Zeta Runner usage limit reached", {
    timeout: 15_000,
  });
  // `use_agent_wording = false`: the default profile would quote "Weekly quota spent" here.
  await expect(page.getByTestId("usage-limit-reset")).toHaveText("No reset time was reported.");
});

test("an auth_required turn_error shows the sign-in steps the plugin declares", async ({ page, spawnServe }) => {
  const title = "declared-sign-in";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title,
    fakeAcpScript: failingTurn({ kind: "auth_required", message: "Sign in" }),
    seedFn: seedDeclaredAgent(title),
  });
  await openStructuredView(page, serve, sessionId, "do the task");
  const banner = page.getByTestId("startup-error-banner");
  await expect(banner).toContainText("isn't signed in", { timeout: 15_000 });
  await expect(banner).toContainText("zeta-runner login");
  await expect(banner).toContainText("ZETA_RUNNER_KEY");
});

test("a startup error matching a declared hint shows that hint", async ({ page, spawnServe }) => {
  const title = "declared-startup-hint";
  const { serve, sessionId } = await seedAcpSession(spawnServe, {
    title,
    fakeAcpScript: {
      ...script(),
      failOn: { method: "session/new", message: "fake backend unreachable", repeat: true },
    },
    seedFn: seedDeclaredAgent(title),
  });
  expect((await postAcp(serve.baseUrl, sessionId, "/enable")).ok).toBeTruthy();
  await waitForReplayContains(serve.baseUrl, sessionId, "fake backend unreachable");
  await openSession(page, serve, sessionId);
  await expect(page.getByTestId("startup-error-banner")).toContainText(
    "The fake backend is down. Start it, then Retry.",
    { timeout: 15_000 },
  );
});
