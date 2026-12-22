import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

const SHOTS = process.env.SENT_ATTACHMENT_SHOTS;

// A 240x120 grayscale PNG, so the browser reports a real natural size.
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAPAAAAB4CAAAAADp3SD7AAAAiklEQVR42u3PMQEAAAwCIKMb3Qr7Bw1In4mwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsPDVAKaPQ0nV9Z3zAAAAAElFTkSuQmCC",
  "base64",
);

test.use(iPhone13);

const NAME = "Screenshot 2026-12-22 at 13.45.02.png";

test("a sent image shows its name and sizes, and opens full screen with its full name on a tap", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "sent-attachments",
    initialEvents: [
      {
        UserPromptSent: {
          text: "what is wrong here?",
          attachments: [
            { id: "att-img", kind: "image", mime_type: "image/png", name: NAME, size: 217_088 },
            { id: "att-doc", kind: "resource", mime_type: "text/plain", name: "notes.txt", size: 5 },
          ],
        },
      },
      stopped(),
    ],
  });
  // Registered after the mock: Playwright tries the latest route first, and the mock's catch-all would win.
  await page.route("**/api/sessions/sess-1/acp/attachments/att-img", (route) =>
    route.fulfill({ contentType: "image/png", body: PNG }),
  );
  await openStructuredSession(page, mock);

  const card = page.getByTestId("user-image");
  await expect(card.locator("figcaption")).toHaveText(`${NAME}240 × 120 · 212 KB`);
  // The card's 150px truncates a name this long, so the lightbox is where it reads in full.
  expect(await card.getByText(NAME).evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
  await expect(page.getByRole("button", { name: /notes\.txt/ })).toBeVisible();
  if (SHOTS) await page.getByTestId("user-message-bubble").screenshot({ path: `${SHOTS}/phone-sent-attachments.png` });

  await card.getByRole("img", { name: NAME }).tap();
  const lightbox = page.getByRole("dialog", { name: NAME });
  await expect(lightbox.getByText(NAME, { exact: true })).toBeVisible();
});
