import { describe, expect, it } from "vitest";
import { filterSuggestions } from "./suggestionFilter";
import type { SuggestionItem } from "./types";

const item = (id: string, mapping_key: string | null, over: Partial<SuggestionItem> = {}): SuggestionItem => ({
  id,
  provider_id: "gh",
  title: `Title ${id}`,
  reason: "Assigned to you",
  source_url: "",
  source_ref: `${mapping_key ?? "x"}#${id}`,
  preview: "",
  criterion: "assigned",
  mapping_key,
  draft: { title: "", prompt: "" },
  dismissed: false,
  ...over,
});

const items = [
  item("1", "acme/web"),
  item("2", "acme/web"),
  item("3", "acme/api", { title: "Fix the LOGIN page" }),
  item("4", "other/tool", { reason: "Review requested" }),
  item("5", "standalone"),
  item("6", null),
];

const ids = (list: SuggestionItem[]) => list.map((i) => i.id);

describe("filterSuggestions", () => {
  it("an org chip keeps every key under it, a key chip one key, and chips combine", () => {
    expect(ids(filterSuggestions(items, "", [{ org: "acme" }]))).toEqual(["1", "2", "3"]);
    expect(ids(filterSuggestions(items, "", [{ key: "acme/web" }]))).toEqual(["1", "2"]);
    expect(ids(filterSuggestions(items, "", [{ key: "acme/web" }, { org: "other" }]))).toEqual(["1", "2", "4"]);
    // An org chip does not match a key that merely shares its prefix.
    expect(ids(filterSuggestions([item("7", "acme-labs/x")], "", [{ org: "acme" }]))).toEqual([]);
  });

  it("applies the search within the selected chips", () => {
    expect(ids(filterSuggestions(items, "login", [{ key: "acme/web" }]))).toEqual([]);
    expect(ids(filterSuggestions(items, "title 2", [{ org: "acme" }]))).toEqual(["2"]);
  });
});
