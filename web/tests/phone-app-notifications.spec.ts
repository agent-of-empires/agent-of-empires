// Notifications inside the phone app: a pretend app hands the dashboard its address and keys, as the
// real one does before the page loads. The page has no Push API, like the app's web view.
import { devices } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";

const iPhone = devices["iPhone 13"];
test.use({ ...iPhone, userAgent: `${iPhone.userAgent} AoEApp/1` });

const SUBSCRIPTION = { endpoint: "expo:example", keys: { p256dh: "key", auth: "auth" }, silent: false };

test("the phone app turns notifications on, sends a test and turns them off", async ({ page }) => {
  await page.addInitScript((subscription) => {
    if (window !== window.top) return;
    delete (window as { PushManager?: unknown }).PushManager;
    let held: typeof subscription | null = null;
    let permission: NotificationPermission = "default";
    window.aoeAppPush = {
      status: async () => ({ permission, subscription: held }),
      requestPermission: async () => (permission = "granted"),
      subscribe: async () => (held = subscription),
      unsubscribe: async () => {
        held = null;
      },
    };
  }, SUBSCRIPTION);
  const posts: [string, unknown][] = [];
  let removal = 500;
  await page.route("**/api/push/**", async (route) => {
    const request = route.request();
    const call = new URL(request.url()).pathname.replace("/api/push/", "");
    if (request.method() === "POST") posts.push([call, request.postDataJSON()]);
    if (call === "status") return route.fulfill({ json: { enabled: true, login_required: false, subscription: null } });
    if (call === "vapid-public-key") return route.fulfill({ json: { public_key: "QUJD" } });
    if (call === "test") return route.fulfill({ json: { delivered: 1, failed: 0, gone: 0, reason: null } });
    return route.fulfill({ status: call === "unsubscribe" ? removal : 204 });
  });

  await page.goto("/");
  const card = page.getByRole("region", { name: "Get notifications on this device" });
  await expect(card).toHaveText(/Enable them in Settings › Notifications/);
  await card.getByRole("link").click();
  await expect(page.getByText("Push notifications on this device.")).toBeVisible();
  await expect(page.getByText("How to install")).toHaveCount(0);
  await page.getByRole("button", { name: "Enable notifications" }).click();
  await expect(page.getByText(/^Enabled\./)).toBeVisible();
  expect(posts).toEqual([["subscribe", SUBSCRIPTION]]);

  posts.length = 0;
  await page.getByRole("button", { name: "Send test notification" }).click();
  await expect(page.getByText(/^Enabled\./)).toBeVisible();
  await page.getByRole("button", { name: "Turn off" }).click();
  await expect(page.getByText(/could not be turned off, so this device may still get them/)).toBeVisible();
  removal = 204;
  await page.getByRole("button", { name: "Turn off" }).click();
  await expect(page.getByRole("button", { name: "Enable notifications" })).toBeVisible();
  expect(posts).toEqual([
    ["test", { endpoint: SUBSCRIPTION.endpoint }],
    ["unsubscribe", { endpoint: SUBSCRIPTION.endpoint }],
    ["unsubscribe", { endpoint: SUBSCRIPTION.endpoint }],
  ]);
});
