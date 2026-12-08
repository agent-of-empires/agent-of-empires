/** A unique id that also works on plain-HTTP LAN dashboards, where `crypto.randomUUID` is absent.
 *  The only place allowed to call it (see the eslint config). */
export function newRandomId(): string {
  const c = globalThis.crypto;
  // eslint-disable-next-line no-restricted-syntax
  if (c && typeof c.randomUUID === "function") return c.randomUUID();
  if (c && typeof c.getRandomValues === "function") {
    return "10000000-1000-4000-8000-100000000000".replace(/[018]/g, (digit) =>
      (Number(digit) ^ (c.getRandomValues(new Uint8Array(1))[0]! & (15 >> (Number(digit) / 4)))).toString(16),
    );
  }
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}-${Math.random().toString(36).slice(2)}`;
}
