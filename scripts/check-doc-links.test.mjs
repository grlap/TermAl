// Exercises the Markdown link check on fixture repositories it writes and
// tracks itself; it never reads the repository's own docs or agent instruction
// files.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkDocLinks,
  githubSlug,
  markdownAnchors,
  renderedHeadingText,
  runCheckDocLinks,
} from "./check-doc-links.mjs";
import { isolatedGitEnvironment } from "./git-environment.mjs";
import { testTempDirectory } from "./test-temp-root.mjs";

const scriptFile = fileURLToPath(new URL("./check-doc-links.mjs", import.meta.url));
const gitEnvironmentFile = fileURLToPath(new URL("./git-environment.mjs", import.meta.url));

function scratch(t) {
  const root = mkdtempSync(join(testTempDirectory(), "doc-links-fixture-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function write(root, files) {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

// Runs Git on the fixture only: the caller's Git variables and configuration
// could otherwise point it at the repository the tests run from.
function git(root, ...args) {
  return gitWithInput(root, undefined, ...args);
}

function gitWithInput(root, input, ...args) {
  const child = spawnSync("git", ["-C", root, ...args], { encoding: "utf8", env: isolatedGitEnvironment(), input, windowsHide: true });
  assert.equal(child.status, 0, `git ${args.join(" ")}: ${child.stderr}`);
  return child.stdout;
}

// Makes `root` a repository of its own whose index holds every file written so
// far. The check reads the index, so no commit is needed.
function track(root) {
  git(root, "init", "--quiet");
  git(root, "add", "--all");
  return root;
}

function fixture(t, files) {
  return track(write(scratch(t), files));
}

function reasons(result) {
  return result.problems.map((problem) => `${problem.file}:${problem.line} ${problem.target} ${problem.reason}`);
}

test("links that reach existing files and headings resolve, including underscore and punctuation slugs", (t) => {
  const root = fixture(t, {
    "docs/a.md": [
      "# A",
      "See [b](b.md), [section](b.md#canonical-native-source_id-and-credit),",
      "[code heading](b.md#the-run-function-runs), [here](#local-part) and [src](../src/main.rs).",
      "## Local part",
    ].join("\n"),
    "docs/b.md": "# B\n\n### Canonical native source_id and credit\n\n## The `run()` function: runs!\n",
    "src/main.rs": "fn main() {}\n",
  });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 2);
  assert.equal(result.links, 5);
});

test("a link to a missing file or a missing anchor is reported with its file and line", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n\n[gone](missing.md)\n[wrong](b.md#canonical-native-source-id-and-credit)\n",
    "docs/b.md": "### Canonical native source_id and credit\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), [
    "docs/a.md:3 missing.md missing file",
    "docs/a.md:4 b.md#canonical-native-source-id-and-credit missing anchor #canonical-native-source-id-and-credit in docs/b.md",
  ]);
});

test("repeated headings take the next free suffix, as github-slugger assigns them", () => {
  assert.deepEqual([...markdownAnchors("# Foo\n\n# Foo\n\n# Foo-1\n\n# Foo\n")], ["foo", "foo-1", "foo-1-1", "foo-2"]);
});

test("code inside a heading keeps its text when the slug is made", () => {
  assert.equal(githubSlug(renderedHeadingText("`_private_` helpers")), "_private_-helpers");
  assert.equal(githubSlug(renderedHeadingText("The `Vec<T>` type")), "the-vect-type");
  assert.equal(githubSlug(renderedHeadingText("`__init__` and *emphasis*")), "__init__-and-emphasis");
  assert.equal(githubSlug(renderedHeadingText("Canonical `source_id` and EO credit")), "canonical-source_id-and-eo-credit");
  assert.equal(githubSlug(renderedHeadingText("Ordinary committed-input runs (`--input commit`)")), "ordinary-committed-input-runs---input-commit");
  assert.equal(githubSlug(renderedHeadingText("See [the guide](x.md) *now*")), "see-the-guide-now");
});

test("link destinations keep balanced parentheses and escapes", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n\n[guide](guide(v2).md) [gone](other(v2).md) [esc](guide\\(v2\\).md)\n",
    "docs/guide(v2).md": "# Guide\n",
    "docs/other(v2": "not the target\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:3 other(v2).md missing file"]);
});

test("links inside fenced code, comments and code spans, even spans that wrap lines, are not checked", (t) => {
  const root = fixture(t, {
    "docs/a.md": [
      "# A",
      "```md",
      "[fenced](nowhere.md)",
      "```",
      "Inline `[code](nowhere.md)` and a span `that wraps",
      "[example](missing.md) across lines` and <!-- [comment](nowhere.md) -->.",
      "External [web](https://example.com/x.md) and [mail](mailto:a@b.c).",
    ].join("\n"),
  });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.links, 0);
});

test("a link whose label wraps across a line break is still checked, at the line where it starts", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n\nSee [the wrapped\nlabel](gone.md) here.\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:3 gone.md missing file"]);
});

test("a target must match the file's case exactly, and a backslash in a path is reported", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n\n[case](B.md) [ok](b.md) [slash](sub\\b.md)\n",
    "docs/b.md": "# B\n",
    "docs/sub/b.md": "# B\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), [
    "docs/a.md:3 B.md missing file",
    "docs/a.md:3 sub\\b.md backslash in path (GitHub reads it literally; use /)",
  ]);
});

test("HTML id anchors, setext headings and reference definitions are understood, and footnotes are not links", (t) => {
  const root = fixture(t, {
    "docs/a.md": [
      'Intro <a id="custom-spot"></a>',
      "",
      "Setext title",
      "============",
      "",
      "[spot](#custom-spot) [title][ref] and a footnote[^n].",
      "",
      "[ref]: #setext-title",
      "[bad]: <b.md#nope>",
      "[^n]: not a link target",
    ].join("\n"),
    "docs/b.md": "# B\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:9 b.md#nope missing anchor #nope in docs/b.md"]);
});

test("a link in a heading becomes its label even when its target has parentheses", (t) => {
  assert.equal(githubSlug(renderedHeadingText("See [guide](guide(v2).md)")), "see-guide");
  const root = fixture(t, {
    "docs/a.md": "# See [guide](guide(v2).md)\n\n[ok](#see-guide) [bad](#see-guidemd)\n",
    "docs/guide(v2).md": "# Guide\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:3 #see-guidemd missing anchor #see-guidemd in docs/a.md"]);
});

test("a title with escaped quotes does not hide its link", (t) => {
  const root = fixture(t, {
    "docs/a.md": '# A\n\n[gone](missing.md "a \\"quoted\\" title") [ok](#a \'it\\\'s\')\n',
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:3 missing.md missing file"]);
});

test("a byte order mark does not hide a file's first heading or its links", (t) => {
  const root = fixture(t, {
    "docs/a.md": "﻿# First heading\n[self](#first-heading)\n",
    "docs/b.md": "﻿[gone](missing.md)\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/b.md:1 missing.md missing file"]);
});

test("root-relative, angle-bracket, directory and percent-encoded targets resolve; escaping the repository does not", (t) => {
  const root = fixture(t, {
    "docs/a.md": [
      "# A",
      "[root](/src/main.rs) [angle](<b c.md#b>) [dir](sub) [dir-anchor](sub#x) [encoded](b%20c.md)",
      "[up](../../outside.md) [dotted](../..cache/x.md)",
    ].join("\n"),
    "docs/b c.md": "# B\n",
    "docs/sub/x.md": "# X\n",
    "src/main.rs": "fn main() {}\n",
    "..cache/x.md": "# X\n",
  });
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/a.md:3 ../../outside.md outside the repository"]);
});

test("a root link that leaves the repository and comes back is judged where it lands", (t) => {
  const root = fixture(t, { "docs/a.md": "# A\n", "docs/b.md": "# B\n" });
  const name = basename(root);
  write(root, { "docs/b.md": `# B\n[back](/../${name}/docs/a.md#a) [gone](/../${name}/docs/c.md)\n` });
  assert.deepEqual(reasons(checkDocLinks(root)), [`docs/b.md:2 /../${name}/docs/c.md missing file`]);
});

test("tracked Markdown outside docs is checked like the docs are", (t) => {
  const root = fixture(t, {
    "GUIDE.md": "# Guide\n\n[skill](tools/skills/build/SKILL.md#steps) [doc](docs/a.md) [gone](docs/missing.md)\n",
    "tools/skills/build/SKILL.md": [
      "# Build",
      "## Steps",
      "[up](../../../GUIDE.md#guide) [sibling](notes.MD) [wrong](../../../GUIDE.md#nope) [lost](absent.md)",
    ].join("\n"),
    "tools/skills/build/notes.MD": "# Notes\n[self](#notes)\n",
    "docs/a.md": "# A\n[out](../GUIDE.md)\n",
  });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), [
    "GUIDE.md:3 docs/missing.md missing file",
    "tools/skills/build/SKILL.md:3 ../../../GUIDE.md#nope missing anchor #nope in GUIDE.md",
    "tools/skills/build/SKILL.md:3 absent.md missing file",
  ]);
  assert.equal(result.files, 4);
  assert.equal(result.links, 9);
});

test("Markdown that Git does not track is never a source", (t) => {
  const root = fixture(t, {
    ".gitignore": "scratch/\n",
    "docs/a.md": "# A\n[self](#a)\n",
  });
  write(root, {
    "docs/draft.md": "# Draft\n[gone](missing.md)\n",
    "scratch/notes.md": "[gone](missing.md)\n",
    "NEW.md": "[gone](missing.md)\n",
  });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 1);
  git(root, "add", "docs/draft.md");
  assert.deepEqual(reasons(checkDocLinks(root)), ["docs/draft.md:2 missing.md missing file"]);
});

test("a tracked symbolic link is never a source, whatever the work tree holds at its path", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n[self](#a)\n",
    "pointer": "docs/draft.md",
  });
  // The index entry of a symbolic link is a blob holding its target path; the
  // tracked `pointer` file already is that blob.
  const blob = git(root, "ls-files", "--stage", "--", "pointer").split(/\s+/)[1];
  git(root, "update-index", "--add", "--cacheinfo", `120000,${blob},guide.md`);
  // Git writes such an entry out as a plain file where links are unavailable.
  write(root, { "guide.md": "[gone](missing.md)\n", "docs/draft.md": "[gone](missing.md)\n" });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 1);
});

test("a tracked name that the work tree reaches through a link is not a source", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n[self](#a)\n",
    "notes/b.md": "# B\n[self](#b)\n",
  });
  const elsewhere = write(scratch(t), { "b.md": "[gone](missing.md)\n" });
  rmSync(join(root, "notes"), { recursive: true });
  symlinkSync(elsewhere, join(root, "notes"), "junction");
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 1);
});

test("tracked Markdown missing from the work tree is skipped and a name outside ASCII is read as written", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n[next](zażółć.md#jaźń)\n",
    "docs/zażółć.md": "# Jaźń\n[gone](missing.md)\n",
    "docs/removed.md": "[gone](missing.md)\n",
  });
  rmSync(join(root, "docs", "removed.md"));
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), ["docs/zażółć.md:2 missing.md missing file"]);
  assert.equal(result.files, 2);
});

test("a tracked name whose directory became a plain file is skipped", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n[self](#a)\n",
    "notes/b.md": "[gone](missing.md)\n",
  });
  rmSync(join(root, "notes"), { recursive: true });
  write(root, { notes: "[gone](missing.md)\n" });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 1);
});

test("a tracked file is a source under Git's spelling where the file system folds case", (t) => {
  const root = fixture(t, {
    "docs/a.md": "# A\n[self](#a)\n",
    "notes/guide.md": [
      "# Guide",
      "[self](#guide)",
      "[beside](sibling.md#sibling)",
      "[up and down](../docs/a.md#a)",
      "[gone](missing.md)",
      "[other case](Sibling.md)",
      "",
    ].join("\n"),
    "notes/sibling.md": "# Sibling\n",
  });
  if (!existsSync(join(root, "NOTES", "GUIDE.md"))) {
    t.skip("this file system keeps names that differ only in case apart");
    return;
  }
  // The same index entries under another spelling of their directory.
  for (const [tracked, respelled] of [["notes/guide.md", "Notes/Guide.md"], ["notes/sibling.md", "Notes/sibling.md"]]) {
    const blob = git(root, "ls-files", "--stage", "--", tracked).split(/\s+/)[1];
    git(root, "update-index", "--force-remove", "--", tracked);
    git(root, "update-index", "--add", "--cacheinfo", `100644,${blob},${respelled}`);
  }
  const result = checkDocLinks(root);
  // Links that write no directory resolve beside the source; a name the link
  // itself writes in another case is still reported.
  assert.deepEqual(reasons(result), [
    "Notes/Guide.md:5 missing.md missing file",
    "Notes/Guide.md:6 Sibling.md missing file",
  ]);
  assert.equal(result.files, 3);
});

test("a tracked Markdown name that is not valid UTF-8 stops the check", (t) => {
  const root = fixture(t, { "docs/a.md": "# A\n[self](#a)\n" });
  const blob = git(root, "ls-files", "--stage", "--", "docs/a.md").split(/\s+/)[1];
  // The index takes any bytes as a name; a command line would not carry these.
  const entry = Buffer.concat([Buffer.from(`100644 ${blob}\tdocs/b`), Buffer.from([0xff]), Buffer.from(".md\n")]);
  gitWithInput(root, entry, "update-index", "--index-info");
  assert.throws(() => checkDocLinks(root), /not valid UTF-8/);
  const output = [];
  assert.equal(runCheckDocLinks(root, [], (line) => output.push(line)), 2);
  assert.equal(output.length, 1);
});

test("a tracked name that begins with a byte order mark is read under that name only", (t) => {
  const root = fixture(t, { "docs/a.md": "# A\n[self](#a)\n" });
  const blob = git(root, "ls-files", "--stage", "--", "docs/a.md").split(/\s+/)[1];
  gitWithInput(root, Buffer.from(`100644 ${blob}\t\uFEFFguide.md\n`), "update-index", "--index-info");
  // The name without the mark is not tracked.
  write(root, { "guide.md": "[gone](missing.md)\n", "\uFEFFguide.md": "# A\n[self](#a)\n" });
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), []);
  assert.equal(result.files, 2);
});

test("a repository whose directory name ends in a line end is checked", (t) => {
  if (process.platform === "win32") {
    t.skip("Windows does not allow such a directory name");
    return;
  }
  const root = join(scratch(t), "repository\r");
  track(write(root, { "docs/a.md": "# A\n[gone](missing.md)\n" }));
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), ["docs/a.md:2 missing.md missing file"]);
  assert.equal(result.files, 1);
});

test("Git variables and configuration overrides of the caller do not change the source set", (t) => {
  const root = fixture(t, { "docs/a.md": "# A\n[gone](missing.md)\n" });
  const other = fixture(t, { "docs/a.md": "# A\n", "docs/b.md": "# B\n" });
  const overrides = {
    GIT_DIR: join(other, ".git"),
    GIT_WORK_TREE: other,
    GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: "core.bare",
    GIT_CONFIG_VALUE_0: "true",
  };
  const saved = Object.fromEntries(Object.keys(overrides).map((name) => [name, process.env[name]]));
  t.after(() => {
    for (const [name, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  });
  Object.assign(process.env, overrides);
  const result = checkDocLinks(root);
  assert.deepEqual(reasons(result), ["docs/a.md:2 missing.md missing file"]);
  assert.equal(result.files, 1);
});

test("a directory that is not the top of a Git work tree is refused", (t) => {
  const outside = write(scratch(t), { "docs/a.md": "# A\n[gone](missing.md)\n" });
  const output = [];
  assert.equal(runCheckDocLinks(outside, [], (line) => output.push(line)), 2);
  assert.equal(output.length, 1);
  assert.match(output[0], /^check-doc-links: /);
  const repository = fixture(t, { "docs/a.md": "# A\n", "sub/b.md": "# B\n[gone](missing.md)\n" });
  assert.throws(() => checkDocLinks(join(repository, "sub")), /not the top of a Git work tree/);
});

test("the command exits 0 when every link resolves, 1 when one does not, and 2 when given arguments", (t) => {
  const clean = fixture(t, { "docs/a.md": "# A\n[self](#a)\n" });
  const broken = fixture(t, { "docs/a.md": "# A\n[gone](missing.md)\n" });
  const output = [];
  assert.equal(runCheckDocLinks(clean, [], (line) => output.push(line)), 0);
  assert.equal(output.at(-1), "check-doc-links: 1 files, 1 relative links, 0 unresolved");
  output.length = 0;
  assert.equal(runCheckDocLinks(broken, [], (line) => output.push(line)), 1);
  assert.deepEqual(output, ["docs/a.md:2: missing.md: missing file", "check-doc-links: 1 files, 1 relative links, 1 unresolved"]);
  assert.equal(runCheckDocLinks(clean, ["--fix"], () => {}), 2);
});

test("the script checks its own repository when started directly or through a linked directory", (t) => {
  // Node resolves a module's own URL through links while argv keeps the
  // caller's spelling; a Windows junction is the same kind of alias.
  const base = scratch(t);
  const real = write(join(base, "real"), { "docs/a.md": "# A\n[gone](missing.md)\n" });
  mkdirSync(join(real, "scripts"), { recursive: true });
  copyFileSync(scriptFile, join(real, "scripts", "check-doc-links.mjs"));
  copyFileSync(gitEnvironmentFile, join(real, "scripts", "git-environment.mjs"));
  track(real);
  const linked = join(base, "linked");
  symlinkSync(real, linked, "junction");
  for (const start of [real, linked]) {
    const child = spawnSync(process.execPath, [join(start, "scripts", "check-doc-links.mjs")], { encoding: "utf8" });
    assert.equal(child.status, 1, `${start}: ${child.stderr}`);
    assert.equal(child.stdout, "docs/a.md:2: missing.md: missing file\ncheck-doc-links: 1 files, 1 relative links, 1 unresolved\n");
  }
});
