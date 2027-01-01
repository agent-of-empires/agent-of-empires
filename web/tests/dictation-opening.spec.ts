// The order of microphone and sound, and a sound that never starts, exist only in a browser.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

declare global {
  interface Window {
    seen: { steps: string[]; tracks: MediaStreamTrack[]; sounds: AudioContext[] };
  }
}

// With the service worker on, WebKit stops answering once page routes fake the API.
test.use({ ...iPhone13, serviceWorkers: "block" });

/** How each microphone in turn behaves; the last one works. */
type Kind = "never comes" | "gives no sound" | "comes while the page is hidden" | "works";

function phone(kinds: Kind[]) {
  const Sound = AudioContext;
  const seen = { steps: [] as string[], tracks: [] as MediaStreamTrack[], sounds: [] as AudioContext[] };
  let kind: Kind = "works";
  // On the window, as WebKit can drop what is set on an object that only its own wrapper holds.
  const kept: (AudioContext | AudioNode)[] = [];
  window.seen = seen;
  Object.assign(window, { media: navigator.mediaDevices, kept });
  window.AudioContext = class extends Sound {
    constructor() {
      super();
      seen.sounds.push(this);
      seen.steps.push("sound");
      if (kind !== "gives no sound") return;
      void super.suspend();
      this.resume = () => new Promise(() => {});
    }
  };
  let hidden = false;
  Object.defineProperty(document, "hidden", { get: () => hidden });
  navigator.mediaDevices.getUserMedia = async () => {
    kind = kinds.shift()!;
    seen.steps.push("microphone");
    hidden = kind === "comes while the page is hidden";
    if (kind === "never comes") {
      // The next timer is the limit for it, of half a minute.
      const { setTimeout } = window;
      window.setTimeout = ((run: () => void) => {
        window.setTimeout = setTimeout;
        return setTimeout(run, 300);
      }) as typeof setTimeout;
      return new Promise(() => {});
    }
    const context = new Sound();
    const tone = context.createOscillator();
    const out = context.createMediaStreamDestination();
    tone.connect(out);
    tone.start();
    seen.tracks.push(...out.stream.getTracks());
    kept.push(context, tone, out);
    return out.stream;
  };
}

for (const kinds of [
  ["never comes", "works"],
  ["gives no sound", "works"],
  ["gives no sound", "never comes", "works"],
  ["comes while the page is hidden", "works"],
] as Kind[][]) {
  test(`a microphone that ${kinds.join(", then ")}: each failure says so, and Try again opens a new one`, async ({
    page,
  }) => {
    await page.addInitScript(phone, kinds);
    await page.route("**/api/speech", (r) => {
      const connection = { provider: "own", address: "http://localhost:8090", model: "asr", signed_in: false };
      return r.fulfill({ json: { connection, local_server: null, cloud_providers: [] } });
    });
    await openStructuredSession(page, await mockAcpSession(page));
    await page.getByRole("textbox", { name: "Message" }).tap();
    const seen = () =>
      page.evaluate(() => {
        const { steps, tracks, sounds } = window.seen;
        return {
          order: steps.slice(steps.indexOf("microphone")).join(),
          on: tracks.filter((track) => track.readyState === "live").length,
          sounds: sounds.filter(({ state }) => state !== "closed").length,
        };
      });
    // The dashboard's own sound, which the recording has to close.
    await expect.poll(async () => (await seen()).sounds).toBe(1);

    await page.getByRole("button", { name: "Dictate" }).tap();
    const failed = page.getByRole("alert").filter({ hasText: "The microphone sends no sound." });
    for (const [failures] of kinds.slice(0, -1).entries()) {
      await expect.poll(async () => (await seen()).order.split("microphone").length - 2).toBe(failures);
      await expect(failed).toBeVisible({ timeout: 15_000 });
      expect((await seen()).on).toBe(0);
      await failed.getByRole("button", { name: "Try again" }).tap();
    }
    await expect(page.getByRole("button", { name: "Stop dictating" })).toBeVisible();
    await expect.poll(seen).toMatchObject({ on: 1, sounds: 1 });
    expect((await seen()).order.endsWith("microphone,sound")).toBe(true);
  });
}
