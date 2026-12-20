import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import type * as NativeTimers from "node:timers/promises";
import { expect, it, vi } from "vitest";
import { appDirFor, spawnAoeServe, type ServeHandle } from "./aoeServe";

/** A stand-in `aoe` that answers the harness readiness probe and reports no Daemon to stop. */
function writeFakeAoe(root: string): string {
  const binary = join(root, "aoe");
  writeFileSync(
    binary,
    `#!${process.execPath}
const http = require("node:http");
if (process.argv.includes("--stop")) {
  console.error("No running daemon found");
  process.exit(1);
}
const port = Number(process.argv[process.argv.indexOf("--port") + 1]);
http.createServer((_, response) => response.end("{}")).listen(port, "127.0.0.1", () => {
  console.log("http://127.0.0.1:" + port + "/");
});
`,
    { mode: 0o700 },
  );
  return binary;
}

vi.mock("node:timers/promises", async (importOriginal) => {
  const timers = await importOriginal<typeof NativeTimers>();
  return { ...timers, setTimeout: vi.fn(timers.setTimeout) };
});

it.skipIf(process.platform === "win32")(
  "stop retains a leaderless runner group until descendants exit, including after a deadline",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "aoe-stop-test-"));
    const binary = writeFakeAoe(root);
    const release = join(root, "release");
    const descendant = `
const fs = require("node:fs");
setInterval(() => { if (fs.existsSync(${JSON.stringify(release)})) process.exit(0); }, 10);
setTimeout(() => process.exit(1), 15000);
console.log(process.pid);
`;
    const leader = spawn(
      process.execPath,
      [
        "-e",
        `const { spawn } = require("node:child_process");
const child = spawn(process.execPath, ["-e", ${JSON.stringify(descendant)}], { stdio: ["ignore", "pipe", "inherit"] });
child.stdout.once("data", data => process.stdout.write(data, () => process.exit(0)));`,
      ],
      { detached: true, stdio: ["ignore", "pipe", "pipe"] },
    );
    const leaderExit = once(leader, "exit", { signal: AbortSignal.timeout(5000) });
    let serve: ServeHandle | undefined;
    let stop: Promise<void> | undefined;
    const nativeTimers = await vi.importActual<typeof NativeTimers>("node:timers/promises");
    const now = performance.now.bind(performance);
    let clockOffset = 0;
    const liveMembers = () => {
      const result = spawnSync("ps", ["-axo", "pid=,pgid=,stat="], { encoding: "utf8", timeout: 2000 });
      if (result.status !== 0) throw new Error(`ps failed: ${result.error ?? result.stderr}`);
      return result.stdout.split("\n").flatMap((line) => {
        const [pid, group, state] = line.trim().split(/\s+/);
        return Number(group) === leader.pid && !state.startsWith("Z") ? [Number(pid)] : [];
      });
    };
    try {
      const [output] = await once(leader.stdout!, "data", { signal: AbortSignal.timeout(5000) });
      const childPid = Number(output.toString().trim());
      await leaderExit;
      expect(liveMembers()).toEqual([childPid]);
      vi.stubEnv("AOE_E2E_BINARY", binary);
      serve = await spawnAoeServe({ workerIndex: 0, parallelIndex: 0 });
      const workers = join(appDirFor(serve.home, join(serve.home, "config"), binary), "acp-workers");
      mkdirSync(workers);
      const record = JSON.stringify({
        pid: leader.pid,
        session_id: "departed-runner",
        socket_path: join(workers, "departed-runner.sock"),
        generation: 123,
      });
      writeFileSync(join(workers, "departed-runner.json"), record);
      vi.spyOn(performance, "now").mockImplementation(() => now() + clockOffset);

      for (const expire of [true, false]) {
        let polls = 0;
        const draining = Promise.withResolvers<void>();
        vi.mocked(delay).mockImplementation(async (ms) => {
          // Re-entry proves stop has kept observing the still-live descendant.
          // Native processes need real polling; only the failure deadline is advanced.
          if (++polls === 2) draining.resolve();
          await nativeTimers.setTimeout(ms);
        });
        let settled = false;
        stop = serve.stop();
        const outcome = stop.then(
          () => {
            settled = true;
          },
          (error: unknown) => {
            settled = true;
            return error;
          },
        );
        await Promise.race([
          draining.promise,
          outcome.then((error) => {
            throw error ?? new Error("stop returned before the descendant exited");
          }),
        ]);
        expect(settled).toBe(false);
        expect(existsSync(serve.home)).toBe(true);
        expect(readdirSync(workers).some((name) => readFileSync(join(workers, name), "utf8") === record)).toBe(true);
        expect(liveMembers()).toEqual([childPid]);
        if (expire) {
          clockOffset += 25_000;
          expect(await outcome).toBeInstanceOf(AggregateError);
          expect(existsSync(serve.home)).toBe(true);
          expect(readdirSync(workers).some((name) => readFileSync(join(workers, name), "utf8") === record)).toBe(true);
          expect(liveMembers()).toEqual([childPid]);
        } else {
          writeFileSync(release, "");
          await stop;
          expect(liveMembers()).toEqual([]);
          expect(existsSync(serve.home)).toBe(false);
        }
      }
    } finally {
      writeFileSync(release, "");
      await stop?.catch(() => {});
      vi.restoreAllMocks();
      vi.unstubAllEnvs();
      await expect.poll(liveMembers, { timeout: 5000 }).toEqual([]);
      if (serve && existsSync(serve.home)) await serve.stop();
      rmSync(root, { recursive: true, force: true });
    }
  },
  20_000,
);

// A runner can load its record just before teardown revokes it and save it back
// just after (a late `mark_detached`). Its watchdog then keeps matching the record
// and never exits unless the harness revokes the resaved record too.
it.skipIf(process.platform !== "linux")(
  "stop revokes a runner record saved back after revocation",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "aoe-stop-test-"));
    const binary = writeFakeAoe(root);
    let serve: ServeHandle | undefined;
    let runnerPid: number | undefined;
    try {
      vi.stubEnv("AOE_E2E_BINARY", binary);
      serve = await spawnAoeServe({ workerIndex: 0, parallelIndex: 0 });
      const workers = join(appDirFor(serve.home, join(serve.home, "config"), binary), "acp-workers");
      mkdirSync(workers);
      const sessionId = "resaved-runner";
      const recordPath = join(workers, `${sessionId}.json`);
      const socketPath = join(workers, `${sessionId}.sock`);
      // Titled like `aoe __acp-runner` so the harness accepts it as this record's live runner.
      const title = `${realpathSync(binary)} __acp-runner --socket ${socketPath} --session-id ${sessionId} --generation 7 --lifecycle-generation 19 -- agent --generation 23`;
      const runner = spawn(
        process.execPath,
        [
          "-e",
          `const fs = require("node:fs");
process.title = ${JSON.stringify(title)};
fs.writeFileSync(${JSON.stringify(join(root, "runner-ready"))}, "");
const path = ${JSON.stringify(recordPath)};
let saved, resaved = false, missing = 0;
setInterval(() => {
  if (fs.existsSync(path)) {
    if (!saved) {
      saved = fs.readFileSync(path);
      fs.writeFileSync(${JSON.stringify(join(root, "runner-record-loaded"))}, "");
    }
    missing = 0;
    return;
  }
  if (saved && !resaved) { resaved = true; fs.writeFileSync(path + ".tmp", saved); fs.renameSync(path + ".tmp", path); return; }
  if (saved && ++missing >= 2) process.exit(0);
}, 20);`,
          "x".repeat(title.length),
        ],
        { detached: true, stdio: "ignore" },
      );
      runnerPid = runner.pid!;
      // The harness matches the runner by its `ps` command line, so the record
      // must not exist before the child has renamed itself.
      await expect
        .poll(() => existsSync(join(root, "runner-ready")), { timeout: 10_000, message: "fake runner renamed itself" })
        .toBe(true);
      // Renamed into place so the runner never reads, and later resaves, a half-written record.
      writeFileSync(
        `${recordPath}.tmp`,
        JSON.stringify({ pid: runnerPid, session_id: sessionId, socket_path: socketPath, generation: 7 }),
      );
      renameSync(`${recordPath}.tmp`, recordPath);
      // The resave only happens if the runner read the record before teardown revokes it.
      await expect
        .poll(() => existsSync(join(root, "runner-record-loaded")), {
          timeout: 10_000,
          message: "fake runner loaded its record",
        })
        .toBe(true);
      const exited = once(runner, "exit");

      const stop = serve.stop();
      await expect(
        Promise.race([
          stop,
          delay(10_000).then(() => {
            throw new Error("stop did not revoke the resaved record");
          }),
        ]),
      ).resolves.toBeUndefined();
      await exited;
      expect(existsSync(serve.home)).toBe(false);
    } finally {
      if (runnerPid) {
        try {
          process.kill(-runnerPid, "SIGKILL");
        } catch {
          // already exited
        }
      }
      vi.unstubAllEnvs();
      if (serve && existsSync(serve.home)) await serve.stop().catch(() => {});
      rmSync(root, { recursive: true, force: true });
    }
  },
  20_000,
);

it.skipIf(process.platform === "win32")(
  "failed seeding stops its Daemon or retains its home when shutdown fails",
  async () => {
    for (const stopFails of [false, true]) {
      const root = mkdtempSync(join(tmpdir(), "aoe-seed-failure-"));
      const binary = join(root, "aoe");
      const pidFile = join(root, "seed.pid");
      const stopped = join(root, "stopped");
      // Separate OS processes require real polling; the marker confirms shutdown before HOME removal.
      writeFileSync(
        binary,
        `#!${process.execPath}
const fs = require("node:fs");
if (!process.argv.includes("--stop")) process.exit(2);
if (${stopFails}) { console.error("seed shutdown refused"); process.exit(1); }
process.kill(Number(fs.readFileSync(${JSON.stringify(pidFile)}, "utf8")), "SIGTERM");
const deadline = Date.now() + 3000;
setInterval(() => {
  if (fs.existsSync(${JSON.stringify(stopped)})) process.exit(0);
  if (Date.now() > deadline) process.exit(1);
}, 10);
`,
        { mode: 0o700 },
      );
      let home: string | undefined;
      let child: ChildProcess | undefined;
      let exited: Promise<unknown> | undefined;
      const seedError = new Error("seed rejected after Daemon startup");
      try {
        vi.stubEnv("AOE_E2E_BINARY", binary);
        const startup = spawnAoeServe({
          workerIndex: 0,
          parallelIndex: 0,
          async seedFn(seed) {
            home = seed.home;
            child = spawn(
              process.execPath,
              [
                "-e",
                `const fs = require("node:fs");
process.on("SIGTERM", () => {
  fs.writeFileSync(${JSON.stringify(stopped)}, String(fs.existsSync(${JSON.stringify(seed.home)})));
  process.exit(0);
});
fs.writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
console.log("ready");
setInterval(() => {}, 1000);`,
              ],
              { stdio: ["ignore", "pipe", "pipe"] },
            );
            exited = once(child, "exit");
            await once(child.stdout!, "data", { signal: AbortSignal.timeout(5000) });
            throw seedError;
          },
        });
        if (stopFails) {
          await expect(startup).rejects.toMatchObject({ errors: [seedError, expect.any(AggregateError)] });
          expect(existsSync(home!)).toBe(true);
          expect(child!.exitCode).toBeNull();
        } else {
          await expect(startup).rejects.toBe(seedError);
          await expect.poll(() => child!.exitCode, { timeout: 3000 }).toBe(0);
          await exited;
          expect(readFileSync(stopped, "utf8")).toBe("true");
          expect(existsSync(home!)).toBe(false);
        }
      } finally {
        child?.kill("SIGTERM");
        await exited;
        vi.unstubAllEnvs();
        if (home) rmSync(home, { recursive: true, force: true });
        rmSync(root, { recursive: true, force: true });
      }
    }
  },
  20_000,
);
