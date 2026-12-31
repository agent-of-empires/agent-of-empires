import { useEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { KeyboardAvoidingView, Modal, Pressable, ScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { staysHere } from "./listLink.ts";
import { Cover, Head } from "./MacPanel";
import { onMac } from "./mac.ts";
import type { Server } from "./servers.ts";
import { describe, type ServerState } from "./sessions.ts";
import { Sized } from "./Sized";
import { SpeechSettings } from "./SpeechSettings";
import { themeName, type AppTheme, type Theming } from "./sharedTheme.ts";
import type { OwnSpeech, Problem, Sharing } from "./speech.ts";
import { useStyles, type Colors, type Look } from "./theme.ts";
import { ThemeSettings } from "./ThemeSettings";
import { useAdding, useEntered } from "./useAdding.ts";

export type Panel = "list" | "add" | "manage" | "settings" | "speech" | "theme";

const TITLE: Record<Panel, string> = {
  list: "Switch server",
  add: "Add server",
  manage: "Manage servers",
  settings: "This app",
  speech: "Speech",
  theme: "Theme",
};

/** What was typed. */
type AddTyped = (address: string, code: string, name: string, left: AbortSignal) => Promise<string | null>;

/** The panels that fill a phone's screen, and where their back button leads. */
const BACK: Partial<Record<Panel, Panel>> = { settings: "list", speech: "settings", theme: "settings" };

/** The app's one list of servers, in the look of the dashboard's own (web/src/components/ServerSwitcher.tsx). */
export function ServerSheet(props: {
  panel: Panel | null;
  onPanel: (panel: Panel | null) => void;
  /** The page in front has the row for the app's settings. */
  settingsOnPage: boolean;
  servers: readonly Server[];
  states: Record<string, ServerState>;
  open: string | null;
  onPick: (origin: string) => void;
  onAdd: AddTyped;
  entered: RefObject<number>;
  typed: RefObject<Typed | null>;
  onScan: () => void;
  onRename: (origin: string, name: string) => void;
  onRemove: (server: Server) => void;
  /** Offers the list to another device. */
  onSend: () => void;
  sharing: Sharing;
  onSharing: (sharing: Sharing) => void;
  onLookAtSpeech: (origin: string) => Promise<OwnSpeech | Problem>;
  theming: Theming;
  look: Look;
  onTheming: (theming: Theming) => void;
  onListThemes: (found: (themes: AppTheme[]) => void) => Promise<unknown>;
}) {
  const styles = useStyles(makeStyles);
  const { panel, onPanel, servers, sharing, theming } = props;
  // The page opens the app's settings too, and back leads to where they were opened.
  const fromList = useRef(false);
  useEffect(() => {
    if (panel === null || panel === "list") fromList.current = panel === "list";
  }, [panel]);
  const parent = panel === "settings" && !fromList.current ? null : panel && BACK[panel];
  const goBack = () => onPanel(parent ?? null);
  const fills = !onMac && panel !== null && panel in BACK;
  const close = () => onPanel(null);
  const several = servers.length > 1;
  const speechFrom = servers.find((s) => s.origin === sharing.from)?.name ?? "Each server's own";
  return (
    <Modal
      visible={panel !== null}
      transparent
      animationType="fade"
      // iOS shows a modal upright only unless told otherwise.
      supportedOrientations={["portrait", "landscape"]}
      onRequestClose={goBack}
    >
      <Sized>
        <Frame
          title={panel ? TITLE[panel] : ""}
          onBack={parent || fills ? goBack : undefined}
          onClose={close}
          entered={props.entered}
        >
          <ScrollView keyboardShouldPersistTaps="handled" contentContainerStyle={styles.content}>
            {panel === "list" && (
              <>
                {servers.map((server) => (
                  <ServerRow
                    key={server.origin}
                    server={server}
                    state={props.states[server.origin] ?? { kind: "connecting" }}
                    current={server.origin === props.open}
                    onPress={() => props.onPick(server.origin)}
                  />
                ))}
                <View style={styles.line} />
                <Pressable accessibilityRole="button" style={styles.row} onPress={() => onPanel("add")}>
                  <Text style={styles.icon}>+</Text>
                  <Text style={styles.name}>Add server</Text>
                </Pressable>
                <Pressable accessibilityRole="button" style={styles.row} onPress={() => onPanel("manage")}>
                  <Text style={styles.icon}>⋯</Text>
                  <Text style={styles.name}>Manage servers</Text>
                </Pressable>
                {!props.settingsOnPage && (
                  <Pressable accessibilityRole="button" style={styles.row} onPress={() => onPanel("settings")}>
                    <DevicesIcon />
                    <Label name="This app">
                      {several && (
                        <Text style={styles.detail} numberOfLines={3}>
                          Theme: {themeName(theming, servers)}
                          {"\n"}Speech: {speechFrom}
                        </Text>
                      )}
                    </Label>
                    <Text style={styles.detail}>›</Text>
                  </Pressable>
                )}
              </>
            )}
            {panel === "settings" && (
              <>
                <Pressable
                  accessibilityRole="button"
                  style={[styles.row, styles.card]}
                  onPress={() => onPanel("theme")}
                >
                  <Label name="Theme">
                    <Text style={styles.detail} numberOfLines={2}>
                      {themeName(theming, servers)}
                    </Text>
                  </Label>
                  <Text style={styles.detail}>›</Text>
                </Pressable>

                {several && (
                  <Pressable
                    accessibilityRole="button"
                    style={[styles.row, styles.card]}
                    onPress={() => onPanel("speech")}
                  >
                    <Label name="Speech">
                      <Text style={styles.detail} numberOfLines={2}>
                        {speechFrom}
                        {sharing.on.length > 0 &&
                          `, also on ${servers
                            .filter((s) => sharing.on.includes(s.origin))
                            .map((s) => s.name)
                            .join(", ")}`}
                      </Text>
                    </Label>
                    <Text style={styles.detail}>›</Text>
                  </Pressable>
                )}
              </>
            )}
            {panel === "speech" && (
              <SpeechSettings
                servers={servers}
                sharing={sharing}
                onSharing={props.onSharing}
                look={props.onLookAtSpeech}
              />
            )}
            {panel === "theme" && (
              <ThemeSettings
                servers={servers}
                theming={theming}
                look={props.look}
                onTheming={props.onTheming}
                list={props.onListThemes}
              />
            )}
            {panel === "add" && (
              <AddServer onAdd={props.onAdd} typed={props.typed} entered={props.entered} onScan={props.onScan} />
            )}
            {panel === "manage" && (
              <>
                {servers.map((server) => (
                  <ManagedServer
                    key={server.origin}
                    server={server}
                    entered={props.entered}
                    onRename={(name) => props.onRename(server.origin, name)}
                    onRemove={() => props.onRemove(server)}
                  />
                ))}
                <Text style={styles.detail}>Renaming changes it only on this device.</Text>
                <View style={styles.line} />
                <Pressable accessibilityRole="button" style={styles.row} onPress={props.onSend}>
                  <Text style={styles.icon}>↗</Text>
                  <Label name="Send this list to another device">
                    <Text style={styles.detail}>
                      Names and addresses only. You sign in there again.
                      {servers.some(staysHere) && " Addresses that only work on this device are left out."}
                    </Text>
                  </Label>
                </Pressable>
              </>
            )}
          </ScrollView>
        </Frame>
      </Sized>
    </Modal>
  );
}

/** What stands around a panel: on a Mac the middle of the window, else a sheet at the lower edge, or the whole screen
 *  where it has a way back. */
function Frame(props: {
  title: string;
  onBack?: () => void;
  onClose: () => void;
  entered: RefObject<number>;
  children: ReactNode;
}) {
  const styles = useStyles(makeStyles);
  const { title, onBack, onClose } = props;
  if (onMac) {
    return (
      <Cover onClose={onClose} onBeside={() => props.entered.current === 0 && onClose()}>
        <View style={styles.macHead}>
          <Head title={title} onBack={onBack} onClose={onClose} />
        </View>
        {props.children}
      </Cover>
    );
  }
  return (
    <KeyboardAvoidingView behavior="padding" style={styles.screen}>
      {!onBack && <Pressable accessible={false} style={styles.backdrop} onPress={onClose} />}
      <SafeAreaView
        style={onBack ? styles.full : styles.sheet}
        edges={onBack ? ["top", "bottom", "left", "right"] : ["bottom", "left", "right"]}
      >
        <View style={styles.head}>
          {onBack && (
            <Pressable accessibilityRole="button" accessibilityLabel="Back" style={styles.back} onPress={onBack}>
              <Text style={styles.name}>‹</Text>
            </Pressable>
          )}
          <Text accessibilityRole="header" style={styles.title}>
            {title}
          </Text>
          {!onBack && (
            <Pressable accessibilityRole="button" accessibilityLabel="Close" style={styles.close} onPress={onClose}>
              <Text style={styles.detail}>✕</Text>
            </Pressable>
          )}
        </View>
        {props.children}
      </SafeAreaView>
    </KeyboardAvoidingView>
  );
}

export function Initial({ name }: { name: string }) {
  const styles = useStyles(makeStyles);
  return (
    <View style={styles.initial} aria-hidden>
      <Text style={styles.initialText}>{[...name][0]?.toUpperCase()}</Text>
    </View>
  );
}

function Label({ name, children }: { name: string; children: ReactNode }) {
  const styles = useStyles(makeStyles);
  return (
    <View style={styles.grow}>
      <Text style={styles.name} numberOfLines={2}>
        {name}
      </Text>
      {children}
    </View>
  );
}

function ServerRow(props: { server: Server; state: ServerState; current: boolean; onPress: () => void }) {
  const styles = useStyles(makeStyles);
  const { server, current } = props;
  const { text, attention } = describe(props.state, server.origin);
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityState={{ selected: current }}
      style={styles.row}
      onPress={props.onPress}
    >
      <Initial name={server.name} />
      <Label name={server.name}>
        <Text style={[styles.detail, attention && styles.attention]} numberOfLines={1}>
          {text}
        </Text>
      </Label>
      {current && (
        <Text style={styles.name} aria-hidden>
          ✓
        </Text>
      )}
    </Pressable>
  );
}

function ManagedServer(props: {
  server: Server;
  entered: RefObject<number>;
  onRename: (name: string) => void;
  onRemove: () => void;
}) {
  const styles = useStyles(makeStyles);
  const { server } = props;
  const [draft, setDraft] = useState<string | null>(null);
  useEntered(props.entered, draft !== null && draft !== server.name);
  const save = () => {
    if (draft?.trim()) props.onRename(draft.trim());
    setDraft(null);
  };
  return (
    <View style={styles.row}>
      {draft === null ? (
        <Label name={server.name}>
          <Text style={styles.detail} numberOfLines={1}>
            {new URL(server.origin).host}
          </Text>
        </Label>
      ) : (
        <TextInput
          style={[styles.input, styles.grow]}
          value={draft}
          onChangeText={setDraft}
          onSubmitEditing={save}
          autoFocus
          aria-label="Name"
        />
      )}
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={draft === null ? `Rename ${server.name}` : "Save name"}
        style={styles.action}
        onPress={() => (draft === null ? setDraft(server.name) : save())}
      >
        <Text style={styles.actionText}>{draft === null ? "Rename" : "Save"}</Text>
      </Pressable>
      {draft === null && (
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`Remove ${server.name}`}
          style={styles.action}
          onPress={props.onRemove}
        >
          <Text style={styles.danger}>Remove</Text>
        </Pressable>
      )}
    </View>
  );
}

/** The dashboard's "tablet-smartphone" icon, without a package of icons for one. */
function DevicesIcon() {
  const styles = useStyles(makeStyles);
  return (
    <View aria-hidden style={styles.devices}>
      <View style={styles.tablet} />
      <View style={styles.phone} />
    </View>
  );
}

/** What stands in the form for a server. */
export interface Typed {
  address: string;
  code: string;
  name: string;
}

export function AddServer(props: {
  onAdd: AddTyped;
  /** What the form starts with, once, after a way back to it. */
  typed: RefObject<Typed | null>;
  /** Counts what is typed. */
  entered: RefObject<number>;
  onScan: () => void;
}) {
  const styles = useStyles(makeStyles);
  const [address, setAddress] = useState(props.typed.current?.address ?? "");
  const [code, setCode] = useState(props.typed.current?.code ?? "");
  const [name, setName] = useState(props.typed.current?.name ?? "");
  useEffect(() => {
    props.typed.current = null;
  }, [props.typed]);
  useEntered(props.entered, `${address}${code}${name}`.trim() !== "");
  const { adding, problem, run } = useAdding();
  const submit = () => void run((left) => props.onAdd(address, code, name, left));
  // A Mac has a keyboard, and holding a phone up to its camera is the harder way.
  const scan = (
    <Pressable accessibilityRole="button" style={[styles.button, onMac && styles.second]} onPress={props.onScan}>
      <Text style={onMac ? styles.name : styles.buttonText}>Scan a code</Text>
    </Pressable>
  );
  return (
    <View style={styles.form}>
      {onMac ? (
        <Text style={styles.detail}>
          On a device that is signed in, choose Add a device in the dashboard's menu. It shows an address and a code.
        </Text>
      ) : (
        <>
          {scan}
          <Text style={styles.detail}>The code is under Add a device in the dashboard of that computer.</Text>
          <Text style={styles.label}>Or type it</Text>
        </>
      )}
      <TextInput
        style={styles.input}
        value={address}
        onChangeText={setAddress}
        onSubmitEditing={submit}
        placeholder="Address or link"
        placeholderTextColor={styles.detail.color}
        aria-label="Address"
        autoCapitalize="none"
        autoCorrect={false}
        inputMode="url"
      />
      <TextInput
        style={styles.input}
        value={code}
        onChangeText={setCode}
        onSubmitEditing={submit}
        placeholder="Code, such as BCDF-GHJK (optional)"
        placeholderTextColor={styles.detail.color}
        aria-label="Code"
        autoCapitalize="characters"
        autoCorrect={false}
      />
      <TextInput
        style={styles.input}
        value={name}
        onChangeText={setName}
        onSubmitEditing={submit}
        placeholder="Name (optional)"
        placeholderTextColor={styles.detail.color}
        aria-label="Name"
      />
      {problem && (
        <Text accessibilityRole="alert" style={styles.attention}>
          {problem}
        </Text>
      )}
      <Pressable accessibilityRole="button" style={[styles.button, !onMac && styles.second]} onPress={submit}>
        <Text style={onMac ? styles.buttonText : styles.name}>{adding ? "Looking for aoe…" : "Add server"}</Text>
      </Pressable>
      {onMac && scan}
    </View>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    screen: { flex: 1, justifyContent: "flex-end" },
    backdrop: { ...StyleSheet.absoluteFill, backgroundColor: "rgba(0,0,0,0.6)" },
    sheet: {
      alignSelf: "center",
      width: "100%",
      maxWidth: 560,
      maxHeight: "85%",
      backgroundColor: colors.sheet,
      borderTopLeftRadius: 24,
      borderTopRightRadius: 24,
    },
    full: { flex: 1, backgroundColor: colors.surface },
    macHead: { paddingHorizontal: 16, paddingTop: 16, paddingBottom: 4 },
    back: {
      width: 40,
      height: 40,
      marginRight: 12,
      borderRadius: 20,
      alignItems: "center",
      justifyContent: "center",
      backgroundColor: colors.raised,
    },
    card: { marginTop: 12, paddingHorizontal: 14, borderRadius: 14, backgroundColor: colors.raised },
    head: { flexDirection: "row", alignItems: "center", paddingLeft: 16, paddingRight: 12, paddingTop: 12 },
    title: { flex: 1, color: colors.text, fontSize: 18, fontWeight: "600" },
    close: {
      width: 40,
      height: 40,
      borderRadius: 20,
      alignItems: "center",
      justifyContent: "center",
      backgroundColor: colors.line,
    },
    icon: { width: 28, color: colors.dim, fontSize: 20, textAlign: "center" },
    devices: { width: 28, height: 20, paddingLeft: 9 },
    tablet: { width: 14, height: 20, borderWidth: 1.5, borderRadius: 3, borderColor: colors.dim },
    phone: {
      position: "absolute",
      left: 4,
      bottom: 0,
      width: 10,
      height: 13,
      borderWidth: 1.5,
      borderRadius: 2.5,
      borderColor: colors.dim,
      backgroundColor: colors.sheet,
    },
    content: { paddingHorizontal: 16, paddingBottom: 16 },
    row: { flexDirection: "row", alignItems: "center", gap: 12, minHeight: 56 },
    line: { height: 1, marginVertical: 4, backgroundColor: colors.line },
    initial: {
      width: 28,
      height: 28,
      borderRadius: 6,
      alignItems: "center",
      justifyContent: "center",
      backgroundColor: colors.line,
    },
    initialText: { color: colors.text, fontSize: 13, fontWeight: "600" },
    grow: { flex: 1 },
    name: { color: colors.text, fontSize: 16 },
    detail: { color: colors.dim, fontSize: 13 },
    attention: { color: colors.warning },
    action: { minHeight: 44, minWidth: 44, paddingHorizontal: 8, alignItems: "center", justifyContent: "center" },
    actionText: { color: colors.link, fontSize: 16 },
    danger: { color: colors.danger, fontSize: 16 },
    form: { gap: 10, paddingTop: 8 },
    label: { color: colors.text, fontSize: 15, marginTop: 10 },
    input: {
      color: colors.text,
      backgroundColor: colors.field,
      borderRadius: 8,
      minHeight: 44,
      paddingHorizontal: 12,
      fontSize: 16,
    },
    button: {
      alignItems: "center",
      justifyContent: "center",
      minHeight: 44,
      borderRadius: 8,
      backgroundColor: colors.brand,
    },
    buttonText: { color: colors.onBrand, fontSize: 16, fontWeight: "600" },
    second: { backgroundColor: colors.line },
  });
