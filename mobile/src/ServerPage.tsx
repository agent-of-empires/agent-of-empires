import { uuid } from "expo";
import { useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { AppState, Linking, Pressable, StyleSheet, Text, View } from "react-native";
import { WebView } from "react-native-webview";
import {
  bridgeScript,
  closeKeyboardScript,
  hideInstallCardScript,
  leaveScript,
  readMessage,
  renameScript,
  saveScript,
  signInScript,
  writingScript,
} from "./bridge.ts";
import type { KeyboardState } from "./keyboard.ts";
import { linkTarget, windowTarget } from "./links.ts";
import type { Server } from "./servers.ts";
import type { ServerState } from "./sessions.ts";
import { useStyles, type Colors, type Look } from "./theme.ts";

export interface ServerPageHandle {
  /** Loads the page again when it never loaded, because the server was asleep for example. */
  retry: () => void;
  closeKeyboard: () => void;
  /** Has the page store its drafts. Null when it does not answer, because it never loaded for example. */
  leave: () => Promise<Leaving | null>;
}

export interface Leaving {
  /** Something is written that the dashboard keeps only while the page is open. */
  unsaved: boolean;
  path: string;
}

const LEAVE_LIMIT_MS = 1000;

/** One server's own dashboard. It signs in by itself; its sign-in never leaves this page. */
export function ServerPage(props: {
  ref: Ref<ServerPageHandle>;
  server: Server;
  servers: readonly Server[];
  inFront: boolean;
  /** May carry a code or a token; `onLoaded` tells when it can go. */
  link: string | undefined;
  onLoaded: (origin: string) => void;
  onState: (origin: string, state: ServerState) => void;
  /** Whether the page has its own button for the list of servers. */
  onSwitcher: (origin: string, shown: boolean) => void;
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

  const failed = useRef(false);
  const retry = () => {
    if (!failed.current) return;
    failed.current = false;
    onState(origin, { kind: "connecting" });
    web.current?.reload();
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

  const left = useRef<((leaving: Leaving | null) => void) | null>(null);
  const leave = () =>
    new Promise<Leaving | null>((resolve) => {
      left.current = resolve;
      setTimeout(() => resolve(null), LEAVE_LIMIT_MS);
      web.current?.injectJavaScript(leaveScript);
    });

  useImperativeHandle(props.ref, () => ({
    retry,
    leave,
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

  return (
    <WebView<object>
      ref={web}
      source={source}
      style={styles.page}
      originWhitelist={["*"]}
      injectedJavaScriptBeforeContentLoaded={
        (link ? signInScript(link) : "") + hideInstallCardScript + bridgeScript(key, name)
      }
      onLoad={() => link && props.onLoaded(origin)}
      onMessage={(event) => {
        const message = readMessage(event.nativeEvent.data, key);
        if (!message) return;
        if (message.kind === "sessions") onState(origin, { kind: "ready", waiting: message.waiting });
        else if (message.kind === "open-servers") {
          if (inFront) props.onOpenServers();
        } else if (message.kind === "switcher") props.onSwitcher(origin, message.shown);
        else if (message.kind === "leave") left.current?.(message);
        else if (message.kind === "look") props.onLook(origin, message.look);
        else onState(origin, message);
      }}
      onError={() => {
        failed.current = true;
        onState(origin, { kind: "unreachable" });
        props.onSwitcher(origin, false);
      }}
      renderError={() => (
        <View style={styles.failed}>
          <Text style={styles.failedTitle}>{`Can't reach ${name}`}</Text>
          <Text style={styles.failedText}>
            Check that the computer is on, that aoe serve runs there, and that this phone can connect to it.
          </Text>
          <Pressable accessibilityRole="button" style={styles.again} onPress={retry}>
            <Text style={styles.againText}>Try again</Text>
          </Pressable>
        </View>
      )}
      onShouldStartLoadWithRequest={(request) => follow(request.url, request.isTopFrame ?? true)}
      onOpenWindow={(event) => {
        const url = event.nativeEvent.targetUrl;
        const target = windowTarget(url, origin, props.servers, inFront);
        if (target === "page") web.current?.injectJavaScript(`location.assign(${JSON.stringify(url)}); true;`);
        else if (target === "save") web.current?.injectJavaScript(saveScript(url));
        else leaveTo(target, url);
      }}
      // The dashboard opens a file only once it has it, which iOS does not count as part of the tap.
      javaScriptCanOpenWindowsAutomatically
      onContentProcessDidTerminate={() => web.current?.reload()}
      onRenderProcessGone={() => web.current?.reload()}
      // The dashboard looks for it (web/src/lib/phoneApp.ts).
      applicationNameForUserAgent="AoEApp/1"
      // Only the page in front may record. modules/page-top reads it too, for the dialogs of a page.
      mediaCapturePermissionGrantType={inFront ? "grantIfSameHostElsePrompt" : "deny"}
      // iOS lays its bar over the page without telling it, which hides the dashboard's Send button.
      hideKeyboardAccessoryView
      allowsInlineMediaPlayback
      bounces={false}
      overScrollMode="never"
      contentInsetAdjustmentBehavior="never"
      webviewDebuggingEnabled={__DEV__}
    />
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
