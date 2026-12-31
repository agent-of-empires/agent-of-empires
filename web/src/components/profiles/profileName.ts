/** Mirrors the Daemon's `validate_new_profile_name` (src/session/mod.rs), which a Create or rename must pass; returns
 *  an error message or null. */
export function validateProfileName(name: string): string | null {
  if (!name) return "Name is required";
  if (name.length > 64) return "At most 64 characters";
  if (!/^[a-zA-Z0-9_-]+$/.test(name)) return "Only letters, digits, hyphens, and underscores";
  if (name.toLowerCase() === "all") return "'all' is reserved";
  return null;
}

/** The listed Profile a new name would collide with, other than `renaming`. Case-insensitive on purpose: stricter than
 *  the Daemon on a case-sensitive filesystem, since two names differing only in case read as one in the picker. */
export function takenBy(name: string, listed: readonly string[], renaming: string | null): string | null {
  const lower = name.toLowerCase();
  return listed.find((p) => p !== renaming && p.toLowerCase() === lower) ?? null;
}
