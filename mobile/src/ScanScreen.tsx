import { CameraView, useCameraPermissions } from "expo-camera";
import { useEffect, useState, type RefObject } from "react";
import { Linking, Pressable, ScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import { MacCamera, type MacCameraInfo } from "./MacCamera";
import { Head } from "./MacPanel";
import { onMac } from "./mac.ts";
import { readScan, type Scanned } from "./scan.ts";
import type { Server } from "./servers.ts";
import { useStyles, type Colors } from "./theme.ts";
import { useAdding, useEntered } from "./useAdding.ts";

export type Found = Extract<Scanned, { ok: true }>;
/** What is wrong with it in words, or null. */
type Accept = (found: Found, left: AbortSignal) => Promise<string | null>;

/** Reads a server's sign-in code, or asks about a pasted link. Nothing is loaded or saved before `onAccept`. */
export function ScanScreen(props: {
  /** A pasted link, which needs no camera. */
  pasted: Found | null;
  servers: readonly Server[];
  signedIn: (origin: string) => boolean;
  /** Counts a code that waits for an answer. */
  entered: RefObject<number>;
  onAccept: Accept;
  onCancel: () => void;
  onClose: () => void;
}) {
  const styles = useStyles(makeStyles);
  const [permission, ask] = useCameraPermissions();
  const [broken, setBroken] = useState(false);
  const [scanned, setScanned] = useState<Scanned | null>(props.pasted);
  useEntered(props.entered, !!scanned?.ok);
  useEffect(() => {
    if (!props.pasted && permission && !permission.granted && permission.canAskAgain) void ask();
  }, [permission, ask]);
  // It reports a code in view again and again: the first one counts.
  const onCode = (data: string) => setScanned((first) => first ?? readScan(data, props.servers, onMac));

  if (scanned?.ok) {
    return (
      <Confirm
        found={scanned}
        signedIn={props.signedIn(scanned.server.origin)}
        onAccept={props.onAccept}
        onCancel={props.onCancel}
        onClose={props.onClose}
      />
    );
  }
  const refused = permission && !permission.granted && !permission.canAskAgain;
  const page = (
    <>
      <Head title="Scan a server's code" onBack={props.onCancel} onClose={props.onClose} />
      {scanned ? (
        <>
          <Text accessibilityRole="alert" style={styles.warning}>
            {scanned.error}
          </Text>
          <Button main label="Scan again" onPress={() => setScanned(null)} />
        </>
      ) : refused ? (
        <>
          <Text style={styles.warning}>The camera is off for this app.</Text>
          <Button main label="Open Settings" onPress={() => void Linking.openSettings()} />
        </>
      ) : broken ? (
        <Text style={styles.warning}>No camera here.</Text>
      ) : (
        permission?.granted &&
        (MacCamera ? (
          <MacScanner onCode={onCode} />
        ) : (
          <CameraView
            style={styles.camera}
            barcodeScannerSettings={{ barcodeTypes: ["qr"] }}
            onMountError={() => setBroken(true)}
            onBarcodeScanned={({ data }) => onCode(data)}
          />
        ))
      )}
      <Button label="Type the address instead" onPress={props.onCancel} />
    </>
  );
  // The picture fills a phone. In the panel of a Mac it keeps its shape, and a low window scrolls.
  return onMac ? (
    <ScrollView style={styles.scroll} contentContainerStyle={styles.page}>
      {page}
    </ScrollView>
  ) : (
    <View style={styles.page}>{page}</View>
  );
}

/** The cameras of a Mac, with the choice above the picture. */
function MacScanner({ onCode }: { onCode: (data: string) => void }) {
  const styles = useStyles(makeStyles);
  const [picked, setPicked] = useState<string | null>(null);
  const [seen, setSeen] = useState<{ cameras: MacCameraInfo[]; current?: string | null } | null>(null);
  const [failed, setFailed] = useState(false);
  const [open, setOpen] = useState(false);
  const [round, setRound] = useState(0);
  /** A new view starts its camera again. */
  const again = () => {
    setRound(round + 1);
    setFailed(false);
  };
  if (!MacCamera) return null;
  const cameras = seen?.cameras ?? [];
  const shown = picked ?? seen?.current;
  return (
    <>
      {cameras.length === 1 && <Text style={styles.text}>Camera: {cameras[0]?.name}</Text>}
      {cameras.length > 1 && (
        <Pressable
          accessibilityRole="button"
          accessibilityState={{ expanded: open }}
          style={styles.choice}
          onPress={() => setOpen(!open)}
        >
          <Text style={styles.buttonText}>Camera: {cameras.find((c) => c.id === shown)?.name ?? "none"}</Text>
          <Text style={styles.text}>⌄</Text>
        </Pressable>
      )}
      <View style={styles.camera}>
        <MacCamera
          key={round}
          style={StyleSheet.absoluteFill}
          camera={picked}
          onCameras={({ nativeEvent }) => {
            setSeen(nativeEvent);
            // The one that failed is no longer shown.
            if (nativeEvent.current !== seen?.current) setFailed(false);
            // Unplugged: the view has chosen another one.
            setPicked((id) => (nativeEvent.cameras.some((c) => c.id === id) ? id : null));
          }}
          onScanned={({ nativeEvent }) => onCode(nativeEvent.data)}
          onFailed={() => setFailed(true)}
        />
        {(failed || seen?.cameras.length === 0) && (
          <View style={styles.over}>
            <Text accessibilityRole="alert" style={styles.warning}>
              {!failed
                ? "No camera here."
                : `This camera did not start.${cameras.length > 1 ? " Try again, or pick another one." : ""}`}
            </Text>
            {failed && <Button label="Try again" onPress={again} />}
          </View>
        )}
        {open && (
          <View style={styles.cameras}>
            {cameras.map(({ id, name }) => (
              <Pressable
                key={id}
                accessibilityRole="button"
                accessibilityState={{ selected: id === shown }}
                style={styles.entry}
                onPress={() => {
                  setPicked(id);
                  if (failed) again();
                  setOpen(false);
                }}
              >
                <Text style={[styles.buttonText, styles.tick]}>{id === shown ? "✓" : ""}</Text>
                <Text style={styles.buttonText}>{name}</Text>
              </Pressable>
            ))}
          </View>
        )}
      </View>
      <Text style={styles.text}>Hold up the phone that shows the code from Add a device.</Text>
    </>
  );
}

function Confirm(props: {
  found: Found;
  signedIn: boolean;
  onAccept: Accept;
  onCancel: () => void;
  onClose: () => void;
}) {
  const styles = useStyles(makeStyles);
  const { found, signedIn } = props;
  const { server, known } = found;
  const [name, setName] = useState("");
  const { adding, problem, run } = useAdding();
  return (
    <ScrollView style={styles.scroll} contentContainerStyle={styles.page} keyboardShouldPersistTaps="handled">
      <Head
        title={!known ? "Add this server?" : signedIn ? "Already signed in" : `Sign in to ${server.name}?`}
        onBack={props.onCancel}
        onClose={props.onClose}
      />
      {signedIn && <Text style={styles.address}>{server.name}</Text>}
      <Text style={styles.address}>{new URL(server.origin).host}</Text>
      {!known && (
        <TextInput
          style={styles.input}
          value={name}
          onChangeText={setName}
          placeholder={`Name (${server.name})`}
          placeholderTextColor={styles.text.color}
          aria-label="Name"
        />
      )}
      {!signedIn && (
        <Text style={styles.text}>
          {found.oneTime
            ? "Next, this device shows a number. Allow it on the device that showed the code."
            : "Its page may ask for your passphrase."}
        </Text>
      )}
      {problem && (
        <Text accessibilityRole="alert" style={styles.warning}>
          {problem}
        </Text>
      )}
      <Button
        main
        label={signedIn ? "Open" : known ? "Sign in" : adding ? "Looking for aoe…" : "Add and sign in"}
        onPress={() =>
          void run((left) =>
            props.onAccept({ ...found, server: { ...server, name: name.trim() || server.name } }, left),
          )
        }
      />
      <Button label="Cancel" onPress={props.onCancel} />
    </ScrollView>
  );
}

export function Button(props: { label: string; onPress: () => void; main?: boolean }) {
  const styles = useStyles(makeStyles);
  return (
    <Pressable accessibilityRole="button" style={[styles.button, props.main && styles.main]} onPress={props.onPress}>
      <Text style={[styles.buttonText, props.main && styles.mainText]}>{props.label}</Text>
    </Pressable>
  );
}

export const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    scroll: onMac ? { flexShrink: 1 } : { flex: 1 },
    page: { flexGrow: onMac ? 0 : 1, padding: 16, gap: 12 },
    address: { color: colors.text, fontSize: 18 },
    text: { color: colors.dim, fontSize: 15 },
    warning: { color: colors.warning, fontSize: 15 },
    camera: {
      ...(onMac ? { aspectRatio: 1.6 } : { flex: 1 }),
      borderRadius: 12,
      overflow: "hidden",
      backgroundColor: colors.field,
    },
    over: { margin: 16, gap: 12 },
    choice: {
      alignSelf: "flex-start",
      flexDirection: "row",
      alignItems: "center",
      gap: 8,
      minHeight: 40,
      paddingHorizontal: 14,
      borderRadius: 8,
      backgroundColor: colors.line,
    },
    cameras: {
      position: "absolute",
      top: 0,
      left: 0,
      minWidth: 280,
      paddingVertical: 4,
      borderRadius: 12,
      backgroundColor: colors.raised,
    },
    entry: { flexDirection: "row", alignItems: "center", minHeight: 40, paddingHorizontal: 14 },
    tick: { width: 28 },
    input: {
      color: colors.text,
      backgroundColor: colors.raised,
      borderRadius: 8,
      minHeight: 44,
      paddingHorizontal: 12,
      fontSize: 16,
    },
    button: {
      minHeight: 44,
      borderRadius: 8,
      alignItems: "center",
      justifyContent: "center",
      backgroundColor: colors.line,
    },
    main: { backgroundColor: colors.brand },
    buttonText: { color: colors.text, fontSize: 16 },
    mainText: { color: colors.onBrand, fontWeight: "600" },
  });
