import type { McpLoginSummary, McpServerView } from "./api";

export function showsLoginState(server: McpServerView): boolean {
  return !!server.loginId && !!server.loginAction && server.loginAction !== "none";
}

export function loginFor(server: McpServerView, logins: McpLoginSummary[]): McpLoginSummary | undefined {
  return server.loginId ? logins.find((login) => login.id === server.loginId) : undefined;
}

const SUPPORT_REASONS: Record<string, string> = {
  not_checked: "Not checked yet",
  pending: "Still checking",
  timeout: "The server did not answer in time",
  unreachable: "The server could not be reached",
  blocked_url: "The server address is not allowed for a login",
  no_metadata: "The server publishes no usable login information",
  unexpected_response: "The server answered unexpectedly",
  store_unreadable: "The saved logins could not be read",
};

export function supportReasonText(reason: string | undefined): string {
  return reason ? (SUPPORT_REASONS[reason] ?? `Check failed (${reason})`) : "Unknown";
}
