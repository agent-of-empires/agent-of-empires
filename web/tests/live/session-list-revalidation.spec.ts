// The polled session list against a real daemon and Chromium's real HTTP cache. Mocked specs cannot cover this:
// `page.route` bypasses the cache, so a 304 never reaches the page there.

import { test, expect, bootDashboard } from "../helpers/liveTest";
import { listSessions, seedSessionViaAoeAdd } from "../helpers/aoeServe";

interface Read {
  status: number;
  etag: string | null;
  epoch: string | null;
  revision: string | null;
  titles: string[];
  trashedCount: number;
}

test("a conditional list read keeps its cached body and cursor, then sees the change", async ({ page, spawnServe }) => {
  const serve = await spawnServe({ seedFn: seedSessionViaAoeAdd({ title: "revalidate-me" }) });
  const [session] = await listSessions(serve.baseUrl);
  await bootDashboard(page, serve);

  const conditional: Array<{ ifNoneMatch: string | undefined; bodyBytes: number }> = [];
  page.on("response", async (res) => {
    if (!res.url().endsWith("/api/sessions?state=untrashed")) return;
    conditional.push({
      ifNoneMatch: (await res.request().allHeaders())["if-none-match"],
      bodyBytes: (await res.request().sizes()).responseBodySize,
    });
  });

  const read = () =>
    page.evaluate(async (): Promise<Read> => {
      const res = await fetch("/api/sessions?state=untrashed");
      const body = (await res.json()) as { sessions: Array<{ title: string }>; trashed_count: number };
      return {
        status: res.status,
        etag: res.headers.get("etag"),
        epoch: res.headers.get("aoe-runtime-epoch"),
        revision: res.headers.get("aoe-runtime-revision"),
        titles: body.sessions.map((s) => s.title),
        trashedCount: body.trashed_count,
      };
    });

  const first = await read();
  expect(first.etag).toBeTruthy();
  expect(first.titles).toEqual(["revalidate-me"]);

  // The browser, not the test, adds If-None-Match. Playwright reports a revalidated response as 200, so the 304 shows
  // as an empty wire body, while the page still gets the stored body and cursor.
  conditional.length = 0;
  const again = await read();
  await expect.poll(() => conditional.some((c) => c.ifNoneMatch === first.etag && c.bodyBytes === 0)).toBe(true);
  expect(again).toEqual({ ...first, status: 200 });
  expect(again.epoch).toBeTruthy();
  expect(again.revision).toMatch(/^\d+$/);

  const trash = await page.evaluate(
    async ({ id, epoch }) =>
      (
        await fetch(`/api/sessions/${id}/trash`, {
          method: "POST",
          headers: { "content-type": "application/json", "aoe-runtime-epoch": epoch! },
          body: JSON.stringify({ kill_pane: true }),
        })
      ).status,
    { id: session!.id, epoch: first.epoch },
  );
  expect(trash).toBe(200);

  const changed = await read();
  expect(changed.etag).not.toBe(first.etag);
  expect(BigInt(changed.revision!)).toBeGreaterThan(BigInt(first.revision!));
  expect(changed.titles).toEqual([]);
  expect(changed.trashedCount).toBe(1);
});
