import { uuid } from "expo";
import { use, useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { Alert, AppState, Linking, Pressable, StyleSheet, Text, View } from "react-native";
import { WebView } from "react-native-webview";
import {
  answerScript,
  bridgeScript,
  closeKeyboardScript,
  lookAgainScript,
  frontScript,
  goScript,
  hideInstallCardScript,
  openScript,
  readMessage,
  renameScript,
  saveScript,
  signOffScript,
  signInScript,
  unsavedScript,
  writingScript,
} from "./bridge.ts";
import type { KeyboardState } from "./keyboard.ts";
import { leadsTo, linkTarget, windowTarget } from "./links.ts";
import { onMac } from "./mac.ts";
import { macScript } from "./macPage.ts";
import type { Shell } from "./opening.ts";
import { push } from "./push.ts";
import { answerPush, pageCount, type PushCall } from "./pushCalls.ts";
import type { Server } from "./servers.ts";
import type { LendRequest, SpeechReply, SpeechRequest } from "./speech.ts";
import { SizeContext } from "./Sized";
import { speechAnswerScript, lendScript } from "./speechPage.ts";
import type { ServerState } from "./sessions.ts";
import { readThemes, type AppTheme, type PageTheme } from "./sharedTheme.ts";
import { useStyles, type Colors, type Look } from "./theme.ts";
import { listThemesScript, setThemeScript } from "./themePage.ts";
import { loadAgain, Questions } from "./unsaved.ts";
import { wayBack } from "./wayBack.ts";

export interface ServerPageHandle {
  /** Loads the page again when it never loaded, because the server was asleep for example. */
  retry: () => void;
  goBack: () => void;
  closeKeyboard: () => void;
  lookAgain: () => void;
  /** Whether loading the page again could lose something. A page that loaded but does not answer counts as yes. */
  unsaved: () => Promise<boolean>;
  /** Asks the page to go to an address itself. "ended": there is no page that could. */
  go: (link: string) => Promise<Went>;
  /** Has the page ask its server for another one (speech.ts). */
  lend: (id: string, request: LendRequest) => void;
  /** The themes its server has. None when the page does not answer. */
  listThemes: () => Promise<AppTheme[]>;
  open: (link: string) => void;
  /** Tells the server to send this phone nothing more, and says whether that worked. */
  signOff: (endpoint: string) => Promise<boolean>;
}

type Went = "went" | "unsaved" | "free" | "ended";

const ANSWER_LIMIT_MS = 5000;
const SIGN_OFF_LIMIT_MS = 3000;
const THEMES_LIMIT_MS = 8000;

/** For `loadAgain`. */
export const askToLoad = (title: string, how: string, button: string) => (load: () => void) =>
  Alert.alert(title, `Something there may not be saved yet. ${how} loads its page again, and that is lost.`, [
    { text: "Cancel", style: "cancel" },
    { text: button, style: "destructive", onPress: load },
  ]);

export function Failed(props: { title: string; text: string; button?: string; onPress: () => void }) {
  const styles = useStyles(makeStyles);
  return (
    <View style={styles.failed}>
      <Text style={styles.failedTitle}>{props.title}</Text>
      <Text style={styles.failedText}>{props.text}</Text>
      <Pressable accessibilityRole="button" style={styles.again} onPress={props.onPress}>
        <Text style={styles.againText}>{props.button ?? "Try again"}</Text>
      </Pressable>
    </View>
  );
}

/** One server's own dashboard. It signs in by itself; its sign-in never leaves this page. */
export function ServerPage(props: {
  ref: Ref<ServerPageHandle>;
  server: Server;
  servers: readonly Server[];
  inFront: boolean;
  /** Whether the app itself is in front: on a Mac its window can be open behind another one. */
  active: boolean;
  /** May carry a code or a token; `onLoaded` tells when it can go. */
  link: string | undefined;
  onLoaded: (origin: string) => void;
  /** Has this page made anew. */
  onAgain: (origin: string) => void;
  /** The page loads, for the first time or again. */
  onStart: (origin: string) => void;
  onState: (origin: string, state: ServerState) => void;
  onShell: (origin: string, shell: Shell) => void;
  /** Whether the page shows something else than the dashboard it came from. */
  onAway: (origin: string, away: boolean) => void;
  /** The app's theme over the page, or null for the server's own. */
  theme: PageTheme | null;
  /** What the server's own theme looks like. */
  onLook: (origin: string, look: Look) => void;
  onOpenServers: () => void;
  onOpenSettings: () => void;
  /** The page has a row for the settings of the app. */
  onSettings: (origin: string, has: boolean) => void;
  onSwitch: (origin: string) => void;
  onSpeech: (origin: string, request: SpeechRequest) => Promise<SpeechReply>;
  onSpeechAnswer: (origin: string, id: unknown, answer: unknown) => void;
  /** Closed for a page that is not in front. */
  keyboard: KeyboardState;
}) {
  const { link, onState, keyboard, theme, inFront } = props;
  const { origin, name } = props.server;
  const styles = useStyles(makeStyles);
  const sizes = use(SizeContext);
  const web = useRef<WebView<object>>(null);
  // From the system's own source of random numbers, so that no frame can guess it.
  const [key] = useState(() => uuid.v4());
  // Fixed for this mount: a changed source would load the page again.
  const [source] = useState({ uri: link ? origin + new URL(link).pathname : origin });

  const loaded = useRef(false);
  const failed = useRef(false);
  const [questions] = useState(() => new Questions<Went>());
  // A proxy or tunnel answers for a server that is off, which the web view does not count as an error.
  const [refused, setRefused] = useState(false);
  /** Nothing of the page is there yet. */
  const arriving = useRef(true);
  const [ledTo, setLedTo] = useState<string | null>(null);
  const fail = () => {
    failed.current = true;
    loaded.current = false;
    questions.end("ended");
    onState(origin, { kind: "unreachable" });
    props.onShell(origin, "other");
    watch.fails();
  };
  const reload = () => {
    // iOS may have ended the page in the background: nothing of it is left to lose.
    loaded.current = false;
    questions.end("ended");
    onState(origin, { kind: "connecting" });
    props.onShell(origin, "loading");
    arriving.current = true;
    // A page that never came has nothing to load again.
    if (link || ledTo) props.onAgain(origin);
    else web.current?.reload();
  };
  const retry = () => {
    if (!failed.current && !refused) return;
    failed.current = false;
    setRefused(false);
    reload();
  };
  useEffect(() => {
    const active = AppState.addEventListener("change", (state) => state === "active" && retry());
    return () => active.remove();
  });

  useEffect(() => {
    web.current?.injectJavaScript(writingScript(keyboard));
  }, [keyboard]);

  const lookedAt = inFront && props.active;
  useEffect(() => {
    web.current?.injectJavaScript(frontScript(lookedAt));
  }, [lookedAt]);

  useEffect(() => {
    web.current?.injectJavaScript(renameScript(name));
  }, [name]);

  useEffect(() => {
    web.current?.injectJavaScript(setThemeScript(theme));
  }, [theme]);

  const [watch] = useState(() =>
    wayBack((back, failed) => {
      props.onAway(origin, back);
      if (!back) return;
      if (!failed) onState(origin, { kind: "connecting" });
      props.onShell(origin, "other");
    }),
  );
  useEffect(() => watch.begins(), [watch]);

  const listed = useRef<{ id: number; done: (themes: AppTheme[]) => void } | null>(null);
  const listThemes = () =>
    new Promise<AppTheme[]>((resolve) => {
      const id = (listed.current?.id ?? 0) + 1;
      listed.current = { id, done: resolve };
      setTimeout(() => resolve([]), THEMES_LIMIT_MS);
      web.current?.injectJavaScript(listThemesScript(id));
    });

  const ask = async (script: (id: number) => string): Promise<Went> =>
    loaded.current
      ? questions.ask(ANSWER_LIMIT_MS, "unsaved", (id) => web.current?.injectJavaScript(script(id)))
      : "ended";
  const unsaved = async () => (await ask(unsavedScript)) === "unsaved";

  const signedOff = useRef<((gone: boolean) => void) | null>(null);
  useImperativeHandle(props.ref, () => ({
    retry,
    goBack: () => web.current?.goBack(),
    unsaved,
    go: (link) => ask((id) => goScript(link, id)),
    listThemes,
    lend: (id, request) => web.current?.injectJavaScript(lendScript(origin, id, request)),
    closeKeyboard: () => web.current?.injectJavaScript(closeKeyboardScript),
    lookAgain: () => web.current?.injectJavaScript(lookAgainScript),
    open: (link) => web.current?.injectJavaScript(openScript(link)),
    signOff: (endpoint) =>
      new Promise((resolve) => {
        signedOff.current = resolve;
        setTimeout(() => resolve(false), SIGN_OFF_LIMIT_MS);
        web.current?.injectJavaScript(signOffScript(endpoint));
      }),
  }));

  const answer = (call: PushCall, id: string) => {
    if (!push) return;
    answerPush(push.phone, props.server, call).then(
      (value) => web.current?.injectJavaScript(answerScript(id, { value })),
      (e: unknown) =>
        web.current?.injectJavaScript(answerScript(id, { error: e instanceof Error ? e.message : String(e) })),
    );
  };

  const follow = (url: string, isTopFrame: boolean) => {
    const elsewhere = isTopFrame && arriving.current ? leadsTo(url, origin) : null;
    if (elsewhere) {
      // The web view reports no failure for a page that the app stops.
      setLedTo(elsewhere);
      fail();
      return false;
    }
    const target = linkTarget(url, origin, isTopFrame, props.servers, inFront);
    leaveTo(target, url);
    return target === "page";
  };
  const leaveTo = (target: string, url: string) => {
    if (target === "browser") void Linking.openURL(url).catch(() => {});
    else if (target === "switch") props.onSwitch(new URL(url).origin);
  };

  const cannotReach = (
    <Failed
      title={`Can't reach ${name}`}
      text="Check that the computer is on, that aoe serve runs there, and that this phone can connect to it."
      onPress={retry}
    />
  );

  return (
    <>
      <WebView<object>
        ref={web}
        source={source}
        style={styles.page}
        originWhitelist={["*"]}
        injectedJavaScriptBeforeContentLoaded={
          (link ? signInScript(link) : "") +
          hideInstallCardScript +
          bridgeScript(key, name, theme, push !== null) +
          macScript(onMac, key)
        }
        // The answer of a proxy may try again by itself.
        onLoadStart={() => {
          failed.current = false;
          watch.starts();
        }}
        onLoad={(event) => {
          if (failed.current) return;
          watch.loaded(event.nativeEvent.canGoBack);
          setRefused(false);
          loaded.current = true;
          arriving.current = false;
          setLedTo(null);
          if (link) props.onLoaded(origin);
        }}
        onMessage={(event) => {
          const message = readMessage(event.nativeEvent.data, key);
          if (!message) return;
          watch.says(message.kind, event.nativeEvent.canGoBack);
          if (message.kind === "sessions") {
            // The page before a failed one can live on behind it.
            if (!failed.current) onState(origin, { kind: "ready", waiting: message.waiting });
          } else if (message.kind === "open-servers") {
            if (inFront) props.onOpenServers();
          } else if (message.kind === "open-settings") {
            if (inFront) props.onOpenSettings();
          } else if (message.kind === "settings") {
            props.onSettings(origin, message.has);
          } else if (message.kind === "switcher" || message.kind === "other") props.onShell(origin, message.kind);
          else if (message.kind === "size") {
            if (inFront) sizes?.change(message.by, "page");
          } else if (message.kind === "unsaved") questions.answered(message.id, message.unsaved ? "unsaved" : "free");
          else if (message.kind === "went") questions.answered(message.id, "went");
          else if (message.kind === "look") props.onLook(origin, message.look);
          else if (message.kind === "push") answer(message.call, message.id);
          else if (message.kind === "count") {
            if (push) void pageCount(push.phone, origin, message.badge, message.badgeAt).catch(() => {});
          } else if (message.kind === "signed-off") signedOff.current?.(message.gone);
          else if (message.kind === "themes") {
            const asked = listed.current;
            if (asked && message.id === asked.id) asked.done(readThemes(message.themes, origin));
          } else if (message.kind === "speech-answer") props.onSpeechAnswer(origin, message.id, message.answer);
          else if (message.kind === "speech") {
            const { request } = message;
            void props
              .onSpeech(origin, request)
              .then((reply) => web.current?.injectJavaScript(speechAnswerScript(origin, request.id, reply)));
          } else if (message.kind !== "connecting") onState(origin, message);
          else {
            questions.end("ended");
            arriving.current = false;
            setLedTo(null);
            // One from the cache may have an earlier theme.
            web.current?.injectJavaScript(setThemeScript(theme));
            // The answer of a proxy is a document too, and starts after `onHttpError`.
            if (!failed.current) {
              onState(origin, message);
              props.onShell(origin, "started");
            }
            props.onStart(origin);
            web.current?.injectJavaScript(frontScript(lookedAt));
          }
        }}
        onError={fail}
        onHttpError={(event) => {
          if (event.nativeEvent.statusCode < 500) return;
          setRefused(true);
          fail();
        }}
        renderError={() => cannotReach}
        // The web view's own is white.
        renderLoading={() => <View style={styles.failed} />}
        onShouldStartLoadWithRequest={(request) => follow(request.url, request.isTopFrame ?? true)}
        onOpenWindow={(event) => {
          const url = event.nativeEvent.targetUrl;
          const target = windowTarget(url, origin, props.servers, inFront);
          if (target === "page")
            void loadAgain({ unsaved }, askToLoad(`Open this in ${name}?`, "Opening it", "Open"), () =>
              web.current?.injectJavaScript(`location.assign(${JSON.stringify(url)}); true;`),
            );
          else if (target === "save") web.current?.injectJavaScript(saveScript(url));
          else leaveTo(target, url);
        }}
        // The dashboard opens a file only once it has it, which iOS does not count as part of the tap.
        javaScriptCanOpenWindowsAutomatically
        onContentProcessDidTerminate={reload}
        // The dashboard looks for it (web/src/lib/phoneApp.ts).
        applicationNameForUserAgent="AoEApp/1"
        // Only the page in front may record. modules/page-top reads it for its own question, and for the dialogs of a page.
        mediaCapturePermissionGrantType={inFront ? "prompt" : "deny"}
        // iOS lays its bar over the page without telling it, which hides the dashboard's Send button.
        hideKeyboardAccessoryView
        allowsInlineMediaPlayback
        bounces={false}
        contentInsetAdjustmentBehavior="never"
        webviewDebuggingEnabled={__DEV__}
      />
      {refused && cannotReach}
      {ledTo && (
        <Failed
          title={`${name} can't open here`}
          text={`Its address leads on to ${ledTo}, where the app can't sign in. Open this server in a browser, or give the app an address that goes straight to aoe.`}
          onPress={retry}
        />
      )}
    </>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    page: { flex: 1, backgroundColor: colors.surface },
    failed: {
      ...StyleSheet.absoluteFill,
      alignItems: "center",
      justifyContent: "center",
      gap: 12,
      padding: 24,
      backgroundColor: colors.surface,
    },
    failedTitle: { color: colors.text, fontSize: 20, fontWeight: "600", textAlign: "center" },
    failedText: { maxWidth: 360, color: colors.dim, fontSize: 15, textAlign: "center" },
    again: {
      justifyContent: "center",
      minHeight: 44,
      marginTop: 8,
      paddingHorizontal: 24,
      borderRadius: 8,
      backgroundColor: colors.brand,
    },
    againText: { color: colors.onBrand, fontSize: 16, fontWeight: "600" },
  });
