/**
 * Release helpers for the family update channel (DBSYNC-39), called by `.github/workflows/release.yml`.
 *
 *   node updater-release.mjs version <tag>
 *       Prints the app version for a release tag (`v0.1.0-beta.3` → `0.1.0-beta.3`), or fails.
 *   node updater-release.mjs manifest <version> <signature-file> <url> [notes]
 *       Prints the `latest.json` the updater plugin reads.
 *   node updater-release.mjs verify <pubkey> <file> <signature-file>
 *       Fails unless `<signature-file>` (from `tauri signer sign`) is a valid signature of `<file>`
 *       by the key whose public half is `<pubkey>` (the `UPDATER_PUBKEY` value). Run before
 *       publishing: an update the installed copies cannot verify strands every one of them.
 *   node updater-release.mjs not-older <version> <current>
 *       Fails when `<version>` sorts below `<current>` (the version `latest.json` offers now). Equal
 *       passes: that is a re-run of the same tag.
 *
 * The version matters more than it looks: the updater installs only a version strictly greater than
 * the running one, and `tauri.conf.json` pins `0.1.0`. Without the tag's version every build would be
 * `0.1.0` and no update would ever be offered.
 */
import { createHash, createPublicKey, verify as edVerify } from "node:crypto";
import { readFileSync } from "node:fs";
import { isEntryPoint } from "./entry-point.mjs";

/** SemVer 2.0.0 without build metadata (the updater ignores it, so a tag carrying it is a mistake). */
const SEMVER =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?$/;

/**
 * A pre-release identifier that ends in letters then digits (`beta2`, `rc10`). SemVer compares such
 * identifiers as text, so `beta10` sorts below `beta9` and would never be offered. `beta.10` is a
 * numeric identifier and sorts correctly.
 */
const UNDOTTED_NUMBER = /[A-Za-z-]\d+$/;

/** The app version for a `v`-prefixed release tag. Throws on anything that is not `v` + SemVer. */
export function versionFromTag(tag) {
  const m = /^v(.+)$/.exec(tag ?? "");
  if (!m || !SEMVER.test(m[1])) {
    throw new Error(`release tag "${tag ?? ""}" is not v<semver>, e.g. v0.1.0-beta.3`);
  }
  const pre = m[1].split("-").slice(1).join("-");
  if (pre && pre.split(".").some((id) => UNDOTTED_NUMBER.test(id))) {
    throw new Error(`release tag "${tag}" needs a dotted pre-release number, e.g. beta.3 not beta3`);
  }
  return m[1];
}

/**
 * SemVer 2.0.0 precedence: -1, 0 or 1. Numeric identifiers compare as numbers, others as ASCII
 * text, numeric below alphanumeric, and a release above its pre-releases. The same order the
 * updater plugin uses to decide whether to offer an update.
 */
export function compareVersions(a, b) {
  for (const v of [a, b]) if (!SEMVER.test(v ?? "")) throw new Error(`version "${v ?? ""}" is not semver`);
  const split = (v) => {
    const [core, ...pre] = v.split("-");
    return { core: core.split(".").map(Number), pre: pre.length ? pre.join("-").split(".") : [] };
  };
  const x = split(a);
  const y = split(b);
  for (let i = 0; i < 3; i++) if (x.core[i] !== y.core[i]) return x.core[i] < y.core[i] ? -1 : 1;
  if (!x.pre.length || !y.pre.length) return x.pre.length === y.pre.length ? 0 : x.pre.length ? -1 : 1;
  const numeric = (id) => /^\d+$/.test(id);
  for (let i = 0; i < Math.max(x.pre.length, y.pre.length); i++) {
    const [p, q] = [x.pre[i], y.pre[i]];
    if (p === undefined || q === undefined) return p === undefined ? -1 : 1;
    if (p === q) continue;
    if (numeric(p) && numeric(q)) return Number(p) < Number(q) ? -1 : 1;
    if (numeric(p) !== numeric(q)) return numeric(p) ? -1 : 1;
    return p < q ? -1 : 1;
  }
  return 0;
}

const b64 = (s) => Buffer.from(s, "base64");
/** DER prefix of an Ed25519 SubjectPublicKeyInfo; the 32 raw key bytes follow it. */
const ED25519_SPKI = Buffer.from("302a300506032b6570032100", "hex");

/** The lines of a base64-encoded minisign file, as `tauri signer` writes both keys and signatures. */
function minisignLines(encoded, what) {
  const lines = b64(encoded ?? "").toString("utf8").split("\n");
  if (!lines[0]?.startsWith("untrusted comment:")) throw new Error(`${what} is not a minisign file`);
  return lines;
}

/**
 * Whether `signature` (the content of a `.sig` file) signs `data` with the key `pubkey` (the
 * content of a `.pub` file), checked the way the updater plugin's minisign verifier does: key id,
 * the file signature (prehashed BLAKE2b-512 for `ED`), and the global signature over the trusted
 * comment.
 */
export function signatureMatches(pubkey, data, signature) {
  const key = b64(minisignLines(pubkey, "the public key")[1].trim());
  if (key.length !== 42 || key.subarray(0, 2).toString() !== "Ed") throw new Error("the public key is not Ed25519");
  const lines = minisignLines(signature, "the signature");
  const sig = b64(lines[1].trim());
  const trusted = lines[2]?.replace(/^trusted comment: /, "");
  const globalSig = b64((lines[3] ?? "").trim());
  if (sig.length !== 74 || trusted === undefined || globalSig.length !== 64) throw new Error("the signature is malformed");
  const alg = sig.subarray(0, 2).toString();
  if (!sig.subarray(2, 10).equals(key.subarray(2, 10))) return false;
  const pk = createPublicKey({ key: Buffer.concat([ED25519_SPKI, key.subarray(10)]), format: "der", type: "spki" });
  const message = alg === "ED" ? createHash("blake2b512").update(data).digest() : data;
  if (alg !== "ED" && alg !== "Ed") return false;
  return (
    edVerify(null, message, pk, sig.subarray(10)) &&
    edVerify(null, Buffer.concat([sig.subarray(10), Buffer.from(trusted)]), pk, globalSig)
  );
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
  } else if (command === "verify") {
    const [pubkey, file, sigFile] = args;
    if (!signatureMatches(pubkey, readFileSync(file), readFileSync(sigFile, "utf8"))) {
      throw new Error(`${sigFile} is not a signature of ${file} by UPDATER_PUBKEY`);
    }
    process.stdout.write("signature: OK\n");
  } else if (command === "not-older") {
    const [version, current] = args;
    if (compareVersions(version, current) < 0) {
      throw new Error(`${version} is older than ${current}, which latest.json already offers`);
    }
    process.stdout.write(`order: ${version} >= ${current}\n`);
  } else {
    throw new Error("usage: updater-release.mjs version <tag> | manifest <version> <sig-file> <url> [notes] | verify <pubkey> <file> <sig-file> | not-older <version> <current>");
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
