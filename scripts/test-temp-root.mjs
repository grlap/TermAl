// Owns test-process temporary storage, crash leftovers and escape detection,
// and the process-liveness check they rely on (`processMayBeAlive`: only
// ESRCH proves a process gone; EPERM or an invalid pid counts as alive), which
// the test launcher's `recover` shares. Does not delete historical artifacts
// outside the product directory or retry failed removals. Shared by the Rust
// launcher and Node fixture tests.
import { randomUUID } from "node:crypto";
import {
  accessSync, closeSync, constants, fstatSync, lstatSync, mkdirSync, mkdtempSync, openSync,
  readdirSync, readFileSync, readSync, realpathSync, renameSync, rmSync, statSync, unlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { StringDecoder } from "node:string_decoder";
import { basename, delimiter, dirname, isAbsolute, join, resolve, win32 as win32Path } from "node:path";
import { fileURLToPath } from "node:url";
import { spawn, spawnSync } from "node:child_process";
import { isolatedGitEnvironment } from "./git-environment.mjs";

const markerName = ".termal-test-run";
const leasePrefix = ".termal-test-run.lease-";
const leaseStagingPrefix = ".termal-test-run.staging-";
const retiringDirName = "retiring";
const retiringClaimPrefix = "retiring-";
const retiringStagingPrefix = ".tmp-";
// A Rust fixture root `<name>` names its creating test in `<name>.owner`
// (src/test_support/temp_root.rs).
const ownerSuffix = ".owner";
const maxOwnerBytes = 512;
const productName = "termal";
const ownedOutsidePrefixes = ["termal-"];
const staleAgeMs = 48 * 60 * 60 * 1000;
const maxSweepRemovals = 64;
// Matches WINDOWS_FIXTURE_DIRECTORY_BUDGET in src/test_support/temp_paths.rs.
export const WINDOWS_FIXTURE_DIRECTORY_BUDGET = 67;

// Characters that could reshape a report line: C0 and C1 controls, DEL, and
// the line, paragraph and bidirectional formatting characters.
const unsafeReportCharacters = /[\u0000-\u001f\u007f-\u009f\u200e\u200f\u2028-\u202e\u2066-\u2069]+/gu;

function reportText(text) {
  return text.replace(unsafeReportCharacters, " ").trim();
}

// The creating test named in an owner marker, on one line. Only a plain file
// is read, never through a link, and at most maxOwnerBytes of it, cut on a
// whole character. A marker that cannot be read is named, never fatal.
function readOwner(path) {
  let descriptor;
  try {
    const entry = lstatSync(path);
    if (entry.isSymbolicLink() || !entry.isFile()) return "(owner marker is not a plain file)";
    // No-follow and non-blocking where the platform has them, so a link or a
    // FIFO swapped in after the lstat is neither followed nor waited on.
    descriptor = openSync(
      path,
      constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0),
    );
    if (!fstatSync(descriptor).isFile()) return "(owner marker is not a plain file)";
    const buffer = Buffer.alloc(maxOwnerBytes);
    const length = readSync(descriptor, buffer, 0, maxOwnerBytes, 0);
    // The decoder holds back a character cut by the bound instead of
    // replacing it.
    const text = new StringDecoder("utf8").write(buffer.subarray(0, length));
    return reportText(text) || "(empty owner marker)";
  } catch (error) {
    return `(owner marker unreadable: ${error.code ?? error.message})`;
  } finally {
    if (descriptor !== undefined) closeSync(descriptor);
  }
}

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

function hasParentTraversal(path) {
  return path.split(process.platform === "win32" ? /[\\/]/ : /\//).includes("..");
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
  let survivors;
  try {
    const metadata = lstatSync(path);
    if (metadata.isDirectory() && !metadata.isSymbolicLink()) {
      const entries = readdirSync(path);
      survivors = entries.slice(0, 64).map((name) => join(path, name)).join(", ") || "(empty)";
      if (entries.length > 64) survivors += `; ${entries.length - 64} more entries`;
    } else {
      survivors = `${path} (not a plain directory)`;
    }
  } catch (listingError) {
    survivors = `unable to list ${path}: ${listingError.message}`;
  }
  return new Error(`${label} ${path}: ${error.message}; code=${error.code ?? "unknown"}; errno=${error.errno ?? "unknown"}; surviving entries: ${survivors}`, { cause: error });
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
  const rawPath = envValue(env, "PATH", hostPlatform) ?? "";
  if (!rawPath) return undefined;
  for (const dir of rawPath.split(delimiter)) {
    const searchDir = dir || cwd;
    const candidate = join(searchDir, command);
    if (isExecutableFile(candidate, hostPlatform)) return candidate;
  }
  return undefined;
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
  const explicitCargo = envValue(env, "TERMAL_TEST_CARGO", "linux");
  if (explicitCargo !== undefined && explicitCargo.length > 0) {
    const resolvedExplicit = findExecutableOnPath(explicitCargo, env, root, hostPlatform);
    return resolvedExplicit !== undefined && /\.exe$/iu.test(resolvedExplicit);
  }
  let canonicalRoot = root;
  try {
    canonicalRoot = realpathSync.native(root);
  } catch {
    // Fall back to the caller-supplied root when canonicalization is unavailable.
  }
  const mountedWindowsCheckout =
    /^\/mnt\/[a-zA-Z]\//u.test(root) || /^\/mnt\/[a-zA-Z]\//u.test(canonicalRoot);
  if (!mountedWindowsCheckout) return false;
  return findExecutableOnPath("cargo.exe", env, root, hostPlatform) !== undefined;
}

function translateWslWindowsPath(posixPath, env, translatePath) {
  if (translatePath) {
    const translated = translatePath(posixPath, env);
    if (typeof translated !== "string" || !translated.trim()) {
      throw new Error(`cannot translate test temporary directory for WSL Windows Cargo interop: ${posixPath}`);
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
      `cannot translate test temporary directory for WSL Windows Cargo interop via wslpath -w (${posixPath}): ${detail}`,
    );
  }
  const translated = (wslpath.stdout ?? "").replace(/\r?\n$/u, "");
  if (!translated) {
    throw new Error(
      `cannot translate test temporary directory for WSL Windows Cargo interop via wslpath -w (${posixPath}): empty output`,
    );
  }
  return translated;
}

function checkWindowsFixtureDirectoryBudget(
  productTestsRoot,
  explicitRunRoot,
  mode = "wrapper",
  { canonicalTestsRootOverride } = {},
) {
  const canonicalTestsRoot = stripWindowsVerbatimPrefix(
    canonicalTestsRootOverride ?? realpathSync.native(productTestsRoot),
  );
  const joinPath = canonicalTestsRootOverride !== undefined ? win32Path.join : join;
  const canonicalWrapperRunRoot = joinPath(canonicalTestsRoot, "run-XXXXXX");
  const canonicalExplicitRunRoot = explicitRunRoot
    ? joinPath(canonicalTestsRoot, basename(resolve(explicitRunRoot)))
    : undefined;
  let measuredPath;
  let effectiveBytes;
  if (mode === "direct" && canonicalExplicitRunRoot) {
    measuredPath = canonicalExplicitRunRoot;
    effectiveBytes = Buffer.byteLength(canonicalExplicitRunRoot, "utf8");
  } else {
    const wrapperBytes = Buffer.byteLength(canonicalWrapperRunRoot, "utf8");
    const explicitBytes = canonicalExplicitRunRoot
      ? Buffer.byteLength(canonicalExplicitRunRoot, "utf8")
      : 0;
    if (explicitBytes > wrapperBytes) {
      measuredPath = canonicalExplicitRunRoot;
      effectiveBytes = explicitBytes;
    } else {
      measuredPath = canonicalWrapperRunRoot;
      effectiveBytes = wrapperBytes;
    }
  }
  if (effectiveBytes > WINDOWS_FIXTURE_DIRECTORY_BUDGET) {
    throw new Error(
      `Windows Rust fixture directory budget exceeded (${effectiveBytes} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes for ${measuredPath}); set TERMAL_TEST_USER_TEMP to a shorter local path (at most 43 bytes) or move the checkout to a shorter root (docs/test.md)`,
    );
  }
}

export function prepareLauncherTestTemp({
  root,
  env = process.env,
  platform = process.platform,
  osTmpDir,
  enforceWindowsFixtureBudget = false,
  resolvedCargo,
  prepareWindowsInteropEnv = false,
  translateWslPath,
} = {}) {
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

  const wslInteropActive = platform === "linux" && Boolean(envValue(env, "WSL_INTEROP", "linux"));
  const wslNeedsBudget = wslInteropActive && Boolean(enforceWindowsFixtureBudget) && (
    enforceWindowsFixtureBudget === "direct-win32" ||
    (enforceWindowsFixtureBudget !== "direct" && wslWrapperUsesWindowsInterop(root, env, process.platform, { resolvedCargo }))
  );
  const wslNeedsEnvHandoff = wslInteropActive && (
    prepareWindowsInteropEnv || enforceWindowsFixtureBudget === "direct-win32"
  );
  let translatedTestsRoot;
  if (wslNeedsBudget || wslNeedsEnvHandoff) {
    const canonicalTestsRoot = realpathSync.native(productTestsRoot);
    translatedTestsRoot = stripWindowsVerbatimPrefix(
      translateWslWindowsPath(canonicalTestsRoot, env, translateWslPath),
    );
  }
  if (enforceWindowsFixtureBudget) {
    const budgetMode = (enforceWindowsFixtureBudget === "direct" || enforceWindowsFixtureBudget === "direct-win32")
      ? "direct"
      : "wrapper";
    if (platform === "win32") {
      checkWindowsFixtureDirectoryBudget(productTestsRoot, explicitRunRoot, budgetMode);
    } else if (wslNeedsBudget) {
      checkWindowsFixtureDirectoryBudget(productTestsRoot, explicitRunRoot, budgetMode, {
        canonicalTestsRootOverride: translatedTestsRoot,
      });
    }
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

export function cleanupLauncherTestTemp(tempStorage, { removeRunRoot = false, removeIfEmpty = false } = {}) {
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
  if (!removeRunRoot && !removeIfEmpty) return { removed: false };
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
      if (!removeRunRoot && removeIfEmpty) {
        const entries = readdirSync(tempStorage.runRoot);
        if (entries.some((name) => name !== markerName)) {
          return { removed: false };
        }
      }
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

function outsideEntries(userTemp, prefixes = ownedOutsidePrefixes) {
  return readdirSync(userTemp).filter((name) => prefixes.some((prefix) => name.toLowerCase().startsWith(prefix)));
}

export async function runInTestTemp(command, args, {
  userTemp = process.env.TERMAL_TEST_USER_TEMP ?? tmpdir(),
  report = console.log,
} = {}) {
  const root = productRoot(userTemp);
  userTemp = dirname(dirname(root));
  const compileCache = directoryWithoutLinks(join(dirname(root), "node-compile-cache"));
  // Persist recent cache data across launches; evict up to 64 direct entries
  // older than 48 h per launch, without following links or deleting the root.
  const cacheSwept = sweepStaleEntries(compileCache, false);
  if (cacheSwept.length) report(`Removed ${cacheSwept.length} stale Node cache entries under ${compileCache}`);
  const before = outsideEntries(userTemp);
  const otherBefore = outsideEntries(userTemp, ["codenav-"]);
  const swept = sweepStaleTestRuns(root);
  if (swept.length) report(`Removed ${swept.length} stale test run(s) under ${root}`);
  const runRoot = mkdtempSync(join(root, "run-"));
  const marker = join(runRoot, markerName);
  writeFileSync(marker, JSON.stringify({ version: 1, pid: process.pid }));
  report(`Test temp run: ${runRoot}; outside product root before=${before.length}`);
  let exitCode;
  let spawnError;
  try {
    exitCode = await new Promise((resolveExit, reject) => {
      const childEnv = isolatedGitEnvironment();
      setEnvValue(childEnv, "TERMAL_TEST_USER_TEMP", userTemp);
      setEnvValue(childEnv, "TERMAL_TEST_RUN_ROOT", runRoot);
      setEnvValue(childEnv, "NODE_COMPILE_CACHE", compileCache);
      setEnvValue(childEnv, "TEMP", runRoot);
      setEnvValue(childEnv, "TMP", runRoot);
      setEnvValue(childEnv, "TMPDIR", runRoot);
      const child = spawn(command, args, {
        stdio: "inherit",
        windowsHide: true,
        env: childEnv,
      });
      child.once("error", reject);
      child.once("spawn", () => {
        writeFileSync(marker, JSON.stringify({ version: 1, pid: process.pid, childPid: child.pid }));
      });
      child.once("close", (code) => resolveExit(code ?? 1));
    });
  } catch (error) {
    spawnError = new Error(`Test executable ${command} failed; retained ${runRoot}: ${error.message}`, { cause: error });
    exitCode = 1;
  }
  const after = outsideEntries(userTemp);
  const otherAfter = outsideEntries(userTemp, ["codenav-"]);
  const escaped = after.filter((entry) => !before.includes(entry));
  report(`Test temp guard: outside product root before=${before.length}, after=${after.length}, new=${escaped.length}`);
  report(`Other product (informational): codenav- before=${otherBefore.length}, after=${otherAfter.length}, delta=${otherAfter.length - otherBefore.length}`);
  if (escaped.length > 0) {
    report(`Test temporary artifacts escaped containment: ${escaped.join(", ")}`);
    if (exitCode === 0) exitCode = 1;
  }
  if (exitCode === 0) {
    productRoot(userTemp);
    directoryWithoutLinks(runRoot);
    const residual = readdirSync(runRoot).filter((name) => name !== markerName);
    report(`Test temp cleanup: ${residual.length} remaining entries in ${runRoot}: ${residual.map((name) => JSON.stringify(name)).join(", ") || "(empty)"}`);
    if (residual.length > 0) {
      // Every fixture must remove what it creates. A green run that leaves
      // entries fails, and its root is kept so the leftovers can be traced:
      // a Rust fixture root names its creating test in a sibling .owner file.
      for (const name of residual.filter((entry) => entry.endsWith(ownerSuffix))) {
        report(`Test temp leftover ${reportText(name.slice(0, -ownerSuffix.length))} was created by ${readOwner(join(runRoot, name))}`);
      }
      report(`A green test run left entries in its run root; retained ${runRoot} for inspection`);
      exitCode = 1;
    } else {
      try {
        rmSync(runRoot, { recursive: true, maxRetries: 0 });
      } catch (error) {
        throw removalFailure("Failed to remove green test run", runRoot, error);
      }
    }
  } else {
    report(`Retained failed test run: ${runRoot}`);
  }
  if (spawnError) throw spawnError;
  return { exitCode, runRoot, beforeCount: before.length, afterCount: after.length };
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
  const [command, ...args] = process.argv.slice(2);
  if (!command) {
    console.error("Usage: node scripts/test-temp-root.mjs <executable> [arguments...]");
    process.exitCode = 2;
  } else {
    try {
      process.exitCode = (await runInTestTemp(command, args)).exitCode;
    } catch (error) {
      console.error(error.message);
      process.exitCode = 1;
    }
  }
}
