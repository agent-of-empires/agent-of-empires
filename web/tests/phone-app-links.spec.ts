// The phone app asks the open page to go to a tapped notification. A new load would lose what is not saved.
import { test, expect } from "./helpers/mockedTest";
import { openReviewPane } from "./helpers/panes";
import { mockSessionsList } from "./helpers/sessions";
import { mockTerminalApis } from "./helpers/terminal-mocks";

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
  expect(loads).toBe(1);
});
