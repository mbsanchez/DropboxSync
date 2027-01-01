/** `updater-release.mjs` (DBSYNC-39): the tag-to-version mapping and the manifest the updater reads. */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { compareVersions, manifest, signatureMatches, versionFromTag } from "./updater-release.mjs";

const script = join(dirname(fileURLToPath(import.meta.url)), "updater-release.mjs");

test("a release tag gives its semver version", () => {
  assert.equal(versionFromTag("v0.1.0-beta.3"), "0.1.0-beta.3");
  assert.equal(versionFromTag("v1.2.3"), "1.2.3");
  assert.equal(versionFromTag("v0.1.0-beta"), "0.1.0-beta");
  assert.equal(versionFromTag("v0.1.0-rc.10"), "0.1.0-rc.10");
});

test("an undotted pre-release number is refused, because beta10 would sort below beta9", () => {
  for (const tag of ["v0.1.0-beta2", "v0.1.0-rc1", "v0.1.0-beta.3-rc1"]) {
    assert.throws(() => versionFromTag(tag), /dotted pre-release number/, tag);
  }
});

test("anything that is not v<semver> is refused", () => {
  for (const tag of ["0.1.0", "v0.1", "v01.0.0", "v0.1.0-", "v0.1.0+build.1", "vx", "", undefined, "refs/tags/v0.1.0"]) {
    assert.throws(() => versionFromTag(tag), /not v<semver>/, String(tag));
  }
});

const sig = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQ==\n";
const url = "https://api.github.com/repos/owner/updates/releases/assets/1";

test("the manifest carries the arm64 entry the plugin looks up", () => {
  const m = manifest({ version: "0.1.0-beta.3", signature: sig, url, notes: "n", pubDate: new Date(0) });
  assert.deepEqual(m, {
    version: "0.1.0-beta.3",
    notes: "n",
    pub_date: "1970-01-01T00:00:00.000Z",
    platforms: { "darwin-aarch64": { signature: sig.trim(), url } },
  });
});

test("a manifest is never written with a bad version, an empty signature or a non-https url", () => {
  assert.throws(() => manifest({ version: "v0.1.0", signature: sig, url }), /not semver/);
  assert.throws(() => manifest({ version: "0.1.0", signature: " \n", url }), /signature is empty/);
  assert.throws(() => manifest({ version: "0.1.0", signature: sig, url: "http://x/a" }), /not https/);
});

test("the command line prints the version and fails on a bad tag", () => {
  assert.equal(execFileSync("node", [script, "version", "v0.1.0-beta.3"], { encoding: "utf8" }), "0.1.0-beta.3\n");
  assert.throws(() => execFileSync("node", [script, "version", "0.1.0"], { stdio: "pipe" }));
});

test("the command line prints a manifest from the .sig file", () => {
  const dir = mkdtempSync(join(tmpdir(), "updater-release-"));
  const sigFile = join(dir, "app.tar.gz.sig");
  writeFileSync(sigFile, sig);
  const out = JSON.parse(execFileSync("node", [script, "manifest", "0.1.0-beta.3", sigFile, url, "notes"], { encoding: "utf8" }));
  assert.equal(out.version, "0.1.0-beta.3");
  assert.equal(out.platforms["darwin-aarch64"].signature, sig.trim());
  assert.equal(out.platforms["darwin-aarch64"].url, url);
});

// Throwaway `tauri signer generate` keys and a `tauri signer sign` signature of DATA; the private
// halves were never kept.
const PUB = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDVGQjAzRTRGRENCQzU3ClJXUlh2TnhQUHJCZkFNVCs0TS9MK1VmZkk2OEoxUkVNMFhpQjRENUoybndRMnhlMGxWTm5HYTFWCg==";
const OTHER = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEFFNDQwN0YxNEZCNDcwNjUKUldSbGNMUlA4UWRFcm5SbmJ6SU5tRGd6dWtNQmJ3bmNlYUlQT2QzYU9XRnZtTW5CdjBzSGh3N3YK";
const SIG = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVSWHZOeFBQckJmQUl6WVBCRHJFaGliWXdqSlRjcks3NWpjYnV6RGZ4L2xUcjBteTE0V3FyQ3lNSjloWExCOHJIY0M5QndmdHMzRXd4ZnFFdm5HSHp2NEtoUG0xeVNHalFrPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk4NzEzMzAyCWZpbGU6ZGF0YS50eHQKREdWN3dTLytiWU9hczRxREY1UmNNY0o5TXhYR2dKMnc0cFJCK3pSTEJtOFNUM2lST3Z3ZDVHNS9CN1VhZms2RG1hV2NXcEZDOGhCZDUvQnlpNlJZQXc9PQo=";
const DATA = Buffer.from("hello DBSYNC-39\n");

test("a signature by the matching key verifies", () => {
  assert.equal(signatureMatches(PUB, DATA, SIG), true);
});

test("another key, other data or a tampered signature does not", () => {
  assert.equal(signatureMatches(OTHER, DATA, SIG), false);
  assert.equal(signatureMatches(PUB, Buffer.from("hello DBSYNC-40\n"), SIG), false);
  const lines = Buffer.from(SIG, "base64").toString("utf8").split("\n");
  lines[2] = lines[2].replace("data.txt", "evil.txt");
  assert.equal(signatureMatches(PUB, DATA, Buffer.from(lines.join("\n")).toString("base64")), false);
});

test("a value that is not a minisign key or signature is an error, not a pass", () => {
  assert.throws(() => signatureMatches("bm90IGEga2V5", DATA, SIG), /not a minisign file/);
  assert.throws(() => signatureMatches(PUB, DATA, "bm90IGEgc2ln"), /not a minisign file/);
});

test("the verify command fails on a wrong key", () => {
  const dir = mkdtempSync(join(tmpdir(), "updater-verify-"));
  writeFileSync(join(dir, "data.txt"), DATA);
  writeFileSync(join(dir, "data.txt.sig"), SIG);
  const run = (key) => execFileSync("node", [script, "verify", key, join(dir, "data.txt"), join(dir, "data.txt.sig")], { encoding: "utf8", stdio: "pipe" });
  assert.equal(run(PUB), "signature: OK\n");
  assert.throws(() => run(OTHER));
});

test("versions sort by SemVer precedence, as the updater compares them", () => {
  // Each one is lower than the next (the SemVer 2.0.0 spec example, plus the cases this repo uses).
  const ordered = [
    "0.1.0-alpha", "0.1.0-alpha.1", "0.1.0-alpha.beta", "0.1.0-beta", "0.1.0-beta.2",
    "0.1.0-beta.9", "0.1.0-beta.10", "0.1.0-beta.11", "0.1.0-rc.1", "0.1.0", "0.1.1", "0.2.0", "1.0.0",
  ];
  for (let i = 0; i < ordered.length; i++) {
    assert.equal(compareVersions(ordered[i], ordered[i]), 0, ordered[i]);
    for (let j = i + 1; j < ordered.length; j++) {
      assert.equal(compareVersions(ordered[i], ordered[j]), -1, `${ordered[i]} < ${ordered[j]}`);
      assert.equal(compareVersions(ordered[j], ordered[i]), 1, `${ordered[j]} > ${ordered[i]}`);
    }
  }
  assert.throws(() => compareVersions("0.1.0", "beta"), /not semver/);
});

test("not-older refuses to move latest.json backwards and lets a re-run through", () => {
  const run = (...args) => execFileSync("node", [script, "not-older", ...args], { stdio: "pipe" }).toString();
  assert.match(run("0.1.0-beta.4", "0.1.0-beta.3"), />=/);
  assert.match(run("0.1.0-beta.3", "0.1.0-beta.3"), />=/);
  assert.throws(() => run("0.1.0-beta.3", "0.1.0-beta.4"), /older than/);
});
