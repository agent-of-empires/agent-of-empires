import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";

const CODE = "BCDF-GHJK";
const SVG = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1 1'><rect width='1' height='1'/></svg>";
const claimed = {
  state: "claimed",
  number: 47,
  user_agent: "Mozilla/5.0 (iPhone) Safari/604.1",
  ip: "203.0.113.7",
  expires_in_secs: 118,
};

for (const size of [
  { width: 1280, height: 800 },
  { width: 390, height: 664 },
]) {
  test(`the … menu adds a device at ${size.width}px`, async ({ page }) => {
    await page.setViewportSize(size);
    await mockStaticApis(page);
    await mockSettingsApis(page);
    let state: Record<string, unknown> = {
      state: "open",
      expires_in_secs: 119,
    };
    await page.route("**/api/login/device-codes", (r) =>
      r.fulfill({
        json: {
          id: "one",
          code: CODE,
          address: "https://aoe.example.com",
          link: `https://aoe.example.com/login#code=${CODE}`,
          qr_svg: SVG,
          expires_in_secs: 120,
        },
      }),
    );
    await page.route("**/api/login/device-codes/one", (r) => r.fulfill({ json: state }));
    await page.route("**/api/login/device-codes/one/allow", (r) => {
      state = { state: "signed_in" };
      return r.fulfill({ json: { ok: true } });
    });
    await page.goto("/");
    await page.getByRole("button", { name: "More options" }).first().click();
    await page.getByRole("menuitem", { name: "Add a device" }).click();

    const dialog = page.getByTestId("add-device");
    await expect(dialog.getByRole("img")).toBeInViewport({ ratio: 1 });
    await expect(dialog.getByText(CODE)).toBeInViewport({ ratio: 1 });
    const copy = dialog.getByRole("button", { name: /^(Copy link|Copied)$/ });
    await expect(copy).toBeInViewport({ ratio: 1 });
    // As over plain HTTP, where a hidden field is selected and copied.
    await page.evaluate(() => Object.defineProperty(window, "isSecureContext", { value: false }));
    await copy.press("Enter");
    await expect(copy).toHaveText("Copied");
    await expect(copy).toBeFocused();
    state = claimed;
    await expect(dialog.getByTestId("add-device-number")).toHaveText("47");
    await dialog.getByRole("button", { name: "Allow" }).click();
    await dialog.getByRole("button", { name: "Done" }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole("button", { name: "More options" }).first()).toBeFocused();
  });
}

test("a scanned code leaves the address bar and signs the phone in after Allow, past an answer that hangs", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 664 });
  await mockStaticApis(page);
  await mockSettingsApis(page);
  let allowed = false;
  await page.route("**/api/login/status*", (r) =>
    r.fulfill({
      status: 401,
      json: { error: "unauthorized", message: "Unauthorized" },
    }),
  );
  await page.route("**/api/login/device/claim", (r) => r.fulfill({ json: { number: 47 } }));
  let hung = false;
  await page.route("**/api/login/device/collect", (r) => {
    if (!allowed) return r.fulfill({ status: 202, json: { ok: false } });
    if (hung || !r.request().postDataJSON().finish) return r.fulfill({ json: { ok: true } });
    hung = true;
  });
  const claim = page.waitForRequest("**/api/login/device/claim");
  await page.goto(`/login#code=${CODE}`);
  expect((await claim).postDataJSON().code).toBe("BCDFGHJK");
  await expect(page.getByTestId("device-number")).toHaveText("47");
  expect(new URL(page.url()).hash).toBe("");

  allowed = true;
  await expect(page.getByText("Signing in…")).toBeVisible();
  await expect(page.getByRole("button", { name: "Back" })).toBeHidden();
  await expect(page.locator("header").first()).toBeVisible({ timeout: 20_000 });
  await expect(page.getByTestId("device-number")).toBeHidden();
});

test("a scanned code is dropped in a browser that is signed in, also after it signs out", async ({ page }) => {
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: true, authenticated: true } }));
  await page.route("**/api/logout", (r) => r.fulfill({ json: { ok: true } }));
  let claims = 0;
  await page.route("**/api/login/device/claim", (r) => {
    claims += 1;
    return r.fulfill({ json: { number: 47 } });
  });
  await page.goto(`/login#code=${CODE}`);
  await page.getByRole("button", { name: "More options" }).first().click();
  await page.getByRole("menuitem", { name: /sign out|log out/i }).click();
  await expect(page.getByRole("textbox", { name: "Passphrase" })).toBeVisible();
  expect(claims).toBe(0);
});
