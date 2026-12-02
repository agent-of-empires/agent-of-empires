// Proves the `page` fixture's CSP capture reaches Node: listener, exposed binding, violations array.

import { test, expect, bootDashboard } from "../helpers/liveTest";

test("records an injected CSP violation", async ({ serve, page, cspViolations }) => {
  await bootDashboard(page, serve);
  await page.evaluate(() => {
    document.dispatchEvent(
      new SecurityPolicyViolationEvent("securitypolicyviolation", {
        violatedDirective: "script-src",
        blockedURI: "https://evil.example",
      }),
    );
  });
  await expect.poll(() => cspViolations).toEqual(["script-src https://evil.example"]);
  // The fixture asserts the array is empty at teardown; clear the expected violation.
  cspViolations.length = 0;
});
