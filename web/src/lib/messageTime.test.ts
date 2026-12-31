import { describe, expect, it } from "vitest";

import { messageTimeLabel } from "./messageTime";

const LA = "America/Los_Angeles";
// 2026-12-16 14:05 in Los Angeles.
const NOW = new Date("2026-12-16T22:05:09Z");

describe("messageTimeLabel", () => {
  it.each([
    ["2026-12-16T22:05:09Z", "en-US", "2:05 PM"],
    ["2026-12-16T22:05:09Z", "en-GB", "14:05"],
    ["2026-12-16T08:01:00Z", "en-US", "12:01 AM"],
    ["2026-12-16T07:59:00Z", "en-US", "Dec 15, 11:59 PM"],
    ["2025-11-03T20:00:00Z", "en-US", "Nov 3, 2025, 12:00 PM"],
  ])("%s in %s reads %s", (at, locale, want) => {
    expect(messageTimeLabel(new Date(at), NOW, locale, LA).replace(/\s/g, " ")).toBe(want);
  });

  it("compares days the same way in any locale", () => {
    const yesterday = new Date("2026-12-16T07:59:00Z");
    for (const locale of ["ar-EG", "th-TH", "fr-FR"]) {
      expect(messageTimeLabel(yesterday, NOW, locale, LA)).not.toBe(messageTimeLabel(NOW, NOW, locale, LA));
      expect(messageTimeLabel(NOW, NOW, locale, LA)).toBe(
        new Intl.DateTimeFormat(locale, { hour: "numeric", minute: "2-digit", timeZone: LA }).format(NOW),
      );
    }
  });
});
