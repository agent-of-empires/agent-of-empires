import assert from "node:assert/strict";
import { createServer, type RequestListener } from "node:http";
import type { AddressInfo } from "node:net";
import { test } from "node:test";
import { lookAt } from "./lookAt.ts";

const json = (status: number, body: object): RequestListener => {
  return (_, res) => void res.writeHead(status, { "Content-Type": "application/json" }).end(JSON.stringify(body));
};
const page = (status: number, body: string): RequestListener => {
  return (_, res) => void res.writeHead(status, { "Content-Type": "text/html" }).end(body);
};

async function at(answer: RequestListener, left = new AbortController().signal) {
  const server = createServer(answer).listen(0, "127.0.0.1");
  await new Promise((resolve) => server.once("listening", resolve));
  try {
    return await lookAt(`http://127.0.0.1:${(server.address() as AddressInfo).port}`, left, 300);
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

const to = (Location: string): RequestListener => {
  return ({ url }, res) => {
    if (url === "/api/login/status") res.writeHead(302, { Location });
    res.end("<script src=/app.js></script>");
  };
};

test("aoe, a sign-in in front of it and a computer that says nothing may be added", async () => {
  assert.equal(await at(json(200, { required: true, authenticated: false })), null, "with a passphrase");
  assert.equal(await at(json(401, { error: "unauthorized", message: "Invalid or missing auth token" })), null);
  assert.equal(await at(json(429, { error: "rate_limited" })), null);

  assert.equal(await at(page(401, "")), null);
  assert.equal(await at(page(403, '<form action="/oauth2/start">')), null);
  assert.equal(await at(page(200, "<input name=p type=password>")), null);
  for (const path of [
    "/login?next=/",
    "/users/sign_in",
    "/realms/a/openid-connect/auth",
    "/outpost.goauthentik.io/start",
  ]) {
    assert.equal(await at(to(path)), null, path);
  }

  assert.equal(await at(page(502, "Bad Gateway")), null);
  assert.equal(await at(() => {}), null, "no answer in time");
});

test("a website is refused, and so is an address that leads to another one", async () => {
  for (const website of [
    page(404, "<h1>Not found</h1>"),
    page(200, "<h1>News</h1>"),
    json(404, { error: "not_found" }),
    page(403, "Blocked"),
    page(429, "Too many requests"),
    ...["/", "/api/login/status/", "/en/api/login/status", "/lessons/", "/authors/", "/signing"].map(to),
  ]) {
    assert.match((await at(website)) ?? "", /^There is no aoe/);
  }

  const elsewhere = createServer(json(200, { required: false })).listen(0, "127.0.0.1");
  await new Promise((resolve) => elsewhere.once("listening", resolve));
  const host = `127.0.0.1:${(elsewhere.address() as AddressInfo).port}`;
  const said = await at((_, res) => void res.writeHead(302, { Location: `http://${host}/api/login/status` }).end());
  assert.ok(said?.startsWith(`This address leads on to ${host},`), "also when aoe answers there");
  elsewhere.close();
});

test("aoe that does not accept the address says how it would", async () => {
  const denied: RequestListener = (_, res) =>
    void res.writeHead(403, { "AoE-Error-Code": "access_policy_denied" }).end("forbidden");
  assert.match((await at(denied)) ?? "", /--allowed-host 127\.0\.0\.1 /);
});

test("the question carries no token and no cookie", async () => {
  let asked = "";
  await at((req, res) => {
    asked = `${req.method} ${req.url} ${req.headers.cookie ?? ""}${req.headers.authorization ?? ""}`;
    res.end();
  });
  assert.equal(asked, "GET /api/login/status ");
});
