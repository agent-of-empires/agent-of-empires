// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { UNCERTAIN_ERROR } from "./settingsStore";

const work = { name: "Work", address: "https://work.example.com" };
const lab = { name: "Lab", address: "https://lab.example.com" };
const WORK = "Work=https://work.example.com";
const LAB = "Lab=https://lab.example.com";

let edits: { add: typeof import("./servers").addServer; remove: typeof import("./servers").removeServer };
beforeEach(async () => {
  vi.resetModules();
  const { addServer, removeServer } = await import("./servers");
  edits = { add: addServer, remove: removeServer };
});
afterEach(() => vi.unstubAllGlobals());

/** As the Daemon does, it drops a write older than the newest one it has. A lost one waits in `late` until it lands. */
function daemon(servers: string[]) {
  let newest = 0;
  const late: (() => void)[] = [];
  const has = {
    servers,
    answer: "lost" as "lost" | "saved" | "refused",
    landLate: () => late.splice(0).forEach((l) => l()),
  };
  const state = { ...has, writes: 0, unreadable: false, beforeWrite: () => {} };
  vi.stubGlobal("fetch", async (_url: string, init?: RequestInit) => {
    if (init?.method === "PATCH") {
      state.writes++;
      state.beforeWrite();
      const seq = Number(new Headers(init.headers).get("X-Aoe-Write-Stamp")?.split(".")[1]);
      const next = JSON.parse(String(init.body)).web.servers;
      const land = () => {
        if (seq > newest) [state.servers, newest] = [next, seq];
      };
      if (state.answer === "refused") return Response.json({}, { status: 403 });
      if (state.answer === "lost") {
        late.push(land);
        throw new TypeError("connection lost");
      }
      land();
    }
    return state.unreadable ? Response.error() : Response.json({ web: { servers: state.servers } });
  });
  return state;
}

it.each([
  { first: "remove", then: "add", before: [WORK] },
  { first: "add", then: "remove", before: [] },
] as const)("$then after an unconfirmed $first stays, when the $first lands late", async ({ first, then, before }) => {
  const has = daemon([...before]);
  expect(await edits[first](work)).toBe(UNCERTAIN_ERROR);
  has.answer = "saved";
  expect(await edits[then](work)).toBe(true);
  has.landLate();
  expect(has.servers).toEqual(before);
});

it("a refused save or a failed read is unconfirmed only while the same edit may have landed before", async () => {
  const has = daemon([LAB]);
  has.beforeWrite = () => void (has.answer = has.writes === 1 ? "lost" : "refused");
  expect(await edits.add(work), "its own second write is refused").toBe(UNCERTAIN_ERROR);
  expect(await edits.add(work), "pressed again").toBe(UNCERTAIN_ERROR);
  expect(await edits.remove(lab), "never sent before").toBe(false);
  has.unreadable = true;
  expect(await edits.add(work), "the list can't be read").toBe(UNCERTAIN_ERROR);
  expect(await edits.remove(lab), "never sent before").toBe(false);
});

it.each([
  { edit: "add", before: [LAB] },
  { edit: "remove", before: [LAB, WORK] },
] as const)(
  "an unconfirmed $edit that another window undid isn't done again by a later edit",
  async ({ edit, before }) => {
    const has = daemon([...before]);
    expect(await edits[edit](work)).toBe(UNCERTAIN_ERROR);
    has.landLate();
    has.servers = [...before];
    has.answer = "saved";
    expect(await edits.remove(lab)).toBe(true);
    expect(has.servers).toEqual(before.filter((s) => s !== LAB));
  },
);

it("an unconfirmed add that never landed doesn't refuse its address under another name", async () => {
  const has = daemon([]);
  expect(await edits.add({ ...work, name: "Wrok" })).toBe(UNCERTAIN_ERROR);
  has.answer = "saved";
  expect(await edits.add(work)).toBe(true);
  has.landLate();
  expect(has.servers).toEqual([WORK]);
});

it("a removal another window made first is confirmed only once no save of this window can undo it", async () => {
  const has = daemon([WORK, LAB]);
  expect(await edits.remove(work)).toBe(UNCERTAIN_ERROR);
  has.servers = [WORK];
  has.answer = "saved";
  expect(await edits.remove(lab)).toBe(true);
  has.landLate();
  expect(has.servers).toEqual([WORK]);
});

it("an edit waiting for one the Daemon doesn't answer ends with its own deadline, which starts at the press", async () => {
  const limits: AbortController[] = [];
  vi.spyOn(AbortSignal, "timeout").mockImplementation(() => {
    limits.push(new AbortController());
    return limits.at(-1)!.signal;
  });
  vi.stubGlobal(
    "fetch",
    (_url: string, { signal }: RequestInit) =>
      new Promise((_resolve, reject) => {
        if (signal!.aborted) reject(signal!.reason);
        signal!.addEventListener("abort", () => reject(signal!.reason));
      }),
  );
  const saves = [edits.remove(work), edits.add(lab)];
  expect(limits).toHaveLength(2);
  limits.forEach((limit) => limit.abort());
  expect(await Promise.all(saves)).toEqual([false, false]);
  vi.restoreAllMocks();
});
