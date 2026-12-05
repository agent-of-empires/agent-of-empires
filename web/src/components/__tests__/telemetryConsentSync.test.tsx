// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, expect, it } from "vitest";
import { TelemetrySettings } from "../settings/TelemetrySettings";
import { UsageCountsBanner } from "../UsageCountsBanner";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
});
afterAll(() => server.close());

it.each(["Settings", "the banner"])("an answer saved in %s reaches the other surface", async (from) => {
  let status = { enabled: false, responded: false, do_not_track: false };
  server.use(
    http.get("*/api/telemetry/status", () => HttpResponse.json(status)),
    http.post("*/api/telemetry/consent", async ({ request }) => {
      const { enabled } = (await request.json()) as { enabled: boolean };
      status = { enabled, responded: true, do_not_track: false };
      return HttpResponse.json(status);
    }),
  );
  render(
    <>
      <UsageCountsBanner />
      <TelemetrySettings />
    </>,
  );
  const share = await screen.findByRole("button", { name: "Share" });
  const toggle = screen.getByRole("switch", { name: "Enable usage telemetry" });
  fireEvent.click(from === "Settings" ? toggle : share);
  await waitFor(() => expect(screen.queryByRole("region", { name: "Usage counts" })).toBeNull());
  await waitFor(() => expect(toggle.getAttribute("aria-checked")).toBe("true"));
});
