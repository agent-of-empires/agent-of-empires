// A refused voice command reports its own failure (#6874). An earlier refusal left a banner
// on screen, so a loop that read that banner instead of its own send would sit in "Waiting
// for the agent to finish the turn." with nothing said. The two refusals say different
// things, so reporting the old one is visible here.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

const SAY = "__voiceSay";

test("a refused voice command reports the failure instead of waiting on the banner", async ({ page }) => {
  // The panel needs a speech engine, and the spec speaks through the panel's own handler.
  await page.addInitScript(() => {
    const globals = window as unknown as Record<string, unknown>;
    globals.__voiceSay = () => {};
    class FakeRecognition {
      continuous = false;
      interimResults = false;
      lang = "";
      onresult: ((event: unknown) => void) | null = null;
      onerror = null;
      onend = null;
      start() {
        globals.__voiceSay = (text: string) =>
          this.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: text } }] });
      }
      stop() {}
      abort() {}
    }
    globals.SpeechRecognition = FakeRecognition;
  });

  const mock = await mockAcpSession(page, {
    title: "voice-refused",
    refusePrompt: [
      { status: 500, body: "the earlier refusal" },
      { status: 500, body: "boom" },
    ],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  // The composer's own refusal leaves the banner up, with the words the next one repeats.
  const composer = page.getByRole("textbox", { name: /Send a message/i });
  await composer.fill("first try");
  await composer.press("Enter");
  await expect(page.getByText(/Could not send prompt \(500\)/).first()).toBeVisible();

  await page.getByRole("button", { name: "Voice mode" }).click();
  const panel = page.getByTestId("voice-mode");
  // Review each command, so the spec decides when the refusal happens.
  await panel.getByTestId("voice-auto-send").uncheck();
  await page.evaluate((key) => {
    (window as unknown as Record<string, (text: string) => void>)[key]?.("run the tests");
  }, SAY);
  await expect(panel.getByTestId("voice-candidate")).toHaveText("run the tests");

  await panel.getByRole("button", { name: "Send", exact: true }).click();

  // It has to report this send's failure, not wait for a turn that never started, and not
  // report the banner the earlier refusal left behind.
  await expect(panel).toContainText("Could not send prompt (500). boom");
  await expect(panel).not.toContainText("the earlier refusal");
  await expect(panel).not.toContainText("Waiting for the agent to finish the turn.");
  expect(mock.promptBodies.map((b) => b.text)).toEqual(["first try", "run the tests"]);
});
