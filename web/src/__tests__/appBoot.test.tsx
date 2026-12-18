// @vitest-environment jsdom

import { afterEach, expect, it, vi } from "vitest";
import { act, render } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import App from "../App";
import { ToastProvider } from "../components/Toasts";
import { getSettingsSchema, resetSettingsSchemaCache } from "../lib/api";
import { noteDaemonChanged } from "../lib/connectionState";

afterEach(() => {
  vi.unstubAllGlobals();
  resetSettingsSchemaCache();
});

const ok = (body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json", ...headers } });

// A successful answer for every other request the app makes while booting.
function renderApp() {
  render(
    <ToastProvider>
      <MemoryRouter>
        <App />
      </MemoryRouter>
    </ToastProvider>,
  );
}

function bootResponse(path: string, profile = "default"): Response {
  switch (path) {
    case "/api/login/status":
      return ok({ required: false, authenticated: true, elevated: true, elevated_until_secs: null });
    case "/api/sessions":
      return ok(
        { sessions: [], workspace_ordering: [] },
        { "aoe-runtime-epoch": "boot-test", "aoe-runtime-revision": "1" },
      );
    case "/api/plugins":
      return ok({ plugins: [], load_errors: [] });
    case "/api/plugins/commands":
      return ok({ commands: [] });
    case "/api/plugins/ui-state":
      return ok({ entries: [], notifications: [] });
    case "/api/tips":
      return ok({ enabled: false, tips: [] });
    case "/api/app-state/web-ui-state":
      return ok({});
    case "/api/theme/current":
      return ok({
        name: "empire",
        source: "builtin",
        appearance: "dark",
        web: { cssVars: {} },
        terminal: { cssVars: {} },
        syntax: { shikiTheme: "github-dark" },
      });
    case "/api/about":
      return ok({ version: "0.0.0", auth_required: false, passphrase_enabled: false, auth_mode: "none", profile });
    default:
      return new Response(null, { status: 204 });
  }
}

it("boot leaves the schema uncached, so a read after a plugin install sees the new fields", async () => {
  let pluginInstalled = false;
  const calls: string[] = [];
  let settingsBodyRead!: () => void;
  const settingsConsumed = new Promise<void>((resolve) => (settingsBodyRead = resolve));
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      calls.push(path);
      if (path.endsWith("/api/settings/schema")) {
        return ok(pluginInstalled ? [{ section: "plugin", field: "provider_token" }] : []);
      }
      if (path.endsWith("/api/settings")) {
        const res = ok({});
        const readBody = res.json.bind(res);
        res.json = async () => {
          const body = await readBody();
          settingsBodyRead();
          return body;
        };
        return res;
      }
      return bootResponse(path);
    }),
  );

  renderApp();
  // The app has consumed the settings response; the awaits that follow it in
  // boot settle within the flush below, so a boot-time schema read would
  // already be recorded.
  await act(async () => {
    await settingsConsumed;
  });
  await act(async () => {});
  expect(calls.filter((p) => p.endsWith("/api/settings/schema"))).toEqual([]);

  pluginInstalled = true;
  expect(await getSettingsSchema()).toEqual([{ section: "plugin", field: "provider_token" }]);
});

it("asks for the served Profile again when the Daemon changes, so an implicit New Session uses the new one", async () => {
  const served: string[] = [];
  let profile = "old";
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      if (path === "/api/about") served.push(profile);
      return bootResponse(path, profile);
    }),
  );
  renderApp();
  await vi.waitFor(() => expect(served).toContain("old"));
  await act(async () => {});
  const booted = served.length;

  profile = "new";
  act(() => noteDaemonChanged());
  await vi.waitFor(() => expect(served.slice(booted)).toEqual(["new"]));
});
