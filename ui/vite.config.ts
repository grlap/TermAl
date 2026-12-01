/// <reference types="vitest" />
import os from "node:os";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { configDefaults } from "vitest/config";
import { assertVitestResourceBudget } from "../scripts/vitest-resource-preflight.mjs";
import { CATEGORY_PROJECTS } from "./test-categories";
import { configureBackendUnavailableProxy } from "./dev-proxy";
import {
  assertNoVitestMaxWorkersEnv,
  resolveParallelProjectMaxWorkers,
  resolveProjectMaxWorkers,
} from "./vitest-workers";

const IS_VITEST = process.env.VITEST === "true";
const AVAILABLE_CPUS = os.availableParallelism?.() ?? os.cpus().length;

if (IS_VITEST) {
  assertNoVitestMaxWorkersEnv(process.env);
  assertVitestResourceBudget();
}

const PARALLEL_PROJECT_MAX_WORKERS = IS_VITEST
  ? resolveParallelProjectMaxWorkers({
      argv: process.argv,
      availableCpus: AVAILABLE_CPUS,
    })
  : 1;

function monacoEsmCssStub() {
  return {
    name: "monaco-esm-css-stub",
    enforce: "pre" as const,
    load(id: string) {
      if (id.includes("/monaco-editor/esm/") && id.endsWith(".css")) {
        return "";
      }

      return null;
    },
  };
}

export default defineConfig({
  plugins: [
    monacoEsmCssStub(),
    react({ babel: { compact: false } }),
  ],
  build: {
    // Monaco's language workers are intentionally lazy-loaded but still large enough
    // to overwhelm Vite's default warning threshold under the current toolchain.
    chunkSizeWarningLimit: 7500,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (!id.includes("node_modules")) {
            return undefined;
          }

          if (id.includes("monaco-editor")) {
            return "monaco";
          }

          if (
            id.includes("react-markdown") ||
            id.includes("remark-gfm") ||
            id.includes("/remark-") ||
            id.includes("/rehype-") ||
            id.includes("/unified/") ||
            id.includes("/micromark") ||
            id.includes("/mdast-") ||
            id.includes("/hast-") ||
            id.includes("/vfile")
          ) {
            return "markdown";
          }

          if (id.includes("highlight.js")) {
            return "highlight";
          }

          return undefined;
        },
      },
    },
  },
  test: {
    environment: "jsdom",
    globals: true,
    // Vitest 4 defaults to forked Node processes, whose repeated process boot
    // adds substantial overhead under sustained multi-agent load. This pure
    // JS/jsdom suite uses worker threads instead, avoiding repeated process
    // boot while retaining isolated worker contexts. Forks remain the fallback
    // if a future native dependency needs process-level crash or process.exit
    // isolation.
    pool: "threads",
    // Keep React/jsdom suites below machine-wide CPU saturation. Parallel
    // projects (unit, component) use this bounded worker cap (matching
    // RUST_TEST_THREADS=4 and honoring CLI --maxWorkers / --no-file-parallelism
    // via ./vitest-workers), while serialized projects (heavy, app) pin
    // maxWorkers: 1 so heavyweight files never compete for CPU with other
    // files. VITEST_MAX_WORKERS is rejected above so serialized project pins
    // cannot be overridden after config resolution. Per-test and per-hook
    // wall-clock timeouts are explicitly disabled (`0`, rather than omitted to
    // Vitest's 5 s / 10 s defaults) so tests pass or fail on actual outcomes
    // without artificial deadlines.
    maxWorkers: PARALLEL_PROJECT_MAX_WORKERS,
    testTimeout: 0,
    hookTimeout: 0,
    // Four projects from ui/test-categories.ts: unit, component, heavy and
    // app. Each sets its own environment and setupFiles: unit runs in node,
    // with no DOM and a lightweight node-only setup file, and the others in
    // jsdom with the full setup file. Distinct groupOrder values ensure
    // projects never overlap each other. The heavy and app files either render
    // the full App or exercise the scheduler-sensitive SessionPaneView and
    // virtualizer lifecycle, so they pin maxWorkers: 1 and never share the
    // runner with other files: oversubscribing the lifecycle under test, or
    // abandoning an open `act()` scope, would make them fail for reasons that
    // are not theirs.
    projects: CATEGORY_PROJECTS.map(({ name, include, exclude, groupOrder, environment, serialized }) => ({
      extends: true,
      test: {
        name,
        include: [...include],
        exclude: [...configDefaults.exclude, ...exclude],
        environment,
        setupFiles: environment === "node" ? "./src/test-setup-node.ts" : "./src/test-setup.ts",
        maxWorkers: IS_VITEST
          ? resolveProjectMaxWorkers({
              serialized,
              argv: process.argv,
              availableCpus: AVAILABLE_CPUS,
            })
          : 1,
        sequence: {
          groupOrder,
        },
      },
    })),
  },
  server: {
    host: "127.0.0.1",
    port: 4173,
    proxy: {
      "/api/events": {
        target: "http://127.0.0.1:8787",
        changeOrigin: true,
        // Prevent the proxy from closing the long-lived SSE connection.
        timeout: 0,
        proxyTimeout: 0,
        configure: configureBackendUnavailableProxy,
      },
      "/api": {
        target: "http://127.0.0.1:8787",
        changeOrigin: true,
        // Allow large image attachments (base64-encoded PNGs can exceed 2 MB in the JSON body)
        // and the backend's longest bounded request: Engram enablement runs the store doctor
        // under a 300 s deadline, and a multi-GB store takes about two minutes. Cutting the
        // proxy earlier turns a successful Verify into a spurious "backend is unavailable".
        timeout: 360_000,
        proxyTimeout: 360_000,
        configure: configureBackendUnavailableProxy,
      },
    },
  },
});
