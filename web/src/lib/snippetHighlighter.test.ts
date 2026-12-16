import { readFileSync, readdirSync } from "node:fs";
import { describe, expect, it, vi } from "vitest";
import { bundledThemes } from "shiki/themes";

vi.mock("@pierre/diffs", () => ({ getSharedHighlighter: vi.fn() }));

import { langIdForHint } from "./snippetHighlighter";

describe("builtin theme syntax palettes", () => {
  it("each name a palette shiki bundles", () => {
    const dir = new URL("../../../themes/builtin/", import.meta.url);
    const files = readdirSync(dir).filter((f) => f.endsWith(".toml"));
    expect(files.length).toBeGreaterThan(0);
    for (const file of files) {
      const id = /^\s*shiki_theme\s*=\s*"([^"]+)"/m.exec(readFileSync(new URL(file, dir), "utf8"))?.[1];
      expect(id, `${file} declares no shiki_theme`).toBeTruthy();
      expect(Object.hasOwn(bundledThemes, id!), `${file} names "${id}"`).toBe(true);
    }
  });
});

it.each<[string, string | null]>([
  ...["typescript", "rs", "c#"].map((id): [string, string] => [id, id]),
  ["h", "c"],
  ["mli", "ocaml"],
  ["golang", "go"],
  ["RUST", "rust"],
  ["Dockerfile", "dockerfile"],
  ["makefile", "make"],
  ["notalang", null],
  ["", null],
  ["constructor", null],
])("langIdForHint(%j) is %j", (hint, expected) => {
  expect(langIdForHint(hint)).toBe(expected);
});
