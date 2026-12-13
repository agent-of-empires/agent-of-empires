import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

const PNG_1X1_B64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

test("Enter sends a staged image with no text on an idle session", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-attachment-only-enter",
    initialEvents: [{ PromptCapabilities: { image: true, audio: false, embedded_context: false } }, stopped()],
  });
  const posts: { url: string; body: { text?: string; attachments?: { kind: string; name?: string }[] } }[] = [];
  page.on("request", (req) => {
    if (req.method() === "POST" && /\/acp\/prompt$|\/queue$/.test(new URL(req.url()).pathname)) {
      posts.push({ url: req.url(), body: JSON.parse(req.postData() ?? "{}") });
    }
  });
  await openStructuredSession(page, mock);

  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await expect(composer).toBeVisible({ timeout: 10_000 });
  await expect(page.getByRole("button", { name: /Attach files/ })).toBeEnabled();
  await page.locator('input[type="file"]').setInputFiles({
    name: "shot.png",
    mimeType: "image/png",
    buffer: Buffer.from(PNG_1X1_B64, "base64"),
  });
  await expect(page.getByRole("img", { name: "shot.png" })).toBeVisible();

  await composer.press("Enter");

  await expect.poll(() => posts.length, { timeout: 5_000 }).toBe(1);
  expect(posts[0]!.body.text ?? "").toBe("");
  expect(posts[0]!.body.attachments).toHaveLength(1);
  expect(posts[0]!.body.attachments![0]).toMatchObject({ kind: "image", name: "shot.png" });
  await expect(page.getByRole("img", { name: "shot.png" })).toHaveCount(0);
});

test.describe("touch", () => {
  test.use({ viewport: { width: 375, height: 812 }, hasTouch: true, isMobile: true });

  test("Enter with a staged image and no text sends nothing", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "story-attachment-only-touch-enter",
      initialEvents: [{ PromptCapabilities: { image: true, audio: false, embedded_context: false } }, stopped()],
    });
    let posts = 0;
    page.on("request", (req) => {
      if (req.method() === "POST" && /\/acp\/prompt$|\/queue$/.test(new URL(req.url()).pathname)) posts++;
    });
    await openStructuredSession(page, mock);

    const composer = page.getByRole("textbox", { name: /Send a message/i });
    await expect(composer).toBeVisible({ timeout: 10_000 });
    await expect(page.getByRole("button", { name: /Attach files/ })).toBeEnabled();
    await page.locator('input[type="file"]').setInputFiles({
      name: "shot.png",
      mimeType: "image/png",
      buffer: Buffer.from(PNG_1X1_B64, "base64"),
    });
    await expect(page.getByRole("img", { name: "shot.png" })).toBeVisible();

    await composer.press("Enter");

    await expect(composer).toHaveValue("\n");
    await expect(page.getByRole("img", { name: "shot.png" })).toBeVisible();
    expect(posts).toBe(0);
  });
});

test("Enter with no text and no attachment sends nothing", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-empty-enter",
    initialEvents: [{ PromptCapabilities: { image: true, audio: false, embedded_context: false } }, stopped()],
  });
  await openStructuredSession(page, mock);

  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await expect(composer).toBeVisible({ timeout: 10_000 });
  await composer.press("Enter");
  await composer.fill("probe");
  await composer.press("Enter");

  await expect.poll(() => mock.promptBodies.length, { timeout: 5_000 }).toBe(1);
  expect(mock.promptBodies[0]?.text).toBe("probe");
});
