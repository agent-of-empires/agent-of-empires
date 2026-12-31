// The Default profile dropdown in Settings. Create, rename and delete are pinned in ProfileSelector.test.tsx.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import type { Page } from "@playwright/test";

interface ProfileState {
  name: string;
  is_default: boolean;
}

interface ProfileMockHandle {
  profiles: ProfileState[];
  defaultPatches: Array<{ name?: string }>;
}

async function installProfileMocks(page: Page, initial: string[] = ["main"]): Promise<ProfileMockHandle> {
  const handle: ProfileMockHandle = {
    profiles: initial.map((name, i) => ({ name, is_default: i === 0 })),
    defaultPatches: [],
  };

  // One profile-overridable session field puts the profile picker on the Session tab.
  await mockSettingsApis(page, {
    settings: () => ({ session: {} }),
    schema: [
      {
        section: "session",
        field: "yolo_mode_default",
        category: "Session",
        label: "YOLO Mode Default",
        description: "",
        widget: { kind: "toggle" },
        web_write: { policy: "allow" },
        profile_overridable: true,
        validation: { rule: "none" },
        advanced: false,
      },
    ],
  });

  await page.route(
    (url) => url.pathname === "/api/profiles",
    (route) => route.fulfill({ json: handle.profiles }),
  );
  await page.route(
    (url) => url.pathname === "/api/default-profile",
    (route) => {
      const body = route.request().postDataJSON() as { name?: string };
      handle.defaultPatches.push(body);
      for (const p of handle.profiles) p.is_default = p.name === body?.name;
      return route.fulfill({ json: { ok: true } });
    },
  );

  return handle;
}

async function openSessionSettings(page: Page) {
  await page.goto("/settings/defaults");
  await expect(page.getByTestId("settings-profile-picker")).toBeVisible();
}

test("set default profile via Default profile dropdown PATCHes /api/default-profile", async ({ page }) => {
  const handle = await installProfileMocks(page, ["main", "work"]);
  await openSessionSettings(page);

  const defaultSelect = page
    .locator("label", { hasText: /^Default profile$/ })
    .locator("..")
    .locator("select");
  await expect(defaultSelect).toHaveValue("main");
  await defaultSelect.selectOption("work");

  await expect.poll(() => handle.defaultPatches).toEqual([{ name: "work" }]);
  await expect(defaultSelect).toHaveValue("work");
});
