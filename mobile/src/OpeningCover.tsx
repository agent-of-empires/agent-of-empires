import { useContext, useEffect, useState } from "react";
import { ActivityIndicator, StyleSheet, Text, View } from "react-native";
import { SIGN_AFTER_MS } from "./opening.ts";
import { ColorsContext } from "./theme.ts";

/** Lies over a page until it is ready: only the theme's background at first, then which server opens. */
export function Opening({ name }: { name: string }) {
  const colors = useContext(ColorsContext);
  const [long, setLong] = useState(false);
  useEffect(() => {
    const timer = setTimeout(() => setLong(true), SIGN_AFTER_MS);
    return () => clearTimeout(timer);
  }, []);
  return (
    <View
      accessible // One element with one label, so the text is not read a second time.
      accessibilityRole="progressbar"
      accessibilityLabel={`Opening ${name}`}
      style={[StyleSheet.absoluteFill, styles.cover, { backgroundColor: colors.surface }]}
    >
      {long && (
        <>
          <ActivityIndicator color={colors.dim} />
          <Text style={[styles.text, { color: colors.dim }]} numberOfLines={2}>
            Opening {name}
          </Text>
        </>
      )}
    </View>
  );
}

const styles = StyleSheet.create({
  cover: { zIndex: 3, alignItems: "center", justifyContent: "center", gap: 12, paddingHorizontal: 32 },
  text: { fontSize: 15, textAlign: "center", maxWidth: 480 },
});
