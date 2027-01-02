/// <reference types="vitest/config" />
import { defineConfig, loadEnv } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { codecovVitePlugin } from "@codecov/vite-plugin";
import { iconNames } from "lucide-react/dynamic";

export const SESSION_WS_PROXY = "^/sessions/.+/(?:ws|live-ws)(?:\\?.*)?$";

// Files that fail in a VM pool: most replace `window.location`, which its jsdom locks;
// the last two need `using` disposal and Node's `registerHooks`.
const forkTests = [
  "src/components/__tests__/DisconnectBanner.test.tsx",
  "src/components/__tests__/ReplacedBinaryBanner.test.tsx",
  "src/components/__tests__/SessionRowTriage.test.tsx",
  "src/hooks/useFocusMode.test.tsx",
  "src/hooks/usePushSubscription.test.ts",
  "src/lib/__tests__/sessionRoute.test.ts",
  "src/lib/logger.test.ts",
  "src/components/__tests__/LiveTerminalView.restart.test.tsx",
  "src/viteConfig.test.ts",
];

export default defineConfig(({ mode, command }) => {
  const env = loadEnv(mode, process.cwd(), "");

  const collectCoverage = env.AOE_COVERAGE === "1";

  const enableBundleAnalysis = command === "build" && !collectCoverage && !!env.CODECOV_TOKEN;

  // VITE_PROXY points `npm run dev` at a running `aoe serve`; read here only so it isn't bundled.
  const httpTarget = (() => {
    const raw = env.VITE_PROXY?.trim();
    if (!raw) return null;
    return /^https?:\/\//.test(raw) ? raw : `http://${raw}`;
  })();

  const proxy = httpTarget
    ? {
        "/api": { target: httpTarget, ws: true, changeOrigin: true },
        "/plugin-icons": { target: httpTarget, changeOrigin: true },
        [SESSION_WS_PROXY]: {
          target: httpTarget.replace(/^http/, "ws"),
          ws: true,
          changeOrigin: true,
        },
      }
    : undefined;

  return {
    // Keep synchronous plugin icon validation without shipping the eager dynamic import registry.
    define: { __AOE_LUCIDE_ICON_NAMES__: JSON.stringify(iconNames) },
    server: { proxy },
    // ES workers can code-split, so Shiki grammars load as lazy chunks instead of one inlined IIFE.
    worker: { format: "es" },
    plugins: [
      react(),
      tailwindcss(),
      // Must come last so it sees the final bundle.
      codecovVitePlugin({
        enableBundleAnalysis,
        bundleName: "agent-of-empires-web",
        uploadToken: env.CODECOV_TOKEN,
        gitService: "github",
      }),
    ],
    build: {
      outDir: "dist",
      emptyOutDir: true,
      chunkSizeWarningLimit: 1500,
      // V8 cannot attribute some minified expressions to their source lines.
      minify: collectCoverage ? false : undefined,
      // External maps by default: inline maps slow every Playwright navigation.
      // The live suite opts into inline because `aoe serve` embeds dist/ and serves no .map files.
      sourcemap: collectCoverage ? (env.AOE_COVERAGE_INLINE_SOURCEMAP === "1" ? "inline" : true) : false,
    },
    test: {
      // Each file still gets a fresh VM context; workers reuse the loaded jsdom until this limit.
      vmMemoryLimit: "1GiB",
      projects: [
        {
          test: {
            name: "vm",
            pool: "vmForks",
            include: ["src/**/*.{test,spec}.{ts,tsx}", "tests/helpers/**/*.test.ts"],
            exclude: forkTests,
            typecheck: {
              enabled: true,
              include: ["src/**/*.types.test.ts"],
              tsconfig: "./tsconfig.vitest.json",
            },
          },
        },
        { test: { name: "forks", pool: "forks", include: forkTests } },
      ],
      exclude: ["tests/**/*.spec.{ts,tsx}", "node_modules/**", "dist/**", "src/**/*.types.test.ts"],
      setupFiles: ["./tests/helpers/vmWebStreams.ts", "./src/test-setup.ts"],
      reporters: env.AOE_DEBUG_RERUN ? ["verbose"] : ["default"],
      printConsoleTrace: Boolean(env.AOE_DEBUG_RERUN),
      coverage: {
        provider: "v8",
        reporter: ["text", "json", "html", "lcov"],
        reportsDirectory: "./coverage/vitest",
        include: ["src/**/*.{ts,tsx}"],
        exclude: [
          "src/**/*.d.ts",
          "src/main.tsx",
          "src/test-setup.ts",
          "src/**/__tests__/**",
          "src/**/*.test.{ts,tsx}",
        ],
      },
    },
  };
});
