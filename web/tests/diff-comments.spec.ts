import { test, expect } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";
import { Page } from "@playwright/test";
import { clickSidebarSession } from "./helpers/sidebar";
import { makePatch } from "./helpers/patch";
import { RUNTIME_PROTOCOL_VERSION } from "../src/lib/generated/runtimeProtocol";

// In-diff comments end-to-end against the @pierre/diffs renderer.
// - Both structured and terminal sessions can annotate lines and ranges.
// - Structured sends use a typed ACP prompt; terminal sends use the agent
//   pane's session send endpoint with the assembled markdown.
// - Comments persist to localStorage and reload back into the UI.

const FILE_PATH = "src/example.ts";

const DIFF_FILES_RESPONSE = {
  files: [
    {
      path: FILE_PATH,
      old_path: null,
      status: "modified",
      additions: 3,
      deletions: 1,
    },
  ],
  per_repo_bases: [{ base_branch: "main" }],
  warning: null,
};

// New-side line 3 is `function greet`, line 4 is `return ...`.
const DIFF_FILE_RESPONSE = {
  file: {
    path: FILE_PATH,
    old_path: null,
    status: "modified",
    additions: 3,
    deletions: 1,
  },
  old_content: 'import { useState } from "react";\nconst x = 42;\nexport default x;\n',
  new_content:
    'import { useState } from "react";\n' +
    "const x: number = 42;\n" +
    "function greet(name: string): string {\n" +
    "  return `Hello, ${name}`;\n" +
    "export default x;\n",
  is_binary: false,
  truncated: false,
};
(DIFF_FILE_RESPONSE as { patch?: string }).patch = makePatch(
  FILE_PATH,
  DIFF_FILE_RESPONSE.old_content,
  DIFF_FILE_RESPONSE.new_content,
);

interface SetupOpts {
  structuredView?: boolean;
  acpWorkerState?: "absent" | "resuming" | "running";
}

async function setup(page: Page, opts: SetupOpts = {}) {
  const structuredView = opts.structuredView ?? true;
  const acpWorkerState = opts.acpWorkerState ?? "running";
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  for (const path of [
    "settings",
    "themes",
    "agents",
    "profiles",
    "groups",
    "devices",
    "docker/status",
    "about",
    "system/update-status",
  ]) {
    await page.route(`**/api/${path}`, (r) =>
      r.fulfill({
        json:
          path === "docker/status" || path === "about" || path === "settings" || path === "system/update-status"
            ? {}
            : [],
      }),
    );
  }
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() === "POST") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: [
          sessionResponse({
            id: "sess-1",
            title: "diff-comments-test",
            group_path: "/tmp",
            status: "Running",
            view: structuredView ? "structured" : "terminal",
            acp_worker_state: acpWorkerState,
            claude_fullscreen: false,
          }),
        ],
        workspace_ordering: [],
      },
    });
  });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await page.route("**/api/sessions/*/terminal", (r) => r.fulfill({ status: 200, body: "" }));
  await page.route("**/api/sessions/*/diff/files", (r) => r.fulfill({ json: DIFF_FILES_RESPONSE }));
  await page.route(/\/api\/sessions\/[^/]+\/diff\/file\?/, (r) => r.fulfill({ json: DIFF_FILE_RESPONSE }));
  await page.route("**/api/sessions/*/acp/**", (r) => r.fulfill({ json: {} }));
  await page.routeWebSocket(/\/sessions\/.*\/(ws|acp-ws)$/, () => {
    // No-op: we don't need a working stream for diff comment tests.
  });
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (route) => {
    route.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
  });
}

async function openSessionAndFile(page: Page) {
  await page.goto("/");
  await expect(page.locator("header")).toBeVisible();
  await clickSidebarSession(page, "diff-comments-test");
  await page.getByTestId("right-dock-toggle").click();
  await expect(page.getByText("example.ts").first()).toBeVisible({
    timeout: 10000,
  });
  await page.getByText("example.ts").first().click();
  await expect(page.getByText("import { useState }").first()).toBeVisible({
    timeout: 10000,
  });
}

/** Select one line via its gutter number cell (inside a shadow root), which opens the comment form. */
function gutterLine(page: Page, lineNum: number) {
  return page.locator("[data-line-number-content]").filter({ hasText: new RegExp(`^${lineNum}$`) });
}

async function startSingleLineComment(page: Page, lineNum: number) {
  await gutterLine(page, lineNum).first().click();
}

async function selectRange(page: Page, startLine: number, endLine: number) {
  await gutterLine(page, startLine).first().click();
  await gutterLine(page, endLine)
    .first()
    .click({ modifiers: ["Shift"] });
}

test.use({ viewport: { width: 1280, height: 900 } });

test.describe("Diff comments (#928)", () => {
  test("range select across two lines in the same hunk", async ({ page }) => {
    await setup(page);
    await openSessionAndFile(page);
    await selectRange(page, 3, 4);
    const textarea = page.getByPlaceholder(/Leave a comment \(markdown supported\)/);
    await expect(textarea).toBeVisible();
    await expect(page.getByText("lines 3-4 (new)").first()).toBeVisible();
    await textarea.fill("fix the function body");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("lines 3-4 (new)").first()).toBeVisible();
  });

  test("a saved single-line comment renders inline, counts in the banner, and survives reload", async ({ page }) => {
    await setup(page);
    await openSessionAndFile(page);
    await startSingleLineComment(page, 3);
    const textarea = page.getByPlaceholder(/Leave a comment \(markdown supported\)/);
    await textarea.fill("nit");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(textarea).toHaveCount(0);
    await expect(page.getByText("line 3 (new)").first()).toBeVisible();
    await expect(page.getByText(/^1 comment$/).first()).toBeVisible();
    // The banner renders once per mounted right pane.

    await page.reload();
    await expect(page.locator("header")).toBeVisible();
    await clickSidebarSession(page, "diff-comments-test");
    await expect(page.getByText(/^1 comment$/).first()).toBeVisible();
    await page.getByText("example.ts").first().click();
    await expect(page.getByText("nit").first()).toBeVisible();
  });

  test("send dialog POSTs structured body to /acp/prompt/diff-comments and clears comments on success", async ({
    page,
  }) => {
    await setup(page);
    interface CapturedBody {
      intro?: string;
      outro?: string;
      isMultiRepo?: boolean;
      comments?: Array<{ body?: string }>;
      assembledMarkdown?: string;
    }
    let captured: CapturedBody | null = null;
    await page.route("**/api/sessions/*/acp/prompt/diff-comments", (r) => {
      captured = JSON.parse(r.request().postData() || "{}");
      return r.fulfill({ json: {} });
    });
    const seenSignals: string[] = [];
    await page.route("**/api/telemetry/seen", (r) => {
      try {
        const body = JSON.parse(r.request().postData() || "{}");
        if (typeof body.surface === "string") seenSignals.push(body.surface);
      } catch {
        // Ignore unparseable bodies.
      }
      return r.fulfill({ status: 204, body: "" });
    });
    await openSessionAndFile(page);
    await startSingleLineComment(page, 3);
    await page.getByPlaceholder(/Leave a comment \(markdown supported\)/).fill("**rename** this please");
    await page.getByRole("button", { name: "Save" }).click();
    await page
      .getByRole("button", { name: /^Send$/ })
      .first()
      .click();
    await expect(page.getByText("Send diff comments")).toBeVisible();
    await expect(page.getByPlaceholder(/Anything you want to say/)).toBeFocused();
    await page.getByPlaceholder(/Anything you want to say/).fill("Hey:");
    // The dialog's Send button is the last in the DOM.
    await page
      .getByRole("button", { name: /^Send$/ })
      .last()
      .click();
    await expect.poll(() => captured?.assembledMarkdown).toBeTruthy();
    expect(captured?.intro).toBe("Hey:");
    expect(captured?.outro).toBe("Please address these comments.");
    expect(captured?.isMultiRepo).toBe(false);
    expect(captured?.comments).toHaveLength(1);
    expect(captured?.comments?.[0]?.body).toContain("rename");
    expect(captured?.assembledMarkdown).toContain("Hey:");
    expect(captured?.assembledMarkdown).toContain("## Diff comments");
    expect(captured?.assembledMarkdown).toContain("rename");
    expect(captured?.assembledMarkdown).toContain("Please address these comments.");
    expect(captured?.assembledMarkdown).not.toContain("aoe:diff-comments");
    await expect(page.getByText(/^1 comment$/)).toHaveCount(0);
    // #1881 usage signal.
    await expect.poll(() => seenSignals).toContain("diff_comments");
  });

  test("terminal session annotates a diff and sends its feedback to the agent pane", async ({ page }) => {
    await setup(page, { structuredView: false, acpWorkerState: "absent" });
    let sent: { message?: string } | null = null;
    await page.route("**/api/sessions/*/send", (r) => {
      sent = JSON.parse(r.request().postData() || "{}");
      return r.fulfill({ json: { sent: true } });
    });
    await openSessionAndFile(page);
    await selectRange(page, 3, 4);
    const textarea = page.getByPlaceholder(/Leave a comment \(markdown supported\)/);
    await expect(textarea).toBeVisible();
    await textarea.fill("fix the greeting");
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByText("lines 3-4 (new)").first()).toBeVisible();
    const send = page.getByRole("button", { name: /^Send$/ }).first();
    await expect(send).toBeEnabled();
    await send.click();
    await page.getByPlaceholder(/Anything you want to say/).fill("Review this:");
    await page
      .getByRole("button", { name: /^Send$/ })
      .last()
      .click();
    await expect.poll(() => sent?.message).toContain("fix the greeting");
    expect(sent?.message).toContain("src/example.ts");
    expect(sent?.message).toContain("lines 3-4 (new)");
    expect(sent?.message).toContain("Review this:");
    await expect(page.getByText(/^1 comment$/)).toHaveCount(0);
  });

  // A dormant worker is woken by the send, so Send stays enabled.
  test("send still works when the worker is absent (dormant session auto-wakes)", async ({ page }) => {
    await setup(page, { structuredView: true, acpWorkerState: "absent" });
    let posted = false;
    await page.route("**/api/sessions/*/acp/prompt/diff-comments", (r) => {
      posted = true;
      return r.fulfill({ json: {} });
    });
    await openSessionAndFile(page);
    await startSingleLineComment(page, 3);
    await page.getByPlaceholder(/Leave a comment \(markdown supported\)/).fill("nit");
    await page.getByRole("button", { name: "Save" }).click();
    await page
      .getByRole("button", { name: /^Send$/ })
      .first()
      .click();
    await expect(page.getByText("Send diff comments")).toBeVisible();
    await page
      .getByRole("button", { name: /^Send$/ })
      .last()
      .click();
    await expect.poll(() => posted).toBe(true);
  });
});
