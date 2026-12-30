/** Less than this is no keyboard: a bar of its own is 44 to 69 points high, a phone's keyboard sideways about 180. */
const KEYBOARD_MIN = 100;

/** `cramped`: open on a phone held sideways, where it leaves a page too few lines. */
export type KeyboardState = "closed" | "open" | "cramped";

/** The frame decides whether it is open, since iOS also reports a shown keyboard when a phone turns without one. */
export function keyboardState(
  keyboard: { screenY: number; height: number } | null,
  screen: { width: number; height: number },
): KeyboardState {
  if (!keyboard || Math.min(keyboard.height, screen.height - keyboard.screenY) <= KEYBOARD_MIN) return "closed";
  return screen.width > screen.height && screen.height < 500 ? "cramped" : "open";
}
