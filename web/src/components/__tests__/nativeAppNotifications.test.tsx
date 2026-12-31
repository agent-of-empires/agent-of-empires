// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { isNativeApp } from "../../lib/platform";
import { InstallBanner } from "../InstallBanner";
import { NotificationSettings } from "../NotificationSettings";

const IPHONE = "Mozilla/5.0 (iPhone; CPU iPhone OS 26_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const ANDROID = "Mozilla/5.0 (Linux; Android 16; Pixel 10; wv) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0";

beforeEach(() => {
  localStorage.clear();
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => new Response(JSON.stringify({ enabled: true }))),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

it.each([
  { where: "the iPhone app", ua: `${IPHONE} AoEApp/1`, app: true },
  { where: "a later version of the Android app", ua: `${ANDROID} AoEApp/12.3`, app: true },
  { where: "an iPhone Safari tab", ua: `${IPHONE} Version/26.1 Mobile/15E148 Safari/604.1`, app: false },
  { where: "an Android tab that can't push", ua: ANDROID, app: false },
])("notifications in $where", async ({ ua, app }) => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ua);
  expect(isNativeApp()).toBe(app);
  render(
    <MemoryRouter>
      <InstallBanner />
      <NotificationSettings />
    </MemoryRouter>,
  );
  await screen.findByText(
    app
      ? "This version of the app has no notifications. Update the app to get them."
      : /^Push notifications .* installed app/,
  );
  if (!app) await screen.findByRole("region", { name: "Get notifications on this device" });
  expect(screen.queryByRole("region") === null, "no banner").toBe(app);
  expect(screen.queryByText(/^How to install/) === null, "no steps").toBe(app);
  expect(screen.queryByText("Push notifications in this browser.") === null).toBe(app);
  if (app) expect(screen.queryByRole("button")).toBeNull();
});
