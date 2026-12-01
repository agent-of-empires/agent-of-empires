// @vitest-environment jsdom

import { afterEach, expect, it, vi } from "vitest";
import { render, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import App from "../App";
import { ToastProvider } from "../components/Toasts";
import { getSettingsSchema, resetSettingsSchemaCache } from "../lib/api";

afterEach(() => {
  vi.unstubAllGlobals();
  resetSettingsSchemaCache();
});

const json = (body: unknown) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

it("boot leaves the schema uncached, so a read after a plugin install sees the new fields", async () => {
  let pluginInstalled = false;
  const calls: string[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      calls.push(path);
      if (path.endsWith("/api/settings/schema")) {
        return json(pluginInstalled ? [{ section: "plugin", field: "provider_token" }] : []);
      }
      if (path.endsWith("/api/settings")) return json({});
      return new Response(null, { status: 404 });
    }),
  );

  render(
    <ToastProvider>
      <MemoryRouter>
        <App />
      </MemoryRouter>
    </ToastProvider>,
  );
  await waitFor(() => expect(calls.filter((p) => p.endsWith("/api/settings"))).not.toHaveLength(0));
  // Let the other boot requests settle before judging what was not requested.
  await waitFor(() => expect(calls.length).toBeGreaterThan(3));
  expect(calls.filter((p) => p.endsWith("/api/settings/schema"))).toEqual([]);

  pluginInstalled = true;
  expect(await getSettingsSchema()).toEqual([{ section: "plugin", field: "provider_token" }]);
});
