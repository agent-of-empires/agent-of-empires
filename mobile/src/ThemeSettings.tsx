import { useEffect, useRef, useState } from "react";
import { Pressable, StyleSheet, Switch, Text, useWindowDimensions, View } from "react-native";
import type { Server } from "./servers.ts";
import { Initial } from "./ServerSheet";
import {
  chooseHow,
  isBuiltin,
  isSame,
  lookOf,
  mergeThemes,
  pickTheme,
  renewPicks,
  switchTheme,
  themeTitle,
  type AppTheme,
  type Choice,
  type PageTheme,
  type Theming,
} from "./sharedTheme.ts";
import { useStyles, type Colors, type Look } from "./theme.ts";

type Slot = "one" | "light" | "dark";

/** One theme over the servers' pages, or each server's own. */
export function ThemeSettings(props: {
  servers: readonly Server[];
  theming: Theming;
  /** Of the page in front. */
  look: Look;
  onTheming: (theming: Theming) => void;
  /** Calls back for each server as it answers. */
  list: (found: (themes: AppTheme[]) => void) => Promise<unknown>;
}) {
  const styles = useStyles(makeStyles);
  const { theming } = props;
  const [found, setFound] = useState<AppTheme[]>([]);
  const [asking, setAsking] = useState(true);
  const latest = useRef(props);
  useEffect(() => {
    latest.current = props;
  });
  useEffect(() => {
    let here = true;
    const add = (themes: AppTheme[]) => {
      if (!here) return;
      setFound((all) => [...all, ...themes]);
      const { theming: now, onTheming: save } = latest.current;
      const renewed = renewPicks(now, themes);
      if (renewed === now) return;
      // Two servers can answer before the next render.
      latest.current = { ...latest.current, theming: renewed };
      save(renewed);
    };
    void latest.current.list(add).then(() => here && setAsking(false));
    return () => {
      here = false;
    };
  }, []);

  // The picks too, whose server may be away.
  const picks = [theming.one, theming.light, theming.dark].filter((pick) => pick !== null);
  // A pick of a server's own theme keeps that server, also when another one has the same.
  const themes = mergeThemes([...found, ...picks]).map((c) => ({
    ...c,
    ...picks.find((pick) => !isBuiltin(pick.theme) && isSame(pick, c)),
  }));

  const how = (value: Theming["how"], label: string) => {
    const checked = theming.how === value;
    const next = chooseHow(theming, value, themes, props.look);
    const disabled = !checked && !next;
    return (
      <Pressable
        accessibilityRole="radio"
        accessibilityState={{ checked, disabled }}
        disabled={disabled}
        style={[styles.row, disabled && styles.off]}
        onPress={() => next && props.onTheming(next)}
      >
        <View style={[styles.radio, checked && styles.radioOn]} />
        <Text style={styles.name}>{label}</Text>
      </Pressable>
    );
  };

  const choice = (slot: Slot, title: string, shown: readonly Choice[]) => (
    <>
      <Text style={styles.section}>{title}</Text>
      <View accessibilityRole="radiogroup" accessibilityLabel={title} style={styles.grid}>
        {shown.map((choice, i) => (
          <Sample
            // The pick and what its server has now can both be here, under one name.
            key={i}
            label={themeTitle(choice, props.servers, choice.own)}
            theme={choice.theme}
            checked={isSame(choice, theming[slot])}
            onPress={() => props.onTheming(pickTheme(theming, slot, choice))}
          />
        ))}
      </View>
    </>
  );

  return (
    <>
      <View accessibilityRole="radiogroup" style={styles.card}>
        {how("each", "Each server's own")}
        {how("one", "One theme")}
        {how("phone", "One for light, one for dark")}
      </View>
      {themes.length === 0 && (
        <Text style={styles.note}>
          {asking ? "Asking your servers for their themes…" : "Sign in to a server to see its themes."}
        </Text>
      )}
      {theming.how === "one" && choice("one", "Theme", themes)}
      {theming.how === "phone" && (
        <>
          {(["light", "dark"] as const).map((side) => (
            <View key={side}>
              {choice(
                side,
                `When the phone is ${side}`,
                themes.filter(({ theme }) => theme.appearance === side),
              )}
            </View>
          ))}
        </>
      )}
      {theming.how !== "each" && props.servers.length > 1 && (
        <>
          <Text style={styles.section}>Use it on</Text>
          <View style={[styles.card, styles.first]}>
            {props.servers.map(({ origin, name }) => (
              <View key={origin} style={styles.row}>
                <Initial name={name} />
                <Text style={styles.name} numberOfLines={2}>
                  {name}
                </Text>
                <Switch
                  accessibilityLabel={`Use it on ${name}`}
                  value={!theming.off.includes(origin)}
                  onValueChange={(on) => props.onTheming(switchTheme(theming, origin, on))}
                  // React Native puts it at the top of its row on iOS.
                  style={styles.switch}
                  trackColor={{ true: styles.radioOn.borderColor }}
                />
              </View>
            ))}
          </View>
          <Text style={styles.note}>
            A server that is switched off shows its own theme. This page has the colors of the server you came from.
          </Text>
        </>
      )}
      {theming.how !== "each" && (
        <Text style={styles.note}>
          Only in this app. Your servers keep their own themes, for browsers and the terminal app. A theme from a server
          lets that server choose the colors.
        </Text>
      )}
    </>
  );
}

/** A small page in the theme's own colors. */
function Sample(props: { label: string; theme: PageTheme; checked: boolean; onPress: () => void }) {
  const styles = useStyles(makeStyles);
  const { width, fontScale } = useWindowDimensions();
  // Fewer in a row with large text, which would break the names inside a word.
  const inRow = Math.min(3, Math.max(1, Math.floor(width / (100 * fontScale))));
  const look = lookOf(props.theme);
  if (!look) return null;
  const { surface, raised, line, text, dim, brand } = look.colors;
  return (
    <Pressable
      accessibilityRole="radio"
      accessibilityLabel={props.label}
      accessibilityState={{ checked: props.checked }}
      style={[styles.cell, { width: `${100 / inRow}%` }]}
      onPress={props.onPress}
    >
      <View style={[styles.ring, props.checked && styles.ringOn]}>
        <View style={[styles.sample, { backgroundColor: surface, borderColor: line }]}>
          <View style={[styles.long, { backgroundColor: text }]} />
          <View style={[styles.short, { backgroundColor: dim }]} />
          <View style={[styles.box, { backgroundColor: raised }]}>
            <View style={[styles.dot, { backgroundColor: brand }]} />
          </View>
        </View>
      </View>
      <Text style={[styles.label, props.checked && styles.labelOn]} numberOfLines={3}>
        {props.label}
      </Text>
    </Pressable>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    section: { color: colors.dim, fontSize: 13, fontWeight: "600", marginTop: 16, marginBottom: 8, marginLeft: 4 },
    card: { marginTop: 16, paddingHorizontal: 14, borderRadius: 14, backgroundColor: colors.raised },
    first: { marginTop: 0 },
    switch: { alignSelf: "center" },
    row: { flexDirection: "row", alignItems: "center", gap: 12, minHeight: 56, paddingVertical: 8 },
    off: { opacity: 0.5 },
    name: { flex: 1, color: colors.text, fontSize: 16 },
    note: { color: colors.dim, fontSize: 13, marginTop: 16, marginHorizontal: 4 },
    radio: { width: 22, height: 22, borderRadius: 11, borderWidth: 2, borderColor: colors.dim },
    radioOn: { borderWidth: 7, borderColor: colors.brand },
    grid: { flexDirection: "row", flexWrap: "wrap", rowGap: 12 },
    cell: { alignItems: "center", paddingHorizontal: 4 },
    ring: { alignSelf: "stretch", padding: 2, borderRadius: 14, borderWidth: 2, borderColor: "transparent" },
    ringOn: { borderColor: colors.brand },
    sample: { height: 72, padding: 8, gap: 5, borderRadius: 10, borderWidth: 1 },
    long: { width: "75%", height: 5, borderRadius: 3 },
    short: { width: "50%", height: 5, borderRadius: 3 },
    box: { flex: 1, alignItems: "flex-end", justifyContent: "center", paddingHorizontal: 6, borderRadius: 6 },
    dot: { width: 18, height: 10, borderRadius: 5 },
    label: { marginTop: 4, color: colors.dim, fontSize: 13, textAlign: "center" },
    labelOn: { color: colors.text, fontWeight: "600" },
  });
