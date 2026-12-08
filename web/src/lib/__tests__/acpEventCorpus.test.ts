import { describe, expect, it } from "vitest";

import corpusJsonl from "../../../../tests/fixtures/acp-events.jsonl?raw";
import { ACP_EVENT_TAGS } from "./acpEventTags";

// Rows come from src/acp/event_store/corpus.rs, which pins them against the Rust `Event` enum.

interface Row {
  kind: "canonical" | "legacy";
  variant: string;
  event: unknown;
}

const rows: Row[] = corpusJsonl
  .trim()
  .split("\n")
  .map((line) => JSON.parse(line) as Row);

const tagOf = (event: unknown): string => (typeof event === "string" ? event : Object.keys(event as object)[0]);

describe("stored ACP event corpus", () => {
  it("names a member of the AcpEvent union in every row", () => {
    for (const row of rows) {
      expect(tagOf(row.event), row.variant).toBe(row.variant);
      expect(Object.keys(ACP_EVENT_TAGS), row.variant).toContain(row.variant);
    }
  });

  it("has exactly one canonical row per AcpEvent member", () => {
    const canonical = rows.filter((row) => row.kind === "canonical").map((row) => row.variant);
    expect([...canonical].sort()).toEqual(Object.keys(ACP_EVENT_TAGS).sort());
  });
});
