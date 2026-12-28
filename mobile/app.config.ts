import type { ConfigContext, ExpoConfig } from "expo/config";
import { NEWS, VERSION } from "./src/version.ts";

/** Goes along with an update, so the version before it can say what is new. Read by `readNews`. */
export default ({ config }: ConfigContext): ExpoConfig => ({
  ...(config as ExpoConfig),
  extra: { ...config.extra, update: { version: VERSION, news: NEWS } },
});
