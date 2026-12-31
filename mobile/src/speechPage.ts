import type { LendRequest, SpeechReply } from "./speech.ts";

/**
 * The part of `bridgeScript` that runs in every server's page: `speech` answers the dashboard's own requests through
 * the app where the app has a part in it, and `lend` asks this server for another page. Who may do so is decided in
 * speech.ts, not here.
 */
export const speechScript = `
  var speechAsked = {};
  var load = Math.random().toString(36).slice(2);
  var number = 0;
  // Whether the page was last told that another server does it.
  var lent = false;
  function ask(message, signal) {
    return new Promise(function (resolve, reject) {
      var id = load + "-" + ++number;
      speechAsked[id] = resolve;
      if (signal) signal.addEventListener("abort", function () { delete speechAsked[id]; reject(signal.reason); });
      message.kind = "speech";
      message.id = id;
      post(message);
    });
  }
  function base64(blob) {
    return new Promise(function (resolve, reject) {
      var reader = new FileReader();
      reader.onload = function () { resolve(reader.result.slice(reader.result.indexOf(",") + 1)); };
      reader.onerror = function () { reject(reader.error); };
      reader.readAsDataURL(blob);
    });
  }
  function answerWith(status, body, code) {
    var headers = { "Content-Type": "application/json" };
    if (code) headers["AoE-Error-Code"] = code;
    return new Response(JSON.stringify(body), { status: status, headers: headers });
  }
  function refuse(problem, message) {
    return problem === "changed"
      ? answerWith(409, { message: message }, "speech_changed")
      : answerWith(502, { message: message }, "speech_app");
  }
  // Null for everything that goes to this server as ever.
  function speech(path, method, init) {
    var headers = new Headers((init && init.headers) || {});
    var offer = headers.get("AoE-Speech-Provider") || "";
    if (path === "/api/speech/transcriptions" && offer.indexOf("aoe-app-") === 0) {
      return base64(init.body).then(function (sound) {
        return ask({ ask: "text", offer: offer, sound: sound, hints: headers.get("AoE-Speech-Hints") || "" });
      }).then(function (reply) {
        return reply && typeof reply.text === "string"
          ? answerWith(200, { text: reply.text })
          : refuse(reply ? reply.problem : "changed", reply ? reply.message : "Try again.");
      });
    }
    // Beside the other server's name, "Remove" would remove this server's own setup.
    var named = method === "PUT" && String(init && init.body).indexOf('"aoe-app-') !== -1;
    if (path === "/api/speech" && ((method === "DELETE" && lent) || named)) {
      return Promise.resolve(refuse("own", "This is set in the app: This app, in Settings or in the list of servers."));
    }
    return null;
  }
  // The dashboard's question whether speech is set up. This server's own answer comes first: where it offers no speech,
  // the app does not either.
  function withApp(answer, signal) {
    return answer.then(function (res) {
      if (!res.ok) return res;
      return ask({ ask: "status" }, signal).then(function (reply) {
        lent = !!reply;
        if (!reply) return res;
        return res.json().then(function (own) {
          own.connection = { provider: reply.offer, address: "", model: "Speech", signed_in: true, live_drafts: reply.live };
          own.suggestions = null;
          own.cloud_providers = (own.cloud_providers || []).concat(
            { id: reply.offer, name: reply.name + ", set in this app", keys_at: "" });
          return answerWith(200, own);
        });
      });
    });
  }
  function lend(origin, id, request) {
    function reply(answer) { post({ kind: "speech-answer", id: id, answer: answer }); }
    if (location.origin !== origin) return reply({ problem: "no-answer" });
    Promise.resolve().then(function () {
      // Its own, also where the app has another server do it.
      if (request.ask !== "text") return window.fetch("/api/speech?own");
      var sound = atob(request.sound);
      var bytes = new Uint8Array(sound.length);
      for (var i = 0; i < bytes.length; i++) bytes[i] = sound.charCodeAt(i);
      return window.fetch("/api/speech/transcriptions", {
        method: "POST",
        headers: {
          "Content-Type": "audio/wav",
          "AoE-Speech-Hints": request.hints,
          "AoE-Speech-Provider": request.provider
        },
        body: new Blob([bytes])
      });
    }).then(function (res) {
      return res.json().catch(function () { return null; }).then(function (body) {
        var code = res.headers.get("aoe-error-code") || (body && body.error);
        if (res.ok && body && request.ask === "text") return reply({ text: body.text });
        if (res.ok && body && !body.connection) return reply({ problem: "not-set-up" });
        if (res.ok && body) {
          var c = body.connection;
          return reply({ own: { provider: c.provider, address: c.address } });
        }
        var known = {
          speech_not_configured: "not-set-up", speech_changed: "changed",
          speech_busy: "busy", speech_unreachable: "speech-off"
        };
        var by = { 401: "signed-out", 403: "refused", 404: "old", 413: "too-long", 504: "no-answer" };
        // Without the Daemon's own name for it, a proxy said that the Daemon is away.
        reply({ problem: known[code] || by[res.status] || (!code && res.status >= 502 ? "no-answer" : "failed") });
      });
    }).catch(function () { reply({ problem: "no-answer" }); });
  }
  window.aoeAppSpeech = {
    lend: lend,
    answer: function (id, reply) {
      var done = speechAsked[id];
      delete speechAsked[id];
      if (done) done(reply);
    }
  };
`;

/** Gives a page the answer to its own request. One that has loaded again since does not know the id. */
export const speechAnswerScript = (origin: string, id: string, reply: SpeechReply) =>
  `location.origin === ${JSON.stringify(origin)} && window.aoeAppSpeech && window.aoeAppSpeech.answer(${JSON.stringify(id)}, ${JSON.stringify(reply)}); true;`;

export const lendScript = (origin: string, id: string, request: LendRequest) =>
  `window.aoeAppSpeech && window.aoeAppSpeech.lend(${JSON.stringify(origin)}, ${JSON.stringify(id)}, ${JSON.stringify(request)}); true;`;
