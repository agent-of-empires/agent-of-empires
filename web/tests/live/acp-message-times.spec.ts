// Message times against a real server: rows keep the time their event was recorded across a
// reload and a daemon restart.

import { test, expect } from "../helpers/liveTest";
import { chunk, endTurn, postPrompt, script, startAcpSession } from "../helpers/acp";

type Row = { id: string; kind: string; at: string };

const rowsOf = async (baseUrl: string, sessionId: string): Promise<Row[]> => {
  const res = await fetch(`${baseUrl}/api/sessions/${sessionId}/acp/replay?view=rows`);
  return ((await res.json()) as { rows?: Row[] }).rows ?? [];
};

test("message times keep their recorded time across a reload and a restart", async ({ spawnServe }) => {
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "acp-message-times",
    fakeAcpScript: script(endTurn(chunk("hello back"))),
  });
  expect((await postPrompt(serve.baseUrl, sessionId, "hello")).status).toBe(202);
  await expect
    .poll(async () => (await rowsOf(serve.baseUrl, sessionId)).map((r) => r.kind), { timeout: 30_000 })
    .toEqual(expect.arrayContaining(["user_prompt", "message"]));
  const before = await rowsOf(serve.baseUrl, sessionId);
  const timeOf = (rows: Row[], id: string) => rows.find((r) => r.id === id)?.at;
  const ids = before.filter((r) => r.kind === "user_prompt" || r.kind === "message").map((r) => r.id);

  // Once the clock has moved on, a rebuild that stamped rows with its own clock would read differently.
  const newest = Math.max(...before.map((r) => Date.parse(r.at)));
  await expect.poll(() => Date.now() - newest, { timeout: 5_000 }).toBeGreaterThan(1_000);
  const reloaded = await rowsOf(serve.baseUrl, sessionId);
  await serve.restart();
  const restarted = await rowsOf(serve.baseUrl, sessionId);
  for (const id of ids) {
    expect(timeOf(reloaded, id)).toBe(timeOf(before, id));
    expect(timeOf(restarted, id)).toBe(timeOf(before, id));
  }
});
