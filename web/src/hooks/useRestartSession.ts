import type { SessionResponse } from "../lib/types";

export function useRestartSession(_readSessions: () => SessionResponse[]): {
  request: (id: string) => void;
  pending: SessionResponse | null;
  confirm: () => void;
  cancel: () => void;
} {
  return { request: (_id) => {}, pending: null, confirm: () => {}, cancel: () => {} };
}
