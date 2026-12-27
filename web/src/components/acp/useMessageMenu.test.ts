// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { messageBodyText, selectMessageText } from "./useMessageMenu";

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

describe("selectMessageText", () => {
  it("takes the part nearest the press after the message scrolled", () => {
    const root = document.createElement("div");
    root.innerHTML = `<p data-message-body>First part</p><div data-card>Tool card</div><p data-message-body>Second</p>`;
    document.body.append(root);
    // Viewport rects 150px above where they were at the press, which landed 5px below the first part.
    const tops = new Map<Element, [number, number]>([
      [root, [-150, 90]],
      [root.children[0]!, [-150, -110]],
      [root.children[1]!, [-110, -50]],
      [root.children[2]!, [-50, -10]],
    ]);
    for (const [el, [top, bottom]] of tops) el.getBoundingClientRect = () => ({ top, bottom }) as DOMRect;
    selectMessageText(root, { target: root.children[1]!, y: 45 });
    expect(window.getSelection()!.toString()).toBe("First part");
    root.remove();
  });
});
