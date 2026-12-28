import AsyncStorage from "@react-native-async-storage/async-storage";
import { StatusBar } from "expo-status-bar";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Appearance,
  BackHandler,
  Keyboard,
  KeyboardAvoidingView,
  Platform,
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
import { ServerPage, type ServerPageHandle } from "./src/ServerPage";
import { AddServer, Initial, ServerSheet, type Panel } from "./src/ServerSheet";
import { keyboardState, type KeyboardState } from "./src/keyboard.ts";
import { parseServer, readPlaces, readStoredServers, type Server } from "./src/servers.ts";
import type { ServerState } from "./src/sessions.ts";
import { ColorsContext, DEFAULT_LOOK, readStoredLooks, type Colors, type Look } from "./src/theme.ts";
import { UpdateWindow, VersionText } from "./src/UpdateWindow";

const SERVERS_KEY = "servers";
const LAST_KEY = "last-server";
const LOOKS_KEY = "looks";
/** Where each page was when the app restarted for an update. */
const PLACES_KEY = "places";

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

  useEffect(() => {
    void Promise.all(
      [SERVERS_KEY, LAST_KEY, LOOKS_KEY, PLACES_KEY].map((key) => AsyncStorage.getItem(key).catch(() => null)),
    ).then(([stored, used, looked, places]) => {
      if (places) {
        void AsyncStorage.removeItem(PLACES_KEY).catch(() => {});
        setLinks(readPlaces(places));
      }
      setLooks(readStoredLooks(looked ?? null));
      setLast(used ?? null);
      setServers(readStoredServers(stored ?? null));
    });
  }, []);

  useEffect(() => {
    if (!scanning) return;
    const back = BackHandler.addEventListener("hardwareBackPress", () => {
      setScanning(false);
      return true;
    });
    return () => back.remove();
  }, [scanning]);

  const save = (next: Server[]) => {
    setServers(next);
    AsyncStorage.setItem(SERVERS_KEY, JSON.stringify(next)).catch(() =>
      Alert.alert("Not saved", "The server list could not be saved on this phone."),
    );
  };

  const onState = useCallback(
    (origin: string, state: ServerState) => setStates((all) => ({ ...all, [origin]: state })),
    [],
  );
  const onSwitcher = useCallback(
    (origin: string, shown: boolean) => setSwitchers((all) => ({ ...all, [origin]: shown })),
    [],
  );
  const onLook = useCallback((origin: string, look: Look) => setLooks((all) => ({ ...all, [origin]: look })), []);
  useEffect(() => {
    // Not before the stored ones are read.
    if (servers) void AsyncStorage.setItem(LOOKS_KEY, JSON.stringify(looks)).catch(() => {});
  }, [looks]);

  const dropLink = (origin: string) => setLinks(({ [origin]: _, ...rest }) => rest);

  const show = (origin: string) => {
    setPanel(null);
    setLast(origin);
    void AsyncStorage.setItem(LAST_KEY, origin).catch(() => {});
    pages.current[origin]?.retry();
  };

  const remove = (server: Server) =>
    Alert.alert(
      `Remove ${server.name}?`,
      "This phone keeps the sign-in and drafts of its page. To end the sign-in, sign out in its dashboard first.",
      [
        { text: "Cancel", style: "cancel" },
        {
          text: "Remove",
          style: "destructive",
          onPress: () => {
            const left = (servers ?? []).filter((s) => s.origin !== server.origin);
            save(left);
            setStates(({ [server.origin]: _, ...rest }) => rest);
            setSwitchers(({ [server.origin]: _, ...rest }) => rest);
            setLooks(({ [server.origin]: _, ...rest }) => rest);
            dropLink(server.origin);
            if (last === server.origin) {
              setLast(null);
              void AsyncStorage.removeItem(LAST_KEY).catch(() => {});
            }
            if (left.length === 0) setPanel(null);
          },
        },
      ],
    );

  const add = (address: string, name: string): string | null => {
    const parsed = parseServer(address, name, servers ?? []);
    if (!parsed.ok) return parsed.error;
    setLinks((all) => ({ ...all, [parsed.server.origin]: parsed.firstUrl }));
    save([...(servers ?? []), parsed.server]);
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
      if (!known) save([...(servers ?? []), server]);
      mountAgain(server.origin);
    };
    if (!(await pages.current[server.origin]?.unsaved())) return signIn();
    Alert.alert(
      `Sign in to ${server.name} again?`,
      "Something there may not be saved yet. Signing in with the code loads its page again, and that is lost.",
      [
        { text: "Cancel", style: "cancel" },
        { text: "Sign in", style: "destructive", onPress: signIn },
      ],
    );
  };

  /** The name of a server with something unsaved, or null when the app can restart. */
  const leavePages = async (): Promise<string | null> => {
    const places: Record<string, string> = {};
    const left = await Promise.all((servers ?? []).map(({ origin }) => pages.current[origin]?.leave()));
    for (const [i, server] of (servers ?? []).entries()) {
      if (left[i]?.unsaved) return server.name;
      if (left[i]) places[server.origin] = server.origin + left[i].path;
    }
    await AsyncStorage.setItem(PLACES_KEY, JSON.stringify(places)).catch(() => {});
    return null;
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

  if (!servers) return <View style={styles.screen} />;
  // The sign-in page has no sidebar, and so no switcher. A page that has one keeps clear of the clock itself, as it does
  // when installed from Safari.
  const switcher = !!current && !!switchers[current.origin] && states[current.origin]?.kind !== "sign-in";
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
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`${current.name}, switch server`}
          hitSlop={{ top: 4 }}
          style={styles.bar}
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
              onLook={onLook}
              onOpenServers={openServers}
              onSwitch={show}
              keyboard={server === current && panel === null ? keyboard : "closed"}
            />
          </View>
        ))}
        {!current && !scanning && (
          <KeyboardAvoidingView
            behavior={Platform.OS === "ios" ? "padding" : undefined}
            style={[StyleSheet.absoluteFill, styles.cover]}
          >
            <ScrollView contentContainerStyle={styles.welcome} keyboardShouldPersistTaps="handled">
              <Text accessibilityRole="header" style={styles.welcomeTitle}>
                aoe
              </Text>
              <Text style={styles.welcomeText}>Add the computer your agents run on.</Text>
              <AddServer onAdd={add} onScan={scan} />
              <VersionText />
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
        onRename={(origin, name) => save(servers.map((s) => (s.origin === origin ? { ...s, name } : s)))}
        onRemove={remove}
      />
      <UpdateWindow
        firstUse={servers.length === 0}
        // iOS shows one window at a time, and nobody is interrupted while writing.
        canShow={panel === null && !scanning && keyboard === "closed"}
        onLeave={leavePages}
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
    cover: { zIndex: 3, backgroundColor: colors.surface },
    welcome: { flexGrow: 1, justifyContent: "center", padding: 24 },
    welcomeTitle: { color: colors.text, fontSize: 28, fontWeight: "600" },
    welcomeText: { color: colors.dim, fontSize: 17, marginTop: 8, marginBottom: 20 },
  });
