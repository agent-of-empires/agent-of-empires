import type { SessionStatus } from "./types";

const WORDS: Partial<Record<SessionStatus, string>> = { Running: "Working", Waiting: "Needs you" };

/** The phone Session header's second line: what the Session is doing, or the open view's name away from the agent,
 *  then where it works: its branch, else its project folder unless the title already says it. */
export function headerStatusLine({
  status,
  viewLabel,
  branch,
  project,
  title,
}: {
  status: SessionStatus;
  viewLabel: string | null | undefined;
  branch: string | null | undefined;
  project: string;
  title: string;
}): string {
  const word = viewLabel ?? WORDS[status] ?? status;
  const where = branch?.trim() || (project !== title ? project : "");
  return where ? `${word} · ${where}` : word;
}
