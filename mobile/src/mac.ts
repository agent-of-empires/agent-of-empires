import { requireNativeModule } from "expo";
import { microphoneName } from "./macPage.ts";
import { canStep, type SizeStep } from "./size.ts";

const native = requireNativeModule<{
  onMac: boolean;
  setWindowTitle: (title: string) => Promise<void>;
  clearServer: (origin: string, others: string[]) => Promise<boolean>;
  coverPages: (covered: boolean) => Promise<void>;
  forgetMicrophone: (server: string) => Promise<void>;
  showSizeMenu: (larger: boolean, smaller: boolean) => Promise<void>;
  addListener: (name: "onSize", heard: (event: { by: SizeStep }) => void) => { remove: () => void };
}>("AoeMac");

/** Whether the iPhone app runs on a Mac. False on iPhone and iPad. */
export const onMac: boolean = native.onMac;

/** Sets the title of the Mac's window. Does nothing elsewhere. */
export function setWindowTitle(title: string): void {
  if (onMac) void native.setWindowTitle(title).catch(() => {});
}

/** Whether something of the app lies over the pages. A recording on a Mac ends then, as its Stop is covered. */
export function coverPages(covered: boolean): void {
  if (onMac) void native.coverPages(covered).catch(() => {});
}

/** Forgets what a server's page stored: its sign-in, drafts and caches. Says whether none of that is left. For a server
 *  whose page is gone. */
export const clearServer = (origin: string, others: string[]): Promise<boolean> =>
  native.clearServer(origin, others).catch(() => false);

/** A server that was removed asks again before it uses the microphone, on every device. */
export function forgetMicrophone(origin: string): void {
  void native.forgetMicrophone(microphoneName(origin)).catch(() => {});
}

/** Shows the size in the menu bar of the Mac. What is picked there, or with its keys, comes to `onSizeMenu`. */
export function showSizeMenu(size: number): void {
  if (onMac) void native.showSizeMenu(canStep(size, 1), canStep(size, -1)).catch(() => {});
}

export function onSizeMenu(picked: (by: SizeStep) => void): () => void {
  if (!onMac) return () => {};
  const listener = native.addListener("onSize", ({ by }) => picked(by));
  return () => listener.remove();
}
