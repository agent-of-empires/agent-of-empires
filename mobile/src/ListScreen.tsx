import { ScrollView, Text, View } from "react-native";
import type { SentList } from "./listLink.ts";
import { Head } from "./MacPanel";
import { Button, makeStyles } from "./ScanScreen";
import type { Server } from "./servers.ts";
import { useStyles } from "./theme.ts";
import { useAdding } from "./useAdding.ts";

/** A list that another device sent, every address before anything is added. */
export function ListScreen(props: {
  list: Extract<SentList, { ok: true }>;
  onAdd: (servers: Server[], left: AbortSignal) => Promise<null>;
  onCancel: () => void;
  onClose: () => void;
  onDone: () => void;
}) {
  const styles = useStyles(makeStyles);
  const { add, known, refused } = props.list;
  const { adding, run } = useAdding();
  const several = add.length > 1;
  const title = several
    ? `Add these ${add.length} servers?`
    : add.length > 0
      ? "Add this server?"
      : refused.length > 0
        ? "Not added"
        : "Nothing to add";
  return (
    <ScrollView style={styles.scroll} contentContainerStyle={styles.page}>
      <Head title={title} onBack={add.length > 0 ? props.onCancel : props.onDone} onClose={props.onClose} />
      {add.map((server) => (
        <Entry key={server.origin} name={server.name} address={new URL(server.origin).host} />
      ))}
      {add.length > 0 && (
        <Text style={styles.text}>{several ? "You sign in to each of them once." : "You sign in to it once."}</Text>
      )}
      {known.length > 0 && (
        <Text style={styles.text}>In your list: {known.map((server) => server.name).join(", ")}</Text>
      )}
      {refused.map(({ address, why }) => (
        <View key={address}>
          <Text style={styles.address}>{address}</Text>
          <Text style={styles.warning}>{why}</Text>
        </View>
      ))}
      {add.length > 0 ? (
        <>
          <Button
            main
            label={adding ? "Looking for aoe…" : several ? `Add ${add.length} servers` : "Add server"}
            onPress={() => void run((left) => props.onAdd(add, left))}
          />
          <Button label="Cancel" onPress={props.onCancel} />
        </>
      ) : (
        <Button main label="Done" onPress={props.onDone} />
      )}
    </ScrollView>
  );
}

function Entry({ name, address }: { name: string; address: string }) {
  const styles = useStyles(makeStyles);
  return (
    <View>
      <Text style={styles.address}>{address}</Text>
      {name !== address && <Text style={styles.text}>{name}</Text>}
    </View>
  );
}
