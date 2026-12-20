// The audio worklet and the WAV it makes exist only in a browser.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openLiveTerminal } from "./helpers/liveTerminal";
import { iPhone13 } from "./helpers/viewports";

test.use(iPhone13);

/** A microphone that hears a short tone, then a pause long enough to end a piece, over and over. */
function speakInPieces() {
  navigator.mediaDevices.getUserMedia = async () => {
    const context = new AudioContext();
    const gain = context.createGain();
    gain.gain.value = 0;
    for (let at = context.currentTime; at < 60; at += 1.2) {
      gain.gain.setValueAtTime(0.2, at);
      gain.gain.setValueAtTime(0, at + 0.3);
    }
    const tone = context.createOscillator();
    const out = context.createMediaStreamDestination();
    tone.connect(gain).connect(out);
    tone.start();
    return out.stream;
  };
}

const useProvider = (page: Page, provider: string, held?: Promise<void>) =>
  page.route("**/api/speech", async (r) => {
    await held;
    const connection = { provider, address: "http://localhost:8090", model: "asr", signed_in: false };
    return r.fulfill({ json: { connection, local_server: null, cloud_providers: [] } });
  });

test("words appear at the caret while speaking, and the final text stays even when a draft arrives after it", async ({
  page,
}) => {
  await page.addInitScript(speakInPieces);
  // A cloud provider bills every request, so it gets one per pause.
  await useProvider(page, "elevenlabs");
  const answers: ((text: string) => Promise<void>)[] = [];
  await page.route("**/api/speech/transcriptions", (r) => {
    expect(r.request().postDataBuffer()?.subarray(0, 4).toString()).toBe("RIFF");
    answers.push((text) => r.fulfill({ json: { text } }));
  });
  await openLiveTerminal(page, { mobile: true });

  await page.getByRole("button", { name: "Compose" }).tap();
  const message = page.getByRole("textbox", { name: "Message" });
  await message.fill("Please now");
  await message.evaluate((box: HTMLTextAreaElement) => box.setSelectionRange(6, 6));
  await page.getByRole("button", { name: "Dictate" }).tap();

  await expect.poll(() => answers.length).toBe(1);
  await answers[0]!("run clippy");
  await expect(message).toHaveValue("Please run clippy now");
  await expect.poll(() => answers.length).toBe(2);
  await message.press("x");
  await expect(message).toHaveValue("Please run clippy now");
  await expect(message).toBeFocused();
  await expect(page.getByRole("button", { name: "Send" })).toBeDisabled();
  await page.getByRole("button", { name: "Stop dictating" }).tap();
  await expect.poll(() => answers.length).toBe(3);
  await answers[2]!("run Clippy and rebase");
  await expect(message).toHaveValue("Please run Clippy and rebase now");
  await expect(page.getByRole("button", { name: "Send" })).toBeEnabled();

  const late = page.waitForResponse("**/api/speech/transcriptions");
  await answers[1]!("a late draft");
  await (await late).finished();
  await page.evaluate(() => new Promise(requestAnimationFrame));
  await expect(message).toHaveValue("Please run Clippy and rebase now");
});

test("an own server writes along without a pause, and cancel brings the old text back", async ({ page }) => {
  await page.addInitScript(() => {
    navigator.mediaDevices.getUserMedia = async () => {
      const context = new AudioContext();
      const tone = context.createOscillator();
      const out = context.createMediaStreamDestination();
      tone.connect(out);
      tone.start();
      return out.stream;
    };
  });
  // The status arrives only after the tap, and still makes the recording write along.
  const tapped = Promise.withResolvers<void>();
  await useProvider(page, "own", tapped.promise);
  const drafts = ["run.", "run clippy on"];
  await page.route("**/api/speech/transcriptions", (r) =>
    r.fulfill({ json: { text: drafts.shift() ?? "run clippy" } }),
  );
  await openLiveTerminal(page, { mobile: true });

  await page.getByRole("button", { name: "Compose" }).tap();
  const message = page.getByRole("textbox", { name: "Message" });
  await message.fill("Please");
  await page.getByRole("button", { name: "Dictate" }).tap();
  tapped.resolve();
  await expect(message).toHaveValue("Please run clippy");
  await page.getByRole("button", { name: "Cancel dictation" }).tap();
  await expect(message).toHaveValue("Please");
  await expect(page.getByRole("button", { name: "Send" })).toBeEnabled();
});
