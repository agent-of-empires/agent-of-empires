// Proves the `page` fixture's CSP capture reaches Node: listener, exposed binding, violations array.

import type { Page } from "@playwright/test";
import { test, expect, bootDashboard } from "../helpers/liveTest";

const injectViolation = (page: Page) =>
  page.evaluate(() => {
    document.dispatchEvent(
      new SecurityPolicyViolationEvent("securitypolicyviolation", {
        violatedDirective: "script-src",
        blockedURI: "https://evil.example",
      }),
    );
  });

test("records an injected CSP violation", async ({ serve, page, cspViolations }) => {
  await bootDashboard(page, serve);
  await injectViolation(page);
  await expect.poll(() => cspViolations).toEqual(["script-src https://evil.example"]);
  // The fixture asserts the array is empty at teardown; clear the expected violation.
  cspViolations.length = 0;
});

// test.fail passes on any failure; the test above passing shows boot and capture work.
// This one ends on the injection, so passing means the teardown assertion failed it after
// the fixture's barrier flushed the last event.
test("fails the test when a CSP violation is left unhandled", async ({ serve, page }) => {
  test.fail();
  await bootDashboard(page, serve);
  await injectViolation(page);
});
