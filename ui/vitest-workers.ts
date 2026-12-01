// Pure worker-limit resolution for ui/vite.config.ts.
//
// Vitest 4.1.11's inline projects with `extends: true` reload the config file
// without forwarding CLI `--maxWorkers` into each project, and apply the
// `VITEST_MAX_WORKERS` environment variable after config resolution to every
// project (which would override `maxWorkers: 1` on serialized `heavy` and
// `app` suites). Resolving CLI limits here keeps parallel projects bounded and
// responsive to `--maxWorkers` / `--no-file-parallelism`, keeps serialized
// projects pinned to 1 worker, and refuses `VITEST_MAX_WORKERS` before
// scheduling starts.

export const DEFAULT_PARALLEL_WORKERS_CAP = 4;

export function assertNoVitestMaxWorkersEnv(
  env: Readonly<Record<string, string | undefined>>,
): void {
  if (env.VITEST_MAX_WORKERS) {
    throw new Error(
      "VITEST_MAX_WORKERS is not supported because Vitest applies it to every project, " +
        "including serialized heavy and app suites. Pass --maxWorkers to lower parallel " +
        "unit/component workers instead.",
    );
  }
}

function parseMaxWorkersOption(raw: string, availableCpus: number): number {
  const trimmed = raw.trim();
  if (/^\d+$/.test(trimmed)) {
    const count = Number.parseInt(trimmed, 10);
    if (count >= 1) {
      return count;
    }
  } else if (/^\d+(?:\.\d+)?%$/.test(trimmed)) {
    // Validate positivity before truncating, then match Vitest 4.1.11's
    // getWorkersCountByPercentage (Number.parseInt before rounding, clamped >= 1).
    const rawPercent = Number.parseFloat(trimmed.slice(0, -1));
    if (Number.isFinite(rawPercent) && rawPercent > 0) {
      const percent = Number.parseInt(trimmed, 10);
      return Math.max(1, Math.round((percent / 100) * availableCpus));
    }
  }
  throw new Error(
    `Invalid --maxWorkers value "${raw}". Expected a positive integer or positive percentage.`,
  );
}

export function resolveParallelProjectMaxWorkers({
  argv,
  availableCpus,
}: {
  argv: readonly string[];
  availableCpus: number;
}): number {
  const normalizedCpus = Math.max(1, Math.floor(availableCpus));
  const defaultCap = Math.min(DEFAULT_PARALLEL_WORKERS_CAP, normalizedCpus);

  let fileParallelismDisabled = false;
  let cliMaxWorkers: number | undefined;

  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--") {
      break;
    }

    if (arg === "--no-file-parallelism" || arg === "--no-fileParallelism") {
      fileParallelismDisabled = true;
      continue;
    }

    if (arg === "--file-parallelism" || arg === "--fileParallelism") {
      // Vitest treats --fileParallelism as a plain boolean flag; a following
      // token is a positional filter, not a boolean value.
      fileParallelismDisabled = false;
      continue;
    }

    if (
      arg.startsWith("--file-parallelism=") ||
      arg.startsWith("--fileParallelism=")
    ) {
      const value = arg.slice(arg.indexOf("=") + 1);
      if (value === "false") {
        fileParallelismDisabled = true;
      } else if (value === "true") {
        fileParallelismDisabled = false;
      }
      continue;
    }

    if (arg === "--maxWorkers" || arg === "--max-workers") {
      const next = argv[index + 1];
      if (next === undefined || next.startsWith("-")) {
        throw new Error(`Missing value for ${arg}.`);
      }
      cliMaxWorkers = parseMaxWorkersOption(next, normalizedCpus);
      index += 1;
      continue;
    }

    if (arg.startsWith("--maxWorkers=") || arg.startsWith("--max-workers=")) {
      const value = arg.slice(arg.indexOf("=") + 1);
      cliMaxWorkers = parseMaxWorkersOption(value, normalizedCpus);
    }
  }

  if (fileParallelismDisabled) {
    return 1;
  }

  if (cliMaxWorkers !== undefined) {
    return Math.min(defaultCap, Math.max(1, cliMaxWorkers));
  }

  return defaultCap;
}

export function resolveProjectMaxWorkers({
  serialized,
  argv,
  availableCpus,
}: {
  serialized: boolean;
  argv: readonly string[];
  availableCpus: number;
}): number {
  if (serialized) {
    return 1;
  }
  return resolveParallelProjectMaxWorkers({ argv, availableCpus });
}
