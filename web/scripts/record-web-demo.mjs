// Record the web dashboard demo GIFs against a real `aoe serve` backend.
// Desktop: create a Claude Code session in the structured (ACP) view through
// the wizard, send a message, and show its status update in the sidebar; then
// open the review panel on a background agent's worktree (--diff-session,
// default "Delete endpoint", set up as for mobile) and show a file's diff.
// Mobile, at full-screen iPhone 16 size: open the Claude Code terminal
// sessions that record-tui-demo.mjs uses (create them and send their tasks as
// in its step 4), watch one work in the terminal view, send it a follow-up
// from the compose sheet, and check the others from the session drawer.
//
// Usage:
//   node web/scripts/record-web-demo.mjs --viewport desktop|mobile \
//     [--project /abs/path/to/repo] [--port 8182] [--out path.gif]
//
// Recipe (the script does not stand up the backend):
//   1. Build with the web dashboard, then keep an absolute path to the binary:
//        cargo build --release --features web && AOE=$PWD/target/release/aoe
//   2. Isolated home with Claude creds. Keep $SB short: the Daemon's Unix
//      socket path lives under it and has a length limit.
//        SB=/tmp/aoe-webdemo
//        mkdir -p "$SB/home/.claude"
//        cp ~/.claude/.credentials.json "$SB/home/.claude/.credentials.json"
//        printf '{"hasCompletedOnboarding":true,"theme":"dark"}' > "$SB/home/.claude.json"
//        git init "$SB/home/demo-projects/my-app" && (cd "$_" && git commit --allow-empty -m init)
//      Run every aoe command below through a clean environment, so variables
//      from an outer aoe or Claude Code session (CLAUDE_CONFIG_DIR, AOE_*)
//      cannot point the agent at your real account. AOE_TMUX_SOCKET is a path
//      and must be absolute:
//        CLEAN="env -i PATH=$PATH HOME=$SB/home XDG_CONFIG_HOME=$SB/home/.config \
//          AOE_TMUX_SOCKET=$SB/tmux.sock TERM=xterm-256color LANG=C.UTF-8"
//        $CLEAN "$AOE" profile create demo
//   3. For the mobile recording and the desktop diff step, approve the agent
//      hooks as in record-tui-demo.mjs step 3, then create the background
//      agents and send their tasks as in its step 4.
//   4. Register the project so the wizard lists it, then start the server:
//        $CLEAN "$AOE" project add "$SB/home/demo-projects/my-app" -p demo
//        $CLEAN "$AOE" serve --foreground --host 127.0.0.1 --port 8182 --no-auth --behind-proxy --allowed-host 127.0.0.1 -p demo
//   5. Run this script per viewport; desktop needs --project pointing at the
//      repo from step 2.
// The Claude structured view needs a current `claude-agent-acp` adapter
// (`aoe acp doctor` names the minimum; an older copy earlier on PATH wins):
//   npm install -g @agentclientprotocol/claude-agent-acp@latest
// Between runs, delete the session (the wizard creates a worktree branch named
// after the title) and prune the branch so re-creates don't collide.

import { chromium, devices } from "@playwright/test";
import { spawnSync } from "node:child_process";
import { mkdirSync, rmSync, readdirSync, statSync } from "node:fs";
import { join, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const args = Object.fromEntries(
  process.argv.slice(2).reduce((acc, cur, i, arr) => {
    if (cur.startsWith("--")) acc.push([cur.slice(2), arr[i + 1]]);
    return acc;
  }, []),
);

const viewport = args.viewport ?? "desktop";
const isMobile = viewport === "mobile";
const port = Number(args.port ?? 8182);
const baseUrl = `http://127.0.0.1:${port}`;
const project = args.project;
if (!project && !isMobile) throw new Error("pass --project /abs/path/to/repo (must be in the wizard's Recent list)");
const __dirname = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(__dirname, "..", "..");
const outGif = args.out ?? join(repoRoot, "docs", "assets", `web-${viewport}.gif`);

const recDir = join(repoRoot, "target", "web-demo-recording");
rmSync(recDir, { recursive: true, force: true });
mkdirSync(recDir, { recursive: true });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const listSessions = async () => {
  try {
    const a = await (await fetch(`${baseUrl}/api/sessions`)).json();
    return a.sessions ?? [];
  } catch {
    return [];
  }
};
const statusOf = async (id) => (await listSessions()).find((s) => s.id === id)?.status ?? "(none)";
const runOrThrow = (cmd, cmdArgs) => {
  const r = spawnSync(cmd, cmdArgs, { stdio: "inherit" });
  if (r.error) throw r.error;
  if (r.status !== 0) throw new Error(`${cmd} exited with code ${r.status}`);
};

// The full iPhone 16 screen (393x852), as the installed dashboard app fills it.
const phone = { width: 393, height: 852 };
const sizeOpts = isMobile
  ? { ...devices["iPhone 16"], viewport: phone, screen: phone }
  : { viewport: { width: 1280, height: 800 }, deviceScaleFactor: 2 };

const browser = await chromium.launch({ args: ["--no-sandbox"] });
const context = await browser.newContext({
  ...sizeOpts,
  recordVideo: { dir: recDir, size: isMobile ? phone : { width: 1280, height: 800 } },
});
// A larger terminal font than the 8px default, as set under Settings >
// Terminal, so the terminal stays legible at README size.
if (isMobile)
  await context.addInitScript(() => localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileFontSize: 12 })));
const page = await context.newPage();

await page.goto(baseUrl, { waitUntil: "networkidle" });
await sleep(500);
const notNow = page.getByRole("button", { name: "Not now" });
if (await notNow.count())
  await notNow
    .first()
    .click()
    .catch(() => {});
// The phone layout shows an install-for-notifications banner (in the session
// drawer once it opens); close it so it does not cover the frame.
const hideBanner = async () => {
  const hide = page.getByRole("button", { name: "Hide notification steps" });
  if (await hide.count())
    await hide
      .first()
      .click()
      .catch(() => {});
};
await hideBanner();
if (isMobile) {
  const showSessions = async () => {
    await page.getByRole("button", { name: "Show sessions" }).first().click();
    await sleep(300);
    await hideBanner();
    await sleep(1900);
  };
  const statusByTitle = async (title) => (await listSessions()).find((s) => s.title === title)?.status;

  await sleep(800);
  // === The agents already working, from the session drawer ===
  await showSessions();

  // === Watch one work in its terminal ===
  const watched = args.session ?? "Delete endpoint";
  await page.getByText(watched, { exact: true }).first().click();
  // Wait for the turn to finish so the follow-up is sent, not queued.
  let sawIdle = false;
  for (let i = 0; i < 30 && !sawIdle; i++) {
    await sleep(1000);
    sawIdle = i > 5 && (await statusByTitle(watched)) === "Idle";
  }
  if (!sawIdle) throw new Error(`"${watched}" never went Idle; refusing to queue the follow-up mid-turn`);
  await sleep(800);

  // === Send a follow-up from the compose sheet ===
  await page.getByRole("button", { name: "Compose" }).first().click();
  await sleep(700);
  await page.getByRole("textbox", { name: "Message" }).pressSequentially("Now add a test for it.", { delay: 45 });
  await sleep(600);
  await page.getByRole("button", { name: "Send", exact: true }).first().click();
  let started = false;
  for (let i = 0; i < 12 && !started; i++) {
    await sleep(500);
    started = (await statusByTitle(watched)) === "Running";
  }
  if (!started) throw new Error(`"${watched}" never started the follow-up turn`);
  // Show the follow-up's turn under way; it need not finish on camera.
  for (let i = 0; i < 6; i++) {
    await sleep(1000);
    if (i > 2 && (await statusByTitle(watched)) === "Idle") break;
  }

  // === Back to the drawer to check on the others ===
  await showSessions();
  await sleep(1500);
} else {
  // Hold on the dashboard a moment so the starting point reads before the wizard.
  await sleep(1500);

  // === Create a Claude Code session via the wizard ===
  await page
    .getByRole("button", { name: /Pick a project/i })
    .first()
    .click();
  await sleep(900);
  // Pick it inside the wizard: the sidebar lists the same path behind the overlay.
  await page.getByRole("dialog").getByText(project, { exact: true }).first().click();
  await sleep(700);
  const title = page.getByPlaceholder(/Auto-generated/i);
  if (await title.count()) await title.first().fill("Claude Code");
  await sleep(500);
  // The Agent row defaults to the profile's default tool; pick claude only if offered as a button.
  const claudeButton = page.getByRole("button", { name: "claude", exact: true });
  if (await claudeButton.count()) {
    await claudeButton.first().click();
    await sleep(700);
  }
  const idsBefore = new Set((await listSessions()).map((s) => s.id));
  await page
    .getByRole("button", { name: /Launch session/i })
    .first()
    .click();

  // Wait for the new session to appear and its structured view to be ready
  // (agent Idle + composer visible). Track it by id so a stray pre-existing
  // session never confuses the status waits.
  const composer = page.getByPlaceholder(/Send a message/i).first();
  let sessionId = null;
  for (let i = 0; i < 40; i++) {
    await sleep(1000);
    const fresh = (await listSessions()).find((s) => !idsBefore.has(s.id));
    if (fresh) sessionId = fresh.id;
    if (
      sessionId &&
      (await statusOf(sessionId)) === "Idle" &&
      (await composer.count()) &&
      (await composer.isVisible().catch(() => false))
    )
      break;
  }
  await sleep(1500);

  // === Send a message and watch the status update in the sidebar ===
  await composer.click();
  await composer.fill("In one sentence, what does the README in this repo say?");
  await sleep(700);
  await page.getByRole("button", { name: "Send message" }).first().click();
  await sleep(1800); // status flips to Running

  // The sidebar stays visible; let the answer stream in.
  for (let i = 0; i < 24; i++) {
    await sleep(800);
    if ((await statusOf(sessionId)) === "Idle" && i > 4) break;
  }
  await sleep(2000);

  // === Review a background agent's changes in the diff viewer ===
  const diffSession = args["diff-session"] ?? "Delete endpoint";
  if ((await listSessions()).some((s) => s.title === diffSession)) {
    await page.getByText(diffSession, { exact: true }).first().click();
    await sleep(1800);
    await page
      .getByRole("button", { name: /Toggle review panel/ })
      .first()
      .click();
    await sleep(1800);
    // Each changed file is a button labelled "<status letter> <name>", then
    // only the nonzero "+adds" and "-dels"; untracked files use "?". Folder
    // rows start with the folder name instead.
    const files = page.getByRole("button", { name: /^[AMDRCU?] \S/ });
    for (let i = 0; i < Math.min(await files.count(), 2); i++) {
      await files.nth(i).click();
      await sleep(3000);
    }
  }
}

await page.close();
await context.close();
await browser.close();

const webm = readdirSync(recDir)
  .filter((f) => f.endsWith(".webm"))
  .map((f) => ({ f, t: statSync(join(recDir, f)).mtimeMs }))
  .sort((a, b) => b.t - a.t)[0]?.f;
if (!webm) throw new Error("no webm produced");
const webmPath = join(recDir, webm);
console.log("recorded:", webmPath);

const palette = join(recDir, "palette.png");
// The phone terminal redraws most of the frame, so it gets a lower rate and width to keep the GIF small.
const fps = isMobile ? 8 : 12;
// Trim the page-load lead-in; on the phone also the notifications banner before it closes.
const ss = isMobile ? "2.0" : "0.7";
const filters = `fps=${fps},scale=${isMobile ? 300 : 960}:-1:flags=lanczos`;
runOrThrow("ffmpeg", [
  "-y",
  "-ss",
  ss,
  "-i",
  webmPath,
  "-vf",
  `${filters},palettegen=max_colors=${isMobile ? 96 : 128}`,
  palette,
]);
runOrThrow("ffmpeg", [
  "-y",
  "-ss",
  ss,
  "-i",
  webmPath,
  "-i",
  palette,
  "-lavfi",
  `${filters} [x]; [x][1:v] paletteuse=dither=bayer:bayer_scale=5`,
  outGif,
]);
console.log("gif:", outGif);
process.exit(0);
