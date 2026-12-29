import { uuid } from "expo";
import { useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { Alert, AppState, Linking, Pressable, StyleSheet, Text, View } from "react-native";
import { WebView } from "react-native-webview";
import {
  bridgeScript,
  closeKeyboardScript,
  hideInstallCardScript,
  readMessage,
  renameScript,
  saveScript,
  signInScript,
  unsavedScript,
  writingScript,
} from "./bridge.ts";
import type { KeyboardState } from "./keyboard.ts";
import { linkTarget, windowTarget } from "./links.ts";
import type { Server } from "./servers.ts";
import type { ServerState } from "./sessions.ts";
import { useStyles, type Colors, type Look } from "./theme.ts";
import { loadAgain } from "./unsaved.ts";
import { wayBack } from "./wayBack.ts";

export interface ServerPageHandle {
  /** Loads the page again when it never loaded, because the server was asleep for example. */
  retry: () => void;
  goBack: () => void;
  closeKeyboard: () => void;
  /** Whether loading the page again could lose something. A page that loaded but does not answer counts as yes. */
  unsaved: () => Promise<boolean>;
}

const ANSWER_LIMIT_MS = 1000;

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
  /** May carry a code or a token; `onLoaded` tells when it can go. */
  link: string | undefined;
  onLoaded: (origin: string) => void;
  /** Has this page made anew. */
  onAgain: (origin: string) => void;
  onState: (origin: string, state: ServerState) => void;
  /** Whether the page has its own button for the list of servers. */
  onSwitcher: (origin: string, shown: boolean) => void;
  /** Whether the page shows something else than the dashboard it came from. */
  onAway: (origin: string, away: boolean) => void;
  onLook: (origin: string, look: Look) => void;
  onOpenServers: () => void;
  onSwitch: (origin: string) => void;
  /** Closed for a page that is not in front. */
  keyboard: KeyboardState;
}) {
  const { link, onState, keyboard, inFront } = props;
  const { origin, name } = props.server;
  const styles = useStyles(makeStyles);
  const web = useRef<WebView<object>>(null);
  // From the system's own source of random numbers, so that no frame can guess it.
  const [key] = useState(() => uuid.v4());
  // Fixed for this mount: a changed source would load the page again.
  const [source] = useState({ uri: link ? origin + new URL(link).pathname : origin });

  const loaded = useRef(false);
  const failed = useRef(false);
  // A proxy or tunnel answers for a server that is off, which the web view does not count as an error.
  const [refused, setRefused] = useState(false);
  const fail = () => {
    failed.current = true;
    loaded.current = false;
    onState(origin, { kind: "unreachable" });
    props.onSwitcher(origin, false);
    watch.fails();
  };
  const reload = () => {
    onState(origin, { kind: "connecting" });
    if (link) props.onAgain(origin);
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

  useEffect(() => {
    web.current?.injectJavaScript(renameScript(name));
  }, [name]);

  const [watch] = useState(() =>
    wayBack((back, failed) => {
      props.onAway(origin, back);
      if (back && !failed) onState(origin, { kind: "connecting" });
    }),
  );
  useEffect(() => watch.begins(), [watch]);
  const answer = useRef<((unsaved: boolean) => void) | null>(null);
  const unsaved = async () =>
    loaded.current &&
    new Promise<boolean>((resolve) => {
      answer.current = resolve;
      setTimeout(() => resolve(true), ANSWER_LIMIT_MS);
      web.current?.injectJavaScript(unsavedScript);
    });

  useImperativeHandle(props.ref, () => ({
    retry,
    goBack: () => web.current?.goBack(),
    unsaved,
    closeKeyboard: () => web.current?.injectJavaScript(closeKeyboardScript),
  }));

  const follow = (url: string, isTopFrame: boolean) => {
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
          (link ? signInScript(link) : "") + hideInstallCardScript + bridgeScript(key, name)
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
          if (link) props.onLoaded(origin);
        }}
        onMessage={(event) => {
          const message = readMessage(event.nativeEvent.data, key);
          if (!message) return;
          watch.says(message.kind, event.nativeEvent.canGoBack);
          if (message.kind === "sessions") onState(origin, { kind: "ready", waiting: message.waiting });
          else if (message.kind === "open-servers") {
            if (inFront) props.onOpenServers();
          } else if (message.kind === "switcher") props.onSwitcher(origin, message.shown);
          else if (message.kind === "other") return;
          else if (message.kind === "unsaved") answer.current?.(message.unsaved);
          else if (message.kind === "look") props.onLook(origin, message.look);
          // The answer of a proxy is a document too, and starts after `onHttpError`.
          else if (message.kind !== "connecting" || !failed.current) onState(origin, message);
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
        // Only the page in front may record. modules/page-top reads it too, for the dialogs of a page.
        mediaCapturePermissionGrantType={inFront ? "grantIfSameHostElsePrompt" : "deny"}
        // iOS lays its bar over the page without telling it, which hides the dashboard's Send button.
        hideKeyboardAccessoryView
        allowsInlineMediaPlayback
        bounces={false}
        contentInsetAdjustmentBehavior="never"
        webviewDebuggingEnabled={__DEV__}
      />
      {refused && cannotReach}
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
