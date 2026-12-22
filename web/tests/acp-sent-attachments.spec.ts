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

test("a sent image shows its name and sizes, and opens full screen on a tap", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "sent-attachments",
    initialEvents: [
      {
        UserPromptSent: {
          text: "what is wrong here?",
          attachments: [
            { id: "att-img", kind: "image", mime_type: "image/png", name: "screenshot.png", size: 217_088 },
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
  await expect(card.locator("figcaption")).toHaveText("screenshot.png240 × 120 · 212 KB");
  await expect(page.getByRole("button", { name: /notes\.txt/ })).toBeVisible();
  if (SHOTS) await page.getByTestId("user-message-bubble").screenshot({ path: `${SHOTS}/phone-sent-attachments.png` });

  await card.getByRole("img", { name: "screenshot.png" }).tap();
  await expect(page.getByRole("dialog", { name: "screenshot.png" })).toBeVisible();
});
