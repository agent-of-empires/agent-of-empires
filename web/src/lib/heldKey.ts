/** The key press that closed a dialog or menu stays that one's until its keyup: its repeats reach nothing underneath. */
export function keepHeldKey(key: "Enter" | "Escape") {
  const release = () => {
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
