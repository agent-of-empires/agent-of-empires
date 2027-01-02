const kept = new Set<string>();

/** The key press that closed a dialog or menu stays that one's until its keyup: its repeats reach nothing underneath. */
export function keepHeldKey(key: "Enter" | "Escape") {
  if (kept.has(key)) return;
  kept.add(key);
  const release = () => {
    kept.delete(key);
    window.removeEventListener("keydown", onKeyDown, true);
    window.removeEventListener("keyup", onKeyUp, true);
  };
  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key !== key) return;
    if (!e.repeat) return release();
    e.preventDefault();
    e.stopImmediatePropagation();
  };
  const onKeyUp = (e: KeyboardEvent) => {
    if (e.key === key) release();
  };
  window.addEventListener("keydown", onKeyDown, true);
  window.addEventListener("keyup", onKeyUp, true);
}
