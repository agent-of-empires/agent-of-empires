import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { ConfigContext, ExpoConfig } from "expo/config";
import { withDangerousMod } from "expo/config-plugins";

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

export default ({ config }: ConfigContext): ExpoConfig => withDarkStart(config as ExpoConfig);
