/**
 * Checks `FileProviderExtension/build-appex.sh` for the flags that decide whether Apple accepts the result
 * (DBSYNC-95). Tauri does not re-sign an appex copied through `bundle.macOS.files`, so the script's
 * signature is final and anything it drops reaches notarization unchanged.
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const macos = join(dirname(fileURLToPath(import.meta.url)), "..", "native", "macos");

/** Each entry is a line the script must contain, as a regular expression (comments do not count). */
const REQUIRED = {
  "no injected get-task-allow": /^SIGN_ARGS=\(CODE_SIGN_INJECT_BASE_ENTITLEMENTS=NO\)$/m,
  "secure timestamp": /^\s*OTHER_CODE_SIGN_FLAGS="--timestamp"$/m,
  "manual signing": /^\s*CODE_SIGN_STYLE=Manual$/m,
  "named identity": /^\s*CODE_SIGN_IDENTITY="\$APPEX_IDENTITY"$/m,
  "group required for a real build": /RENDER_ARGS\+=\(--require-group\)/,
  "rendered entitlements are signed": /SIGN_ARGS\+=\(CODE_SIGN_ENTITLEMENTS="\$ENTITLEMENTS" DBSYNC_APP_GROUP_ID="\$APP_GROUP_ID"\)/,
  "strict shell": /^set -euo pipefail$/m,
  "release version stamped on the appex (DBSYNC-39)":
    /SIGN_ARGS\+=\(MARKETING_VERSION="\$DBSYNC_APPEX_VERSION" CURRENT_PROJECT_VERSION="\$DBSYNC_APPEX_BUILD"\)/,
  "principal class guard": /does not match the ObjC class the binary exports/,
  "no extension left over from the previous build (DBSYNC-132)": /^rm -rf "\$OUT"$(?=[\s\S]*^xcodebuild \\$)/m,
  "a build with no extension fails (DBSYNC-132)": /^if \[\[ ! -d "\$OUT" \]\]; then\n\s*echo "ERROR: [^\n]*\n\s*exit 1$/m,
  "colour icon guard (DBSYNC-132)":
    /^\s*if \[\[ -z "\$ICON" \|\| ! -s "\$OUT\/Contents\/Resources\/\$\{ICON%\.icns\}\.icns" \]\]; then\n\s*echo "ERROR: [^\n]*\n\s*exit 1$/m,
  "sidebar symbol guard (DBSYNC-132)":
    /^\s*if \[\[ -z "\$SYMBOL" \]\] \|\| ! xcrun assetutil --info [^\n]*\n[^\n]*\n\s*process\.exit\(entries\.some\(\(e\) => e\.AssetType === "Vector Glyph" && e\.Name === process\.env\.SYMBOL\) \? 0 : 1\);'; then\n(?:\s*echo "[^\n]*\n)+\s*exit 1$/m,
};

const script = () => readFileSync(join(macos, "FileProviderExtension", "build-appex.sh"), "utf8");

for (const [what, pattern] of Object.entries(REQUIRED)) {
  test(`File Provider build script keeps: ${what}`, () => {
    assert.match(script(), pattern);
  });
}

test("the script renders its own entitlements template through the shared renderer", () => {
  assert.match(
    script(),
    /scripts\/render-entitlements\.mjs" \\\n\s*"\$\{RENDER_ARGS\[@\]\+"\$\{RENDER_ARGS\[@\]\}"\}" "\$\{ROOT\}\/DropboxSyncFileProvider\.entitlements" "\$RENDERED"\)"/,
  );
});

test("the File Provider appex has no network entitlement and the group token", () => {
  const ent = readFileSync(join(macos, "FileProviderExtension", "DropboxSyncFileProvider.entitlements"), "utf8");
  assert.doesNotMatch(ent, /com\.apple\.security\.network/);
  assert.match(ent, /<string>__APP_GROUP_ID__<\/string>/);
  assert.match(ent, /com\.apple\.security\.app-sandbox/);
});

test("the File Provider Info.plist uses the File Provider extension point and omits DocumentGroup", () => {
  const plist = readFileSync(join(macos, "FileProviderExtension", "Info.plist"), "utf8");
  assert.match(plist, /<string>com\.apple\.fileprovider-nonui<\/string>/);
  assert.match(plist, /NSExtensionFileProviderSupportsEnumeration<\/key>\s*<true\/>/);
  assert.match(plist, /<key>DBSyncAppGroupID<\/key>/);
  assert.doesNotMatch(plist, /<key>NSExtensionFileProviderDocumentGroup<\/key>/);
  assert.doesNotMatch(plist, /<key>NSPrincipalClass<\/key>/);
});

test("the sidebar symbol and the colour icon the File Provider Info.plist names exist and are built (DBSYNC-132)", () => {
  const dir = join(macos, "FileProviderExtension");
  const plist = readFileSync(join(dir, "Info.plist"), "utf8");
  const symbol = plist.match(/<key>CFBundleSymbolName<\/key>\s*<string>([^<]+)<\/string>/)?.[1];
  const set = join(dir, "Assets.xcassets", `${symbol}.symbolset`);
  const { symbols } = JSON.parse(readFileSync(join(set, "Contents.json"), "utf8"));
  assert.equal(symbols.length, 1);
  assert.match(readFileSync(join(set, symbols[0].filename), "utf8"), /<g id="Regular-M"[^>]*>\s*<path d="M/);

  const icon = plist.match(/<key>CFBundleIconFile<\/key>\s*<string>([^<]+)<\/string>/)?.[1];
  const pbx = readFileSync(join(dir, "DropboxSyncFileProvider.xcodeproj", "project.pbxproj"), "utf8");
  const path = pbx.match(/lastKnownFileType = image\.icns; name = (\S+); path = "([^"]+)"/);
  assert.equal(path?.[1], `${icon}.icns`);
  assert.ok(readFileSync(join(dir, path[2])).length > 0);
  const resources = pbx.match(/isa = PBXResourcesBuildPhase;[\s\S]*?files = \(([\s\S]*?)\);/)?.[1];
  assert.match(resources, /Assets\.xcassets in Resources/);
  assert.match(resources, /icon\.icns in Resources/);
});

test("the File Provider principal-class guard reads defined symbols only", () => {
  // `nm -a` also lists undefined imports, so an imported class such as NSObject would satisfy the guard.
  // `-g` is deliberately absent: the app's own ObjC classes are local symbols, so `nm -gU` would reject the
  // real principal class (checked against the built appex).
  const text = script();
  assert.match(text, /EMITTED=\$\(nm -U "\$OUT\/Contents\/MacOS\/\$\{SCHEME\}"/);
  assert.doesNotMatch(text, /EMITTED=\$\(nm -\w*a/);
});

test("the File Provider target builds with the hardened runtime in every configuration", () => {
  const pbx = readFileSync(
    join(macos, "FileProviderExtension", "DropboxSyncFileProvider.xcodeproj", "project.pbxproj"),
    "utf8",
  );
  const configs = pbx.match(/ENABLE_HARDENED_RUNTIME = \w+;/g) ?? [];
  assert.ok(configs.length >= 2, "Debug and Release both set it");
  for (const c of configs) assert.equal(c, "ENABLE_HARDENED_RUNTIME = YES;");
});

test("the File Provider extension refuses containers it does not serve", () => {
  const swift = readFileSync(join(macos, "FileProviderExtension", "FileProviderExtension.swift"), "utf8");
  assert.match(swift, /case \.trashContainer:\s*(\/\/[^\n]*\s*)*throw CocoaError\(\.featureUnsupported\)/);
  assert.match(swift, /guard let itemId = ItemIdCodec\.decode\(containerItemIdentifier\.rawValue\) else \{\s*throw noSuchItem\(containerItemIdentifier\)/);
  assert.doesNotMatch(swift, /fetchContents[\s\S]*?completionHandler\(nil, nil, NSFileProviderError\(\.cannotSynchronize\)\)/);
});
