// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { messageBodyText } from "./useMessageMenu";

describe("messageBodyText", () => {
  // jsdom renders nothing and has no innerText, as a closed summary reads in Safari or Firefox: its text content.
  it("leaves code block controls out of a part that isn't rendered", () => {
    const root = document.createElement("div");
    root.innerHTML = `<details><summary>Compaction summary</summary><div data-message-body>
      <p>Kept: the flaky test waits for ready.</p>
      <div data-copy-skip> <span>ts</span> <button>Copy</button> </div>
      <pre>await ready;</pre>
    </div></details>`;
    const text = messageBodyText(root);
    expect(text).toContain("await ready;");
    expect(text).not.toMatch(/\bts\b|\bcopy\b/i);
  });
});
