// Proves the `page` fixture fails a test on a CSP violation.

import { test, bootDashboard } from "../helpers/liveTest";

// The fixture must fail this test; test.fail() makes the spec pass only then.
test.fail("a CSP violation fails the test", async ({ serve, page }) => {
  await bootDashboard(page, serve);
  await page.evaluate(() => {
    document.dispatchEvent(
      new SecurityPolicyViolationEvent("securitypolicyviolation", {
        violatedDirective: "script-src",
        blockedURI: "https://evil.example",
      }),
    );
  });
});
