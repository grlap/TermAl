// Owns test-process temporary storage and crash leftovers,
// and the process-liveness check they rely on (`processMayBeAlive`: only
// ESRCH proves a process gone; EPERM or an invalid pid counts as alive), which
// the test launcher's `recover` shares. Does not delete historical artifacts
// outside the product directory or retry failed removals. Shared by the Rust
// launcher and Node fixture tests.
import { randomUUID } from "node:crypto";
import {
  accessSync, constants, lstatSync, mkdirSync, mkdtempSync, readdirSync,
  readFileSync, realpathSync, renameSync, rmSync, statSync, unlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, delimiter, dirname, isAbsolute, join, posix as posixPath, resolve, win32 as win32Path } from "node:path";
import { fileURLToPath } from "node:url";
import { spawn, spawnSync } from "node:child_process";
import { isolatedGitEnvironment } from "./git-environment.mjs";

const markerName = ".termal-test-run";
const leasePrefix = ".termal-test-run.lease-";
const leaseStagingPrefix = ".termal-test-run.staging-";
const retiringDirName = "retiring";
const retiringClaimPrefix = "retiring-";
const retiringStagingPrefix = ".tmp-";
const productName = "termal";
const staleAgeMs = 48 * 60 * 60 * 1000;
const maxSweepRemovals = 64;
// Shared with WINDOWS_FIXTURE_DIRECTORY_BUDGET in src/test_support/temp_paths.rs
// via scripts/windows-fixture-directory-budget.json.
export function parseWindowsFixtureDirectoryBudget(rawText) {
  const parsed = JSON.parse(rawText);
  if (!Number.isSafeInteger(parsed) || parsed <= 0) {
    throw new Error(
      `Invalid Windows fixture directory budget in scripts/windows-fixture-directory-budget.json: ${parsed}`,
    );
  }
  return parsed;
}
export const WINDOWS_FIXTURE_DIRECTORY_BUDGET = parseWindowsFixtureDirectoryBudget(
  readFileSync(new URL("./windows-fixture-directory-budget.json", import.meta.url), "utf8"),
);
const maxWrapperUserTempBytes =
  WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\termal\\tests\\run-XXXXXX", "utf8");
const maxProductUserTempBytes =
  WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\termal\\tests", "utf8");
const maxRepositoryCheckoutBytes =
  WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\.tmp", "utf8");

function envValue(env, name, platform = process.platform) {
  if (!env) return undefined;
  if (platform !== "win32") return env[name];
  const target = name.toUpperCase();
  const key = Object.keys(env).sort().find((entry) => entry.toUpperCase() === target);
  return key === undefined ? undefined : env[key];
}

function setEnvValue(env, name, value, platform = process.platform) {
  if (platform === "win32") {
    const target = name.toUpperCase();
    for (const key of Object.keys(env)) {
      if (key.toUpperCase() === target) delete env[key];
    }
  }
  env[name] = value;
}

function directoryWithoutLinks(path) {
  try {
    mkdirSync(path);
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
  }
  const metadata = lstatSync(path);
  if (metadata.isSymbolicLink() || !metadata.isDirectory()) {
    throw new Error(`Test temporary directory is not a plain directory (link?): ${path}`);
  }
  return path;
}

function captureDirectoryIdentity(path, { allowAlias = false } = {}) {
  const metadata = allowAlias
    ? statSync(path, { bigint: true })
    : lstatSync(path, { bigint: true });
  if ((!allowAlias && metadata.isSymbolicLink()) || !metadata.isDirectory()) {
    throw new Error(`Test temporary directory is not a plain directory (link?): ${path}`);
  }
  return { path, dev: metadata.dev, ino: metadata.ino, allowAlias };
}

function stripWindowsVerbatimPrefix(path) {
  if (path.startsWith("\\\\?\\UNC\\")) return `\\\\${path.slice(8)}`;
  return path.startsWith("\\\\?\\") ? path.slice(4) : path;
}

// Provisions missing directories one component at a time while checking that
// every created component is a plain directory. The nearest existing ancestor
// is validated with statSync so existing OS or caller root aliases (such as
// macOS /var) keep their documented lexical behavior, while files and broken
// links fail before any child runs.
function ensurePlainDirectoryTree(target) {
  const missing = [];
  let cursor = target;
  while (!lstatIfPresent(cursor)) {
    const parent = dirname(cursor);
    if (parent === cursor) {
      throw new Error(`Test temporary directory ancestor does not exist: ${target}`);
    }
    missing.push(cursor);
    cursor = parent;
  }
  let ancestor;
  try {
    ancestor = statSync(cursor);
  } catch (error) {
    if (error.code === "ENOENT") {
      throw new Error(`Test temporary directory ancestor is a broken link: ${cursor}`, { cause: error });
    }
    throw error;
  }
  if (!ancestor.isDirectory()) {
    throw new Error(`Test temporary directory ancestor is not a directory: ${cursor}`);
  }
  const createdPaths = [];
  for (let index = missing.length - 1; index >= 0; index -= 1) {
    directoryWithoutLinks(missing[index]);
    createdPaths.push(missing[index]);
  }
  return { target, createdPaths };
}

function validateUserTempPath(userTemp) {
  if (typeof userTemp !== "string" || !userTemp || userTemp.includes("\0") || !isAbsolute(userTemp)) {
    throw new Error(`User temp path must be absolute: ${userTemp}`);
  }
  if (hasParentTraversal(userTemp)) {
    throw new Error(`User temp path must not contain parent traversal: ${userTemp}`);
  }
  return resolve(userTemp);
}

function productRootWithAudit(userTemp) {
  // Match resolve_test_temp_directory in Rust: normalize lexical dot/separator
  // spelling, not filesystem aliases. Existing user-temp ancestors may be
  // aliases (e.g. macOS /var); any newly created user-temp directories and
  // every product/run component reject links.
  const { target: normalizedUserTemp, createdPaths } = ensurePlainDirectoryTree(validateUserTempPath(userTemp));
  const productDir = directoryWithoutLinks(join(normalizedUserTemp, productName));
  const testsDir = directoryWithoutLinks(join(productDir, "tests"));
  return { userTemp: normalizedUserTemp, createdPaths, productDir, testsDir };
}

function productRoot(userTemp) {
  return productRootWithAudit(userTemp).testsDir;
}

function validateExplicitRunRootPath(runRoot, allowedRoots) {
  const expected = Array.isArray(allowedRoots) ? allowedRoots : [allowedRoots];
  const label = expected.length === 1 ? expected[0] : `${expected[0]} or ${expected[1]}`;
  if (typeof runRoot !== "string" || !runRoot || runRoot.includes("\0") ||
      !isAbsolute(runRoot) || hasParentTraversal(runRoot)) {
    throw new Error(`Test run root must be a direct run-* child of ${label} without parent traversal: ${runRoot}`);
  }
  const normalized = resolve(runRoot);
  const parent = dirname(normalized);
  if (!expected.includes(parent) || !basename(normalized).startsWith("run-")) {
    throw new Error(`Test run root must be a direct run-* child of ${label} without parent traversal: ${runRoot}`);
  }
  return { normalized, parent };
}

function hasParentTraversal(path, windowsSeparators = process.platform === "win32") {
  return path.split(windowsSeparators ? /[\\/]/ : /\//).includes("..");
}

export function testTempDirectory() {
  const root = productRoot(process.env.TERMAL_TEST_USER_TEMP ?? tmpdir());
  const runRoot = process.env.TERMAL_TEST_RUN_ROOT;
  if (runRoot === undefined) return root;
  const { normalized } = validateExplicitRunRootPath(runRoot, root);
  return directoryWithoutLinks(normalized);
}

function validProcessId(pid) {
  return Number.isSafeInteger(pid) && pid > 0;
}

export function processMayBeAlive(pid) {
  if (!validProcessId(pid)) return true;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    // Permission failures are not proof of process death.
    return error.code !== "ESRCH";
  }
}

function removalFailure(label, path, error) {
  return new Error(`${label} ${path}: ${error.message}; code=${error.code ?? "unknown"}; errno=${error.errno ?? "unknown"}`, { cause: error });
}

function lstatIfPresent(path) {
  try {
    return lstatSync(path);
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    return undefined; // A concurrent owner already removed this entry.
  }
}

function existingPlainDirectory(path) {
  const metadata = lstatIfPresent(path);
  if (!metadata) return false;
  if (metadata.isSymbolicLink() || !metadata.isDirectory()) {
    throw new Error(`Test temporary directory is not a plain directory (link?): ${path}`);
  }
  return true;
}

function hasActiveRunLease(runDir) {
  let entries;
  try {
    entries = readdirSync(runDir, { withFileTypes: true });
  } catch (error) {
    if (error.code === "ENOENT") return false;
    return true; // Fail closed: an unreadable directory cannot prove no live lease exists.
  }
  for (const entry of entries) {
    if (!entry.name.startsWith(leasePrefix)) continue;
    const leasePath = join(runDir, entry.name);
    const meta = lstatIfPresent(leasePath);
    if (!meta) continue;
    if (!meta.isFile() || meta.isSymbolicLink() || meta.size > 1024) return true;
    let lease;
    try {
      lease = JSON.parse(readFileSync(leasePath, "utf8"));
    } catch (error) {
      if (error.code === "ENOENT") continue;
      return true;
    }
    if (!lease || typeof lease !== "object" || Array.isArray(lease) ||
        lease.version !== 1 || !validProcessId(lease.pid)) return true;
    if (processMayBeAlive(lease.pid)) return true;
  }
  return false;
}

function retiringDirectoryForTestsRoot(testsRoot) {
  const productDir = dirname(testsRoot);
  if (basename(testsRoot) !== "tests" || basename(productDir) !== productName) return undefined;
  return join(productDir, retiringDirName);
}

function parseRetiringClaim(claimPath) {
  const meta = lstatIfPresent(claimPath);
  if (!meta) return { gone: true };
  if (!meta.isFile() || meta.isSymbolicLink() || meta.size > 1024) {
    return { valid: false, alive: true, meta };
  }
  let owner;
  try {
    owner = JSON.parse(readFileSync(claimPath, "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") return { gone: true };
    return { valid: false, alive: true, meta };
  }
  if (!owner || typeof owner !== "object" || Array.isArray(owner) ||
      owner.version !== 1 || !validProcessId(owner.pid) ||
      typeof owner.runName !== "string" || !owner.runName ||
      owner.runName.includes("/") || owner.runName.includes("\\") ||
      typeof owner.dev !== "string" || !/^\d+$/u.test(owner.dev) ||
      typeof owner.ino !== "string" || !/^\d+$/u.test(owner.ino)) {
    return { valid: false, alive: true, meta };
  }
  return {
    valid: true,
    alive: processMayBeAlive(owner.pid),
    runName: owner.runName,
    dev: owner.dev,
    ino: owner.ino,
    meta,
  };
}

function hasActiveRetiringClaim(retiringDir, runName, runIdentity) {
  if (!existingPlainDirectory(retiringDir)) return false;
  let entries;
  try {
    entries = readdirSync(retiringDir, { withFileTypes: true });
  } catch (error) {
    if (error.code === "ENOENT") return false;
    return true; // Fail closed when coordination state cannot be read.
  }
  // Compare run names case-insensitively on every platform so case-insensitive
  // mounts under Linux (such as WSL /mnt/<drive> or SMB/NTFS) cannot bypass
  // pathname reservation while competing sweepers settle.
  const targetName = runName.toLowerCase();
  const targetDev = runIdentity ? runIdentity.dev.toString() : undefined;
  const targetIno = runIdentity ? runIdentity.ino.toString() : undefined;
  for (const entry of entries) {
    if (!entry.name.startsWith(retiringClaimPrefix)) continue;
    const parsed = parseRetiringClaim(join(retiringDir, entry.name));
    if (parsed.gone) continue;
    if (!parsed.valid) return true;
    if (!parsed.alive) continue;
    if (parsed.runName.toLowerCase() === targetName) return true;
    if (targetDev !== undefined && parsed.dev === targetDev && parsed.ino === targetIno) return true;
  }
  return false;
}

// Removes dead, unique-named retirement claims (and abandoned staging files or
// corrupt claims) older than staleAgeMs. Because each file uses a unique
// `<pid>-<uuid>` filename inside `<product>/retiring`, sweeping stale files can
// never collide with or unlink a live successor's claim.
function sweepDeadRetiringClaims(retiringDir) {
  if (!existingPlainDirectory(retiringDir)) return [];
  const removed = [];
  for (const entry of readdirSync(retiringDir, { withFileTypes: true })) {
    if (removed.length === maxSweepRemovals) break;
    const isClaim = entry.name.startsWith(retiringClaimPrefix);
    const isStaging = entry.name.startsWith(retiringStagingPrefix);
    if (!isClaim && !isStaging) continue;
    const claimPath = join(retiringDir, entry.name);
    if (isStaging) {
      const meta = lstatIfPresent(claimPath);
      if (!meta || meta.isSymbolicLink() || !meta.isFile()) continue;
      if (Date.now() - meta.mtimeMs < staleAgeMs) continue;
      if (!existingPlainDirectory(retiringDir)) break;
      const current = lstatIfPresent(claimPath);
      if (!current || current.isSymbolicLink() || !current.isFile() ||
          current.dev !== meta.dev || current.ino !== meta.ino) continue;
      try {
        unlinkSync(claimPath);
      } catch (error) {
        if (error.code === "ENOENT") continue;
        throw removalFailure("Failed to remove stale retirement staging file", claimPath, error);
      }
      removed.push(claimPath);
      continue;
    }
    const parsed = parseRetiringClaim(claimPath);
    if (parsed.gone || (parsed.valid && parsed.alive)) continue;
    if (Date.now() - parsed.meta.mtimeMs < staleAgeMs) continue;
    if (!existingPlainDirectory(retiringDir)) break;
    const current = parseRetiringClaim(claimPath);
    if (current.gone || (current.valid && current.alive) ||
        current.meta.dev !== parsed.meta.dev || current.meta.ino !== parsed.meta.ino) continue;
    try {
      unlinkSync(claimPath);
    } catch (error) {
      if (error.code === "ENOENT") continue;
      throw removalFailure("Failed to remove stale retirement claim", claimPath, error);
    }
    removed.push(claimPath);
  }
  return removed;
}

function releaseRetiringClaim(claim) {
  if (!claim) return;
  try {
    const meta = lstatSync(claim.path, { bigint: true });
    if (!meta.isSymbolicLink() && meta.isFile() &&
        meta.dev === claim.dev && meta.ino === claim.ino) {
      unlinkSync(claim.path);
    }
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
}

// Coordinates run-directory deletion with concurrent explicit-root lease
// acquisition via a lock-free write-then-read protocol in a disjoint
// `<product>/retiring/` directory:
// - Retirer stages `{ version: 1, pid, runName, dev, ino }` in
//   `.tmp-<pid>-<uuid>` and atomically renames it to
//   `retiring-<pid>-<uuid>.json` so readers never see a half-written claim,
//   then checks for active leases inside `runDir`.
// - Borrower checks `<product>/retiring/` for a live claim matching `runName`
//   before creating `runDir`, creates `<runDir>/.termal-test-run.lease-<pid>-<uuid>`
//   atomically via staging+rename, then checks `<product>/retiring/` again by
//   both `runName` (keeping the pathname reserved while competing sweepers
//   settle) and `(dev, ino)` (handling case-insensitive aliases).
function tryBeginRunRetirement(runDir) {
  let runMeta;
  try {
    runMeta = lstatSync(runDir, { bigint: true });
  } catch (error) {
    if (error.code === "ENOENT") return { acquired: false, gone: true };
    throw error;
  }
  if (runMeta.isSymbolicLink() || !runMeta.isDirectory()) {
    throw new Error(`Test temporary directory is not a plain directory (link?): ${runDir}`);
  }
  const retiringDir = retiringDirectoryForTestsRoot(dirname(runDir));
  let claim;
  if (retiringDir) {
    directoryWithoutLinks(retiringDir);
    const token = `${process.pid}-${randomUUID()}`;
    const stagingPath = join(retiringDir, `${retiringStagingPrefix}${token}`);
    const claimPath = join(retiringDir, `${retiringClaimPrefix}${token}.json`);
    const payload = JSON.stringify({
      version: 1,
      pid: process.pid,
      runName: basename(runDir),
      dev: runMeta.dev.toString(),
      ino: runMeta.ino.toString(),
    });
    try {
      writeFileSync(stagingPath, payload, { flag: "wx" });
      renameSync(stagingPath, claimPath);
    } catch (error) {
      try { unlinkSync(stagingPath); } catch { /* Best-effort staging cleanup. */ }
      throw error;
    }
    const meta = lstatSync(claimPath, { bigint: true });
    claim = { path: claimPath, dev: meta.dev, ino: meta.ino };
  }
  if (hasActiveRunLease(runDir)) {
    releaseRetiringClaim(claim);
    return { acquired: false };
  }
  return { acquired: true, claim };
}

function staleEntry(path, recognizeRuns) {
  const fixture = lstatIfPresent(path);
  if (!fixture || fixture.isSymbolicLink() ||
      (!fixture.isDirectory() && !fixture.isFile())) return undefined;
  if (recognizeRuns && fixture.isDirectory() && hasActiveRunLease(path)) return undefined;
  const marker = join(path, markerName);
  const metadata = recognizeRuns && fixture.isDirectory() ? lstatIfPresent(marker) : undefined;
  if (metadata) {
    if (!metadata.isFile() || metadata.isSymbolicLink() || metadata.size > 1024) return undefined;
    if (Date.now() - metadata.mtimeMs < staleAgeMs) return undefined;
    let owner;
    try {
      owner = JSON.parse(readFileSync(marker, "utf8"));
    } catch {
      return undefined; // An unreadable marker cannot prove the run is dead.
    }
    if (!owner || typeof owner !== "object" || Array.isArray(owner) ||
        owner.version !== 1 || !validProcessId(owner.pid) ||
        ("childPid" in owner && !validProcessId(owner.childPid))) return undefined;
    if (processMayBeAlive(owner.pid)) return undefined;
    if (owner.childPid !== undefined && processMayBeAlive(owner.childPid)) return undefined;
  } else if (Date.now() - fixture.mtimeMs < staleAgeMs) {
    return undefined;
  }
  return fixture;
}

function sweepStaleEntries(root, recognizeRuns) {
  if (!existingPlainDirectory(root)) return [];
  const removed = [];
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    if (removed.length === maxSweepRemovals) break;
    if (entry.isSymbolicLink() || (!entry.isDirectory() && !entry.isFile())) continue;
    const path = join(root, entry.name);
    const fixture = staleEntry(path, recognizeRuns);
    if (!fixture) continue;
    // Read-only revalidation: never recreate a concurrently removed target.
    // Recheck age/marker/owner as well as type, and skip replaced entries.
    if (!existingPlainDirectory(root)) break;
    const current = staleEntry(path, recognizeRuns);
    if (!current || current.dev !== fixture.dev || current.ino !== fixture.ino ||
        current.isDirectory() !== fixture.isDirectory()) continue;
    let retirement;
    if (recognizeRuns && current.isDirectory()) {
      retirement = tryBeginRunRetirement(path);
      if (!retirement.acquired) continue;
    }
    try {
      rmSync(path, { recursive: current.isDirectory(), maxRetries: 0 });
    } catch (error) {
      if (error.code === "ENOENT") continue;
      throw removalFailure("Failed to remove stale temporary entry", path, error);
    } finally {
      if (retirement?.claim) releaseRetiringClaim(retirement.claim);
    }
    removed.push(path);
  }
  return removed;
}

export function sweepStaleTestRuns(root) {
  // Direct fixtures belong to the product by location, not spelling. Files and
  // directories share one cap; never select nested fixtures inside a recent run.
  return sweepStaleEntries(root, true);
}

// Resolves the short repository-local default user temp root for launcher runs.
// Uses `<repo>/.tmp/t` when Git ignores `.tmp/` and `.tmp/t` in the common
// checkout (keeping paths well under Windows's 67-byte Rust fixture budget even
// from linked worktrees), and falls back to `<git-common-dir>/t` when `.tmp/`
// is not Git-ignored so committed-input source identity is never dirtied.
function resolveDefaultRepositoryUserTemp(root, env) {
  if (typeof root !== "string" || !root || !isAbsolute(root)) {
    throw new Error(`Repository root must be an absolute path: ${root}`);
  }
  const gitEnv = isolatedGitEnvironment(env);
  const git = spawnSync("git", ["rev-parse", "--git-common-dir"], {
    cwd: root,
    env: gitEnv,
    encoding: "utf8",
    windowsHide: true,
  });
  if (git.error || git.status !== 0) {
    const detail = git.error?.message ?? git.stderr?.trim() ?? `exit ${git.status}`;
    throw new Error(`cannot resolve Git common directory for repository-local test temp in ${root}: ${detail}`);
  }
  const rawCommonDir = typeof git.stdout === "string" ? git.stdout.replace(/\r?\n$/u, "") : "";
  if (!rawCommonDir || rawCommonDir === "--git-common-dir" ||
      /[\u0000-\u001f\u007f-\u009f\u2028\u2029]/u.test(rawCommonDir)) {
    throw new Error(`cannot resolve Git common directory for repository-local test temp in ${root}: Git returned an invalid path`);
  }
  let commonDir;
  try {
    commonDir = realpathSync.native(resolve(root, rawCommonDir));
    if (!statSync(commonDir).isDirectory()) throw new Error("not a directory");
  } catch (error) {
    throw new Error(`Git common directory for repository-local test temp is unavailable: ${rawCommonDir}`, { cause: error });
  }
  if (basename(commonDir) === ".git") {
    const repoRoot = dirname(commonDir);
    const tmpDir = join(repoRoot, ".tmp");
    const tmpIgnored = spawnSync("git", ["check-ignore", "--quiet", ".tmp/"], {
      cwd: repoRoot,
      env: gitEnv,
      encoding: "utf8",
      windowsHide: true,
    });
    if (tmpIgnored.error || (tmpIgnored.status !== 0 && tmpIgnored.status !== 1)) {
      // On POSIX, Git exits fatally when a pathspec traverses a symlink. Check
      // whether `.tmp` itself is a non-plain entry so links fail cleanly
      // instead of falling back to `.git/t`.
      existingPlainDirectory(tmpDir);
      const detail = tmpIgnored.error?.message ?? tmpIgnored.stderr?.trim() ?? `exit ${tmpIgnored.status}`;
      throw new Error(`cannot check Git ignore status for .tmp/ in ${repoRoot}: ${detail}`);
    }
    if (tmpIgnored.status === 0) {
      // Validate existing scratch components before asking Git about nested
      // pathspecs so POSIX symlink pathspec failures cannot trigger fallback.
      existingPlainDirectory(tmpDir);
      const userTemp = join(tmpDir, "t");
      existingPlainDirectory(userTemp);
      const targetIgnored = spawnSync("git", ["check-ignore", "--quiet", ".tmp/t"], {
        cwd: repoRoot,
        env: gitEnv,
        encoding: "utf8",
        windowsHide: true,
      });
      if (targetIgnored.error || (targetIgnored.status !== 0 && targetIgnored.status !== 1)) {
        const detail = targetIgnored.error?.message ?? targetIgnored.stderr?.trim() ?? `exit ${targetIgnored.status}`;
        throw new Error(`cannot check Git ignore status for .tmp/t in ${repoRoot}: ${detail}`);
      }
      if (targetIgnored.status === 0) {
        return { userTemp, plainComponents: [tmpDir, userTemp] };
      }
    }
  }
  const userTemp = join(commonDir, "t");
  return { userTemp, plainComponents: [userTemp] };
}

function inheritedOsTemp(env, platform, osTmpDir) {
  if (osTmpDir !== undefined) return osTmpDir;
  if (platform === "win32") {
    return envValue(env, "TEMP", platform) || envValue(env, "TMP", platform) || tmpdir();
  }
  return envValue(env, "TMPDIR", platform) || tmpdir();
}

function isExecutableFile(candidatePath, hostPlatform = process.platform) {
  try {
    const metadata = statSync(candidatePath);
    if (!metadata.isFile()) return false;
    if (hostPlatform === "win32") return true;
    accessSync(candidatePath, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function findExecutableOnPath(command, env, cwd, hostPlatform = process.platform) {
  if (typeof command !== "string" || !command) return undefined;
  if (command.includes("/") || (hostPlatform === "win32" && command.includes("\\"))) {
    const candidate = isAbsolute(command) ? command : resolve(cwd, command);
    return isExecutableFile(candidate, hostPlatform) ? command : undefined;
  }
  const rawPath = envValue(env, "PATH", hostPlatform);
  if (rawPath === undefined) return undefined;
  for (const dir of rawPath.split(delimiter)) {
    const searchDir = dir ? (isAbsolute(dir) ? dir : resolve(cwd, dir)) : cwd;
    const candidate = join(searchDir, command);
    if (isExecutableFile(candidate, hostPlatform)) return candidate;
  }
  return undefined;
}

export function isWindowsAbsolutePath(path, { allowForwardUnc = false } = {}) {
  if (/^(?:[a-zA-Z]:[\\/]|\\\\)/u.test(path)) return true;
  return allowForwardUnc && /^\/\//u.test(path);
}

export function isWindowsDriveRelativePath(path) {
  return /^[a-zA-Z]:(?![\\/])/u.test(path);
}

const CARGO_GLOBAL_LONG_VALUE_OPTIONS = new Set(["--config", "--color", "--explain"]);
const CARGO_GLOBAL_SHORT_FLAGS = new Set(["V", "v", "q", "h"]);
const CARGO_GLOBAL_SHORT_VALUE_OPTIONS = new Set(["C", "Z"]);

function scanCargoGlobalArgs(args) {
  const chdirs = [];
  let hasGlobalHelpFlag = false;
  let hasGlobalInfoFlag = false;
  let firstGlobalZ;
  for (let index = 0; index < args.length; index += 1) {
    const arg = String(args[index]);
    if (arg === "--") {
      return { subcommandIndex: -1, subcommand: undefined, chdirs, hasGlobalHelpFlag, hasGlobalInfoFlag, firstGlobalZ };
    }
    if (arg.startsWith("+")) {
      continue;
    }
    if (arg.startsWith("--")) {
      if (arg === "--help") {
        hasGlobalHelpFlag = true;
      } else if (arg === "--version" || arg === "--list") {
        hasGlobalInfoFlag = true;
      } else if (arg === "--explain") {
        hasGlobalInfoFlag = true;
        index += 1;
      } else if (arg.startsWith("--explain=")) {
        hasGlobalInfoFlag = true;
      } else if (CARGO_GLOBAL_LONG_VALUE_OPTIONS.has(arg)) {
        index += 1;
      }
      continue;
    }
    if (arg.startsWith("-") && arg.length > 1) {
      for (let charIdx = 1; charIdx < arg.length; charIdx += 1) {
        const flag = arg[charIdx];
        if (flag === "h") {
          hasGlobalHelpFlag = true;
          continue;
        }
        if (flag === "V") {
          hasGlobalInfoFlag = true;
          continue;
        }
        if (CARGO_GLOBAL_SHORT_FLAGS.has(flag)) {
          continue;
        }
        if (CARGO_GLOBAL_SHORT_VALUE_OPTIONS.has(flag)) {
          let value;
          let rawArg;
          if (charIdx + 1 < arg.length) {
            const remainder = arg.slice(charIdx + 1);
            value = remainder.startsWith("=") ? remainder.slice(1) : remainder;
            rawArg = arg;
          } else {
            value = index + 1 < args.length ? String(args[index + 1]) : "";
            rawArg = value;
            index += 1;
          }
          if (flag === "C" && value) {
            chdirs.push({ kind: "chdir", value, rawArg });
          } else if (flag === "Z" && firstGlobalZ === undefined) {
            firstGlobalZ = value;
          }
          break;
        }
        break;
      }
      continue;
    }
    if (!arg.startsWith("-")) {
      return { subcommandIndex: index, subcommand: arg, chdirs, hasGlobalHelpFlag, hasGlobalInfoFlag, firstGlobalZ };
    }
  }
  return { subcommandIndex: -1, subcommand: undefined, chdirs, hasGlobalHelpFlag, hasGlobalInfoFlag, firstGlobalZ };
}

export const cargoTestValueOptions = new Set([
  "-p", "--package",
  "--exclude",
  "--bin", "--example", "--test", "--bench",
  "--features", "-F",
  "--target", "--target-dir",
  "-m", "--manifest-path",
  "--profile",
  "--color", "--message-format",
  "--config", "-Z", "-C", "-j", "--jobs",
  "--lockfile-path",
]);

const CARGO_TEST_OPTIONAL_VALUE_LONG_OPTIONS = new Set([
  "--package", "--bin", "--example", "--test", "--bench", "--target",
]);
const CARGO_TEST_REQUIRED_VALUE_LONG_OPTIONS = new Set([
  "--exclude", "--features", "--target-dir", "--profile",
  "--color", "--message-format", "--config", "--jobs", "--lockfile-path",
]);
const CARGO_TEST_SHORT_FLAGS = new Set(["q", "v", "r", "h"]);
const CARGO_TEST_SHORT_REQUIRED_VALUE_OPTIONS = new Set(["F", "j", "m", "Z"]);

function scanCargoTestArgs(cargoArgs) {
  let manifestPath;
  let manifestRawArg;
  let hasHelpFlag = false;
  let hasNoRun = false;
  let firstZ;
  for (let index = 0; index < cargoArgs.length; index += 1) {
    const arg = String(cargoArgs[index]);
    if (arg === "--") break;
    if (arg === "--help") {
      hasHelpFlag = true;
      continue;
    }
    if (arg === "--no-run") {
      hasNoRun = true;
      continue;
    }
    if (arg === "--manifest-path") {
      if (index + 1 < cargoArgs.length) {
        manifestPath = String(cargoArgs[index + 1]);
        manifestRawArg = manifestPath;
      }
      index += 1;
      continue;
    }
    if (arg.startsWith("--manifest-path=")) {
      manifestPath = arg.slice("--manifest-path=".length);
      manifestRawArg = arg;
      continue;
    }
    if (CARGO_TEST_REQUIRED_VALUE_LONG_OPTIONS.has(arg)) {
      index += 1;
      continue;
    }
    if (CARGO_TEST_OPTIONAL_VALUE_LONG_OPTIONS.has(arg)) {
      if (index + 1 < cargoArgs.length && !String(cargoArgs[index + 1]).startsWith("-")) {
        index += 1;
      }
      continue;
    }
    if (arg.startsWith("--")) {
      continue;
    }
    if (arg.startsWith("-") && arg.length > 1) {
      for (let charIdx = 1; charIdx < arg.length; charIdx += 1) {
        const flag = arg[charIdx];
        if (flag === "h") {
          hasHelpFlag = true;
          continue;
        }
        if (CARGO_TEST_SHORT_FLAGS.has(flag)) {
          continue;
        }
        if (flag === "p") {
          if (charIdx + 1 === arg.length && index + 1 < cargoArgs.length && !String(cargoArgs[index + 1]).startsWith("-")) {
            index += 1;
          }
          break;
        }
        if (CARGO_TEST_SHORT_REQUIRED_VALUE_OPTIONS.has(flag)) {
          let value;
          let rawArg;
          if (charIdx + 1 < arg.length) {
            const remainder = arg.slice(charIdx + 1);
            value = remainder.startsWith("=") ? remainder.slice(1) : remainder;
            rawArg = arg;
          } else {
            value = index + 1 < cargoArgs.length ? String(cargoArgs[index + 1]) : "";
            rawArg = value;
            index += 1;
          }
          if (flag === "m" && value) {
            manifestPath = value;
            manifestRawArg = rawArg;
          } else if (flag === "Z" && firstZ === undefined) {
            firstZ = value;
          }
          break;
        }
        break;
      }
    }
  }
  return { manifestPath, manifestRawArg, hasHelpFlag, firstZ, hasNoRun };
}

export function parseDirectCargoTestCommand(command, args, { assumeCargoExecutable = false } = {}) {
  if (!assumeCargoExecutable) {
    const program = String(command).split(/[\\/]/u).pop();
    if (!/^cargo(?:\.exe)?$/iu.test(program)) return undefined;
  }
  const scan = scanCargoGlobalArgs(args);
  if (scan.subcommand !== "test" && scan.subcommand !== "t") return undefined;
  const preSubcommandArgs = args.slice(0, scan.subcommandIndex).map(String);
  const cargoTestArgs = args.slice(scan.subcommandIndex + 1).map(String);
  const testScan = scanCargoTestArgs(cargoTestArgs);
  const isAlias = scan.subcommand === "t";
  const effectiveFirstZ = testScan.firstZ !== undefined
    ? testScan.firstZ
    : (isAlias ? undefined : scan.firstGlobalZ);
  const hasGlobalHelp = scan.hasGlobalHelpFlag ||
    (!isAlias && scan.hasGlobalInfoFlag) ||
    effectiveFirstZ === "help";
  return {
    preSubcommandArgs,
    cargoTestArgs,
    globalChdirs: scan.chdirs,
    hasGlobalHelp,
  };
}

export function hasCargoTestNoRunFlag(cargoArgs) {
  return scanCargoTestArgs(cargoArgs).hasNoRun;
}

export function hasCargoTestHelpFlag(cargoArgs) {
  const scan = scanCargoTestArgs(cargoArgs);
  return scan.hasHelpFlag || scan.firstZ === "help";
}

export function msysDrivePathToWindows(path, platform) {
  if (platform !== "win32") return undefined;
  const match = /^\/([a-zA-Z])(?:\/(.*))?$/u.exec(String(path));
  if (!match) return undefined;
  const drive = match[1].toUpperCase();
  const rest = (match[2] ?? "").replaceAll("/", "\\");
  return win32Path.normalize(`${drive}:\\${rest}`);
}

export function isUnmappedMsysPosixPath(path, platform) {
  if (platform !== "win32") return false;
  const raw = String(path);
  return raw.startsWith("/") && !raw.startsWith("//") && msysDrivePathToWindows(raw, platform) === undefined;
}

export function isMsysArgConversionExcluded(rawArg, exclValue) {
  if (typeof exclValue !== "string" || exclValue.length === 0) return false;
  const arg = String(rawArg);
  for (const entry of exclValue.split(";")) {
    if (!entry) continue;
    if (entry === "*") return true;
    if (arg.startsWith(entry)) return true;
  }
  return false;
}

export function findUnresolvedMsysCargoPath(steps, platform, exclValue) {
  if (platform !== "win32") return undefined;
  for (const step of steps) {
    const rawArg = step.rawArg ?? step.value;
    if (isMsysArgConversionExcluded(rawArg, exclValue)) continue;
    if (isUnmappedMsysPosixPath(step.value, platform)) {
      return {
        kind: step.kind,
        target: String(step.value),
        rawArg: String(rawArg),
      };
    }
  }
  return undefined;
}

export function convertMsysCargoSteps(steps, platform, exclValue) {
  if (platform !== "win32") return steps;
  return steps.map((step) => {
    const rawArg = step.rawArg ?? step.value;
    if (isMsysArgConversionExcluded(rawArg, exclValue)) {
      return { kind: step.kind, value: step.value };
    }
    const converted = msysDrivePathToWindows(step.value, platform);
    return { kind: step.kind, value: converted ?? step.value };
  });
}

export function collectCargoTargetSteps(preSubcommandArgs, cargoTestArgs, { includeRawArg = false, globalChdirs } = {}) {
  const chdirs = Array.isArray(globalChdirs) ? globalChdirs : scanCargoGlobalArgs(preSubcommandArgs).chdirs;
  const steps = chdirs.map((step) => (
    includeRawArg
      ? { kind: "chdir", value: step.value, rawArg: step.rawArg ?? step.value }
      : { kind: "chdir", value: step.value }
  ));
  const { manifestPath, manifestRawArg } = scanCargoTestArgs(cargoTestArgs);
  if (manifestPath) {
    steps.push(includeRawArg
      ? { kind: "manifest", value: manifestPath, rawArg: manifestRawArg }
      : { kind: "manifest", value: manifestPath });
  }
  return { steps, hasExplicitManifest: manifestPath !== undefined };
}

export function resolveWindowsTargetSteps(baseWinCwd, steps) {
  let current = baseWinCwd;
  const intermediateChdirs = [];
  for (let index = 0; index < steps.length; index += 1) {
    const step = steps[index];
    const raw = String(step.value);
    let next;
    if (isWindowsAbsolutePath(raw, { allowForwardUnc: true })) {
      const winRaw = raw.startsWith("//")
        ? `\\\\${raw.slice(2).replaceAll("/", "\\")}`
        : raw;
      next = win32Path.normalize(winRaw);
    } else if (isWindowsDriveRelativePath(raw)) {
      const targetDrive = raw[0].toUpperCase();
      const cwdDrive = typeof current === "string"
        ? /^([a-zA-Z]):[\\/]/u.exec(current)?.[1]?.toUpperCase()
        : undefined;
      if (!cwdDrive || cwdDrive !== targetDrive) {
        return {
          unresolvedDriveRelative: {
            target: raw,
            base: current ?? "<unknown>",
          },
        };
      }
      next = win32Path.resolve(current, raw.slice(2).replaceAll("/", "\\"));
    } else {
      if (typeof current !== "string" || !current) {
        return { needsBase: true };
      }
      next = win32Path.resolve(current, raw.replaceAll("/", "\\"));
    }
    if (step.kind === "chdir" && index < steps.length - 1) {
      intermediateChdirs.push(next);
    }
    current = step.kind === "manifest" ? win32Path.dirname(next) : next;
  }
  return {
    path: current,
    ...(intermediateChdirs.length > 0 ? { intermediateChdirs } : {}),
  };
}

// Mirrors scripts/test-rust.sh's WSL -> Windows Cargo interop detection so the
// launcher enforces Windows's 67-byte Rust fixture budget before any stage runs
// even when Node itself runs under Linux/WSL. When the caller already resolved
// the Cargo binary that will be passed as TERMAL_TEST_CARGO (as `full`/`live`
// gates do), `resolvedCargo` takes precedence over PATH auto-detection.
export function wslWrapperUsesWindowsInterop(
  root,
  env = process.env,
  hostPlatform = process.platform,
  { resolvedCargo } = {},
) {
  if (!envValue(env, "WSL_INTEROP", "linux")) return false;
  if (resolvedCargo !== undefined) {
    return resolvedCargo.length > 0 && /\.exe$/iu.test(resolvedCargo);
  }
  const logicalRoot = typeof root === "string" && root.startsWith("/")
    ? posixPath.resolve(root)
    : String(root ?? "");
  const explicitCargo = envValue(env, "TERMAL_TEST_CARGO", "linux");
  if (explicitCargo !== undefined && explicitCargo.length > 0) {
    const resolvedExplicit = findExecutableOnPath(explicitCargo, env, logicalRoot, hostPlatform);
    return resolvedExplicit !== undefined && /\.exe$/iu.test(resolvedExplicit);
  }
  if (!/^\/mnt\/[a-zA-Z]\//u.test(logicalRoot)) return false;
  return findExecutableOnPath("cargo.exe", env, logicalRoot, hostPlatform) !== undefined;
}

function isCargoManifestFile(path, statFn = statSync) {
  try {
    return statFn(path).isFile();
  } catch {
    return false;
  }
}

function findCargoManifestDirectory(startDir, statFn = statSync) {
  const isWin = isWindowsAbsolutePath(startDir);
  const pathOps = isWin ? win32Path : { join, dirname };
  const normalizedStart = isWin ? win32Path.resolve(startDir) : startDir;
  let cursor = normalizedStart;
  while (true) {
    if (isCargoManifestFile(pathOps.join(cursor, "Cargo.toml"), statFn)) return cursor;
    const parent = pathOps.dirname(cursor);
    if (parent === cursor) return normalizedStart;
    cursor = parent;
  }
}

function stageEnvVarOverride(overrides, varName, platform) {
  if (!overrides) return { kind: "inherit" };
  const target = platform === "win32" ? varName.toUpperCase() : varName;
  const matches = (name) => (
    platform === "win32"
      ? name.toUpperCase() === target
      : name === target
  );
  let foundSet = false;
  let lastValue;
  for (const [name, value] of Object.entries(overrides.set ?? {})) {
    if (matches(name)) {
      foundSet = true;
      lastValue = String(value);
    }
  }
  if (foundSet) {
    return { kind: "set", value: lastValue };
  }
  if (overrides.clear || (overrides.unset ?? []).some(matches)) {
    return { kind: "unset" };
  }
  return { kind: "inherit" };
}

function wrapperStageUserTempOverride(overrides, platform) {
  const state = stageEnvVarOverride(overrides, "TERMAL_TEST_USER_TEMP", platform);
  if (state.kind === "inherit") return { kind: "inherit" };
  if (state.kind === "set" && state.value.length > 0) return { kind: "set", value: state.value };
  return { kind: "runtime" };
}

function applyStageEnvOverrides(env, overrides, platform = "linux") {
  if (!overrides) return env;
  const effective = overrides.clear ? {} : { ...env };
  for (const name of overrides.unset ?? []) {
    if (platform === "win32") {
      for (const existing of Object.keys(effective)) {
        if (existing.toUpperCase() === name.toUpperCase()) delete effective[existing];
      }
    } else {
      delete effective[name];
    }
  }
  for (const [name, value] of Object.entries(overrides.set ?? {})) {
    setEnvValue(effective, name, value, platform);
  }
  return effective;
}

function overridesInvalidateResolvedCargo(overrides, resolvedCargo) {
  if (!overrides) return false;
  if (overrides.clear) return true;
  const unset = new Set(overrides.unset ?? []);
  const set = overrides.set ?? {};
  if (unset.has("TERMAL_TEST_CARGO") || Object.prototype.hasOwnProperty.call(set, "TERMAL_TEST_CARGO")) {
    return true;
  }
  const changesPath = unset.has("PATH") || Object.prototype.hasOwnProperty.call(set, "PATH");
  if (!changesPath) return false;
  if (typeof resolvedCargo !== "string" || resolvedCargo.length === 0) return false;
  const normalized = resolvedCargo.replaceAll("\\", "/");
  return !posixPath.isAbsolute(normalized);
}

function translateWslPosixPath(windowsPath, env, translatePath) {
  if (translatePath) {
    try {
      const translated = translatePath(windowsPath, env, "to-posix");
      if (typeof translated === "string" && translated.trim()) {
        return { path: translated.trim() };
      }
      return { error: "wslpath -u returned empty output" };
    } catch (error) {
      return { error: error?.message ?? String(error) };
    }
  }
  const wslpath = spawnSync("wslpath", ["-u", windowsPath], {
    env,
    encoding: "utf8",
    windowsHide: true,
  });
  if (wslpath.error || wslpath.status !== 0) {
    const detail = wslpath.error?.message ?? wslpath.stderr?.trim() ?? `exit ${wslpath.status}`;
    return { error: `wslpath -u failed: ${detail}` };
  }
  const translated = (wslpath.stdout ?? "").replace(/\r?\n$/u, "");
  return translated ? { path: translated } : { error: "wslpath -u returned empty output" };
}

function resolvePosixChdirSteps(baseCwd, posixChdirs, { realpathFn, statFn }) {
  if (typeof baseCwd !== "string" || !baseCwd || !isAbsolute(baseCwd)) {
    throw new Error(`Repository root must be an absolute path: ${baseCwd}`);
  }
  let current;
  try {
    current = realpathFn(baseCwd);
  } catch (error) {
    throw new Error(
      `cannot resolve canonical path for stage working directory ${baseCwd}: ${error.code ?? error.message}`,
      { cause: error },
    );
  }
  let baseStat;
  try {
    baseStat = statFn(current);
  } catch (error) {
    throw new Error(
      `cannot inspect stage working directory ${baseCwd}: ${error.code ?? error.message}`,
      { cause: error },
    );
  }
  if (!baseStat.isDirectory()) {
    throw new Error(`stage working directory ${baseCwd} is not a directory`);
  }
  for (const rawStep of posixChdirs) {
    const step = String(rawStep);
    if (!step) {
      throw new Error("cannot resolve empty env -C working directory operand");
    }
    // Concatenate without lexical path.resolve/path.join normalization so OS
    // realpath resolves symlinks before `..` in POSIX chdir execution order.
    const candidate = step.startsWith("/")
      ? step
      : (current === "/" ? `/${step}` : `${current}/${step}`);
    let next;
    try {
      next = realpathFn(candidate);
    } catch (error) {
      throw new Error(
        `cannot resolve env -C working directory ${step} from ${current}: ${error.code ?? error.message}`,
        { cause: error },
      );
    }
    let nextStat;
    try {
      nextStat = statFn(next);
    } catch (error) {
      throw new Error(
        `cannot inspect env -C working directory ${step} (${next}): ${error.code ?? error.message}`,
        { cause: error },
      );
    }
    if (!nextStat.isDirectory()) {
      throw new Error(`env -C working directory ${step} (${next}) is not a directory`);
    }
    current = next;
  }
  return current;
}

function resolvePosixShellLogicalCwd(physicalCwd, stageEnv, { realpathFn }) {
  const rawPwd = envValue(stageEnv, "PWD", "linux");
  if (typeof rawPwd !== "string" || !rawPwd.startsWith("/") || rawPwd.includes("\0")) {
    return physicalCwd;
  }
  if (rawPwd.split("/").some((segment) => segment === "." || segment === "..")) {
    return physicalCwd;
  }
  try {
    if (realpathFn(rawPwd) === physicalCwd) {
      return rawPwd;
    }
  } catch {
    // Only ignore lookup failures while validating optional PWD; fall back to physical cwd.
  }
  return physicalCwd;
}

function resolvePosixWrapperScriptRepoRoot(cwdAfterEnv, scriptPath, { realpathFn, statFn, stageEnv }) {
  // Match scripts/test-rust.sh's default logical `cd "$(dirname "$0")/.."`
  // after `env -C` has already resolved `cwdAfterEnv` physically: retain
  // validated logical PWD when it names the same physical directory, reduce
  // `dirname(scriptPath)/..` lexically against that shell cwd, then
  // canonicalize and validate the resulting checkout directory.
  const shellCwd = resolvePosixShellLogicalCwd(cwdAfterEnv, stageEnv, { realpathFn });
  const scriptDir = posixPath.dirname(String(scriptPath));
  const logicalRepoRoot = posixPath.resolve(shellCwd, scriptDir, "..");
  let canonical;
  try {
    canonical = realpathFn(logicalRepoRoot);
  } catch (error) {
    throw new Error(
      `cannot resolve canonical path for wrapper checkout ${logicalRepoRoot}: ${error.code ?? error.message}`,
      { cause: error },
    );
  }
  let stat;
  try {
    stat = statFn(canonical);
  } catch (error) {
    throw new Error(
      `cannot inspect wrapper checkout ${logicalRepoRoot} (${canonical}): ${error.code ?? error.message}`,
      { cause: error },
    );
  }
  if (!stat.isDirectory()) {
    throw new Error(`wrapper checkout ${logicalRepoRoot} (${canonical}) is not a directory`);
  }
  return { logical: logicalRepoRoot, canonical };
}

function wslWrapperTargetUsesWindowsInterop(
  interopTarget,
  env,
  overrides,
  hostPlatform,
  resolvedCargo,
  translatePath,
  fallbackCwd,
  { realpathFn = realpathSync.native, statFn = statSync } = {},
) {
  const baseEnv = typeof resolvedCargo === "string" && resolvedCargo.length > 0
    ? { ...env, TERMAL_TEST_CARGO: resolvedCargo.replaceAll("\\", "/") }
    : env;
  const stageEnv = applyStageEnvOverrides(baseEnv, overrides, "linux");
  const effectiveResolvedCargo = overridesInvalidateResolvedCargo(overrides, resolvedCargo)
    ? undefined
    : resolvedCargo;
  if (typeof interopTarget === "object" && interopTarget !== null && interopTarget.barePathLookup) {
    if (!envValue(stageEnv, "WSL_INTEROP", "linux")) return false;
    if (effectiveResolvedCargo !== undefined) {
      return effectiveResolvedCargo.length > 0 && /\.exe$/iu.test(effectiveResolvedCargo);
    }
    const explicitCargo = envValue(stageEnv, "TERMAL_TEST_CARGO", "linux");
    if (explicitCargo !== undefined && explicitCargo.length > 0) {
      const resolved = findExecutableOnPath(explicitCargo, stageEnv, fallbackCwd, hostPlatform);
      return resolved !== undefined && /\.exe$/iu.test(resolved);
    }
    return false;
  }
  let interopPath = typeof interopTarget === "string" ? interopTarget : interopTarget.path;
  if (typeof interopTarget === "object" && interopTarget !== null && interopTarget.windowsPath) {
    const translated = translateWslPosixPath(interopPath, env, translatePath);
    if (translated.path && isAbsolute(translated.path)) {
      interopPath = translated.path;
    } else {
      // A Win32-addressed wrapper script path that cannot be translated still
      // targets Windows; evaluate explicit override or cargo.exe on PATH.
      if (!envValue(stageEnv, "WSL_INTEROP", "linux")) return false;
      if (effectiveResolvedCargo !== undefined) {
        return effectiveResolvedCargo.length > 0 && /\.exe$/iu.test(effectiveResolvedCargo);
      }
      const explicitCargo = envValue(stageEnv, "TERMAL_TEST_CARGO", "linux");
      if (explicitCargo !== undefined && explicitCargo.length > 0) {
        const resolved = findExecutableOnPath(explicitCargo, stageEnv, fallbackCwd, hostPlatform);
        return resolved !== undefined && /\.exe$/iu.test(resolved);
      }
      return findExecutableOnPath("cargo.exe", stageEnv, fallbackCwd, hostPlatform) !== undefined;
    }
  } else if (
    typeof interopTarget === "object" &&
    interopTarget !== null &&
    (
      (Array.isArray(interopTarget.posixChdirs) && interopTarget.posixChdirs.length > 0) ||
      Boolean(interopTarget.wrapperScriptPath)
    )
  ) {
    try {
      const resolvedCwd = resolvePosixChdirSteps(
        interopTarget.posixChdirsBase ?? interopPath,
        interopTarget.posixChdirs ?? [],
        { realpathFn, statFn },
      );
      interopPath = interopTarget.wrapperScriptPath
        ? resolvePosixWrapperScriptRepoRoot(resolvedCwd, interopTarget.wrapperScriptPath, { realpathFn, statFn, stageEnv }).logical
        : resolvedCwd;
    } catch {
      // Fall back to the stage root so WSL interop still runs target validation
      // and reports the unresolvable env -C operand cleanly.
      interopPath = fallbackCwd;
    }
  }
  return wslWrapperUsesWindowsInterop(interopPath, stageEnv, hostPlatform, {
    resolvedCargo: effectiveResolvedCargo,
  });
}

function driveRelativeError(unresolved, underWsl = false) {
  const drive = unresolved.target.slice(0, 2);
  const suffix = underWsl ? " under WSL" : "";
  return new Error(
    `cannot resolve drive-relative Windows checkout target ${unresolved.target} for fixture directory budget preflight${suffix} (current directory on drive ${drive} is unknown from ${unresolved.base}); pass an absolute path such as ${drive}\\... (docs/test.md)`,
  );
}

function unresolvedWin32EnvChdirError(unresolved) {
  return new Error(
    `cannot resolve Windows checkout target ${unresolved.target || "<empty>"} from env -C for fixture directory budget preflight (${unresolved.reason}); pass an absolute Windows path such as C:\\... or an MSYS drive path such as /c/... (docs/test.md)`,
  );
}

function unresolvedWin32MsysCargoPathError(unresolved) {
  const optionLabel = unresolved.kind === "chdir" ? "Cargo -C" : "Cargo --manifest-path";
  const tokenNote = unresolved.rawArg && unresolved.rawArg !== unresolved.target
    ? ` (token ${unresolved.rawArg})`
    : "";
  return new Error(
    `cannot resolve Windows checkout target ${unresolved.target}${tokenNote} from ${optionLabel} under MSYS for fixture directory budget preflight (non-drive MSYS POSIX mount path cannot be mapped to a Windows directory without running MSYS); pass an absolute Windows path such as C:\\... or an MSYS drive path such as /c/... (docs/test.md)`,
  );
}

function translateWslWindowsPath(posixPath, env, translatePath, label = "test temporary directory") {
  if (translatePath) {
    const translated = translatePath(posixPath, env);
    if (typeof translated !== "string" || !translated.trim()) {
      throw new Error(`cannot translate ${label} for WSL Windows Cargo interop: ${posixPath}`);
    }
    return translated.trim();
  }
  const wslpath = spawnSync("wslpath", ["-w", posixPath], {
    env,
    encoding: "utf8",
    windowsHide: true,
  });
  if (wslpath.error || wslpath.status !== 0) {
    const detail = wslpath.error?.message ?? wslpath.stderr?.trim() ?? `exit ${wslpath.status}`;
    throw new Error(
      `cannot translate ${label} for WSL Windows Cargo interop via wslpath -w (${posixPath}): ${detail}`,
    );
  }
  const translated = (wslpath.stdout ?? "").replace(/\r?\n$/u, "");
  if (!translated) {
    throw new Error(
      `cannot translate ${label} for WSL Windows Cargo interop via wslpath -w (${posixPath}): empty output`,
    );
  }
  return translated;
}

export function checkWindowsRepositoryFixtureDirectoryBudget(
  root,
  { canonicalRepoTmpOverride, canonicalRootOverride, fsOps } = {},
) {
  const lstatFn = fsOps?.lstatSync ?? lstatSync;
  const realpathFn = fsOps?.realpathSyncNative ?? realpathSync.native;
  let canonicalRepoTmp;
  if (canonicalRepoTmpOverride !== undefined) {
    canonicalRepoTmp = stripWindowsVerbatimPrefix(canonicalRepoTmpOverride);
  } else if (canonicalRootOverride !== undefined) {
    canonicalRepoTmp = win32Path.join(stripWindowsVerbatimPrefix(canonicalRootOverride), ".tmp");
  } else {
    const rootIsWindows = typeof root === "string" && isWindowsAbsolutePath(root);
    if (typeof root !== "string" || !root || (!isAbsolute(root) && !rootIsWindows)) {
      throw new Error(`Repository root must be an absolute path: ${root}`);
    }
    const joinPath = rootIsWindows ? win32Path.join : join;
    const repoTmp = joinPath(root, ".tmp");
    let tmpMeta;
    try {
      tmpMeta = lstatFn(repoTmp);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
    if (tmpMeta) {
      if (tmpMeta.isSymbolicLink() || !tmpMeta.isDirectory()) {
        throw new Error(`Test temporary directory is not a plain directory (link?): ${repoTmp}`);
      }
      canonicalRepoTmp = stripWindowsVerbatimPrefix(realpathFn(repoTmp));
    } else {
      const canonicalRoot = stripWindowsVerbatimPrefix(realpathFn(root));
      const canonicalJoin = isWindowsAbsolutePath(canonicalRoot) ? win32Path.join : joinPath;
      canonicalRepoTmp = canonicalJoin(canonicalRoot, ".tmp");
    }
  }
  const effectiveBytes = Buffer.byteLength(canonicalRepoTmp, "utf8");
  if (effectiveBytes > WINDOWS_FIXTURE_DIRECTORY_BUDGET) {
    throw new Error(
      `Windows Rust fixture directory budget exceeded for repository-local fixtures (${effectiveBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes for ${canonicalRepoTmp}); use a shallower checkout or worktree (at most ${maxRepositoryCheckoutBytes} bytes; TERMAL_TEST_USER_TEMP does not move <checkout>\\.tmp) (docs/test.md)`,
    );
  }
}

function checkWindowsFixturePathBudget(measuredPath, { maxUserTempBytes } = {}) {
  const effectiveBytes = Buffer.byteLength(measuredPath, "utf8");
  if (effectiveBytes > WINDOWS_FIXTURE_DIRECTORY_BUDGET) {
    const limitHint = Number.isSafeInteger(maxUserTempBytes) && maxUserTempBytes > 0
      ? ` (at most ${maxUserTempBytes} bytes)`
      : "";
    throw new Error(
      `Windows Rust fixture directory budget exceeded (${effectiveBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes for ${measuredPath}); set TERMAL_TEST_USER_TEMP to a shorter local path${limitHint} or move the checkout to a shorter root (docs/test.md)`,
    );
  }
}

function checkWindowsFixtureDirectoryBudget(
  productTestsRoot,
  explicitRunRoot,
  mode = "wrapper",
  { canonicalTestsRootOverride, fsOps } = {},
) {
  const realpathFn = fsOps?.realpathSyncNative ?? realpathSync.native;
  const canonicalTestsRoot = stripWindowsVerbatimPrefix(
    canonicalTestsRootOverride ?? realpathFn(productTestsRoot),
  );
  const joinPath = isWindowsAbsolutePath(canonicalTestsRoot) ? win32Path.join : join;
  const canonicalWrapperRunRoot = joinPath(canonicalTestsRoot, "run-XXXXXX");
  const canonicalExplicitRunRoot = explicitRunRoot
    ? joinPath(canonicalTestsRoot, basename(resolve(explicitRunRoot)))
    : undefined;
  let measuredPath;
  let maxUserTempBytes;
  if (mode === "direct" && canonicalExplicitRunRoot) {
    measuredPath = canonicalExplicitRunRoot;
  } else {
    const wrapperBytes = Buffer.byteLength(canonicalWrapperRunRoot, "utf8");
    const explicitBytes = canonicalExplicitRunRoot
      ? Buffer.byteLength(canonicalExplicitRunRoot, "utf8")
      : 0;
    if (explicitBytes > wrapperBytes) {
      measuredPath = canonicalExplicitRunRoot;
    } else {
      measuredPath = canonicalWrapperRunRoot;
      maxUserTempBytes = maxWrapperUserTempBytes;
    }
  }
  checkWindowsFixturePathBudget(measuredPath, { maxUserTempBytes });
}

export function prepareLauncherTestTemp({
  root,
  repositoryRoots,
  wrapperInteropRoots,
  directTempStages,
  env = process.env,
  platform = process.platform,
  osTmpDir,
  enforceWindowsFixtureBudget = false,
  hasDirectWin32 = false,
  resolvedCargo,
  prepareWindowsInteropEnv = false,
  translateWslPath,
  fsOps,
} = {}) {
  const lstatFn = fsOps?.lstatSync ?? lstatSync;
  const realpathFn = fsOps?.realpathSyncNative ?? realpathSync.native;
  const statFn = fsOps?.statSync ?? statSync;
  const lstatIfPresentWithOps = (path) => {
    try {
      return lstatFn(path);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      return undefined;
    }
  };
  const existingPlainDirectoryWithOps = (path) => {
    const metadata = lstatIfPresentWithOps(path);
    if (!metadata) return false;
    if (metadata.isSymbolicLink() || !metadata.isDirectory()) {
      throw new Error(`Test temporary directory is not a plain directory (link?): ${path}`);
    }
    return true;
  };
  const explicitUserTemp = envValue(env, "TERMAL_TEST_USER_TEMP", platform);
  const explicitRunRoot = envValue(env, "TERMAL_TEST_RUN_ROOT", platform);
  let defaultTarget;
  let selectedUserTemp;
  if (explicitUserTemp !== undefined) {
    selectedUserTemp = validateUserTempPath(explicitUserTemp);
    if (explicitRunRoot !== undefined) {
      validateExplicitRunRootPath(explicitRunRoot, join(selectedUserTemp, productName, "tests"));
    }
  } else if (explicitRunRoot !== undefined) {
    const legacyOsTemp = validateUserTempPath(inheritedOsTemp(env, platform, osTmpDir));
    const legacyTestsRoot = join(legacyOsTemp, productName, "tests");
    let matchedLegacy = false;
    try {
      validateExplicitRunRootPath(explicitRunRoot, legacyTestsRoot);
      matchedLegacy = true;
    } catch {
      // Fall through to check against the repository-local default root.
    }
    if (matchedLegacy) {
      selectedUserTemp = legacyOsTemp;
    } else {
      defaultTarget = resolveDefaultRepositoryUserTemp(root, env);
      const repoTestsRoot = join(resolve(defaultTarget.userTemp), productName, "tests");
      validateExplicitRunRootPath(explicitRunRoot, [repoTestsRoot, legacyTestsRoot]);
      selectedUserTemp = defaultTarget.userTemp;
    }
  } else {
    defaultTarget = resolveDefaultRepositoryUserTemp(root, env);
    selectedUserTemp = defaultTarget.userTemp;
  }

  const wslInteropActive = platform === "linux" && Boolean(envValue(env, "WSL_INTEROP", "linux"));

  const hasDirectWin32Target = Boolean(hasDirectWin32) || enforceWindowsFixtureBudget === "direct-win32" || (
    Array.isArray(repositoryRoots) &&
    repositoryRoots.some((target) => typeof target === "object" && target !== null && target.stageKind === "direct-win32")
  );
  const effectiveWrapperInteropRoots = Array.isArray(wrapperInteropRoots) && wrapperInteropRoots.length > 0
    ? wrapperInteropRoots
    : (enforceWindowsFixtureBudget && enforceWindowsFixtureBudget !== "direct" && enforceWindowsFixtureBudget !== "direct-win32"
      ? [{ windowsPath: false, path: root }]
      : []);
  const wslInteropWrappers = wslInteropActive
    ? effectiveWrapperInteropRoots.filter((entry) =>
      wslWrapperTargetUsesWindowsInterop(
        entry,
        env,
        entry.envOverrides,
        process.platform,
        resolvedCargo,
        translateWslPath,
        root,
        { realpathFn, statFn },
      ))
    : [];
  const anyWrapperUsesWslInterop = wslInteropWrappers.length > 0;
  const wslNeedsBudget = wslInteropActive && Boolean(enforceWindowsFixtureBudget) && (
    hasDirectWin32Target || anyWrapperUsesWslInterop
  );
  const wslNeedsEnvHandoff = wslInteropActive && (
    prepareWindowsInteropEnv || hasDirectWin32Target
  );
  if (enforceWindowsFixtureBudget) {
    const targets = Array.isArray(repositoryRoots)
      ? repositoryRoots
      : [{ windowsPath: false, path: root }];
    for (const target of targets) {
      let targetPath = typeof target === "string" ? target : target.path;
      const isWindowsTarget = typeof target === "object" && target !== null && Boolean(target.windowsPath);
      const findManifestUpward = typeof target === "object" && target !== null && Boolean(target.findManifestUpward);
      const stageKind = typeof target === "object" && target !== null ? target.stageKind : undefined;
      const unresolvedEnvDriveRelative = typeof target === "object" && target !== null
        ? target.unresolvedEnvDriveRelative
        : undefined;
      const unresolvedDriveRelative = typeof target === "object" && target !== null
        ? target.unresolvedDriveRelative
        : undefined;
      const unresolvedEnvChdir = typeof target === "object" && target !== null
        ? target.unresolvedEnvChdir
        : undefined;
      const unresolvedMsysCargoPath = typeof target === "object" && target !== null
        ? target.unresolvedMsysCargoPath
        : undefined;
      const fromEnvChdir = typeof target === "object" && target !== null && Boolean(target.fromEnvChdir);
      const envChdirDirs = typeof target === "object" && target !== null && Array.isArray(target.envChdirDirs)
        ? target.envChdirDirs
        : [];
      const windowsBasePosixCwd = typeof target === "object" && target !== null
        ? target.windowsBasePosixCwd
        : undefined;
      const posixChdirsBase = typeof target === "object" && target !== null
        ? target.posixChdirsBase
        : undefined;
      const posixChdirs = typeof target === "object" && target !== null && Array.isArray(target.posixChdirs) && target.posixChdirs.length > 0
        ? target.posixChdirs
        : undefined;
      const wrapperScriptPath = typeof target === "object" && target !== null
        ? target.wrapperScriptPath
        : undefined;
      const windowsSteps = typeof target === "object" && target !== null && Array.isArray(target.windowsSteps)
        ? target.windowsSteps
        : undefined;
      let intermediateChdirs = typeof target === "object" && target !== null && Array.isArray(target.intermediateChdirs)
        ? target.intermediateChdirs
        : [];
      let effectiveUnresolvedMsysCargoPath = unresolvedMsysCargoPath;
      let effectiveUnresolvedDriveRelative = unresolvedDriveRelative;
      let skipRepositoryBudgetCheck = typeof target === "object" && target !== null && Boolean(target.skipRepositoryBudgetCheck);
      if (platform === "win32") {
        if (unresolvedEnvChdir) {
          throw unresolvedWin32EnvChdirError(unresolvedEnvChdir);
        }
        if (unresolvedEnvDriveRelative) {
          throw driveRelativeError(unresolvedEnvDriveRelative, false);
        }
        if (
          typeof target === "object" &&
          target !== null &&
          Array.isArray(target.msysCargoSteps) &&
          target.msysCargoSteps.length > 0
        ) {
          const stageEnv = applyStageEnvOverrides(env, target.envOverrides, "win32");
          const msysExcl = envValue(stageEnv, "MSYS2_ARG_CONV_EXCL", "win32");
          if (typeof msysExcl === "string" && msysExcl.length > 0) {
            effectiveUnresolvedMsysCargoPath = findUnresolvedMsysCargoPath(
              target.msysCargoSteps,
              "win32",
              msysExcl,
            );
            if (!effectiveUnresolvedMsysCargoPath) {
              const effectiveSteps = convertMsysCargoSteps(target.msysCargoSteps, "win32", msysExcl);
              const firstStepAbsolute = isWindowsAbsolutePath(effectiveSteps[0].value, { allowForwardUnc: true });
              if (target.barePathLookup && !firstStepAbsolute) {
                skipRepositoryBudgetCheck = true;
                effectiveUnresolvedDriveRelative = undefined;
              } else {
                const resolved = resolveWindowsTargetSteps(
                  firstStepAbsolute ? undefined : target.msysBaseCwd,
                  effectiveSteps,
                );
                if (resolved.unresolvedDriveRelative) {
                  effectiveUnresolvedDriveRelative = resolved.unresolvedDriveRelative;
                } else {
                  effectiveUnresolvedDriveRelative = undefined;
                  targetPath = resolved.path;
                }
              }
            }
          }
        }
        if (effectiveUnresolvedMsysCargoPath) {
          throw unresolvedWin32MsysCargoPathError(effectiveUnresolvedMsysCargoPath);
        }
        if (effectiveUnresolvedDriveRelative) {
          throw driveRelativeError(effectiveUnresolvedDriveRelative, false);
        }
        for (const chdirDir of envChdirDirs) {
          const chdirMeta = lstatIfPresentWithOps(chdirDir);
          if (!chdirMeta) {
            throw new Error(
              `cannot resolve Windows checkout target ${chdirDir} from env -C for fixture directory budget preflight (directory does not exist); pass an existing absolute Windows path such as C:\\... or an MSYS drive path such as /c/... (docs/test.md)`,
            );
          }
          let resolvedChdirStat;
          try {
            resolvedChdirStat = statFn(chdirDir);
          } catch (error) {
            throw new Error(
              `cannot inspect Windows checkout target ${chdirDir} from env -C for fixture directory budget preflight (${error.code ?? error.message}); pass an existing absolute Windows directory (docs/test.md)`,
              { cause: error },
            );
          }
          if (!resolvedChdirStat.isDirectory()) {
            throw new Error(
              `cannot resolve Windows checkout target ${chdirDir} from env -C for fixture directory budget preflight (not a directory); pass an existing absolute Windows directory (docs/test.md)`,
            );
          }
        }
        if (skipRepositoryBudgetCheck) continue;
        if (targetPath !== root) {
          const targetMeta = lstatIfPresentWithOps(targetPath);
          if (!targetMeta) {
            if (fromEnvChdir) {
              throw new Error(
                `cannot resolve Windows checkout target ${targetPath} from env -C for fixture directory budget preflight (directory does not exist); pass an existing absolute Windows path such as C:\\... or an MSYS drive path such as /c/... (docs/test.md)`,
              );
            }
            continue;
          }
          if (fromEnvChdir) {
            let resolvedTargetStat;
            try {
              resolvedTargetStat = statFn(targetPath);
            } catch (error) {
              throw new Error(
                `cannot inspect Windows checkout target ${targetPath} from env -C for fixture directory budget preflight (${error.code ?? error.message}); pass an existing absolute Windows directory (docs/test.md)`,
                { cause: error },
              );
            }
            if (!resolvedTargetStat.isDirectory()) {
              throw new Error(
                `cannot resolve Windows checkout target ${targetPath} from env -C for fixture directory budget preflight (not a directory); pass an existing absolute Windows directory (docs/test.md)`,
              );
            }
          }
        }
        if (findManifestUpward) {
          targetPath = findCargoManifestDirectory(targetPath, statFn);
        }
        checkWindowsRepositoryFixtureDirectoryBudget(targetPath, { fsOps });
      } else if (wslInteropActive) {
        let targetUsesWslWindowsBudget;
        if (stageKind === "direct") {
          targetUsesWslWindowsBudget = false;
        } else if (stageKind === "direct-win32") {
          targetUsesWslWindowsBudget = true;
        } else if (stageKind === "wrapper") {
          targetUsesWslWindowsBudget = wslWrapperTargetUsesWindowsInterop(
            {
              windowsPath: Boolean(target.interopRootWindows),
              path: target.interopRoot ?? root,
              ...(target.barePathLookup ? { barePathLookup: true } : {}),
              ...(posixChdirsBase ? { posixChdirsBase } : {}),
              ...(posixChdirs ? { posixChdirs } : {}),
              ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
            },
            env,
            target.envOverrides,
            process.platform,
            resolvedCargo,
            translateWslPath,
            root,
            { realpathFn, statFn },
          );
        } else {
          targetUsesWslWindowsBudget = wslNeedsBudget;
        }
        if (!targetUsesWslWindowsBudget) continue;
        if (stageKind === "direct-win32") {
          const envConflict = findWslDirectWin32EnvConflict(target.envOverrides);
          if (envConflict) {
            throw wslDirectWin32EnvConflictError(envConflict);
          }
        }
        const targetStageEnv = wrapperScriptPath
          ? applyStageEnvOverrides(env, target.envOverrides, "linux")
          : env;
        if (posixChdirs && posixChdirsBase) {
          try {
            const resolvedBasePosix = resolvePosixChdirSteps(posixChdirsBase, posixChdirs, { realpathFn, statFn });
            if (wrapperScriptPath) {
              resolvePosixWrapperScriptRepoRoot(resolvedBasePosix, wrapperScriptPath, {
                realpathFn,
                statFn,
                stageEnv: targetStageEnv,
              });
            }
          } catch (error) {
            const described = posixChdirs.join(" -> ");
            throw new Error(
              `cannot canonicalize Windows checkout target ${described} for fixture directory budget preflight under WSL (${error.message}); pass an accessible WSL POSIX path (for example /mnt/c/...) for env -C, or run on native Windows (docs/test.md)`,
              { cause: error },
            );
          }
        }
        if (skipRepositoryBudgetCheck) continue;
        if (unresolvedDriveRelative) {
          throw driveRelativeError(unresolvedDriveRelative, true);
        }
        if (windowsBasePosixCwd && windowsSteps) {
          let resolvedBasePosix;
          if (posixChdirs) {
            try {
              resolvedBasePosix = resolvePosixChdirSteps(windowsBasePosixCwd, posixChdirs, { realpathFn, statFn });
            } catch (error) {
              const described = posixChdirs.join(" -> ");
              throw new Error(
                `cannot canonicalize Windows checkout target ${described} for fixture directory budget preflight under WSL (${error.message}); pass an accessible WSL POSIX path (for example /mnt/c/...) for env -C, or run on native Windows (docs/test.md)`,
                { cause: error },
              );
            }
          }
          let baseWinCwd;
          try {
            if (!posixChdirs) {
              resolvedBasePosix = realpathFn(windowsBasePosixCwd);
            }
            const canonicalBasePosix = wrapperScriptPath
              ? resolvePosixWrapperScriptRepoRoot(resolvedBasePosix, wrapperScriptPath, {
                realpathFn,
                statFn,
                stageEnv: targetStageEnv,
              }).canonical
              : resolvedBasePosix;
            baseWinCwd = stripWindowsVerbatimPrefix(
              translateWslWindowsPath(canonicalBasePosix, env, translateWslPath, "stage working directory"),
            );
          } catch (error) {
            const described = windowsSteps.map((step) => step.value).join(" -> ");
            throw new Error(
              `cannot canonicalize Windows checkout target ${described} for fixture directory budget preflight under WSL (failed to translate stage working directory ${windowsBasePosixCwd}: ${error.message}); pass an absolute Windows path or use a checkout mounted under WSL (docs/test.md)`,
              { cause: error },
            );
          }
          const resolved = resolveWindowsTargetSteps(baseWinCwd, windowsSteps);
          if (resolved.unresolvedDriveRelative) {
            throw driveRelativeError(resolved.unresolvedDriveRelative, true);
          }
          targetPath = resolved.path;
          if (resolved.intermediateChdirs) {
            intermediateChdirs = resolved.intermediateChdirs;
          }
        } else if ((posixChdirs || wrapperScriptPath) && !posixChdirsBase && !isWindowsTarget) {
          try {
            const resolvedPosix = resolvePosixChdirSteps(targetPath, posixChdirs ?? [], { realpathFn, statFn });
            targetPath = wrapperScriptPath
              ? resolvePosixWrapperScriptRepoRoot(resolvedPosix, wrapperScriptPath, {
                realpathFn,
                statFn,
                stageEnv: targetStageEnv,
              }).canonical
              : resolvedPosix;
          } catch (error) {
            if (posixChdirs) {
              const described = posixChdirs.join(" -> ");
              throw new Error(
                `cannot canonicalize Windows checkout target ${described} for fixture directory budget preflight under WSL (${error.message}); pass an accessible WSL POSIX path (for example /mnt/c/...) for env -C, or run on native Windows (docs/test.md)`,
                { cause: error },
              );
            }
            if (targetPath !== root && !lstatIfPresentWithOps(targetPath)) continue;
            throw error;
          }
        }
        for (const chdirTarget of intermediateChdirs) {
          const failChdir = (reason, cause) => new Error(
            `cannot canonicalize Windows checkout target ${chdirTarget} for fixture directory budget preflight under WSL (${reason}); use a checkout on a drive mounted and accessible under WSL, pass an absolute Windows path on a mounted drive (for example C:\\...), or run on native Windows (docs/test.md)`,
            cause ? { cause } : undefined,
          );
          const translated = translateWslPosixPath(chdirTarget, env, translateWslPath);
          if (!translated.path || !isAbsolute(translated.path)) {
            throw failChdir(translated.error ?? "wslpath -u returned a non-absolute path");
          }
          let translatedStat;
          try {
            translatedStat = lstatIfPresentWithOps(translated.path);
          } catch (error) {
            throw failChdir(`cannot access translated path ${translated.path}: ${error.code ?? error.message}`, error);
          }
          if (!translatedStat) {
            throw failChdir(`translated path ${translated.path} is not accessible under WSL`);
          }
          let canonicalChdirPosix;
          try {
            canonicalChdirPosix = realpathFn(translated.path);
            if (!statFn(canonicalChdirPosix).isDirectory()) {
              throw failChdir(`translated path ${translated.path} is not a directory`);
            }
          } catch (error) {
            if (error.message.includes(`cannot canonicalize Windows checkout target ${chdirTarget}`)) {
              throw error;
            }
            throw failChdir(`cannot resolve canonical path for ${translated.path}: ${error.code ?? error.message}`, error);
          }
          try {
            translateWslWindowsPath(canonicalChdirPosix, env, translateWslPath, "intermediate working directory");
          } catch (error) {
            throw failChdir(error.message, error);
          }
        }
        let originalWindowsTarget;
        const failTarget = (reason, cause) => new Error(
          `cannot canonicalize Windows checkout target ${originalWindowsTarget} for fixture directory budget preflight under WSL (${reason}); use a checkout on a drive mounted and accessible under WSL, pass an absolute Windows path on a mounted drive (for example C:\\...), or run on native Windows (docs/test.md)`,
          cause ? { cause } : undefined,
        );
        if (isWindowsTarget) {
          originalWindowsTarget = targetPath;
          const translated = translateWslPosixPath(targetPath, env, translateWslPath);
          if (!translated.path || !isAbsolute(translated.path)) {
            throw failTarget(translated.error ?? "wslpath -u returned a non-absolute path");
          }
          let translatedStat;
          try {
            translatedStat = lstatIfPresentWithOps(translated.path);
          } catch (error) {
            throw failTarget(`cannot access translated path ${translated.path}: ${error.code ?? error.message}`, error);
          }
          if (!translatedStat) {
            throw failTarget(`translated path ${translated.path} is not accessible under WSL`);
          }
          let canonicalStartPath;
          try {
            canonicalStartPath = realpathFn(translated.path);
          } catch (error) {
            throw failTarget(`cannot resolve canonical path for ${translated.path}: ${error.code ?? error.message}`, error);
          }
          let canonicalStat;
          try {
            canonicalStat = statFn(canonicalStartPath);
          } catch (error) {
            throw failTarget(`cannot inspect canonical path ${canonicalStartPath}: ${error.code ?? error.message}`, error);
          }
          if (!canonicalStat.isDirectory()) {
            throw failTarget(`translated path ${translated.path} is not a directory`);
          }
          if (findManifestUpward) {
            const normalizedStartWin = win32Path.resolve(originalWindowsTarget);
            let cursorWin = normalizedStartWin;
            let selectedPosix = translated.path;
            let foundManifest = false;
            while (true) {
              let cursorPosix;
              if (cursorWin === normalizedStartWin) {
                cursorPosix = translated.path;
              } else {
                const cursorTranslated = translateWslPosixPath(cursorWin, env, translateWslPath);
                if (!cursorTranslated.path || !isAbsolute(cursorTranslated.path)) {
                  throw failTarget(
                    `cannot translate ancestor ${cursorWin}: ${cursorTranslated.error ?? "wslpath -u returned a non-absolute path"}`,
                  );
                }
                cursorPosix = cursorTranslated.path;
              }
              if (isCargoManifestFile(join(cursorPosix, "Cargo.toml"), statFn)) {
                selectedPosix = cursorPosix;
                foundManifest = true;
                break;
              }
              const parentWin = win32Path.dirname(cursorWin);
              if (parentWin === cursorWin) break;
              cursorWin = parentWin;
            }
            if (foundManifest) {
              try {
                targetPath = realpathFn(selectedPosix);
              } catch (error) {
                throw failTarget(`cannot resolve canonical path for ${selectedPosix}: ${error.code ?? error.message}`, error);
              }
            } else {
              targetPath = canonicalStartPath;
            }
          } else {
            targetPath = canonicalStartPath;
          }
        }
        if (typeof targetPath !== "string" || !targetPath || !isAbsolute(targetPath)) {
          throw new Error(`Repository root must be an absolute path: ${targetPath}`);
        }
        if (targetPath !== root && !lstatIfPresentWithOps(targetPath)) continue;
        if (findManifestUpward && !isWindowsTarget) {
          targetPath = findCargoManifestDirectory(realpathFn(targetPath), statFn);
        }
        const repoTmp = join(targetPath, ".tmp");
        let hasPlainRepoTmp;
        try {
          hasPlainRepoTmp = existingPlainDirectoryWithOps(repoTmp);
        } catch (error) {
          if (originalWindowsTarget && !error.message.includes("not a plain directory")) {
            throw failTarget(`cannot inspect repository fixture directory ${repoTmp}: ${error.code ?? error.message}`, error);
          }
          throw error;
        }
        if (hasPlainRepoTmp) {
          let canonicalPosixRepoTmp;
          try {
            canonicalPosixRepoTmp = realpathFn(repoTmp);
          } catch (error) {
            if (originalWindowsTarget) {
              throw failTarget(`cannot resolve canonical path for ${repoTmp}: ${error.code ?? error.message}`, error);
            }
            throw error;
          }
          let canonicalRepoTmp;
          try {
            canonicalRepoTmp = translateWslWindowsPath(
              canonicalPosixRepoTmp,
              env,
              translateWslPath,
              "repository fixture directory",
            );
          } catch (error) {
            if (originalWindowsTarget) {
              throw failTarget(error.message, error);
            }
            throw error;
          }
          checkWindowsRepositoryFixtureDirectoryBudget(targetPath, { canonicalRepoTmpOverride: canonicalRepoTmp });
        } else {
          let canonicalPosixTarget;
          try {
            canonicalPosixTarget = realpathFn(targetPath);
          } catch (error) {
            if (originalWindowsTarget) {
              throw failTarget(`cannot resolve canonical path for ${targetPath}: ${error.code ?? error.message}`, error);
            }
            throw error;
          }
          let canonicalRoot;
          try {
            canonicalRoot = translateWslWindowsPath(
              canonicalPosixTarget,
              env,
              translateWslPath,
              "repository fixture directory",
            );
          } catch (error) {
            if (originalWindowsTarget) {
              throw failTarget(error.message, error);
            }
            throw error;
          }
          checkWindowsRepositoryFixtureDirectoryBudget(targetPath, { canonicalRootOverride: canonicalRoot });
        }
      }
    }
  }

  if (defaultTarget) {
    for (const component of defaultTarget.plainComponents) {
      directoryWithoutLinks(component);
    }
  }
  const provisioned = productRootWithAudit(selectedUserTemp);
  const productTestsRoot = provisioned.testsDir;
  const userTemp = provisioned.userTemp;
  const compileCache = directoryWithoutLinks(join(provisioned.productDir, "node-compile-cache"));
  const retiringDir = directoryWithoutLinks(join(provisioned.productDir, retiringDirName));
  sweepStaleEntries(compileCache, false);
  sweepDeadRetiringClaims(retiringDir);

  let wslLauncherNeedsWrapperTempCheck = false;
  if (enforceWindowsFixtureBudget && platform === "win32") {
    const directRepoTargets = Array.isArray(repositoryRoots)
      ? repositoryRoots.filter((target) =>
        typeof target === "object" && target !== null && (
          target.stageKind === "direct" || target.stageKind === "direct-win32"
        ))
      : [];
    const hasDirectTempConsumer = hasDirectWin32Target || enforceWindowsFixtureBudget === "direct" || directRepoTargets.length > 0;
    const effectiveDirectTempStages = Array.isArray(directTempStages) && directTempStages.length > 0
      ? directTempStages
      : (directRepoTargets.length > 0
        ? directRepoTargets.map((target) => ({
          isWin32Cargo: target.stageKind === "direct-win32",
          ...(target.envOverrides ? { envOverrides: target.envOverrides } : {}),
        }))
        : (hasDirectTempConsumer ? [{ isWin32Cargo: hasDirectWin32Target }] : []));
    const normalizeQualifiedWin32UncTempPath = (rawPath) => {
      if (typeof rawPath !== "string" || rawPath.startsWith("\\\\")) return rawPath;
      const match = /^[\\/]{2}([^\\/]+)[\\/]([^\\/]+)(?:[\\/](.*))?$/u.exec(rawPath);
      if (!match) return rawPath;
      const [, server, share] = match;
      if (server === "?" || server === "." || server === ".." || share === "." || share === "..") {
        return rawPath;
      }
      return `\\\\${rawPath.slice(2).replaceAll("/", "\\")}`;
    };
    let launcherNeedsWrapperTempCheck = false;
    for (const entry of effectiveWrapperInteropRoots) {
      const override = wrapperStageUserTempOverride(entry.envOverrides, "win32");
      if (override.kind === "inherit") {
        launcherNeedsWrapperTempCheck = true;
      } else if (override.kind === "set") {
        if (override.value.includes("\0")) {
          throw new Error(`User temp path must be absolute: ${override.value}`);
        }
        if (hasParentTraversal(override.value, true)) {
          throw new Error(`User temp path must not contain parent traversal: ${override.value}`);
        }
        const candidateUserTemp = normalizeQualifiedWin32UncTempPath(override.value);
        if (isWindowsAbsolutePath(candidateUserTemp)) {
          const prospective = prospectiveCanonicalTestsRoot(candidateUserTemp, { lstatFn, realpathFn, statFn });
          if (prospective !== undefined) {
            checkWindowsFixtureDirectoryBudget(undefined, undefined, "wrapper", {
              canonicalTestsRootOverride: prospective,
            });
          }
        }
      }
    }
    let canonicalLauncherTestsRoot;
    const getCanonicalLauncherTestsRoot = () => {
      if (canonicalLauncherTestsRoot === undefined) {
        canonicalLauncherTestsRoot = stripWindowsVerbatimPrefix(realpathFn(productTestsRoot));
      }
      return canonicalLauncherTestsRoot;
    };
    const getLauncherProductForCompare = () => {
      if (isWindowsAbsolutePath(productTestsRoot)) {
        return win32Path.normalize(productTestsRoot);
      }
      const canonical = getCanonicalLauncherTestsRoot();
      return isWindowsAbsolutePath(canonical) ? win32Path.normalize(canonical) : undefined;
    };
    const normalizeWindowsDrivePrefixForCompare = (normalizedPath) => {
      if (/^[a-z]:[\\/]/u.test(normalizedPath)) {
        return `${normalizedPath[0].toUpperCase()}${normalizedPath.slice(1)}`;
      }
      if (/^\\\\\?\\[a-z]:[\\/]/u.test(normalizedPath)) {
        return `\\\\?\\${normalizedPath[4].toUpperCase()}${normalizedPath.slice(5)}`;
      }
      return normalizedPath;
    };
    const validateDirectStageRunRoot = (rawRunRoot, expectedProduct) => {
      if (!rawRunRoot || rawRunRoot.includes("\0") || hasParentTraversal(rawRunRoot, true)) {
        throw new Error(
          `Test run root must be a direct run-* child of ${expectedProduct} without parent traversal: ${rawRunRoot}`,
        );
      }
      const candidateRunRoot = normalizeQualifiedWin32UncTempPath(rawRunRoot);
      if (isWindowsAbsolutePath(candidateRunRoot)) {
        const normalizedRun = win32Path.normalize(candidateRunRoot);
        const runParent = win32Path.dirname(normalizedRun);
        const runName = win32Path.basename(normalizedRun);
        if (
          normalizeWindowsDrivePrefixForCompare(runParent) !== normalizeWindowsDrivePrefixForCompare(expectedProduct) ||
          !runName.startsWith("run-")
        ) {
          throw new Error(
            `Test run root must be a direct run-* child of ${expectedProduct} without parent traversal: ${rawRunRoot}`,
          );
        }
        return runName;
      }
      if (!rawRunRoot.startsWith("/") && !rawRunRoot.startsWith("\\")) {
        throw new Error(
          `Test run root must be a direct run-* child of ${expectedProduct} without parent traversal: ${rawRunRoot}`,
        );
      }
      return undefined;
    };
    const resolveExplicitRunBasename = (rawRunRoot) => (
      isWindowsAbsolutePath(rawRunRoot)
        ? win32Path.basename(win32Path.normalize(rawRunRoot))
        : basename(resolve(rawRunRoot))
    );
    const resolveWin32DirectStageFallbackUserTemp = (overrides) => {
      for (const varName of ["TMP", "TEMP"]) {
        const state = stageEnvVarOverride(overrides, varName, "win32");
        if (state.kind === "inherit") {
          return { kind: "launcher-run-root" };
        }
        if (state.kind === "set" && state.value.length > 0) {
          return { kind: "explicit", value: state.value };
        }
      }
      const profileState = stageEnvVarOverride(overrides, "USERPROFILE", "win32");
      if (profileState.kind === "set" && profileState.value.length > 0) {
        return { kind: "explicit", value: profileState.value };
      }
      if (profileState.kind === "inherit") {
        const inheritedProfile = envValue(env, "USERPROFILE", "win32");
        if (typeof inheritedProfile === "string" && inheritedProfile.length > 0) {
          return { kind: "explicit", value: inheritedProfile };
        }
      }
      return { kind: "undetermined" };
    };
    const validateDirectStageExplicitUserTemp = (rawUserTemp, runOverride, { allowNonWindowsAbsoluteDefer = false } = {}) => {
      if (!rawUserTemp || rawUserTemp.includes("\0")) {
        throw new Error(`User temp path must be absolute: ${rawUserTemp}`);
      }
      const candidateUserTemp = normalizeQualifiedWin32UncTempPath(rawUserTemp);
      if (isWindowsAbsolutePath(candidateUserTemp)) {
        if (hasParentTraversal(candidateUserTemp, true)) {
          throw new Error(`User temp path must not contain parent traversal: ${rawUserTemp}`);
        }
        const normalizedUser = win32Path.normalize(candidateUserTemp);
        const expectedProduct = win32Path.join(normalizedUser, productName, "tests");
        if (runOverride.kind === "unset") {
          const prospective = prospectiveCanonicalTestsRoot(candidateUserTemp, { lstatFn, realpathFn, statFn });
          if (prospective !== undefined) {
            checkWindowsFixturePathBudget(prospective, {
              maxUserTempBytes: maxProductUserTempBytes,
            });
          }
        } else if (runOverride.kind === "set") {
          const runName = validateDirectStageRunRoot(runOverride.value, expectedProduct);
          if (runName !== undefined) {
            const prospective = prospectiveCanonicalTestsRoot(candidateUserTemp, { lstatFn, realpathFn, statFn });
            if (prospective !== undefined) {
              checkWindowsFixturePathBudget(win32Path.join(prospective, runName));
            }
          }
        } else {
          const launcherProduct = getLauncherProductForCompare();
          if (
            launcherProduct &&
            normalizeWindowsDrivePrefixForCompare(expectedProduct) === normalizeWindowsDrivePrefixForCompare(launcherProduct)
          ) {
            launcherNeedsDirectTempCheck = true;
          } else {
            const inheritedRun = explicitRunRoot
              ?? win32Path.join(launcherProduct ?? productTestsRoot, "run-XXXXXX");
            throw new Error(
              `Test run root must be a direct run-* child of ${expectedProduct} without parent traversal: ${inheritedRun}`,
            );
          }
        }
      } else {
        if (!allowNonWindowsAbsoluteDefer && hasParentTraversal(rawUserTemp, true)) {
          throw new Error(`User temp path must not contain parent traversal: ${rawUserTemp}`);
        }
        if (!allowNonWindowsAbsoluteDefer && !rawUserTemp.startsWith("/") && !rawUserTemp.startsWith("\\")) {
          throw new Error(`User temp path must be absolute: ${rawUserTemp}`);
        }
        if (
          runOverride.kind === "set" &&
          (!runOverride.value || runOverride.value.includes("\0") || hasParentTraversal(runOverride.value, true))
        ) {
          throw new Error(
            `Test run root must be a direct run-* child of the product test directory without parent traversal: ${runOverride.value}`,
          );
        }
      }
    };
    let launcherNeedsDirectTempCheck = false;
    for (const directStage of effectiveDirectTempStages) {
      const userOverride = stageEnvVarOverride(directStage.envOverrides, "TERMAL_TEST_USER_TEMP", "win32");
      const runOverride = stageEnvVarOverride(directStage.envOverrides, "TERMAL_TEST_RUN_ROOT", "win32");
      if (userOverride.kind === "inherit") {
        if (runOverride.kind === "inherit") {
          launcherNeedsDirectTempCheck = true;
        } else if (runOverride.kind === "unset") {
          checkWindowsFixturePathBudget(getCanonicalLauncherTestsRoot(), {
            maxUserTempBytes: maxProductUserTempBytes,
          });
        } else {
          const launcherProduct = getLauncherProductForCompare();
          const runName = validateDirectStageRunRoot(runOverride.value, launcherProduct ?? productTestsRoot);
          if (runName !== undefined) {
            const canonical = getCanonicalLauncherTestsRoot();
            const joinPath = isWindowsAbsolutePath(canonical) ? win32Path.join : join;
            checkWindowsFixturePathBudget(joinPath(canonical, runName));
          }
        }
      } else if (userOverride.kind === "set") {
        validateDirectStageExplicitUserTemp(userOverride.value, runOverride);
      } else {
        const fallback = resolveWin32DirectStageFallbackUserTemp(directStage.envOverrides);
        if (fallback.kind === "launcher-run-root") {
          const canonicalTests = getCanonicalLauncherTestsRoot();
          const joinCanonical = isWindowsAbsolutePath(canonicalTests) ? win32Path.join : join;
          const launcherProduct = getLauncherProductForCompare();
          if (explicitRunRoot !== undefined) {
            const runBasename = resolveExplicitRunBasename(explicitRunRoot);
            const canonicalLauncherRunRoot = joinCanonical(canonicalTests, runBasename);
            const lexicalLauncherRunRoot = isWindowsAbsolutePath(explicitRunRoot)
              ? win32Path.normalize(explicitRunRoot)
              : (launcherProduct ? win32Path.join(launcherProduct, runBasename) : canonicalLauncherRunRoot);
            const expectedNestedProduct = isWindowsAbsolutePath(lexicalLauncherRunRoot)
              ? win32Path.join(lexicalLauncherRunRoot, productName, "tests")
              : joinCanonical(canonicalLauncherRunRoot, productName, "tests");
            if (runOverride.kind === "unset") {
              checkWindowsFixturePathBudget(joinCanonical(canonicalLauncherRunRoot, productName, "tests"));
            } else if (runOverride.kind === "set") {
              const nestedRunName = validateDirectStageRunRoot(runOverride.value, expectedNestedProduct);
              if (nestedRunName !== undefined) {
                checkWindowsFixturePathBudget(
                  joinCanonical(canonicalLauncherRunRoot, productName, "tests", nestedRunName),
                );
              }
            } else {
              throw new Error(
                `Test run root must be a direct run-* child of ${expectedNestedProduct} without parent traversal: ${explicitRunRoot}`,
              );
            }
          } else {
            const canonicalPlaceholderRunRoot = joinCanonical(canonicalTests, "run-XXXXXX");
            const expectedNestedProduct = joinCanonical(canonicalPlaceholderRunRoot, productName, "tests");
            if (runOverride.kind === "unset") {
              checkWindowsFixturePathBudget(expectedNestedProduct);
            } else if (runOverride.kind === "inherit") {
              const inheritedRun = win32Path.join(launcherProduct ?? productTestsRoot, "run-XXXXXX");
              throw new Error(
                `Test run root must be a direct run-* child of ${expectedNestedProduct} without parent traversal: ${inheritedRun}`,
              );
            } else {
              throw new Error(
                `Test run root must be a direct run-* child of ${expectedNestedProduct} without parent traversal: ${runOverride.value}`,
              );
            }
          }
        } else if (fallback.kind === "explicit") {
          validateDirectStageExplicitUserTemp(fallback.value, runOverride, { allowNonWindowsAbsoluteDefer: true });
        } else if (
          runOverride.kind === "set" &&
          (
            !runOverride.value ||
            runOverride.value.includes("\0") ||
            hasParentTraversal(runOverride.value, true) ||
            (!isWindowsAbsolutePath(runOverride.value) && !runOverride.value.startsWith("/") && !runOverride.value.startsWith("\\"))
          )
        ) {
          throw new Error(
            `Test run root must be a direct run-* child of the product test directory without parent traversal: ${runOverride.value}`,
          );
        }
      }
    }
    if (launcherNeedsWrapperTempCheck) {
      checkWindowsFixtureDirectoryBudget(productTestsRoot, explicitRunRoot, "wrapper", { fsOps });
    } else if (launcherNeedsDirectTempCheck) {
      checkWindowsFixtureDirectoryBudget(productTestsRoot, explicitRunRoot, "direct", { fsOps });
    }
  } else if (enforceWindowsFixtureBudget && wslNeedsBudget) {
    for (const entry of wslInteropWrappers) {
      const override = wrapperStageUserTempOverride(entry.envOverrides, "linux");
      if (override.kind === "inherit") {
        wslLauncherNeedsWrapperTempCheck = true;
      } else if (override.kind === "set") {
        const overrideWasWindows = isWindowsAbsolutePath(override.value);
        if (override.value.includes("\0")) {
          throw new Error(`User temp path must be absolute: ${override.value}`);
        }
        if (hasParentTraversal(override.value, overrideWasWindows)) {
          throw new Error(`User temp path must not contain parent traversal: ${override.value}`);
        }
        let posixOverride;
        if (overrideWasWindows) {
          const translated = translateWslPosixPath(override.value, env, translateWslPath);
          if (translated.path && isAbsolute(translated.path)) {
            posixOverride = translated.path;
          }
        } else if (isAbsolute(override.value)) {
          posixOverride = override.value;
        }
        if (posixOverride) {
          const translatedOverrideWin = prospectiveCanonicalTestsRoot(posixOverride, {
            lstatFn,
            realpathFn,
            statFn,
            translateAncestor: (canonicalAncestor) => {
              let translated;
              try {
                translated = stripWindowsVerbatimPrefix(
                  translateWslWindowsPath(canonicalAncestor, env, translateWslPath, "test temporary directory"),
                );
              } catch {
                return undefined;
              }
              return translated && isWindowsAbsolutePath(translated) ? translated : undefined;
            },
          });
          if (translatedOverrideWin && isWindowsAbsolutePath(translatedOverrideWin)) {
            const expectedDrive = overrideWasWindows
              ? /^([a-zA-Z]):[\\/]/u.exec(override.value)?.[1]?.toUpperCase()
              : undefined;
            const actualDrive = /^([a-zA-Z]):[\\/]/u.exec(translatedOverrideWin)?.[1]?.toUpperCase();
            if (!expectedDrive || expectedDrive === actualDrive) {
              checkWindowsFixtureDirectoryBudget(undefined, undefined, "wrapper", {
                canonicalTestsRootOverride: translatedOverrideWin,
              });
            }
          }
        }
      }
    }
  }

  let translatedTestsRoot;
  const wslNeedsLauncherTempBudget = wslInteropActive && Boolean(enforceWindowsFixtureBudget) && (
    hasDirectWin32Target || wslLauncherNeedsWrapperTempCheck
  );
  if (wslNeedsLauncherTempBudget || wslNeedsEnvHandoff) {
    const canonicalTestsRoot = realpathSync.native(productTestsRoot);
    translatedTestsRoot = stripWindowsVerbatimPrefix(
      translateWslWindowsPath(canonicalTestsRoot, env, translateWslPath),
    );
  }
  if (wslNeedsLauncherTempBudget) {
    const budgetMode = wslLauncherNeedsWrapperTempCheck ? "wrapper" : "direct";
    checkWindowsFixtureDirectoryBudget(productTestsRoot, explicitRunRoot, budgetMode, {
      canonicalTestsRootOverride: translatedTestsRoot,
    });
  }

  let runRoot;
  let ownedRunRoot = false;
  let ownedLease;
  if (explicitRunRoot !== undefined) {
    const { normalized } = validateExplicitRunRootPath(explicitRunRoot, productTestsRoot);
    const runName = basename(normalized);
    if (hasActiveRetiringClaim(retiringDir, runName)) {
      throw new Error(`Test run root is being retired by another process: ${normalized}`);
    }
    runRoot = directoryWithoutLinks(normalized);
    // Write a per-launch liveness lease so concurrent launcher sweeps never
    // remove an active caller-owned run-* directory, even when multiple
    // launches share the same explicit run root or the directory mtime is old.
    const runIdentity = captureDirectoryIdentity(runRoot);
    const leaseToken = `${process.pid}-${randomUUID()}`;
    const leaseStagingPath = join(runRoot, `${leaseStagingPrefix}${leaseToken}`);
    const leasePath = join(runRoot, `${leasePrefix}${leaseToken}`);
    try {
      writeFileSync(leaseStagingPath, JSON.stringify({ version: 1, pid: process.pid }), { flag: "wx" });
      renameSync(leaseStagingPath, leasePath);
    } catch (error) {
      try { unlinkSync(leaseStagingPath); } catch { /* Best-effort staging cleanup. */ }
      throw error;
    }
    if (hasActiveRetiringClaim(retiringDir, runName, runIdentity)) {
      try { unlinkSync(leasePath); } catch (error) { if (error.code !== "ENOENT") throw error; }
      throw new Error(`Test run root is being retired by another process: ${runRoot}`);
    }
    const leaseMeta = lstatSync(leasePath, { bigint: true });
    ownedLease = { path: leasePath, dev: leaseMeta.dev, ino: leaseMeta.ino };
  } else {
    sweepStaleTestRuns(productTestsRoot);
    runRoot = mkdtempSync(join(productTestsRoot, "run-"));
    writeFileSync(join(runRoot, markerName), JSON.stringify({ version: 1, pid: process.pid }));
    ownedRunRoot = true;
  }

  // Record exact directory identities from the provisioned root down to the
  // run directory so cleanup refuses deletion if any ancestor was swapped for
  // a link or replacement directory while a stage ran.
  const verifiedPaths = [];
  const recorded = new Set();
  const recordPath = (path, options) => {
    if (recorded.has(path)) return;
    recorded.add(path);
    verifiedPaths.push(captureDirectoryIdentity(path, options));
  };
  if (defaultTarget) {
    for (const component of defaultTarget.plainComponents) {
      recordPath(component);
    }
  } else {
    recordPath(userTemp, { allowAlias: provisioned.createdPaths.length === 0 });
    for (const created of provisioned.createdPaths) {
      recordPath(created);
    }
  }
  recordPath(provisioned.productDir);
  recordPath(productTestsRoot);
  recordPath(runRoot);

  let windowsInteropPaths;
  if (wslNeedsEnvHandoff && translatedTestsRoot) {
    const winProductDir = win32Path.dirname(translatedTestsRoot);
    windowsInteropPaths = {
      userTemp: win32Path.dirname(winProductDir),
      runRoot: win32Path.join(translatedTestsRoot, basename(runRoot)),
      compileCache: win32Path.join(winProductDir, "node-compile-cache"),
    };
  }

  return {
    userTemp,
    productTestsRoot,
    runRoot,
    compileCache,
    ownedRunRoot,
    ownedLease,
    verifiedPaths,
    explicitUserTemp: explicitUserTemp !== undefined,
    ...(windowsInteropPaths ? { windowsInteropPaths } : {}),
  };
}

const wslForwardedTempVars = [
  "TERMAL_TEST_USER_TEMP",
  "TERMAL_TEST_RUN_ROOT",
  "TEMP",
  "TMP",
  "TMPDIR",
  "NODE_COMPILE_CACHE",
];

export const WSL_DIRECT_WIN32_MANAGED_ENV_VARS = Object.freeze([
  ...wslForwardedTempVars,
  "WSLENV",
]);

const wslDirectWin32ManagedEnvSet = new Set(WSL_DIRECT_WIN32_MANAGED_ENV_VARS);

export function findWslDirectWin32EnvConflict(envOverrides) {
  if (!envOverrides) return undefined;
  if (envOverrides.clear) {
    return {
      operation: "clear environment (-i/--ignore-environment)",
      variable: "WSLENV and managed temp variables",
    };
  }
  for (const name of envOverrides.unset ?? []) {
    if (wslDirectWin32ManagedEnvSet.has(name)) {
      return { operation: "unset (-u/--unset)", variable: name };
    }
  }
  for (const name of Object.keys(envOverrides.set ?? {})) {
    if (wslDirectWin32ManagedEnvSet.has(name)) {
      return { operation: "assign", variable: name };
    }
  }
  return undefined;
}

export function wslDirectWin32EnvConflictError(conflict) {
  return new Error(
    `cannot run WSL Windows Cargo stage whose env prefix attempts to ${conflict.operation} managed variable ${conflict.variable}; set TERMAL_TEST_USER_TEMP or WSLENV in the launcher environment instead of overriding or clearing managed temp variables in an env prefix (docs/test.md)`,
  );
}

function appendWslEnvVars(existingWslenv, names) {
  const drop = new Set(names);
  const kept = typeof existingWslenv === "string"
    ? existingWslenv.split(":").filter((entry) => {
      if (!entry) return false;
      const slash = entry.indexOf("/");
      const varName = slash === -1 ? entry : entry.slice(0, slash);
      return !drop.has(varName);
    })
    : [];
  return [...kept, ...names].join(":");
}

export function applyTestTempEnvironment(
  childEnv,
  tempStorage,
  platform = process.platform,
  { wslWindowsInterop = false } = {},
) {
  const paths = wslWindowsInterop && tempStorage.windowsInteropPaths
    ? tempStorage.windowsInteropPaths
    : tempStorage;
  setEnvValue(childEnv, "TERMAL_TEST_USER_TEMP", paths.userTemp, platform);
  setEnvValue(childEnv, "TERMAL_TEST_RUN_ROOT", paths.runRoot, platform);
  setEnvValue(childEnv, "TEMP", paths.runRoot, platform);
  setEnvValue(childEnv, "TMP", paths.runRoot, platform);
  setEnvValue(childEnv, "TMPDIR", paths.runRoot, platform);
  setEnvValue(childEnv, "NODE_COMPILE_CACHE", paths.compileCache, platform);
  if (wslWindowsInterop && tempStorage.windowsInteropPaths) {
    setEnvValue(
      childEnv,
      "WSLENV",
      appendWslEnvVars(envValue(childEnv, "WSLENV", platform), wslForwardedTempVars),
      platform,
    );
  }
  return childEnv;
}

function verifyCapturedDirectoryChain(verifiedPaths) {
  if (!Array.isArray(verifiedPaths) || verifiedPaths.length === 0) {
    throw new Error("Test temporary directory identity chain is missing");
  }
  for (const entry of verifiedPaths) {
    const metadata = entry.allowAlias
      ? statSync(entry.path, { bigint: true })
      : lstatSync(entry.path, { bigint: true });
    if ((!entry.allowAlias && metadata.isSymbolicLink()) || !metadata.isDirectory()) {
      throw new Error(`Test temporary directory is not a plain directory (link?): ${entry.path}`);
    }
    if (metadata.dev !== entry.dev || metadata.ino !== entry.ino) {
      throw new Error(`Test temporary directory identity changed before cleanup: ${entry.path}`);
    }
  }
}

export function cleanupLauncherTestTemp(tempStorage, { removeRunRoot = false } = {}) {
  if (!tempStorage) return { removed: false };
  if (!tempStorage.ownedRunRoot) {
    if (tempStorage.ownedLease) {
      try {
        verifyCapturedDirectoryChain(tempStorage.verifiedPaths);
        const leaseMeta = lstatSync(tempStorage.ownedLease.path, { bigint: true });
        if (!leaseMeta.isSymbolicLink() && leaseMeta.isFile() &&
            leaseMeta.dev === tempStorage.ownedLease.dev &&
            leaseMeta.ino === tempStorage.ownedLease.ino) {
          unlinkSync(tempStorage.ownedLease.path);
        }
      } catch (error) {
        if (error.code !== "ENOENT") {
          return {
            removed: false,
            error: new Error(`Failed to remove temporary run lease ${tempStorage.ownedLease.path}: ${error.message}`, { cause: error }),
          };
        }
      }
    }
    return { removed: false };
  }
  if (!removeRunRoot) return { removed: false };
  try {
    const ancestors = tempStorage.verifiedPaths.slice(0, -1);
    const runEntry = tempStorage.verifiedPaths[tempStorage.verifiedPaths.length - 1];
    verifyCapturedDirectoryChain(ancestors);
    let runMeta;
    try {
      runMeta = lstatSync(runEntry.path, { bigint: true });
    } catch (error) {
      if (error.code === "ENOENT") return { removed: false };
      throw error;
    }
    if (runMeta.isSymbolicLink() || !runMeta.isDirectory()) {
      throw new Error(`Test temporary directory is not a plain directory (link?): ${runEntry.path}`);
    }
    if (runMeta.dev !== runEntry.dev || runMeta.ino !== runEntry.ino) {
      throw new Error(`Test temporary directory identity changed before cleanup: ${runEntry.path}`);
    }
    const retirement = tryBeginRunRetirement(tempStorage.runRoot);
    if (!retirement.acquired) {
      return { removed: false };
    }
    try {
      rmSync(tempStorage.runRoot, { recursive: true, maxRetries: 0 });
      return { removed: true };
    } finally {
      releaseRetiringClaim(retirement.claim);
    }
  } catch (error) {
    if (error.code === "ENOENT") return { removed: false };
    return {
      removed: false,
      error: removalFailure("Failed to remove launcher test run root", tempStorage.runRoot, error),
    };
  }
}

function prospectiveCanonicalTestsRoot(userTemp, { lstatFn, realpathFn, statFn, translateAncestor }) {
  const useWin32Path = typeof userTemp === "string" && isWindowsAbsolutePath(userTemp);
  let normalizedUserTemp;
  if (useWin32Path) {
    if (userTemp.includes("\0")) {
      throw new Error(`User temp path must be absolute: ${userTemp}`);
    }
    if (hasParentTraversal(userTemp, true)) {
      throw new Error(`User temp path must not contain parent traversal: ${userTemp}`);
    }
    normalizedUserTemp = win32Path.normalize(userTemp);
  } else {
    normalizedUserTemp = validateUserTempPath(userTemp);
  }
  const pathOps = useWin32Path ? win32Path : { join, dirname, basename };
  const productDir = pathOps.join(normalizedUserTemp, productName);
  const testsDir = pathOps.join(productDir, "tests");
  const missingNames = [];
  let cursor = testsDir;
  let cursorMeta;
  while (true) {
    try {
      cursorMeta = lstatFn(cursor);
      break;
    } catch (error) {
      if (error.code !== "ENOENT") return undefined;
      const parent = pathOps.dirname(cursor);
      if (parent === cursor) return undefined;
      missingNames.push(pathOps.basename(cursor));
      cursor = parent;
    }
  }
  if ((cursor === testsDir || cursor === productDir) && (cursorMeta.isSymbolicLink() || !cursorMeta.isDirectory())) {
    return undefined;
  }
  let ancestorMeta;
  try {
    ancestorMeta = statFn(cursor);
  } catch {
    return undefined;
  }
  if (!ancestorMeta.isDirectory()) return undefined;
  let canonicalAncestor = stripWindowsVerbatimPrefix(realpathFn(cursor));
  if (translateAncestor) {
    canonicalAncestor = translateAncestor(canonicalAncestor);
    if (!canonicalAncestor) return undefined;
  }
  const joinPath = isWindowsAbsolutePath(canonicalAncestor) ? win32Path.join : pathOps.join;
  let prospective = canonicalAncestor;
  for (let index = missingNames.length - 1; index >= 0; index -= 1) {
    prospective = joinPath(prospective, missingNames[index]);
  }
  return prospective;
}

export async function runInTestTemp(command, args, {
  userTemp = process.env.TERMAL_TEST_USER_TEMP ?? tmpdir(),
  report = console.log,
  platform = process.platform,
  cwd = process.cwd(),
  cargoTestWrapper = false,
  canonicalRepoTmpOverride,
  canonicalTestsRootOverride,
  fsOps,
} = {}) {
  const lstatFn = fsOps?.lstatSync ?? lstatSync;
  const realpathFn = fsOps?.realpathSyncNative ?? realpathSync.native;
  const statFn = fsOps?.statSync ?? statSync;
  const lstatIfPresentWithOps = (path) => {
    try {
      return lstatFn(path);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      return undefined;
    }
  };
  // Enforce the shared Windows fixture directory budget on real expanded Cargo
  // `test` arguments right before spawning Cargo (covering direct wrapper calls
  // and opaque/expanded shell invocations that reach scripts/test-rust.sh).
  // Compile-only Cargo `--no-run` (before `--`) and non-Cargo commands are
  // exempt from both runtime checks; standalone Cargo help (`-h` / `--help`
  // before `--`) skips only the repository-local `.tmp` budget check while
  // keeping the wrapper temporary-directory check.
  const parsedCargo = platform === "win32"
    ? parseDirectCargoTestCommand(command, args, { assumeCargoExecutable: cargoTestWrapper })
    : undefined;
  const checkWrapperTemp = Boolean(
    parsedCargo && !hasCargoTestNoRunFlag(parsedCargo.cargoTestArgs),
  );
  const checkRepoBudget = Boolean(
    checkWrapperTemp && !parsedCargo.hasGlobalHelp && !hasCargoTestHelpFlag(parsedCargo.cargoTestArgs),
  );
  if (checkRepoBudget) {
    if (canonicalRepoTmpOverride !== undefined) {
      checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRepoTmpOverride });
    } else {
      const { steps, hasExplicitManifest } = collectCargoTargetSteps(
        parsedCargo.preSubcommandArgs,
        parsedCargo.cargoTestArgs,
        { globalChdirs: parsedCargo.globalChdirs },
      );
      const resolved = resolveWindowsTargetSteps(cwd, steps);
      if (resolved.unresolvedDriveRelative) {
        throw driveRelativeError(resolved.unresolvedDriveRelative, false);
      }
      let targetDir = resolved.path;
      if (targetDir === cwd || lstatIfPresentWithOps(targetDir)) {
        if (!hasExplicitManifest) {
          targetDir = findCargoManifestDirectory(targetDir, statFn);
        }
        checkWindowsRepositoryFixtureDirectoryBudget(targetDir, { fsOps });
      }
    }
  }
  if (checkWrapperTemp) {
    const prospectiveTestsRoot = canonicalTestsRootOverride !== undefined
      ? canonicalTestsRootOverride
      : prospectiveCanonicalTestsRoot(userTemp, { lstatFn, realpathFn, statFn });
    if (prospectiveTestsRoot !== undefined) {
      checkWindowsFixtureDirectoryBudget(undefined, undefined, "wrapper", {
        canonicalTestsRootOverride: prospectiveTestsRoot,
      });
    }
  }
  const provisioned = productRootWithAudit(userTemp);
  const { userTemp: resolvedUserTemp, createdPaths, productDir, testsDir } = provisioned;
  if (checkWrapperTemp) {
    checkWindowsFixtureDirectoryBudget(
      testsDir,
      undefined,
      "wrapper",
      canonicalTestsRootOverride !== undefined ? { canonicalTestsRootOverride } : {},
    );
  }
  const compileCache = directoryWithoutLinks(join(productDir, "node-compile-cache"));
  // Persist recent cache data across launches; evict up to 64 direct entries
  // older than 48 h per launch, without following links or deleting the root.
  const cacheSwept = sweepStaleEntries(compileCache, false);
  if (cacheSwept.length) report(`Removed ${cacheSwept.length} stale Node cache entries under ${compileCache}`);
  const swept = sweepStaleTestRuns(testsDir);
  if (swept.length) report(`Removed ${swept.length} stale test run(s) under ${testsDir}`);
  const runRoot = mkdtempSync(join(testsDir, "run-"));
  const marker = join(runRoot, markerName);
  writeFileSync(marker, JSON.stringify({ version: 1, pid: process.pid }));
  const verifiedPaths = [
    ...(createdPaths.length > 0
      ? createdPaths.map((path) => captureDirectoryIdentity(path))
      : [captureDirectoryIdentity(resolvedUserTemp, { allowAlias: true })]),
    captureDirectoryIdentity(productDir),
    captureDirectoryIdentity(testsDir),
    captureDirectoryIdentity(runRoot),
  ];
  report(`Test temp run: ${runRoot}`);
  let exitCode;
  let signalled = false;
  let spawnError;
  try {
    exitCode = await new Promise((resolveExit, reject) => {
      const childEnv = applyTestTempEnvironment(isolatedGitEnvironment(), {
        userTemp: resolvedUserTemp, runRoot, compileCache,
      });
      const child = spawn(command, args, {
        cwd,
        stdio: "inherit",
        windowsHide: true,
        env: childEnv,
      });
      child.once("error", reject);
      child.once("spawn", () => {
        writeFileSync(marker, JSON.stringify({ version: 1, pid: process.pid, childPid: child.pid }));
      });
      child.once("close", (code) => {
        signalled = code === null;
        resolveExit(code ?? 1);
      });
    });
  } catch (error) {
    spawnError = new Error(`Test executable ${command} failed; retained ${runRoot}: ${error.message}`, { cause: error });
    exitCode = 1;
  }
  if (exitCode === 0) {
    const cleanup = cleanupLauncherTestTemp(
      { runRoot, ownedRunRoot: true, verifiedPaths },
      { removeRunRoot: true },
    );
    if (cleanup.error) report(cleanup.error.message);
  } else {
    report(`Retained failed test run: ${runRoot}`);
  }
  if (spawnError) throw spawnError;
  return { exitCode, runRoot, signalled };
}

// Node resolves this module's own path through links, while argv keeps the
// caller's spelling: compare canonical paths, or a run through an alias
// (macOS /var, a Windows junction) would exit silently without running.
function invokedDirectly() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync.native(resolve(process.argv[1])) ===
      realpathSync.native(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  const rawArgv = process.argv.slice(2);
  let cargoTestWrapper = false;
  let command;
  let args;
  if (rawArgv[0] === "--termal-cargo-test") {
    cargoTestWrapper = true;
    [command, ...args] = rawArgv.slice(1);
  } else {
    [command, ...args] = rawArgv;
  }
  if (!command) {
    console.error("Usage: node scripts/test-temp-root.mjs <executable> [arguments...]");
    process.exitCode = 2;
  } else {
    try {
      // Only the wrapper can distinguish Cargo's exit from a setup failure.
      // Keep the launcher's receipt out of the test process and its children.
      const exitFile = process.env.TERMAL_RUST_EXIT_FILE;
      delete process.env.TERMAL_RUST_EXIT_FILE;
      const { exitCode, signalled } = await runInTestTemp(command, args, { cargoTestWrapper });
      process.exitCode = exitCode;
      if (exitFile && exitCode !== 0 && !signalled) {
        try {
          writeFileSync(exitFile, String(exitCode), { flag: "wx" });
        } catch (error) {
          console.error(`Could not record Cargo exit ${exitCode}: ${error.message}`);
        }
      }
    } catch (error) {
      console.error(error.message);
      process.exitCode = 1;
    }
  }
}
