// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";

async function boot(url: string) {
  vi.resetModules();
  window.history.replaceState(null, "", url);
  const replace = vi.spyOn(window.history, "replaceState");
  await import("./legacySessionRedirect");
  return replace;
}

afterEach(() => {
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

it("rewrites a legacy ?session= on the root path to /session/<id>, keeping other params and the hash", async () => {
  await boot("/?session=a b&x=1#h");
  expect(window.location.pathname + window.location.search + window.location.hash).toBe("/session/a%20b?x=1#h");
});

it("leaves ?session= alone on a plugin page, where it names the split-pane session", async () => {
  const replace = await boot("/plugins/p/pg?session=a");
  expect(replace).not.toHaveBeenCalled();
  expect(window.location.pathname + window.location.search).toBe("/plugins/p/pg?session=a");
});

it("does not touch history when there is no session param", async () => {
  const replace = await boot("/?x=1");
  expect(replace).not.toHaveBeenCalled();
});
