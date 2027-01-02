// Playwright fixtures for live-backend tests. Each fixture spawns an isolated
// `aoe serve` and stops it at teardown; `spawnServe` takes custom options.

import { closeSync, existsSync, fstatSync, openSync, readSync } from "node:fs";
import { join } from "node:path";
import { test as base, expect, type Page, type TestInfo } from "@playwright/test";
import { spawnAoeServe, type ServeHandle, type SpawnOptions } from "./aoeServe";
import { attachServeDiagnostics } from "./acp";
import { collectPageErrors } from "./pageErrors";
import { startCoverage, stopAndWriteCoverage } from "./coverageCapture";

declare global {
  interface Window {
    __reportCspViolation: (violation: string) => Promise<number>;
  }
}

export type ServeOptions = Omit<SpawnOptions, "workerIndex" | "parallelIndex">;

type LiveFixtures = {
  /** Spawn a server with custom options; every handle is stopped at teardown. */
  spawnServe: (opts?: ServeOptions) => Promise<ServeHandle>;
  serve: ServeHandle;
  /** `--auth=passphrase` without a session cookie, so LoginPage renders. */
  servePassphrase: ServeHandle;
  /** `--auth=passphrase` with a harness login; use `bootDashboard` to open it in the browser. */
  servePreauthed: ServeHandle;
  serveReadOnly: ServeHandle;
  /** `--auth=token`; `handle.authToken` holds the daemon-written token. */
  serveToken: ServeHandle;
  /** Structured view enabled against the default fake ACP agent. */
  serveAcp: ServeHandle;
  /** CSP violations reported by the page; the `page` fixture asserts it is empty at teardown. */
  cspViolations: string[];
};

/** Seed a harness-minted session cookie and device binding before navigation. */
export async function seedAuth(page: Page, handle: ServeHandle): Promise<void> {
  if (!handle.sessionCookie) return;
  const url = new URL(handle.baseUrl);
  await page.context().addCookies([
    {
      name: handle.sessionCookie.name,
      value: handle.sessionCookie.value,
      domain: url.hostname,
      path: "/",
      httpOnly: true,
      sameSite: "Strict",
    },
  ]);
  if (handle.deviceBindingSecret) {
    // Key must match `STORAGE_KEY` in web/src/lib/deviceBinding.ts, or the SPA mints a new secret and 401s.
    await page.addInitScript((s) => {
      try {
        window.localStorage.setItem("aoe_device_binding_secret_v1", s);
      } catch {
        // localStorage is unavailable on some origins.
      }
    }, handle.deviceBindingSecret);
  }
}

/** The cookie and device-binding headers the SPA's fetch interceptor adds. */
export function authHeaders(handle: ServeHandle): Record<string, string> {
  const out: Record<string, string> = {};
  if (handle.sessionCookie) out["Cookie"] = `${handle.sessionCookie.name}=${handle.sessionCookie.value}`;
  if (handle.deviceBindingSecret) out["X-Aoe-Device-Binding"] = handle.deviceBindingSecret;
  return out;
}

/** Confirm a real elevation prompt with this browser's bound login session. Does not replay the denied action. */
export async function confirmPassphraseElevation(page: Page, handle: ServeHandle): Promise<void> {
  const dialog = page.getByRole("dialog").filter({ hasText: "Confirm passphrase" });
  await expect(dialog).toBeVisible({ timeout: 5_000 });
  await dialog.locator('input[type="password"]').fill(handle.passphrase!);
  await dialog.getByRole("button", { name: "Confirm", exact: true }).click();
  await expect(dialog).toHaveCount(0, { timeout: 5_000 });
  const status = await page.evaluate(async () => (await fetch("/api/login/status")).json());
  expect(status).toMatchObject({ required: true, authenticated: true, elevated: true });
  expect(status.principal).not.toBe("local_owner");
}

/**
 * Authenticate the page and open the SPA at `/`, then route client-side: in passphrase mode a hard
 * navigation elsewhere carries no device-binding header and redirects to /login.
 */
export async function bootDashboard(page: Page, handle: ServeHandle, path = "/"): Promise<void> {
  await seedAuth(page, handle);
  // Listen before navigating; bootstrap's /api/about can resolve before goto settles.
  await Promise.all([
    page.waitForResponse((res) => res.url().endsWith("/api/about") && res.status() === 200, { timeout: 10_000 }),
    page.goto(handle.baseUrl),
  ]);
  if (path !== "/") {
    await page.evaluate((target) => {
      window.history.pushState({}, "", target);
      window.dispatchEvent(new PopStateEvent("popstate"));
    }, path);
  }
}

const SERVE_LOG_TAIL_BYTES = 64_000;

/** The tail of the server's stdout and stderr; a noisy log is never read whole. */
function readServeLog(home: string): string {
  const log = join(home, "serve.log");
  if (!existsSync(log)) return `no serve.log under ${home}`;
  try {
    const fd = openSync(log, "r");
    try {
      const size = fstatSync(fd).size;
      const length = Math.min(size, SERVE_LOG_TAIL_BYTES);
      const buffer = Buffer.alloc(length);
      readSync(fd, buffer, 0, length, size - length);
      return buffer.toString("utf8");
    } finally {
      closeSync(fd);
    }
  } catch (error) {
    return `could not read ${log}: ${error instanceof Error ? error.message : String(error)}`;
  }
}

async function attachServeLog(testInfo: TestInfo, body: string): Promise<void> {
  await testInfo.attach("serve.log", { body, contentType: "text/plain" });
}

export const test = base.extend<LiveFixtures>({
  spawnServe: async ({}, use, testInfo) => {
    const handles: Array<{ handle: ServeHandle; acp?: boolean }> = [];
    await use(async (opts = {}) => {
      const handle = await spawnAoeServe({
        ...opts,
        workerIndex: testInfo.workerIndex,
        parallelIndex: testInfo.parallelIndex,
      });
      handles.push({ handle, acp: opts.acp });
      return handle;
    });
    const testFailed = testInfo.status !== testInfo.expectedStatus;
    if (testFailed) {
      for (const { handle, acp } of handles) {
        if (acp) await attachServeDiagnostics(testInfo, handle).catch(() => {});
      }
    }
    // A successful stop() deletes HOME, so snapshot first; a failed stop() keeps it, so re-read for its shutdown output.
    const snapshots = handles.map(({ handle }) => readServeLog(handle.home));
    const results = await Promise.allSettled(handles.map(({ handle }) => handle.stop()));
    const errors = results.flatMap((r) => (r.status === "rejected" ? [r.reason] : []));
    if (testFailed || errors.length) {
      for (const [i, result] of results.entries()) {
        const log = result.status === "rejected" ? readServeLog(handles[i].handle.home) : snapshots[i];
        await attachServeLog(testInfo, log).catch(() => {});
      }
    }
    if (errors.length) throw new AggregateError(errors, "live server teardown failed");
  },
  serve: async ({ spawnServe }, use) => use(await spawnServe()),
  servePassphrase: async ({ spawnServe }, use) => use(await spawnServe({ authMode: "passphrase" })),
  servePreauthed: async ({ spawnServe }, use) =>
    use(await spawnServe({ authMode: "passphrase", preloginViaHarness: true })),
  serveToken: async ({ spawnServe }, use) => use(await spawnServe({ authMode: "token" })),
  serveReadOnly: async ({ spawnServe }, use) => use(await spawnServe({ readOnly: true })),
  serveAcp: async ({ spawnServe }, use) => use(await spawnServe({ acp: true })),
  cspViolations: async ({}, use) => use([]),
  page: async ({ page, cspViolations }, use, testInfo) => {
    const pageErrors = collectPageErrors(page);
    const started = await startCoverage(page);
    // The daemon sends a CSP on every response; a violation means the SPA broke it.
    // Reported to Node so it survives navigations and covers child frames.
    await page.exposeFunction("__reportCspViolation", (v: string) => cspViolations.push(v));
    await page.addInitScript(() => {
      document.addEventListener(
        "securitypolicyviolation",
        (ev) => {
          void window.__reportCspViolation(`${ev.violatedDirective} ${ev.blockedURI}`);
        },
        true,
      );
    });
    try {
      await use(page);
    } finally {
      await stopAndWriteCoverage(page, testInfo.titlePath.join(" > "), started);
    }
    // Flush the browser task queue: a violation event from the test's last action fires before this
    // macrotask, and its binding call reaches Node ahead of the evaluate response. A MessageChannel,
    // not setTimeout: specs that call `page.clock.install()` freeze timers.
    if (!page.isClosed()) {
      await page
        .evaluate(
          () =>
            new Promise<void>((resolve) => {
              const { port1, port2 } = new MessageChannel();
              port1.onmessage = () => resolve();
              port2.postMessage(0);
            }),
        )
        .catch(() => {});
    }
    expect(pageErrors, "uncaught page errors").toEqual([]);
    expect(cspViolations, "CSP violations").toEqual([]);
  },
});

export const recordedTest = test.extend({ video: "on" as const });

export { expect };
export type { ServeHandle };
