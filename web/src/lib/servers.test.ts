// @vitest-environment jsdom

import { afterEach, expect, it, vi } from "vitest";
import { addServer, removeServer } from "./servers";

const work = { name: "Work", address: "https://work.example.com" };
const listed = "Work=https://work.example.com";

afterEach(() => vi.unstubAllGlobals());

it.each([
  { first: "remove", then: "add", before: [listed] },
  { first: "add", then: "remove", before: [] },
] as const)("$then after an unconfirmed $first stays, when the $first lands late", async ({ first, then, before }) => {
  let servers: string[] = [...before];
  let newest = 0;
  let answering = false;
  const late: (() => void)[] = [];
  // As the Daemon does: a write older than the newest one it has is dropped.
  vi.stubGlobal("fetch", async (_url: string, init?: RequestInit) => {
    if (init?.method === "PATCH") {
      const seq = Number(new Headers(init.headers).get("X-Aoe-Write-Stamp")?.split(".")[1]);
      const next = JSON.parse(String(init.body)).web.servers;
      const land = () => {
        if (seq > newest) [servers, newest] = [next, seq];
      };
      if (!answering) {
        late.push(land);
        throw new TypeError("connection lost");
      }
      land();
    }
    return Response.json({ web: { servers } });
  });
  const edits = { add: () => addServer(work), remove: () => removeServer(work) };

  expect(await edits[first]()).toEqual(expect.any(String));
  answering = true;
  expect(await edits[then]()).toBe(true);
  expect(late).not.toHaveLength(0);
  late.forEach((land) => land());

  expect(servers).toEqual(before);
});
