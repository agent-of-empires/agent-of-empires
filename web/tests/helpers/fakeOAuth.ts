// A loopback MCP server that asks for OAuth: protected-resource and authorization-server metadata,
// dynamic client registration, a consent page with an Allow button, and a PKCE-checked token endpoint.
// The browser reaches the consent page as `localhost`, another site than the Daemon's `127.0.0.1`, so the
// redirect back to the Daemon is cross-site and carries no SameSite=Strict cookie.

import { createHash, randomBytes } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";

export interface FakeOAuth {
  base: string;
  resource: string;
  authorizedInitializes(): number;
  issued(): string[];
  close(): Promise<void>;
}

const mint = (prefix: string) => `${prefix}-${randomBytes(12).toString("hex")}`;

function readBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    req.on("data", (c: Buffer) => chunks.push(c));
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}

const escapeHtml = (text: string) => text.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);

function json(res: ServerResponse, status: number, body: unknown, headers: Record<string, string> = {}) {
  res.writeHead(status, { "Content-Type": "application/json", ...headers });
  res.end(JSON.stringify(body));
}

export async function startFakeOAuth(options: { protectedResource?: boolean } = {}): Promise<FakeOAuth> {
  const protectedResource = options.protectedResource ?? true;
  const clients = new Map<string, string[]>();
  const codes = new Map<string, { clientId: string; redirectUri: string; challenge: string }>();
  const accessTokens = new Set<string>();
  const issued: string[] = [];
  let initializes = 0;
  let base = "";
  let browserBase = "";

  const server = createServer(async (req, res) => {
    const url = new URL(req.url ?? "/", base);
    const body = await readBody(req);
    if (url.pathname === "/mcp") {
      const bearer = req.headers.authorization?.startsWith("Bearer ") ? req.headers.authorization.slice(7) : "";
      if (protectedResource && !accessTokens.has(bearer)) {
        res.writeHead(401, {
          "WWW-Authenticate": `Bearer resource_metadata="${base}/.well-known/oauth-protected-resource/mcp"`,
        });
        return res.end();
      }
      const request = (() => {
        try {
          return JSON.parse(body) as { id?: unknown; method?: string };
        } catch {
          return {};
        }
      })();
      if (request.method === "initialize") initializes += 1;
      return json(res, 200, {
        jsonrpc: "2.0",
        id: request.id ?? 1,
        result: { protocolVersion: "2025-06-18", capabilities: {}, serverInfo: { name: "fake", version: "0" } },
      });
    }
    if (url.pathname === "/.well-known/oauth-protected-resource/mcp") {
      return json(res, 200, { resource: `${base}/mcp`, authorization_servers: [base] });
    }
    if (url.pathname === "/.well-known/oauth-authorization-server") {
      return json(res, 200, {
        issuer: base,
        authorization_endpoint: `${browserBase}/authorize`,
        token_endpoint: `${base}/token`,
        registration_endpoint: `${base}/register`,
        response_types_supported: ["code"],
        grant_types_supported: ["authorization_code"],
        code_challenge_methods_supported: ["S256"],
      });
    }
    if (url.pathname === "/register" && req.method === "POST") {
      let request: { redirect_uris?: unknown };
      try {
        request = JSON.parse(body) as { redirect_uris?: unknown };
      } catch {
        return json(res, 400, { error: "invalid_client_metadata" });
      }
      if (!Array.isArray(request.redirect_uris) || request.redirect_uris.length === 0) {
        return json(res, 400, { error: "invalid_client_metadata" });
      }
      const clientId = mint("client");
      const redirectUris = request.redirect_uris.map(String);
      clients.set(clientId, redirectUris);
      return json(res, 201, { client_id: clientId, redirect_uris: redirectUris });
    }
    if (url.pathname === "/authorize" || url.pathname === "/authorize/approve") {
      const p = url.pathname === "/authorize" ? url.searchParams : new URLSearchParams(body);
      const clientId = p.get("client_id") ?? "";
      const redirectUri = p.get("redirect_uri") ?? "";
      if (
        !clients.get(clientId)?.includes(redirectUri) ||
        p.get("response_type") !== "code" ||
        p.get("code_challenge_method") !== "S256" ||
        p.get("resource") !== `${base}/mcp`
      ) {
        return json(res, 400, { error: "invalid_request" });
      }
      if (req.method === "GET") {
        const fields = [...p.entries()]
          .map(([name, value]) => `<input type="hidden" name="${escapeHtml(name)}" value="${escapeHtml(value)}">`)
          .join("");
        res.writeHead(200, { "Content-Type": "text/html" });
        return res.end(
          `<!doctype html><title>Fake login</title><form method="post" action="/authorize/approve">${fields}<button>Allow</button></form>`,
        );
      }
      const code = mint("code");
      issued.push(code);
      codes.set(code, { clientId, redirectUri, challenge: p.get("code_challenge") ?? "" });
      const location = new URL(redirectUri);
      location.searchParams.set("code", code);
      location.searchParams.set("state", p.get("state") ?? "");
      res.writeHead(302, { Location: location.toString() });
      return res.end();
    }
    if (url.pathname === "/token" && req.method === "POST") {
      const form = new URLSearchParams(body);
      const grant = codes.get(form.get("code") ?? "");
      codes.delete(form.get("code") ?? "");
      const challenge = createHash("sha256")
        .update(form.get("code_verifier") ?? "")
        .digest("base64url");
      if (
        form.get("grant_type") !== "authorization_code" ||
        !grant ||
        grant.challenge !== challenge ||
        grant.clientId !== form.get("client_id") ||
        grant.redirectUri !== form.get("redirect_uri")
      ) {
        return json(res, 400, { error: "invalid_grant" });
      }
      const accessToken = mint("access");
      accessTokens.add(accessToken);
      issued.push(accessToken);
      return json(res, 200, { access_token: accessToken, token_type: "Bearer", expires_in: 3600 });
    }
    json(res, 404, { error: "not_found" });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = (server.address() as AddressInfo).port;
  base = `http://127.0.0.1:${port}`;
  browserBase = `http://localhost:${port}`;
  return {
    base,
    resource: `${base}/mcp`,
    authorizedInitializes: () => initializes,
    issued: () => [...issued],
    close: () =>
      new Promise((resolve) => {
        server.close(() => resolve());
        server.closeAllConnections();
      }),
  };
}
