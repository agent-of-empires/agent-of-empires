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
    const live_drafts = provider === "own";
    const connection = { provider, address: "http://localhost:8090", model: "asr", signed_in: false, live_drafts };
    return r.fulfill({ json: { connection, local_server: null, cloud_providers: [] } });
  });

test("a cloud provider writes at each pause and hears each second once, and Stop sends a failed piece again", async ({
  page,
}) => {
  await page.addInitScript(speakInPieces);
  await useProvider(page, "elevenlabs");
  const asked: { sound: Buffer; answer: (text?: string) => Promise<void> }[] = [];
  await page.route("**/api/speech/transcriptions", (r) => {
    const sound = r.request().postDataBuffer()!;
    expect(sound.subarray(0, 4).toString()).toBe("RIFF");
    asked.push({
      sound,
      answer: (text) => r.fulfill(text === undefined ? { status: 502, json: {} } : { json: { text } }),
    });
  });
  await openLiveTerminal(page, { mobile: true });

  await page.getByRole("button", { name: "Compose" }).tap();
  const message = page.getByRole("textbox", { name: "Message" });
  await message.fill("Please now");
  await message.evaluate((box: HTMLTextAreaElement) => box.setSelectionRange(6, 6));
  const started = Date.now();
  await page.getByRole("button", { name: "Dictate" }).tap();

  await expect.poll(() => asked.length).toBe(1);
  await asked[0]!.answer("run clippy");
  await expect(message).toHaveValue("Please run clippy now");
  await expect.poll(() => asked.length).toBe(2);
  await asked[1]!.answer();
  // The third piece stays out until after Stop; the rest after it holds the tone at 3.6 s.
  await expect.poll(() => asked.length).toBe(3);
  await expect(page.getByText(/^0:(0[4-9]|[1-5]\d)$/)).toBeVisible();
  await message.press("x");
  await expect(message).toHaveValue("Please run clippy now");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toHaveCount(0);
  await page.getByRole("button", { name: "Stop dictating" }).tap();
  const recorded = (Date.now() - started) / 1000;

  // At Stop the failed piece goes again, and the rest after the last pause.
  await expect.poll(() => asked.length).toBe(5);
  const again = asked.findLastIndex(({ sound }) => sound.equals(asked[1]!.sound));
  await asked[again]!.answer("and rebase");
  await asked[again === 3 ? 4 : 3]!.answer("and push");
  // The piece still out at Stop fails too, and goes again by itself.
  await asked[2]!.answer();
  await expect.poll(() => asked.length).toBe(6);
  expect(asked[5]!.sound.equals(asked[2]!.sound)).toBe(true);
  await asked[5]!.answer("on main");
  await expect(message).toHaveValue("Please run clippy and rebase on main and push now");
  const heard = asked
    .filter((_, i) => i !== 1 && i !== 2)
    .reduce((sum, { sound }) => sum + (sound.length - 44) / 32_000, 0);
  expect(heard).toBeLessThanOrEqual(recorded);
});

test("an own server writes along without a pause, and cancel brings the old text back for good", async ({ page }) => {
  await page.addInitScript(() => {
    // Counts the transcriptions the page has read.
    const json = Response.prototype.json;
    const seen = window as unknown as { heard: number };
    seen.heard = 0;
    Response.prototype.json = function (this: Response) {
      const read = json.call(this);
      if (this.url.endsWith("/api/speech/transcriptions")) void read.finally(() => seen.heard++);
      return read;
    };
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
  const drafts = ["run.", "run clippy on", "run clippy"];
  const late = Promise.withResolvers<void>();
  let held = false;
  await page.route("**/api/speech/transcriptions", async (r) => {
    const text = drafts.shift();
    held ||= text === undefined;
    if (held) await late.promise;
    return r.fulfill({ json: { text: text ?? "a late draft" } });
  });
  await openLiveTerminal(page, { mobile: true });

  await page.getByRole("button", { name: "Compose" }).tap();
  const message = page.getByRole("textbox", { name: "Message" });
  await message.fill("Please");
  await page.getByRole("button", { name: "Dictate" }).tap();
  tapped.resolve();
  await expect(message).toHaveValue("Please run clippy");
  await expect.poll(() => held).toBe(true);
  await page.getByRole("button", { name: "Cancel dictation" }).tap();
  await expect(message).toHaveValue("Please");
  await expect(page.getByRole("button", { name: "Send" })).toBeEnabled();

  const heard = () => page.evaluate(() => (window as unknown as { heard: number }).heard);
  const before = await heard();
  late.resolve();
  await expect.poll(heard).toBe(before + 1);
  await page.evaluate(() => new Promise(requestAnimationFrame));
  await expect(message).toHaveValue("Please");
});
