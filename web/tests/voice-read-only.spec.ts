// A read-only daemon still draws the composer microphone (#6874). Opening the panel
// has to explain the refusal rather than listen or send.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

const STARTS = "__voiceRecognitionStarts";

test("a read-only server opens voice mode without listening or sending", async ({ page }) => {
  // The stub records every `start`, so "no recognition" is an observation rather
  // than the panel failing to render.
  await page.addInitScript(() => {
    const starts: string[] = [];
    const globals = window as unknown as Record<string, unknown>;
    globals.__voiceRecognitionStarts = starts;
    class FakeRecognition {
      continuous = false;
      interimResults = false;
      lang = "";
      onresult = null;
      onerror = null;
      onend = null;
      start() {
        starts.push("start");
      }
      stop() {}
      abort() {}
    }
    globals.SpeechRecognition = FakeRecognition;
  });

  const mock = await mockAcpSession(page, { title: "voice-read-only", about: { read_only: true } });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  await page.getByRole("button", { name: "Voice mode" }).click();
  const panel = page.getByTestId("voice-mode");
  await expect(panel).toContainText("This dashboard is read-only, so it cannot send a command.");
  // Scoped to the action row: the header also has a "Close voice mode" button.
  await expect(panel.getByRole("button", { name: "Close", exact: true })).toBeVisible();

  const starts = await page.evaluate((key) => (window as unknown as Record<string, unknown>)[key] as string[], STARTS);
  expect(starts).toEqual([]);
  expect(mock.promptBodies).toEqual([]);
});
