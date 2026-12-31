// Structured view transcript and composer against a real server: attachments, file links, compaction.

import type { Page } from "@playwright/test";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import type { TranscriptRow } from "../../src/lib/acpTypes";
import { test, expect } from "../helpers/liveTest";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { fakeAcpScriptPath, resolveAoeBinary } from "../helpers/aoeServe";
import { commitAll, initWorkingRepo, writeFiles } from "../helpers/gitFixture";
import {
  HOLD,
  chunk,
  endTurn,
  openStructuredView,
  postAcp,
  postPrompt,
  releaseTurn,
  replayFrames,
  replayJson,
  script,
  sessionIdByTitle,
  spawnAcpAgentAndWait,
  startAcpSession,
  waitForStructuredView,
} from "../helpers/acp";

const MOD = process.platform === "darwin" ? "Meta" : "Control";
// A valid 1x1 PNG; its magic bytes satisfy the server's attachment sniff.
const PNG_1X1_B64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const IMAGE_CAPABLE = { promptCapabilities: { image: true } };

function aoeAdd(env: NodeJS.ProcessEnv, projectDir: string, title: string) {
  const res = spawnSync(resolveAoeBinary(), ["add", projectDir, "-t", title, "-c", "fake-agent", "--structured-view"], {
    env,
  });
  if (res.status !== 0)
    throw new Error(`aoe add ${title} failed: status=${res.status} stderr=${res.stderr?.toString() ?? "<none>"}`);
}

const expect2xx = (res: Response) => {
  expect(res.status).toBeGreaterThanOrEqual(200);
  expect(res.status).toBeLessThan(300);
};

test("original Native partial tool output survives a correlated prompt failure until its real terminal", async ({
  page,
  spawnServe,
}, testInfo) => {
  const toolId = "original-native-open-tool";
  const partial = "NATIVE_PARTIAL_TOOL_OUTPUT";
  const final = "NATIVE_REAL_TERMINAL_OUTPUT";
  const failure = "NATIVE_LOCAL_REQUEST_FAILURE";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "native-partial-tool-custody",
    fakeAcpScript: script(
      {
        updates: [
          {
            sessionUpdate: "tool_call",
            toolCallId: toolId,
            title: "printf native-stream",
            kind: "execute",
            status: "in_progress",
            rawInput: { command: "printf native-stream" },
          },
          {
            sessionUpdate: "tool_call_update",
            toolCallId: toolId,
            status: "in_progress",
            content: [{ type: "content", content: { type: "text", text: partial } }],
          },
        ],
        error: { code: -32603, message: failure },
      },
      endTurn({
        sessionUpdate: "tool_call_update",
        toolCallId: toolId,
        status: "completed",
        content: [{ type: "content", content: { type: "text", text: final } }],
      }),
    ),
  });
  await openStructuredView(page, serve, sessionId);
  await postPrompt(serve.baseUrl, sessionId, "start the original tool");
  await expect
    .poll(async () => {
      const frames = JSON.stringify(await replayFrames(serve.baseUrl, sessionId));
      return (
        frames.includes(failure) && frames.includes("prompt_failed") && frames.includes('"reason":"prompt_rejected"')
      );
    })
    .toBe(true);
  const toolRows = async () => {
    const response = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp/replay?view=rows&since=0`);
    expect2xx(response);
    const replay = (await response.json()) as { rows: TranscriptRow[] };
    return replay.rows.filter((row) => row.tool_call_id === toolId);
  };
  const expectPartial = async () => {
    await expect(page.getByText(partial, { exact: true }).first()).toBeVisible();
    const rows = await toolRows();
    expect(rows.map((row) => row.kind)).toEqual(["tool_start"]);
    expect(rows[0]?.output).toEqual([{ kind: "text", text: partial }]);
  };
  await expectPartial();
  await page.reload();
  await expectPartial();
  await page.screenshot({ path: testInfo.outputPath("native-partial-after-local-failure.png"), fullPage: true });
  await page.getByRole("button", { name: /printf native-stream/ }).click();
  await postPrompt(serve.baseUrl, sessionId, "finish the same original tool explicitly");
  await expect(page.getByText(final, { exact: true }).first()).toBeVisible();
  await expect(page.getByText(partial, { exact: true })).toHaveCount(0);
  expect((await toolRows()).map((row) => row.kind)).toEqual(["tool_start", "tool_complete"]);
  await page.screenshot({ path: testInfo.outputPath("native-real-tool-terminal.png"), fullPage: true });
});

test("structured view prompt carries an image attachment end to end", async ({ spawnServe }) => {
  // #1000, #965
  const { serve, sessionId } = await startAcpSession(spawnServe, { title: "acp-attach", fakeAcpScript: IMAGE_CAPABLE });
  await expect
    .poll(async () =>
      (
        (await replayFrames(serve.baseUrl, sessionId)) as { event?: { PromptCapabilities?: { image: boolean } } }[]
      ).some(({ event }) => event?.PromptCapabilities?.image === true),
    )
    .toBe(true);
  const prompt = (text: string, attachment: object) =>
    postAcp(serve.baseUrl, sessionId, "/prompt", { text, attachments: [attachment] });

  const response = await prompt("what is in this image?", {
    kind: "image",
    mime_type: "image/png",
    data: PNG_1X1_B64,
    name: "shot.png",
  });
  expect(response.status).toBeGreaterThanOrEqual(200);
  expect(response.status, await response.text()).toBeLessThan(300);

  // The persisted UserPromptSent carries a metadata-only ref to the stored blob.
  const attachment = async () =>
    (
      (await replayFrames(serve.baseUrl, sessionId)) as {
        event?: { UserPromptSent?: { attachments?: { id: string; kind: string }[] } };
      }[]
    )
      .map((f) => f.event?.UserPromptSent?.attachments?.[0])
      .find(Boolean);
  await expect.poll(async () => (await attachment())?.kind ?? null).toBe("image");
  const blobRes = await fetch(`${serve.baseUrl}/api/sessions/${sessionId}/acp/attachments/${(await attachment())!.id}`);
  expect(blobRes.status).toBe(200);
  expect(blobRes.headers.get("content-type")).toContain("image/png");
  expect(Array.from(new Uint8Array(await blobRes.arrayBuffer()).slice(0, 4))).toEqual([0x89, 0x50, 0x4e, 0x47]);

  // Text bytes labelled image/png fail the magic-byte sniff.
  const spoof = Buffer.from("<svg>not an image</svg>").toString("base64");
  expect((await prompt("sneaky", { kind: "image", mime_type: "image/png", data: spoof, name: "x.png" })).status).toBe(
    400,
  );
});

test("a file that the agent cannot take inline reaches it as a path in the worktree", async ({ page, spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, { title: "any-file", fakeAcpScript: IMAGE_CAPABLE });
  await openStructuredView(page, serve, sessionId);
  await expect(page.getByRole("button", { name: "Attach files" })).toBeEnabled({ timeout: 30_000 });
  const file = { name: "Q3 figures.xlsx", mimeType: "application/zip", buffer: Buffer.from("cells") };
  await page.locator('input[type="file"]').setInputFiles(file);
  await page.getByRole("button", { name: "Send message" }).click();

  const agentLog = () => readFileSync(join(serve.home, "fake-acp.log"), "utf8");
  await expect.poll(agentLog).toContain('"type":"resource_link"');
  const path = fileURLToPath(/"uri":"(file:[^"]+)"/.exec(agentLog())![1]!);
  expect(readFileSync(path, "utf8")).toBe("cells");

  // From the stored transcript.
  await page.reload();
  const download = page.waitForEvent("download");
  await page.getByRole("button", { name: file.name }).click();
  expect((await download).suggestedFilename()).toBe(file.name);

  // The Session runs in the user's own checkout, which stays.
  expect2xx(await fetch(`${serve.baseUrl}/api/sessions/${sessionId}`, { method: "DELETE" }));
  await expect.poll(() => existsSync(path)).toBe(false);
});

test("staged composer image survives session switch and reload", async ({ page, spawnServe }) => {
  // #2493: staged attachments persist like text drafts across the per-session remount.
  const serve = await spawnServe({
    acp: true,
    fakeAcpScript: IMAGE_CAPABLE,
  });
  aoeAdd(serve.env, initWorkingRepo(join(serve.home, "project-a"), serve.env).path, "draft-source");
  aoeAdd(serve.env, initWorkingRepo(join(serve.home, "project-b"), serve.env).path, "draft-target");
  const source = await sessionIdByTitle(serve.baseUrl, "draft-source");
  const target = await sessionIdByTitle(serve.baseUrl, "draft-target");
  await spawnAcpAgentAndWait(serve.baseUrl, source, 30_000, serve.home);
  await spawnAcpAgentAndWait(serve.baseUrl, target, 30_000, serve.home);

  await openStructuredView(page, serve, source);
  // Attach stays disabled until the agent's image capability arrives.
  await expect(page.getByRole("button", { name: /Attach files/ })).toBeEnabled({ timeout: 30_000 });
  await page.locator('input[type="file"]').setInputFiles({
    name: "shot.png",
    mimeType: "image/png",
    buffer: Buffer.from(PNG_1X1_B64, "base64"),
  });
  const chip = page.getByRole("img", { name: "shot.png" });
  await expect(chip).toBeVisible({ timeout: 10_000 });

  const palette = page.getByRole("dialog", { name: "Command palette" });
  const switchTo = async (title: string, id: string) => {
    await page.keyboard.press(`${MOD}+K`);
    await expect(palette).toBeVisible({ timeout: 5_000 });
    await palette.getByPlaceholder("Search actions, sessions, settings…").fill(title);
    await palette.getByText(title).first().click();
    await expect(page).toHaveURL(new RegExp(`/session/${id}`), { timeout: 10_000 });
    await waitForStructuredView(page);
  };
  await switchTo("draft-target", target);
  await expect(chip).toHaveCount(0);
  await switchTo("draft-source", source);
  await expect(chip).toBeVisible({ timeout: 10_000 });
  await waitForCommittedDraft(page);
  await page.reload();
  await waitForStructuredView(page);
  await expect(chip).toBeVisible({ timeout: 10_000 });
});

// Reload only after the draft is committed to IndexedDB, not merely shown as a chip.
async function waitForCommittedDraft(page: Page): Promise<void> {
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          new Promise<number>((resolve, reject) => {
            const open = indexedDB.open("aoe-composer-attachments-v2");
            open.onerror = () => reject(open.error);
            open.onsuccess = () => {
              const db = open.result;
              if (!db.objectStoreNames.contains("drafts")) {
                db.close();
                resolve(0);
                return;
              }
              const count = db.transaction("drafts").objectStore("drafts").count();
              count.onsuccess = () => {
                db.close();
                resolve(count.result);
              };
            };
          }),
      ),
    )
    .toBeGreaterThan(0);
}

test("structured view transcript file links open in-app, scroll to cited line, and render out-of-repo paths as inert text", async ({
  page,
  spawnServe,
}) => {
  // #1718, #1809, #1810, #2587. Line 80 of a fully rewritten file is virtualized below the fold.
  const sentinel = "TARGET_SENTINEL_424242";
  const lines = Array.from({ length: 100 }, (_, i) => `export const v${i} = ${i};`);
  const serve = await spawnServe({
    acp: true,
    // Rewritten in seedFn once the project path is known.
    fakeAcpScript: script(),
    seedFn: ({ home, env }) => {
      const projectDir = initWorkingRepo(join(home, "project"), env).path;
      writeFiles(projectDir, {
        "src/a.ts": "export const a = 1;\n",
        "src/b.ts": "export const unchangedConst = 42;\n",
        "src/long.ts": lines.join("\n") + "\n",
      });
      commitAll(projectDir, "baseline", env);
      writeFiles(projectDir, {
        "src/a.ts": "export const a = 11;\n",
        "src/long.ts":
          lines.map((l, i) => (i === 79 ? `export const ${sentinel} = ${i};` : `${l} // edited`)).join("\n") + "\n",
      });
      // project_path is the working tree, so absolute links under it resolve to repo files.
      const text = `See [a.ts](${projectDir}/src/a.ts:1), [b.ts](${projectDir}/src/b.ts:1), [deep](${projectDir}/src/long.ts:80) and [missing](/tmp/aoe-1718-not-a-repo/missing.ts:1).`;
      writeFileSync(fakeAcpScriptPath(home), JSON.stringify(script(endTurn(chunk(text)))));
    },
  });
  aoeAdd(serve.env, join(serve.home, "project"), "acp-filelink");
  const sessionId = await sessionIdByTitle(serve.baseUrl, "acp-filelink");
  await spawnAcpAgentAndWait(serve.baseUrl, sessionId);
  await openStructuredView(page, serve, sessionId);
  expect2xx(await postPrompt(serve.baseUrl, sessionId, "show me the file"));

  const sessionUrl = new RegExp(`/session/${sessionId}`);
  await expect(page.locator("span.acp-inert-path", { hasText: "missing" })).toBeVisible({ timeout: 15_000 });
  await expect(page.getByRole("link", { name: "missing" })).toHaveCount(0);
  await expect(page).toHaveURL(sessionUrl);

  const links: [string, RegExp][] = [
    ["a.ts", /export const a = 11/],
    // Only visible if the viewer scrolled to the cited line.
    ["deep", new RegExp(sentinel)],
    // No diff against base, so the full-file fallback renders.
    ["b.ts", /export const unchangedConst = 42/],
  ];
  for (const [name, content] of links) {
    if (name !== "a.ts") await page.getByRole("button", { name: "Back to terminal" }).click();
    const link = page.getByRole("link", { name });
    await expect(link).toBeVisible();
    await link.click();
    await expect(page.getByText(content).first()).toBeVisible({ timeout: 10_000 });
    await expect(page).toHaveURL(sessionUrl);
  }
});

test("the spinner names the compaction phase and hides the force-end hatch", async ({ page, spawnServe }) => {
  // #3219: /compact is silent for minutes; it must not look wedged, offer a hatch that aborts it, or steer a follow-up.
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "acp-compaction-ui",
    fakeAcpScript: script(
      endTurn(chunk("Compacting..."), HOLD, chunk("\n\nCompacting completed.")),
      endTurn(chunk("answered after compaction")),
    ),
    extraEnv: { FAKE_ACP_STEERING: "1" },
  });
  await openStructuredView(page, serve, sessionId);
  // By form name: the accessible name changes while a turn runs.
  const composer = page.locator('textarea[name="input"]');
  // Started over REST to avoid the slash picker; the follow-up below uses the real composer.
  await postPrompt(serve.baseUrl, sessionId, "/compact");

  const spinner = page.getByTestId("acp-working-spinner");
  await expect(spinner).toContainText(/Compaction in progress/i, { timeout: 10_000 });
  await composer.fill("also check the tests");
  await page.getByRole("button", { name: "Send message into the current turn", exact: true }).click();
  await expect(page.getByRole("button", { name: /^also check the tests$/ })).toBeVisible({ timeout: 5_000 });
  await expect(spinner).toContainText(/Compaction in progress/i);
  await expect(page.getByText("answered after compaction")).toHaveCount(0);
  await expect(spinner).not.toContainText(/Waiting on model/i);
  await expect(page.getByRole("button", { name: /force end turn/i })).toHaveCount(0);

  releaseTurn(serve);
  await expect(page.getByText("Compacting completed.")).toBeVisible({ timeout: 15_000 });
  await expect(page.getByText("answered after compaction")).toBeVisible({ timeout: 15_000 });
  const json = await replayJson(serve.baseUrl, sessionId);
  expect(json).toContain("ConversationCompactionStarted");
  expect(json).not.toContain("steered: also check the tests");
});
