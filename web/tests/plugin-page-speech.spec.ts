// The microphone, the audio worklet and a sandboxed frame's own tap exist only in a browser.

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

const FIXTURE = `<!doctype html><meta name="viewport" content="width=device-width">
<style>body { font: 16px system-ui; padding: 16px; color: #ddd } textarea { width: 100%; height: 6em; font: inherit }</style>
<textarea aria-label="Reply"></textarea><button id="speak" hidden>Speak</button><script>
const { port1, port2 } = new MessageChannel();
port1.onmessage = ({ data: { event, data } }) => {
  if (event === "context") speak.hidden = !data.speech;
  if (event === "speech") document.querySelector("textarea").value = data.text;
};
speak.onclick = () => port1.postMessage({ aoeBridge: 1, id: 2, method: "speech.start" });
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

for (const [name, device] of [
  ["a phone", iPhone13],
  ["a wide screen", DESKTOP],
] as const) {
  test.describe(name, () => {
    test.use(device);

    test("a tap in a plugin page dictates into its field, and the dashboard shows who listens", async ({ page }) => {
      await page.addInitScript(speak);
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
          body: FIXTURE,
        }),
      );
      const connection = { provider: "own", address: "http://localhost:8090", model: "asr", signed_in: false };
      await page.route("**/api/speech", (r) =>
        r.fulfill({
          json: { connection: { ...connection, live_drafts: true }, local_server: null, cloud_providers: [] },
        }),
      );
      let final = false;
      await page.route("**/api/speech/transcriptions", (r) =>
        r.fulfill({ json: { text: final ? "Run Clippy again." : "run clipy" } }),
      );
      await page.goto("/plugins/acme.kit/desk");

      const frame = page.frameLocator("[data-testid=plugin-page-frame]");
      await frame.getByRole("button", { name: "Speak" }).click();
      const reply = frame.getByRole("textbox", { name: "Reply" });
      await expect(reply).toHaveValue("run clipy");
      const sign = page.getByRole("banner").getByRole("group", { name: "Desks is listening" });
      // A recording under half a second counts as nothing heard.
      await expect(sign.getByText(/^0:0[1-9]$/)).toBeVisible();

      final = true;
      await sign.getByRole("button", { name: "Stop dictating" }).click();
      await expect(reply).toHaveValue("Run Clippy again.");
      await expect(sign).toHaveCount(0);
    });
  });
}
