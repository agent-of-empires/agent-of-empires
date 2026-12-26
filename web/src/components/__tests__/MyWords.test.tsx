// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { toastBus } from "../../lib/toastBus";
import { MyWords } from "../MyWords";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
  toastBus.handler = null;
});
afterAll(() => server.close());

const rows = () => screen.queryAllByRole("button", { name: /^Edit / }).map((row) => row.getAttribute("aria-label"));

it("finds a word by what was heard, adds, edits and deletes one, and brings it back", async () => {
  const nginx = { word: "nginx", heard: ["engine x"] };
  const sent: unknown[] = [];
  const answers = [[{ word: "pull request", heard: ["pool request"] }, nginx], [nginx], [], [nginx]];
  const reply = async ({ request }: { request: Request }) => {
    sent.push(await request.json());
    return HttpResponse.json({ words: answers[sent.length - 1], hinted: 1 });
  };
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words: [nginx], hinted: 1 })),
    http.put("*/api/speech/words", reply),
    http.delete("*/api/speech/words", reply),
  );
  const undo = vi.fn<(message: string, label: string, act: () => boolean | void) => () => void>(() => () => {});
  toastBus.handler = { error: vi.fn(), info: vi.fn(), infoAction: undo };
  render(<MyWords />);

  const search = await screen.findByLabelText("Search or add a word");
  fireEvent.change(search, { target: { value: "ENGINE" } });
  expect(rows()).toEqual(["Edit nginx, always written for engine x"]);
  fireEvent.change(search, { target: { value: "pull request" } });
  fireEvent.click(screen.getByRole("button", { name: "Add “pull request”" }));
  fireEvent.change(screen.getByLabelText("Always write it for"), { target: { value: "pool request," } });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  await waitFor(() => expect(rows()).toHaveLength(2));

  fireEvent.click(screen.getByRole("button", { name: /^Edit pull request/ }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  await waitFor(() => expect(rows()).toHaveLength(1));
  fireEvent.click(screen.getByRole("button", { name: /^Edit nginx/ }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  await screen.findByText("No words yet.");
  undo.mock.lastCall![2]();
  await waitFor(() => expect(rows()).toHaveLength(1));

  expect(sent).toEqual([
    { word: "pull request", heard: ["pool request"] },
    { word: "pull request" },
    { word: "nginx" },
    nginx,
  ]);
});

it("keeps the form with the reason when the Daemon refuses a word", async () => {
  const message = "“pool request” is already replaced by “pull request”";
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words: [{ word: "merge", heard: [] }], hinted: 1 })),
    http.put("*/api/speech/words", async ({ request }) => {
      expect(await request.json()).toMatchObject({ replaces: "merge", heard: ["pool request"] });
      return HttpResponse.json({ error: "speech_word_refused", message }, { status: 400 });
    }),
  );
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Edit merge" }));
  fireEvent.change(screen.getByLabelText("Always write it for"), { target: { value: "pool request" } });
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect((await screen.findByRole("alert")).textContent).toBe(message);
  expect(screen.getByLabelText<HTMLInputElement>("Always write it for").value).toBe("pool request");
});
