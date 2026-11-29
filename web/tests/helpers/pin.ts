import type { Locator } from "@playwright/test";

// A frame is ~16ms at 60fps, so this caps the wait near 10s.
const MAX_PIN_FRAMES = 600;

// Pinned with layout unchanged for 3 frames, so no late re-pin can undo the scroll that follows.
export async function waitForInitialPin(viewport: Locator, lastLine: string) {
  await viewport.evaluate(
    (el, { last, maxFrames }) =>
      new Promise<void>((resolve, reject) => {
        let stableFrames = 0;
        let frames = 0;
        let prev = "";
        const tick = () => {
          const pinned = el.scrollTop > 0 && el.scrollHeight - el.clientHeight - el.scrollTop <= 1;
          const key = `${el.scrollTop}:${el.scrollHeight}`;
          stableFrames = pinned && key === prev && el.textContent?.includes(last) ? stableFrames + 1 : 0;
          prev = key;
          if (stableFrames >= 3) resolve();
          else if (++frames >= maxFrames) {
            reject(
              new Error(
                `viewport not pinned and stable after ${maxFrames} frames: scrollTop=${el.scrollTop}, ` +
                  `scrollHeight=${el.scrollHeight}, clientHeight=${el.clientHeight}`,
              ),
            );
          } else requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
      }),
    { last: lastLine, maxFrames: MAX_PIN_FRAMES },
  );
}
