// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { afterAll, afterEach, beforeAll, expect, it } from "vitest";
import { TelemetrySettings } from "../settings/TelemetrySettings";
import { UsageCountsBanner } from "../UsageCountsBanner";
import { setTelemetryConsent } from "../../lib/api";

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

it("a failed save that leaves the question unanswered keeps the banner and its retry", async () => {
  server.use(
    http.get("*/api/telemetry/status", () =>
      HttpResponse.json({ enabled: false, responded: false, do_not_track: false }),
    ),
    http.post("*/api/telemetry/consent", () => new HttpResponse(null, { status: 500 })),
  );
  render(<UsageCountsBanner />);
  const share = await screen.findByRole("button", { name: "Share" });
  // The failed save reads the status back and reports it; that report must not end the question.
  const reported = new Promise((resolve) => window.addEventListener("aoe:telemetry-consent", resolve, { once: true }));
  fireEvent.click(share);
  await reported;
  expect((await screen.findByRole("alert")).textContent).toBe("Couldn't save. Try again.");
  expect(screen.getByRole("button", { name: "Share" })).toBeTruthy();
});

it("overlapping saves reach the Daemon in the order they were made, so the last choice holds", async () => {
  let held = { enabled: false, responded: false, do_not_track: false };
  const sent: boolean[] = [];
  let answerShare!: () => void;
  let declineSent!: () => void;
  const declineArrived = new Promise<void>((r) => (declineSent = r));
  const shareSent = new Promise<void>((started) => {
    server.use(
      http.post("*/api/telemetry/consent", async ({ request }) => {
        const { enabled } = (await request.json()) as { enabled: boolean };
        sent.push(enabled);
        if (!enabled) declineSent();
        if (enabled) {
          started();
          await new Promise<void>((r) => (answerShare = r));
        }
        held = { enabled, responded: true, do_not_track: false };
        return HttpResponse.json(held);
      }),
    );
  });
  const shown: boolean[] = [];
  const record = (e: Event) => shown.push((e as CustomEvent<{ enabled: boolean }>).detail.enabled);
  window.addEventListener("aoe:telemetry-consent", record);
  try {
    const share = setTelemetryConsent(true);
    const decline = setTelemetryConsent(false);
    await shareSent;
    // Unserialized, Decline reaches the Daemon while Share is held and Share then commits after it.
    await Promise.race([declineArrived, new Promise((r) => setTimeout(r, 200))]);
    expect(sent).toEqual([true]);
    answerShare();
    await Promise.all([share, decline]);
    expect(sent).toEqual([true, false]);
    expect(held.enabled).toBe(false);
    expect(shown).toEqual([true, false]);
  } finally {
    window.removeEventListener("aoe:telemetry-consent", record);
  }
});
