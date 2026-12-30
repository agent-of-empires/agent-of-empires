import { useEffect, useState } from "react";
import { Pressable, StyleSheet, Switch, Text, View } from "react-native";
import type { Server } from "./servers.ts";
import { Initial } from "./ServerSheet";
import {
  allowSpeech,
  chooseServer,
  describeSpeech,
  sharesTo,
  switchServer,
  type OwnSpeech,
  type Problem,
  type Sharing,
} from "./speech.ts";
import { useStyles, type Colors } from "./theme.ts";

type Seen = OwnSpeech | Problem;

/** Which server turns speech into text, and for which others it does it too. */
export function SpeechSettings(props: {
  servers: readonly Server[];
  sharing: Sharing;
  onSharing: (sharing: Sharing) => void;
  look: (origin: string) => Promise<Seen>;
}) {
  const styles = useStyles(makeStyles);
  const { servers, sharing, onSharing, look } = props;
  const [seen, setSeen] = useState<Record<string, Seen>>({});
  const origins = servers.map((s) => s.origin).join(" ");
  useEffect(() => {
    let here = true;
    for (const origin of origins.split(" ")) {
      void look(origin).then((speech) => here && setSeen((all) => ({ ...all, [origin]: speech })));
    }
    return () => {
      here = false;
    };
  }, [origins, look]);

  const chosen = servers.find((s) => s.origin === sharing.from);
  const speech = (origin: string | null) => {
    const own = seen[origin ?? ""];
    return typeof own === "object" ? own : null;
  };
  const used = speech(sharing.from);
  const choice = (origin: string | null, label: string, detail?: string) => {
    const selected = sharing.from === origin;
    // Nothing to share there. A server that is only away can still be chosen.
    const disabled = !selected && origin !== null && ["not-set-up", "refused", "old"].includes(String(seen[origin]));
    return (
      <Pressable
        key={origin}
        accessibilityRole="radio"
        accessibilityState={{ checked: selected, disabled }}
        disabled={disabled}
        style={[styles.row, disabled && styles.off]}
        onPress={() => onSharing(chooseServer(sharing, origin, speech(origin)?.by ?? null))}
      >
        <View style={[styles.radio, selected && styles.radioOn]} />
        <View style={styles.grow}>
          <Text style={styles.name} numberOfLines={2}>
            {label}
          </Text>
          {detail && (
            <Text style={styles.detail} numberOfLines={1}>
              {detail}
            </Text>
          )}
        </View>
      </Pressable>
    );
  };

  return (
    <>
      <Text style={styles.section}>Who turns your speech into text?</Text>
      <View accessibilityRole="radiogroup" style={styles.card}>
        {choice(null, "Each server's own")}
        {servers.map(({ origin, name }) => choice(origin, `${name}, for others too`, describeSpeech(seen[origin])))}
      </View>
      <Text style={styles.note}>
        Choose only a server you trust: its text goes to your agents and terminals, with Stop and send before you read
        it.
      </Text>
      {chosen && used && used.by !== sharing.by && (
        <View style={[styles.card, styles.ask]}>
          <Text style={styles.name}>{chosen.name} uses something you have not allowed yet:</Text>
          <Text style={styles.name} numberOfLines={2}>
            {describeSpeech(used)}
          </Text>
          <Pressable
            accessibilityRole="button"
            style={styles.allow}
            onPress={() => onSharing(allowSpeech(sharing, used.by))}
          >
            <Text style={styles.allowText}>Allow</Text>
          </Pressable>
        </View>
      )}
      {chosen && (
        <>
          <Text style={styles.section}>Use {chosen.name} on</Text>
          <View style={styles.card}>
            {servers
              .filter((s) => s !== chosen)
              .map(({ origin, name }) => (
                <View key={origin} style={styles.row}>
                  <Initial name={name} />
                  <View style={styles.grow}>
                    <Text style={styles.name} numberOfLines={2}>
                      {name}
                    </Text>
                    <Text style={styles.detail} numberOfLines={1}>
                      {describeSpeech(seen[origin])}
                    </Text>
                  </View>
                  <Switch
                    accessibilityLabel={`Use ${chosen.name} on ${name}`}
                    value={sharesTo(sharing, origin)}
                    onValueChange={(on) => onSharing(switchServer(sharing, origin, on))}
                    // React Native puts it at the top of its row on iOS.
                    style={styles.switch}
                    trackColor={{ true: styles.radioOn.borderColor }}
                  />
                </View>
              ))}
          </View>
          <Text style={styles.note}>
            What you say on a server that is switched on goes to {chosen.name}, and the text comes back. {chosen.name}{" "}
            must be on, and you must be signed in there in this app. The other servers can learn words from My words on{" "}
            {chosen.name}.
          </Text>
          <Text style={styles.note}>
            The key stays on {chosen.name}. The other servers keep their own setup, which browsers go on using. Change
            on a server's own Speech page changes that setup, not this one.
          </Text>
        </>
      )}
    </>
  );
}

const makeStyles = (colors: Colors) =>
  StyleSheet.create({
    section: { color: colors.dim, fontSize: 13, fontWeight: "600", marginTop: 16, marginBottom: 8, marginLeft: 4 },
    card: { paddingHorizontal: 14, borderRadius: 14, backgroundColor: colors.raised },
    row: { flexDirection: "row", alignItems: "center", gap: 12, minHeight: 60, paddingVertical: 8 },
    off: { opacity: 0.5 },
    grow: { flex: 1 },
    name: { color: colors.text, fontSize: 16 },
    detail: { color: colors.dim, fontSize: 13 },
    note: { color: colors.dim, fontSize: 13, marginTop: 12, marginHorizontal: 4 },
    switch: { alignSelf: "center" },
    ask: { marginTop: 12, paddingTop: 14, gap: 2 },
    allow: { minHeight: 44, justifyContent: "center", alignSelf: "flex-start" },
    allowText: { color: colors.link, fontSize: 16, fontWeight: "600" },
    radio: { width: 22, height: 22, borderRadius: 11, borderWidth: 2, borderColor: colors.dim },
    radioOn: { borderWidth: 7, borderColor: colors.brand },
  });
