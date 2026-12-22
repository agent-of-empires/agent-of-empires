import { describe, expect, it } from "vitest";

import { attachmentCaption } from "./attachmentCaption";

describe("attachmentCaption", () => {
  it.each([
    [{ width: 390, height: 844 }, 217_088, "390 × 844 · 212 KB"],
    [undefined, 512, "512 B"],
    [undefined, 1_468_006, "1.4 MB"],
    [undefined, 12_582_912, "12 MB"],
    [{ width: 1, height: 1 }, undefined, "1 × 1"],
    [undefined, undefined, ""],
  ])("%o and %o bytes read %s", (pixels, bytes, caption) => {
    expect(attachmentCaption(pixels, bytes)).toBe(caption);
  });
});
