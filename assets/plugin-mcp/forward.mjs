// Bridges a stdio MCP client to one AoE MCP endpoint over the daemon's unix socket.
// Usage: node forward.mjs <socket> <plugin id> <server>
//        node forward.mjs <socket> --oauth <key id>
//        node forward.mjs --direct     (AOE_MCP_DIRECT_URL, AOE_MCP_DIRECT_HEADER_<n>="name: value")
// Env: AOE_PLUGIN_MCP_TOKEN (the derived credential), AOE_PLUGIN_MCP_SESSION (the session id),
// AOE_PLUGIN_MCP_HEADERS (optional JSON object of the server's own X- headers).
// Stdout carries only JSON-RPC lines; the credential is never printed.
import http from "node:http";
import https from "node:https";
import { randomUUID } from "node:crypto";
import readline from "node:readline";
import { StringDecoder } from "node:string_decoder";

const [socketPath, first, second] = process.argv.slice(2);
const token = process.env.AOE_PLUGIN_MCP_TOKEN ?? "";
const session = process.env.AOE_PLUGIN_MCP_SESSION ?? "";
const EXTRA_NAME = /^x-[a-z0-9_-]+$/;
const EXTRA_VALUE = /^[\x20-\x7e\t]*$/;
const extra = extraHeaders(process.env.AOE_PLUGIN_MCP_HEADERS);
const oauth = first === "--oauth";
const direct = socketPath === "--direct" ? new URL(process.env.AOE_MCP_DIRECT_URL) : undefined;
const directHeaders = Object.fromEntries(
  Object.entries(process.env)
    .filter(([name]) => direct && name.startsWith("AOE_MCP_DIRECT_HEADER_"))
    .map(([, line]) => [line.slice(0, line.indexOf(": ")), line.slice(line.indexOf(": ") + 2)]),
);
const endpoint = oauth ? `/mcp/oauth/${second}` : `/mcp/plugins/${first}/${second}`;
// The socket router accepts only this Host.
const HOST = "aoe-plugin-mcp.invalid";

function post(headers, options, onResponse) {
  if (direct) {
    const transport = direct.protocol === "https:" ? https : http;
    return transport.request(direct, { ...options, method: "POST", headers }, onResponse);
  }
  return http.request({ ...options, socketPath, path: endpoint, method: "POST", headers }, onResponse);
}
// Idle limit for one forwarded call, above the daemon's 600 s ceiling; any received bytes reset it.
const TIMEOUT_MS = 610_000;
// Bound on replaying initialize and notifications/initialized after the upstream lost the session.
const REPLAY_TIMEOUT_MS = 10_000;
const STREAM_IDLE_MS = 1_800_000;
const EXIT_GRACE_MS = 2_000;
const STREAM_LINGER_MS = 500;
// Calls forwarded at once. A slot is held until the reply is flushed to stdout, so a slow
// reader holds back new calls instead of buffering replies without limit. Calls beyond it wait
// in a bounded queue and are refused with an error past that; stdin is always read, so a
// cancel is handled at once. Control messages (initialize, ping, notifications) skip the limit.
const MAX_IN_FLIGHT = 16;
const MAX_QUEUED = 64;
const META_VERSION = "io.modelcontextprotocol/protocolVersion";
const VERSION_SHAPE = /^\d{4}-\d{2}-\d{2}$/;
const METHOD_SHAPE = /^[A-Za-z0-9_./-]+$/;
// From this revision on the server checks Mcp-Method and Mcp-Name against the body.
const STANDARD_HEADERS = "2026-07-28";
const SESSION_ID_SHAPE = /^[\x21-\x7e]+$/;
const REFUSAL_LIMIT = 1000;
const SESSION_LOST = "The MCP session expired and could not be re-established.";
const MAX_BUFFERED = 4 * 1024 * 1024;
const PROXY_REFUSAL_HEADER = "aoe-mcp-proxy-refusal";
const UNSAFE_TEXT =
  /[\u0000-\u001f\u007f-\u009f­؜᠎​-‏‪-‮⁠-⁯﻿￹-￻]+/g;
const NAME_PARAM = {
  "tools/call": "name",
  "prompts/get": "name",
  "resources/read": "uri",
  "resources/subscribe": "uri",
  "resources/unsubscribe": "uri",
  "tasks/get": "taskId",
  "tasks/update": "taskId",
  "tasks/cancel": "taskId",
};

let negotiated;
let mcpSession;
let stdinClosed = false;
const inFlight = new Map();
const recoveringIds = new Map();
const queue = [];
let pending = 0;
let active = 0;
let recovering = 0;
let recovery;
const heldDuringRecovery = [];
let initializeMessage;
let initializedMessage;

process.stdout.on("error", () => process.exit(0));

function write(message, flushed) {
  return process.stdout.write(`${JSON.stringify(message)}\n`, flushed);
}

const held = new Set();

function hold(response) {
  response.pause();
  held.add(response);
  if (held.size === 1) {
    process.stdout.once("drain", () => {
      const resumed = [...held];
      held.clear();
      resumed.forEach((response) => response.resume());
    });
  }
}

// `process.exit` can drop stdout bytes still buffered in a pipe; the empty write's callback
// runs only after everything written before it has been flushed.
function exitAfterFlush() {
  process.stdout.write("", () => process.exit(0));
}

function isRequest(message) {
  return typeof message?.method === "string" && message.id !== undefined && message.id !== null;
}

function fail(message, code, text, flushed) {
  if (isRequest(message)) {
    write({ jsonrpc: "2.0", id: message.id, error: { code, message: text } }, flushed);
  } else {
    flushed?.();
  }
}

// SEP-2243 header values travel Base64-wrapped when they are not plain visible ASCII.
function headerValue(value) {
  const plain =
    /^[\x20-\x7e]*$/.test(value) &&
    !/^[ \t]|[ \t]$/.test(value) &&
    !(value.startsWith("=?base64?") && value.endsWith("?="));
  return plain ? value : `=?base64?${Buffer.from(value, "utf8").toString("base64")}?=`;
}

function extraHeaders(raw) {
  let parsed;
  try {
    parsed = JSON.parse(raw ?? "{}");
  } catch {
    return {};
  }
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    return {};
  }
  const kept = {};
  for (const [key, value] of Object.entries(parsed)) {
    const name = key.toLowerCase();
    if (
      EXTRA_NAME.test(name) &&
      !name.startsWith("x-aoe-") &&
      !name.startsWith("x-forwarded-") &&
      name !== "x-real-ip" &&
      typeof value === "string" &&
      EXTRA_VALUE.test(value)
    ) {
      kept[name] = value;
    }
  }
  return kept;
}

function headersFor(message, body) {
  const headers = {
    ...(direct ? directHeaders : { ...extra, host: HOST, authorization: `Bearer ${token}`, "x-aoe-session": session }),
    accept: "application/json, text/event-stream",
    "content-type": "application/json",
    "content-length": Buffer.byteLength(body),
  };
  if (mcpSession !== undefined && message?.method !== "initialize") {
    headers["mcp-session-id"] = mcpSession;
  }
  const meta = message?.params?._meta?.[META_VERSION];
  const version = typeof meta === "string" ? meta : message?.method === "initialize" ? undefined : negotiated;
  if (typeof version !== "string") {
    return headers;
  }
  if (!VERSION_SHAPE.test(version)) {
    throw new Error("invalid protocol version");
  }
  headers["mcp-protocol-version"] = version;
  if (version >= STANDARD_HEADERS && typeof message.method === "string") {
    if (!METHOD_SHAPE.test(message.method)) {
      throw new Error("invalid method");
    }
    headers["mcp-method"] = message.method;
    const name = message.params?.[NAME_PARAM[message.method]];
    if (typeof name === "string") {
      headers["mcp-name"] = headerValue(name);
    }
  }
  return headers;
}

function isJsonRpc(value) {
  return value !== null && typeof value === "object" && value.jsonrpc === "2.0";
}

function parsed(text) {
  try {
    const value = JSON.parse(text);
    return Array.isArray(value) ? value : [value];
  } catch {
    return [];
  }
}

function eventData(event) {
  return event
    .split(/\r?\n/)
    .filter((line) => line.startsWith("data:"))
    .map((line) => line.slice(5).replace(/^ /, ""))
    .join("\n");
}

function printable(text) {
  return text.replace(UNSAFE_TEXT, " ").trim().slice(0, REFUSAL_LIMIT);
}

function refusal(response, body) {
  const status = response.statusCode;
  const plain = (response.headers["content-type"] ?? "").startsWith("text/plain");
  const marked = response.headers[PROXY_REFUSAL_HEADER] !== undefined;
  const text = marked && plain && status >= 400 ? printable(body) : "";
  if (text.length > 0) {
    return text;
  }
  if (marked) {
    return `The AoE MCP endpoint answered HTTP ${status} without a JSON-RPC reply.`;
  }
  return `The MCP server answered HTTP ${status}.`;
}

function idle() {
  return pending === 0 && queue.length === 0 && recovering === 0;
}

function replay(message) {
  return new Promise((settle) => {
    let timer;
    const resolve = (value) => {
      clearTimeout(timer);
      settle(value);
    };
    const body = JSON.stringify(message);
    let headers;
    try {
      headers = headersFor(message, body);
    } catch {
      resolve(undefined);
      return;
    }
    const marker = typeof message.id === "string" ? message.id : undefined;
    const request = post(
      headers,
      {},
      (response) => {
        const assigned = response.headers["mcp-session-id"];
        const result = {
          status: response.statusCode,
          session:
            typeof assigned === "string" && SESSION_ID_SHAPE.test(assigned) ? assigned : undefined,
        };
        const decoder = new StringDecoder("utf8");
        let text = "";
        let bytes = 0;
        response.on("error", () => resolve(undefined));
        response.on("data", (chunk) => {
          bytes += chunk.length;
          if (bytes > MAX_BUFFERED) {
            request.destroy();
            resolve(undefined);
            return;
          }
          text += decoder.write(chunk);
          if (marker !== undefined && text.includes(marker)) {
            resolve(result);
            request.destroy();
          }
        });
        response.on("end", () => resolve(result));
        response.on("close", () => resolve(undefined));
      },
    );
    request.on("error", () => resolve(undefined));
    timer = setTimeout(() => {
      resolve(undefined);
      request.destroy();
    }, REPLAY_TIMEOUT_MS);
    request.end(body);
  });
}

async function reinitialize() {
  if (initializeMessage === undefined) {
    return false;
  }
  const stale = mcpSession;
  const opened = await replay({ ...initializeMessage, id: `aoe-reinit-${randomUUID()}` });
  if (opened === undefined || opened.status < 200 || opened.status >= 300) {
    return false;
  }
  mcpSession = opened.session;
  if (initializedMessage !== undefined) {
    const { id: _ignored, ...notification } = initializedMessage;
    const sent = await replay(notification);
    if (sent === undefined || sent.status < 200 || sent.status >= 300) {
      mcpSession = stale;
      return false;
    }
  }
  return true;
}

function recover(stale) {
  if (recovery !== undefined) {
    return recovery;
  }
  if (mcpSession !== stale) {
    return Promise.resolve(mcpSession !== undefined);
  }
  recovery = reinitialize().finally(() => {
    recovery = undefined;
    for (const { message, line } of heldDuringRecovery.splice(0)) {
      dispatch(message, line);
    }
    pump();
  });
  return recovery;
}

function afterRecovery() {
  pump();
  if (stdinClosed && idle()) {
    exitAfterFlush();
  }
}

function settle() {
  pending -= 1;
  pump();
  if (stdinClosed && idle()) {
    exitAfterFlush();
  }
}

function pump() {
  while (recovery === undefined && queue.length > 0 && active < MAX_IN_FLIGHT) {
    const { message, line } = queue.shift();
    forward(message, line, true);
  }
}

function isControl(message) {
  return !isRequest(message) || message.method === "initialize" || message.method === "ping";
}

function forward(message, body, counted, retried = false, keepsSlot = false) {
  let headers;
  try {
    headers = headersFor(message, body);
  } catch {
    fail(message, -32600, "Invalid protocol version or method.");
    if (keepsSlot) {
      active -= 1;
      afterRecovery();
    }
    return;
  }
  pending += 1;
  if (counted && !keepsSlot) {
    active += 1;
  }
  let settled = false;
  let answered = false;
  let replied = false;
  const finish = () => {
    if (!settled) {
      settled = true;
      if (counted) {
        active -= 1;
      }
      if (isRequest(message)) {
        inFlight.delete(message.id);
      }
      settle();
    }
  };
  const request = post(
    headers,
    { timeout: TIMEOUT_MS },
    (response) => {
      const sent = headers["mcp-session-id"];
      const sessionGone = response.statusCode === 404 && sent !== undefined;
      if (sessionGone && !retried && message.method !== "initialize" && initializeMessage !== undefined) {
        answered = true;
        settled = true;
        response.resume();
        pending -= 1;
        recovering += 1;
        const tracked = { cancelled: false };
        if (isRequest(message)) {
          inFlight.delete(message.id);
          recoveringIds.set(message.id, tracked);
        }
        recover(sent).then((reopened) => {
          if (isRequest(message) && recoveringIds.get(message.id) === tracked) {
            recoveringIds.delete(message.id);
          }
          const release = () => {
            if (counted) {
              active -= 1;
            }
            recovering -= 1;
            afterRecovery();
          };
          if (tracked.cancelled) {
            release();
          } else if (reopened) {
            forward(message, body, counted, true, counted);
            recovering -= 1;
          } else {
            fail(message, -32603, SESSION_LOST, release);
          }
        });
        return;
      }
      if (sessionGone && mcpSession === sent && initializeMessage === undefined) {
        mcpSession = undefined;
      }
      const assigned = response.headers["mcp-session-id"];
      if (
        message.method === "initialize" &&
        typeof assigned === "string" &&
        SESSION_ID_SHAPE.test(assigned)
      ) {
        mcpSession = assigned;
      }
      const stream = (response.headers["content-type"] ?? "").includes("text/event-stream");
      if (oauth && stream) {
        request.setTimeout(STREAM_IDLE_MS);
      }
      const decoder = new StringDecoder("utf8");
      let buffered = "";
      let bufferedBytes = 0;
      let written = 0;
      const emit = (value) => {
        if (!isJsonRpc(value)) {
          return;
        }
        if (message.method === "initialize" && typeof value.result?.protocolVersion === "string") {
          negotiated = value.result.protocolVersion;
        }
        const matching = isRequest(message) && value.id === message.id && value.method === undefined;
        if (matching) {
          replied = true;
        }
        written += 1;
        const accepted = write(value);
        if (matching && stream) {
          process.stdout.write("", finish);
          setTimeout(() => {
            answered = true;
            request.destroy();
          }, STREAM_LINGER_MS).unref();
        }
        if (!accepted && stream) {
          hold(response);
        }
      };
      const drain = (final) => {
        if (!stream) {
          return;
        }
        const events = buffered.split(/\r?\n\r?\n/);
        buffered = final ? "" : events.pop();
        bufferedBytes = Buffer.byteLength(buffered);
        for (const event of events) {
          const data = eventData(event);
          if (data.length > 0) {
            parsed(data).forEach(emit);
          }
        }
      };
      const done = () => {
        if (replied || (!isRequest(message) && written > 0)) {
          process.stdout.write("", finish);
        } else {
          return false;
        }
        return true;
      };
      response.on("data", (chunk) => {
        if (answered) {
          return;
        }
        buffered += decoder.write(chunk);
        bufferedBytes += chunk.length;
        drain(false);
        if (bufferedBytes > MAX_BUFFERED) {
          answered = true;
          request.destroy();
          if (!done()) {
            fail(message, -32603, "The MCP reply exceeds the 4 MiB the AoE forwarder buffers.", finish);
          }
        }
      });
      response.on("error", () => {});
      response.on("close", () => {
        if (answered) {
          return;
        }
        answered = true;
        if (done()) {
          return;
        }
        if (!settled && !request.cancelledByClient) {
          fail(message, -32603, "The AoE MCP endpoint closed the reply early.", finish);
        } else {
          finish();
        }
      });
      response.on("end", () => {
        if (answered) {
          return;
        }
        answered = true;
        buffered += decoder.end();
        if (stream) {
          drain(true);
        } else if (buffered.length > 0) {
          parsed(buffered).forEach(emit);
        }
        if (!done()) {
          const text = written > 0 ? "The AoE MCP endpoint ended the reply without an answer." : sessionGone ? SESSION_LOST : refusal(response, buffered);
          fail(message, -32603, text, finish);
        }
      });
    },
  );
  if (isRequest(message)) {
    inFlight.set(message.id, request);
  }
  request.on("timeout", () => request.destroy(new Error("timeout")));
  request.on("error", (error) => {
    if (answered) {
      return;
    }
    if (replied) {
      answered = true;
      process.stdout.write("", finish);
      return;
    }
    if (!settled && !request.cancelledByClient) {
      const cause = error.message === "timeout" ? "timed out" : `is unreachable (${error.code ?? "error"})`;
      fail(message, -32603, `The AoE MCP socket ${cause}.`, finish);
    } else {
      finish();
    }
  });
  request.end(body);
}

// A cancelled request is abandoned: the endpoint stops the worker call when the connection drops.
function cancel(message) {
  if (message?.method !== "notifications/cancelled") {
    return;
  }
  const id = message.params?.requestId;
  const queued = queue.findIndex((item) => item.message.id === id);
  if (queued !== -1) {
    queue.splice(queued, 1);
    return;
  }
  const waiting = heldDuringRecovery.findIndex((item) => item.message.id === id);
  if (waiting !== -1) {
    heldDuringRecovery.splice(waiting, 1);
    return;
  }
  const recovered = recoveringIds.get(id);
  if (recovered) {
    recovered.cancelled = true;
    return;
  }
  const request = inFlight.get(id);
  if (request) {
    request.cancelledByClient = true;
    request.destroy();
  }
}

function dispatch(message, line) {
  if (isControl(message)) {
    forward(message, line, false);
  } else if (active < MAX_IN_FLIGHT && queue.length === 0) {
    forward(message, line, true);
  } else if (queue.length < MAX_QUEUED) {
    queue.push({ message, line });
  } else {
    fail(message, -32000, "Too many requests in flight; retry later.");
  }
}

const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on("line", (line) => {
  if (line.trim().length === 0) {
    return;
  }
  let message;
  try {
    message = JSON.parse(line);
  } catch {
    write({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
    return;
  }
  // One message per line; MCP has no batches since 2025-06-18.
  if (message === null || typeof message !== "object" || Array.isArray(message)) {
    write({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid Request" } });
    return;
  }
  cancel(message);
  if (message.method === "initialize") {
    initializeMessage = message;
  } else if (message.method === "notifications/initialized") {
    initializedMessage = message;
  }
  if (recovery !== undefined && message.method !== "initialize") {
    if (heldDuringRecovery.length < MAX_QUEUED) {
      heldDuringRecovery.push({ message, line });
    } else {
      fail(message, -32000, "Too many requests in flight; retry later.");
    }
    return;
  }
  dispatch(message, line);
});
input.on("close", () => {
  stdinClosed = true;
  if (idle()) {
    exitAfterFlush();
    return;
  }
  setTimeout(() => process.exit(0), EXIT_GRACE_MS).unref();
});
