import { isBuiltin, type PageTheme } from "./sharedTheme.ts";

const HINT = "This app shows its own theme here. What you pick is for browsers and the terminal app.";

/** For the dashboard's Theme page, which goes on showing and changing the server's own. */
const HINT_STYLE = `[data-settings-field="theme.name"]::before {
  content: "${HINT}"; display: block; margin: 12px 0; font-size: 14px; line-height: 1.4; }`;

/** For another server's page: the colors, and in place of the name the built-in theme to take missing colors from. */
const forPage = (theme: PageTheme | null) =>
  JSON.stringify(
    theme && { ...theme, name: isBuiltin(theme) ? theme.name : theme.appearance === "light" ? "light" : "zinc" },
  );

/**
 * The part of `bridgeScript` that puts the app's colors over a page. The dashboard paints from a copy in the page's
 * storage before it loads anything (web/public/theme-bootstrap.js), then asks its server. The app changes the colors in
 * both. The name stays the server's own, since the dashboard's settings save the name they are painted with.
 */
export const themeScript = (theme: PageTheme | null) => `
  var COPY = "aoe-resolved-theme";
  var OWN = "aoe-app-own-theme";
  var appTheme = null;
  var hint = document.createElement("style");
  function setTheme(theme) {
    if (JSON.stringify(theme) === JSON.stringify(appTheme)) return false;
    appTheme = theme;
    hint.textContent = theme ? ${JSON.stringify(HINT_STYLE)} : "";
    return true;
  }
  function colors(of, part) { return (of && of[part] && of[part].cssVars) || {}; }
  // Only the names this server sends: the dashboard never clears one, so any other would stay.
  function cover(own, more) {
    function part(name) {
      var ours = colors(appTheme, name);
      var vars = {};
      Object.keys(own ? colors(own, name) : ours).forEach(function (key) {
        var color = ours[key] || colors(more, name)[key];
        if (color) vars[key] = color;
      });
      return { cssVars: vars };
    }
    return Object.assign({ name: "", source: "custom" }, own, {
      appearance: appTheme.appearance, syntax: appTheme.syntax, web: part("web"), terminal: part("terminal")
    });
  }
  // The server's own copy waits under another name, so that going back shows no wrong color either.
  function fillCopy() {
    try {
      var own = localStorage.getItem(OWN);
      if (appTheme) {
        if (own === null) localStorage.setItem(OWN, own = localStorage.getItem(COPY) || "");
        localStorage.setItem(COPY, JSON.stringify(cover(JSON.parse(own || "null"))));
      } else if (own !== null) {
        if (own) localStorage.setItem(COPY, own); else localStorage.removeItem(COPY);
        localStorage.removeItem(OWN);
      }
    } catch (e) {}
  }
  setTheme(${forPage(theme)});
  fillCopy();
  document.addEventListener("DOMContentLoaded", function () { document.head.append(hint); });
  // An older dashboard paints the theme that was picked on its own page, by its name.
  window.addEventListener("aoe:theme-picker-changed", function (event) {
    if (!appTheme || !event.detail || !event.detail.name) return;
    event.stopImmediatePropagation();
    window.dispatchEvent(new Event("aoe:theme-picker-changed"));
  });
  function read(path) {
    return window.fetch(path).then(function (res) { return res.ok ? res.json() : null; }).catch(function () { return null; });
  }
  // A newer server may send more colors than the theme has. Its own theme of that name, or of that side, has them.
  function missing(own) {
    var lacks = ["web", "terminal"].some(function (part) {
      return Object.keys(colors(own, part)).some(function (key) { return !colors(appTheme, part)[key]; });
    });
    if (!lacks) return Promise.resolve(null);
    var side = appTheme.appearance;
    return read("/api/themes/" + encodeURIComponent(appTheme.name)).then(function (more) {
      return more && more.source === "builtin" && more.appearance === side ? more : null;
    });
  }
  var ownAsked = 0;
  var ownKept = 0;
  function coverAnswer(answer) {
    var turn = ++ownAsked;
    return answer.then(function (res) {
      if (!res.ok) return res;
      return res.clone().json().then(function (own) {
        return appTheme && missing(own).then(function (more) {
          if (!appTheme) return res;
          // Answers can come in another order than they were asked for.
          if (turn > ownKept) {
            ownKept = turn;
            try { localStorage.setItem(OWN, JSON.stringify(own)); } catch (e) {}
          }
          ["web", "terminal"].forEach(function (part) {
            Object.keys(colors(appTheme, part)).forEach(function (key) {
              if (!colors(own, part)[key]) document.documentElement.style.removeProperty(key);
            });
          });
          return new Response(JSON.stringify(cover(own, more)), { headers: { "Content-Type": "application/json" } });
        });
      }).then(function (covered) { return covered || res; }, function () { return res; });
    });
  }
  window.aoeAppTheme = {
    set: function (theme) {
      if (!setTheme(theme)) return;
      fillCopy();
      try {
        // As if another window had picked it, which paints at once. Then the page asks again.
        var copy = localStorage.getItem(COPY);
        if (copy) window.dispatchEvent(new StorageEvent("storage", { key: COPY, newValue: copy }));
      } catch (e) {}
      window.dispatchEvent(new Event("aoe:theme-picker-changed"));
    },
    list: function (id) {
      read("/api/themes").then(function (list) {
        var names = (list || []).filter(function (item) { return !/^[.]+$/.test(item.name || item); });
        return Promise.all(names.slice(0, 60).map(function (item) {
          var name = item.name || String(item);
          return read("/api/themes/" + encodeURIComponent(name)).then(function (theme) {
            return { label: item.label || name, theme: theme };
          });
        }));
      }).catch(function () { return []; }).then(function (themes) { post({ kind: "themes", id: id, themes: themes }); });
    }
  };
`;

export const setThemeScript = (theme: PageTheme | null) =>
  `window.aoeAppTheme && window.aoeAppTheme.set(${forPage(theme)}); true;`;

export const listThemesScript = (id: number) => `window.aoeAppTheme && window.aoeAppTheme.list(${id}); true;`;
