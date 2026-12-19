// #1189: the cached theme paints before React.

import { test, expect } from "./helpers/mockedTest";

interface ResolvedThemePayload {
  name: string;
  source: "builtin" | "custom" | "fallback";
  appearance: "dark" | "light";
  web: { cssVars: Record<string, string> };
  terminal: { cssVars: Record<string, string> };
  syntax: { shikiTheme: string };
}

function dracula(): ResolvedThemePayload {
  return {
    name: "dracula",
    source: "builtin",
    appearance: "dark",
    web: {
      cssVars: {
        "--color-surface-900": "#282a36",
        "--color-surface-950": "#161721",
        "--color-surface-850": "#2f323e",
        "--color-surface-800": "#34374a",
        "--color-surface-700": "#44475a",
        "--color-brand-500": "#ff79c6",
        "--color-brand-400": "#ff9ad4",
        "--color-brand-600": "#d967a8",
        "--color-brand-700": "#b35689",
        "--color-text-primary": "#f8f8f2",
        "--color-text-bright": "#bd93f9",
        "--color-status-running": "#50fa7b",
        "--color-status-waiting": "#ffb86c",
        "--color-status-error": "#ff5555",
        "--color-status-idle": "#6272a4",
      },
    },
    terminal: {
      cssVars: {
        "--term-bg": "#282a36",
        "--term-fg": "#f8f8f2",
        "--term-cursor": "#ff79c6",
        "--term-color-0": "#282a36",
        "--term-color-1": "#ff5555",
        "--term-color-2": "#50fa7b",
        "--term-color-3": "#ffb86c",
      },
    },
    syntax: { shikiTheme: "dracula" },
  };
}

async function readCssVar(page: import("@playwright/test").Page, name: string): Promise<string> {
  return await page.evaluate((n) => {
    return document.documentElement.style.getPropertyValue(n).trim();
  }, name);
}

test.describe("Theme bootstrap (#1189)", () => {
  test("pre-React bootstrap paints cached theme before hydration", async ({ page }) => {
    // The cached payload must paint from /theme-bootstrap.js before React; /api/theme/current never resolves, and a CSP
    // violation (an inlined bootstrap) fails the test (#1197).
    const violations: string[] = [];
    page.on("console", (msg) => {
      const t = msg.text();
      if (t.toLowerCase().includes("content security policy")) {
        violations.push(t);
      }
    });
    await page.addInitScript(() => {
      document.addEventListener("securitypolicyviolation", (ev) => {
        console.error(
          "CSP violation:",
          (ev as SecurityPolicyViolationEvent).violatedDirective,
          (ev as SecurityPolicyViolationEvent).blockedURI,
        );
      });
    });
    await page.addInitScript((cached) => {
      localStorage.setItem("aoe-resolved-theme", JSON.stringify(cached));
    }, dracula());
    await page.route("**/api/theme/current", () => {
      // Never fulfilled.
    });
    await page.route("**/api/themes/*", () => {
      // Never fulfilled.
    });

    await page.goto("/");

    await expect
      .poll(() => readCssVar(page, "--color-surface-900"), {
        timeout: 1500,
        intervals: [50, 100, 200],
      })
      .toBe("#282a36");
    const dataTheme = await page.evaluate(() => document.documentElement.dataset.theme);
    expect(dataTheme).toBe("dracula");
    await expect(page.locator('meta[name="theme-color"]')).toHaveAttribute("content", "#282a36");

    expect(violations).toEqual([]);
  });
});

test("on a phone the browser's bar matches the landing page, Settings and sign-in through a theme change", async ({
  page,
}) => {
  const light = { ...dracula(), name: "latte", appearance: "light" as const };
  light.web = { cssVars: { ...light.web.cssVars, "--color-surface-900": "#eff1f5", "--color-surface-950": "#dce0e8" } };
  let current: ResolvedThemePayload = dracula();
  let signedIn = true;
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("**/api/theme/current", (r) => r.fulfill({ json: current }));
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: true, authenticated: signedIn } }));
  const bar = page.locator('meta[name="theme-color"]');

  await page.goto("/");
  await expect(bar).toHaveAttribute("content", "#161721");
  current = light;
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("aoe:theme-picker-changed")));
  await expect(bar).toHaveAttribute("content", "#dce0e8");

  await page.goto("/settings");
  await expect(bar).toHaveAttribute("content", "#eff1f5");

  signedIn = false;
  await page.goto("/");
  await expect(page.locator('input[type="password"]')).toBeVisible();
  await expect(bar).toHaveAttribute("content", "#eff1f5");
});
