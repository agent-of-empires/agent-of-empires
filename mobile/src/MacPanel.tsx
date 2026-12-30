import { requireNativeModule, requireNativeView } from "expo";
import type { ReactNode } from "react";
import { Pressable, StyleSheet, Text, View, type ViewProps } from "react-native";
import { onMac } from "./mac.ts";
import { useStyles, type Colors } from "./theme.ts";

/** Hears Esc. Missing in a build from before it. */
const EscapeView =
  onMac && requireNativeModule<{ hasEscape?: boolean }>("AoeMac").hasEscape
    ? requireNativeView<ViewProps & { onEscape: () => void }>("AoeMac", "EscapeView")
    : null;

/** Lies over the pages: on a Mac a panel in the middle of the window, else the whole screen. */
export function Cover({
  onClose,
  onBeside,
  children,
}: {
  onClose: () => void;
  /** A click beside the panel. Without it nothing happens, as typed text would be lost. */
  onBeside?: () => void;
  children: ReactNode;
}) {
  const styles = useStyles(makeStyles);
  if (!onMac) return <View style={[StyleSheet.absoluteFill, styles.cover]}>{children}</View>;
  const panel = (
    <>
      {onBeside && <Pressable accessible={false} style={StyleSheet.absoluteFill} onPress={onBeside} />}
      <View style={styles.panel}>{children}</View>
    </>
  );
  return (
    <View accessibilityViewIsModal style={[StyleSheet.absoluteFill, styles.around]}>
      {EscapeView ? (
        <EscapeView style={styles.middle} onEscape={onClose}>
          {panel}
        </EscapeView>
      ) : (
        <View style={styles.middle}>{panel}</View>
      )}
    </View>
  );
}

/** The title, on a Mac between the two ways out. */
export function Head({ title, onBack, onClose }: { title: string; onBack?: () => void; onClose: () => void }) {
  const styles = useStyles(makeStyles);
  const text = (
    <Text accessibilityRole="header" style={[styles.title, onMac && styles.grow]}>
      {title}
    </Text>
  );
  if (!onMac) return text;
  return (
    <View style={styles.head}>
      {onBack && (
        <Pressable accessibilityRole="button" accessibilityLabel="Back" style={styles.way} onPress={onBack}>
          <Text style={styles.sign}>‹</Text>
        </Pressable>
      )}
      {text}
      <Pressable accessibilityRole="button" accessibilityLabel="Close" style={styles.way} onPress={onClose}>
        <Text style={styles.sign}>✕</Text>
      </Pressable>
    </View>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    cover: { zIndex: 3, backgroundColor: colors.surface },
    around: { zIndex: 3, backgroundColor: "rgba(0,0,0,0.6)" },
    middle: { flex: 1, alignItems: "center", justifyContent: "center", padding: 16 },
    panel: {
      width: "100%",
      maxWidth: 560,
      maxHeight: "100%",
      borderRadius: 24,
      overflow: "hidden",
      backgroundColor: colors.sheet,
    },
    head: { flexDirection: "row", alignItems: "center", gap: 12 },
    way: {
      width: 40,
      height: 40,
      borderRadius: 20,
      alignItems: "center",
      justifyContent: "center",
      backgroundColor: colors.line,
    },
    sign: { color: colors.text, fontSize: 16 },
    title: { color: colors.text, fontSize: 20, fontWeight: "600" },
    grow: { flex: 1 },
  });
