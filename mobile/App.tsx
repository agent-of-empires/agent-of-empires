import AsyncStorage from "@react-native-async-storage/async-storage";
import { StatusBar } from "expo-status-bar";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Appearance,
  AppState,
  Keyboard,
  KeyboardAvoidingView,
  Linking,
  Pressable,
  ScrollView,
  Share,
  StyleSheet,
  Text,
  View,
  useColorScheme,
  useWindowDimensions,
  type KeyboardMetrics,
} from "react-native";
import { SafeAreaProvider, SafeAreaView } from "react-native-safe-area-context";
import { ScanScreen, type Found } from "./src/ScanScreen";
import { askToLoad, Failed, ServerPage, type ServerPageHandle } from "./src/ServerPage";
import { AddServer, Initial, ServerSheet, type Panel, type Typed } from "./src/ServerSheet";
import { Sized, SizeProvider } from "./src/Sized";
import { ListScreen } from "./src/ListScreen";
import { Cover } from "./src/MacPanel";
import { listLink, readList, type SentList } from "./src/listLink.ts";
import { keyboardState, type KeyboardState } from "./src/keyboard.ts";
import { clearServer, coverPages, forgetMicrophone, onMac, setWindowTitle } from "./src/mac.ts";
import { lookAt } from "./src/lookAt.ts";
import { appEdges } from "./src/macPage.ts";
import { Opening } from "./src/OpeningCover";
import { COVER_LIMIT_MS, openingView, readStoredOrigins, wasOpened, type Shell } from "./src/opening.ts";
import { push } from "./src/push.ts";
import { forgetPush, tapTarget, type Tapped } from "./src/pushCalls.ts";
import { readTyped } from "./src/scan.ts";
import { parseServer, serverList, type Server } from "./src/servers.ts";
import type { ServerState } from "./src/sessions.ts";
import {
  EACH_ITS_THEME,
  keepSwitches,
  leavesTheme,
  lookOf,
  readStoredTheming,
  themeFor,
  type AppTheme,
  type Theming,
} from "./src/sharedTheme.ts";
import { EACH_ITS_OWN, keepListed, readStoredSharing, SpeechDesk, type PageState, type Sharing } from "./src/speech.ts";
import { ColorsContext, DEFAULT_LOOK, readStoredLooks, type Colors, type Look } from "./src/theme.ts";
import { loadAgain } from "./src/unsaved.ts";

const SERVERS_KEY = "servers";
const LAST_KEY = "last-server";
const LOOKS_KEY = "looks";
const SWITCHERS_KEY = "switchers";
const SPEECH_KEY = "speech";
const SPEECH_DAYS_KEY = "speechDays";
const THEME_KEY = "theme";

const PAGE_STATE: Record<ServerState["kind"], PageState> = {
  connecting: "loading",
  "sign-in": "signed-out",
  unreachable: "no-answer",
  ready: "ready",
};

export default function App() {
  return (
    <SafeAreaProvider>
      <SizeProvider>
        <Sized>
          <Home />
        </Sized>
      </SizeProvider>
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

/** What covers the pages while servers are added. */
type Adding =
  | { by: "camera" }
  | { by: "link"; found: Found; typed: Typed }
  | { by: "list"; list: Extract<SentList, { ok: true }>; before: Before };

/** What Cancel of a list goes back to. */
interface Before {
  panel: Panel | null;
  adding: Adding | null;
  typed: Typed | null;
}

function Home() {
  const keyboard = useKeyboard();
  const [servers, setServers] = useState<Server[] | null>(null);
  const [states, setStates] = useState<Record<string, ServerState>>({});
  const [shells, setShells] = useState<Record<string, Shell>>({});
  /** The servers whose page leads to the settings of the app. */
  const [leads, setLeads] = useState<Record<string, boolean>>({});
  const [away, setAway] = useState<Record<string, boolean>>({});
  // Servers whose dashboard has its own button for the list. Kept for the next start.
  const [switchers, setSwitchers] = useState<string[]>([]);
  const [late, setLate] = useState(false);
  // Kept for the next start, or the app would be dark until a light page has loaded.
  const [looks, setLooks] = useState<Record<string, Look>>({});
  const [last, setLast] = useState<string | null>(null);
  const [panel, setPanel] = useState<Panel | null>(null);
  const [adding, setAdding] = useState<Adding | null>(null);
  const scanning = adding !== null;
  useEffect(() => coverPages(panel !== null || scanning), [panel, scanning]);
  const entered = useRef(0);
  const typedBefore = useRef<Typed | null>(null);
  const [sharing, setSharing] = useState<Sharing>(EACH_ITS_OWN);
  const [theming, setTheming] = useState<Theming>(EACH_ITS_THEME);
  // Part of a page's key: the dashboard reads a code only while it loads.
  const [scans, setScans] = useState<Record<string, number>>({});
  const pages = useRef<Record<string, ServerPageHandle | null>>({});
  // These may carry a code or a token, so they are never stored, and go once their page has loaded.
  const [links, setLinks] = useState<Record<string, string>>({});
  const [active, setActive] = useState(AppState.currentState !== "background");
  // iOS also starts the app for a message without a text (modules/aoe-push/ios/PushDelegate.swift). Until someone opens
  // it, nothing is read and no page loads: to a server that would be a visit.
  const [opened, setOpened] = useState(wasOpened(false, AppState.currentState));
  useEffect(() => {
    const changed = AppState.addEventListener("change", (state) => {
      setActive(state === "active");
      setOpened((before) => wasOpened(before, state));
    });
    // It can have changed since the first drawing.
    setOpened((before) => wasOpened(before, AppState.currentState));
    return () => changed.remove();
  }, []);
  const [tapped, setTapped] = useState<Tapped | null>(null);
  useEffect(() => push?.onTap(setTapped), []);

  const [list] = useState(() =>
    serverList(setServers, (json) =>
      AsyncStorage.setItem(SERVERS_KEY, json).catch(() =>
        Alert.alert("Not saved", "The server list could not be saved on this phone."),
      ),
    ),
  );
  const [unread, setUnread] = useState<"failed" | "damaged" | null>(null);
  // All or nothing: what could not be read would be taken for empty, and then written over.
  const read = () => {
    setUnread(null);
    const keys = [SERVERS_KEY, LAST_KEY, LOOKS_KEY, SPEECH_KEY, SPEECH_DAYS_KEY, THEME_KEY, SWITCHERS_KEY];
    void Promise.all(keys.map((key) => AsyncStorage.getItem(key))).then(
      ([stored, used, looked, speech, speechDays, theme, buttons]) => {
        if (!list.read(stored ?? null)) return setUnread("damaged");
        setLooks(readStoredLooks(looked ?? null));
        setSwitchers(readStoredOrigins(buttons ?? null));
        setLast(used ?? null);
        const store = (json: string) => void AsyncStorage.setItem(SPEECH_KEY, json).catch(() => {});
        setSharing(readStoredSharing(speech ?? null, list.now(), store));
        desk.remember(speechDays ?? null);
        setTheming(readStoredTheming(theme ?? null));
      },
      () => setUnread("failed"),
    );
  };
  useEffect(() => {
    if (opened) read();
  }, [opened]);

  const saveSetting = (key: string, value: object) =>
    AsyncStorage.setItem(key, JSON.stringify(value)).catch(() =>
      Alert.alert("Not saved", "This setting could not be saved on this phone. It counts until the app closes."),
    );
  const saveSharing = (next: Sharing) => {
    setSharing(next);
    void saveSetting(SPEECH_KEY, next);
  };
  const saveTheming = (next: Theming) => {
    setTheming(next);
    void saveSetting(THEME_KEY, next);
  };
  const listThemes = (found: (themes: AppTheme[]) => void) =>
    Promise.all(
      (servers ?? [])
        .filter(({ origin }) => states[origin]?.kind === "ready")
        .map(({ origin }) => pages.current[origin]?.listThemes().then(found)),
    );

  // The newest, for what the speech desk reads at the moment a page asks, and for what follows a question.
  const now = useRef({ sharing, theming, servers: servers ?? [], shown: null as string | null });
  const [desk] = useState(
    () =>
      new SpeechDesk({
        sharing: () => now.current.sharing,
        servers: () => now.current.servers,
        shown: () => now.current.shown,
        inFront: () =>
          new Promise((resolve) => {
            // iOS says "inactive" while it asks for the microphone, over the app.
            if (AppState.currentState !== "background") return resolve();
            const back = AppState.addEventListener("change", (state) => {
              if (state === "background") return;
              back.remove();
              resolve();
            });
          }),
        lend: (origin, id, request) => pages.current[origin]?.lend(id, request),
        retry: (origin) => pages.current[origin]?.retry(),
        storeDays: (json) => void AsyncStorage.setItem(SPEECH_DAYS_KEY, json).catch(() => {}),
      }),
  );
  const [lookAtSpeech] = useState(() => (origin: string) => desk.look(origin));
  useEffect(() => {
    const gone = AppState.addEventListener("change", (state) => state === "background" && desk.left());
    return () => gone.remove();
  }, [desk]);

  const onState = useCallback(
    (origin: string, state: ServerState) => {
      setStates((all) => ({ ...all, [origin]: state }));
      // aoe sends nothing to a device that signed out, so nothing would correct the number on the icon.
      if (state.kind === "sign-in") void push?.phone.clearCount(origin).catch(() => {});
      desk.pageIs(origin, PAGE_STATE[state.kind]);
    },
    [desk],
  );
  const hadSwitcher = useCallback(
    (origin: string, had: boolean) =>
      setSwitchers((all) =>
        all.includes(origin) === had ? all : had ? [...all, origin] : all.filter((o) => o !== origin),
      ),
    [],
  );
  const onShell = useCallback((origin: string, shell: Shell) => {
    setShells((all) => ({ ...all, [origin]: shell }));
    if (shell === "loading" || shell === "started") setLeads((all) => ({ ...all, [origin]: false }));
    if (shell === "switcher") hadSwitcher(origin, true);
  }, []);
  const onSettings = useCallback((origin: string, has: boolean) => setLeads((all) => ({ ...all, [origin]: has })), []);
  const onAway = useCallback((origin: string, is: boolean) => setAway((all) => ({ ...all, [origin]: is })), []);
  const onLook = useCallback((origin: string, look: Look) => setLooks((all) => ({ ...all, [origin]: look })), []);
  // Neither before the stored ones are read.
  useEffect(() => {
    if (servers) void AsyncStorage.setItem(LOOKS_KEY, JSON.stringify(looks)).catch(() => {});
  }, [looks]);
  useEffect(() => {
    if (servers) void AsyncStorage.setItem(SWITCHERS_KEY, JSON.stringify(switchers)).catch(() => {});
  }, [switchers]);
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

  /** Host names of removed servers, until their sign-in is cleared: that goes by host and would take a new one with it. */
  const clearing = useRef(new Map<string, Promise<boolean>>());
  const remove = async (server: Server) => {
    const unsaved = (await pages.current[server.origin]?.unsaved()) ? "Something there may not be saved yet. " : "";
    const speech =
      sharing.from === server.origin && sharing.on.length > 0
        ? " The servers that use its speech go back to their own."
        : "";
    const pushed = (await push?.phone.load(server.origin).catch(() => null)) ?? null;
    const tells = states[server.origin]?.kind === "ready";
    const ends = !pushed
      ? ""
      : tells
        ? " Its notifications end."
        : " It can't be told now to end its notifications. They still arrive then, but without their text.";
    const theme = leavesTheme(theming, server.origin)
      ? " The theme you picked from it stays until you pick another."
      : "";
    const kept = "Its sign-in to aoe on this device ends, and messages you have not sent there are lost.";
    Alert.alert(`Remove ${server.name}?`, `${unsaved}${kept}${ends}${speech}${theme}`, [
      { text: "Cancel", style: "cancel" },
      {
        text: "Remove",
        style: "destructive",
        onPress: async () => {
          const gone = !pushed || !tells || (await pages.current[server.origin]?.signOff(pushed.endpoint));
          list.change((all) => all.filter((s) => s.origin !== server.origin));
          saveSharing(keepListed(now.current.sharing, list.now()));
          saveTheming(keepSwitches(now.current.theming, list.now()));
          desk.forget(server.origin);
          setStates(({ [server.origin]: _, ...rest }) => rest);
          setShells(({ [server.origin]: _, ...rest }) => rest);
          setLeads(({ [server.origin]: _, ...rest }) => rest);
          setAway(({ [server.origin]: _, ...rest }) => rest);
          hadSwitcher(server.origin, false);
          setLooks(({ [server.origin]: _, ...rest }) => rest);
          dropLink(server.origin);
          setLast((used) => (used === server.origin ? null : used));
          if (list.now().length === 0) setPanel(null);
          // After its page has gone, which could sign the phone up again.
          if (push) void forgetPush(push.phone, server.origin).catch(() => {});
          forgetMicrophone(server.origin);
          const others = list.now().map((s) => s.origin);
          const clear = clearServer(server.origin, others);
          clearing.current.set(new URL(server.origin).hostname, clear);
          const cleared = await clear;
          const left = [
            ...(gone ? [] : ["It did not end its notifications. They may still arrive, but without their text."]),
            ...(cleared ? [] : ["Its sign-in could not be cleared from this device."]),
          ];
          if (left.length > 0) Alert.alert(`${server.name} is removed`, left.join(" "));
        },
      },
    ]);
  };

  const startAdding = (next: Adding) => {
    setPanel(null);
    setAdding(next);
  };

  const openList = (sent: Extract<SentList, { ok: true }>, typed: Typed | null = null) =>
    startAdding({ by: "list", list: sent, before: adding?.by === "list" ? adding.before : { panel, adding, typed } });

  const add = async (address: string, code: string, name: string, left: AbortSignal): Promise<string | null> => {
    const sent = readList(address, list.now());
    if (sent && !sent.ok) return sent.error;
    if (sent) {
      openList(sent, { address, code, name });
      return null;
    }
    const typed = readTyped(address, code, list.now(), onMac);
    if (typed && !typed.ok) return typed.error;
    if (typed) {
      const { server, known } = typed;
      const found = { ...typed, server: known ? server : { ...server, name: name.trim() || server.name } };
      if (code.trim()) return acceptScan(found, left);
      // It may have come from somebody else, so its address is shown first.
      startAdding({ by: "link", found, typed: { address, code, name } });
      return null;
    }
    const parsed = parseServer(address, name, list.now());
    if (!parsed.ok) return parsed.error;
    await clearing.current.get(new URL(parsed.server.origin).hostname);
    const problem = await lookAt(parsed.server.origin, left);
    if (left.aborted || problem) return problem;
    setLinks((all) => ({ ...all, [parsed.server.origin]: parsed.firstUrl }));
    list.change((all) => [...all, parsed.server]);
    show(parsed.server.origin);
    return null;
  };

  const mountAgain = (origin: string) => setScans((all) => ({ ...all, [origin]: (all[origin] ?? 0) + 1 }));

  const acceptScan = async ({ server, known, firstUrl }: Found, left: AbortSignal): Promise<string | null> => {
    if (!known) {
      await clearing.current.get(new URL(server.origin).hostname);
      const problem = await lookAt(server.origin, left);
      if (left.aborted || problem) return problem;
    }
    setAdding(null);
    show(server.origin);
    if (states[server.origin]?.kind === "ready") return null;
    const signIn = () => {
      setLinks((all) => ({ ...all, [server.origin]: firstUrl }));
      if (!known) list.change((all) => [...all, server]);
      mountAgain(server.origin);
    };
    const ask = askToLoad(`Sign in to ${server.name} again?`, "Signing in with the code", "Sign in");
    void loadAgain(pages.current[server.origin], ask, signIn);
    return null;
  };

  const addList = async (sent: Server[], left: AbortSignal): Promise<null> => {
    const problems = await Promise.all(
      sent.map(async ({ origin }) => {
        await clearing.current.get(new URL(origin).hostname);
        return lookAt(origin, left);
      }),
    );
    if (left.aborted) return null;
    const added = sent.filter((_, i) => problems[i] === null);
    list.change((all) => [...all, ...added.filter((s) => all.every((other) => other.origin !== s.origin))]);
    const refused = sent.flatMap(({ origin }, i) =>
      problems[i] ? [{ address: new URL(origin).host, why: problems[i] }] : [],
    );
    if (refused.length > 0) openList({ ok: true, add: [], known: added, refused });
    else listDone();
    return null;
  };
  const listDone = () => {
    setAdding(null);
    if (list.now().length > 0) setPanel("list");
  };

  // A list that was sent to this device opens the app by its link.
  const [sentLink, setSentLink] = useState<string | null>(null);
  useEffect(() => {
    const heard = Linking.addEventListener("url", ({ url }) => setSentLink(url));
    Linking.getInitialURL().then(
      (first) => setSentLink((newer) => newer ?? first ?? null),
      () => {},
    );
    return () => heard.remove();
  }, []);
  useEffect(() => {
    if (!sentLink || !servers) return;
    setSentLink(null);
    const sent = readList(sentLink, servers);
    if (!sent) return;
    if (!sent.ok) return Alert.alert("Can't read the list", sent.error);
    if (entered.current === 0) return openList(sent);
    const open = () => {
      // The servers may have changed while it asked.
      const now = readList(sentLink, list.now());
      if (now?.ok) openList(now);
    };
    Alert.alert("Open the list that was sent?", "What you have entered here is dropped.", [
      { text: "Cancel", style: "cancel" },
      { text: "Open", onPress: open },
    ]);
  }, [sentLink, servers]);

  const go = async (origin: string, link: string) => {
    const page = pages.current[origin];
    const answer = (await page?.go(link)) ?? "ended";
    if (answer === "went") return;
    const open = () => {
      if (answer !== "ended" && states[origin]?.kind === "ready") return pages.current[origin]?.open(link);
      setLinks((all) => ({ ...all, [origin]: link }));
      mountAgain(origin);
    };
    const name = servers?.find((s) => s.origin === origin)?.name;
    if (answer === "unsaved") askToLoad(`Open the notification in ${name}?`, "Opening it", "Open")(open);
    else open();
  };

  useEffect(() => {
    if (!tapped || !servers) return;
    const target = tapTarget(tapped, servers);
    if (target && (last !== target.origin || scanning)) {
      // The page asks about a file edit itself, which only the one in front may.
      setAdding(null);
      return show(target.origin);
    }
    setTapped(null);
    if (!target) return;
    show(target.origin);
    if (target.link) void go(target.origin, target.link);
  }, [tapped, servers, last, scanning]);

  const scan = () => startAdding({ by: "camera" });

  const openPanel = (next: Panel) => {
    Keyboard.dismiss();
    setPanel(next);
  };
  const openServers = () => openPanel("list");

  const current = servers?.find((s) => s.origin === last) ?? servers?.[0];
  useLayoutEffect(() => {
    now.current = { sharing, theming, servers: servers ?? [], shown: (!scanning && current?.origin) || null };
  });
  // Whether speech is set up for the page in front can change with it. The others look when they come to the front.
  useEffect(() => {
    if (now.current.shown) pages.current[now.current.shown]?.lookAgain();
  }, [sharing]);
  // The name from the list, never one that the page gives itself.
  useEffect(() => setWindowTitle(current?.name ?? "aoe"), [current?.name]);
  const phoneIsLight = useColorScheme() === "light";
  // The app has the colors of the page in front, also of a server that keeps its own theme.
  const shared = themeFor(theming, current?.origin, phoneIsLight);
  const own = (current && looks[current.origin]) ?? DEFAULT_LOOK;
  const look = useMemo(() => (shared && lookOf(shared)) ?? own, [shared, own]);
  const styles = useMemo(() => makeStyles(look.colors), [look]);
  // iOS colors the keyboard and its own dialogs by this, also in the page.
  // Not while it follows the phone: whatever is set here also hides what the phone says.
  const scheme = theming.how === "phone" ? "unspecified" : look.light ? "light" : "dark";
  useEffect(() => Appearance.setColorScheme(scheme), [scheme]);

  const shell = current && shells[current.origin];
  const state = current && states[current.origin]?.kind;
  const { opening, row, cover } = openingView(shell, state, !!current && switchers.includes(current.origin), late);
  useEffect(() => {
    if (!current || !opening) return;
    const timer = setTimeout(() => setLate(true), COVER_LIMIT_MS);
    return () => {
      clearTimeout(timer);
      setLate(false);
    };
  }, [opening, current?.origin]);
  // An older dashboard was put back.
  useEffect(() => {
    if (current && opening && late && state === "ready") hadSwitcher(current.origin, false);
  }, [late, state]);

  if (unread === "failed") {
    const text = "The app could not read what it stored on this phone. Nothing was changed.";
    return <Failed title="Can't read your servers" text={text} onPress={read} />;
  }
  if (unread === "damaged") {
    const text = "The list on this phone is damaged. Add your servers again. Their sign-ins are still on this phone.";
    const empty = () =>
      void AsyncStorage.removeItem(SERVERS_KEY)
        .catch(() => {})
        .then(read);
    return <Failed title="Can't read your servers" text={text} button="Start with an empty list" onPress={empty} />;
  }
  if (!servers) return <View style={styles.screen} />;
  const hasBar = !!current && row && !scanning && keyboard !== "cramped";
  // A page with its own button keeps clear of the clock itself, as it does when installed from Safari.
  const underClock = !!current && !row && !scanning;

  const page = (
    <SafeAreaView style={styles.screen} edges={appEdges(onMac, underClock)}>
      <StatusBar style={look.light ? "dark" : "light"} />
      {current && keyboard === "cramped" && (
        // Behind the page, so it takes the taps on the empty edges beside it.
        <Pressable
          aria-label="Hide keyboard"
          style={StyleSheet.absoluteFill}
          onPress={() => pages.current[current.origin]?.closeKeyboard()}
        />
      )}
      {hasBar && (
        <View style={styles.top}>
          {away[current.origin] && (
            <Pressable
              accessibilityRole="button"
              accessibilityLabel={`Back to ${current.name}`}
              style={styles.back}
              onPress={() => pages.current[current.origin]?.goBack()}
            >
              <Text style={styles.backText}>‹ Back</Text>
            </Pressable>
          )}
          <Pressable
            accessibilityRole="button"
            accessibilityLabel={`${current.name}, switch server`}
            hitSlop={{ top: 4 }}
            style={[styles.bar, away[current.origin] && styles.besideBack]}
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
        </View>
      )}
      <View style={styles.body}>
        {/* Every page stays mounted, so the list keeps saying which server needs you. */}
        {servers.map((server) => (
          <View
            key={server.origin}
            style={[StyleSheet.absoluteFill, { zIndex: server === current ? 2 : 0 }]}
            aria-hidden={server !== current || cover || scanning}
          >
            <ServerPage
              key={scans[server.origin] ?? 0}
              ref={(page) => {
                pages.current[server.origin] = page;
              }}
              server={server}
              servers={servers}
              inFront={server === current && !scanning}
              active={active}
              link={links[server.origin]}
              onLoaded={dropLink}
              onAgain={mountAgain}
              onState={onState}
              onShell={onShell}
              onAway={onAway}
              theme={themeFor(theming, server.origin, phoneIsLight)}
              onLook={onLook}
              onOpenServers={openServers}
              onOpenSettings={() => openPanel("settings")}
              onSettings={onSettings}
              onSwitch={show}
              onStart={(origin) => desk.pageIs(origin, "loading")}
              onSpeech={(origin, request) => desk.handle(origin, request)}
              onSpeechAnswer={(origin, id, answer) => desk.answered(origin, id, answer)}
              keyboard={server === current && panel === null ? keyboard : "closed"}
            />
          </View>
        ))}
        {current && cover && !scanning && <Opening key={current.origin} name={current.name} />}
        {!current && !scanning && (
          <KeyboardAvoidingView behavior="padding" style={[StyleSheet.absoluteFill, styles.cover]}>
            <ScrollView contentContainerStyle={styles.welcome} keyboardShouldPersistTaps="handled">
              <Text accessibilityRole="header" style={styles.welcomeTitle}>
                aoe
              </Text>
              <Text style={styles.welcomeText}>Add the computer your agents run on.</Text>
              <AddServer onAdd={add} typed={typedBefore} entered={entered} onScan={scan} />
            </ScrollView>
          </KeyboardAvoidingView>
        )}
        {/* Over the pages, not in place of them: a page that unmounts loads again. */}
        {adding && (
          <Cover onClose={() => setAdding(null)}>
            {adding.by === "list" ? (
              <ListScreen
                key={JSON.stringify(adding.list)}
                list={adding.list}
                onAdd={addList}
                onCancel={() => {
                  typedBefore.current = adding.before.typed;
                  setAdding(adding.before.adding);
                  setPanel(adding.before.panel);
                }}
                onClose={() => setAdding(null)}
                onDone={listDone}
              />
            ) : (
              <ScanScreen
                pasted={adding.by === "link" ? adding.found : null}
                servers={servers}
                signedIn={(origin) => states[origin]?.kind === "ready"}
                entered={entered}
                onAccept={acceptScan}
                onCancel={() => {
                  if (adding.by === "link") typedBefore.current = adding.typed;
                  setAdding(null);
                  if (current) setPanel("add");
                }}
                onClose={() => setAdding(null)}
              />
            )}
          </Cover>
        )}
      </View>
      <ServerSheet
        panel={panel}
        onPanel={setPanel}
        // Not while the page in front can't be used: under the app's own row, or cut off from its server.
        settingsOnPage={!!current && !row && state !== "unreachable" && !!leads[current.origin]}
        servers={servers}
        states={states}
        open={current?.origin ?? null}
        onPick={show}
        onAdd={add}
        typed={typedBefore}
        entered={entered}
        onScan={scan}
        onRename={(origin, name) => {
          list.change((all) => all.map((s) => (s.origin === origin ? { ...s, name } : s)));
          void push?.phone.rename(origin, name).catch(() => {});
        }}
        onRemove={remove}
        onSend={() => {
          const sent = listLink(servers);
          if (!sent.ok) return Alert.alert("Not sent", sent.error);
          void Share.share({ url: sent.link }).catch(() =>
            Alert.alert("Not sent", "The list could not be shared. Your servers are unchanged."),
          );
        }}
        sharing={sharing}
        onSharing={saveSharing}
        onLookAtSpeech={lookAtSpeech}
        theming={theming}
        look={look}
        onTheming={saveTheming}
        onListThemes={listThemes}
      />
    </SafeAreaView>
  );
  return <ColorsContext value={look.colors}>{page}</ColorsContext>;
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    screen: { flex: 1, backgroundColor: colors.surface },
    body: { flex: 1 },
    bar: {
      flex: 1,
      flexDirection: "row",
      alignItems: "center",
      justifyContent: "center",
      gap: 8,
      minHeight: 40,
      paddingHorizontal: 16,
    },
    besideBack: { paddingLeft: 0 },
    barText: { flexShrink: 1 },
    barName: { color: colors.text, fontSize: 16, fontWeight: "500" },
    barAddress: { color: colors.dim, fontSize: 12 },
    chevron: { color: colors.dim, fontSize: 16 },
    top: { flexDirection: "row" },
    back: { justifyContent: "center", paddingHorizontal: 16 },
    backText: { color: colors.link, fontSize: 16 },
    cover: { zIndex: 3, backgroundColor: colors.surface },
    welcome: { flexGrow: 1, justifyContent: "center", padding: 24 },
    welcomeTitle: { color: colors.text, fontSize: 28, fontWeight: "600" },
    welcomeText: { color: colors.dim, fontSize: 17, marginTop: 8, marginBottom: 20 },
  });
