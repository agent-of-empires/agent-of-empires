// The rows a plugin page lists under its own row in the sidebar (`aoe.rows`).

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";

const DESKS = {
  plugin_id: "acme.desks",
  id: "desks",
  title: "Desks",
  icon: "layers",
  url: "/api/plugins/acme.desks/pages/desks",
  capabilities: [],
  placement: "sidebar",
  split_view: true,
  deep_link: true,
};

const ROWS = [
  { link: "build", title: "Build", icon: "hammer", count: 4, label: "4 need you" },
  { link: "review", title: "Review", icon: "git-pull-request", count: 2, label: "2 need you" },
  { link: "bugs", title: "Bug reports", icon: "bug", count: 1, label: "1 needs you" },
  { link: "docs", title: "Docs", icon: "book-open" },
  { link: "release", title: "Releases", icon: "package", label: "Paused" },
];

// Shows the desk its link names, and names it in the header. Its button moves on by itself, as after the last card.
const FIXTURE = `<!doctype html><p id="at"></p><button onclick="show('review')">Next desk</button><script>
const { port1, port2 } = new MessageChannel();
const show = (link) => {
  const id = link ?? "all";
  document.getElementById("at").textContent = id;
  port1.postMessage({ aoeBridge: 1, id: 2, method: "header.tabs", params: { selected: id, tabs: [{ id, title: "At " + id }] } });
};
port1.onmessage = ({ data }) => (data.event === "context" || data.event === "link") && show(data.data.link);
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
</script>`;

async function open(page: Page, path: string, about: Record<string, unknown> = {}) {
  await mockStaticApis(page, { about: { profile: "default", ...about } });
  await mockSessionShellApis(page);
  await mockSessionsList(page, () =>
    Array.from({ length: 30 }, (_, i) => ({ id: `sess-${i}`, title: `Session ${i}`, project_path: "/tmp/kit" })),
  );
  const entry = { plugin_id: DESKS.plugin_id, id: DESKS.id, slot: "page" };
  await page.route("**/api/plugins/ui-state", (r) =>
    r.fulfill({
      json: {
        entries: [{ ...entry, payload: { aoe: { count: 7, label: "7 need you", rows: ROWS } } }],
        notifications: [],
        pages: [DESKS],
      },
    }),
  );
  await page.route(`**${DESKS.url}/ticket`, (r) => r.fulfill({ status: 204 }));
  await page.route(`**${DESKS.url}`, (r) => r.fulfill({ contentType: "text/html", body: FIXTURE }));
  await page.goto(path);
  const nav = page.getByRole("navigation", { name: "Plugin pages" });
  const frame = page.frameLocator("[data-testid=plugin-page-frame]");
  return {
    nav,
    row: (name: string) => nav.getByRole("button", { name, exact: true }),
    marked: nav.locator("[aria-current=page]"),
    at: frame.locator("#at"),
    next: frame.getByRole("button", { name: "Next desk" }),
  };
}

test("the marked row follows the page, a row keeps the session beside it, and the page's own row goes to its start", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const { row, marked, at, next } = await open(page, "/plugins/acme.desks/desks?session=sess-1");
  await expect(at).toHaveText("all");
  await expect(marked).toHaveText("Desks");
  const pane = page.getByTestId("plugin-page-split-session");
  await pane.getByRole("button", { name: "Maximize session" }).click();
  await expect(at).toBeHidden();

  await row("Build, 4 need you").focus();
  await page.keyboard.press("Enter");
  await expect(at).toBeVisible();
  await expect(at).toHaveText("build");
  await expect(marked).toHaveText("Build4");
  await expect(page).toHaveURL("/plugins/acme.desks/desks?link=build&session=sess-1");
  await expect(pane).toBeVisible();

  await next.click();
  await expect(marked).toHaveText("Review2");
  // The address still says "build", and the page has moved on.
  await row("Build, 4 need you").click();
  await expect(marked).toHaveText("Build4");
  await row("Desks").click();
  await expect(marked).toHaveText("Desks");
  await next.click();
  await expect(at).toHaveText("review");
  await row("Desks").click();
  await expect(at).toHaveText("all");
  await expect(marked).toHaveText("Desks");

  // Hiding the sidebar hands the focus of a row to the page's header button.
  await row("Docs").focus();
  await page.keyboard.press("ControlOrMeta+b");
  await expect(page.getByRole("banner").getByRole("button", { name: "Desks, 7 need you" })).toBeFocused();
  await page.keyboard.press("ControlOrMeta+b");

  // Folded, the page's row stands for the marked one under it, also after a reload.
  await next.click();
  await row("Desks rows").press("Enter");
  await expect(marked).toHaveText("Desks7");
  await expect(row("Desks rows")).toBeFocused();
  await page.reload();
  await expect(row("Desks rows")).toHaveAttribute("aria-expanded", "false");
  await expect(row("Docs")).toHaveCount(0);
});

for (const [mode, about] of [
  ["a writable", {}],
  ["a read-only", { read_only: true }],
  ["a CityHall", { cityhall_mode: true }],
] as const) {
  test(`${mode} dashboard's phone drawer shows the page's row and five under it whole, with the Sessions above`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    const { nav, row, at } = await open(page, "/session/sess-0", about);
    await page.getByTestId("topbar-menu").click();
    const names = ["Desks", ...ROWS.map(({ title, label }) => (label ? `${title}, ${label}` : title))];
    for (const name of names) {
      await expect(row(name)).toBeInViewport({ ratio: 1 });
      expect((await row(name).boundingBox())!.height).toBeGreaterThanOrEqual(44);
    }
    expect(await nav.evaluate((el) => el.scrollHeight - el.clientHeight)).toBe(0);
    const session = page.getByRole("link", { name: "Session 29", exact: false });
    await session.scrollIntoViewIfNeeded();
    await session.click({ trial: true });
    await expect(row("Releases, Paused")).toBeInViewport({ ratio: 1 });

    await row("Docs").click();
    await expect(at).toHaveText("docs");
    await expect(page.getByTestId("sidebar-drawer-scrim")).toBeHidden();
    await expect(page.getByRole("heading", { level: 1, name: "At docs" })).toBeVisible();
  });
}
