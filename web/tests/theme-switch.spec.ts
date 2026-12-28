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
    await expect(page.locator("#top-edge")).toHaveCSS("background-color", "rgb(40, 42, 54)");

    expect(violations).toEqual([]);
  });
});

// iOS 26 and later colour the strip behind an installed app's clock from #top-edge. Chromium has no such strip, so this
// checks what iOS reads: a fixed box across the window, over 10px tall, in the colour of the page under it.
test("on a phone the browser's bar and the clock's strip match each page, through a theme change", async ({ page }) => {
  const light = { ...dracula(), name: "latte", appearance: "light" as const };
  light.web = { cssVars: { ...light.web.cssVars, "--color-surface-900": "#eff1f5", "--color-surface-950": "#dce0e8" } };
  let current: ResolvedThemePayload = dracula();
  let signedIn = true;
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("**/api/theme/current", (r) => r.fulfill({ json: current }));
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: true, authenticated: signedIn } }));
  const edge = page.locator("#top-edge");
  const expectTop = async (hex: string, rgb: string) => {
    await expect(page.locator('meta[name="theme-color"]')).toHaveAttribute("content", hex);
    await expect(edge).toHaveCSS("background-color", rgb);
  };

  await page.goto("/");
  await expectTop("#161721", "rgb(22, 23, 33)");
  expect(await edge.boundingBox()).toEqual({ x: 0, y: 0, width: 390, height: 12 });
  const shot = () => page.screenshot({ animations: "disabled", clip: { x: 0, y: 0, width: 390, height: 12 } });
  const painted = await shot();
  await edge.evaluate((el) => (el.style.display = "none"));
  expect((await shot()).equals(painted), "the edge paints nothing").toBe(true);
  await edge.evaluate((el) => (el.style.display = ""));
  const hit = await page.evaluate(() => document.elementFromPoint(195, 4)?.id);
  expect(hit, "a tap goes through the edge").not.toBe("top-edge");

  current = light;
  await page.evaluate(() => window.dispatchEvent(new CustomEvent("aoe:theme-picker-changed")));
  await expectTop("#dce0e8", "rgb(220, 224, 232)");

  await page.goto("/settings");
  await expectTop("#eff1f5", "rgb(239, 241, 245)");

  // A dialog dims the page, and the strip with it.
  await page.evaluate(() => {
    document.body.insertAdjacentHTML(
      "beforeend",
      '<div class="page-dim invisible"></div><div hidden><i class="page-dim"></i></div>',
    );
  });
  await expect(edge, "closed sheets dim nothing").toHaveCSS("background-color", "rgb(239, 241, 245)");
  await page.keyboard.press("ControlOrMeta+k");
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(edge).toHaveCSS("background-color", /0\.37/);

  signedIn = false;
  await page.goto("/");
  await expect(page.locator('input[type="password"]')).toBeVisible();
  await expectTop("#eff1f5", "rgb(239, 241, 245)");
});

test("an iPhone app added with the black bar is told once that re-adding it makes the strip follow the theme", async ({
  page,
}) => {
  const light = { ...dracula(), appearance: "light" as const };
  await page.setViewportSize({ width: 402, height: 812 });
  await page.addInitScript(() => {
    Object.defineProperty(Navigator.prototype, "standalone", { get: () => true });
    Object.defineProperty(Navigator.prototype, "userAgent", { get: () => "Mozilla/5.0 (iPhone)" });
    Object.defineProperty(Screen.prototype, "width", { get: () => 402 });
    Object.defineProperty(Screen.prototype, "height", { get: () => 874 });
  });
  await page.route("**/api/theme/current", (r) => r.fulfill({ json: light }));
  await page.goto("/");
  await page.evaluate((t) => {
    localStorage.clear();
    localStorage.setItem("aoe-resolved-theme", t);
  }, JSON.stringify(light));

  await page.reload();
  const notice = page.getByText("black strip behind the clock");
  await expect(notice).toBeVisible();
  await page.getByRole("button", { name: "Dismiss" }).click();
  await expect(notice).toBeHidden();
  expect(await page.evaluate(() => localStorage.getItem("aoe-ios-install"))).toBe("settled");
});
