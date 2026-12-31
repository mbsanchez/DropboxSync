/**
 * Release helpers for the family update channel (DBSYNC-39), called by `.github/workflows/release.yml`.
 *
 *   node updater-release.mjs version <tag>
 *       Prints the app version for a release tag (`v0.1.0-beta.3` → `0.1.0-beta.3`), or fails.
 *   node updater-release.mjs manifest <version> <signature-file> <url> [notes]
 *       Prints the `latest.json` the updater plugin reads.
 *
 * The version matters more than it looks: the updater installs only a version strictly greater than
 * the running one, and `tauri.conf.json` pins `0.1.0`. Without the tag's version every build would be
 * `0.1.0` and no update would ever be offered.
 */
import { readFileSync } from "node:fs";
import { isEntryPoint } from "./entry-point.mjs";

/** SemVer 2.0.0 without build metadata (the updater ignores it, so a tag carrying it is a mistake). */
const SEMVER =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?$/;

/** The app version for a `v`-prefixed release tag. Throws on anything that is not `v` + SemVer. */
export function versionFromTag(tag) {
  const m = /^v(.+)$/.exec(tag ?? "");
  if (!m || !SEMVER.test(m[1])) {
    throw new Error(`release tag "${tag ?? ""}" is not v<semver>, e.g. v0.1.0-beta.3`);
  }
  return m[1];
}

/** The manifest for one macOS arm64 update. `signature` is the content of the `.sig` file. */
export function manifest({ version, signature, url, notes = "", pubDate = new Date() }) {
  if (!SEMVER.test(version ?? "")) throw new Error(`version "${version ?? ""}" is not semver`);
  if (!signature?.trim()) throw new Error("the signature is empty");
  if (!/^https:\/\//.test(url ?? "")) throw new Error(`url "${url ?? ""}" is not https`);
  return {
    version,
    notes,
    pub_date: pubDate.toISOString(),
    platforms: {
      "darwin-aarch64": { signature: signature.trim(), url },
    },
  };
}

function main(argv) {
  const [command, ...args] = argv;
  if (command === "version") {
    process.stdout.write(`${versionFromTag(args[0])}\n`);
  } else if (command === "manifest") {
    const [version, sigFile, url, notes] = args;
    const signature = readFileSync(sigFile, "utf8");
    process.stdout.write(`${JSON.stringify(manifest({ version, signature, url, notes }), null, 2)}\n`);
  } else {
    throw new Error("usage: updater-release.mjs version <tag> | manifest <version> <sig-file> <url> [notes]");
  }
}

if (isEntryPoint(import.meta.url)) {
  try {
    main(process.argv.slice(2));
  } catch (e) {
    console.error(`updater-release: ${e.message}`);
    process.exit(1);
  }
}
