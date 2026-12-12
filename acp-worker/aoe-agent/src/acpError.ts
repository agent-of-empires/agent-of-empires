/**
 * Failure text for a tool's ACP request. The daemon keeps the JSON-RPC
 * `message` generic and puts the reason in `data`, so a bare rethrow reaches
 * the model as "Internal error" with the reason dropped.
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module scope,
 * so importing it from a test would connect to stdio.
 */

import * as acp from "@agentclientprotocol/sdk";

function reason(err: acp.RequestError): string {
  const data = err.data;
  if (typeof data === "string" && data.trim()) return data.trim();
  if (typeof data !== "string" && data != null) return JSON.stringify(data);
  // Without usable data only the code distinguishes one refusal from another.
  return `${err.message} (code ${err.code})`;
}

/** Wrap `err` with the request `method` and its reason, keeping `err` as the cause. */
export function acpFailure(method: string, err: unknown): Error {
  const detail =
    err instanceof acp.RequestError
      ? reason(err)
      : err instanceof Error
        ? err.message
        : String(err);
  return new Error(`${method} failed: ${detail}`, { cause: err });
}
