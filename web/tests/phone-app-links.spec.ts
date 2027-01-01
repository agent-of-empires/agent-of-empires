// The phone app asks the open page to go to a tapped notification. A new load would lose what is not saved.
import { test, expect } from "./helpers/mockedTest";
import { openReviewPane } from "./helpers/panes";
import { expectPhoneView, pickPhoneView } from "./helpers/phoneViews";
import { mockSessionsList } from "./helpers/sessions";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { showMoreOptions, wizard } from "./helpers/wizard";

test("a tapped notification opens its session in the same page, and an unsaved file edit is asked about first", async ({
  page,
}) => {
  await mockTerminalApis(page);
  await mockSessionsList(page, () => ["one", "two"].map((id) => ({ id, title: id, project_path: "/tmp/project" })));
  await page.route("**/api/app-state/web-ui-state", (route) =>
    route.request().method() === "GET"
      ? route.fulfill({ json: { "aoe-web-settings": JSON.stringify({ fileEditing: true }) } })
      : route.fulfill({ status: 204 }),
  );
  await page.route("**/api/sessions/*/acp/files", (route) => route.fulfill({ json: { files: ["notes.txt"] } }));
  await page.route("**/api/sessions/*/file?*", (route) =>
    route.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
  );
  let loads = 0;
  page.on("domcontentloaded", () => loads++);
  const tap = (path: string) =>
    page.evaluate((path) => {
      const detail = window.location.origin + path;
      return !window.dispatchEvent(new CustomEvent("aoe-app-open", { cancelable: true, detail }));
    }, path);

  await page.goto("/session/one");
  await openReviewPane(page, "files");
  await page.getByRole("button", { name: "notes.txt", exact: true }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  const editor = page.getByRole("textbox", { name: "Edit notes.txt" });
  await editor.fill("not saved");

  // On a tablet the pane with the editor is a sheet over the session. Cancel leaves it open, and is asked once.
  await page.setViewportSize({ width: 820, height: 1180 });
  await expect(page.getByTestId("right-dock-sheet")).toBeVisible();
  let questions = 0;
  page.on("dialog", () => questions++);
  const asked = page.waitForEvent("dialog");
  await tap(page.url().replace(/^https?:\/\/[^/]+/, ""));
  await (await asked).dismiss();
  await expect(page.getByTestId("right-dock-sheet")).toBeVisible();
  await expect(editor).toHaveValue("not saved");

  for (const answer of ["dismiss", "accept"] as const) {
    const asked = page.waitForEvent("dialog");
    expect(await tap("/session/two")).toBe(true);
    const dialog = await asked;
    expect(dialog.message()).toBe("Discard unsaved file changes?");
    await dialog[answer]();
    await expect(page).toHaveURL(answer === "accept" ? /\/session\/two/ : /\/session\/one/);
    if (answer === "dismiss") await expect(editor).toHaveValue("not saved");
  }
  await expect(editor).toHaveCount(0);
  expect(questions).toBe(3);

  // The person sees the session, whatever covered it, also when it was open already. The form keeps what was typed.
  await page.setViewportSize({ width: 390, height: 844 });
  const title = wizard(page).locator("#wizard-title");
  for (const [path, typed] of [
    ["/session/two", ""],
    ["/session/one", "a new one"],
  ]) {
    await pickPhoneView(page, "Files");
    await page.getByTestId("topbar-menu").click();
    await page.getByRole("button", { name: "New session", exact: true }).click();
    await showMoreOptions(page);
    await expect(title).toHaveValue(typed!);
    await title.fill("a new one");
    await tap(path!);
    await expect(wizard(page)).toHaveCount(0);
    await expectPhoneView(page, "Agent");
    await expect(page).toHaveURL(new RegExp(path!));
  }
  expect(loads).toBe(1);

  await page.goto("/session/one?focus=1");
  await pickPhoneView(page, "Files");
  await tap("/session/one");
  await expectPhoneView(page, "Agent");
  await expect(page).toHaveURL(/focus=1/);
  expect(page.context().pages()).toHaveLength(1);

  // Its own address again leaves nothing, so an unsaved file is not asked about.
  await page.setViewportSize({ width: 1280, height: 800 });
  await openReviewPane(page, "files");
  await page.getByRole("button", { name: "notes.txt", exact: true }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await editor.fill("still here");
  await page.locator("header").getByRole("button", { name: "More options" }).click();
  await tap("/session/one");
  await expect(page.getByRole("menu")).toHaveCount(0);
  await expect(editor).toHaveValue("still here");
  expect(questions).toBe(3);
});

test("a Settings view that fails to load leaves the app its own way to its settings", async ({ context, page }) => {
  await mockTerminalApis(page);
  // The service worker's requests are the context's, not the page's.
  await context.route("**/assets/SettingsView-*.js", (route) => route.fulfill({ status: 404 }));
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "userAgent", { value: `${navigator.userAgent} AoEApp/1` });
    const said: boolean[] = [];
    const nothing = () => {};
    const hasSettings = (has: boolean) => void said.push(has);
    Object.assign(window, {
      said,
      aoeApp: { serverName: "Studio", openServers: nothing, hasSwitcher: nothing, openSettings: nothing, hasSettings },
    });
  });
  const said = () =>
    page.evaluate(() => {
      const values = "said" in window ? window.said : undefined;
      if (!Array.isArray(values) || !values.every((value): value is boolean => typeof value === "boolean")) {
        throw new Error("Missing Settings availability history");
      }
      return values;
    });

  await page.goto("/");
  await expect(page.getByRole("button", { name: "Studio, switch server" })).toBeVisible();
  expect(new Set(await said())).toEqual(new Set([true]));
  await page.evaluate(() => {
    history.pushState(null, "", "/settings");
    dispatchEvent(new PopStateEvent("popstate"));
  });
  await expect(page.getByText("Couldn't load this view.")).toBeVisible();
  await page.goBack();
  await expect(page.getByRole("button", { name: "Studio, switch server" })).toBeVisible();
  expect((await said()).at(-1)).toBe(false);
});
