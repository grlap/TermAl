import { describe, expect, it } from "vitest";
import {
  assertNoVitestMaxWorkersEnv,
  DEFAULT_PARALLEL_WORKERS_CAP,
  resolveParallelProjectMaxWorkers,
  resolveProjectMaxWorkers,
} from "../vitest-workers";

describe("vitest worker resolution", () => {
  it("caps default parallel workers to min(4, available CPUs) and at least 1", () => {
    expect(DEFAULT_PARALLEL_WORKERS_CAP).toBe(4);
    expect(resolveParallelProjectMaxWorkers({ argv: [], availableCpus: 24 })).toBe(4);
    expect(resolveParallelProjectMaxWorkers({ argv: [], availableCpus: 4 })).toBe(4);
    expect(resolveParallelProjectMaxWorkers({ argv: [], availableCpus: 2 })).toBe(2);
    expect(resolveParallelProjectMaxWorkers({ argv: [], availableCpus: 1 })).toBe(1);
    expect(resolveParallelProjectMaxWorkers({ argv: [], availableCpus: 0 })).toBe(1);
  });

  it("applies bounded CLI --maxWorkers and --max-workers options and ignores args after --", () => {
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=1"],
        availableCpus: 24,
      }),
    ).toBe(1);
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers", "2"],
        availableCpus: 24,
      }),
    ).toBe(2);
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--max-workers=3"],
        availableCpus: 24,
      }),
    ).toBe(3);
    // Higher CLI values stay bounded by min(4, availableCpus).
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=16"],
        availableCpus: 24,
      }),
    ).toBe(4);
    // Percentage values match Vitest's parseInt truncation before rounding, bounded by defaultCap.
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=25%"],
        availableCpus: 8,
      }),
    ).toBe(2);
    // 37.5% on 4 CPUs: Vitest truncates to 37% -> round(1.48) = 1 (whereas parseFloat would give 2).
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=37.5%"],
        availableCpus: 4,
      }),
    ).toBe(1);
    // Positive percentages below 1% are accepted and clamp to 1 worker, matching Vitest 4.1.11.
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=0.5%"],
        availableCpus: 8,
      }),
    ).toBe(1);
    // Last flag wins.
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=3", "--maxWorkers=1"],
        availableCpus: 24,
      }),
    ).toBe(1);
    // Arguments after -- are not treated as Vitest worker flags.
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--", "--maxWorkers=1"],
        availableCpus: 24,
      }),
    ).toBe(4);
  });

  it("serializes when file parallelism is disabled on the CLI", () => {
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--no-file-parallelism"],
        availableCpus: 24,
      }),
    ).toBe(1);
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--fileParallelism=false"],
        availableCpus: 24,
      }),
    ).toBe(1);
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--no-file-parallelism", "--file-parallelism=true"],
        availableCpus: 24,
      }),
    ).toBe(4);
    // Plain --file-parallelism does not consume a separate positional "false" filter.
    expect(
      resolveParallelProjectMaxWorkers({
        argv: ["node", "vitest.mjs", "run", "--file-parallelism", "false"],
        availableCpus: 24,
      }),
    ).toBe(4);
  });

  it("rejects malformed --maxWorkers values", () => {
    for (const argv of [
      ["--maxWorkers"],
      ["--maxWorkers", "--project"],
      ["--maxWorkers=0"],
      ["--maxWorkers=-2"],
      ["--maxWorkers=0%"],
      ["--maxWorkers=abc"],
    ]) {
      expect(() =>
        resolveParallelProjectMaxWorkers({ argv, availableCpus: 8 }),
      ).toThrow();
    }
  });

  it("keeps serialized projects pinned to 1 worker regardless of CLI options", () => {
    expect(
      resolveProjectMaxWorkers({
        serialized: true,
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=4"],
        availableCpus: 24,
      }),
    ).toBe(1);
    expect(
      resolveProjectMaxWorkers({
        serialized: false,
        argv: ["node", "vitest.mjs", "run", "--maxWorkers=2"],
        availableCpus: 24,
      }),
    ).toBe(2);
  });

  it("rejects VITEST_MAX_WORKERS in the environment so serialized projects cannot be overridden", () => {
    expect(() => assertNoVitestMaxWorkersEnv({})).not.toThrow();
    expect(() => assertNoVitestMaxWorkersEnv({ VITEST_MAX_WORKERS: "" })).not.toThrow();
    expect(() => assertNoVitestMaxWorkersEnv({ VITEST_MAX_WORKERS: "8" })).toThrow(
      /VITEST_MAX_WORKERS is not supported/u,
    );
    expect(() => assertNoVitestMaxWorkersEnv({ VITEST_MAX_WORKERS: "1" })).toThrow(
      /VITEST_MAX_WORKERS is not supported/u,
    );
  });
});
