import { copyFileSync } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { ConfigContext, ExpoConfig } from "expo/config";
import { withDangerousMod, withPodfile } from "expo/config-plugins";

const PUSH_PACKAGES = ["aoe-push", "expo-notifications", "expo-application"];
/** It adds the notification part to the project; its own native code is for widgets. */
const NEVER_LINKED = ["@bacons/apple-targets"];

const SHARED = ["PushKeys.swift", "PushCount.swift", "PushActions.swift", "PushStore.swift"];

/** The app's files that its notification part needs as well. It is built apart from the app's packages. */
function shareSources(root: string) {
  for (const file of SHARED) {
    copyFileSync(join(root, "modules/aoe-push/ios", file), join(root, "targets/aoe-push", file));
  }
}

/** Alone in the list, so iOS keeps new entries here, where the notification part finds them. */
const sharedKeychain = (config: ExpoConfig) => `$(AppIdentifierPrefix)${config.ios?.bundleIdentifier}.push`;

function leaveOut(config: ExpoConfig, packages: string[]): ExpoConfig {
  return withPodfile(config, (mod) => {
    const line = "use_expo_modules!";
    // With the list of an earlier prebuild, when it runs without --clean.
    const parts = mod.modResults.contents.split(/use_expo_modules!(?:\(exclude: .*\))?\n/);
    if (parts.length !== 2) throw new Error(`Expected one "${line}" in the Podfile.`);
    mod.modResults.contents = parts.join(`${line}(exclude: ${JSON.stringify(packages)})\n`);
    return mod;
  });
}

/**
 * Keeps the start screen black. Expo's has the color of the phone's light or dark, and it can't know the theme.
 */
const withDarkStart = (config: ExpoConfig): ExpoConfig =>
  withDangerousMod(config, [
    "ios",
    async (mod) => {
      const { platformProjectRoot, projectName } = mod.modRequest;
      const file = join(platformProjectRoot, projectName!, "SplashScreen.storyboard");
      const color = /<color key="backgroundColor" [^>]*\/>/;
      const screen = await readFile(file, "utf8");
      if (!color.test(screen)) throw new Error(`No background color in ${file}`);
      const black = `<color key="backgroundColor" red="0" green="0" blue="0" alpha="1" colorSpace="custom" customColorSpace="sRGB"/>`;
      await writeFile(file, screen.replace(color, black));
      return mod;
    },
  ]);

/**
 * Notifications go in when the app has a project at Expo, which sends them. They need the paid Apple account: with a
 * free one, an app that asks for them cannot be signed. AOE_PUSH=0 leaves them out all the same.
 */
export default ({ config, projectRoot }: ConfigContext): ExpoConfig => {
  const push = !!config.extra?.eas?.projectId && process.env.AOE_PUSH !== "0";
  const plugins: ExpoConfig["plugins"] = [
    ...(config.plugins ?? []),
    // Named in both builds: Expo runs it by itself for an installed package, and then asks for notifications.
    ["expo-notifications", { enableRemoteNotifications: push, enableBackgroundRemoteNotifications: push }],
  ];
  const base: ExpoConfig = {
    ...(config as ExpoConfig),
    plugins,
  };
  if (!push) return withDarkStart(leaveOut(base, [...NEVER_LINKED, ...PUSH_PACKAGES]));
  shareSources(projectRoot);
  const ios = {
    ...base.ios,
    infoPlist: { ...base.ios?.infoPlist, AoePush: true },
    entitlements: { ...base.ios?.entitlements, "keychain-access-groups": [sharedKeychain(base)] },
  };
  return withDarkStart(leaveOut({ ...base, plugins: [...plugins, "@bacons/apple-targets"], ios }, NEVER_LINKED));
};
