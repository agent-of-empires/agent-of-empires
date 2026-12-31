// Elicitation cards in a real browser. URL: "Open link" opens the URL in a new
// tab and sends the accept, and nothing opens before the click. Form: keyboard focus and the phone tap target.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

const LINK = "https://auth.example.com/login?x=1";

async function openForm(page: Page, questions: object[]) {
  const form = { mode: "form", nonce: "n-form", message: "Before I start", questions, resolved: null };
  const mock = await mockAcpSession(page, {
    title: "form-elicitation",
    reducedState: { pending_elicitations: [{ ...form, requested_at: new Date().toISOString() }] },
  });
  await openStructuredSession(page, mock);
}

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

test.describe("remote sign-in address", () => {
  const origin = `http://viewer.remote.invalid:${process.env.PLAYWRIGHT_PORT ?? "4173"}`;
  test.use({ baseURL: origin });
  test.beforeEach(async ({ context }) => {
    await context.route(`${origin}/**`, async (route) => {
      const upstream = new URL(route.request().url());
      upstream.hostname = "localhost";
      await route.fulfill({ response: await route.fetch({ url: upstream.href }) });
    });
  });

  test("keeps the card pending after opening and retries a refused address", async ({ page, context }) => {
    const redirect = "http://127.0.0.1:49152/callback";
    const authorization = `https://identity.example/authorize?redirect_uri=${encodeURIComponent(redirect)}&state=synthetic-state`;
    const mock = await mockAcpSession(page, {
      reducedState: {
        pending_elicitations: [
          {
            mode: "url",
            nonce: "remote-link",
            message: "Sign in",
            url: authorization,
            elicitation_id: "synthetic-sign-in",
            requested_at: new Date().toISOString(),
            resolved: null,
          },
        ],
      },
    });
    const submissions: unknown[] = [];
    await context.route(authorization, (r) =>
      r.fulfill({ contentType: "text/html", body: "<title>Synthetic sign-in</title>" }),
    );
    await page.route("**/acp/elicitations/remote-link", async (r) => {
      submissions.push(r.request().postDataJSON());
      if (submissions.length === 1) {
        await r.fulfill({
          status: 422,
          headers: { "AoE-Error-Code": "elicitation_callback_invalid" },
          json: { message: "That address does not match this sign-in request. The question is still waiting." },
        });
      } else if (submissions.length === 2) {
        await r.fulfill({ status: 302, headers: { Location: "/synthetic-login" } });
      } else if (submissions.length === 3) {
        await r.fulfill({ status: 200, contentType: "text/html", body: "<title>Synthetic sign-in</title>" });
      } else {
        await r.fulfill({ status: 204 });
        mock.pushEvents([{ ElicitationResolved: { nonce: "remote-link", outcome: "Accepted" } }]);
      }
    });
    const loginVisits: string[] = [];
    await page.route("**/synthetic-login", (r) => {
      loginVisits.push(r.request().url());
      return r.fulfill({ contentType: "text/html", body: "<title>Synthetic sign-in</title>" });
    });
    await openStructuredSession(page, mock);
    const card = page.getByRole("alertdialog", { name: "Link requested by the agent" });
    const popup = context.waitForEvent("page");
    await card.getByRole("button", { name: "Open link", exact: true }).click();
    await (await popup).close();
    expect(submissions).toEqual([]);
    const input = card.getByLabel("Address the browser ended up on");
    const wrong = `${redirect}?code=synthetic-code&state=wrong`;
    await input.fill(wrong);
    await card.getByRole("button", { name: "Send address" }).click();
    await expect(card.getByRole("status")).toContainText("does not match");
    await expect(input).toHaveValue(wrong);
    const valid = `${redirect}?code=synthetic-code&state=synthetic-state`;
    await input.fill(valid);
    await card.getByRole("button", { name: "Send address" }).click();
    await expect(card.getByRole("status")).toContainText("was not confirmed");
    expect(loginVisits).toEqual([]);
    await card.getByRole("button", { name: "Send address" }).click();
    await expect(card.getByRole("status")).toContainText("did not confirm delivery");
    await expect(input).toHaveValue(valid);
    await card.getByRole("button", { name: "Send address" }).click();
    await expect(card).toHaveCount(0);
    expect(submissions).toEqual([
      { action: "open_callback", callback_url: wrong },
      { action: "open_callback", callback_url: valid },
      { action: "open_callback", callback_url: valid },
      { action: "open_callback", callback_url: valid },
    ]);
  });
});

test("Clear answer from the keyboard keeps focus in its question", async ({ page }) => {
  await openForm(page, [
    { field_key: "cache", title: "Add a cache?", kind: "boolean", required: false, options: [], default: true },
  ]);
  const clear = page.getByRole("button", { name: "Clear answer" });
  await expect(clear).toBeVisible({ timeout: 10_000 });
  await clear.focus();
  await page.keyboard.press("Enter");
  await expect(clear).toHaveCount(0);
  const yes = page.getByRole("radio", { name: "Yes" });
  await expect(yes).toBeFocused();
  await expect(yes).not.toBeChecked();
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("a choice with an Other box is cleared by keyboard or a 44px tap, keeping the typed text", async ({ page }) => {
    const field = { required: false, options: [] };
    const options = ["Postgres", "SQLite"].map((value) => ({ value, label: value }));
    await openForm(page, [
      { ...field, field_key: "db", title: "Database?", kind: "single_select", options },
      { ...field, field_key: "db_custom", title: "Other", kind: "free_text", other_for: "db" },
    ]);
    const card = page.getByRole("alertdialog", { name: "Question from the agent" });
    const postgres = card.getByRole("radio", { name: "Postgres" });
    const typed = card.getByPlaceholder("Type your answer");
    const sqlite = card.getByRole("radio", { name: "SQLite" });
    await sqlite.check();
    await typed.fill("DuckDB");
    const clear = card.getByRole("button", { name: "Clear answer" });
    await clear.focus();
    await page.keyboard.press("Enter");
    await expect(clear).toHaveCount(0);
    await expect(postgres).toBeFocused();
    await expect(sqlite).not.toBeChecked();
    await sqlite.check();
    const box = (await clear.boundingBox())!;
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
    await clear.tap();
    await expect(clear).toHaveCount(0);
    await expect(postgres).not.toBeChecked();
    await expect(postgres).toBeFocused();
    await expect(typed).toHaveValue("DuckDB");
    await expect(card).toBeVisible();
  });
});
