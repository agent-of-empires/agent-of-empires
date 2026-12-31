// A plugin page that loads a folder of files, against the real Daemon: its opaque document sends no cookie and, for
// modules and fonts, `Origin: null`, and the policy has to name the folder. Only a browser shows that these fit.

import { mkdirSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { join } from "node:path";
import { test, expect, bootDashboard } from "../helpers/liveTest";
import { resolveAoeBinary } from "../helpers/aoeServe";

const FILES = {
  "aoe-plugin.toml":
    'id = "acme.board"\nname = "Board"\nversion = "1.0.0"\napi_version = 63\n\n[[ui]]\nslot = "page"\nid = "board"\ntitle = "Board"\nentry = "dist/board.html"\nfiles = "dist/board"\n',
  "dist/board.html":
    '<link rel="stylesheet" href="/plugin-page-files/board.css"><p>waiting</p><script type="module" src="/plugin-page-files/board.js"></script>',
  "dist/board/board.css": "p { color: rgb(1, 2, 3) }",
  "dist/board/board.js":
    'const { text } = await import("./parts/later.js"); document.querySelector("p").textContent = text;',
  "dist/board/parts/later.js": 'export const text = "loaded later";',
};

test("a plugin page loads the styles and modules of its folder", async ({ page, spawnServe }) => {
  const serve = await spawnServe({
    authMode: "passphrase",
    preloginViaHarness: true,
    seedFn: ({ tmp, env }) => {
      const src = join(tmp, "acme-board");
      mkdirSync(join(src, "dist/board/parts"), { recursive: true });
      for (const [name, text] of Object.entries(FILES)) writeFileSync(join(src, name), text);
      const res = spawnSync(resolveAoeBinary(), ["plugin", "install", src, "--yes"], { env });
      if (res.status !== 0) throw new Error(`plugin install failed: ${res.stderr?.toString()}`);
    },
  });
  await bootDashboard(page, serve);
  await page.goto(`${serve.baseUrl}/plugins/acme.board/board`);
  const text = page.frameLocator("[data-testid=plugin-page-frame]").locator("p");
  await expect(text).toHaveText("loaded later");
  await expect(text).toHaveCSS("color", "rgb(1, 2, 3)");
});
