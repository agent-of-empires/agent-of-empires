import type { Page, Route } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";
import {
  diffFileResponse,
  diffFilesResponse,
  mockDiffFileContents,
  mockDiffFiles,
  openDiffFile,
} from "./helpers/diffMocks";
import { pickPhoneView } from "./helpers/phoneViews";
import { clickSidebarSession } from "./helpers/sidebar";

test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64",
);
const servePng = (route: Route) => route.fulfill({ contentType: "image/png", body: PNG });

const imageCall = (size: [number, number], mimeType = "image/png") => [
  toolCallStarted({ id: "shot", name: "Screenshot", kind: "other", args_preview: "{}" }),
  {
    ToolCallCompleted: {
      tool_call_id: "shot",
      is_error: false,
      content: "",
      output: [{ kind: "image", mime_type: mimeType, stored: { seq: 2, index: 0, hash: "0", size } }],
    },
  },
];

/** Holds every media request until the test answers it, in the order they arrived. */
async function holdMedia(page: Page) {
  const held: { sessionId: string; route: Route }[] = [];
  await page.route("**/api/sessions/*/acp/media/**", (route) => {
    held.push({ sessionId: new URL(route.request().url()).pathname.split("/")[3]!, route });
  });
  return held;
}

test("a kept view hidden behind another Session stops loading media until it is shown again", async ({ page }) => {
  await page.addInitScript(() => {
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ persistentStructuredViews: true }));
  });
  const mock = await mockAcpSession(page, {
    title: "media-first",
    otherTitle: "media-second",
    initialEvents: [...imageCall([400, 300]), stopped()],
  });
  const held = await holdMedia(page);
  const sessionsAsked = () => held.map(({ sessionId }) => sessionId);
  const shownImage = page.locator('[aria-hidden="false"]').getByAltText("tool output image (image/png)");
  const other = `${mock.sessionId}-other`;

  await openStructuredSession(page, mock);
  await expect.poll(sessionsAsked).toEqual([mock.sessionId]);

  const abandoned = page.waitForEvent("requestfailed", (request) => request === held[0]!.route.request());
  await clickSidebarSession(page, "media-second");
  await abandoned;
  await expect(page.locator('[aria-hidden="true"]').getByText("image (image/png)")).toBeAttached();
  await expect.poll(sessionsAsked).toEqual([mock.sessionId, other]);
  await servePng(held[1]!.route);
  await expect(shownImage).toBeVisible();
  expect(sessionsAsked()).toEqual([mock.sessionId, other]);

  await clickSidebarSession(page, "media-first");
  await expect.poll(sessionsAsked).toEqual([mock.sessionId, other, mock.sessionId]);
  await servePng(held[2]!.route);
  await expect(shownImage).toBeVisible();
});

test("a phone conversation hidden behind the Terminal stops loading media until it is shown again", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const mock = await mockAcpSession(page, {
    title: "media-phone",
    initialEvents: [...imageCall([400, 300]), stopped()],
  });
  await page.route("**/api/sessions/*/terminal*", (route) => route.fulfill({ status: 200, body: "" }));
  const held = await holdMedia(page);
  await openStructuredSession(page, mock);
  await expect.poll(() => held.length).toBe(1);

  const abandoned = page.waitForEvent("requestfailed", (request) => request === held[0]!.route.request());
  await pickPhoneView(page, "Terminal");
  await abandoned;
  await expect(page.getByTestId("mobile-paired-layer")).toBeVisible();
  expect(held).toHaveLength(1);

  await pickPhoneView(page, "Agent");
  await expect.poll(() => held.length).toBe(2);
  await servePng(held[1]!.route);
  await expect(page.getByAltText("tool output image (image/png)")).toBeVisible();
});

test("a desktop conversation hidden behind a file or a maximized dock stops loading media", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "media-desktop",
    initialEvents: [...imageCall([400, 300]), stopped()],
  });
  await mockDiffFiles(page, diffFilesResponse([{ path: "src/example.ts" }]));
  await mockDiffFileContents(page, diffFileResponse({ path: "src/example.ts" }, "1\n", "2\n"));
  const held = await holdMedia(page);
  const abandoned = (index: number) =>
    page.waitForEvent("requestfailed", (request) => request === held[index]!.route.request());
  await openStructuredSession(page, mock);
  await expect.poll(() => held.length).toBe(1);

  await page.getByTestId("right-dock-toggle").click();
  const behindFile = abandoned(0);
  await openDiffFile(page, "example.ts");
  await behindFile;
  await page.getByTestId("main-view-tab-agent").click();
  await expect.poll(() => held.length).toBe(2);

  const behindDock = abandoned(1);
  await page.getByRole("button", { name: "Maximize panel" }).click();
  await behindDock;
  await page.getByRole("button", { name: "Restore panel" }).click();
  await expect.poll(() => held.length).toBe(3);
  await servePng(held[2]!.route);
  await expect(page.getByAltText("tool output image (image/png)")).toBeVisible();
});

test("a desktop conversation behind the panels' sheet keeps loading media", async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 800 });
  const mock = await mockAcpSession(page, {
    title: "media-sheet",
    initialEvents: [...imageCall([400, 300]), stopped()],
  });
  const held = await holdMedia(page);
  await openStructuredSession(page, mock);
  await expect.poll(() => held.length).toBe(1);

  await page.getByTestId("right-dock-toggle").click();
  await expect(page.getByTestId("right-dock-sheet-backdrop")).toBeVisible();
  await servePng(held[0]!.route);
  await expect(page.getByAltText("tool output image (image/png)")).toBeVisible();
  expect(held).toHaveLength(1);
});

test("a short image above the reader fails, retries and loads without moving the text", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const mimeType = `image/png; comment=${"long words ".repeat(20)}`;
  const paragraphs = Array.from({ length: 40 }, (_, i) => `Paragraph ${i}.`).join("\n\n");
  const mock = await mockAcpSession(page, {
    title: "media-short",
    initialEvents: [...imageCall([300, 8], mimeType), agentMessageChunk(paragraphs), stopped()],
  });
  const held = await holdMedia(page);
  await openStructuredSession(page, mock);

  const viewport = page.getByTestId("acp-viewport");
  const reading = viewport.getByText("Paragraph 20.", { exact: true });
  await expect(reading).toBeVisible();
  await expect.poll(() => held.length).toBe(1);
  await viewport.hover();
  await page.mouse.wheel(0, -100);
  const fromEnd = () => viewport.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
  await expect.poll(fromEnd).toBeGreaterThanOrEqual(99);
  const label = viewport.getByText(/^image \(image\/png/);
  await expect(label).not.toBeInViewport();
  const top = async () => (await reading.boundingBox())!.y;
  const before = await top();

  await held[0]!.route.fulfill({ status: 500 });
  const retry = viewport.getByRole("button", { name: /Try again/ });
  await expect(retry).toBeAttached();
  expect(await top()).toBe(before);

  await retry.dispatchEvent("click");
  await expect.poll(() => held.length).toBe(2);
  expect(await top()).toBe(before);

  await servePng(held[1]!.route);
  const image = viewport.getByAltText(/^tool output image/);
  await expect.poll(() => image.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth)).toBe(1);
  await expect(image).not.toBeInViewport();
  expect(await top()).toBe(before);
});
