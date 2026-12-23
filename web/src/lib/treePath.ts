/** Drops empty and `.` segments, so `src//a.rs` names the same entry as the Files tree's `src/a.rs`. */
export const normalizePath = (path: string) =>
  path
    .split("/")
    .filter((part) => part && part !== ".")
    .join("/");

/** `path` is `entry` or lies inside it. */
export const isWithin = (entry: string, path: string) => path === entry || path.startsWith(`${entry}/`);
