// Test-only registration witnesses mounted by scripts/test-launcher-registration.test.mjs.
// Owns the held host acknowledgement and execution barriers; it does not own
// registration, run indexing, credit, or restart policy in the product.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { basename, join, relative } from "node:path";
import test, { describe } from "node:test";
import { fileURLToPath } from "node:url";
import { createRun, executeRun, startDetachedRun } from "./test-launcher.mjs";
import { registerTestRun, validateRunRegistration, boundedStateLockEvidence, registrationBudgetMs, sourceRegistrationBudgetMs } from "./test-run-registration.mjs";
import { fixtureSourceEnvironment } from "./test-launcher-source-owner-fixture.mjs";
import { sourceMetadataBudgetMs } from "./source-id-budget.mjs";

// Use this Node executable with the fixture preload, independent of the
// installed Engram or a fixture's Cargo home.
function sourceOwnerFixture() {
  return { binaryPath: realpathSync.native(process.execPath), sourceVersion: 1 };
}

function stateLockEvidenceFixture() {
  return {
    contract: "termal-state-lock-observation", version: 1,
    instanceId: "11111111-1111-4111-8111-111111111111", mutexEpoch: "1",
    lossCount: 0, evictionCount: 0, truncationCount: 0,
    partial: false, unavailable: false,
    note: "requested wait includes wall scheduling",
    waits: [{ holdId: "2", site: { file: "src/test_run_registration.rs", line: 101, column: 5 },
      requestedMicros: 20, acquiredMicros: 60 }],
    holders: [{ holdId: "1", site: { file: "src/test_runs.rs", line: 202, column: 9 },
      acquiredMicros: 10, releasedMicros: 50, state: "released" }],
  };
}

function registrationRootSpelling(t, root, spelling) {
  if (spelling === "original") return root;
  const canonical = realpathSync.native(root);
  if (spelling === "short-name") {
    if (process.platform !== "win32") {
      t.skip("Windows 8.3 short-name witness requires Windows; directory alias is tested separately");
      return;
    }
    const short = execFileSync(process.env.ComSpec ?? "cmd.exe", [
      "/d", "/v:off", "/c", "for %I in (.) do @echo %~fsI",
    ], {
      encoding: "utf8", windowsHide: true,
      cwd: canonical,
    }).trim();
    assert.ok(short, "the native short-path query must return a path");
    if (short.toLowerCase() === canonical.toLowerCase()) {
      t.skip("This test volume supplies no distinct Windows 8.3 spelling; directory alias is tested separately");
      return;
    }
    assert.equal(realpathSync.native(short), canonical);
    t.diagnostic(`Windows 8.3 witness: ${short} -> ${canonical}`);
    return short;
  }
  // Git ignores this alias under .git; it must not enter the source fingerprint.
  const alias = join(root, ".git", "registration directory alias");
  symlinkSync(canonical, alias, process.platform === "win32" ? "junction" : "dir");
  assert.notEqual(alias, canonical, "the witness must use different path spellings");
  assert.equal(realpathSync.native(alias), canonical);
  return alias;
}

function barrier() {
  let release;
  const ready = new Promise((resolve) => { release = resolve; });
  return { ready, release };
}

export async function registrationHost(callback, {
  status = 201, registered = true, autoAcknowledge = false, acceptRegistration = true,
  acknowledgement, rawAcknowledgement, queryStatus = 200, queryTransform,
  loseFirstReply = false, loseAllReplies = false, loseReply = () => false,
  errorReason, sourceOwnerHeaders, inspectSourceOwner, sourceOwner = sourceOwnerFixture(),
} = {}) {
  const received = barrier();
  const acknowledge = barrier();
  const requests = [];
  const queries = [];
  const registrations = new Map();
  if (autoAcknowledge) acknowledge.release();
  const server = createServer(async (request, response) => {
    // Keep each fixture exchange independent of pooled idle connections while
    // synchronous Git and source-owner probes occupy the test process.
    response.setHeader("connection", "close");
    try {
      if (request.method === "GET" && /^\/api\/sessions\/[^/]+\/source-owner$/u.test(request.url)) {
        inspectSourceOwner?.(request.headers);
        response.writeHead(200, { "content-type": "application/json", ...sourceOwnerHeaders });
        response.end(JSON.stringify(sourceOwner));
        return;
      }
      if (request.method === "GET") {
        queries.push(request.url);
        const query = new URL(request.url, "http://fixture.local");
        const runId = decodeURIComponent(query.pathname.slice("/api/test-runs/".length));
        const saved = registrations.get(runId);
        response.writeHead(saved ? queryStatus : 404, { "content-type": "application/json" });
        const run = saved ? {
          runId, runDir: saved.runDirectory, worktree: saved.request.root,
          ownerSessionId: saved.request.owner, initiatingSessionId: saved.request.owner,
          creatorPid: saved.request.creatorPid, startedAt: saved.request.started,
          detached: saved.request.detached, registrationState: "registered", trackingDurability: "durable",
          trackingProvenances: ["launcherRegistered"],
          ...(saved.request.requestMessageId === undefined ? {} : { requestMessageId: saved.request.requestMessageId }),
        } : undefined;
        response.end(JSON.stringify(errorReason && queryStatus >= 400
          ? { error: errorReason } : { run: queryTransform ? queryTransform(run) : run }));
        return;
      }
      let body = "";
      for await (const chunk of request) body += chunk;
      const record = { method: request.method, path: request.url, headers: request.headers, body: JSON.parse(body), rawBody: body };
      requests.push(record);
      if (acceptRegistration && !registrations.has(record.body.runId)) {
        registrations.set(record.body.runId, {
          runDirectory: record.body.runDirectory,
          request: JSON.parse(readFileSync(join(record.body.runDirectory, "request.json"), "utf8")),
        });
      }
      received.release(record);
      await acknowledge.ready;
      if (loseAllReplies || (loseFirstReply && requests.length === 1) || loseReply(record, requests.length)) {
        response.destroy();
        return;
      }
      const responseStatus = typeof status === "function" ? status(record) : status;
      response.writeHead(responseStatus, { "content-type": "application/json" });
      const normalAck = {
        contract: "termal-durable-test-run-registration", version: 1, runId: record.body.runId, registered,
      };
      response.end(rawAcknowledgement ?? JSON.stringify(errorReason && responseStatus >= 400
        ? { error: errorReason } : typeof acknowledgement === "function"
          ? acknowledgement(normalAck) : acknowledgement ?? normalAck));
    } catch (error) {
      received.release({ error });
      response.writeHead(400);
      response.end();
    }
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  try {
    await callback({
      url: `http://127.0.0.1:${server.address().port}`,
      received: received.ready,
      acknowledge: acknowledge.release,
      requests,
      queries,
      registrations,
    });
  } finally {
    acknowledge.release();
    server.closeAllConnections();
    await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
  }
}

// Every ordinary launcher fixture receives a local registration service too.
// The outer real launcher retains its actual host and session environment.
export async function withHostedRegistrationFixture(root, env, callback) {
  await registrationHost(async (host) => {
    await callback(fixtureSourceEnvironment({ ...env, TERMAL_BASE_URL: host.url }));
  }, { autoAcknowledge: true });
}

function assertNoExecution(root, runDir) {
  assert.equal(existsSync(join(root, "stage-after-registration-error")), false);
  assert.equal(existsSync(join(root, "target")), false, "registration refusal must not bootstrap Cargo");
  if (!runDir) return;
  assert.equal(existsSync(join(runDir, "input.json")), false, "registration admission precedes fingerprint preflight");
  assert.equal(readdirSync(runDir).some((name) => name.startsWith("preflight-")), false);
  const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
  assert.deepEqual(result.preflight, []);
  assert.ok(result.stages.every((entry) => entry.state === "unrun"));
}

async function refusedLaunch(root, env, detached, workerExit, expectedReason = /registration/iu) {
  let runDir;
  const executed = join(root, "stage-after-registration-error");
  let error;
  try {
    runDir = await createRun({ root, detached, full: detached, scope: detached ? undefined : "focused",
      needsCargo: true,
      onRunCreated: (directory) => { runDir = directory; },
      stages: [{ name: detached ? "rust-tests" : "focused", command: process.execPath,
        args: ["-e", `require('node:fs').writeFileSync(${JSON.stringify(executed)}, 'ran')`] }],
      ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
    }, env);
    if (detached) {
      const worker = await startDetachedRun(runDir, env);
      await workerExit(worker);
    } else {
      await executeRun(runDir, env);
    }
  } catch (failure) { error = failure; }
  assert.ok(error, "the launch must be refused before any executor is admitted");
  assert.match(error.message, expectedReason);
  assertNoExecution(root, runDir);
}

// A child process a test starts. `firstOutput` is its first stdout chunk and
// `ended` its exit code, each settled by an event. A child that cannot start
// rejects both, and one that ends without output rejects `firstOutput`, so
// neither leaves the test waiting. The test's cleanup stops the child and
// waits until it is gone.
function watchChild(t, name, child) {
  const ended = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", resolve);
  });
  const firstOutput = new Promise((resolve, reject) => {
    child.stdout.once("data", (chunk) => resolve(String(chunk)));
    ended.then((code) => reject(new Error(`${name} ended with code ${code} before it wrote to stdout`)), reject);
  });
  // A rejection is reported where the test awaits it, not before.
  ended.catch(() => {});
  firstOutput.catch(() => {});
  // A write to a child that has gone fails here; `ended` reports the child.
  child.stdin?.on("error", () => {});
  t.after(async () => {
    child.kill();
    await ended.catch(() => {});
  });
  return { child, firstOutput, ended };
}

export function registerLauncherRegistrationTests({ repository, isolatedDetachedRepository, stage, appendWhenReleasedSource, workerExit, copiedLauncherFiles }) {
  async function pendingRepository(t, callback) {
    // Respect the maintained wrapper when present. A plain, filtered Node
    // invocation needs no environment prefix or writes to the OS temp folder.
    if (process.env.TERMAL_TEST_USER_TEMP) return repository(t, callback);
    let directory = fileURLToPath(new URL("../", import.meta.url));
    for (const component of [".tmp", "launcher-pending"]) {
      directory = join(directory, component);
      try { mkdirSync(directory); } catch (error) { if (error.code !== "EEXIST") throw error; }
      const entry = lstatSync(directory);
      if (entry.isSymbolicLink() || !entry.isDirectory()) {
        throw new Error(`Pending fixture parent must be a plain directory: ${directory}`);
      }
    }
    return repository(t, callback, undefined, directory);
  }

  function pendingRegistration(request) {
    const fields = ["runId", "root", "stages", "notifyTo", "full", "scope", "detached",
      "creatorPid", "owner", "started", "requiredBinaryEnv", "prerequisiteFiles", "needsCargo", "liveEngram"];
    const ordered = (value) => Array.isArray(value) ? value.map(ordered)
      : value && typeof value === "object"
        ? Object.fromEntries(Object.keys(value).sort().map((key) => [key, ordered(value[key])])) : value;
    const immutable = Object.fromEntries(fields.map((key) => [key, request[key] ?? null]));
    if (request.input !== undefined) immutable.input = request.input;
    if (request.sourceOwner !== undefined) immutable.sourceOwner = request.sourceOwner;
    return {
      error: "Durability is pending; retry the unchanged original request.",
      contract: "termal-durability-pending", version: 1, code: "durability_pending", outcome: "pending",
      operation: "test_run_registration",
      identity: { runId: request.runId, ownerSessionId: request.owner,
        requestDigest: createHash("sha256").update(JSON.stringify(ordered(immutable))).digest("hex") },
      retry: { mode: "same_request" },
    };
  }

  describe("registration-basic", { concurrency: 4 }, () => {
  test("registered committed run survives an in-place source producer update",
    { skip: process.platform === "darwin" && "appending to a signed Mach-O invalidates its signature" }, async (t) => {
      await repository(t, async (root, env) => {
        const copiedPath = join(root, ".git", "source-producer.exe");
        copyFileSync(process.execPath, copiedPath);
        const binaryPath = realpathSync.native(copiedPath);
        const copiedBytes = statSync(binaryPath).size;
        await registrationHost(async ({ url, registrations }) => {
          const programLog = join(root, ".git", "source-programs.log");
          const hosted = { ...env, TERMAL_BASE_URL: url, SOURCE_FIXTURE_PROGRAM_LOG: programLog };
          // The producer has just run when the stage opens it; the stage
          // waits out a process that holds it open (appendWhenReleasedSource).
          const runDir = await createRun({ root, input: "commit",
            stages: [stage("update-producer", appendWhenReleasedSource(binaryPath, "updated"))],
          }, hosted);
          const result = await executeRun(runDir, hosted);
          const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
          assert.ok(registrations.has(request.runId));
          const samples = readFileSync(programLog, "utf8").trim().split("\n").map(line => JSON.parse(line));
          assert.deepEqual(samples, [binaryPath, binaryPath, binaryPath]);
          assert.equal(result.stages[0].code, 0);
          assert.equal(statSync(binaryPath).size, copiedBytes + "updated".length, "the stage updated the producer in place");
          assert.equal(result.state, "passed");
          assert.ok(request.sourceId);
          assert.deepEqual(result.sourceIdBefore, request.sourceId);
          assert.deepEqual(result.sourceIdAfter, request.sourceId);
        }, { autoAcknowledge: true, sourceOwner: { binaryPath, sourceVersion: 1 } });
      });
    });

  test("an update stage waits for a file another process holds open, then appends to it", {
    skip: process.platform !== "win32" && "a handle opened without write sharing refuses an append only on Windows",
  }, async (t) => {
    await repository(t, async (root) => {
      const path = join(root, ".git", "held-file");
      writeFileSync(path, "base");
      // The holder opens the file for reading and shares only reading, as a
      // scanner may. It keeps the handle until a line arrives on its stdin.
      const powershell = join(process.env.SystemRoot ?? process.env.SYSTEMROOT ?? "C:/Windows",
        "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
      // A failed open ends the holder; it writes its line only with the handle.
      const holder = watchChild(t, "the holder", spawn(powershell, ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference = 'Stop'; $held = [System.IO.File]::Open($env:HELD_FILE, 'Open', 'Read', 'Read'); 'held'; [Console]::In.ReadLine() | Out-Null; $held.Close()"],
      { env: { ...process.env, HELD_FILE: path }, stdio: ["pipe", "pipe", "inherit"], windowsHide: true }));
      await holder.firstOutput;
      const update = watchChild(t, "the update stage", spawn(process.execPath, ["-e", appendWhenReleasedSource(path, "updated")],
        { stdio: ["ignore", "pipe", "inherit"], windowsHide: true }));
      // The stage's one line says its append was refused: it is waiting now.
      assert.match(await update.firstOutput, /^held: /u);
      assert.equal(readFileSync(path, "utf8"), "base", "nothing is appended while the holder has the file");
      holder.child.stdin.end("\n");
      assert.equal(await holder.ended, 0, "the holder let go by closing its handle, not by failing");
      assert.equal(await update.ended, 0);
      assert.equal(readFileSync(path, "utf8"), "baseupdated");
    });
  });

  test("an update stage ends at once on an error other than a held file", async (t) => {
    await repository(t, async (root) => {
      const update = watchChild(t, "the update stage", spawn(process.execPath,
        ["-e", appendWhenReleasedSource(join(root, ".git", "no-such-directory", "file"), "updated")],
        { stdio: ["ignore", "pipe", "pipe"], windowsHide: true }));
      let stdout = "";
      let stderr = "";
      update.child.stdout.on("data", (chunk) => { stdout += chunk; });
      update.child.stderr.on("data", (chunk) => { stderr += chunk; });
      const code = await update.ended;
      assert.equal(code, 1);
      assert.equal(stdout, "", "the stage never reported a held file");
      assert.match(stderr, /ENOENT/u);
    });
  });

  test("optional source owner provenance joins registration identity without changing legacy requests", async (t) => {
    await repository(t, async (root, env) => {
      await registrationHost(async (host) => {
        const runDir = join(root, ".git", "review-runs", "test-source-owner-identity");
        mkdirSync(runDir, { recursive: true });
        const request = { runId: "test-source-owner-identity", root, owner: env.TERMAL_SESSION_ID,
          creatorPid: process.pid, detached: false, started: "2026-11-06T13:00:00.000Z",
          stages: [{ name: "focused" }] };
        const runEnv = { ...env, TERMAL_BASE_URL: host.url };
        const register = async () => {
          writeFileSync(join(runDir, "request.json"), JSON.stringify(request));
          return (await registerTestRun(request, runDir, runEnv)).requestIdentity;
        };
        const legacy = await register();
        assert.equal(await register(), legacy);
        request.sourceOwner = { binaryPath: process.execPath, sha256: "a".repeat(64),
          binaryVersion: "engram fixture", sourceVersion: 1 };
        const pinned = await register();
        assert.notEqual(pinned, legacy);
        for (const [field, value] of [["binaryPath", `${process.execPath}.other`],
          ["sha256", "b".repeat(64)], ["binaryVersion", "engram other"], ["sourceVersion", 2]]) {
          const original = request.sourceOwner[field];
          request.sourceOwner[field] = value;
          assert.notEqual(await register(), pinned, field);
          request.sourceOwner[field] = original;
          assert.equal(await register(), pinned);
        }
        delete request.sourceOwner;
        assert.equal(await register(), legacy);
      }, { autoAcknowledge: true });
    });
  });

  test("ambiguous named roots print both identities and refuse the committed launcher before execution", async (t) => {
    await repository(t, async (root, env) => {
      const scripts = join(root, "scripts");
      mkdirSync(scripts);
      for (const name of copiedLauncherFiles) {
        copyFileSync(new URL(name, import.meta.url), join(scripts, name));
      }
      execFileSync("git", ["add", "--", "scripts"], { cwd: root, env });
      execFileSync("git", ["commit", "--quiet", "--no-gpg-sign", "-m", "launcher fixture"], { cwd: root, env });
      const identities = [
        "work 11111111-1111-4111-8111-111111111111 claim 22222222-2222-4222-8222-222222222222 generation 18446744073709551614",
        "work 33333333-3333-4333-8333-333333333333 claim 44444444-4444-4444-8444-444444444444 generation 18446744073709551615",
      ];
      const reason = `ambiguous named roots: ${identities.join("; ")}. Clear the earlier name or use separate worktrees.`;
      assert.ok(reason.length <= 384, "both real-sized identities and the remedy survive the host-reason limit");
      await registrationHost(async (host) => {
        const { code, output } = await new Promise((resolve, reject) => {
          const child = spawn(process.execPath, [join(scripts, "test-launcher.mjs"),
            "focused", "--input", "commit", "--", process.execPath, "-e",
            "require('node:fs').writeFileSync('stage-after-registration-error', 'ran')"], {
            cwd: root, env: { ...env, TERMAL_BASE_URL: host.url },
            stdio: ["ignore", "pipe", "pipe"], windowsHide: true,
          });
          let output = "";
          child.stdout.on("data", (chunk) => { output += chunk; });
          child.stderr.on("data", (chunk) => { output += chunk; });
          child.once("error", reject);
          child.once("close", (code) => resolve({ code, output }));
        });
        assert.equal(code, 1, output);
        assert.match(output, /FAIL launcher:.*POST HTTP 409/u);
        assert.ok(output.includes(reason), output);
        assert.equal(host.requests.length, 1, "an explicit ambiguity never retries registration");
        assert.equal(host.queries.length, 0);
        const runDir = host.requests[0].body.runDirectory;
        assert.equal(JSON.parse(readFileSync(join(runDir, "request.json"), "utf8")).input, "commit");
        assertNoExecution(root, runDir);
        const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
        assert.equal(result.state, "failed");
        assert.ok(result.error.includes(reason), result.error);
      }, { status: 409, autoAcknowledge: true, errorReason: reason });
    });
  });

  test("durability pending registration remains recoverable after the bounded identical replay", async (t) => {
    await pendingRepository(t, async (root, env) => {
      let pending;
      let unresolved = true;
      let service;
      await registrationHost(async (host) => {
        service = host;
        let runDir;
        let failure;
        try {
          await createRun({ root, full: false, scope: "focused", needsCargo: true,
            onRunCreated: (directory) => { runDir = directory; },
            stages: [stage("focused", "throw new Error('pending registration admitted execution')")],
          }, { ...env, TERMAL_BASE_URL: host.url });
        } catch (error) { failure = error; }
        assert.ok(failure, "pending is not a registered receipt");
        assertNoExecution(root, runDir);
        assert.equal(host.requests.length, 2, "typed pending permits one bounded identical replay");
        assert.equal(host.requests[1].rawBody, host.requests[0].rawBody);
        assert.equal(host.queries.length, 0, "pending cannot enter ACK confirmation");
        const original = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
        const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
        assert.equal(original.registration, undefined, "no successful receipt is fabricated");
        assert.equal(result.state, "failed", "the launcher does not report a completed check");

        // A later explicit confirmation uses the same run: the host now acknowledges
        // the same row. Neither the immutable request nor the run is replaced.
        unresolved = false;
        const registered = await registerTestRun(original, runDir, { ...env, TERMAL_BASE_URL: host.url });
        assert.equal(registered.registered, true);
        assert.equal(registered.runId, original.runId);
        assert.equal(registered.requestIdentity, pending.identity.requestDigest);
        assert.equal(host.requests.length, 3);
        assert.equal(host.requests[2].rawBody, host.requests[0].rawBody);
        assert.equal(host.registrations.size, 1);
        assertNoExecution(root, runDir);

        // Contract assertions last, after the explicit same-request witness.
        assert.deepEqual(failure.durabilityPending, pending);
        assert.equal(result.registration.state, "pending");
        assert.deepEqual(result.registration.pending, pending);
      }, { autoAcknowledge: true, status: () => unresolved ? 503 : 201, acknowledgement: (ack) => {
        if (!unresolved) return ack;
        // The fixture receives the actual immutable request before replying.
        pending = pendingRegistration(service.registrations.get(ack.runId).request);
        return pending;
      } });
    });
  });
  });

  test("durability pending registration recovers a delayed commit before executing its stage once", async (t) => {
    await pendingRepository(t, async (root, originalEnv) => {
      let service;
      let committed = false;
      let commits = 0;
      const epoch = Date.now();
      let elapsed = 0;
      t.mock.method(Date, "now", () => epoch + elapsed);
      const originalFetch = globalThis.fetch;
      const postOperations = [];
      t.mock.method(globalThis, "fetch", (url, options = {}) => {
        if (options.method === "POST") postOperations.push(options.headers["x-termal-registration-operation"]);
        return originalFetch(url, options);
      });
      await registrationHost(async (host) => {
        service = host;
        const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
        const executed = join(root, ".git", "pending-recovered-stage");
        const runDir = await createRun({ root, full: false, scope: "focused",
          stages: [stage("focused", `require('node:fs').appendFileSync(${JSON.stringify(executed)}, 'once\\n')`)],
        }, env);
        const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
        assert.equal(request.registration.state, "registered");
        assert.equal(host.requests.length, 2);
        assert.equal(host.requests[0].rawBody, host.requests[1].rawBody);
        assert.equal(host.registrations.size, 1);
        assert.equal(commits, 1);
        assert.equal(postOperations.length, 2);
        assert.ok(postOperations[0]);
        assert.equal(postOperations[0], postOperations[1], "recovery preserves the original operation identity");
        assert.equal(host.queries.length, 1, "ACK still requires exact durable readback");
        assert.equal(existsSync(executed), false, "registration recovery does not execute the stage");
        t.mock.restoreAll();
        assert.equal((await executeRun(runDir, env)).state, "passed");
        assert.equal(readFileSync(executed, "utf8"), "once\n");
        assert.equal(host.requests.length, 2, "worker confirmation does not mint a registration");
      }, { autoAcknowledge: true, status: () => {
        elapsed = service.requests.length === 1 ? 5000 : 6500;
        if (service.requests.length === 2) { committed = true; commits += 1; }
        return service.requests.length === 1 ? 503 : 201;
      }, acknowledgement: (ack) => service.requests.length === 1
        ? pendingRegistration(service.registrations.get(ack.runId).request) : ack,
      queryTransform: (run) => ({ ...run, trackingDurability: committed ? "durable" : "unconfirmed" }) });
    });
  });

  for (const recovery of ["pending", "transport loss"]) {
    test(`durability pending registration retains its identity when recovery ends in ${recovery}`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        let service;
        let pending;
        let runDir;
        const epoch = Date.now();
        let elapsed = 0;
        const budget = sourceRegistrationBudgetMs;
        t.mock.method(Date, "now", () => epoch + elapsed);
        await registrationHost(async (host) => {
          service = host;
          let failure;
          try {
            await createRun({ root, full: false, scope: "focused", needsCargo: true,
              onRunCreated: (directory) => { runDir = directory; },
              stages: [stage("focused", "throw new Error('pending recovery admitted execution')")],
            }, { ...env, TERMAL_BASE_URL: host.url });
          } catch (error) { failure = error; }
          assert.ok(failure);
          assert.deepEqual(failure.durabilityPending, pending);
          assert.equal(host.requests.length, 2, "both POSTs reach the host, with no third attempt");
          assert.equal(host.requests[0].rawBody, host.requests[1].rawBody);
          assert.equal(host.queries.length, 0);
          assert.equal(host.registrations.size, 1);
          assertNoExecution(root, runDir);
          const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          assert.equal(result.registration.state, "pending", "a deadline is not a no-write witness");
          assert.deepEqual(result.registration.pending.identity, pending.identity);
        }, { autoAcknowledge: true, status: 503, loseReply: (_record, ordinal) => {
          if (ordinal !== 2 || recovery !== "transport loss") return false;
          elapsed = budget;
          return true;
        }, acknowledgement: (ack) => {
          elapsed = service.requests.length === 1 ? 5000 : budget;
          pending = pendingRegistration(service.registrations.get(ack.runId).request);
          return pending;
        } });
      });
    });
  }

  for (const fault of ["HTTP 500", "HTTP 409", "non-pending 503", "mismatched pending", "invalid ACK", "GET not durable", "GET HTTP 500"]) {
    test(`durability pending registration survives a recovery ${fault} without another POST`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        let service;
        let pending;
        let runDir;
        const stateLock = stateLockEvidenceFixture();
        await registrationHost(async (host) => {
          service = host;
          let failure;
          try {
            await createRun({ root, full: false, scope: "focused", needsCargo: true,
              onRunCreated: (directory) => { runDir = directory; },
              stages: [stage("focused", "throw new Error('failed recovery admitted execution')")],
            }, { ...env, TERMAL_BASE_URL: host.url });
          } catch (error) { failure = error; }
          assert.ok(failure);
          assert.deepEqual(failure.durabilityPending, pending, "the first queued write remains unresolved");
          assert.deepEqual(failure.stateLock, stateLock, "retain only the original validated advisory block");
          assert.equal(host.requests.length, 2);
          assert.equal(host.requests[0].rawBody, host.requests[1].rawBody);
          assert.equal(host.registrations.size, 1);
          assert.equal(host.queries.length, fault.startsWith("GET") ? 1 : 0);
          assert.doesNotMatch(failure.message, /HTTP 503: registration durability is pending/u,
            "the latest recovery error remains visible instead of the first pending diagnostic");
          assertNoExecution(root, runDir);
          const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          assert.equal(result.registration.state, "pending");
          assert.deepEqual(result.registration.pending, pending);
          assert.deepEqual(result.registration.stateLock, stateLock);
          assert.equal(JSON.parse(readFileSync(join(runDir, "request.json"), "utf8")).registration, undefined);
        }, { autoAcknowledge: true, status: () => {
          if (service.requests.length === 1) return 503;
          return fault === "HTTP 500" ? 500 : fault === "HTTP 409" ? 409
            : fault === "non-pending 503" || fault === "mismatched pending" ? 503 : 201;
        }, acknowledgement: (ack) => {
          if (service.requests.length === 1) {
            pending = pendingRegistration(service.registrations.get(ack.runId).request);
            return { ...pending, stateLock };
          }
          if (fault === "mismatched pending") return { ...pending, identity: { ...pending.identity, runId: "test-unrelated" } };
          if (fault.startsWith("HTTP") || fault === "non-pending 503") return { error: "recovery registration refused" };
          return fault === "invalid ACK" ? { ...ack, registered: false } : ack;
        }, queryStatus: fault === "GET HTTP 500" ? 500 : 200,
        queryTransform: (run) => fault === "GET not durable" ? { ...run, trackingDurability: "unconfirmed" } : run });
      });
    });
  }

  for (const pinned of [false, true]) {
    test(`registration preserves a late held-claim refusal for ${pinned ? "pinned" : "plain"} input`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        const runDir = join(root, ".git", "review-runs", "test-late-held-refusal");
        mkdirSync(runDir, { recursive: true });
        const request = { runId: "test-late-held-refusal", root, owner: env.TERMAL_SESSION_ID,
          creatorPid: process.pid, detached: false, started: "2026-11-08T00:46:00.000Z",
          stages: [{ name: "focused" }], ...(pinned ? { sourceOwner: sourceOwnerFixture() } : {}) };
        const original = JSON.stringify(request);
        writeFileSync(join(runDir, "request.json"), original);
        const epoch = Date.now();
        let elapsed = 0;
        t.mock.method(Date, "now", () => epoch + elapsed);
        t.mock.timers.enable({ apis: ["setTimeout"] });
        const advance = (milliseconds) => {
          elapsed += milliseconds;
          t.mock.timers.tick(milliseconds);
        };
        const reason = "registration shared deadline exceeded after held-claim read";
        await registrationHost(async (host) => {
          let failure;
          try { await registerTestRun(request, runDir, { ...env, TERMAL_BASE_URL: host.url }); }
          catch (error) { failure = error; }
          assert.ok(failure, "the host's shared deadline still refuses publication");
          assert.match(failure.message, /HTTP 409/u, "receive the definitive refusal, not a client abort");
          assert.ok(failure.message.includes(reason), failure.message);
          assert.doesNotMatch(failure.message, /category=aborted|outcome is unknown/u);
          assert.equal(failure.durabilityPending, undefined);
          assert.equal(host.requests.length, 1, "a definitive refusal is never retried");
          assert.equal(host.queries.length, 0, "no receipt confirmation after refusal");
          assert.equal(host.registrations.size, 0, "no late publication");
          assert.equal(readFileSync(join(runDir, "request.json"), "utf8"), original);
          assert.equal(existsSync(join(runDir, "input.json")), false, "no execution admission");
        }, { autoAcknowledge: true, acceptRegistration: false, errorReason: reason,
          status: () => {
            // The source phase precedes the claim budget for pinned input.
            if (pinned) advance(sourceMetadataBudgetMs);
            advance(10_000); // StateInner/authority snapshot wait.
            advance(55_000); // Admitted held read keeps its minimum window.
            return 409;
          } });
      });
    });
  }

  for (const pinned of [false, true]) {
    test(`durability pending registration rejects a ${pinned ? "pinned" : "plain"} recovery ACK after the original deadline`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        const runDir = join(root, ".git", "review-runs", "test-late-recovery-ack");
        mkdirSync(runDir, { recursive: true });
        const request = { runId: "test-late-recovery-ack", root, owner: env.TERMAL_SESSION_ID,
          creatorPid: process.pid, detached: false, started: "2026-11-08T00:46:00.000Z",
          stages: [{ name: "focused" }], ...(pinned ? { sourceOwner: sourceOwnerFixture() } : {}) };
        writeFileSync(join(runDir, "request.json"), JSON.stringify(request));
        const epoch = Date.now();
        const budget = pinned ? sourceRegistrationBudgetMs : registrationBudgetMs;
        let elapsed = 0;
        let service;
        t.mock.method(Date, "now", () => epoch + elapsed);
        await registrationHost(async (host) => {
          service = host;
          let failure;
          try { await registerTestRun(request, runDir, { ...env, TERMAL_BASE_URL: host.url }); }
          catch (error) { failure = error; }
          assert.ok(failure?.durabilityPending, "a late ACK cannot establish a receipt");
          assert.equal(host.requests.length, 2, "the ACK is from the real recovery request");
          assert.equal(host.queries.length, 0, "the original deadline leaves no GET/admission budget");
          assert.match(failure.message, new RegExp(`deadlineEpochMs=${epoch + budget}; remainingMs=0;`, "u"));
        }, { autoAcknowledge: true, status: () => service.requests.length === 1 ? 503 : 201,
        acknowledgement: (ack) => {
          elapsed = service.requests.length === 1 ? budget - 2000 : budget + 1;
          return service.requests.length === 1 ? pendingRegistration(request) : ack;
        } });
      });
    });
  }

  for (const pinned of [false, true]) {
    test(`durability pending registration does not reset its ${pinned ? "pinned" : "plain"} overall deadline`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        const runDir = join(root, ".git", "review-runs", "test-pending-original-deadline");
        mkdirSync(runDir, { recursive: true });
        const request = { runId: "test-pending-original-deadline", root, owner: env.TERMAL_SESSION_ID,
          creatorPid: process.pid, detached: false, started: "2026-11-08T00:46:00.000Z",
          stages: [{ name: "focused" }], ...(pinned ? { sourceOwner: sourceOwnerFixture() } : {}) };
        const original = JSON.stringify(request);
        writeFileSync(join(runDir, "request.json"), original);
        const epoch = Date.now();
        const budget = pinned ? sourceRegistrationBudgetMs : registrationBudgetMs;
        let elapsed = 0;
        t.mock.method(Date, "now", () => epoch + elapsed);
        await registrationHost(async (host) => {
          let failure;
          try { await registerTestRun(request, runDir, { ...env, TERMAL_BASE_URL: host.url }); }
          catch (error) { failure = error; }
          assert.ok(failure?.durabilityPending, "exhaustion retains the pending identity");
          assert.equal(failure.durabilityPending.identity.runId, request.runId);
          assert.equal(host.requests.length, 1, "no second POST starts after the original deadline");
          assert.equal(host.queries.length, 0);
          assert.equal(readFileSync(join(runDir, "request.json"), "utf8"), original);
          assert.match(failure.message, new RegExp(`budgetMs=${budget};.*remainingMs=0;`, "u"));
        }, { autoAcknowledge: true, status: 503, acknowledgement: () => {
          elapsed = budget;
          return pendingRegistration(request);
        } });
      });
    });
  }

  test("durability pending registration keeps a definite HTTP refusal terminal without execution", async (t) => {
    await pendingRepository(t, async (root, env) => {
      await registrationHost(async (host) => {
        let runDir;
        let failure;
        try {
          await createRun({ root, full: false, scope: "focused", needsCargo: true,
            onRunCreated: (directory) => { runDir = directory; },
            stages: [stage("focused", "throw new Error('refused registration admitted execution')")],
          }, { ...env, TERMAL_BASE_URL: host.url });
        } catch (error) { failure = error; }
        assert.ok(failure);
        assert.equal(failure.durabilityPending, undefined);
        assert.equal(host.requests.length, 1);
        assert.equal(host.queries.length, 0);
        assertNoExecution(root, runDir);
        assert.equal(JSON.parse(readFileSync(join(runDir, "results.json"), "utf8")).registration.state, "failed");
      }, { autoAcknowledge: true, status: 409, acceptRegistration: false,
        errorReason: "registration refused before enqueue" });
    });
  });

  for (const invalid of ["contract", "version", "code", "outcome", "operation", "runId", "digest", "owner", "retry", "error", "status"]) {
    test(`durability pending registration rejects a mismatched envelope: ${invalid}`, async (t) => {
      await pendingRepository(t, async (root, env) => {
        let service;
        await registrationHost(async (host) => {
          service = host;
          let runDir;
          let failure;
          try {
            await createRun({ root, full: false, scope: "focused", needsCargo: true,
              onRunCreated: (directory) => { runDir = directory; },
              stages: [stage("focused", "throw new Error('malformed pending admitted execution')")],
            }, { ...env, TERMAL_BASE_URL: host.url });
          } catch (error) { failure = error; }
          assert.ok(failure);
          assertNoExecution(root, runDir);
          assert.equal(host.requests.length, 1, "malformed pending does not authorize replay");
          assert.equal(host.queries.length, 0);
          assert.equal(failure.durabilityPending, undefined, "unrelated identities are not this pending operation");
          assert.equal(failure.stateLock, undefined, "advisory data cannot validate an unrelated pending operation");
          const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          assert.notEqual(result.registration.state, "pending");
          assert.equal(result.registration.pending, undefined);
        }, { autoAcknowledge: true, status: invalid === "status" ? 201 : 503, acknowledgement: (ack) => {
          const pending = pendingRegistration(service.registrations.get(ack.runId).request);
          switch (invalid) {
            case "contract": pending.contract = "unrelated-contract"; break;
            case "version": pending.version = 2; break;
            case "code": pending.code = "definitely_not_applied"; break;
            case "outcome": pending.outcome = "not_applied"; break;
            case "operation": pending.operation = "named_root_release"; break;
            case "runId": pending.identity.runId = "test-another-run"; break;
            case "digest": pending.identity.requestDigest = "0".repeat(64); break;
            case "owner": pending.identity.ownerSessionId = "another-owner"; break;
            case "retry": pending.retry.mode = "new_request"; break;
            case "error": pending.error = ""; break;
          }
          return { ...pending, stateLock: stateLockEvidenceFixture() };
        } });
      });
    });
  }

  test("durability pending registration is not accepted on GET confirmation", async (t) => {
    await pendingRepository(t, async (root, env) => {
      await registrationHost(async (host) => {
        const originalFetch = globalThis.fetch;
        t.mock.method(globalThis, "fetch", async (url, options = {}) => {
          if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
          const response = await originalFetch(url, options);
          if ((options.method ?? "GET") !== "GET") return response;
          await response.body.cancel();
          const saved = [...host.registrations.values()][0];
          return new Response(JSON.stringify(pendingRegistration(saved.request)), { status: 503 });
        });
        const failure = await registrationFailure(root, { ...env, TERMAL_BASE_URL: host.url });
        assert.equal(failure.durabilityPending, undefined);
        assert.equal(host.requests.length, 1, "confirmation failure cannot resend POST");
        assert.equal(host.queries.length, 1);
        t.mock.restoreAll();
      }, { autoAcknowledge: true });
    });
  });

  test("durability pending registration retains only bounded supported fields", async (t) => {
    await pendingRepository(t, async (root, env) => {
      let service;
      await registrationHost(async (host) => {
        service = host;
        const failure = await registrationFailure(root, { ...env, TERMAL_BASE_URL: host.url });
        const pending = failure.durabilityPending;
        assert.ok(pending, "the supported envelope survives diagnostic and launcher wrappers");
        assert.deepEqual(Object.keys(pending).sort(),
          ["error", "contract", "version", "code", "outcome", "operation", "identity", "retry"].sort());
        assert.deepEqual(Object.keys(pending.identity).sort(), ["runId", "requestDigest", "ownerSessionId"].sort());
        assert.ok(pending.error.length <= 384);
        assert.doesNotMatch(pending.error, /[\r\n\u0000]/u);
        assert.doesNotMatch(JSON.stringify(pending), /private-field-sentinel/u);
        assert.equal(host.requests.length, 2);
        assert.equal(host.queries.length, 0);
      }, { autoAcknowledge: true, status: 503, acknowledgement: (ack) => {
        const pending = pendingRegistration(service.registrations.get(ack.runId).request);
        return { ...pending, error: `pending\n${"x".repeat(500)}`, extra: "private-field-sentinel",
          identity: { ...pending.identity, extra: "private-field-sentinel" } };
      } });
    });
  });

  test("state lock registration evidence survives the run record without changing launcher decisions", async (t) => {
    const block = stateLockEvidenceFixture();
    const outcomes = [];
    const records = [];
    for (const withEvidence of [false, true]) {
      await pendingRepository(t, async (root, env) => {
        let service;
        await registrationHost(async (host) => {
          service = host;
          let runDir;
          let failure;
          try {
            await createRun({ root, full: false, scope: "focused", needsCargo: true,
              onRunCreated: (directory) => { runDir = directory; },
              stages: [stage("focused", "throw new Error('advisory block admitted execution')")],
            }, { ...env, TERMAL_BASE_URL: host.url });
          } catch (error) { failure = error; }
          assert.ok(failure);
          assertNoExecution(root, runDir);
          const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
          outcomes.push({ state: result.state, exitCode: result.exitCode,
            registrationState: result.registration.state, stages: result.stages,
            posts: host.requests.length, gets: host.queries.length,
            retry: failure.durabilityPending?.retry, receipt: request.registration });
          records.push({ failure, registration: result.registration });
        }, { autoAcknowledge: true, status: 503, acknowledgement: (ack) => {
          const pending = pendingRegistration(service.registrations.get(ack.runId).request);
          return withEvidence ? { ...pending,
            stateLock: { ...block, exitCode: 0, retry: true, deadline: 999999,
              extra: "private-field-sentinel" }, extra: "private-field-sentinel" } : pending;
        } });
      });
    }
    assert.deepEqual(outcomes[1], outcomes[0],
      "advisory evidence cannot affect exit code, replay, deadline, ACK or stage/credit eligibility");
    assert.equal(outcomes[1].exitCode, 1);
    assert.equal(outcomes[1].posts, 2);
    assert.equal(outcomes[1].gets, 0, "advisory evidence never authorizes a diagnostic fetch or ACK");
    assert.equal(records[0].registration.stateLock, undefined);
    assert.deepEqual(records[1].registration.stateLock, block,
      "the original run must retain the bounded allowlisted holder block");
    assert.deepEqual(records[1].failure.stateLock, block);
    assert.ok(Buffer.byteLength(JSON.stringify(records[1].registration.stateLock)) <= 2048);
    assert.doesNotMatch(JSON.stringify(records[1].registration), /private-field-sentinel/u);
  });

  for (const [name, mutate] of [
    ["version", (v) => { v.version = 2; }],
    ["unsafe timestamp", (v) => { v.waits[0].acquiredMicros = Number.MAX_SAFE_INTEGER + 1; }],
    ["backwards wait", (v) => { v.waits[0].requestedMicros = 61; }],
    ["backwards release", (v) => { v.holders[0].releasedMicros = 9; }],
    ["unknown holder state", (v) => { v.holders[0].state = "runtime_owner"; }],
    ["absolute path", (v) => { v.holders[0].site.file = "C:/private/secret.rs"; }],
    ["traversal", (v) => { v.holders[0].site.file = "src/../private.rs"; }],
    ["too many waits", (v) => { v.waits = Array(9).fill(v.waits[0]); }],
    ["too many holders", (v) => { v.holders = Array(5).fill(v.holders[0]); }],
    ["unmarked lost history", (v) => { v.lossCount = 1; }],
    ["oversized block", (v) => {
      v.waits[0].site.file = `src/${"a".repeat(85)}.rs`;
      v.holders[0].site.file = v.waits[0].site.file;
      v.waits = Array(8).fill(v.waits[0]); v.holders = Array(4).fill(v.holders[0]);
    }],
  ]) {
    test(`state lock registration evidence discards unsupported advisory data: ${name}`, () => {
      const value = stateLockEvidenceFixture();
      mutate(value);
      assert.equal(boundedStateLockEvidence(value), undefined);
    });
  }

  test("state lock registration evidence preserves active ages and explicit partial indicators", () => {
    const value = stateLockEvidenceFixture();
    value.lossCount = 2; value.partial = true; value.unavailable = true;
    value.holders = [{ holdId: "1", site: value.holders[0].site,
      acquiredMicros: 10, ageMicros: 60, state: "active", secret: "private-field-sentinel" }];
    const block = boundedStateLockEvidence(value);
    assert.equal(block.partial, true);
    assert.equal(block.unavailable, true);
    assert.equal(block.lossCount, 2);
    assert.equal(block.holders[0].state, "active");
    assert.equal(block.holders[0].ageMicros, 60);
    assert.equal(block.holders[0].releasedMicros, undefined);
    assert.doesNotMatch(JSON.stringify(block), /private-field-sentinel/u);
  });

  async function registrationFailure(root, env) {
    let runDir;
    let failure;
    try {
      await createRun({ root, full: false, scope: "focused", needsCargo: true,
        onRunCreated: (directory) => { runDir = directory; },
        stages: [stage("focused", "throw new Error('registration failure admitted execution')")],
      }, env);
    } catch (error) { failure = error; }
    assert.ok(failure, "registration must fail before any execution");
    assertNoExecution(root, runDir);
    failure.registrationRunId = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8")).runId;
    return failure;
  }

  function assertDiagnostic(failure, method, phase, category, status) {
    assert.match(failure.message, new RegExp(`phase=${method.toLowerCase()}_${phase}(?:;|$)`, "u"));
    assert.match(failure.message, new RegExp(`category=${category}(?:;|$)`, "u"));
    assert.ok(failure.message.includes(`runId=${failure.registrationRunId}`), failure.message);
    assert.match(failure.message, /attempt=[12](?:;|$)/u);
    assert.ok(failure.message.includes(`httpStatus=${status}`), failure.message);
    assert.ok(failure.message.length <= 2048, "the complete diagnostic remains bounded");
    assert.doesNotMatch(failure.message, /[\r\n]/u);
  }

  for (const boundary of ["registration", "preflight_confirmation"]) {
    test(`registration confirmation reissues one pre-Response reset at ${boundary}`, async (t) => {
      await pendingRepository(t, async (root, originalEnv) => {
        await registrationHost(async (host) => {
          const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
          const plan = { root, full: false, scope: "focused", stages: [
            stage("focused", "throw new Error('confirmation test must not execute stages')"),
          ] };
          let runDir;
          if (boundary === "preflight_confirmation") runDir = await createRun(plan, env);
          const originalFetch = globalThis.fetch;
          const queries = [];
          const diagnostics = [];
          t.mock.method(console, "log", (...values) => diagnostics.push(values.join(" ")));
          t.mock.method(globalThis, "fetch", (url, options = {}) => {
            if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
            if ((options.method ?? "GET") !== "GET") return originalFetch(url, options);
            queries.push({ url: String(url), options });
            if (queries.length === 1) {
              return Promise.reject(new TypeError("injected pre-Response reset", { cause: { code: "ECONNRESET" } }));
            }
            return originalFetch(url, options);
          });
          if (boundary === "registration") runDir = await createRun(plan, env);
          else await validateRunRegistration(JSON.parse(readFileSync(join(runDir, "request.json"), "utf8")), env, runDir);
          assert.equal(queries.length, 2, "one reset permits exactly one confirmation reread");
          assert.equal(queries[0].url, queries[1].url);
          assert.equal(queries[0].options.signal, queries[1].options.signal, "the original abort deadline is shared");
          assert.deepEqual(queries[0].options.headers, queries[1].options.headers);
          assert.equal(queries[1].options.redirect, "error");
          assert.equal(host.requests.length, 1, "a query reset cannot replay the immutable POST");
          assert.equal(host.queries.length, boundary === "registration" ? 1 : 2);
          assert.ok(diagnostics.some((line) => line.includes(`operation=${boundary};`)
            && line.includes("queryAttempt=2;") && line.includes("transportResets=1;")),
          "successful confirmation retains bounded reset and attempt evidence");
          const saved = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          assert.ok(saved.stages.every(({ state }) => state === "unrun"));
        }, { autoAcknowledge: true });
      });
    });

    for (const fault of ["persistent reset", "other transport", "lookalike reset", "abort", "expired budget"]) {
      test(`registration confirmation stops on ${fault} at ${boundary}`, async (t) => {
        await pendingRepository(t, async (root, originalEnv) => {
          await registrationHost(async (host) => {
            const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
            const plan = { root, full: false, scope: "focused", stages: [
              stage("focused", "throw new Error('failed confirmation must not execute stages')"),
            ] };
            let runDir;
            if (boundary === "preflight_confirmation") runDir = await createRun(plan, env);
            const originalFetch = globalThis.fetch;
            const originalNow = Date.now;
            const budgetMs = boundary === "registration" ? sourceRegistrationBudgetMs : registrationBudgetMs;
            let expired = false;
            let queries = 0;
            if (fault === "expired budget") t.mock.method(Date, "now", () => originalNow() + (expired ? budgetMs + 1 : 0));
            t.mock.method(globalThis, "fetch", (url, options = {}) => {
              if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
              if ((options.method ?? "GET") !== "GET") return originalFetch(url, options);
              queries += 1;
              expired = fault === "expired budget";
              const error = new TypeError("injected confirmation fault", {
                cause: { code: fault === "other transport" ? "ETIMEDOUT"
                  : fault === "lookalike reset" ? "ECONNRESET!" : "ECONNRESET" },
              });
              if (fault === "abort") error.name = "AbortError";
              return Promise.reject(error);
            });
            let failure;
            try {
              if (boundary === "registration") await createRun({ ...plan,
                onRunCreated: (directory) => { runDir = directory; } }, env);
              else await validateRunRegistration(JSON.parse(readFileSync(join(runDir, "request.json"), "utf8")), env, runDir);
            } catch (error) { failure = error; }
            assert.ok(failure, "an unconfirmed run cannot be admitted");
            assert.equal(queries, fault === "persistent reset" ? 2 : 1);
            assert.equal(host.requests.length, 1, "GET failure cannot replay POST");
            assert.equal(host.queries.length, boundary === "registration" ? 0 : 1);
            if (fault === "persistent reset") {
              assert.match(failure.message, /queryAttempt=2; transportResets=2;/u);
            }
            if (fault === "expired budget") assert.match(failure.message,
              new RegExp(`budgetMs=${budgetMs};.*remainingMs=0;`, "u"));
            if (fault === "abort") assert.match(failure.message, /category=aborted;/u);
            const saved = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
            assert.ok(saved.stages.every(({ state }) => state === "unrun"));
            if (boundary === "registration") assertNoExecution(root, runDir);
          }, { autoAcknowledge: true });
        });
      });
    }
  }

  for (const phase of ["POST", "GET"]) {
    for (const fault of ["abort", "transport"]) {
      test(`registration diagnostics distinguish ${phase} ${fault} before execution`, async (t) => {
        await repository(t, async (root, originalEnv) => {
          await registrationHost(async (host) => {
            const originalFetch = globalThis.fetch;
            let faults = 0;
            t.mock.method(globalThis, "fetch", (url, options = {}) => {
              if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
              const method = options.method ?? "GET";
              if (method !== phase) return originalFetch(url, options);
              faults += 1;
              if (fault === "abort") {
                // A real fetch abort, without sleeping through the budget.
                return originalFetch(url, { ...options, signal: AbortSignal.abort() });
              }
              return Promise.reject(new TypeError("fixture transport failure", { cause: { code: "ECONNRESET" } }));
            });
            const failure = await registrationFailure(root, { ...originalEnv, TERMAL_BASE_URL: host.url });
            assert.match(failure.message, new RegExp(`${phase} send ${fault === "abort" ? "aborted" : "transport failure"}`, "u"));
            assertDiagnostic(failure, phase, "headers", fault === "abort" ? "aborted" : "transport_failure", "unavailable");
            assert.equal(faults, phase === "POST" || fault === "transport" ? 2 : 1,
              "POST keeps its bound; only pre-Response GET resets permit one reread");
            if (phase === "GET") assert.equal(host.requests.length, 1, "a query failure cannot retry POST");
            t.mock.restoreAll();
          }, { autoAcknowledge: true });
        });
      });
    }

    test(`registration diagnostics retain ${phase} HTTP status and bounded host reason`, async (t) => {
      await repository(t, async (root, env) => {
        await registrationHost(async (host) => {
          const failure = await registrationFailure(root, { ...env, TERMAL_BASE_URL: host.url });
          assert.match(failure.message, new RegExp(`${phase} HTTP 500`, "u"));
          assert.match(failure.message, /category=deadline; writerProgress=queued/u);
          assertDiagnostic(failure, phase, "body", "http_error", 500);
          assert.ok(failure.message.length < 1400, "error detail remains bounded");
          assert.doesNotMatch(failure.message, /[\r\n]/u);
          assert.equal(host.requests.length, 1, "HTTP refusal is definitive and cannot retry POST");
        }, { autoAcknowledge: true, ...(phase === "POST" ? { status: 500 } : { queryStatus: 500 }),
          errorReason: `phase=durability_wait; category=deadline; writerProgress=queued\n${"x".repeat(2048)}` });
      });
    });

    for (const fault of ["abort", "transport", "malformed", "oversized", "identity"]) {
      test(`registration diagnostics retain ${phase} body or identity failure without admission: ${fault}`, async (t) => {
        await repository(t, async (root, env) => {
          await registrationHost(async (host) => {
            const originalFetch = globalThis.fetch;
            let faults = 0;
            t.mock.method(globalThis, "fetch", async (url, options = {}) => {
              if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
              const response = await originalFetch(url, options);
              if ((options.method ?? "GET") !== phase) return response;
              faults += 1;
              if (fault === "identity") {
                const body = await response.json();
                if (phase === "POST") body.runId = "test-wrong-registration-identity";
                else body.run.runId = "test-wrong-registration-identity";
                return new Response(JSON.stringify(body), { status: response.status });
              }
              await response.body.cancel();
              if (fault === "malformed") return new Response("{", { status: response.status });
              if (fault === "oversized") return new Response("x".repeat(65_537), { status: response.status });
              // Headers came from the real private server; fail the native
              // body stream at the next boundary without waiting out 8 seconds.
              const body = new ReadableStream({ start(controller) {
                controller.error(fault === "abort" ? new DOMException("fixture body aborted", "AbortError")
                  : new TypeError("fixture body transport", { cause: { code: "ECONNRESET" } }));
              } });
              return new Response(body, { status: response.status });
            });
            const failure = await registrationFailure(root, { ...env, TERMAL_BASE_URL: host.url });
            const category = { abort: "aborted", transport: "transport_failure", malformed: "malformed_response",
              oversized: "oversized_response", identity: "identity_mismatch" }[fault];
            assertDiagnostic(failure, phase, fault === "identity" ? (phase === "POST" ? "validation" : "identity") : "body",
              category, phase === "POST" ? 201 : 200);
            const attempts = phase === "POST" && ["abort", "transport"].includes(fault) ? 2 : 1;
            assert.equal(faults, attempts, "only existing ambiguous POST loss may retry");
            assert.equal(host.requests.length, attempts, "a failed GET never repeats POST");
            assert.ok(host.requests.every((entry) => entry.rawBody === host.requests[0].rawBody), "retries retain exact request bytes");
            assert.equal(host.queries.length, phase === "POST" ? 0 : 1);
            t.mock.restoreAll();
          }, { autoAcknowledge: true });
        });
      });
    }

    for (const fault of ["abort", "transport", "malformed", "oversized", "cancel"]) {
      test(`registration diagnostics keep known ${phase} HTTP status when error body fails: ${fault}`, async (t) => {
        await repository(t, async (root, env) => {
          await registrationHost(async (host) => {
            const originalFetch = globalThis.fetch;
            t.mock.method(globalThis, "fetch", async (url, options = {}) => {
              if (String(url).endsWith("/source-owner")) return originalFetch(url, options);
              const response = await originalFetch(url, options);
              if ((options.method ?? "GET") !== phase) return response;
              await response.body.cancel();
              let body;
              if (fault === "abort" || fault === "transport") {
                body = new ReadableStream({ start(controller) {
                  controller.error(fault === "abort" ? new DOMException("fixture error body aborted", "AbortError")
                    : new TypeError("fixture error body transport", { cause: { code: "ECONNRESET" } }));
                } });
              } else if (fault === "cancel") {
                // Early bounded-read exit invokes cancel; its failure must not
                // replace the already received HTTP refusal.
                body = new ReadableStream({ start(controller) { controller.enqueue(new Uint8Array(65_537)); },
                  cancel() { throw new TypeError("fixture cancel failed"); } });
              } else body = fault === "malformed" ? "{" : "x".repeat(65_537);
              return new Response(body, { status: response.status });
            });
            const failure = await registrationFailure(root, { ...env, TERMAL_BASE_URL: host.url });
            assertDiagnostic(failure, phase, "body", "http_error", 500);
            assert.match(failure.message, new RegExp(`${phase} HTTP 500`, "u"));
            assert.match(failure.message, /host reason unavailable/u);
            assert.equal(host.requests.length, 1, "known HTTP refusal is never retried, even when reading or cancelling fails");
            assert.equal(host.queries.length, phase === "POST" ? 0 : 1);
            t.mock.restoreAll();
          }, { autoAcknowledge: true, ...(phase === "POST" ? { status: 500 } : { queryStatus: 500 }),
            errorReason: "fixture host refusal" });
        });
      });
    }
  }

  describe("registration-detached", { concurrency: 4 }, () => {
  for (const detached of [false, true]) {
    const fixture = detached ? isolatedDetachedRepository : repository;
    const mode = detached ? "detached" : "foreground";
    for (const field of ["runDir", "worktree"]) {
      for (const spelling of ["directory-alias", "short-name"]) {
      test(`host registration ${mode} accepts ${spelling} in query ${field}`, async (t) => {
        await fixture(t, async (root, originalEnv) => {
          const canonical = realpathSync.native(root);
          const alias = registrationRootSpelling(t, root, spelling);
          if (!alias) return;
          const executed = join(root, ".git", "registration-path-executed");
          await registrationHost(async (host) => {
            const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
            const runDir = await createRun({
              root: field === "worktree" ? alias : canonical,
              detached, full: detached, scope: detached ? undefined : "focused",
              stages: [stage("registration-path-witness", `require('node:fs').appendFileSync(${JSON.stringify(executed)}, 'once\\n')`)],
              ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
            }, env);
            assert.equal(host.requests.length, 1);
            assert.equal(host.queries.length, 1);
            assert.equal(existsSync(executed), false);
            if (detached) {
              assert.deepEqual(await workerExit(await startDetachedRun(runDir, env)), { code: 0, signal: null });
            } else {
              assert.equal((await executeRun(runDir, env)).state, "passed");
            }
            assert.equal(host.requests.length, 1, "fresh worker validation must not repeat the POST");
            assert.equal(host.queries.length, 2);
            assert.equal(readFileSync(executed, "utf8"), "once\n");
          }, { autoAcknowledge: true, queryTransform: (run) => ({
            ...run,
            [field]: field === "worktree" ? canonical
              : join(alias, relative(canonical, realpathSync.native(run.runDir))),
          }) });
        });
      });
      }

      for (const unavailable of [false, true]) {
        test(`host registration ${mode} refuses a ${unavailable ? "missing" : "different existing"} query ${field}`, async (t) => {
          await fixture(t, async (root, originalEnv) => {
            const different = join(root, "different registration directory");
            if (!unavailable) mkdirSync(different);
            await registrationHost(async (host) => {
              await refusedLaunch(root, { ...originalEnv, TERMAL_BASE_URL: host.url }, detached, workerExit);
              assert.equal(host.requests.length, 1);
              assert.equal(host.queries.length, 1);
            }, { autoAcknowledge: true, queryTransform: (run) => ({ ...run, [field]: different }) });
          });
        });
      }
    }

    for (const spelling of ["directory-alias", "short-name"]) {
    test(`host registration ${mode} accepts ${spelling} in the worker receipt`, async (t) => {
      await fixture(t, async (root, originalEnv) => {
        const canonical = realpathSync.native(root);
        const alias = registrationRootSpelling(t, root, spelling);
        if (!alias) return;
        const executed = join(root, ".git", "registration-receipt-executed");
        await registrationHost(async (host) => {
          const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
          const runDir = await createRun({ root, detached, full: detached, scope: detached ? undefined : "focused",
            stages: [stage("registration-path-witness", `require('node:fs').appendFileSync(${JSON.stringify(executed)}, 'once\\n')`)],
            ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
          }, env);
          const requestPath = join(runDir, "request.json");
          const request = JSON.parse(readFileSync(requestPath, "utf8"));
          const originalReceipt = request.registration;
          request.registration = { ...originalReceipt,
            runDirectory: join(alias, relative(canonical, realpathSync.native(runDir))),
          };
          assert.notEqual(request.registration.runDirectory, originalReceipt.runDirectory);
          assert.equal(realpathSync.native(request.registration.runDirectory), realpathSync.native(runDir));
          writeFileSync(requestPath, JSON.stringify(request));
          assert.equal(existsSync(executed), false);
          if (detached) {
            assert.deepEqual(await workerExit(await startDetachedRun(runDir, env)), { code: 0, signal: null });
          } else {
            assert.equal((await executeRun(runDir, env)).state, "passed");
          }
          assert.equal(host.requests.length, 1);
          assert.equal(host.queries.length, 2, "the alias must still cross fresh host validation");
          assert.equal(readFileSync(executed, "utf8"), "once\n");
        }, { autoAcknowledge: true });
      });
    });
    }

    for (const unavailable of [false, true]) {
      test(`host registration ${mode} refuses a ${unavailable ? "missing" : "different existing"} worker receipt path`, async (t) => {
        await fixture(t, async (root, originalEnv) => {
          await registrationHost(async (host) => {
            const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
            const executed = join(root, "stage-after-registration-error");
            const runDir = await createRun({ root, detached, full: detached, needsCargo: true,
              stages: [stage("registration-path-witness", `require('node:fs').writeFileSync(${JSON.stringify(executed)}, 'ran')`)],
              ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
            }, env);
            const different = join(root, "different receipt directory");
            if (!unavailable) mkdirSync(different);
            const requestPath = join(runDir, "request.json");
            const request = JSON.parse(readFileSync(requestPath, "utf8"));
            request.registration = { ...request.registration, runDirectory: different };
            writeFileSync(requestPath, JSON.stringify(request));
            if (detached) {
              await assert.rejects(startDetachedRun(runDir, env), /registration/iu);
            } else {
              const result = await executeRun(runDir, env);
              assert.equal(result.state, "failed");
              assert.match(result.error, /registration/iu);
            }
            assert.equal(host.requests.length, 1);
            assert.equal(host.queries.length, 1, "the bad receipt must be refused before a fresh query");
            assert.equal(existsSync(executed), false);
            assert.equal(existsSync(join(root, "target")), false);
            const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
            assert.deepEqual(result.preflight, []);
            assert.ok(result.stages.every(({ state }) => state === "unrun"));
          }, { autoAcknowledge: true });
        });
      });
    }
  }

  test("host registration refuses two matching unavailable path spellings at worker validation", async (t) => {
    await repository(t, async (root, originalEnv) => {
      let unavailable;
      await registrationHost(async (host) => {
        const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
        const runDir = await createRun({ root, needsCargo: true,
          stages: [stage("registration-path-witness")],
        }, env);
        const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
        unavailable = join(root, "missing registration directory");
        request.registration = { ...request.registration, runDirectory: unavailable };
        await assert.rejects(validateRunRegistration(request, env, unavailable), /registration/iu);
        assert.equal(host.requests.length, 1);
        assert.equal(existsSync(join(root, "target")), false);
        const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
        assert.deepEqual(result.preflight, []);
        assert.ok(result.stages.every(({ state }) => state === "unrun"));
      }, { autoAcknowledge: true,
        queryTransform: (run) => unavailable ? { ...run, runDir: unavailable } : run });
    });
  });

  for (const detached of [false, true]) {
    for (const spelling of ["original", "directory-alias", "short-name"]) {
    test(`host registration is acknowledged before the first ${detached ? "detached full" : "foreground focused"} stage${spelling === "original" ? "" : ` through ${spelling}`}`, async (t) => {
      const fixture = detached ? isolatedDetachedRepository : repository;
      await fixture(t, async (root, originalEnv) => {
        root = registrationRootSpelling(t, root, spelling);
        if (!root) return;
        await registrationHost(async (host) => {
          const env = { ...originalEnv, TERMAL_BASE_URL: host.url, TERMAL_SESSION_ID: "fixture-owner" };
          const acknowledged = join(root, ".git", "registration-acknowledged");
          const executed = join(root, ".git", "registered-stage-count");
          const execution = (async () => {
            // A full-mode fixture uses one harmless stage, not the maintained
            // five-stage gate. Its neutral name does not identify Node as the
            // Rust test shell; the full mode and worker handoff are real.
            const runDir = await createRun({
              root,
              full: detached,
              needsCargo: true,
              scope: detached ? undefined : "focused",
              detached,
              stages: [stage(detached ? "registration-witness" : "focused", [
                "const fs = require('node:fs');",
                `if (!fs.existsSync(${JSON.stringify(acknowledged)})) process.exit(17);`,
                `fs.appendFileSync(${JSON.stringify(executed)}, 'once\\n');`,
                "console.log('test result: ok. 1 passed; 0 failed; 0 ignored;');",
              ].join("\n"))],
              ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
            }, env);
            if (detached) {
              const worker = await startDetachedRun(runDir, env);
              assert.deepEqual(await workerExit(worker), { code: 0, signal: null });
            } else {
              assert.equal((await executeRun(runDir, env)).state, "passed");
            }
            const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
            assert.equal(result.state, "passed");
            assert.deepEqual(result.preflight.map(({ name, code }) => ({ name, code })), [
              ...(detached ? [{ name: "ui-dependencies", code: 0 }] : []),
              { name: "cargo", code: 0 },
            ]);
            return runDir;
          })();
          // Completion races receipt rather than a timer: on the unchanged
          // launcher the stage ends with no POST, producing a finite RED.
          const finished = execution.then(
            (runDir) => ({ kind: "finished", runDir }),
            (error) => ({ kind: "finished", error }),
          );
          try {
            const first = await Promise.race([
              host.received.then((request) => ({ kind: "registered", request })),
              finished,
            ]);
            assert.equal(first.kind, "registered", "launcher executed without registering with the host");
            assert.equal(first.request.error, undefined);
            assert.equal(first.request.method, "POST");
            assert.equal(first.request.path, "/api/sessions/fixture-owner/test-runs");
            assert.equal(existsSync(executed), false, "a stage cannot start while acknowledgement is held");
            const runId = first.request.body.runId;
            const runDir = join(root, ".git", "review-runs", runId);
            assertNoExecution(root, runDir);
            assert.equal(basename(runDir), runId);
            const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
            assert.equal(request.runId, runId);
            assert.equal(request.owner, "fixture-owner");
            assert.equal(request.detached, detached);
            writeFileSync(acknowledged, "acknowledged\n");
            host.acknowledge();
            const outcome = await finished;
            assert.equal(outcome.error, undefined, outcome.error?.stack);
            assert.equal(realpathSync.native(outcome.runDir), realpathSync.native(runDir));
            assert.equal(readFileSync(executed, "utf8"), "once\n");
            assert.equal(host.requests.length, 1, "worker handoff must not register a second run");
          } finally {
            host.acknowledge();
            await finished;
          }
        });
      });
    });
    }

    for (const refused of [
      { label: "refused acknowledgement", status: 409, registered: false },
      { label: "persistence failure", status: 503, registered: false },
      { label: "unconfirmed acknowledgement", status: 201, registered: false },
    ]) {
      test(`host registration failure aborts ${detached ? "detached" : "foreground"} execution: ${refused.label}`, async (t) => {
        const fixture = detached ? isolatedDetachedRepository : repository;
        await fixture(t, async (root, originalEnv) => {
          await registrationHost(async (host) => {
            host.acknowledge();
            const env = { ...originalEnv, TERMAL_BASE_URL: host.url, TERMAL_SESSION_ID: "fixture-owner" };
            const executed = join(root, ".git", "stage-after-refusal");
            let result;
            let launchError;
            try {
              const runDir = await createRun({
                root,
                detached,
                full: detached,
                scope: detached ? undefined : "focused",
                stages: [stage("focused", `require('node:fs').writeFileSync(${JSON.stringify(executed)}, 'ran')`)],
                ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
              }, env);
              if (detached) {
                const worker = await startDetachedRun(runDir, env);
                await workerExit(worker);
                result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
              } else {
                result = await executeRun(runDir, env);
              }
            } catch (error) {
              launchError = error;
            }
            assert.equal(existsSync(executed), false, "registration failure must not start a stage");
            assert.ok(launchError || (Number.isInteger(result?.exitCode) && result.exitCode !== 0), "registration failure must abort the launch");
            assert.match(String(launchError?.message ?? result?.error), /registration/iu);
            assert.equal(host.requests.length, 1);
          }, refused);
        });
      });
    }

    test(`host registration failure aborts ${detached ? "detached" : "foreground"} execution: malformed partial host environment`, async (t) => {
      const fixture = detached ? isolatedDetachedRepository : repository;
      await fixture(t, async (root, originalEnv) => {
        const env = { ...originalEnv, TERMAL_BASE_URL: "not-a-host-url", TERMAL_SESSION_ID: "fixture-owner" };
        const executed = join(root, ".git", "stage-after-malformed-host");
        let result;
        let launchError;
        try {
          const runDir = await createRun({
            root,
            detached,
            full: detached,
            scope: detached ? undefined : "focused",
            stages: [stage("focused", `require('node:fs').writeFileSync(${JSON.stringify(executed)}, 'ran')`)],
            ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
          }, env);
          if (detached) {
            const worker = await startDetachedRun(runDir, env);
            await workerExit(worker);
            result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
          } else {
            result = await executeRun(runDir, env);
          }
        } catch (error) {
          launchError = error;
        }
        assert.equal(existsSync(executed), false, "a malformed host cannot downgrade to standalone execution");
        assert.ok(launchError || (Number.isInteger(result?.exitCode) && result.exitCode !== 0), "partial host environment must abort the launch");
        assert.match(String(launchError?.message ?? result?.error), /registration/iu);
      });
    });
  }

  for (const detached of [false, true]) {
    const fixture = detached ? isolatedDetachedRepository : repository;
    const mode = detached ? "detached" : "foreground";
    for (const rejected of [
      { label: "missing versioned contract", acknowledgement: ({ runId }) => ({ runId, registered: true }) },
      { label: "wrong contract", acknowledgement: (ack) => ({ ...ack, contract: "unrelated" }) },
      { label: "wrong version", acknowledgement: (ack) => ({ ...ack, version: 2 }) },
      { label: "wrong run", acknowledgement: (ack) => ({ ...ack, runId: "test-unrelated" }) },
      { label: "unconfirmed query", queryStatus: 503 },
      { label: "wrong query owner", queryTransform: (run) => ({ ...run, ownerSessionId: "other-owner" }) },
      { label: "non-durable query", queryTransform: (run) => ({ ...run, trackingDurability: "unconfirmed" }) },
      { label: "malformed acknowledgement", rawAcknowledgement: "not JSON" },
      { label: "oversized acknowledgement", rawAcknowledgement: "x".repeat(65_537) },
    ]) {
      test(`host registration ${mode} refuses ${rejected.label} before probes or bootstrap`, async (t) => {
        await fixture(t, async (root, originalEnv) => {
          await registrationHost(async (host) => {
            const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
            await refusedLaunch(root, env, detached, workerExit);
            assert.equal(host.requests.length, 1, "definitive refusal must not repeat registration");
          }, { ...rejected, autoAcknowledge: true });
        });
      });
    }

    test(`host registration ${mode} retries a lost reply with one immutable run`, async (t) => {
      await fixture(t, async (root, originalEnv) => {
        await registrationHost(async (host) => {
          const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
          const executed = join(root, ".git", "lost-reply-stage");
          const runDir = await createRun({ root, detached, full: detached, scope: detached ? undefined : "focused",
            stages: [stage(detached ? "rust-tests" : "focused", `require('node:fs').appendFileSync(${JSON.stringify(executed)}, 'once\\n')`)],
            ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
          }, env);
          assert.equal(host.requests.length, 2);
          assert.equal(host.requests[0].rawBody, host.requests[1].rawBody);
          assert.equal(host.registrations.size, 1);
          assert.equal(existsSync(executed), false);
          if (detached) {
            const worker = await startDetachedRun(runDir, env);
            assert.deepEqual(await workerExit(worker), { code: 0, signal: null });
          } else {
            assert.equal((await executeRun(runDir, env)).state, "passed");
          }
          assert.equal(readFileSync(executed, "utf8"), "once\n");
          assert.equal(host.requests.length, 2, "worker revalidates without another POST");
        }, { autoAcknowledge: true, loseFirstReply: true });
      });
    });

    test(`host registration ${mode} rejects unavailable host without execution`, async (t) => {
      await fixture(t, async (root, originalEnv) => {
        await refusedLaunch(root, { ...originalEnv, TERMAL_BASE_URL: "http://127.0.0.1:0" }, detached, workerExit,
          /source owner metadata unavailable/iu);
      });
    });

    test(`host registration ${mode} refuses unresolved replies after the bounded retry`, async (t) => {
      await fixture(t, async (root, originalEnv) => {
        await registrationHost(async (host) => {
          await refusedLaunch(root, { ...originalEnv, TERMAL_BASE_URL: host.url }, detached, workerExit);
          assert.equal(host.requests.length, 2);
          assert.equal(host.requests[0].rawBody, host.requests[1].rawBody);
          assert.equal(host.registrations.size, 1);
          assert.equal(host.queries.length, 0);
        }, { autoAcknowledge: true, loseAllReplies: true });
      });
    });

    test(`host registration ${mode} rechecks host visibility before worker preflight`, async (t) => {
      await fixture(t, async (root, originalEnv) => {
        let visible = true;
        await registrationHost(async (host) => {
          const env = { ...originalEnv, TERMAL_BASE_URL: host.url };
          const runDir = await createRun({ root, detached, full: detached, needsCargo: true,
            stages: [stage(detached ? "rust-tests" : "focused")],
            ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
          }, env);
          visible = false;
          if (detached) {
            await assert.rejects(startDetachedRun(runDir, env), /registration/iu);
          } else {
            const result = await executeRun(runDir, env);
            assert.equal(result.state, "failed");
            assert.match(result.error, /registration/iu);
          }
          assert.equal(host.requests.length, 1);
          assert.equal(host.queries.length, 2);
          assert.equal(existsSync(join(root, "target")), false);
          assert.deepEqual(JSON.parse(readFileSync(join(runDir, "results.json"), "utf8")).preflight, []);
          assert.equal(readdirSync(runDir).some((name) => name.startsWith("preflight-")), false);
        }, { autoAcknowledge: true,
          queryTransform: (run) => visible ? run : { ...run, trackingDurability: "unconfirmed" } });
      });
    });

    for (const missing of ["TERMAL_BASE_URL", "TERMAL_SESSION_ID"]) {
      test(`host registration ${mode} rejects partial context missing ${missing}`, async (t) => {
        await fixture(t, async (root, originalEnv) => {
          const env = { ...originalEnv };
          delete env[missing]; // Only this isolated unit fixture's environment.
          await refusedLaunch(root, env, detached, workerExit);
        });
      });
    }

    test(`host registration ${mode} rejects a modified receipt before worker preflight`, async (t) => {
      await fixture(t, async (root, env) => {
        const runDir = await createRun({ root, detached, full: detached, needsCargo: true,
          stages: [stage(detached ? "rust-tests" : "focused")],
          ...(detached ? { notifyTo: "fixture-coordinator" } : {}),
        }, env);
        const requestPath = join(runDir, "request.json");
        const request = JSON.parse(readFileSync(requestPath, "utf8"));
        request.registration.version = 2;
        writeFileSync(requestPath, JSON.stringify(request));
        if (detached) {
          await assert.rejects(startDetachedRun(runDir, env), /registration/iu);
        } else {
          const result = await executeRun(runDir, env);
          assert.equal(result.state, "failed");
          assert.match(result.error, /registration/iu);
        }
        const result = JSON.parse(readFileSync(join(runDir, "results.json"), "utf8"));
        assert.deepEqual(result.preflight, []);
        assert.equal(existsSync(join(root, "target")), false);
        assert.equal(readdirSync(runDir).some((name) => name.startsWith("preflight-")), false);
      });
    });

    test(`host registration ${mode} permits explicit standalone with UNTRACKED provenance`, async (t) => {
      await fixture(t, async (root, hostedEnv) => {
        const env = { ...hostedEnv };
        // Standalone is a deliberate isolated test case, never a real-gate bypass.
        for (const name of ["TERMAL_BASE_URL", "TERMAL_SESSION_ID", "TERMAL_CLI"]) delete env[name];
        const runDir = await createRun({ root, detached, full: detached,
          stages: [stage(detached ? "rust-tests" : "focused")],
        }, env);
        const request = JSON.parse(readFileSync(join(runDir, "request.json"), "utf8"));
        assert.equal(request.registration.state, "untracked");
        assert.match(request.registration.reason, /standalone/iu);
        if (detached) {
          const worker = await startDetachedRun(runDir, env);
          assert.deepEqual(await workerExit(worker), { code: 0, signal: null });
        } else {
          assert.equal((await executeRun(runDir, env)).state, "passed");
        }
      });
    });
  }
  });
}
