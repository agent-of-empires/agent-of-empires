import { currentWebBuildId } from "../../src/lib/webBuildId";
import { test, expect, bootDashboard } from "../helpers/liveTest";

type WatchCommit = { buildId: string; dashboardVersion: string | null };

test("served dashboard matches the daemon's web build without a stale-dashboard banner", async ({ page, serve }) => {
  await page.addInitScript(() => {
    type Hook = { memoizedState: unknown; next: Hook | null };
    type Fiber = {
      child: Fiber | null;
      sibling: Fiber | null;
      return: Fiber | null;
      memoizedState: Hook | null;
      memoizedProps: {
        about?: { refresh?: () => unknown; replaced?: unknown; dashboardVersion?: string | null };
      } | null;
    };
    function findWatch(fiber: Fiber | null): WatchCommit | undefined {
      for (; fiber; fiber = fiber.sibling) {
        const watch = fiber.memoizedProps?.about;
        if (typeof watch?.refresh === "function" && watch.dashboardVersion !== undefined) {
          for (let owner = fiber.return; owner; owner = owner.return) {
            for (let hook = owner.memoizedState; hook; hook = hook.next) {
              const callback = hook.memoizedState;
              if (!Array.isArray(callback) || callback[0] !== watch.refresh) continue;
              // useAboutWatch's useMemo immediately after refresh derives replaced from [about]. Its
              // committed dependency is the watch's actual answer, not the shell's bootstrap answer.
              const memo = hook.next?.memoizedState;
              if (!Array.isArray(memo) || memo[0] !== watch.replaced) continue;
              const buildId = memo[1]?.[0]?.web_build_id;
              if (typeof buildId === "string") return { buildId, dashboardVersion: watch.dashboardVersion };
            }
          }
        }
        const child = findWatch(fiber.child);
        if (child) return child;
      }
      return undefined;
    }

    const probe = window as Window & { __aboutWatchCommit?: WatchCommit };
    // Matching About data produces no banner to await. Observe its React commit without touching fetch or the app.
    Object.assign(probe, {
      __REACT_DEVTOOLS_GLOBAL_HOOK__: {
        supportsFiber: true,
        renderers: new Map(),
        inject: () => 1,
        onCommitFiberRoot: (_id: number, root: { current: Fiber }) => {
          probe.__aboutWatchCommit = findWatch(root.current);
        },
        onCommitFiberUnmount: () => {},
        onScheduleFiberRoot: () => {},
      },
    });
  });

  await bootDashboard(page, serve);
  const entries = await page.locator('script[type="module"][src]').evaluateAll((scripts) =>
    scripts.flatMap((script) => {
      const url = URL.parse((script as HTMLScriptElement).src);
      if (url?.origin !== location.origin) return [];
      const match = /^\/assets\/(index-[A-Za-z0-9_-]+\.js)$/.exec(url.pathname);
      return match ? [match[1]] : [];
    }),
  );
  expect(entries, "hashed dashboard module entries").toHaveLength(1);
  const parsedBuildId = await page.evaluate(currentWebBuildId, undefined);
  expect(parsedBuildId, "dashboard parser must recognize the served entry").toBe(entries[0]);

  await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
  const commit = await page.waitForFunction(
    () => (window as Window & { __aboutWatchCommit?: WatchCommit }).__aboutWatchCommit,
    undefined,
    { timeout: 15_000 },
  );
  expect(await commit.jsonValue()).toEqual({ buildId: entries[0], dashboardVersion: null });
  await expect(page.getByRole("status", { name: "Dashboard update available", exact: true })).toHaveCount(0);
});
