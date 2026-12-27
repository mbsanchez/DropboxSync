/**
 * Runs `check-bundle-appexes.sh`, the gate on what a macOS bundle holds in Contents/PlugIns (DBSYNC-123),
 * against fake bundles. Skipped on Windows, which has no /bin/bash; the gate only ever runs on macOS.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const script = join(dirname(fileURLToPath(import.meta.url)), "check-bundle-appexes.sh");
const skip = process.platform === "win32" ? "needs /bin/bash" : false;
const FP = "DropboxSyncFileProvider.appex";

/** Builds a fake bundle with `setup(plugIns, root)` and runs the script on it. */
function check(setup) {
  const root = mkdtempSync(join(tmpdir(), "appexes-"));
  try {
    // A space in the name, so an unquoted expansion in the script shows up.
    const app = join(root, "Drop box.app");
    const plugIns = join(app, "Contents", "PlugIns");
    mkdirSync(join(app, "Contents"), { recursive: true });
    setup(plugIns, root);
    return spawnSync("/bin/bash", [script, app], { encoding: "utf8" });
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

const dirs = (plugIns, ...names) => {
  mkdirSync(plugIns, { recursive: true });
  for (const name of names) mkdirSync(join(plugIns, name));
};

test("a bundle holding only the File Provider appex passes", { skip }, () => {
  const r = check((p) => dirs(p, FP));
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.match(r.stdout, /^bundle-appexes: OK$/m);
});

const FAILURES = {
  "no PlugIns folder": () => {},
  "PlugIns is a file": (p) => writeFileSync(p, ""),
  "an empty PlugIns": (p) => dirs(p),
  "only some other appex": (p) => dirs(p, "Other.appex"),
  "a second appex": (p) => dirs(p, FP, "DropboxSyncFinderSync.appex"),
  "a hidden appex": (p) => dirs(p, FP, ".Hidden.appex"),
  "a .DS_Store file": (p) => {
    dirs(p, FP);
    writeFileSync(join(p, ".DS_Store"), "");
  },
  "an upper-case .APPEX": (p) => dirs(p, FP, "X.APPEX"),
  "the required name in another case": (p) => dirs(p, "dropboxsyncfileprovider.appex"),
  "a non-appex bundle": (p) => dirs(p, FP, "Helper.bundle"),
  "a stray file": (p) => {
    dirs(p, FP);
    writeFileSync(join(p, "notes.txt"), "");
  },
  "the appex is a file": (p) => {
    dirs(p);
    writeFileSync(join(p, FP), "");
  },
  "the appex is a symlink to a directory": (p, root) => {
    dirs(p);
    mkdirSync(join(root, FP));
    symlinkSync(join(root, FP), join(p, FP));
  },
  "a symlink beside the appex": (p, root) => {
    dirs(p, FP);
    symlinkSync(root, join(p, "link"));
  },
  "PlugIns is a symlink": (p, root) => {
    dirs(join(root, "elsewhere"), FP);
    symlinkSync(join(root, "elsewhere"), p);
  },
};

for (const [what, setup] of Object.entries(FAILURES)) {
  test(`the gate fails on ${what}`, { skip }, () => {
    const r = check(setup);
    assert.equal(r.status, 1, `${r.stdout}${r.stderr}`);
    assert.match(r.stdout, /^::error::/m);
    assert.doesNotMatch(r.stdout, /bundle-appexes: OK/);
  });
}

test("the gate refuses to run without a bundle path", { skip }, () => {
  const r = spawnSync("/bin/bash", [script], { encoding: "utf8" });
  assert.equal(r.status, 2);
  assert.match(r.stdout, /^::error::/m);
});
