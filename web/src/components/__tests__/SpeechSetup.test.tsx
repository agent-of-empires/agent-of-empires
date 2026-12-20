// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { SpeechSetup } from "../SpeechSetup";

const server = setupServer();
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
      const connection = { provider: "own", address: "http://desk:8090", model: "qwen3-asr", signed_in: true };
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

it("lets nothing else be changed while a connection is being saved", async () => {
  let answer = () => {};
  const held = new Promise<void>((resolve) => (answer = resolve));
  const connection = { provider: "own", address: "http://desk:8090", model: "qwen3-asr", signed_in: false };
  server.use(
    http.get("*/api/speech", () => HttpResponse.json({ connection, local_server: null, cloud_providers: [] })),
    http.put("*/api/speech", async () => {
      await held;
      return HttpResponse.json({ connection: { ...connection, address: "http://other:8090" }, seconds: 0.5 });
    }),
  );
  render(<SpeechSetup />);

  fireEvent.click(await screen.findByRole("button", { name: "Change" }));
  fireEvent.change(screen.getByLabelText("Address"), { target: { value: "other" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(screen.getByRole("button", { name: "Keep the old one" }).matches(":disabled")).toBe(true);
  answer();
  expect((await screen.findByRole("status")).textContent).toContain("other:8090");
});
