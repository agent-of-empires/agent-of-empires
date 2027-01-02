// Only WebKit forgets a tap on its way from a plugin page's frame to the dashboard's getUserMedia, and then asks the user
// for the microphone again much sooner.

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { PLUGIN_PAGE_CSP } from "./helpers/pluginPageCsp";
import { mockSessionsList } from "./helpers/sessions";

declare global {
  interface Window {
    asked: boolean[];
  }
}

// With the service worker on, WebKit stops answering once page routes fake the API.
test.use({ serviceWorkers: "block" });
test.skip(({ browserName }) => browserName !== "webkit", "Only WebKit forgets the tap.");

const PAGE = {
  plugin_id: "acme.kit",
  id: "desk",
  title: "Desks",
  icon: "kanban",
  url: "/api/plugins/acme.kit/pages/desk",
  capabilities: ["speech.input"],
};
const bridge = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), "../public/plugin-page-bridge.js"),
  "utf8",
);
const HTML = (script: string) => `<!doctype html>${script}
<button id="speak" style="width: 200px; height: 40px" hidden>Speak</button><script>
const { port1, port2 } = new MessageChannel();
port1.onmessage = ({ data: { event, data } }) => {
  if (event === "context") speak.hidden = !data.speech;
};
window.aoePageBridge?.attach(port1);
speak.onclick = () => port1.postMessage({ aoeBridge: 1, id: 2, method: "speech.start" });
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
</script>`;

// Once the second one fails, WebKit carries a tap over a port too, and the way through the window can go.
for (const [name, script, tapped] of [
  ["with aoe's script, the microphone opens with the page's tap", `<script>${bridge}</script>`, true],
  ["without it, the microphone opens too", "", false],
] as const) {
  test(name, async ({ page }) => {
    // A page may copy only during a tap; WebKit looks for that one where it looks for the microphone's.
    await page.addInitScript(() => {
      const asked: boolean[] = [];
      window.asked = asked;
      Object.defineProperty(navigator, "mediaDevices", {
        value: {
          getUserMedia: () => {
            document.getSelection()!.selectAllChildren(document.body);
            asked.push(document.queryCommandEnabled("copy"));
            return Promise.reject(new DOMException("", "NotAllowedError"));
          },
        },
      });
    });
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
        body: HTML(script),
      }),
    );
    const connection = { provider: "own", address: "http://localhost:8090", model: "asr", signed_in: false };
    await page.route("**/api/speech", (r) =>
      r.fulfill({
        json: { connection: { ...connection, live_drafts: true }, local_server: null, cloud_providers: [] },
      }),
    );
    await page.goto(`/plugins/${PAGE.plugin_id}/${PAGE.id}`);
    await page.frameLocator("[data-testid=plugin-page-frame]").getByRole("button", { name: "Speak" }).click();
    const asked = () => page.evaluate(() => window.asked);
    await expect.poll(async () => (await asked()).length).toBe(1);
    expect(await asked()).toEqual([tapped]);
  });
}
