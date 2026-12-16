import { describe, expect, it } from "vitest";

import type { SkillRoot, SkillsResponse } from "./api";
import { buildSkillIndex, resolveSkillSource } from "./skillProvenance";

const roots: SkillRoot[] = [
  { id: "claude-user", label: "Claude", relativePath: ".claude/skills", consumers: ["claude"], legacy: false },
  { id: "gemini-user", label: "Gemini", relativePath: ".gemini/skills", consumers: ["gemini"], legacy: false },
];

const response: SkillsResponse = {
  roots,
  skills: [
    {
      directory: "aoe-review",
      name: "aoe-review",
      description: "",
      provenance: { kind: "aoe-managed" },
      provenanceLabel: "aoe-managed",
      writable: true,
    },
    {
      directory: "review-dir",
      name: "diverge-name",
      description: "",
      provenance: { kind: "external", root: "claude-user" },
      provenanceLabel: "external:claude-user",
      writable: false,
    },
    {
      directory: "orphan-dir",
      name: "orphan-dir",
      description: "",
      provenance: { kind: "external", root: "mystery-root" },
      provenanceLabel: "external:mystery-root",
      writable: false,
    },
    {
      directory: "shared",
      name: "shared-a",
      description: "",
      provenance: { kind: "external", root: "claude-user" },
      provenanceLabel: "external:claude-user",
      writable: false,
    },
    {
      directory: "shared-b",
      name: "shared",
      description: "",
      provenance: { kind: "external", root: "gemini-user" },
      provenanceLabel: "external:gemini-user",
      writable: false,
    },
    {
      directory: "dupkey",
      name: "dupkey-full",
      description: "",
      provenance: { kind: "aoe-managed" },
      provenanceLabel: "aoe-managed",
      writable: true,
    },
    {
      directory: "dupkey-alt",
      name: "dupkey",
      description: "",
      provenance: { kind: "aoe-managed" },
      provenanceLabel: "aoe-managed",
      writable: true,
    },
  ],
};

const index = buildSkillIndex(response);

describe("resolveSkillSource", () => {
  it("resolves a command name to its provenance across single/ambiguous/unknown cases", () => {
    const cases: [string, ReturnType<typeof resolveSkillSource>][] = [
      ["aoe-review", { kind: "single", label: "AoE", managed: true }],
      ["review-dir", { kind: "single", label: "Claude", managed: false }],
      ["diverge-name", { kind: "single", label: "Claude", managed: false }],
      ["shared", { kind: "multiple" }],
      ["dupkey", { kind: "single", label: "AoE", managed: true }],
      ["does-not-exist", null],
    ];
    for (const [name, expected] of cases) {
      expect(resolveSkillSource(index, name), name).toEqual(expected);
    }
  });
});
