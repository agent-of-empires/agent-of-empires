import AsyncStorage from "@react-native-async-storage/async-storage";
import { StatusBar } from "expo-status-bar";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Appearance,
  Keyboard,
  KeyboardAvoidingView,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  View,
  useWindowDimensions,
  type KeyboardMetrics,
} from "react-native";
import { SafeAreaProvider, SafeAreaView } from "react-native-safe-area-context";
import { ScanScreen, type Found } from "./src/ScanScreen";
import { askToLoad, Failed, ServerPage, type ServerPageHandle } from "./src/ServerPage";
import { AddServer, Initial, ServerSheet, type Panel } from "./src/ServerSheet";
import { keyboardState, type KeyboardState } from "./src/keyboard.ts";
import { parseServer, serverList, type Server } from "./src/servers.ts";
import type { ServerState } from "./src/sessions.ts";
import { ColorsContext, DEFAULT_LOOK, readStoredLooks, type Colors, type Look } from "./src/theme.ts";
import { loadAgain } from "./src/unsaved.ts";

const SERVERS_KEY = "servers";
const LAST_KEY = "last-server";
const LOOKS_KEY = "looks";

export default function App() {
  return (
    <SafeAreaProvider>
      <Home />
    </SafeAreaProvider>
  );
}

function useKeyboard(): KeyboardState {
  const [keyboard, setKeyboard] = useState<KeyboardMetrics | null>(null);
  const screen = useWindowDimensions();
  useEffect(() => {
    const shown = Keyboard.addListener("keyboardDidShow", (event) => setKeyboard(event.endCoordinates));
    const hidden = Keyboard.addListener("keyboardDidHide", () => setKeyboard(null));
    return () => {
      shown.remove();
      hidden.remove();
    };
  }, []);
  return keyboardState(keyboard, screen);
}

function Home() {
  const keyboard = useKeyboard();
  const [servers, setServers] = useState<Server[] | null>(null);
  const [states, setStates] = useState<Record<string, ServerState>>({});
  const [switchers, setSwitchers] = useState<Record<string, boolean>>({});
  const [away, setAway] = useState<Record<string, boolean>>({});
  // Kept for the next start, or the app would be dark until a light page has loaded.
  const [looks, setLooks] = useState<Record<string, Look>>({});
  const [last, setLast] = useState<string | null>(null);
  const [panel, setPanel] = useState<Panel | null>(null);
  const [scanning, setScanning] = useState(false);
  // Part of a page's key: the dashboard reads a code only while it loads.
  const [scans, setScans] = useState<Record<string, number>>({});
  const pages = useRef<Record<string, ServerPageHandle | null>>({});
  // These may carry a code or a token, so they are never stored, and go once their page has loaded.
  const [links, setLinks] = useState<Record<string, string>>({});

  const [list] = useState(() =>
    serverList(setServers, (json) =>
      AsyncStorage.setItem(SERVERS_KEY, json).catch(() =>
        Alert.alert("Not saved", "The server list could not be saved on this phone."),
      ),
    ),
  );
  const [unread, setUnread] = useState<"failed" | "damaged" | null>(null);
  const read = () => {
    setUnread(null);
    void Promise.all([SERVERS_KEY, LAST_KEY, LOOKS_KEY].map((key) => AsyncStorage.getItem(key))).then(
      ([stored, used, looked]) => {
        if (!list.read(stored ?? null)) return setUnread("damaged");
        setLooks(readStoredLooks(looked ?? null));
        setLast(used ?? null);
      },
      () => setUnread("failed"),
    );
  };
  useEffect(read, []);

  const onState = useCallback(
    (origin: string, state: ServerState) => setStates((all) => ({ ...all, [origin]: state })),
    [],
  );
  const onSwitcher = useCallback(
    (origin: string, shown: boolean) => setSwitchers((all) => ({ ...all, [origin]: shown })),
    [],
  );
  const onAway = useCallback((origin: string, is: boolean) => setAway((all) => ({ ...all, [origin]: is })), []);
  const onLook = useCallback((origin: string, look: Look) => setLooks((all) => ({ ...all, [origin]: look })), []);
  // Neither before the stored ones are read.
  useEffect(() => {
    if (servers) void AsyncStorage.setItem(LOOKS_KEY, JSON.stringify(looks)).catch(() => {});
  }, [looks]);
  useEffect(() => {
    if (!servers) return;
    void (last === null ? AsyncStorage.removeItem(LAST_KEY) : AsyncStorage.setItem(LAST_KEY, last)).catch(() => {});
  }, [last]);

  const dropLink = (origin: string) => setLinks(({ [origin]: _, ...rest }) => rest);

  const show = (origin: string) => {
    setPanel(null);
    setLast(origin);
    pages.current[origin]?.retry();
  };

  const remove = async (server: Server) => {
    const unsaved = (await pages.current[server.origin]?.unsaved()) ? "Something there may not be saved yet. " : "";
    Alert.alert(
      `Remove ${server.name}?`,
      `${unsaved}This phone keeps the sign-in and drafts of its page. To end the sign-in, sign out in its dashboard first.`,
      [
        { text: "Cancel", style: "cancel" },
        {
          text: "Remove",
          style: "destructive",
          onPress: () => {
            list.change((all) => all.filter((s) => s.origin !== server.origin));
            setStates(({ [server.origin]: _, ...rest }) => rest);
            setSwitchers(({ [server.origin]: _, ...rest }) => rest);
            setAway(({ [server.origin]: _, ...rest }) => rest);
            setLooks(({ [server.origin]: _, ...rest }) => rest);
            dropLink(server.origin);
            setLast((used) => (used === server.origin ? null : used));
            if (list.now().length === 0) setPanel(null);
          },
        },
      ],
    );
  };

  const add = (address: string, name: string): string | null => {
    const parsed = parseServer(address, name, list.now());
    if (!parsed.ok) return parsed.error;
    setLinks((all) => ({ ...all, [parsed.server.origin]: parsed.firstUrl }));
    list.change((all) => [...all, parsed.server]);
    show(parsed.server.origin);
    return null;
  };

  const mountAgain = (origin: string) => setScans((all) => ({ ...all, [origin]: (all[origin] ?? 0) + 1 }));

  const acceptScan = async ({ server, known, firstUrl }: Found) => {
    setScanning(false);
    show(server.origin);
    if (states[server.origin]?.kind === "ready") return;
    const signIn = () => {
      setLinks((all) => ({ ...all, [server.origin]: firstUrl }));
      if (!known) list.change((all) => [...all, server]);
      mountAgain(server.origin);
    };
    const ask = askToLoad(`Sign in to ${server.name} again?`, "Signing in with the code", "Sign in");
    await loadAgain(pages.current[server.origin], ask, signIn);
  };

  const scan = () => {
    setPanel(null);
    setScanning(true);
  };

  const openServers = () => {
    Keyboard.dismiss();
    setPanel("list");
  };

  const current = servers?.find((s) => s.origin === last) ?? servers?.[0];
  const look = (current && looks[current.origin]) ?? DEFAULT_LOOK;
  const styles = useMemo(() => makeStyles(look.colors), [look]);
  // iOS colors the keyboard and its own dialogs by this, also in the page.
  useEffect(() => Appearance.setColorScheme(look.light ? "light" : "dark"), [look.light]);

  if (unread === "failed") {
    const text = "The app could not read what it stored on this phone. Nothing was changed.";
    return <Failed title="Can't read your servers" text={text} onPress={read} />;
  }
  if (unread === "damaged") {
    const text = "The list on this phone is damaged. Add your servers again. Their sign-ins are still on this phone.";
    const empty = () => {
      list.read(null);
      setUnread(null);
    };
    return <Failed title="Can't read your servers" text={text} button="Start with an empty list" onPress={empty} />;
  }
  if (!servers) return <View style={styles.screen} />;
  // The sign-in page has no sidebar, and so no switcher. A page that has one keeps clear of the clock itself, as it does
  // when installed from Safari.
  const left = !!current && !!away[current.origin];
  const switcher = !!current && !!switchers[current.origin] && states[current.origin]?.kind !== "sign-in" && !left;
  const underClock = switcher && !scanning;

  const page = (
    <SafeAreaView style={styles.screen} edges={underClock ? ["left", "right"] : ["top", "left", "right"]}>
      <StatusBar style={look.light ? "dark" : "light"} />
      {current && keyboard === "cramped" && (
        // Behind the page, so it takes the taps on the empty edges beside it.
        <Pressable
          aria-label="Hide keyboard"
          style={StyleSheet.absoluteFill}
          onPress={() => pages.current[current.origin]?.closeKeyboard()}
        />
      )}
      {current && !switcher && !scanning && keyboard !== "cramped" && (
        <View>
          <Pressable
            accessibilityRole="button"
            accessibilityLabel={`${current.name}, switch server`}
            hitSlop={{ top: 4 }}
            style={[styles.bar, left && styles.besideBack]}
            onPress={() => {
              pages.current[current.origin]?.closeKeyboard();
              openServers();
            }}
          >
            <Initial name={current.name} />
            <View style={styles.barText}>
              <Text style={styles.barName} numberOfLines={1}>
                {current.name}
              </Text>
              {/* Cut at its start: the end says whose address it is. */}
              <Text style={styles.barAddress} numberOfLines={1} ellipsizeMode="head">
                {new URL(current.origin).host}
              </Text>
            </View>
            <Text style={styles.chevron}>⌄</Text>
          </Pressable>
          {left && (
            <Pressable
              accessibilityRole="button"
              accessibilityLabel={`Back to ${current.name}`}
              style={styles.back}
              onPress={() => pages.current[current.origin]?.goBack()}
            >
              <Text style={styles.backText}>‹ Back</Text>
            </Pressable>
          )}
        </View>
      )}
      <View style={styles.body}>
        {/* Every page stays mounted, so the list keeps saying which server needs you. */}
        {servers.map((server) => (
          <View
            key={server.origin}
            style={[StyleSheet.absoluteFill, { zIndex: server === current ? 2 : 0 }]}
            aria-hidden={server !== current}
          >
            <ServerPage
              key={scans[server.origin] ?? 0}
              ref={(page) => {
                pages.current[server.origin] = page;
              }}
              server={server}
              servers={servers}
              inFront={server === current && !scanning}
              link={links[server.origin]}
              onLoaded={dropLink}
              onAgain={mountAgain}
              onState={onState}
              onSwitcher={onSwitcher}
              onAway={onAway}
              onLook={onLook}
              onOpenServers={openServers}
              onSwitch={show}
              keyboard={server === current && panel === null ? keyboard : "closed"}
            />
          </View>
        ))}
        {!current && !scanning && (
          <KeyboardAvoidingView behavior="padding" style={[StyleSheet.absoluteFill, styles.cover]}>
            <ScrollView contentContainerStyle={styles.welcome} keyboardShouldPersistTaps="handled">
              <Text accessibilityRole="header" style={styles.welcomeTitle}>
                aoe
              </Text>
              <Text style={styles.welcomeText}>Add the computer your agents run on.</Text>
              <AddServer onAdd={add} onScan={scan} />
            </ScrollView>
          </KeyboardAvoidingView>
        )}
        {/* Over the pages, not in place of them: a page that unmounts loads again. */}
        {scanning && (
          <View style={[StyleSheet.absoluteFill, styles.cover]}>
            <ScanScreen
              servers={servers}
              signedIn={(origin) => states[origin]?.kind === "ready"}
              onAccept={acceptScan}
              onCancel={() => {
                setScanning(false);
                if (current) setPanel("add");
              }}
            />
          </View>
        )}
      </View>
      <ServerSheet
        panel={panel}
        onPanel={setPanel}
        servers={servers}
        states={states}
        open={current?.origin ?? null}
        onPick={show}
        onAdd={add}
        onScan={scan}
        onRename={(origin, name) => list.change((all) => all.map((s) => (s.origin === origin ? { ...s, name } : s)))}
        onRemove={remove}
      />
    </SafeAreaView>
  );
  return <ColorsContext value={look.colors}>{page}</ColorsContext>;
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    screen: { flex: 1, backgroundColor: colors.surface },
    body: { flex: 1 },
    bar: { flexDirection: "row", alignItems: "center", justifyContent: "center", gap: 8, minHeight: 40 },
    barText: { flexShrink: 1 },
    barName: { color: colors.text, fontSize: 16, fontWeight: "500" },
    barAddress: { color: colors.dim, fontSize: 12 },
    chevron: { color: colors.dim, fontSize: 16 },
    besideBack: { paddingHorizontal: 80 },
    back: { position: "absolute", left: 0, top: 0, bottom: 0, justifyContent: "center", paddingHorizontal: 16 },
    backText: { color: colors.link, fontSize: 16 },
    cover: { zIndex: 3, backgroundColor: colors.surface },
    welcome: { flexGrow: 1, justifyContent: "center", padding: 24 },
    welcomeTitle: { color: colors.text, fontSize: 28, fontWeight: "600" },
    welcomeText: { color: colors.dim, fontSize: 17, marginTop: 8, marginBottom: 20 },
  });
