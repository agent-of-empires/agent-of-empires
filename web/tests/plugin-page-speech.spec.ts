// The microphone, the audio worklet and a sandboxed frame's own tap exist only in a browser.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { PLUGIN_PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList } from "./helpers/sessions";
import { DESKTOP, iPhone13 } from "./helpers/viewports";

const PAGE = {
  plugin_id: "acme.kit",
  id: "desk",
  title: "Desks",
  icon: "kanban",
  url: "/api/plugins/acme.kit/pages/desk",
  capabilities: ["speech.input"],
  placement: "sidebar",
};

// The page keeps a strip free under its field and says where it is; aoe draws the row there.
const FIXTURE = `<!doctype html><meta name="viewport" content="width=device-width">
<style>body { font: 16px system-ui; padding: 16px; color: #ddd } textarea { width: 100%; height: 6em; font: inherit }
#strip { height: 44px } #tall { height: 3000px }</style>
<textarea aria-label="Reply"></textarea><div id="strip"></div><button id="speak" hidden>Speak</button>
<output id="sent"></output><div id="tall"></div><script>
const { port1, port2 } = new MessageChannel();
const reply = document.querySelector("textarea");
let recording = 0;
const place = () => {
  const { x, y, width, height } = strip.getBoundingClientRect();
  const seen = document.elementFromPoint(x + 1, y + height / 2) === strip;
  port1.postMessage({ aoeBridge: 1, id: 4, method: "speech.place", params: { id: recording, strip: seen ? { x, y, width, height } : null } });
};
addEventListener("scroll", place);
port1.onmessage = ({ data: { event, data } }) => {
  if (event === "context") speak.hidden = !data.speech;
  if (event !== "speech") return;
  if (recording !== data.id) { recording = data.id; place(); }
  reply.value = data.text;
  if (data.send) sent.value += data.text;
};
speak.onmousedown = (e) => e.preventDefault();
speak.onclick = () => port1.postMessage({ aoeBridge: 1, id: 2, method: "speech.start", params: { send: true } });
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
</script>`;

function speak() {
  navigator.mediaDevices.getUserMedia = async () => {
    const context = new AudioContext();
    const tone = context.createOscillator();
    const out = context.createMediaStreamDestination();
    tone.connect(out);
    tone.start();
    return out.stream;
  };
}

async function mockSpeechPage(page: Page, fixture = FIXTURE) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => []);
  await page.route("**/api/plugins/ui-state", (r) =>
    r.fulfill({ json: { entries: [], notifications: [], pages: [PAGE] } }),
  );
  await page.route(`**${PAGE.url}/ticket`, (r) => r.fulfill({ status: 204 }));
  await page.route(`**${PAGE.url}`, (r) =>
    r.fulfill({
      contentType: "text/html",
      headers: { "content-security-policy": PLUGIN_PAGE_CSP },
      body: fixture,
    }),
  );
  const connection = { provider: "own", address: "http://localhost:8090", model: "asr", signed_in: false };
  await page.route("**/api/speech", (r) =>
    r.fulfill({
      json: { connection: { ...connection, live_drafts: true }, local_server: null, cloud_providers: [] },
    }),
  );
}

for (const [name, device] of [
  ["a phone", iPhone13],
  ["a wide screen", DESKTOP],
] as const) {
  test.describe(name, () => {
    test.use(device);

    test("a tap in a plugin page dictates into its field, with aoe's own row on the strip it keeps for it", async ({
      page,
    }) => {
      await page.addInitScript(speak);
      await mockSpeechPage(page);
      let final = false;
      await page.route("**/api/speech/transcriptions", (r) =>
        r.fulfill({ json: { text: final ? "Run Clippy again." : "run clipy" } }),
      );
      await page.goto("/plugins/acme.kit/desk");

      const frame = page.frameLocator("[data-testid=plugin-page-frame]");
      await frame.getByRole("button", { name: "Speak" }).click();
      const reply = frame.getByRole("textbox", { name: "Reply" });
      await expect(reply).toHaveValue("run clipy");
      const row = page.getByTestId("plugin-page-dictation");
      const strip = frame.locator("#strip");
      const same = async () => {
        const [a, b] = [(await row.boundingBox())!, (await strip.boundingBox())!];
        return Math.max(Math.abs(a.x - b.x), Math.abs(a.y - b.y), Math.abs(a.width - b.width)) < 1;
      };
      await expect.poll(same).toBe(true);

      // Out of sight, the row and its Stop go to the bottom of the page.
      await frame.locator("body").evaluate(() => scrollTo(0, 1500));
      const bottom = async () => {
        const [a, b] = [(await row.boundingBox())!, (await page.getByTestId("plugin-page-frame").boundingBox())!];
        return Math.round(b.y + b.height - a.y - a.height);
      };
      await expect.poll(bottom).toBe(0);
      await frame.locator("body").evaluate(() => scrollTo(0, 0));
      await expect.poll(same).toBe(true);

      final = true;
      await reply.focus();
      // A recording under half a second counts as nothing heard.
      await expect(row.getByText(/^(?!0:00$)\d+:\d\d$/)).toBeVisible();
      const send = page.getByRole("button", { name: "Stop and send" });
      await (device === iPhone13 ? send.tap() : send.click());
      await expect(frame.getByRole("status")).toHaveText("Run Clippy again.");
      await expect(reply).toHaveValue("Run Clippy again.");
      await expect(reply).toBeFocused();
      await expect(row).toBeHidden();
    });
  });
}

test.describe("a problem on a phone", () => {
  test.use(iPhone13);

  test("Close on a short strip takes a click just outside its drawn edge", async ({ page }) => {
    await page.addInitScript(() => {
      navigator.mediaDevices.getUserMedia = () => Promise.reject(new DOMException("", "NotFoundError"));
    });
    await mockSpeechPage(page, FIXTURE.replace("#strip { height: 44px }", "#strip { height: 32px }"));
    await page.goto("/plugins/acme.kit/desk");
    const frame = page.frameLocator("[data-testid=plugin-page-frame]");
    const row = page.getByTestId("plugin-page-dictation");
    const strip = frame.locator("#strip");
    // The row stands on the strip's bottom edge.
    const offset = async () => {
      const [a, b] = [(await row.boundingBox())!, (await strip.boundingBox())!];
      return Math.max(Math.abs(a.x - b.x), Math.abs(a.y + a.height - b.y - b.height));
    };
    // Without the row's room above and beside Close, the row clips these two.
    for (const side of ["above", "beside"]) {
      await frame.getByRole("button", { name: "Speak" }).click();
      await expect(row.getByRole("alert")).toHaveText("No microphone was found.");
      await expect(row.getByRole("button")).toHaveCount(1);
      await expect.poll(offset).toBeLessThan(1);
      const box = (await row.getByRole("button", { name: "Close" }).boundingBox())!;
      if (side === "above") await page.mouse.click(box.x + box.width / 2, box.y - 1);
      else await page.mouse.click(box.x + box.width + 1, box.y + box.height / 2);
      await expect(row, side).toBeHidden();
    }
  });
});
