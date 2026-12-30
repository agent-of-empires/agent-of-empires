import AsyncStorage from "@react-native-async-storage/async-storage";
import { createContext, use, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { StyleSheet, View } from "react-native";
import { onMac, onSizeMenu, showSizeMenu } from "./mac.ts";
import { countOnce, nextSize, readStoredSize, scaleOf, type SizeSource, type SizeStep } from "./size.ts";

const STORAGE_KEY = "size";

interface Size {
  /** 1 is as large as in Safari. */
  size: number;
  change: (by: SizeStep, from: SizeSource) => void;
}

/** Null anywhere but on a Mac: a phone and an iPad have their own text sizes. */
export const SizeContext = createContext<Size | null>(null);

export function SizeProvider({ children }: { children: ReactNode }) {
  const [size, setSize] = useState(1);
  const picked = useRef(false);
  useEffect(() => {
    if (onMac)
      void AsyncStorage.getItem(STORAGE_KEY).then(
        (stored) => picked.current || setSize(readStoredSize(stored)),
        () => {},
      );
  }, []);
  const [counts] = useState(countOnce);
  const change = useCallback(
    (by: SizeStep, from: SizeSource) => {
      const next = nextSize(size, by);
      // A step that changes nothing must not keep the other source from being heard.
      if (next === size || !counts(from)) return;
      picked.current = true;
      setSize(next);
      void AsyncStorage.setItem(STORAGE_KEY, String(next)).catch(() => {});
    },
    [size, counts],
  );
  useEffect(() => onSizeMenu((by) => change(by, "menu")), [change]);
  useEffect(() => showSizeMenu(size), [size]);
  const value = useMemo<Size>(() => ({ size, change }), [size, change]);
  return onMac ? <SizeContext value={value}>{children}</SizeContext> : children;
}

/** Draws what is in it larger, in as much less room, so that a page takes it for a smaller window. Each window of the app
 *  needs its own. */
export function Sized({ children }: { children: ReactNode }) {
  const chosen = use(SizeContext);
  const [room, setRoom] = useState<{ width: number; height: number } | null>(null);
  if (!chosen) return children;
  const scale = scaleOf(chosen.size);
  return (
    <View style={styles.room} onLayout={(event) => setRoom(event.nativeEvent.layout)}>
      {room && (
        <View
          style={[styles.inside, { width: room.width / scale, height: room.height / scale, transform: [{ scale }] }]}
        >
          {children}
        </View>
      )}
    </View>
  );
}

const styles = StyleSheet.create({
  room: { flex: 1, overflow: "hidden" },
  inside: { position: "absolute", left: 0, top: 0, transformOrigin: "left top" },
});
