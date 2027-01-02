import { requireOptionalNativeModule } from "expo";
import type { NotificationResponse } from "expo-notifications";
import { onlyNewTaps, resolveAction, type ActionTapped, type PushPhone, type Tapped } from "./pushCalls.ts";

interface AoePush extends Pick<PushPhone, "load" | "create" | "rename" | "forget" | "clearCount" | "setCount"> {
  /** Whether the build may get notifications (app.config.ts). */
  enabled: boolean;
  /** Which computer sent it, and the address inside, read again from the encrypted message: anyone who learns the
   *  phone's address with Expo could send the rest. */
  open(data: object): Promise<Tapped | null>;
  /** The signed capability for the choice the user pressed, read from the same encrypted message. */
  action(data: object, identifier: string): Promise<ActionTapped | null>;
}

const native = requireOptionalNativeModule<AoePush>("AoePush");

/** Loaded only here, as a build without notifications does not contain it. */
const expo = () => require("expo-notifications") as typeof import("expo-notifications");

/** Null in a build without notifications; the dashboard is then not told about them. */
export const push = native?.enabled ? makePush(native) : null;

function makePush(native: AoePush) {
  const phone: PushPhone = {
    permission: async (ask) => {
      const { granted, canAskAgain } = await (ask ? expo().requestPermissionsAsync() : expo().getPermissionsAsync());
      return granted ? "granted" : canAskAgain ? "default" : "denied";
    },
    token: async () => (await expo().getExpoPushTokenAsync()).data,
    load: (origin) => native.load(origin),
    create: (origin, endpoint, name) => native.create(origin, endpoint, name),
    rename: (origin, name) => native.rename(origin, name),
    forget: (origin) => native.forget(origin),
    clearCount: (origin) => native.clearCount(origin),
    setCount: (origin, badge, badgeAt) => native.setCount(origin, badge, badgeAt),
  };
  /** Calls back for the tap that started the app, and for every later one. */
  const isNew = onlyNewTaps();
  const onTap = (tapped: (from: Tapped) => void) => {
    const { addNotificationResponseReceivedListener, clearLastNotificationResponse, getLastNotificationResponse } =
      expo();
    const open = ({ notification, actionIdentifier, userText }: NotificationResponse) => {
      clearLastNotificationResponse();
      if (!isNew(notification)) return;
      const data = notification.request.content.data ?? {};
      if (actionIdentifier === expo().DEFAULT_ACTION_IDENTIFIER) {
        native
          .open(data)
          .then((from) => from && tapped(from))
          .catch(() => {});
        return;
      }
      native
        .action(data, actionIdentifier)
        .then(async (action) => {
          if (!action) return;
          if (await resolveAction(action, userText)) return;
          tapped({ origin: action.origin, url: action.url });
        })
        .catch(() => {});
    };
    const later = addNotificationResponseReceivedListener(open);
    const first = getLastNotificationResponse();
    if (first) open(first);
    return () => later.remove();
  };
  // iOS shows nothing while the app is open, unless told to. aoe holds back what the page in front says itself.
  expo().setNotificationHandler({
    handleNotification: async ({ request }) => {
      const opened = (await native.open(request.content.data ?? {}).catch(() => null)) !== null;
      return { shouldShowBanner: opened, shouldShowList: opened, shouldPlaySound: opened, shouldSetBadge: opened };
    },
  });
  return { phone, onTap };
}
