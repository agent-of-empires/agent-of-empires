// Settings > Sessions > Profiles (/settings/profiles) against a stateful in-route store: the list and its default
// tag, New Profile, Make default, the in-page delete confirm, the description saving as you type (and a refusal
// outliving a move to another Settings page), one-Profile mode,
// the phone's list then detail (titled by the header, with no explainer or second name, Rename grouped with Make
// default and Delete, renaming retitles it) with one back (header and browser) stepping detail, list, Settings, the
// retired /profiles redirect, and read-only mode.
// The save ordering is pinned in ProfilesSection.test.tsx.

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
  deletes: string[];
  renames: Array<{ from: string; new_name?: string }>;
  descriptionPatches: Array<{ profile: string; description?: string | null }>;
  readOnly: boolean;
  /** Refuse every description save with a 400. */
  refuseDescriptions: boolean;
  /** While set, description saves wait for it before they answer. */
  holdDescriptions: Promise<void> | null;
}

const nameOf = (url: string) => decodeURIComponent(new URL(url).pathname.split("/")[3] ?? "");

async function installProfilesPageMocks(
  page: Page,
  opts: { profiles?: string[]; readOnly?: boolean; schema?: unknown[] } = {},
): Promise<ProfilesPageMockHandle> {
  const names = opts.profiles ?? ["main"];
  const handle: ProfilesPageMockHandle = {
    profiles: names.map((name, i) => ({ name, is_default: i === 0, description: "" })),
    posts: [],
    defaultPatches: [],
    deletes: [],
    renames: [],
    descriptionPatches: [],
    readOnly: !!opts.readOnly,
    refuseDescriptions: false,
    holdDescriptions: null,
  };

  await mockSettingsApis(page, { about: () => ({ read_only: handle.readOnly }), schema: opts.schema });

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
    (url) => /^\/api\/profiles\/[^/]+$/.test(url.pathname),
    (route) => {
      if (route.request().method() !== "DELETE") return route.fallback();
      const name = nameOf(route.request().url());
      handle.deletes.push(name);
      handle.profiles = handle.profiles.filter((p) => p.name !== name);
      return route.fulfill({ json: { ok: true } });
    },
  );
  await page.route(
    (url) => /^\/api\/profiles\/[^/]+\/settings$/.test(url.pathname),
    async (route) => {
      const name = nameOf(route.request().url());
      const profile = handle.profiles.find((p) => p.name === name);
      if (route.request().method() === "PATCH") {
        const body = route.request().postDataJSON() as { description?: string | null };
        handle.descriptionPatches.push({ profile: name, ...body });
        await handle.holdDescriptions;
        if (handle.refuseDescriptions) return route.fulfill({ status: 400, json: { error: "invalid" } });
        if (profile) profile.description = body.description ?? "";
        return route.fulfill({ json: { ok: true } });
      }
      return route.fulfill({ json: { description: profile?.description ?? "" } });
    },
  );
  await page.route(
    (url) => /^\/api\/profiles\/[^/]+\/rename$/.test(url.pathname),
    (route) => {
      const from = nameOf(route.request().url());
      const body = route.request().postDataJSON() as { new_name?: string };
      handle.renames.push({ from, ...body });
      const profile = handle.profiles.find((p) => p.name === from);
      if (profile && body?.new_name) profile.name = body.new_name;
      return route.fulfill({ json: { ok: true } });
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
  const handle = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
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

test("a long default name keeps its whole name, with the tag wrapping under it", async ({ page }) => {
  await installProfilesPageMocks(page, { profiles: ["personal-projects", "work"] });
  await openProfiles(page);
  const row = list(page).getByRole("button", { name: "personal-projects Opens by default" });
  const name = row.getByText("personal-projects", { exact: true });
  await expect(name).toBeVisible();
  expect(await name.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
});

test("Delete asks in the page first; confirming leaves one Profile, which shows on its own", async ({ page }) => {
  const handle = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
  await openProfiles(page);
  await list(page).getByRole("button", { name: "work", exact: true }).click();

  await section(page).getByRole("button", { name: "Delete", exact: true }).click();
  const confirmStep = section(page).getByRole("group", { name: "Delete work" });
  await expect(confirmStep).toContainText("can't be undone");
  await expect(confirmStep.getByRole("button", { name: "Cancel" })).toBeFocused();
  expect(handle.deletes).toEqual([]);

  await confirmStep.getByRole("button", { name: "Delete work" }).click();
  await expect.poll(() => handle.deletes).toEqual(["work"]);
  await expect(section(page).getByText(/You have one Profile/)).toBeVisible();
  await expect(section(page).getByRole("heading", { name: "main" })).toBeVisible();
  await expect(section(page).getByRole("button", { name: "New Profile" })).toBeVisible();
  await expect(list(page)).toHaveCount(0);
});

test("the description saves once typing pauses and says so", async ({ page }) => {
  const handle = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
  await openProfiles(page);
  await list(page).getByRole("button", { name: "work", exact: true }).click();
  await section(page).getByLabel("Description").pressSequentially("Client repos", { delay: 20 });
  await expect(section(page).getByRole("status").getByText("Saved")).toBeVisible();
  expect(handle.descriptionPatches).toEqual([{ profile: "work", description: "Client repos" }]);
});

test("a description refused as Settings moves to another page comes back on return, with Try again", async ({
  page,
}) => {
  const mocks = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
  mocks.refuseDescriptions = true;
  let release: () => void = () => {};
  mocks.holdDescriptions = new Promise((resolve) => (release = resolve));
  await openProfiles(page);
  await list(page).getByRole("button", { name: "work", exact: true }).click();
  await expect(section(page).getByRole("button", { name: "Rename work" })).toBeVisible();
  // The refusal is held until the page has gone, so it lands with no page to show it. Sent by the save delay or by
  // the unmount, the save goes once: an unmount awaits a save already out rather than sending it again.
  await section(page).getByRole("textbox", { name: "Description" }).fill("client repos");
  await page.locator("nav").getByRole("button", { name: "Theme", exact: true }).click();
  await expect(page).toHaveURL(/\/settings\/theme$/);
  await expect(section(page)).toHaveCount(0);
  await expect.poll(() => mocks.descriptionPatches).toEqual([{ profile: "work", description: "client repos" }]);
  release();
  mocks.holdDescriptions = null;

  await page.goBack();
  await expect(section(page).getByRole("alert")).toHaveText(
    "The description for work didn't save. Open work to try again.",
  );
  mocks.refuseDescriptions = false;
  await list(page).getByRole("button", { name: "work", exact: true }).click();
  await expect(section(page).getByRole("textbox", { name: "Description" })).toHaveValue("client repos");
  await section(page).getByRole("button", { name: "Try again" }).click();
  await expect(section(page).getByText("Saved")).toBeVisible();
  expect(mocks.profiles.find((p) => p.name === "work")?.description).toBe("client repos");
  await expect(section(page).getByRole("alert")).toHaveCount(0);
});

test("on a wide screen the explainer and the picked Profile's name show beside the list", async ({ page }) => {
  await installProfilesPageMocks(page, { profiles: ["main", "work"] });
  await openProfiles(page);
  await list(page).getByRole("button", { name: "work", exact: true }).click();
  await expect(section(page).getByRole("heading", { name: "work" })).toBeVisible();
  await expect(section(page).getByText(/A Profile is a separate set of Sessions/)).toBeVisible();
  await expect(list(page)).toBeVisible();
});

test("the retired /profiles route redirects into the Settings Profiles page", async ({ page }) => {
  await installProfilesPageMocks(page);
  await page.goto("/profiles");
  await expect(page).toHaveURL(/\/settings\/profiles$/);
  await expect(page.getByRole("heading", { name: "Profiles" })).toBeVisible();

  // The redirect preserves any query string (e.g. a ?profile= deep link).
  await page.goto("/profiles?profile=work");
  await expect(page).toHaveURL(/\/settings\/profiles\?profile=work$/);
});

test("read-only mode hides every change", async ({ page }) => {
  await installProfilesPageMocks(page, { profiles: ["main", "work"], readOnly: true });
  await openProfiles(page);
  await list(page).getByRole("button", { name: "work", exact: true }).click();

  await expect(section(page).getByLabel("Description")).toBeDisabled();
  for (const name of ["New Profile", "Rename work", "Make default", "Delete"]) {
    await expect(section(page).getByRole("button", { name, exact: true })).toHaveCount(0);
  }
});

test.describe("phone", () => {
  const { defaultBrowserType: _ignored, ...iphone } = devices["iPhone 13"];
  test.use({ ...iphone, viewport: { width: 390, height: 844 } });

  const header = (page: Page) => page.getByTestId("settings-header");

  test("the header's back returns from a Profile to the list, then to Settings", async ({ page }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work"] });
    await openProfiles(page);
    const work = list(page).getByRole("button", { name: "work", exact: true });
    await expect(work).toBeVisible();
    expect((await work.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    await expect(section(page).getByLabel("Description")).toBeHidden();

    await work.tap();
    const title = header(page).getByRole("heading", { name: "work" });
    await expect(title).toBeVisible();
    await expect(title).toBeFocused();
    await expect(section(page).getByLabel("Description")).toBeVisible();
    await expect(list(page)).toBeHidden();
    await expect(section(page).getByRole("button", { name: /Profiles/ })).toHaveCount(0);

    await header(page).getByRole("button", { name: "Back to Profiles" }).tap();
    await expect(list(page)).toBeVisible();
    await expect(work).toBeFocused();
    await expect(header(page).getByRole("heading", { name: "Profiles" })).toBeVisible();
    await expect(section(page).getByLabel("Description")).toBeHidden();

    await header(page).getByRole("button", { name: "All settings" }).tap();
    await expect(page.getByTestId("settings-section-list")).toBeVisible();
  });

  test("the browser's Back and Forward step between the list and a Profile", async ({ page }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work"] });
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

  test("a Profile picked on a wide screen is the one a phone's Profile page shows after narrowing", async ({
    page,
  }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work", "clients"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();

    await page.setViewportSize({ width: 1024, height: 844 });
    await list(page).getByRole("button", { name: "clients", exact: true }).click();
    await expect(section(page).getByRole("button", { name: "Rename clients" })).toBeVisible();

    await page.setViewportSize({ width: 390, height: 844 });
    await expect(header(page).getByRole("heading", { name: "clients" })).toBeVisible();
    await expect(section(page).getByRole("button", { name: "Rename clients" })).toBeVisible();
  });

  test("a Profile's page reached by Forward after a wide pick edits the Profile it names", async ({ page }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work", "clients"] });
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
    await expect(section(page).getByRole("button", { name: "Rename work" })).toBeVisible();
  });

  test("a Profile's page reloaded on a wide screen opens the Profile it names, and keeps it after narrowing", async ({
    page,
  }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work", "clients"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();

    await page.setViewportSize({ width: 1024, height: 844 });
    await page.reload();
    await expect(section(page).getByRole("button", { name: "Rename work" })).toBeVisible();

    await page.setViewportSize({ width: 390, height: 844 });
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await expect(section(page).getByRole("button", { name: "Rename work" })).toBeVisible();
  });

  test("widening keeps the Profile a description is being typed for", async ({ page }) => {
    const mocks = await installProfilesPageMocks(page, { profiles: ["main", "work", "clients"] });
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

  test("a rename started on one Profile's page closes when Back leads to another, which renames only itself", async ({
    page,
  }) => {
    const mocks = await installProfilesPageMocks(page, { profiles: ["main", "work", "clients"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await section(page).getByRole("button", { name: "Rename work" }).tap();
    await section(page).getByLabel("Profile name").fill("w2");
    await page.goBack();
    await list(page).getByRole("button", { name: "clients", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "clients" })).toBeVisible();
    await expect(section(page).getByLabel("Profile name")).toHaveCount(0);
    await section(page).getByRole("button", { name: "Rename clients" }).tap();
    await expect(section(page).getByLabel("Profile name")).toHaveValue("clients");
    expect(mocks.renames).toEqual([]);
  });

  test("a rename while wide retitles the phone's Profile page it was opened from", async ({ page }) => {
    const mocks = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await page.setViewportSize({ width: 1024, height: 844 });
    await section(page).getByRole("button", { name: "Rename work" }).click();
    await section(page).getByLabel("Profile name").fill("w2");
    await section(page).getByLabel("Profile name").press("Enter");
    await expect(section(page).getByRole("button", { name: "Rename w2" })).toBeVisible();
    expect(mocks.renames).toEqual([{ from: "work", new_name: "w2" }]);

    await page.setViewportSize({ width: 390, height: 844 });
    await expect(header(page).getByRole("heading", { name: "w2" })).toBeVisible();
    await expect(section(page).getByRole("button", { name: "Rename w2" })).toBeVisible();
  });

  test("a delete while wide leaves the phone's page for the Profile it deleted", async ({ page }) => {
    const mocks = await installProfilesPageMocks(page, { profiles: ["main", "work", "qa"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await page.setViewportSize({ width: 1024, height: 844 });
    // The phone's page has a Delete too, so the delete must land on the wide layout, where the list shows.
    await expect(list(page)).toBeVisible();
    await section(page).getByRole("button", { name: "Delete", exact: true }).click();
    await section(page).getByRole("button", { name: "Delete work" }).click();
    await expect(list(page).getByRole("button", { name: "work", exact: true })).toHaveCount(0);
    expect(mocks.deletes).toEqual(["work"]);

    await page.setViewportSize({ width: 390, height: 844 });
    await expect(list(page).getByRole("button")).toHaveText([/^main/, /^qa$/]);
    await expect(header(page).getByRole("heading", { name: "work" })).toHaveCount(0);
    await expect(header(page).getByRole("button", { name: "Back to Profiles" })).toHaveCount(0);
  });

  test("with one Profile its configuration shows under the name, and Edit configuration opens its pages", async ({
    page,
  }) => {
    // One Profile-overridable field puts Theme in Edit configuration.
    await installProfilesPageMocks(page, {
      schema: [
        {
          section: "theme",
          field: "name",
          category: "Theme",
          label: "Theme",
          description: "",
          widget: { kind: "text" },
          web_write: { policy: "allow" },
          profile_overridable: true,
          validation: { rule: "none" },
          advanced: false,
        },
      ],
    });
    await openProfiles(page);
    await expect(section(page).getByText(/You have one Profile/)).toBeVisible();
    await expect(list(page)).toHaveCount(0);
    for (const name of ["Edit configuration", "Lifecycle hooks", "MCP servers"]) {
      await expect(section(page).getByRole("heading", { name })).toBeVisible();
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
      0,
    );
    await section(page)
      .getByRole("button", { name: /^Theme/ })
      .click();
    await expect(page).toHaveURL(/\/settings\/theme\?profile=main$/);
  });

  test("a Profile's page leaves the explainer to the list", async ({ page }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(section(page).getByLabel("Description")).toBeVisible();
    await expect(section(page).getByText(/A Profile is a separate set of Sessions/)).toHaveCount(0);
  });

  test("a Profile's page keeps Rename in one group with Make default and Delete, beside Make default", async ({
    page,
  }) => {
    await installProfilesPageMocks(page, { profiles: ["main", "work"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    const group = section(page).getByRole("group", { name: "Profile actions" });
    await expect(group.getByRole("button")).toHaveText(["", "Make default", "Delete"]);
    await expect(group.getByRole("button").first()).toHaveAccessibleName("Rename work");
    const pencil = (await group.getByRole("button", { name: "Rename work" }).boundingBox())!;
    const makeDefault = (await group.getByRole("button", { name: "Make default" }).boundingBox())!;
    expect(Math.abs(pencil.y + pencil.height / 2 - (makeDefault.y + makeDefault.height / 2))).toBeLessThan(2);
    expect(makeDefault.x - (pencil.x + pencil.width)).toBeGreaterThanOrEqual(0);
    expect(makeDefault.x - (pencil.x + pencil.width)).toBeLessThanOrEqual(12);
  });

  test("a Profile's page names it only in the header, over Rename, Make default and Delete", async ({ page }) => {
    const handle = await installProfilesPageMocks(page, { profiles: ["main", "work"] });
    await openProfiles(page);
    await list(page).getByRole("button", { name: "work", exact: true }).tap();
    await expect(header(page).getByRole("heading", { name: "work" })).toBeVisible();
    await expect(section(page).getByRole("heading", { name: "work" })).toHaveCount(0);
    // The list stays in the page, hidden, while a Profile shows.
    await expect(section(page).getByText("work", { exact: true }).filter({ visible: true })).toHaveCount(0);
    for (const name of ["Make default", "Delete"]) {
      await expect(section(page).getByRole("button", { name, exact: true })).toBeVisible();
    }

    await section(page).getByRole("button", { name: "Rename work" }).tap();
    const input = section(page).getByLabel("Profile name");
    await input.fill("clients");
    await input.press("Enter");
    await expect.poll(() => handle.renames).toEqual([{ from: "work", new_name: "clients" }]);
    await expect(header(page).getByRole("heading", { name: "clients" })).toBeVisible();
    await expect(section(page).getByRole("button", { name: "Rename clients" })).toBeVisible();
  });
});
