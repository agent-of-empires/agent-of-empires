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

  test("keeps the address editable after a refusal or unconfirmed delivery", async ({ page, context }) => {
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
    const competingActions: unknown[] = [];
    await context.route(authorization, (r) =>
      r.fulfill({ contentType: "text/html", body: "<title>Synthetic sign-in</title>" }),
    );
    await page.route("**/acp/elicitations/remote-link", async (r) => {
      const submission = r.request().postDataJSON();
      if (submission.action === "decline") {
        competingActions.push(submission);
        await r.fulfill({ status: 409, headers: { "AoE-Error-Code": "elicitation_callback_busy" } });
        return;
      }
      submissions.push(submission);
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
      } else if (submissions.length === 4) {
        await r.fulfill({ status: 502, headers: { "AoE-Error-Code": "elicitation_callback_failed" } });
      } else if (submissions.length === 5) {
        // A late connection failure falls outside the global error bar's post-focus quiet window.
        await page.clock.setFixedTime(Date.now() + 5_000);
        await r.abort("connectionreset");
      } else {
        await r.fulfill({ status: 204 });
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
    const send = card.getByRole("button", { name: "Send address" });
    const status = card.getByRole("status");
    const wrong = `${redirect}?code=synthetic-code&state=wrong`;
    await input.fill(wrong);
    await send.click();
    await expect(status).toContainText("does not match");
    await expect(input).toHaveValue(wrong);
    const valid = `${redirect}?code=synthetic-code&state=synthetic-state`;
    await input.fill(valid);
    const guidance =
      "Delivery of the sign-in address was not confirmed. Check whether sign-in completed before sending the address again.";
    const rawPathError = page.getByText(
      /(?:Server error \d+ from|Network error contacting) \/api\/sessions\/[^/]+\/acp\/elicitations\/remote-link/,
    );
    const incompleteBanner = page.getByText("Action did not complete", { exact: true });
    for (const [index, response] of ["redirect", "HTML reply", "HTTP 502", "connection reset"].entries()) {
      await test.step(response, async () => {
        if (response === "HTTP 502") {
          await card.getByRole("button", { name: "Decline", exact: true }).click();
          await expect(incompleteBanner).toBeVisible();
          await expect(page.getByTestId("interaction-error")).toHaveText(
            "The sign-in address is being sent. Wait for it to finish before trying again.",
          );
        }
        await send.click();
        await expect(status).toHaveText(guidance);
        await expect(input).toBeEditable();
        await expect(input).toHaveValue(valid);
        await expect(rawPathError).toHaveCount(0);
        expect(loginVisits).toEqual([]);
        expect(submissions).toHaveLength(2 + index);
        await expect.soft(incompleteBanner, `No definitive failure banner after ${response}`).toHaveCount(0);
      });
    }
    await send.click();
    await expect(card).toHaveCount(0);
    expect(competingActions).toEqual([{ action: "decline" }]);
    expect(submissions).toEqual([
      { action: "open_callback", callback_url: wrong },
      ...Array.from({ length: 5 }, () => ({ action: "open_callback", callback_url: valid })),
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
