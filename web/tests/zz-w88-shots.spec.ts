import { test, expect } from "./helpers/mockedTest";
import { devices, type Page } from "@playwright/test";
import { agentMessageChunk, mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

async function open(page: Page) {
  const mock = await mockAcpSession(page, {
    title: "Fix the flaky test",
    initialEvents: [agentMessageChunk("hello from the agent")],
    sessionFields: { branch: "feat/lifecycle-primitives-for-background-tasks-workflows-and-wakeups" },
  });
  await page.route("**/api/login/status*", (r) =>
    r.fulfill({ json: { required: true, authenticated: true, elevated: true, elevated_until_secs: 600 } }),
  );
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  return mock;
}
const more = (page: Page) => page.locator("header").getByRole("button", { name: "More options" }).click();

test("tall phone", async ({ page }) => {
  await open(page);
  await more(page);
  await page.waitForTimeout(300);
  await page.screenshot({ path: "shots/after.png" });
  await page.getByRole("menuitem", { name: "Sign out" }).scrollIntoViewIfNeeded();
  await page.screenshot({ path: "shots/after-scrolled.png" });
});
test("short phone", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await open(page);
  await page.getByRole("textbox").first().fill(Array(12).fill("line").join("\n"));
  await more(page);
  await page.waitForTimeout(300);
  const b = (await page.getByRole("menu").boundingBox())!;
  console.log("short menu", b.y, b.height);
  await page.screenshot({ path: "shots/short.png" });
  const signOut = page.getByRole("menuitem", { name: "Sign out" });
  await signOut.scrollIntoViewIfNeeded();
  await signOut.click({ trial: true });
});
// The composer leaves and returns under an open menu.
test("composer comes and goes", async ({ page }) => {
  const mock = await open(page);
  await more(page);
  const menu = page.getByRole("menu");
  const height = async () => Math.round((await menu.boundingBox())!.height);
  const withComposer = await height();
  mock.setSessionFields({ archived_at: new Date().toISOString() });
  await expect(page.locator("[data-composer-bar]")).toHaveCount(0, { timeout: 15000 });
  await expect.poll(height).toBeGreaterThan(withComposer);
  console.log("archived", withComposer, await height());
  mock.setSessionFields({ archived_at: null });
  await expect(page.locator("[data-composer-bar]")).toHaveCount(1, { timeout: 15000 });
  await expect.poll(height).toBe(withComposer);
});
