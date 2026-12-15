import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";

function writeAllSync(fd, text) {
  const buf = Buffer.from(text, "utf8");
  let offset = 0;
  while (offset < buf.length) {
    try {
      const written = fs.writeSync(fd, buf, offset, buf.length - offset);
      if (written <= 0) break;
      offset += written;
    } catch (error) {
      if (error && error.code === "EAGAIN") {
        continue;
      }
      throw error;
    }
  }
}

function stripTrailingSep(value) {
  let result = value;
  while (result.length > 3 && (result.endsWith("\\") || result.endsWith("/"))) {
    result = result.slice(0, -1);
  }
  return result;
}

function stripExtendedPrefix(value) {
  if (value.startsWith("\\\\?\\UNC\\")) {
    return `\\\\${value.slice(8)}`;
  }
  if (value.startsWith("\\\\?\\")) {
    return value.slice(4);
  }
  return value;
}

function toExtendedWindowsPath(value) {
  if (value.startsWith("\\\\?\\")) return value;
  if (value.startsWith("\\\\")) return `\\\\?\\UNC\\${value.slice(2)}`;
  return `\\\\?\\${value}`;
}

function isUnderRoot(candidate, root) {
  const left = stripTrailingSep(candidate).toLowerCase();
  const right = stripTrailingSep(root).toLowerCase();
  const prefix = right.endsWith("\\") ? right : `${right}\\`;
  return left === right || left.startsWith(prefix);
}

const args = process.argv.slice(2);
let projectFile = null;
let engramHome = null;
let actorId = null;
let actorContext = undefined;
let sessionId = null;

for (let index = 0; index < args.length - 1; index += 1) {
  if (args[index] === "--project-file") {
    projectFile = args[index + 1];
  }
  if (args[index] === "--home") {
    engramHome = args[index + 1];
  }
  if (args[index] === "--actor-id") {
    actorId = args[index + 1];
  }
  if (args[index] === "--actor-context") {
    actorContext = args[index + 1];
  }
  if (args[index] === "--session-id") {
    sessionId = args[index + 1];
  }
}

if (!projectFile || !engramHome) {
  process.exit(2);
}

// This fixture writes a placeholder store and marker files under --home. Every
// TermAl test temp root lives below <user temp>\termal\tests, with the user
// temp derived as test_temp_dir() derives it: TERMAL_TEST_USER_TEMP, else the
// platform temp directory. Any other home is a real Engram home (a developer's
// ~/.engram received one once). Refuse before any write; exit 4 is used by no
// other exit in either fixture script. Containment is checked on the
// normalised absolute path at a component boundary, and any `..` segment is
// refused outright so the check never leans on normalisation. Case-insensitive
// comparison is deliberate: this script only runs on Windows. A \\?\-prefixed
// home is refused too (TestTempRoot never produces one).
const userTemp = process.env.TERMAL_TEST_USER_TEMP || os.tmpdir();
const testRoot = stripTrailingSep(path.resolve(path.join(userTemp, "termal", "tests")));
const resolvedHome = stripTrailingSep(path.resolve(engramHome));
const rawHomeRefused =
  engramHome.split(/[\\/]/).includes("..") || engramHome.startsWith("\\\\?\\");
let homeContained = isUnderRoot(resolvedHome, testRoot);
if (!homeContained && !rawHomeRefused) {
  // TestTempRoot returns the final directory spelling. path.resolve cannot
  // resolve a junction or an 8.3 ancestor in the user-temp spelling. Keep the
  // ordinary lexical path fast; only this alias comparison queries final paths,
  // never creating a directory or changing production path policy.
  try {
    const finalRoot = stripExtendedPrefix(fs.realpathSync.native(testRoot));
    const finalHome = stripExtendedPrefix(fs.realpathSync.native(resolvedHome));
    homeContained = isUnderRoot(finalHome, finalRoot);
  } catch {
    // An unavailable final path supplies no permission to write.
    homeContained = false;
  }
}
if (rawHomeRefused || !homeContained) {
  writeAllSync(
    2,
    `engram-control-fixture: refusing --home outside a TermAl test temp root (${testRoot}): ${engramHome}\n`,
  );
  process.exit(4);
}

const workIndex = args.indexOf("work");
if (workIndex >= 0 && args.includes("next")) {
  if (
    !process.env.ENGRAM_HOME ||
    !process.env.ENGRAM_ACTOR_ID ||
    !process.env.ENGRAM_ACTOR_CONTEXT ||
    !process.env.ENGRAM_SESSION_ID
  ) {
    writeAllSync(2, "missing Engram base context environment\n");
    process.exit(8);
  }
  if (
    process.env.ENGRAM_HOME !== engramHome ||
    process.env.ENGRAM_ACTOR_ID !== actorId ||
    process.env.ENGRAM_ACTOR_CONTEXT !== actorContext ||
    process.env.ENGRAM_SESSION_ID !== sessionId
  ) {
    writeAllSync(2, "Engram base context argv/environment mismatch\n");
    process.exit(9);
  }
  fs.appendFileSync(path.join(engramHome, "work-context-reads"), "next\n", "utf8");
  fs.writeFileSync(
    path.join(engramHome, "work-context-args.json"),
    `${JSON.stringify(args)}\n`,
    "utf8",
  );
  const mode = fs.readFileSync(projectFile, "utf8").trim();
  if (mode === "fixture-work-next-delivery") {
    // Model the documented peek/next boundary, independently of host cache.
    const cursorPath = path.join(engramHome, "work-delivery-cursor");
    const page = fs.existsSync(cursorPath)
      ? Number.parseInt(fs.readFileSync(cursorPath, "utf8").trim(), 10)
      : 0;
    if (!args.includes("--peek")) {
      fs.writeFileSync(cursorPath, String(page + 1), "utf8");
    }
    writeAllSync(
      1,
      `delivery-page-${page}\n${"x".repeat(40000)}\ncomplete-page-tail\n`,
    );
    process.exit(0);
  }
  if (
    mode === "fixture-work-next-gated" &&
    !fs.existsSync(path.join(engramHome, "work-context-released"))
  ) {
    const gate = spawnSync(
      process.env.ComSpec || "cmd.exe",
      ["/D", "/S", "/C", path.join(engramHome, "work-context-gate.cmd")],
      { stdio: ["ignore", "ignore", "inherit"], windowsHide: true },
    );
    if (gate.status !== 0) {
      throw new Error("work-context release helper failed");
    }
  }
  writeAllSync(
    1,
    `Engram work context for ${process.env.ENGRAM_SESSION_ID} as ${process.env.ENGRAM_ACTOR_ID}\n`,
  );
  process.exit(0);
}

const isReadiness = args.includes("readiness");
const isDoctor = args.includes("doctor");
if (isDoctor || isReadiness) {
  const diagnostic = isReadiness ? "readiness" : "doctor";
  fs.appendFileSync(
    path.join(engramHome, "diagnostic-commands"),
    `${diagnostic}\n`,
    "utf8",
  );
  const mode = fs.readFileSync(projectFile, "utf8").trim();
  if (mode === "fixture-diagnostic-large-refusal") {
    writeAllSync(1, `invalid-json-${"x".repeat(100000)}\n`);
    writeAllSync(2, `warning-${"y".repeat(100000)}\n`);
    process.exit(1);
  }
  if (mode === "fixture-diagnostic-marker-oversized") {
    fs.writeFileSync(projectFile, "x".repeat(4097), "utf8");
  }
  if (isReadiness && mode === "fixture-readiness-old") {
    writeAllSync(2, "unknown subcommand readiness\n");
    process.exit(2);
  }
  if (isReadiness && mode === "fixture-readiness-malformed") {
    writeAllSync(1, "{}\n");
    process.exit(0);
  }
  if (isReadiness && mode === "fixture-readiness-refusal") {
    writeAllSync(1, '{"ready":true}\n');
    process.exit(1);
  }
  if (isReadiness && mode === "fixture-report-temp") {
    writeAllSync(1, `TEMP=${process.env.TEMP ?? ""}\nTMP=${process.env.TMP ?? ""}\n`);
    process.exit(0);
  }
  const hash = crypto.createHash("sha256").update(mode, "utf8").digest("hex");
  const database = path.resolve(path.join(engramHome, "projects", hash, "engram.db"));
  if (isReadiness) {
    const refusals = {
      "fixture-readiness-repair": { code: "projection_repair_required", phase: "open" },
      "fixture-readiness-store-busy": { code: "store_open_refused", phase: "open", kind: "busy" },
      "fixture-readiness-store-io": { code: "store_open_refused", phase: "open", kind: "io" },
      "fixture-readiness-other-database-io": {
        code: "store_open_refused",
        phase: "open",
        kind: "io",
      },
      "fixture-readiness-path-io": { code: "store_open_refused", phase: "path", kind: "io" },
      "fixture-readiness-store-permission": {
        code: "store_open_refused",
        phase: "open",
        kind: "permission",
      },
    };
    const refusal = refusals[mode];
    if (refusal) {
      const payload = {
        ...refusal,
        schema_version: 1,
        scope: "readiness",
        ready: false,
        mutation_enabled: false,
        full_audit: "not_run",
        project_id: mode,
        database:
          refusal.phase === "path"
            ? null
            : mode === "fixture-readiness-other-database-io"
              ? `${database}.other`
              : database,
      };
      writeAllSync(1, `${JSON.stringify(payload)}\n`);
      process.exit(1);
    }
  }
  const ioDatabase = toExtendedWindowsPath(database);
  fs.mkdirSync(path.dirname(ioDatabase), { recursive: true });
  if (!fs.existsSync(ioDatabase)) {
    fs.writeFileSync(ioDatabase, "fixture database", "utf8");
  }
  if (mode === "fixture-diagnostic-large-report") {
    writeAllSync(2, `warning-${"y".repeat(100000)}\n`);
    writeAllSync(
      1,
      `${JSON.stringify({
        healthy: true,
        database,
        project_id: mode,
        detail: "x".repeat(100000),
      })}\n`,
    );
    process.exit(0);
  }
  if (isReadiness) {
    writeAllSync(
      1,
      `${JSON.stringify({
        schema_version: 1,
        scope: "readiness",
        ready: true,
        full_audit: "not_run",
        mutation_enabled: false,
        work_schema_version: 1,
        host_path_policy: { stored: "fixture", resolved: "fixture", status: "matched" },
        database,
        project_id: mode,
      })}\n`,
    );
    process.exit(0);
  }
  writeAllSync(
    1,
    `${JSON.stringify({
      healthy: mode !== "fixture-audit-unhealthy",
      database,
      project_id: mode,
    })}\n`,
  );
  if (mode === "fixture-audit-unhealthy") {
    writeAllSync(2, "development redactor provides no protection\n");
    process.exit(1);
  }
  process.exit(0);
}

if (
  !actorId ||
  !sessionId ||
  process.env.ENGRAM_HOME !== engramHome ||
  process.env.ENGRAM_ACTOR_ID !== actorId ||
  process.env.ENGRAM_ACTOR_CONTEXT !== actorContext ||
  process.env.ENGRAM_SESSION_ID !== sessionId
) {
  writeAllSync(2, "Engram control argv/environment mismatch\n");
  process.exit(10);
}

function writeResult(result) {
  writeAllSync(1, `${JSON.stringify({ status: "ok", result })}\n`);
}

function writeControlError(code, message) {
  writeAllSync(1, `${JSON.stringify({ status: "error", error: { code, message } })}\n`);
}

async function runControl() {
  // Tree fixtures publish startup only after the test owns the descendant's
  // process handle. Cold process startup is not part of a request deadline.
  const initialMode = fs.readFileSync(projectFile, "utf8").trim();
  if (initialMode.startsWith("fixture-tree-")) {
    const descendantPath = path.join(engramHome, "engram-descendant.mjs");
    if (initialMode === "fixture-tree-eof") {
      // Avoid inheriting control-pipe handles on Windows; keep the descendant
      // in this process tree so job-object cleanup terminates it on EOF.
      const child = spawn(process.execPath, [descendantPath], {
        stdio: "ignore",
        windowsHide: true,
      });
      child.unref();
    } else {
      const child = spawn(process.execPath, [descendantPath], {
        stdio: ["ignore", "pipe", "ignore"],
        windowsHide: true,
      });
      await new Promise((resolve, reject) => {
        let buffer = "";
        child.stdout.setEncoding("utf8");
        child.stdout.on("data", (chunk) => {
          buffer += chunk;
          const parts = buffer.split(/\r?\n/);
          buffer = parts.pop() ?? "";
          for (const readyLine of parts) {
            if (readyLine.includes("termal-descendant-ready")) {
              resolve();
              return;
            }
          }
          if (buffer.includes("termal-descendant-ready")) {
            resolve();
          }
        });
        child.stdout.on("end", () => {
          reject(new Error("descendant exited before readiness"));
        });
        child.on("error", reject);
      });
      child.stdout.resume();
      child.stdout.unref();
      child.unref();
    }
  }

  if (initialMode.startsWith("fixture-stderr-")) {
    fs.writeFileSync(path.join(engramHome, "stderr-child-pid"), String(process.pid), "utf8");
    writeAllSync(
      2,
      `thread 'fixture' panicked at PRIVATE_PATH token=PRIVATE_TOKEN PRIVATE_REQUEST ${"x".repeat(131072)}`,
    );
    if (initialMode === "fixture-stderr-startup-exit") {
      process.exit(0);
    }
  }

  writeAllSync(1, "termal-engram-control-fixture-ready\n");

  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const lines = rl[Symbol.asyncIterator]();
  while (true) {
    const next = await lines.next();
    if (next.done) break;
    const line = next.value;
    const frameLog = path.join(engramHome, "control-frames.jsonl");
    if (fs.existsSync(frameLog)) {
      fs.appendFileSync(frameLog, `${line}\n`, "utf8");
    }
    const mode = fs.readFileSync(projectFile, "utf8").trim();
    if (mode === "fixture-stderr-exit" || mode === "fixture-eof") {
      process.exit(0);
    }
    if (mode === "fixture-hang" || mode === "fixture-stderr-hang") {
      // No response and no timer: the host must kill this blocked reader.
      await lines.next();
      process.exit(0);
    }
    if (mode.startsWith("fixture-tree-")) {
      if (mode === "fixture-tree-eof") {
        process.exit(0);
      }
      if (mode === "fixture-tree-reply") {
        const request = JSON.parse(line);
        if (request.operation === "work_session_read") {
          // Framing-only transport response, not an identity or capability proof.
          writeResult({ binding: null });
        } else {
          writeControlError("invalid_request", "unsupported fixture operation");
        }
        continue;
      }
      await lines.next();
      process.exit(0);
    }
    if (mode === "fixture-malformed") {
      writeAllSync(1, '{"status":\n');
      continue;
    }
    // Terminal control-startup replies: one flushed error line answering the
    // frame, then a nonzero exit, with no dispatch.
    if (mode === "fixture-startup-busy") {
      writeControlError(
        "control_startup_busy",
        "Engram control startup could not acquire the store.",
      );
      process.exit(3);
    }
    if (mode === "fixture-startup-refused") {
      writeControlError("control_startup_refused", "Engram control startup was refused.");
      process.exit(3);
    }
    // Request-level error replies on a healthy connection, which continues.
    if (mode === "fixture-remote-storage-error") {
      writeControlError("storage_error", "COMMIT or rollback failed");
      continue;
    }
    if (mode === "fixture-remote-unknown-code") {
      writeControlError("fixture_future_code", "a code this host does not know");
      continue;
    }
    const request = JSON.parse(line);
    const rootRead = path.join(engramHome, "root-lifecycle-read.json");
    if (request.operation === "named_root_read" && fs.existsSync(rootRead)) {
      writeResult(JSON.parse(fs.readFileSync(rootRead, "utf8")));
      continue;
    }
    if (request.operation === "work_session_read") {
      // Framing-only transport response, not an identity or capability proof.
      writeResult({ binding: null });
      continue;
    }
    writeControlError("invalid_request", "unsupported fixture operation");
  }
}

await runControl();
