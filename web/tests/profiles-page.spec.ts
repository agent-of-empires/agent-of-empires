// Settings > Sessions > Profiles (/settings/profiles) against a stateful in-route store: the list and its default
// tag, New Profile, Make default, and the phone's list then detail, which the browser's Back and Forward and a resize
// keep on the right Profile. The rest is pinned in ProfilesSection.test.tsx.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";

interface ProfileState {
  name: string;
  is_default: boolean;
  description: string;
}

interface ProfilesPageMockHandle {
  profiles: ProfileState[];
  posts: Array<{ name?: string }>;
  defaultPatches: Array<{ name?: string }>;
  descriptionPatches: Array<{ profile: string; description?: string | null }>;
}

const nameOf = (url: string) => decodeURIComponent(new URL(url).pathname.split("/")[3] ?? "");

async function installProfilesPageMocks(page: Page, names: string[]): Promise<ProfilesPageMockHandle> {
  const handle: ProfilesPageMockHandle = {
    profiles: names.map((name, i) => ({ name, is_default: i === 0, description: "" })),
    posts: [],
    defaultPatches: [],
    descriptionPatches: [],
  };

  await mockSettingsApis(page);

  await page.route(
    (url) => url.pathname === "/api/profiles",
    (route) => {
      if (route.request().method() === "POST") {
        const body = route.request().postDataJSON() as { name?: string };
        handle.posts.push(body);
        if (body?.name) handle.profiles.push({ name: body.name, is_default: false, description: "" });
        return route.fulfill({ json: { ok: true } });
      }
      return route.fulfill({
        json: handle.profiles.map(({ name, is_default, description }) => ({ name, is_default, description })),
      });
    },
  );
  await page.route(
    (url) => /^\/api\/profiles\/[^/]+\/settings$/.test(url.pathname),
    (route) => {
      const name = nameOf(route.request().url());
      const profile = handle.profiles.find((p) => p.name === name);
      if (route.request().method() === "PATCH") {
        const body = route.request().postDataJSON() as { description?: string | null };
        handle.descriptionPatches.push({ profile: name, ...body });
        if (profile) profile.description = body.description ?? "";
        return route.fulfill({ json: { ok: true } });
      }
      return route.fulfill({ json: { description: profile?.description ?? "" } });
    },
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

const section = (page: Page) => page.getByTestId("profiles-section");
const list = (page: Page) => section(page).getByRole("group", { name: "Profiles" });

async function openProfiles(page: Page) {
  await page.goto("/settings/profiles");
  await expect(section(page).getByText(/A Profile is a separate set of Sessions/)).toBeVisible();
}

test("the list tags the default; New Profile adds a row and Make default moves the tag", async ({ page }) => {
  const handle = await installProfilesPageMocks(page, ["main", "work"]);
  await openProfiles(page);
  await expect(list(page).getByRole("button", { name: "main Opens by default" })).toBeVisible();

  await section(page).getByRole("button", { name: "New Profile" }).click();
  const nameInput = section(page).getByLabel("New Profile name");
  await nameInput.fill("qa");
  await nameInput.press("Enter");
  await expect.poll(() => handle.posts).toEqual([{ name: "qa" }]);
  await expect(list(page).getByRole("button", { name: "qa", exact: true })).toBeVisible();

  await list(page).getByRole("button", { name: "work", exact: true }).click();
  await section(page).getByRole("button", { name: "Make default" }).click();
  await expect.poll(() => handle.defaultPatches).toEqual([{ name: "work" }]);
  // The page re-fetches the list after the PATCH; the tag follows the flag.
  await expect(list(page).getByRole("button", { name: "work Opens by default" })).toBeVisible();
  await expect(list(page).getByRole("button", { name: "main", exact: true })).toBeVisible();
});

test.describe("phone", () => {
  const { defaultBrowserType: _ignored, ...iphone } = devices["iPhone 13"];
  test.use({ ...iphone, viewport: { width: 390, height: 844 } });

  const header = (page: Page) => page.getByTestId("settings-header");

  test("the browser's Back and Forward step between the list and a Profile", async ({ page }) => {
    await installProfilesPageMocks(page, ["main", "work"]);
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();

    await page.goBack();
    await expect(list(page)).toBeVisible();
    await expect(page).toHaveURL(/\/settings\/profiles$/);

    await page.goForward();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await expect(section(page).getByLabel("Description")).toBeVisible();
    await expect(list(page)).toBeHidden();
  });

  test("widening keeps the Profile a description is being typed for", async ({ page }) => {
    const mocks = await installProfilesPageMocks(page, ["main", "work", "clients"]);
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await page.goBack();
    await expect(list(page)).toBeVisible();
    await page.setViewportSize({ width: 1024, height: 844 });
    await list(page).getByRole("button", { name: "clients", exact: true }).click();
    await expect(section(page).getByRole("button", { name: "Rename clients" })).toBeVisible();
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goForward();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();

    await section(page).getByLabel("Description").fill("client repos");
    await page.setViewportSize({ width: 1024, height: 844 });
    await expect(section(page).getByRole("button", { name: "Rename work" })).toBeVisible();
    // The list shows only once the wide layout has committed; the detail stays beside it, so typing goes on in
    // Description.
    await expect(list(page)).toBeVisible();
    await expect(section(page).getByLabel("Description")).toBeFocused();
    await page.keyboard.press("End");
    await page.keyboard.type("!");
    await expect(section(page).getByLabel("Description")).toHaveValue("client repos!");
    await expect.poll(() => mocks.descriptionPatches.at(-1)).toEqual({ profile: "work", description: "client repos!" });
  });
});
