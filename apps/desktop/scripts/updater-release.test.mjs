/** `updater-release.mjs` (DBSYNC-39): the tag-to-version mapping and the manifest the updater reads. */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { manifest, versionFromTag } from "./updater-release.mjs";

const script = join(dirname(fileURLToPath(import.meta.url)), "updater-release.mjs");

test("a release tag gives its semver version", () => {
  assert.equal(versionFromTag("v0.1.0-beta.3"), "0.1.0-beta.3");
  assert.equal(versionFromTag("v1.2.3"), "1.2.3");
  assert.equal(versionFromTag("v0.1.0-rc1"), "0.1.0-rc1");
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
