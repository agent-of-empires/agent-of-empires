// A mocked structured-view session driven straight off the REST stubs, for the
// specs that push their own frames instead of using acpMock's replay socket.

import { expect, type Page } from "@playwright/test";
import { clickSidebarSession, openMobileSidebar } from "./sidebar";
import { sessionResponse } from "./sessions";
import { RUNTIME_PROTOCOL_VERSION } from "../../src/lib/generated/runtimeProtocol";
import { emptyAcpState } from "../../src/lib/acpTypes";
import { currentControlSnapshot } from "./acpControlSnapshot";

const BOOT_PATHS = [
  "settings",
  "themes",
  "agents",
  "profiles",
  "groups",
  "devices",
  "docker/status",
  "about",
  "system/update-status",
];
const OBJECT_PATHS = new Set(["settings", "docker/status", "about", "system/update-status"]);

/** Boot stubs plus one running structured-view session with an explicit current
 *  native receipt. Specs that replace the socket supply their own receipts. */
export async function mockStructuredSessionApis(page: Page, opts: { id: string; title: string; projectPath?: string }) {
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  for (const path of BOOT_PATHS) {
    await page.route(`**/api/${path}`, (r) => r.fulfill({ json: OBJECT_PATHS.has(path) ? {} : [] }));
  }
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() === "POST") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: [
          sessionResponse({
            id: opts.id,
            title: opts.title,
            project_path: opts.projectPath ?? `/tmp/${opts.title}`,
            group_path: "/tmp",
            status: "Running",
            view: "structured",
            acp_worker_state: "running",
            // With an Agent session, so the running Worker reads as ready rather than starting.
            acp_session_id: "acp-mock",
          }),
        ],
        workspace_ordering: [],
      },
    });
  });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await page.route("**/api/sessions/*/acp/**", (r) => r.fulfill({ json: {} }));
  await page.routeWebSocket(/\/sessions\/[^/]+\/ws(\?|$)/, () => {});
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (route) => {
    route.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
    route.send(JSON.stringify(currentControlSnapshot(emptyAcpState(), { ready: true })));
  });
}

/** Open the session from the mobile sidebar and wait for the structured view. */
export async function openStructuredViewFor(page: Page, title: string) {
  await page.goto("/");
  // A phone's home is the session list itself.
  await openMobileSidebar(page);
  await clickSidebarSession(page, title);
  await expect(page.getByTestId("structured-view-root")).toBeVisible({ timeout: 10_000 });
}
