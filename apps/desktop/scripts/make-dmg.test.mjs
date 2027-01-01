/**
 * Runs `make-dmg.sh`, the installer image built from the stapled app (DBSYNC-130), against a fake app.
 * macOS only: it needs hdiutil, and the image is only ever built on macOS.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const script = join(dirname(fileURLToPath(import.meta.url)), "make-dmg.sh");
const skip = process.platform === "darwin" ? false : "needs hdiutil (macOS)";

/** A temporary folder holding a fake app, removed after `fn` runs. A space in the names, so an unquoted
 * expansion in the script shows up. */
function withApp(fn) {
  const root = mkdtempSync(join(tmpdir(), "make dmg-"));
  try {
    const app = join(root, "Drop Sync.app");
    mkdirSync(join(app, "Contents", "MacOS"), { recursive: true });
    writeFileSync(join(app, "Contents", "MacOS", "bin"), "marker-130");
    return fn(app, root);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

const run = (...args) => spawnSync("/bin/bash", [script, ...args], { encoding: "utf8" });

test("the image holds the app and an /Applications link, and nothing else", { skip }, () => {
  withApp((app, root) => {
    const out = join(root, "out dir", "Drop Sync.dmg");
    mkdirSync(dirname(out));
    const r = run(app, out);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    const mount = join(root, "mnt");
    mkdirSync(mount);
    const a = spawnSync("hdiutil", ["attach", "-readonly", "-nobrowse", "-mountpoint", mount, out], { encoding: "utf8" });
    assert.equal(a.status, 0, a.stdout + a.stderr);
    try {
      assert.equal(readFileSync(join(mount, "Drop Sync.app", "Contents", "MacOS", "bin"), "utf8"), "marker-130");
      assert.ok(lstatSync(join(mount, "Applications")).isSymbolicLink());
      assert.equal(readlinkSync(join(mount, "Applications")), "/Applications");
      const visible = spawnSync("ls", [mount], { encoding: "utf8" }).stdout.split("\n").filter(Boolean).sort();
      assert.deepEqual(visible, ["Applications", "Drop Sync.app"]);
    } finally {
      spawnSync("hdiutil", ["detach", mount, "-force"]);
    }
  });
});

const REFUSALS = {
  "a missing app": (app, root) => [join(root, "Missing.app"), join(root, "x.dmg")],
  "a path that is not a .app": (app, root) => [join(root), join(root, "x.dmg")],
  "an app with no Contents": (app, root) => {
    const empty = join(root, "Empty.app");
    mkdirSync(empty);
    return [empty, join(root, "x.dmg")];
  },
  "an output that is not a .dmg": (app, root) => [app, join(root, "x.img")],
  "an output that already exists": (app, root) => {
    writeFileSync(join(root, "x.dmg"), "old");
    return [app, join(root, "x.dmg")];
  },
  "a missing argument": (app) => [app],
};

for (const [name, args] of Object.entries(REFUSALS)) {
  test(`refuses ${name}`, { skip }, () => {
    withApp((app, root) => {
      const argv = args(app, root);
      const r = run(...argv);
      assert.notEqual(r.status, 0, r.stdout + r.stderr);
      assert.match(r.stderr, /make-dmg|usage/);
      if (name === "an output that already exists") {
        assert.equal(readFileSync(argv[1], "utf8"), "old");
      } else if (argv[1]) {
        assert.equal(existsSync(argv[1]), false);
      }
    });
  });
}
