// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { SpeechSetup } from "../SpeechSetup";

const server = setupServer(http.get("*/api/speech/words", () => HttpResponse.json({ words: [], hinted: 0 })));
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
});
afterAll(() => server.close());

it("asks an own server's key only after the server refused, and keeps the form until it works", async () => {
  const sent: unknown[] = [];
  server.use(
    http.get("*/api/speech", () => HttpResponse.json({ connection: null, local_server: null, cloud_providers: [] })),
    http.put("*/api/speech", async ({ request }) => {
      const body = (await request.json()) as { sign_in?: { key: string } };
      sent.push(body);
      if (body.sign_in?.key !== "right") {
        return HttpResponse.json(
          { error: "speech_sign_in_refused", message: "The speech server refused this key" },
          { status: 502, headers: { "AoE-Error-Code": "speech_sign_in_refused" } },
        );
      }
      const connection = {
        provider: "own",
        address: "http://desk:8090",
        model: "qwen3-asr",
        signed_in: true,
        live_drafts: true,
      };
      return HttpResponse.json({ connection, seconds: 0.62 });
    }),
  );
  render(<SpeechSetup />);

  fireEvent.click(await screen.findByRole("button", { name: /My own server/ }));
  fireEvent.change(screen.getByLabelText("Address"), { target: { value: "desk" } });
  expect(screen.queryByLabelText(/key/)).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));

  const key = await screen.findByLabelText("This server wants a key");
  expect(screen.queryByRole("alert")).toBeNull();
  fireEvent.change(key, { target: { value: "wrong" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect((await screen.findByRole("alert")).textContent).toContain("refused");

  fireEvent.change(key, { target: { value: "right" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect((await screen.findByRole("status")).textContent).toContain("qwen3-asr on desk:8090, answers in 0.6 s");
  expect(sent).toEqual([
    { provider: "own", address: "desk" },
    { provider: "own", address: "desk", sign_in: { kind: "key", key: "wrong" } },
    { provider: "own", address: "desk", sign_in: { kind: "key", key: "right" } },
  ]);
});

it("lets nothing else be changed while a connection is being saved or removed", async () => {
  const saving = Promise.withResolvers<void>();
  const removing = Promise.withResolvers<void>();
  const removal = vi.fn();
  const connection = {
    provider: "own",
    address: "http://desk:8090",
    model: "qwen3-asr",
    signed_in: false,
    live_drafts: true,
  };
  server.use(
    http.get("*/api/speech", () => HttpResponse.json({ connection, local_server: null, cloud_providers: [] })),
    http.put("*/api/speech", async () => {
      await saving.promise;
      return HttpResponse.json({ connection: { ...connection, address: "http://other:8090" }, seconds: 0.5 });
    }),
    http.get("*/api/speech/models", () => HttpResponse.json({ models: ["qwen3-asr"] })),
    http.delete("*/api/speech", async () => {
      removal();
      await removing.promise;
      return HttpResponse.json({ error: "elevation_required" }, { status: 403 });
    }),
  );
  render(<SpeechSetup />);

  fireEvent.click(await screen.findByRole("button", { name: "Change" }));
  fireEvent.change(screen.getByLabelText("Address"), { target: { value: "other" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  const locked = (name: string) => screen.getByRole("button", { name }).matches(":disabled");
  expect(locked("Keep the old one")).toBe(true);
  expect(locked("Checking…")).toBe(true);
  expect(screen.getByLabelText("Address").matches(":disabled")).toBe(true);
  saving.resolve();
  expect((await screen.findByRole("status")).textContent).toContain("other:8090");

  fireEvent.click(screen.getByRole("button", { name: "More" }));
  fireEvent.click(screen.getByRole("button", { name: "Remove this connection" }));
  await waitFor(() => expect(removal).toHaveBeenCalled());
  expect(locked("Change")).toBe(true);
  removing.resolve();
  expect((await screen.findByRole("alert")).textContent).toContain("passphrase");
  expect(locked("Change")).toBe(false);
});
