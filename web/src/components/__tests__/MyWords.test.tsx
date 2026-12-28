// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { toastBus } from "../../lib/toastBus";
import { MyWords } from "../MyWords";

const server = setupServer(
  http.get("*/api/speech/suggestions", () => HttpResponse.json({ on: true, waiting: [], dismissed: [] })),
);
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
  toastBus.handler = null;
  vi.restoreAllMocks();
});
afterAll(() => server.close());

type Saved = { word: string; heard: string[] };
const idOf = ({ word, heard }: Saved) => [word, ...heard].join(", ");
/** Saves as the Daemon does: it keeps what others changed since the edit began, and names this save. */
const save = (words: Saved[], change: Saved & { replaces?: string; was?: string[] }) => {
  const from = words.find((known) => known.word === change.replaces) ?? null;
  const others = (from?.heard ?? []).filter((text) => !change.was?.includes(text));
  const to = { word: change.word, heard: [...new Set([...change.heard, ...others])] };
  const now = [to, ...words.filter((known) => known !== from)];
  return { words: now, hinted: now.length, saved: { id: idOf(to), new: !from } };
};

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
  // As in Safari, where a clicked button takes no focus.
  screen.getByLabelText("Word").blur();
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect((await screen.findByRole("alert")).textContent).toBe(message);
  expect(screen.getByLabelText<HTMLInputElement>("Always write it for").value).toBe("pool request");
  expect(document.activeElement).toBe(screen.getByLabelText("Word"));
});

it("leaves what the user moved on to alone when a late answer comes, and reports a refusal", async () => {
  const words = ["merge", "nginx"].map((word) => ({ word, heard: [] as string[] }));
  const waiting: ((answer: Response) => void)[] = [];
  const late = () => new Promise<Response>((resolve) => waiting.push(resolve));
  server.use(listed(...words), http.put("*/api/speech/words", late), http.delete("*/api/speech/words", late));
  const error = vi.fn();
  toastBus.handler = { error, info: vi.fn(), infoAction: () => () => {} };
  render(<MyWords />);
  const heard = () => screen.getByLabelText<HTMLInputElement>("Always write it for");
  const answerAfterMovingOn = async (button: string, answer: Response) => {
    fireEvent.click(await screen.findByRole("button", { name: "Edit merge" }));
    fireEvent.click(screen.getByRole("button", { name: button }));
    fireEvent.click(screen.getByRole("button", { name: /^Edit nginx/ }));
    fireEvent.change(heard(), { target: { value: "engine" } });
    await waitFor(() => expect(waiting).toHaveLength(1));
    waiting.pop()!(answer);
  };
  for (const [button, message] of [
    ["Save", "No room"],
    ["Delete", "No disk"],
  ] as const) {
    await answerAfterMovingOn(button, HttpResponse.json({ error: "speech_word_refused", message }, { status: 400 }));
    await waitFor(() => expect(error).toHaveBeenLastCalledWith(`merge: ${message}`));
  }
  const saved = [{ word: "merge", heard: ["murge"] }, words[1]];
  await answerAfterMovingOn("Save", HttpResponse.json({ words: saved, hinted: 2 }));
  await screen.findByRole("button", { name: /for murge$/ });
  expect(heard().value).toBe("engine");
});

it("keeps what is typed in a reopened row when its rename is answered late", async () => {
  const words = ["merge", "nginx"].map((word) => ({ word, heard: [] as string[] }));
  const waiting: ((answer: Response) => void)[] = [];
  const sent: unknown[] = [];
  server.use(
    listed(...words),
    http.put("*/api/speech/words", async ({ request }) => {
      sent.push(await request.json());
      return new Promise<Response>((resolve) => waiting.push(resolve));
    }),
  );
  render(<MyWords />);
  const field = (label: string) => screen.getByLabelText<HTMLInputElement>(label);
  const rename = async (from: string, to: string, meanwhile: () => Promise<void>) => {
    fireEvent.click(await screen.findByRole("button", { name: `Edit ${from}` }));
    fireEvent.change(field("Word"), { target: { value: to } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await meanwhile();
    await waitFor(() => expect(waiting).toHaveLength(1));
    waiting.pop()!(HttpResponse.json({ words: [{ word: to, heard: [] }, words[1]], hinted: 2 }));
  };
  await rename("merge", "rebase", async () => {
    fireEvent.change(await search(), { target: { value: "merge" } });
    fireEvent.click(screen.getByRole("button", { name: "Edit merge, not saved" }));
    fireEvent.change(field("Always write it for"), { target: { value: "re base" } });
    field("Always write it for").focus();
  });
  // Offered once the answer took "merge" out of the list.
  await screen.findByRole("button", { name: "Add “merge”" });
  expect(document.activeElement).toBe(field("Always write it for"));
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() => expect(sent.at(-1)).toEqual({ word: "rebase", heard: ["re base"], replaces: "rebase", was: [] }));
  waiting.pop()!(HttpResponse.json({ words: [{ word: "rebase", heard: [] }, words[1]], hinted: 2 }));

  await rename("rebase", "squash", async () => {
    fireEvent.click(screen.getByRole("button", { name: "Edit nginx" }));
    fireEvent.change(field("Always write it for"), { target: { value: "engine" } });
  });
  await screen.findByRole("button", { name: "Edit squash" });
  expect([field("Word").value, field("Always write it for").value]).toEqual(["nginx", "engine"]);

  // Cancel drops the sent draft, so the next one starts with the old name.
  await rename("squash", "fixup", async () => {
    fireEvent.click(screen.getByRole("button", { name: "Edit nginx, not saved" }));
    fireEvent.click(screen.getByRole("button", { name: "Edit squash, not saved" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    fireEvent.click(screen.getByRole("button", { name: "Edit squash" }));
    fireEvent.change(field("Always write it for"), { target: { value: "fix up" } });
  });
  await waitFor(() => expect(field("Word").value).toBe("fixup"));
  expect(field("Always write it for").value).toBe("fix up");
});

it("sends a change once the one before it is answered, so the newest list stays", async () => {
  const [merge, nginx] = ["merge", "nginx"].map((word) => ({ word, heard: [] as string[] }));
  const waiting: ((answer: Response) => void)[] = [];
  server.use(
    listed(merge!, nginx!),
    http.delete("*/api/speech/words", () => HttpResponse.json({ words: [nginx], hinted: 1 })),
    http.put("*/api/speech/words", () => new Promise<Response>((resolve) => waiting.push(resolve))),
  );
  let undo: (() => unknown) | undefined;
  toastBus.handler = { error: vi.fn(), info: vi.fn(), infoAction: (_, __, act) => ((undo = act), () => {}) };
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Edit merge" }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  await waitFor(() => expect(undo).toBeDefined());

  const fetched = vi.spyOn(window, "fetch");
  fireEvent.click(screen.getByRole("button", { name: "Edit nginx" }));
  fireEvent.click(screen.getByRole("button", { name: "Save" }));
  undo!();
  await waitFor(() => expect(waiting).toHaveLength(1));
  // Undo asked too, but its request waits.
  expect(fetched).toHaveBeenCalledOnce();
  waiting[0]!(HttpResponse.json({ words: [nginx], hinted: 1 }));
  await waitFor(() => expect(waiting).toHaveLength(2));
  waiting[1]!(HttpResponse.json({ words: [merge, nginx], hinted: 2 }));
  await waitFor(() => expect(rows()).toEqual(["Edit merge", "Edit nginx"]));
});

it("takes the commas of other keyboards, and leaves the keys of an input method to it", async () => {
  const saved = vi.fn();
  server.use(
    listed(),
    http.put("*/api/speech/words", async ({ request }) => {
      saved(await request.json());
      return HttpResponse.json({ words: [], hinted: 0 });
    }),
  );
  render(<MyWords />);
  fireEvent.change(await search(), { target: { value: "拉取请求" } });
  fireEvent.keyDown(await search(), { key: "Enter", keyCode: 229 });
  expect(screen.queryByLabelText("Always write it for")).toBeNull();
  fireEvent.keyDown(await search(), { key: "Enter" });
  const heard = screen.getByLabelText("Always write it for");
  fireEvent.change(heard, { target: { value: "提取请求，提去请求、提曲请求" } });
  fireEvent.keyDown(heard, { key: "Escape", isComposing: true });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  await waitFor(() =>
    expect(saved).toHaveBeenCalledWith({ word: "拉取请求", heard: ["提取请求", "提去请求", "提曲请求"] }),
  );
});

const search = () => screen.findByLabelText<HTMLInputElement>("Search or add a word");
const listed = (...words: { word: string; heard: string[] }[]) =>
  http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: words.length }));

it("shows a known word typed under Replacing, and the row just saved wherever it is", async () => {
  const words = Array.from({ length: 13 }, (_, n) => ({ word: `term${n + 10}`, heard: n ? [] : ["turm"] }));
  server.use(
    listed(...words),
    http.put("*/api/speech/words", async ({ request }) => {
      const entry = (await request.json()) as (typeof words)[number];
      return HttpResponse.json({ words: [entry, ...words], hinted: 14 });
    }),
  );
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Replacing 1" }));
  fireEvent.change(await search(), { target: { value: "term12" } });
  expect(rows()).toEqual(["Edit term12"]);

  fireEvent.change(await search(), { target: { value: "" } });
  fireEvent.click(screen.getByRole("button", { name: /Newest first/ }));
  fireEvent.change(await search(), { target: { value: "zsh" } });
  fireEvent.click(screen.getByRole("button", { name: "Replacing 1" }));
  fireEvent.keyDown(await search(), { key: "Enter" });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  const row = await screen.findByRole("button", { name: "Edit zsh" });
  expect(document.activeElement).toBe(row);
  expect(rows()).toHaveLength(13);
});

it("keeps what is typed in a row, and gives the focus back to the search field", async () => {
  const merge = { word: "merge", heard: [] };
  server.use(
    listed({ word: "nginx", heard: [] }, merge),
    http.delete("*/api/speech/words", () => HttpResponse.json({ words: [merge], hinted: 1 })),
  );
  render(<MyWords />);
  const heard = () => screen.getByLabelText<HTMLInputElement>("Always write it for");
  fireEvent.click(await screen.findByRole("button", { name: "Edit nginx" }));
  fireEvent.change(heard(), { target: { value: "engine x" } });
  fireEvent.click(screen.getByRole("button", { name: "Edit merge" }));
  expect(heard().value).toBe("");
  fireEvent.change(await search(), { target: { value: "ngi" } });
  fireEvent.click(screen.getByRole("button", { name: "Edit nginx, not saved" }));
  expect(heard().value).toBe("engine x");

  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  await waitFor(() => expect(rows()).toEqual(["Edit merge"]));
  expect(document.activeElement).toBe(await search());
  fireEvent.change(await search(), { target: { value: "zsh" } });
  fireEvent.keyDown(await search(), { key: "Enter" });
  heard().focus();
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(document.activeElement).toBe(await search());
});

const damaged = "My words cannot be read or saved. Check /home/me/speech-words.json";
it.each([
  [damaged, () => HttpResponse.json({ error: "speech_store_failed", message: damaged }, { status: 500 })],
  ["This Daemon does not have My words.", () => HttpResponse.html("<title>aoe</title>")],
])("says what is wrong when the list cannot be read: %s", async (message, answer) => {
  server.use(http.get("*/api/speech/words", answer));
  render(<MyWords />);
  expect(await screen.findByText(message)).toBeTruthy();
});

it("adds a suggested word to the one in the list, dismisses another, and takes both back", async () => {
  const known = { word: "Ratatui", heard: ["rat a two ease"] };
  const tooey = { heard: "rat a tooey", wanted: "ratatui", times: 3 };
  const crown = { heard: "crown job", wanted: "cron job", times: 2 };
  const settled = { heard: "Rat a two ease", wanted: "Ratatui", times: 2 };
  const sent: unknown[] = [];
  server.use(
    listed(known),
    http.put("*/api/speech/words", async ({ request }) => {
      const { word, heard, replaces } = (await request.json()) as typeof known & { replaces: string };
      sent.push({ word, heard, replaces });
      return HttpResponse.json(save([known], { word, heard, replaces, was: known.heard }));
    }),
    http.delete("*/api/speech/words", async ({ request }) => {
      sent.push(await request.json());
      return HttpResponse.json({ words: [known], hinted: 1 });
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [tooey, crown, settled], dismissed: [] }),
    ),
    http.patch("*/api/speech/suggestions", async ({ request }) => {
      const change = (await request.json()) as object;
      sent.push(change);
      const away = "dismiss" in change;
      return HttpResponse.json({ on: true, waiting: away ? [tooey] : [tooey, crown], dismissed: away ? [crown] : [] });
    }),
  );
  const changed = vi.fn();
  render(<MyWords onSuggested={changed} />);
  const press = async (name: string) => fireEvent.click(await screen.findByRole("button", { name }));
  await press("Suggested 2");
  await press("Add ratatui");
  const undo = await screen.findByRole("button", { name: "Undo Ratatui" });
  expect(document.activeElement).toBe(undo);
  await press("Dismiss cron job");
  (await search()).focus();
  await press("Undo cron job");
  expect(document.activeElement).toBe(await search());
  await screen.findByRole("button", { name: "Suggested 1" });
  await press("Undo Ratatui");
  await screen.findByRole("button", { name: "Suggested 2" });
  const { times: _, ...fix } = crown;
  expect(sent).toEqual([
    { word: "Ratatui", heard: ["rat a two ease", "rat a tooey"], replaces: "Ratatui" },
    { dismiss: fix },
    { bring_back: fix },
    { undo: ["Ratatui, rat a two ease, rat a tooey"] },
  ]);
  expect(changed).toHaveBeenCalledTimes(4);

  fireEvent.change(await search(), { target: { value: "crown" } });
  expect(screen.queryByRole("button", { name: "Add ratatui" })).toBeNull();
  expect(screen.getByRole("button", { name: "Add cron job" })).toBeTruthy();
  await press("Add “crown”");
  expect(screen.getByLabelText<HTMLInputElement>("Word").value).toBe("crown");
});

it("says what each edit of a word began with, so that the Daemon keeps the texts of the others", async () => {
  // The Daemon compares letter by letter, so these are one word.
  const text = (...heard: string[]) => ({ word: "ΟΔΟΣ", heard });
  const fixes = ["oh dos", "o dose"].map((heard) => ({ heard, wanted: "οδοσ", times: 2 }));
  const sent: unknown[] = [];
  let words = [text("odd os")];
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: 1 })),
    http.put("*/api/speech/words", async ({ request }) => {
      const change = (await request.json()) as Saved;
      sent.push(change);
      const answer = save(words, change);
      words = answer.words;
      return HttpResponse.json(answer);
    }),
    http.delete("*/api/speech/words", async ({ request }) => {
      sent.push(await request.json());
      words = [text(...words[0]!.heard.filter((heard) => heard !== (sent.length === 3 ? "oh dos" : "o dose")))];
      return HttpResponse.json({ words, hinted: 1 });
    }),
    http.get("*/api/speech/suggestions", () => HttpResponse.json({ on: true, waiting: fixes, dismissed: [] })),
  );
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Suggested 2" }));
  fireEvent.click(screen.getByRole("button", { name: /^Change οδοσ for oh dos/ }));
  fireEvent.click(screen.getByRole("button", { name: "Add οδοσ" }));
  // Its answer would close a form opened now.
  expect(screen.getByRole<HTMLButtonElement>("button", { name: /^Change οδοσ for o dose/ }).disabled).toBe(true);
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  await screen.findByRole("button", { name: "Suggested 0" });
  // Both rows added to this word, and each takes back its own.
  expect(screen.getAllByRole("button", { name: "Undo ΟΔΟΣ" })).toHaveLength(2);
  fireEvent.click(screen.getAllByRole("button", { name: "Undo ΟΔΟΣ" })[0]!);
  await screen.findByRole("button", { name: "Suggested 1" });
  fireEvent.click(screen.getByRole("button", { name: "Undo ΟΔΟΣ" }));
  await screen.findByRole("button", { name: "Suggested 2" });
  const edit = { word: "ΟΔΟΣ", replaces: "ΟΔΟΣ" };
  expect(sent).toEqual([
    { ...edit, heard: ["odd os", "o dose"], was: ["odd os"] },
    { ...edit, heard: ["odd os", "oh dos"], was: ["odd os"] },
    { undo: [idOf(text("odd os", "oh dos", "o dose"))] },
    { undo: [idOf(text("odd os", "o dose"))] },
  ]);
});

it("offers no Undo for a text that another browser added first", async () => {
  const words = [{ word: "odos", heard: ["odd os", "oh dos"] }];
  server.use(
    // The other browser added it after this list was read, so this save changes nothing.
    listed({ word: "odos", heard: ["odd os"] }),
    http.put("*/api/speech/words", () => HttpResponse.json({ words, hinted: 1 })),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "oh dos", wanted: "odos", times: 2 }], dismissed: [] }),
    ),
  );
  render(<MyWords showSuggested={{}} />);
  fireEvent.click(await screen.findByRole("button", { name: "Add odos" }));
  await waitFor(() => expect(screen.getByRole("status").textContent).toBe("Added odos to My words"));
  expect(screen.queryByRole("button", { name: "Undo odos" })).toBeNull();
});

it("keeps two corrections apart that only differ in a case the Daemon tells apart", async () => {
  // The Daemon lowers letter by letter, so the last Σ does not become ς.
  const [upper, lower] = ["ΛΟΓΟΣ", "λογος"].map((wanted) => ({ heard: "low goes", wanted, times: 2 }));
  server.use(
    listed(),
    http.get("*/api/speech/suggestions", () => HttpResponse.json({ on: true, waiting: [upper], dismissed: [lower] })),
    http.patch("*/api/speech/suggestions", async ({ request }) => {
      const away = "dismiss" in ((await request.json()) as object);
      return HttpResponse.json({ on: true, waiting: away ? [lower] : [upper, lower], dismissed: away ? [upper] : [] });
    }),
  );
  render(<MyWords showSuggested={{}} />);
  fireEvent.click(await screen.findByRole("button", { name: "Dismissed 1" }));
  press("Bring back λογος");
  await screen.findByRole("button", { name: "Add λογος" });
  press("Dismiss ΛΟΓΟΣ");
  await screen.findByRole("button", { name: "Undo ΛΟΓΟΣ" });
  expect(screen.getByRole("button", { name: "Add λογος" })).toBeTruthy();
});

it("undoes a word saved as it was heard", async () => {
  const word = { word: "cron job", heard: [] };
  const undone = vi.fn();
  let words = [] as (typeof word)[];
  const answer = () => HttpResponse.json({ words, hinted: words.length });
  server.use(
    http.get("*/api/speech/words", answer),
    http.put("*/api/speech/words", () => {
      words = [word];
      return HttpResponse.json(save([], word));
    }),
    http.delete("*/api/speech/words", async ({ request }) => {
      undone(await request.json());
      words = [];
      return answer();
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "cron job", wanted: "cronjob", times: 2 }], dismissed: [] }),
    ),
  );
  render(<MyWords showSuggested={{}} />);
  fireEvent.click(await screen.findByRole("button", { name: /^Change cronjob/ }));
  fireEvent.change(screen.getByLabelText("Word"), { target: { value: "cron job" } });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  fireEvent.click(await screen.findByRole("button", { name: "Undo cron job" }));
  await screen.findByRole("button", { name: "Add cronjob" });
  expect(undone).toHaveBeenCalledExactlyOnceWith({ undo: ["cron job"] });
});

it("takes back every save of a row, and has no Undo for a word that was made again since", async () => {
  const known = { word: "Ratatui", heard: [] as string[] };
  const first = Promise.withResolvers<void>();
  const sent: object[] = [];
  let words = [known];
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: 1 })),
    http.put("*/api/speech/words", async ({ request }) => {
      const change = (await request.json()) as Saved;
      sent.push(change);
      await first.promise;
      const answer = save(words, change);
      words = answer.words;
      return HttpResponse.json(answer);
    }),
    http.delete("*/api/speech/words", async ({ request }) => {
      const change = (await request.json()) as object;
      sent.push(change);
      words = "undo" in change ? [known] : [];
      return HttpResponse.json({ words, hinted: 1 });
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "tat", wanted: "Ratatui", times: 2 }], dismissed: [] }),
    ),
  );
  const restore = Promise.withResolvers<() => void>();
  toastBus.handler = { error: vi.fn(), info: vi.fn(), infoAction: (_, __, act) => (restore.resolve(act), () => {}) };
  render(<MyWords showSuggested={{}} />);
  await screen.findByRole("button", { name: "Add Ratatui" });
  const openAs = (word: string) => {
    press(/^Change Ratatui/);
    fireEvent.change(screen.getByLabelText("Word"), { target: { value: word } });
  };
  // Each form is closed and opened again before its answer.
  for (const word of ["Ratatui", "Tatami"]) {
    openAs(word);
    // The Daemon keeps a text for one word only.
    if (word === "Tatami") fireEvent.change(heardField(), { target: { value: "tata me" } });
    press("Add");
    fireEvent.keyDown(screen.getByLabelText("Word"), { key: "Escape" });
  }
  openAs("Tatamy");
  first.resolve();
  await screen.findByRole("button", { name: "All 2" });
  press("Add");
  fireEvent.click(await screen.findByRole("button", { name: "Undo Tatamy" }));
  await screen.findByRole("button", { name: "Add Ratatui" });
  // The row made Tatami itself, so another name for it is a new name.
  expect(sent.slice(-2)).toEqual([
    { word: "Tatamy", heard: ["tata me"], replaces: "Tatami", was: ["tata me"] },
    { undo: ["Ratatui, tat", "Tatami, tata me", "Tatamy, tata me"] },
  ]);

  press("Add Ratatui");
  await screen.findByRole("button", { name: "Undo Ratatui" });
  press(/^All/);
  press(/^Edit Ratatui/);
  press("Delete");
  const undoDelete = await restore.promise;
  // The toast can come before the list is drawn without the word.
  await screen.findByText("No words yet.");
  undoDelete();
  await waitFor(() => expect(rows()).toHaveLength(1));
  press(/^Suggested/);
  expect(screen.queryByRole("button", { name: "Undo Ratatui" })).toBeNull();
});

it.each(["Add GitHub", "Change GitHub"])("%s gives a word in the list the capitals the user wrote", async (first) => {
  const sent: unknown[] = [];
  let words = [{ word: "github", heard: [] as string[] }];
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: 1 })),
    http.put("*/api/speech/words", async ({ request }) => {
      const change = (await request.json()) as (typeof words)[number];
      sent.push(change);
      const answer = save(words, change);
      words = answer.words;
      return HttpResponse.json(answer);
    }),
    http.delete("*/api/speech/words", async ({ request }) => {
      sent.push(await request.json());
      return HttpResponse.json({ words: [{ word: "github", heard: [] }], hinted: 1 });
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "github", wanted: "GitHub", times: 2 }], dismissed: [] }),
    ),
  );
  render(<MyWords showSuggested={{}} />);
  fireEvent.click(await screen.findByRole("button", { name: new RegExp(`^${first}`) }));
  if (first.startsWith("Change")) fireEvent.click(screen.getByRole("button", { name: "Add" }));
  fireEvent.click(await screen.findByRole("button", { name: "Undo GitHub" }));
  await screen.findByRole("button", { name: "Add GitHub" });
  expect(sent).toEqual([
    { word: "GitHub", heard: ["github"], replaces: "github", was: [] },
    { undo: ["GitHub, github"] },
  ]);
});

it("keeps what is typed in a suggestion opened again before its save is answered", async () => {
  const [started, answer] = [Promise.withResolvers<void>(), Promise.withResolvers<Response>()];
  server.use(
    listed(),
    http.put("*/api/speech/words", () => {
      started.resolve();
      return answer.promise;
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "crown", wanted: "cron", times: 2 }], dismissed: [] }),
    ),
  );
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Suggested 1" }));
  const change = () => fireEvent.click(screen.getByRole("button", { name: /^Change cron/ }));
  const heard = () => screen.getByLabelText<HTMLInputElement>("Always write it for");
  change();
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  await started.promise;
  fireEvent.keyDown(heard(), { key: "Escape" });
  change();
  fireEvent.change(heard(), { target: { value: "crown, chron" } });
  answer.resolve(HttpResponse.json({ words: [{ word: "cron", heard: ["crown"] }], hinted: 1 }));
  await screen.findByRole("button", { name: "All 1" });
  expect(heard().value).toBe("crown, chron");
});

it("opens the suggestions for a search hit, and keeps the word in the list when another name is typed", async () => {
  const known = { word: "Ratatui", heard: ["rat a two ease"] };
  let sent: unknown;
  server.use(
    listed(known),
    http.put("*/api/speech/words", async ({ request }) => {
      sent = await request.json();
      return HttpResponse.json(save([known], sent as Saved));
    }),
    http.get("*/api/speech/suggestions", () =>
      HttpResponse.json({ on: true, waiting: [{ heard: "rat a tooey", wanted: "Ratatui", times: 2 }], dismissed: [] }),
    ),
  );
  render(<MyWords showSuggested={{}} />);
  fireEvent.click(await screen.findByRole("button", { name: /^Change Ratatui/ }));
  fireEvent.change(screen.getByLabelText("Word"), { target: { value: "Tatami" } });
  fireEvent.click(screen.getByRole("button", { name: "Add" }));
  await screen.findByRole("button", { name: "Undo Tatami" });
  expect(sent).toEqual({ word: "Tatami", heard: ["rat a tooey"] });
});

it("still shows the words when the Daemon does not know suggestions", async () => {
  server.use(
    listed({ word: "merge", heard: [] }),
    http.get("*/api/speech/suggestions", () => HttpResponse.html("<!doctype html>")),
  );
  render(<MyWords />);
  await screen.findByRole("button", { name: "Edit merge" });
  fireEvent.click(screen.getByRole("button", { name: /^Suggested/ }));
  expect(await screen.findByText("This Daemon does not suggest words.")).toBeTruthy();
});

it("does not take a deadline that passes within the answer for an older Daemon", async () => {
  const late = new DOMException("The body took too long.", "TimeoutError");
  const cut = new Response(new ReadableStream({ pull: (body) => body.error(late) }));
  vi.spyOn(window, "fetch").mockResolvedValueOnce(cut);
  render(<MyWords />);
  expect(await screen.findByText("Could not reach the Daemon.")).toBeTruthy();
});

/** Answers each change only when the test says so. */
const slowly = (sent: unknown[] = []) => {
  const waiting: ((answer: Response) => void)[] = [];
  const later = async ({ request }: { request: Request }) => {
    sent.push(await request.json());
    return new Promise<Response>((resolve) => waiting.push(resolve));
  };
  server.use(http.put("*/api/speech/words", later), http.delete("*/api/speech/words", later));
  return async (...words: { word: string; heard: string[] }[]) => {
    await waitFor(() => expect(waiting).toHaveLength(1));
    waiting.pop()!(HttpResponse.json({ words, hinted: words.length }));
  };
};
const press = (name: string | RegExp) => fireEvent.click(screen.getByRole("button", { name }));
const heardField = () => screen.getByLabelText<HTMLInputElement>("Always write it for");
/** For tests that watch or fake requests: this one can go out after the list is drawn. */
const suggestionsLoaded = () => screen.findByRole("button", { name: "Suggested 0" });

it("goes on as an edit when a word is added while its form is open again", async () => {
  const sent: unknown[] = [];
  server.use(listed());
  const answer = slowly(sent);
  render(<MyWords />);
  fireEvent.change(await search(), { target: { value: "zsh" } });
  press("Add “zsh”");
  press("Add");
  fireEvent.change(await search(), { target: { value: "zs" } });
  fireEvent.change(await search(), { target: { value: "zsh" } });
  press("Add “zsh”");
  fireEvent.change(heardField(), { target: { value: "z shell" } });
  heardField().focus();
  await answer({ word: "zsh", heard: [] });
  await screen.findByRole("button", { name: "Save" });
  expect([heardField().value, document.activeElement]).toEqual(["z shell", heardField()]);
  expect(rows()).toEqual([]);
  press("Save");
  await answer({ word: "zsh", heard: ["z shell"] });
  await waitFor(() => expect(rows()).toEqual(["Edit zsh, always written for z shell"]));
  expect(sent.at(-1)).toEqual({ word: "zsh", heard: ["z shell"], replaces: "zsh", was: [] });
});

it("keeps an open row under Replacing when an earlier save takes its last replacement", async () => {
  const words = [
    { word: "merge", heard: ["murge, twice"] },
    { word: "nginx", heard: ["engine x"] },
  ];
  const sent: unknown[] = [];
  server.use(listed(...words));
  const answer = slowly(sent);
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Replacing 2" }));
  press(/^Edit merge/);
  // A text with a comma, which only another Client can save, stays one text.
  press("Save");
  await answer(...words);
  await waitFor(() => expect(screen.queryByLabelText("Word")).toBeNull());
  expect(sent).toEqual([{ ...words[0], replaces: "merge", was: ["murge, twice"] }]);

  press(/^Edit merge/);
  fireEvent.change(heardField(), { target: { value: "" } });
  press("Save");
  press(/^Edit nginx/);
  press(/^Edit merge/);
  fireEvent.change(heardField(), { target: { value: "mersh" } });
  await answer({ word: "merge", heard: [] }, words[1]!);
  await screen.findByRole("button", { name: "Replacing 1" });
  expect(heardField().value).toBe("mersh");
});

it("shows a change that is answered after the list was closed and opened again, and an Undo from before", async () => {
  const [merge, nginx] = ["merge", "nginx"].map((word) => ({ word, heard: [] as string[] }));
  let words = [merge!, nginx!];
  server.use(http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: 2 })));
  const answer = slowly();
  let undo: () => unknown = () => {};
  toastBus.handler = { error: vi.fn(), info: vi.fn(), infoAction: (_, __, act) => ((undo = act), () => {}) };
  const first = render(<MyWords />);
  await suggestionsLoaded();
  press("Edit merge");
  const fetched = vi.spyOn(window, "fetch");
  press("Delete");
  first.unmount();
  render(<MyWords />);
  await waitFor(() => expect(fetched).toHaveBeenCalled());
  // The list is read after the change, not beside it.
  expect(fetched).toHaveBeenCalledOnce();
  await answer(...(words = [nginx!]));
  await waitFor(() => expect(rows()).toEqual(["Edit nginx"]));
  undo();
  await answer(merge!, nginx!);
  await waitFor(() => expect(rows()).toEqual(["Edit merge", "Edit nginx"]));
});

it("gives up on a change without an answer, and lets the next one through", async () => {
  const words = [{ word: "merge", heard: [] }];
  server.use(listed(...words));
  const answer = slowly();
  render(<MyWords />);
  await suggestionsLoaded();
  press("Edit merge");
  const deadline = new AbortController();
  vi.spyOn(AbortSignal, "timeout").mockReturnValueOnce(deadline.signal);
  fireEvent.change(heardField(), { target: { value: "murge" } });
  press("Save");
  await waitFor(() => expect(AbortSignal.timeout).toHaveBeenCalled());
  deadline.abort();
  expect((await screen.findByRole("alert")).textContent).toBe("Could not reach the Daemon.");
  press("Save");
  await answer(...words);
  await waitFor(() => expect(screen.queryByLabelText("Word")).toBeNull());
});

it("keeps what a save changed when only the word was typed before its answer", async () => {
  const nginx = { word: "nginx", heard: [] };
  const sent: unknown[] = [];
  server.use(listed({ word: "merge", heard: [] }, nginx));
  const answer = slowly(sent);
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Edit merge" }));
  fireEvent.change(heardField(), { target: { value: "murge" } });
  press("Save");
  press("Edit nginx");
  press("Edit merge, not saved");
  press("Cancel");
  press("Edit merge");
  fireEvent.change(screen.getByLabelText("Word"), { target: { value: "Merge" } });
  // "mersh" came from another browser, and is taken out here.
  await answer({ word: "merge", heard: ["murge", "mersh"] }, nginx);
  await waitFor(() => expect(heardField().value).toBe("murge, mersh"));
  fireEvent.change(heardField(), { target: { value: "murge" } });
  press("Save");
  await waitFor(() =>
    expect(sent.at(-1)).toEqual({ word: "Merge", heard: ["murge"], replaces: "merge", was: ["murge", "mersh"] }),
  );
  await answer({ word: "Merge", heard: ["murge"] }, nginx);
  await waitFor(() => expect(screen.queryByLabelText("Word")).toBeNull());
});

it("looks whether a delete without an answer went through, and then offers Undo", async () => {
  const merge = { word: "merge", heard: [] };
  let words = [merge];
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: words.length })),
    http.delete("*/api/speech/words", () => HttpResponse.error()),
  );
  const infoAction = vi.fn(() => () => {});
  toastBus.handler = { error: vi.fn(), info: vi.fn(), infoAction };
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: "Edit merge" }));
  // Another browser changed its capitals; the Daemon takes it for the same word.
  words = [{ word: "Merge", heard: [] }];
  press("Delete");
  expect((await screen.findByRole("alert")).textContent).toBe("Could not reach the Daemon.");
  expect(infoAction).not.toHaveBeenCalled();
  words = [];
  press("Delete");
  await waitFor(() => expect(infoAction).toHaveBeenCalledWith("Deleted merge", "Undo", expect.any(Function)));
  await waitFor(() => expect(screen.queryByLabelText("Word")).toBeNull());
});

it("keeps the form when a word is refused and the reason is cut off, though the list has that word", async () => {
  let words: { word: string; heard: string[] }[] = [];
  server.use(http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: words.length })));
  render(<MyWords />);
  await suggestionsLoaded();
  fireEvent.change(await search(), { target: { value: "merge" } });
  press("Add “merge”");
  // Another Client adds it first.
  words = [{ word: "merge", heard: [] }];
  const cut = new ReadableStream({ pull: (body) => body.error(new TypeError("network error")) });
  vi.spyOn(window, "fetch").mockResolvedValueOnce(new Response(cut, { status: 400 }));
  press("Add");
  expect((await screen.findByRole("alert")).textContent).toBe("That did not work.");
  expect(screen.getByLabelText<HTMLInputElement>("Word").value).toBe("merge");
});

it("counts a save without an answer as done once the list has it as sent", async () => {
  const merge = { word: "merge", heard: ["murge"] };
  let words = [merge];
  server.use(
    http.get("*/api/speech/words", () => HttpResponse.json({ words, hinted: 1 })),
    http.put("*/api/speech/words", () => HttpResponse.error()),
  );
  const error = vi.fn();
  toastBus.handler = { error, info: vi.fn(), infoAction: vi.fn() };
  render(<MyWords />);
  fireEvent.click(await screen.findByRole("button", { name: /^Edit merge/ }));
  fireEvent.change(screen.getByLabelText("Word"), { target: { value: " rebase " } });
  fireEvent.change(heardField(), { target: { value: "re  base, Re base, rebase" } });
  press("Save");
  expect((await screen.findByRole("alert")).textContent).toBe("Could not reach the Daemon.");
  words = [{ word: "rebase", heard: ["re base"] }];
  press("Save");
  await waitFor(() => expect(rows()).toEqual(["Edit rebase, always written for re base"]));
  expect(error).not.toHaveBeenCalled();
});
