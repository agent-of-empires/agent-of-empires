// Settings › Suggestions: the retained auto start option round-trips through the
// confirmation dialog and the saved row summary.

import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";

const PRESET = {
  agent: "claude",
  view: "structured",
  worktree: true,
  sandbox: false,
  yolo: false,
  prompt: "/aoe-review {pr-number}",
};

async function openSettings(page: Page) {
  const snapshot = {
    providers: [
      {
        id: "gh",
        name: "GitHub",
        status: "ok",
        enabled: true,
        sources: [
          {
            criterion: "review-requested",
            label: "Review requests",
            description: "",
            enabled: true,
            variables: ["pr-number"],
          },
        ],
      },
    ],
    items: [],
    prefs: {
      homepage: true,
      sidebar: false,
      refresh_minutes: 15,
      show_source_ref: true,
      provider_order: ["gh"],
    },
  };
  const source = snapshot.providers[0]!.sources[0] as { auto_start?: unknown };
  const saves: Record<string, unknown>[] = [];
  await page.route(
    (url) => url.pathname === "/api/suggestions",
    (route) => route.fulfill({ json: snapshot }),
  );
  await page.route(
    (url) => url.pathname === "/api/suggestions/presets",
    (route) =>
      route.fulfill({
        json: {
          presets: [
            {
              provider_id: "gh",
              criterion: "review-requested",
              customized: false,
              preset: PRESET,
              defaults: PRESET,
            },
          ],
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/suggestions/mappings",
    (route) => route.fulfill({ json: { mappings: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/suggestions/auto-start",
    (route) => {
      const body = route.request().postDataJSON() as {
        enabled: boolean;
        cap: number;
        in_flight: number;
        retained: boolean;
      };
      saves.push(body);
      source.auto_start = body.enabled ? { cap: body.cap, in_flight: body.in_flight, retained: body.retained } : null;
      return route.fulfill({ json: { ok: true } });
    },
  );
  await page.goto("/settings/suggestions");
  return saves;
}

test("retained auto start counts finished Sessions until archived or trashed", async ({ page }) => {
  const saves = await openSettings(page);
  await page.getByRole("button", { name: "Edit Review requests" }).click();
  await page.getByRole("switch", { name: "Auto start", exact: true }).click();
  const dialog = page.getByRole("alertdialog", { name: "Turn on auto start" });
  await dialog.getByLabel("Count finished Sessions until archived or trashed").check();
  await dialog.getByRole("button", { name: "Turn on auto start" }).click();

  await expect
    .poll(() => saves[0])
    .toMatchObject({
      provider_id: "gh",
      criterion: "review-requested",
      enabled: true,
      cap: 3,
      in_flight: 3,
      retained: true,
    });

  await page.getByRole("button", { name: /^← Review requests$/ }).click();
  await expect(
    page.getByText(
      "Auto start · up to 3 per refresh, 3 in flight per Project, counting finished Sessions until archived or trashed",
    ),
  ).toBeVisible();
});
