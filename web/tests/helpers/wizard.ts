// New-session wizard DSL, shared by mocked and live specs: Project and Agent chips (over a
// First message in Structured view or a suggestion's prompt), then one-line rows, whose details open in sub-panels. Queries scope to the modal because the app
// shell behind it owns colliding labels.

import { expect, type Locator, type Page, type Route } from "@playwright/test";
import { sessionResponse } from "./sessions";

export function wizard(page: Page): Locator {
  return page.getByTestId("session-wizard");
}

export async function openWizard(page: Page) {
  // Navigation/body actionability can precede AppContent mounting past the
  // login-status gate. Match the scratch-shortcut readiness guard before
  // sending a one-shot key event that would otherwise be lost during startup.
  // A phone's drawer holds a New session too, hidden until ☰ opens it.
  await expect(
    page
      .getByRole("button", { name: /New session/ })
      .filter({ visible: true })
      .first(),
  ).toBeVisible();
  // Blur rather than click the body: a centre click lands on the empty dashboard's New session card,
  // which opens the wizard early and the "n" then types into its autofocused search.
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await page.keyboard.press("n");
  await expect(page.getByTestId("session-wizard")).toBeVisible();
}

/** Pick a recent or saved project by a substring of its path or name; opens the picker from its chip if needed. */
export async function selectProject(page: Page, pathText: string) {
  const w = wizard(page);
  if (!(await w.getByRole("button", { name: "Done" }).isVisible())) await w.getByTestId("wizard-project-row").click();
  const recent = w.getByRole("button").filter({ hasText: pathText }).first();
  await recent.waitFor({ state: "visible", timeout: 5000 });
  await recent.click();
}

/** Opens every wizard with More options unfolded, as for a user who has opened it before. */
export async function keepMoreOptionsOpen(page: Page) {
  await page.addInitScript(() => localStorage.setItem("aoe-new-session-more-options", "1"));
}

/** Unfolds More options in the open wizard, where Title, View, Yolo, Worktree, Sandbox and Group live. */
export async function showMoreOptions(page: Page) {
  const toggle = wizard(page).getByTestId("wizard-more-options");
  if ((await toggle.getAttribute("aria-expanded")) !== "true") await toggle.click();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
}

export type WizardPanel = "Profile" | "Project" | "Extra repos" | "Agent" | "Worktree" | "Sandbox";

/** Open a chip's or row's sub-panel; Worktree and Sandbox open from their switch row's summary. */
export async function openPanel(page: Page, panel: WizardPanel) {
  const w = wizard(page);
  if (panel !== "Project" && panel !== "Agent") await showMoreOptions(page);
  if (panel === "Project" || panel === "Agent") {
    await w.getByTestId(`wizard-${panel.toLowerCase()}-row`).click();
  } else if (panel === "Worktree" || panel === "Sandbox") {
    await w.getByRole("button", { name: `Configure ${panel.toLowerCase()}` }).click();
  } else {
    await w
      .getByRole("button")
      .filter({ hasText: new RegExp(`^${panel}`) })
      .first()
      .click();
  }
  await expect(w.getByRole("heading", { name: panel })).toBeVisible();
}

export async function closePanel(page: Page) {
  await wizard(page).getByRole("button", { name: "Done" }).click();
}

export async function selectAgent(page: Page, name: string | RegExp) {
  await openPanel(page, "Agent");
  await wizard(page).getByRole("button", { name }).click();
  await closePanel(page);
}

export async function setTitle(page: Page, title: string) {
  await showMoreOptions(page);
  await wizard(page).getByPlaceholder("Auto-generated if empty").fill(title);
}

export async function launch(page: Page) {
  await wizard(page)
    .getByRole("button", { name: /Launch session/ })
    .click();
}

export const CLAUDE_AGENT = {
  name: "claude",
  binary: "claude",
  host_only: false,
  installed: true,
  install_hint: "",
  acp_capable: true,
};

export const CREATION_TRUST_FINGERPRINT = {
  project_path: "/tmp/example",
  base_hooks_hash: "base-hooks",
  hooks_hash: "repo-hooks",
  mcp_hash: null,
};

const DEFAULT_CREATION_TRUST_REVIEW = {
  fingerprint: CREATION_TRUST_FINGERPRINT,
  merged_hooks: {
    on_create: ["bash scripts/setup-worktree.sh", "cp .env.example .env"],
    on_launch: ["npm run dev-seed"],
    on_destroy: [],
  },
  repo_hooks: {},
  mcp_summaries: [],
  hooks_need_trust: true,
  mcp_need_trust: false,
};

export function sessionStub(overrides: Record<string, unknown> = {}) {
  return sessionResponse({
    id: "seed-session",
    title: "seed",
    project_path: "/tmp/example",
    ...overrides,
  });
}

export interface WizardMockOptions {
  servedProfile?: string;
  agents?: unknown[];
  /** Per-profile agent lists keyed by the `?profile=` query param. */
  profileAgents?: Record<string, unknown[]>;
  profiles?: unknown[];
  /** Default `/api/settings` body; `worktree.enabled` drives the "Create a worktree" default (#2423). */
  settings?: Record<string, unknown>;
  /** Per-profile settings keyed by the `?profile=` query param. */
  profileSettings?: Record<string, Record<string, unknown>>;
  docker?: boolean;
  /** `/api/settings/schema` body; served when Settings opens and cached per page load. */
  schema?: unknown[];
  /** `/api/groups` body. */
  groups?: unknown[];
  projects?: unknown[];
  sessions?: unknown[];
  /** Handle the create POST; return undefined for the default success response. */
  onCreate?: (body: Record<string, unknown>, route: Route) => Promise<unknown> | unknown;
  /** Canonical creation-trust review returned after an untrusted create. */
  creationTrustReview?: unknown;
}

/** Mock every API the dashboard and wizard read. Returns the create-session POST bodies in order. */
export async function mockWizardApis(page: Page, opts: WizardMockOptions = {}) {
  const created: Record<string, unknown>[] = [];
  const projects =
    opts.projects ?? (opts.sessions === undefined ? [{ name: "example", path: "/tmp/example", scope: "global" }] : []);
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  for (const path of ["themes", "groups", "devices"])
    await page.route(`**/api/${path}`, (r) => r.fulfill({ json: [] }));
  await page.route("**/api/about", (r) => r.fulfill({ json: { profile: opts.servedProfile ?? "default" } }));
  await page.route("**/api/system/update-status", (r) => r.fulfill({ json: {} }));
  await page.route("**/api/settings**", (r) => {
    const profile = new URL(r.request().url()).searchParams.get("profile");
    return r.fulfill({ json: (profile && opts.profileSettings?.[profile]) || opts.settings || {} });
  });
  await page.route("**/api/settings/schema", (r) => r.fulfill({ json: opts.schema ?? [] }));
  await page.route("**/api/profiles", (r) =>
    r.fulfill({ json: opts.profiles ?? [{ name: "default", is_default: true }] }),
  );
  await page.route("**/api/recent-projects", (r) => r.fulfill({ json: { projects: [] } }));
  await page.route("**/api/projects**", (r) => r.fulfill({ json: projects }));
  await page.route("**/api/docker/status", (r) =>
    r.fulfill({ json: { available: !!opts.docker, runtime: "docker", runtime_name: "Docker" } }),
  );
  await page.route("**/api/groups**", (r) => r.fulfill({ json: opts.groups ?? [] }));
  await page.route(
    (url) => url.pathname === "/api/agents",
    (r) => {
      const profile = new URL(r.request().url()).searchParams.get("profile");
      return r.fulfill({ json: (profile && opts.profileAgents?.[profile]) || opts.agents || [CLAUDE_AGENT] });
    },
  );
  await page.route("**/api/sessions/creation-trust", (r) =>
    r.fulfill({ json: opts.creationTrustReview ?? DEFAULT_CREATION_TRUST_REVIEW }),
  );
  await page.route(/\/api\/sessions(\?.*)?$/, async (r) => {
    if (r.request().method() !== "POST") {
      return r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: opts.sessions ?? [sessionStub()], workspace_ordering: [] },
      });
    }
    const body = JSON.parse(r.request().postData() || "{}");
    created.push(body);
    if ((await opts.onCreate?.(body, r)) === undefined) return r.fulfill({ json: { session: { id: "new-session" } } });
  });
  return created;
}

/** Mock the APIs, open the dashboard at a desktop size, and optionally open the wizard on the seeded project. */
export async function startWizard(page: Page, opts: WizardMockOptions & { project?: boolean } = {}) {
  const created = await mockWizardApis(page, opts);
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/");
  if (opts.project !== false) {
    await openWizard(page);
    await selectProject(page, "/tmp/example");
  }
  return created;
}
