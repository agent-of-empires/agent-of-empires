// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";

import { focusAfterCard } from "./cardFocus";

afterEach(() => document.body.replaceChildren());

describe("focusAfterCard", () => {
  it("takes the composer's field on a fine pointer, else the transcript", () => {
    const cases: Array<[string, "field" | "disabled" | "none", boolean, "field" | "transcript"]> = [
      ["fine pointer", "field", false, "field"],
      ["a phone keeps its keyboard closed", "field", true, "transcript"],
      ["composer folded or not drawn", "none", false, "transcript"],
      ["a field that refuses focus", "disabled", false, "transcript"],
    ];
    for (const [label, composerHas, coarse, want] of cases) {
      document.body.replaceChildren();
      const transcript = document.createElement("div");
      transcript.tabIndex = 0;
      const composer = document.createElement("div");
      const field = document.createElement("textarea");
      if (composerHas === "disabled") field.disabled = true;
      if (composerHas !== "none") composer.append(field);
      document.body.append(transcript, composer);
      focusAfterCard(composer, transcript, coarse);
      expect(document.activeElement, label).toBe(want === "field" ? field : transcript);
    }
  });
});
