import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { appendFileSync, copyFileSync, symlinkSync, readFileSync, realpathSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { captureCommitInputStatus, compareSourceIds, sourceIdsEqual, encodeRunRecord, encodeTerminalRunResult,
  RUN_RECORD_JSON_BYTES, runSourceCommand } from "./test-launcher-input.mjs";
import { sourceOwnerMetadata } from "./test-run-registration.mjs";
import { removeFixtureOnPass } from "./test-fixture-cleanup.mjs";

const root = realpathSync.native(process.cwd());
const commit = "a".repeat(40), tree = "b".repeat(40);
const change = (path = "local.txt") => ({ path, status: "??", origin: null,
  blob: "c".repeat(40), mode: "100644" });
const clean = () => ({ commit, tree, submodules: [], changes: [] });
const dirty = () => ({ ...clean(), changes: [change()], submodules: [
  { path: "child/nested", commit: "d".repeat(40), changes: [change("child.txt")] },
] });
const envelope = (sourceId) => ({ version: 1, status: sourceId.changes.length ? "not_clean" : "clean",
  root, source: `git-commit:${sourceId.commit}`, tree: sourceId.tree,
  entries: sourceId.changes.map(({ path, status }) => ({ path, status })), refusal: null, source_id: sourceId });
const reply = (value, status = 0) => ({ status, stdout: Buffer.from(JSON.stringify(value)), stderr: Buffer.alloc(0) });

const sourceSlowWarning = "warning: source observation is still running after 10 seconds; attempt=41/0; elapsed_ms=10000\n";
const gitSlowWarning = "warning: local Git query is still running after 10 seconds; attempt=41/7; elapsed_ms=11023\n";
const slowWarningStderrBound = 256 * 1024;
function warningStderrAtBound() {
  const lines = sourceSlowWarning.repeat(Math.floor(slowWarningStderrBound / Buffer.byteLength(sourceSlowWarning)));
  return lines.replace("attempt=41/", `attempt=${"0".repeat(slowWarningStderrBound - Buffer.byteLength(lines))}41/`);
}

test("source capture accepts only bounded Engram slow warnings and preserves their diagnostic", async (t) => {
  const diagnostics = [];
  t.mock.method(console, "error", (message) => diagnostics.push(String(message)));
  const atBound = warningStderrAtBound();
  assert.equal(Buffer.byteLength(atBound), slowWarningStderrBound);
  for (const source of [clean(), dirty()]) {
    for (const warning of [sourceSlowWarning, sourceSlowWarning + gitSlowWarning,
      gitSlowWarning.replace(/\n/gu, "\r\n"), sourceSlowWarning.repeat(878),
      sourceSlowWarning.replace("41/0; elapsed_ms=10000", "0/000; elapsed_ms=0"), atBound]) {
      diagnostics.length = 0;
      let calls = 0;
      const observed = await captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
        run: () => { calls += 1; return { ...reply(envelope(source)), stderr: Buffer.from(warning) }; },
      });
      assert.deepEqual(observed.sourceId, source);
      assert.equal(calls, 1, "a diagnostic cannot cause a repeated source measurement");
      assert.equal(diagnostics.join("\n").replace(/\r\n/gu, "\n").trimEnd(),
        warning.replace(/\r\n/gu, "\n").trimEnd());
    }
  }
});

test("source capture refuses mixed malformed non-UTF-8 and oversized warning stderr", async () => {
  const overBound = warningStderrAtBound().replace("attempt=", "attempt=0");
  assert.equal(Buffer.byteLength(overBound), slowWarningStderrBound + 1);
  const invalid = [
    "private diagnostic\n", sourceSlowWarning + "private diagnostic\n",
    "private diagnostic\n" + sourceSlowWarning, sourceSlowWarning + "\n",
    sourceSlowWarning.replace("warning:", "warning"),
    sourceSlowWarning.replace("source observation", "untrusted operation"),
    sourceSlowWarning.replace("10 seconds", "9 seconds"),
    sourceSlowWarning.replace("41/0", "41/-1"),
    sourceSlowWarning.replace("elapsed_ms=10000", "elapsed_ms=1e4"),
    sourceSlowWarning.trimEnd(), `\ufeff${sourceSlowWarning}`,
    sourceSlowWarning.replace("41/0", "41/٠"),
    sourceSlowWarning.replace("41/0", "41/0\0"),
    sourceSlowWarning.replace("\n", "\u001b[0m\n"),
    Buffer.from([0xff]), overBound,
  ];
  for (const stderr of invalid) {
    await assert.rejects(() => captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
      run: () => ({ ...reply(envelope(clean())), stderr: Buffer.from(stderr) }),
    }), (error) => error.code === "ENGRAM_SOURCE_UNAVAILABLE");
  }
});

test("an accepted warning cannot validate a malformed or inconsistent source envelope", async () => {
  for (const kind of ["json", "version", "identity", "root", "exit"]) {
    const value = envelope(clean());
    if (kind === "version") value.version = 2;
    if (kind === "identity") value.source_id.tree = commit;
    if (kind === "root") value.root = join(root, "missing-source-root");
    await assert.rejects(() => captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
      run: () => ({ ...reply(value, kind === "exit" ? 1 : 0), ...(kind === "json" ? { stdout: Buffer.from("not JSON") } : {}),
        stderr: Buffer.from(sourceSlowWarning) }),
    }), (error) => error.code === "ENGRAM_SOURCE_UNAVAILABLE");
  }
});

test("ordinary records admit exact UTF-8 byte fit and refuse one byte over, including the newline", () => {
  const value = { text: "é😀" };
  const overhead = Buffer.byteLength(`${JSON.stringify(value)}\n`);
  value.text += "x".repeat(RUN_RECORD_JSON_BYTES - overhead);
  const encoded = encodeRunRecord(value, "request.json");
  assert.equal(encoded.length, RUN_RECORD_JSON_BYTES);
  assert.equal(encoded.at(-1), 10);
  assert.deepEqual(JSON.parse(encoded), value);
  value.text += "x";
  assert.throws(() => encodeRunRecord(value, "request.json"),
    (error) => error.code === "RUN_RECORD_OUTPUT_LIMIT" && error.artifact === "request.json");
});

test("two complete observations fit at the byte edge without inheriting a one-copy allowance", () => {
  const source = { ...clean(), changes: [change("é😀")] };
  const request = { sourceId: source };
  const result = { sourceIdBefore: source, sourceIdAfter: source, padding: "" };
  source.changes[0].path += "x".repeat(Math.floor((RUN_RECORD_JSON_BYTES
    - Buffer.byteLength(`${JSON.stringify(result)}\n`)) / 2));
  const remaining = RUN_RECORD_JSON_BYTES - Buffer.byteLength(`${JSON.stringify(result)}\n`);
  result.padding = "x".repeat(remaining);
  assert.equal(encodeRunRecord(result, "results.json").length, RUN_RECORD_JSON_BYTES);
  assert.ok(encodeRunRecord(request, "request.json").length < RUN_RECORD_JSON_BYTES);
  result.padding += "x";
  assert.throws(() => encodeRunRecord(result, "results.json"), /output_limit/u);
});

test("post-boundary source overflow preserves original stage facts and a readable unavailable terminal", () => {
  for (const code of [0, 7]) {
    const before = clean();
    const after = { ...clean(), changes: [change("é".repeat(300_000))] };
    const stages = [{ name: "focused", state: code === 0 ? "passed" : "failed", code,
      tests: { passed: 5, failed: code === 0 ? 0 : 1 }, log: "original.log" }];
    const result = { state: code === 0 ? "passed" : "failed", exitCode: code,
      ended: "2026-11-07T00:00:00Z", stages, sourceIdBefore: before, sourceIdAfter: after,
      // Known metadata already consumes part of this record's existing cap.
      metadata: "x".repeat(500_000),
      input: { kind: "commit", commit, cleanBefore: true, eligible: true,
        outcome: "clean", after: { commit, clean: true, paths: [] } } };
    const originalStages = structuredClone(stages);
    const bytes = encodeTerminalRunResult(result);
    assert.ok(bytes.length <= RUN_RECORD_JSON_BYTES);
    const persisted = JSON.parse(bytes);
    assert.deepEqual(persisted.stages, originalStages);
    assert.equal(persisted.exitCode, code || 1);
    assert.equal(persisted.state, "failed");
    assert.deepEqual(persisted.sourceIdBefore, before);
    assert.equal(persisted.sourceIdAfter, null);
    assert.equal(persisted.sourceInputReason, "input-unverified");
    assert.match(persisted.sourceUnavailableReason, /results.json: output_limit/u);
    assert.equal(persisted.input.eligible, false);
    assert.equal(persisted.input.after, undefined);
    assert.equal(persisted.input.outcome, undefined);
  }
});

test("terminal overflow removes the entire opening observation only when it also cannot fit", () => {
  const source = { ...clean(), changes: [change("x".repeat(600_000))] };
  const result = { state: "passed", exitCode: 0, ended: "2026-11-07T00:00:00Z",
    sourceIdBefore: source, sourceIdAfter: source, metadata: "x".repeat(500_000),
    stages: [{ name: "focused", state: "passed", code: 0 }] };
  const persisted = JSON.parse(encodeTerminalRunResult(result));
  assert.equal(persisted.sourceIdBefore, null);
  assert.equal(persisted.sourceIdAfter, null);
  assert.equal(persisted.stages[0].code, 0);
  assert.equal(persisted.state, "failed");
});

test("complete clean and dirty owner values compare without a clean policy", async () => {
  for (const source of [clean(), dirty()]) {
    const reordered = { changes: structuredClone(source.changes), submodules: structuredClone(source.submodules),
      tree: source.tree, commit: source.commit };
    assert.equal(sourceIdsEqual(source, reordered), true);
    const captured = await captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
      run: (_binary, args) => {
        assert.deepEqual(args, ["source", "--root", root, "--json"]);
        return reply(envelope(source));
      },
    });
    assert.deepEqual(captured.sourceId, source);
  }
});

test("Git delta capture preserves the producer identity and compares its link pins", async () => {
  const [cleanEnvelope, dirtyEnvelope] = JSON.parse(readFileSync(
    new URL("../src/tests/fixtures/engram-source-r13.json", import.meta.url), "utf8",
  ));
  const base = cleanEnvelope.source_id;
  const dirty = dirtyEnvelope.source_id;
  for (const envelope of [cleanEnvelope, dirtyEnvelope]) {
    const captured = await captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath },
      { run: () => reply({ ...envelope, root }) });
    assert.deepEqual(captured.sourceId, envelope.source_id);
    assert.equal(sourceIdsEqual(captured.sourceId, envelope.source_id), true);
  }
  assert.equal(compareSourceIds(base, dirty), "mismatch");
  assert.equal(compareSourceIds(clean(), base), "incomparable");
  assert.equal(compareSourceIds(base, clean()), "incomparable");
  const offPin = structuredClone(dirty);
  offPin.git_delta.gitlinks[0].checkout_head = offPin.git_delta.gitlinks[0].head_pin;
  assert.equal(sourceIdsEqual(dirty, offPin), false);
  const partial = structuredClone(dirty);
  delete partial.git_delta.gitlinks[0].head_pin;
  assert.equal(sourceIdsEqual(partial, partial), false);
});

test("root, child, mode and newly untracked changes cannot borrow equal commits", () => {
  const before = dirty();
  const mutations = [
    (value) => { value.commit = tree; },
    (value) => { value.tree = commit; },
    (value) => { value.changes[0].blob = commit; },
    (value) => { value.changes[0].mode = "100755"; },
    (value) => { value.changes.push(change("new-untracked.txt")); },
    (value) => { value.submodules[0].commit = commit; },
    (value) => { value.submodules[0].changes[0].blob = tree; },
    (value) => { value.submodules[0].changes[0].mode = "120000"; },
  ];
  for (const mutate of mutations) {
    const after = structuredClone(before);
    mutate(after);
    assert.equal(sourceIdsEqual(before, after), false);
  }
});

test("missing, malformed and oversized values are never equality, including both null", () => {
  const missingNullable = dirty();
  delete missingNullable.changes[0].origin;
  const extra = { ...clean(), ignoredImage: "not an owner field" };
  const oversized = { ...clean(), changes: [change("x".repeat(1024 * 1024))] };
  for (const source of [null, undefined, {}, missingNullable, extra, oversized]) {
    assert.equal(sourceIdsEqual(source, source), false);
  }
  const duplicatePath = { ...clean(), changes: [change("same.txt"), {
    path: "same.txt", status: "D ", origin: null, blob: null, mode: null,
  }] };
  assert.equal(sourceIdsEqual(duplicatePath, structuredClone(duplicatePath)), true);
  const reversed = structuredClone(duplicatePath);
  reversed.changes.reverse();
  assert.equal(sourceIdsEqual(reversed, reversed), false, "producer order is validated, not repaired");
});

test("unsupported root and child status characters cannot supply an admitted identity", async () => {
  for (const child of [false, true]) {
    for (const status of ["! ", " !", "!!", "?!", "XX"]) {
      const source = dirty();
      (child ? source.submodules[0].changes[0] : source.changes[0]).status = status;
      assert.equal(sourceIdsEqual(source, source), false, `${child}/${status}`);
      await assert.rejects(() => captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath },
        { run: () => reply(envelope(source)) }), `${child}/${status}`);
    }
  }
});

test("an unavailable owner or a broken envelope never supplies a partial identity", async () => {
  for (const code of ["input_unavailable", "deadline", "output_limit"]) {
    const refused = { version: 1, status: "unavailable", root, source: null, tree: null,
      entries: [], source_id: null, refusal: { code, message: "fixture unavailable" } };
    await assert.rejects(() => captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath },
      { run: () => reply(refused, 1) }));
  }
  const incoherent = envelope(clean());
  incoherent.source_id.commit = tree;
  await assert.rejects(() => captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath },
    { run: () => reply(incoherent) }));
});

test("native metadata refusal never falls back to hostless binary selection", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  const calls = [];
  globalThis.fetch = async (url) => {
    calls.push(String(url));
    return new Response("not available", { status: 404 });
  };
  await assert.rejects(sourceOwnerMetadata({ TERMAL_BASE_URL: "http://127.0.0.1:12345",
    TERMAL_SESSION_ID: "session-fixture", TERMAL_CLI: process.execPath,
    ENGRAM_SOURCE_BINARY: process.execPath }));
  assert.deepEqual(calls, ["http://127.0.0.1:12345/api/sessions/session-fixture/source-owner"]);
});

test("native metadata transport failure is named and redacted without retry or fallback", async (t) => {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  let calls = 0;
  globalThis.fetch = async () => {
    calls += 1;
    throw new Error("private transport URL https://private.invalid/token-secret", {
      cause: Object.assign(new Error("private cause"), { code: "ECONNREFUSED" }),
    });
  };
  await assert.rejects(sourceOwnerMetadata({ TERMAL_BASE_URL: "http://127.0.0.1:12345",
    TERMAL_SESSION_ID: "session-fixture", ENGRAM_SOURCE_BINARY: "relative-unused-fallback" }), (error) => {
    assert.equal(error.message,
      "source owner metadata unavailable (transport_failure; ECONNREFUSED); no tests started");
    assert.doesNotMatch(error.message, /private|token-secret|https:/u);
    return true;
  });
  assert.equal(calls, 1, "failed metadata cannot retry or use a hostless executable");
});

test("replacing the configured producer preserves equal source observations", async (t) => {
  const parent = join(root, ".tmp");
  mkdirSync(parent, { recursive: true });
  const directory = mkdtempSync(join(parent, "replace-source-"));
  removeFixtureOnPass(t, directory);
  const binaryPath = join(directory, "engram.exe");
  copyFileSync(process.execPath, binaryPath);
  const pin = { binaryPath, sha256: "46f72cb606abc8aa03fca9fba3eb71f67c73a04aafafd7d38c2e872b8eb8c311", binaryVersion: "engram old", sourceVersion: 1 };
  const observe = () => captureCommitInputStatus(root, {}, { pin, run: (program) => {
    assert.equal(program, realpathSync.native(binaryPath));
    return reply(envelope(clean()));
  } });
  const before = await observe();
  appendFileSync(binaryPath, "updated producer");
  const after = await observe();
  assert.equal(compareSourceIds(before.sourceId, after.sourceId), "matched");
  const alias = join(directory, "alias");
  const original = join(directory, "original");
  mkdirSync(original);
  copyFileSync(binaryPath, join(original, "engram.exe"));
  symlinkSync(original, alias, process.platform === "win32" ? "junction" : "dir");
  let calls = 0;
  await assert.rejects(captureCommitInputStatus(root, {}, {
    pin: { ...pin, binaryPath: join(alias, "engram.exe") },
    run() { calls++; return reply(envelope(clean())); },
  }), /redirected/);
  assert.equal(calls, 0);
});

test("a slow source call warns once and still admits its completed identity", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const warnings = [];
  t.mock.method(console, "error", (message) => warnings.push(message));
  let complete;
  let calls = 0;
  const pending = captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
    run: (_binary, _args, options) => {
      calls += 1;
      assert.ok(options.timeout >= 60_000);
      return new Promise((resolve) => { complete = resolve; });
    },
  });
  t.mock.timers.tick(10_000);
  assert.equal(warnings.length, 1);
  assert.match(warnings[0], /source observation.*10000 ms/u);
  t.mock.timers.tick(10_000);
  assert.equal(warnings.length, 1);
  complete(reply(envelope(clean())));
  assert.deepEqual((await pending).sourceId, clean());
  assert.equal(calls, 1, "the warning must not resend a source operation");
});

test("source completion before the warning threshold clears its diagnostic timer", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const warnings = [];
  t.mock.method(console, "error", (message) => warnings.push(message));
  const result = await captureCommitInputStatus(root, { ENGRAM_SOURCE_BINARY: process.execPath }, {
    run: () => reply(envelope(clean())),
  });
  assert.deepEqual(result.sourceId, clean());
  t.mock.timers.tick(60_000);
  assert.equal(warnings.length, 0, "a completed source call must not warn later");
});

test("the native owner preserves exits and streams and propagates cancellation", async (t) => {
  const parent = join(root, ".tmp", "source-process-fixtures");
  mkdirSync(parent, { recursive: true });
  const directory = realpathSync.native(mkdtempSync(join(parent, "owner-")));
  removeFixtureOnPass(t, directory);
  writeFileSync(join(directory, "source"), `
    process.stdin.resume().on('end', () => {
      process.stdout.write(process.env.SOURCE_FIXTURE_OUTPUT);
      process.stderr.write(process.env.SOURCE_FIXTURE_STDERR || '');
      process.exit(Number(process.env.SOURCE_FIXTURE_EXIT || 0));
    });
  `);
  const env = { ...process.env, ENGRAM_SOURCE_BINARY: process.execPath,
    SOURCE_FIXTURE_OUTPUT: JSON.stringify({ ...envelope(clean()), root: directory }) };
  assert.deepEqual((await captureCommitInputStatus(directory, env)).sourceId, clean());
  const refusal = { version: 1, status: "unavailable", root: directory,
    source: null, tree: null, entries: [], source_id: null,
    refusal: { code: "deadline", message: "fixture deadline" } };
  await assert.rejects(() => captureCommitInputStatus(directory, {
    ...env, SOURCE_FIXTURE_EXIT: "1", SOURCE_FIXTURE_OUTPUT: JSON.stringify(refusal),
  }), (error) => error.refusal?.code === "deadline");
  await assert.rejects(() => captureCommitInputStatus(directory, {
    ...env, SOURCE_FIXTURE_STDERR: "fixture diagnostic",
  }), /process stderr/u);
  const controller = new AbortController();
  let childReady;
  let childClosed;
  const pending = runSourceCommand(process.execPath, ["-e",
    "process.stdout.write('ready'); process.stdin.resume(); require('node:net').createServer().listen(0, '127.0.0.1')",
  ], {
    cwd: directory, env, encoding: null, windowsHide: true, signal: controller.signal,
  }, (...args) => {
    const child = execFile(...args);
    childClosed = new Promise(resolve => child.once("close", resolve));
    childReady = Promise.race([
      once(child.stdout, "data"),
      childClosed.then(() => { throw new Error("fixture exited before readiness"); }),
    ]);
    return child;
  });
  await childReady;
  controller.abort();
  const cancelled = await pending;
  assert.equal(cancelled.status, null);
  assert.equal(cancelled.error?.code, "ABORT_ERR");
  await childClosed;
  await assert.rejects(captureCommitInputStatus(directory, env, {
    run: () => ({ status: null, signal: "SIGTERM" }),
  }), error => error.code === "ENGRAM_SOURCE_UNAVAILABLE" && error.message.includes("SIGTERM"));
});
