import AsyncStorage from "@react-native-async-storage/async-storage";
import * as Updates from "expo-updates";
import { useEffect, useRef, useState } from "react";
import { AppState, Modal, Pressable, StyleSheet, Text, View } from "react-native";
import { useStyles, type Colors } from "./theme.ts";
import { NEWS, readNews, VERSION } from "./version.ts";

const STORAGE_KEY = "seen-version";

export function VersionText() {
  const styles = useStyles(makeStyles);
  return <Text style={styles.version}>Version {VERSION}</Text>;
}

/** Loads a new version when the app comes back to the front. At its start, expo-updates does that by itself. */
function useNewVersion() {
  const { isUpdatePending, downloadedUpdate } = Updates.useUpdates();
  useEffect(() => {
    if (!Updates.isEnabled || isUpdatePending) return;
    let away = false;
    const changed = AppState.addEventListener("change", (state) => {
      if (state === "background") away = true;
      if (state !== "active" || !away) return;
      away = false;
      // Without a connection the next return tries again.
      void Updates.checkForUpdateAsync()
        .then(({ isAvailable }) => (isAvailable ? Updates.fetchUpdateAsync() : null))
        .catch(() => {});
    });
    return () => changed.remove();
  }, [isUpdatePending]);
  return isUpdatePending ? readNews(downloadedUpdate?.manifest) : null;
}

/** Says what a new version brings: before the app restarts into it, or once after it started with it. */
export function UpdateWindow(props: {
  firstUse: boolean;
  canShow: boolean;
  /** Prepares the pages for a restart. Names the server that has something unsaved, if one does. */
  onLeave: () => Promise<string | null>;
}) {
  const styles = useStyles(makeStyles);
  const ready = useNewVersion();
  const [updated, setUpdated] = useState(false);
  const [later, setLater] = useState(false);
  const [unsaved, setUnsaved] = useState<string | null>(null);
  const restarting = useRef(false);

  useEffect(() => {
    void AsyncStorage.getItem(STORAGE_KEY)
      .catch(() => VERSION)
      .then((seen) => {
        if (seen === VERSION) return;
        if (seen === null && props.firstUse) void AsyncStorage.setItem(STORAGE_KEY, VERSION);
        else setUpdated(true);
      });
    // Only the start of the app counts, not a server added later.
  }, []);

  const offered = updated ? null : ready;
  const visible = updated || (offered !== null && !later && props.canShow);
  const { version, news } = offered ?? { version: VERSION, news: NEWS };

  const close = () => {
    if (offered) return setLater(true);
    setUpdated(false);
    void AsyncStorage.setItem(STORAGE_KEY, VERSION);
  };

  const restart = async () => {
    if (restarting.current) return;
    restarting.current = true;
    const server = await props.onLeave();
    restarting.current = server === null;
    if (server !== null) return setUnsaved(server);
    // The window was read here, so the new version need not show it again.
    await AsyncStorage.setItem(STORAGE_KEY, version).catch(() => {});
    await Updates.reloadAsync().catch(close);
  };

  return (
    <Modal
      transparent
      animationType="fade"
      visible={visible}
      onRequestClose={close}
      supportedOrientations={["portrait", "landscape"]}
    >
      <View style={styles.shade}>
        <View style={styles.window} accessibilityViewIsModal>
          <Text style={styles.title}>{offered ? `Version ${version} is ready` : `Updated to version ${version}`}</Text>
          {news.map((text) => (
            <View key={text} style={styles.item}>
              <Text style={styles.bullet}>•</Text>
              <Text style={styles.text}>{text}</Text>
            </View>
          ))}
          {offered && (
            <Text style={styles.note}>
              {unsaved === null
                ? "OK restarts the app. Messages you have not sent stay."
                : `Something in ${unsaved} is not saved yet. Tap Later and save it. The app updates the next time it starts.`}
            </Text>
          )}
          {unsaved === null && (
            <Pressable accessibilityRole="button" style={styles.ok} onPress={offered ? restart : close}>
              <Text style={styles.okText}>OK</Text>
            </Pressable>
          )}
          {offered && (
            <Pressable accessibilityRole="button" style={styles.later} onPress={close}>
              <Text style={styles.laterText}>Later</Text>
            </Pressable>
          )}
        </View>
      </View>
    </Modal>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    version: { color: colors.dim, fontSize: 13, marginTop: 16 },
    shade: { flex: 1, alignItems: "center", justifyContent: "center", padding: 24, backgroundColor: "rgba(0,0,0,0.6)" },
    window: { width: "100%", maxWidth: 420, padding: 20, gap: 10, borderRadius: 16, backgroundColor: colors.raised },
    title: { color: colors.text, fontSize: 20, fontWeight: "600" },
    item: { flexDirection: "row", gap: 8 },
    bullet: { color: colors.brand, fontSize: 16, lineHeight: 22 },
    text: { flex: 1, color: colors.text, fontSize: 16, lineHeight: 22 },
    note: { color: colors.dim, fontSize: 14, lineHeight: 20 },
    ok: {
      alignItems: "center",
      justifyContent: "center",
      minHeight: 44,
      marginTop: 10,
      borderRadius: 8,
      backgroundColor: colors.brand,
    },
    okText: { color: colors.onBrand, fontSize: 16, fontWeight: "600" },
    later: { alignItems: "center", justifyContent: "center", minHeight: 44 },
    laterText: { color: colors.dim, fontSize: 16 },
  });
