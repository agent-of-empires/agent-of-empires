import { requireNativeModule, requireNativeView } from "expo";
import type { NativeSyntheticEvent, ViewProps } from "react-native";
import { onMac } from "./mac.ts";

export interface MacCameraInfo {
  id: string;
  name: string;
}

export interface MacCameraProps extends ViewProps {
  /** Null lets the view choose, the Mac's own camera first. */
  camera: string | null;
  onCameras: (event: NativeSyntheticEvent<{ cameras: MacCameraInfo[]; current?: string | null }>) => void;
  onScanned: (event: NativeSyntheticEvent<{ data: string }>) => void;
  onFailed: () => void;
}

/** A camera view that knows the cameras of a Mac by name, where expo-camera takes the iPhone's. Null on a phone, and in a
 *  build from before it (modules/aoe-mac). */
export const MacCamera =
  onMac && requireNativeModule<{ hasCamera?: boolean }>("AoeMac").hasCamera
    ? requireNativeView<MacCameraProps>("AoeMac")
    : null;
