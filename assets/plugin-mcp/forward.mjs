// Bridges a stdio MCP client to one AoE MCP endpoint over the daemon's unix socket.
// Usage: node forward.mjs <socket> <plugin id> <server>
//        node forward.mjs <socket> --oauth <key id>
//        node forward.mjs --direct     (AOE_MCP_DIRECT_URL, AOE_MCP_DIRECT_NAME_<n>, AOE_MCP_DIRECT_VALUE_<n>)
// Env: AOE_PLUGIN_MCP_TOKEN (the derived credential), AOE_PLUGIN_MCP_SESSION (the session id),
// AOE_PLUGIN_MCP_HEADERS (optional JSON object of the server's own X- headers).
// Stdout carries only JSON-RPC lines; the credential is never printed.
import http from "node:http";
import https from "node:https";
import { randomUUID } from "node:crypto";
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
    .filter(([name]) => direct && name.startsWith("AOE_MCP_DIRECT_NAME_"))
    .map(([name, header]) => [header.slice(0, -1), process.env[name.replace("NAME", "VALUE")] ?? ""]),
);
const endpoint = oauth ? `/mcp/oauth/${second}` : `/mcp/plugins/${first}/${second}`;
// The socket router accepts only this Host.
const HOST = "aoe-plugin-mcp.invalid";

// Where direct mode posts; a same-origin 308 moves it for good.
let target = direct;
// Where one request goes next, if at all; `hops` counts its redirects.
function redirected(response, sentTo, hops) {
  if (!direct || hops >= MAX_REDIRECTS || ![307, 308].includes(response.statusCode)) {
    return undefined;
  }
  let next;
  try {
    next = new URL(response.headers.location ?? "", sentTo);
  } catch {
    return undefined;
  }
  if (next.origin !== direct.origin || next.href === sentTo.href) {
    return undefined;
  }
  // After a temporary hop, a permanent one only speaks for that hop.
  if (response.statusCode === 308 && sentTo === target) {
    target = next;
  }
  return next;
}

const transport = () => (direct.protocol === "https:" ? https : http);

function post(url, headers, options, onResponse) {
  if (direct) {
    return transport().request(url, { ...options, method: "POST", headers }, onResponse);
  }
  return http.request({ ...options, socketPath, path: endpoint, method: "POST", headers }, onResponse);
}
// Idle limit for one forwarded call, above the daemon's 600 s ceiling; any received bytes reset it.
const TIMEOUT_MS = 610_000;
const MAX_REDIRECTS = 5;
// Bound on replaying initialize and notifications/initialized after the upstream lost the session.
const REPLAY_TIMEOUT_MS = 10_000;
const STREAM_IDLE_MS = 1_800_000;
const EXIT_GRACE_MS = 2_000;
const END_SESSION_MS = 1_000;
const RECONNECT_MS = 1_000;
const MAX_RECONNECT_MS = 30_000;
const STREAM_OPEN_MS = 10_000;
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
// A direct server may refuse requests that overtake `notifications/initialized`.
let opening = false;
let initializeMessage;
let initializedMessage;

process.stdout.on("error", () => process.exit(0));

// A schema may hold numbers JavaScript would rewrite, so they cross the parse as marked strings.
const TOKEN = /"[^"\\]*(?:\\.[^"\\]*)*"|-?\d[\d.eE+-]*/g;
const MARK = `aoe-number-${randomUUID()}-`;
// Only a valid JSON number, so a malformed one still fails to parse.
const NUMBER = /^-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?$/;
const HELD = new RegExp(`"${MARK}(-?\\d[\\d.eE+-]*)"`, "g");

function exact(text) {
  return JSON.parse(
    text.replace(TOKEN, (token) =>
      NUMBER.test(token) && String(Number(token)) !== token ? `"${MARK}${token}"` : token,
    ),
  );
}

const serialize = (message) => JSON.stringify(message).replace(HELD, "$1");

// One key for every spelling of a number, so `1` finds `1.0`; a string id never equals it.
function idKey(id) {
  const marked = typeof id === "string" && id.startsWith(MARK);
  if (!marked && typeof id !== "number") {
    return typeof id === "string" ? `s${id}` : id;
  }
  const token = marked ? id.slice(MARK.length) : String(id);
  const [, sign, whole, fraction = "", exponent = "0"] = /^(-?)(\d+)(?:\.(\d+))?(?:[eE]([+-]?\d+))?$/.exec(token) ?? [];
  const digits = `${whole}${fraction}`.replace(/^0+/, "");
  let end = digits.length;
  while (digits[end - 1] === "0") {
    end -= 1;
  }
  if (end === 0) {
    return "n0";
  }
  const scale = BigInt(exponent) - BigInt(fraction.length) + BigInt(digits.length - end);
  return `n${sign}${digits.slice(0, end)}e${scale}`;
}

function write(message, flushed) {
  const line = serialize(message);
  return process.stdout.write(`${line}\n`, flushed);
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
  endSession(() => process.stdout.write("", () => process.exit(0)));
}

let ending = false;

// Tells a direct server its session is over; it may refuse, or take too long to say.
function endSession(done) {
  if (!direct || mcpSession === undefined || ending) {
    if (!ending) {
      done();
    }
    return;
  }
  ending = true;
  setTimeout(done, END_SESSION_MS);
  const headers = { ...directHeaders, "mcp-session-id": mcpSession };
  if (negotiated !== undefined) {
    headers["mcp-protocol-version"] = negotiated;
  }
  const send = (url, hops) => {
    const request = transport().request(url, { method: "DELETE", headers }, (response) => {
      response.resume();
      const next = redirected(response, url, hops);
      if (next) {
        send(next, hops + 1);
      } else {
        response.on("end", done);
      }
    });
    request.on("error", done);
    request.end();
  };
  send(target, 0);
}

let listener;

// Before 2026-07-28 a server pushes notifications on a GET stream of its own, if it has one.
function listen(url = target, hops = 0, lastEvent = undefined, backoff = RECONNECT_MS) {
  if (!direct || (negotiated !== undefined && negotiated >= STANDARD_HEADERS)) {
    return;
  }
  listener?.destroy();
  const session = mcpSession;
  const headers = { ...directHeaders, accept: "text/event-stream" };
  if (session !== undefined) {
    headers["mcp-session-id"] = session;
  }
  if (negotiated !== undefined && VERSION_SHAPE.test(negotiated)) {
    headers["mcp-protocol-version"] = negotiated;
  }
  if (lastEvent !== undefined && SESSION_ID_SHAPE.test(lastEvent)) {
    headers["last-event-id"] = lastEvent;
  }
  const again = (delay, nextBackoff) => {
    setTimeout(() => {
      if (listener === request && mcpSession === session && !ending) {
        listen(target, 0, lastEvent, nextBackoff);
      }
    }, delay).unref();
  };
  const retryFailed = () => again(backoff, Math.min(backoff * 2, MAX_RECONNECT_MS));
  const request = transport().request(url, { method: "GET", headers }, (response) => {
    const next = redirected(response, url, hops);
    if (next) {
      request.destroy();
      listen(next, hops + 1, lastEvent, backoff);
      return;
    }
    const stream = (response.headers["content-type"] ?? "").includes("text/event-stream");
    if (response.statusCode !== 200 || !stream) {
      response.resume();
      if (response.statusCode >= 500 || response.statusCode === 429) {
        retryFailed();
      }
      return;
    }
    const decoder = new StringDecoder("utf8");
    const normalize = newlines();
    let buffered = "";
    let retry = RECONNECT_MS;
    response.on("data", (chunk) => {
      const events = (buffered + normalize(decoder.write(chunk))).split("\n\n");
      buffered = events.pop();
      for (const event of events) {
        lastEvent = /^id: ?(.*)$/m.exec(event)?.[1] ?? lastEvent;
        retry = Math.max(RECONNECT_MS, Number(/^retry: ?(\d+)$/m.exec(event)?.[1] ?? retry));
        // Replies belong to the POST that asked, so only the server's own messages pass.
        for (const value of parsed(eventData(event))) {
          if (isJsonRpc(value) && typeof value.method === "string" && !write(value)) {
            hold(response);
          }
        }
      }
      if (Buffer.byteLength(buffered) > MAX_BUFFERED) {
        request.destroy();
      }
    });
    response.on("error", () => {});
    response.on("close", () => again(retry));
  });
  listener = request;
  // A server that never sends headers would otherwise hold the stream for good.
  const unanswered = setTimeout(() => request.destroy(new Error("no response")), STREAM_OPEN_MS).unref();
  request.on("response", () => clearTimeout(unanswered));
  request.on("close", () => clearTimeout(unanswered));
  request.on("error", retryFailed);
  request.end();
}

// Ends lines as SSE does, with CRLF, LF or a lone CR, however the chunks split them.
function newlines() {
  let afterCr = false;
  return (text) => {
    const rest = afterCr && text.startsWith("\n") ? text.slice(1) : text;
    if (text.length > 0) {
      afterCr = text.endsWith("\r");
    }
    return rest.replace(/\r\n?/g, "\n");
  };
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
    const value = exact(text);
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

// `deadline` bounds one replay across its redirects.
function replay(message, url = target, hops = 0, deadline = Date.now() + REPLAY_TIMEOUT_MS) {
  return new Promise((settle) => {
    let timer;
    const resolve = (value) => {
      clearTimeout(timer);
      settle(value);
    };
    const body = serialize(message);
    let headers;
    try {
      headers = headersFor(message, body);
    } catch {
      resolve(undefined);
      return;
    }
    const marker = typeof message.id === "string" ? message.id : undefined;
    const request = post(
      url,
      headers,
      {},
      (response) => {
        const next = redirected(response, url, hops);
        if (next) {
          response.resume();
          resolve(replay(message, next, hops + 1, deadline));
          request.destroy();
          return;
        }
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
    }, Math.max(0, deadline - Date.now()));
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
    listen();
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
    releaseHeld();
    pump();
  });
  return recovery;
}

function releaseHeld() {
  for (const { message, line } of heldDuringRecovery.splice(0)) {
    dispatch(message, line);
  }
}

function opened(message) {
  if (opening && message.method === "notifications/initialized") {
    opening = false;
    if (recovery === undefined) {
      releaseHeld();
    }
  }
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

function forward(message, body, counted, retried = false, keepsSlot = false, hops = 0, url = target) {
  let headers;
  try {
    headers = headersFor(message, body);
  } catch {
    fail(message, -32600, "Invalid protocol version or method.");
    opened(message);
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
        inFlight.delete(idKey(message.id));
      }
      opened(message);
      settle();
    }
  };
  const request = post(
    url,
    headers,
    { timeout: TIMEOUT_MS },
    (response) => {
      const next = redirected(response, url, hops);
      if (next) {
        answered = true;
        settled = true;
        response.resume();
        request.destroy();
        pending -= 1;
        forward(message, body, counted, retried, counted, hops + 1, next);
        return;
      }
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
          inFlight.delete(idKey(message.id));
          recoveringIds.set(idKey(message.id), tracked);
        }
        recover(sent).then((reopened) => {
          if (isRequest(message) && recoveringIds.get(idKey(message.id)) === tracked) {
            recoveringIds.delete(idKey(message.id));
          }
          const release = () => {
            opened(message);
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
      if (message.method === "notifications/initialized" && response.statusCode < 300) {
        listen();
      }
      const stream = (response.headers["content-type"] ?? "").includes("text/event-stream");
      if (oauth && stream) {
        request.setTimeout(STREAM_IDLE_MS);
      }
      const decoder = new StringDecoder("utf8");
      const normalize = newlines();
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
        const matching = isRequest(message) && idKey(value.id) === idKey(message.id) && value.method === undefined;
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
        const events = buffered.split("\n\n");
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
        const text = decoder.write(chunk);
        buffered += stream ? normalize(text) : text;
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
        } else if (buffered.length > 0 && !(direct && response.statusCode === 401)) {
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
    inFlight.set(idKey(message.id), request);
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
  const id = idKey(message.params?.requestId);
  const queued = queue.findIndex((item) => idKey(item.message.id) === id);
  if (queued !== -1) {
    queue.splice(queued, 1);
    return;
  }
  const waiting = heldDuringRecovery.findIndex((item) => idKey(item.message.id) === id);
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
  if (direct && message.method === "notifications/initialized") {
    opening = true;
  }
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

// One message per `\n`. Unlike readline, which also ends a line at U+2028 and U+2029, both
// legal inside a JSON string.
function lines(stream, onLine, onClose) {
  let partial = [];
  stream.setEncoding("utf8");
  stream.on("data", (chunk) => {
    const parts = chunk.split("\n");
    partial.push(parts[0]);
    if (parts.length > 1) {
      parts[0] = partial.join("");
      partial = [parts.pop()];
      parts.forEach(onLine);
    }
  });
  stream.on("end", () => {
    const rest = partial.join("");
    if (rest) {
      onLine(rest);
    }
    onClose();
  });
}

function fromAgent(line) {
  if (line.trim().length === 0) {
    return;
  }
  let message;
  try {
    message = exact(line);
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
  if ((recovery !== undefined || opening) && message.method !== "initialize") {
    if (heldDuringRecovery.length < MAX_QUEUED) {
      heldDuringRecovery.push({ message, line });
    } else {
      fail(message, -32000, "Too many requests in flight; retry later.");
    }
    return;
  }
  dispatch(message, line);
}

lines(process.stdin, fromAgent, () => {
  stdinClosed = true;
  if (idle()) {
    exitAfterFlush();
    return;
  }
  setTimeout(() => endSession(() => process.exit(0)), EXIT_GRACE_MS).unref();
});
