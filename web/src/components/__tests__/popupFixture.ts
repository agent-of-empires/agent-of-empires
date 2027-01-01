import { onTestFinished } from "vitest";

export function makePopup(): Window {
  const frame = document.body.appendChild(document.createElement("iframe"));
  onTestFinished(() => frame.remove());
  const popup = frame.contentWindow!;
  popup.opener = window;
  return popup;
}
