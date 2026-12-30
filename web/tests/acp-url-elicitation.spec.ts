// Elicitation cards in a real browser. URL: "Open link" opens the URL in a new
// tab and sends the accept, and nothing opens before the click. Form: keyboard focus.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

const LINK = "https://auth.example.com/login?x=1";

test("Open link opens the URL in a new tab and accepts", async ({ page, context }) => {
  const mock = await mockAcpSession(page, {
    title: "url-elicitation",
    reducedState: {
      pending_elicitations: [
        {
          mode: "url",
          nonce: "n-url",
          message: "Sign in to continue",
          url: LINK,
          elicitation_id: "el-1",
          requested_at: new Date().toISOString(),
          resolved: null,
        },
      ],
    },
  });
  const accepts: unknown[] = [];
  await page.route("**/api/sessions/*/acp/elicitations/*", (r) => {
    accepts.push(r.request().postDataJSON());
    return r.fulfill({ json: {} });
  });
  // The popup is a request to the link; keep it off the network.
  await context.route(LINK, (r) => r.fulfill({ contentType: "text/html", body: "<title>auth</title>" }));

  await openStructuredSession(page, mock);
  const openLink = page.getByRole("button", { name: "Open link" });
  await expect(openLink).toBeVisible({ timeout: 10_000 });
  expect(context.pages()).toHaveLength(1);
  expect(accepts).toEqual([]);

  const popup = context.waitForEvent("page");
  await openLink.click();
  expect((await popup).url()).toBe(LINK);
  await expect.poll(() => accepts).toEqual([{ action: "open" }]);
});

test("Clear answer from the keyboard keeps focus in its question", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "form-elicitation",
    reducedState: {
      pending_elicitations: [
        {
          mode: "form",
          nonce: "n-form",
          message: "Before I start",
          questions: [
            {
              field_key: "cache",
              title: "Add a cache?",
              kind: "boolean",
              required: false,
              options: [],
              default: true,
            },
          ],
          requested_at: new Date().toISOString(),
          resolved: null,
        },
      ],
    },
  });
  await openStructuredSession(page, mock);
  const clear = page.getByRole("button", { name: "Clear answer" });
  await expect(clear).toBeVisible({ timeout: 10_000 });
  await clear.focus();
  await page.keyboard.press("Enter");
  await expect(clear).toHaveCount(0);
  const yes = page.getByRole("radio", { name: "Yes" });
  await expect(yes).toBeFocused();
  await expect(yes).not.toBeChecked();
});
