#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
unset CDPATH

fail() {
  echo "release-mac: $*" >&2
  exit 1
}

ROOT=$(cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT/crates/kikigaki"

VERSION=$(awk -F '"' '
  /^\[workspace\.package\]$/ { in_workspace = 1; next }
  /^\[/ { in_workspace = 0 }
  in_workspace && /^version = "/ { print $2; exit }
' "$ROOT/Cargo.toml")
if [[ -z "$VERSION" ]]; then
  echo "release-mac: could not read [workspace.package] version from $ROOT/Cargo.toml" >&2
  exit 1
fi
TAURI_VERSION=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$ROOT/crates/kikigaki/tauri.conf.json")
if [[ "$TAURI_VERSION" != "$VERSION" ]]; then
  echo "release-mac: tauri.conf.json version ($TAURI_VERSION) != Cargo.toml version ($VERSION)" >&2
  exit 1
fi

IDENTITY_NAME="kikigaki"
BUNDLE_ID="dev.aoki.kikigaki"
PRODUCT_NAME="kikigaki"
KEYCHAIN="$HOME/Library/Keychains/kikigaki.keychain-db"

# Require a native toolchain and override any build.target in Cargo config below.
RELEASE_HOST=aarch64-apple-darwin
RUST_HOST=$(rustc -vV | awk '/^host: / {print $2}')
if [[ "$RUST_HOST" != "$RELEASE_HOST" || "${CARGO_BUILD_TARGET:-$RELEASE_HOST}" != "$RELEASE_HOST" ]]; then
  echo "release-mac: native $RELEASE_HOST required (rustc host: $RUST_HOST, CARGO_BUILD_TARGET: ${CARGO_BUILD_TARGET:-unset})" >&2
  exit 1
fi
unset CARGO_BUILD_TARGET

"$ROOT/scripts/fetch-onnxruntime.sh"

if [[ -n "${KIKIGAKI_KEYCHAIN_PASSWORD:-}" ]]; then
  security unlock-keychain -p "$KIKIGAKI_KEYCHAIN_PASSWORD" "$KEYCHAIN"
elif [[ -f "$KEYCHAIN" ]]; then
  echo "release-mac: KIKIGAKI_KEYCHAIN_PASSWORD is unset; trying the existing keychain session" >&2
  echo "release-mac: set it to unlock $KEYCHAIN non-interactively" >&2
fi

# Resolve exactly one matching certificate rather than substring-matching the keychain listing.
identities=$(security find-identity -v -p codesigning) || fail "security find-identity failed"
IDENTITY_LINE=$(printf '%s\n' "$identities" | grep -F "\"$IDENTITY_NAME\"" || true)
if [[ -z "$IDENTITY_LINE" ]]; then
  echo "release-mac: signing identity '$IDENTITY_NAME' not found in keychain (create it once via Keychain Access)" >&2
  exit 1
fi
if [[ $(printf '%s\n' "$IDENTITY_LINE" | wc -l | tr -d ' ') -ne 1 ]]; then
  echo "release-mac: signing identity '$IDENTITY_NAME' matched more than one keychain entry; disambiguate" >&2
  exit 1
fi
IDENTITY_SHA1=$(printf '%s\n' "$IDENTITY_LINE" | awk '{print $2}')
SIGN_CFG="{\"bundle\":{\"macOS\":{\"signingIdentity\":\"$IDENTITY_SHA1\"}}}"

has_pinned_tauri() {
  local version
  version=$(cargo tauri --version 2>/dev/null) && [[ "$version" == "tauri-cli 2.11.4" ]]
}
if ! has_pinned_tauri; then
  cargo install tauri-cli --version =2.11.4 --locked
  has_pinned_tauri || fail "tauri-cli 2.11.4 is required, but 'cargo tauri --version' still reports something else"
fi

# `--bundles app` only: tauri's DMG bundler (a create-dmg fork) drives Finder through AppleScript to
# lay out the volume window, which times out from a non-GUI session (ssh: "AppleEvent timed out
# (-1712)"). The DMG is built below with hdiutil instead, which needs no GUI and is deterministic.
cargo tauri build --target "$RELEASE_HOST" --bundles app --config "$SIGN_CFG" -- --locked --no-default-features --features punct

TARGET_DIR=$(cargo metadata --format-version=1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
APP_DIR="$TARGET_DIR/$RELEASE_HOST/release/bundle/macos"
DMG_DIR="$TARGET_DIR/release/bundle/dmg"
APP="$APP_DIR/${PRODUCT_NAME}.app"
DMG_NAME="kikigaki-${VERSION}-macos-arm64.dmg"
FINAL_DMG="$DMG_DIR/$DMG_NAME"

if [[ ! -d "$APP" ]]; then
  echo "release-mac: $APP not found" >&2
  exit 1
fi
for artifact in "$FINAL_DMG" "$FINAL_DMG.sha256"; do
  if [[ -e "$artifact" || -L "$artifact" ]]; then
    echo "release-mac: $artifact already exists; refusing to overwrite a prior release artifact" >&2
    exit 1
  fi
done

mkdir -p "$DMG_DIR"
WORK_DIR=$(mktemp -d "$DMG_DIR/.release.XXXXXX")
MOUNT=""
remove_unused_mountpoint() {
  # A failed attach can leave an empty directory or remove it. Refuse to
  # recurse into staging if the mount is present or its state is uncertain.
  python3 - "$1" <<'PY'
import os
import sys

path = sys.argv[1]
if os.path.ismount(path):
    sys.exit(1)
try:
    os.rmdir(path)
except FileNotFoundError:
    pass
except OSError:
    sys.exit(1)
PY
}
cleanup() {
  # Forcing is safe: the image is mounted read-only.
  if [[ -n "$MOUNT" ]] && ! hdiutil detach -quiet "$MOUNT" \
    && ! hdiutil detach -quiet -force "$MOUNT" && ! remove_unused_mountpoint "$MOUNT"; then
    echo "release-mac: could not detach $MOUNT; leaving $WORK_DIR intact" >&2
    return
  fi
  rm -rf -- "$WORK_DIR"
}
trap cleanup EXIT

# Inspect and package a private copy: another build may rewrite the shared target directory.
STAGE="$WORK_DIR/dmg-root"
mkdir "$STAGE"
cp -R "$APP" "$STAGE/"
APP="$STAGE/${PRODUCT_NAME}.app"

# Sets KIND. `file` can exit 0 with a diagnostic, which must not pass for "not Mach-O".
classify() {
  KIND=$(file -b "$1") || KIND=""
  case "$KIND" in
    "" | *"cannot open"* | *"cannot read"* | *"no read permission"* | ERROR*)
      fail "'file' could not classify $1: $KIND"
      ;;
  esac
}

# Enumerate every regular file and classify it with `file`, not an executable-bit proxy.
if ! find "$APP/Contents" -type f -print0 > "$WORK_DIR/all-files"; then
  echo "release-mac: failed to enumerate files under $APP/Contents" >&2
  exit 1
fi
MACHOS=()
while IFS= read -r -d '' f; do
  classify "$f"
  if [[ "$KIND" == *"Mach-O"* ]]; then
    MACHOS+=("$f")
  fi
done < "$WORK_DIR/all-files"
if [[ ${#MACHOS[@]} -eq 0 ]]; then
  echo "release-mac: no Mach-O files found under $APP/Contents — classification is broken" >&2
  exit 1
fi
MAIN_EXE="$APP/Contents/MacOS/$PRODUCT_NAME"
ORT="$APP/Contents/Frameworks/libonnxruntime.dylib"
for required in "$MAIN_EXE" "$ORT"; do
  found=0
  for macho in "${MACHOS[@]}"; do
    if [[ "$macho" == "$required" ]]; then
      found=1
      break
    fi
  done
  if [[ $found -ne 1 ]]; then
    echo "release-mac: expected Mach-O $required was not scanned" >&2
    exit 1
  fi
done
for macho in "${MACHOS[@]}"; do
  if ! lipo "$macho" -verify_arch arm64; then
    echo "release-mac: could not verify arm64 slice in $macho" >&2
    exit 1
  fi
done

echo "== ONNX Runtime hash gate =="
# fetch-onnxruntime.sh verified the staged vendor copy against the pinned upstream sha256. Tauri
# re-signs the copy it places in Contents/Frameworks, so compare the two with signatures removed:
# the bundled dylib must be byte-identical to the verified upstream file apart from its signature.
VENDOR_ORT="$ROOT/crates/kikigaki/vendor/onnxruntime/libonnxruntime.dylib"
VENDOR_SHA256=$(shasum -a 256 "$VENDOR_ORT" | awk '{print $1}')
if [[ "$VENDOR_SHA256" != "18e1f2535084522445927f21ccb4f903b093b47911045750e56b6ce2f2106d79" ]]; then
  echo "release-mac: staged vendor libonnxruntime.dylib sha256 mismatch" >&2
  exit 1
fi
cp "$VENDOR_ORT" "$WORK_DIR/ort-vendor.dylib"
cp "$ORT" "$WORK_DIR/ort-bundled.dylib"
codesign --remove-signature "$WORK_DIR/ort-vendor.dylib"
codesign --remove-signature "$WORK_DIR/ort-bundled.dylib"
if ! cmp -s "$WORK_DIR/ort-vendor.dylib" "$WORK_DIR/ort-bundled.dylib"; then
  echo "release-mac: bundled libonnxruntime.dylib differs from the verified vendor copy beyond its signature" >&2
  exit 1
fi

echo "== GPL symbol gate =="
# Match with [[ ]]: Bash 3.2 reads a failed here-string under `if grep` as "not found".
for macho in "${MACHOS[@]}"; do
  # nm may print nothing for a stripped binary; strings never does.
  nm_out=$(nm "$macho") || fail "nm failed on $macho"
  strings_out=$(strings -a "$macho") || fail "strings failed on $macho"
  [[ -n "$strings_out" ]] || fail "strings printed nothing for $macho"
  if [[ "$nm_out" == *espeak_* || "$strings_out" == *espeak_* ]]; then
    fail "espeak_ symbol/string found in $macho"
  fi
  if [[ "$strings_out" == *espeak-ng-data* ]]; then
    fail "espeak-ng-data string found in $macho"
  fi
done

echo "== Dynamic-library allowlist gate =="
for macho in "${MACHOS[@]}"; do
  classify "$macho"
  skip_own_install_name=0
  if [[ "$KIND" == *"dynamically linked shared library"* ]]; then
    skip_own_install_name=1
  fi
  otool_out=$(otool -L "$macho") || fail "otool -L failed on $macho"
  libraries=0
  if [[ "$otool_out" == "$macho:"$'\n'* ]]; then
    while IFS= read -r line; do
      lib=${line#$'\t'}
      lib=${lib% (compatibility version *}
      if [[ -z "$lib" ]]; then
        continue
      fi
      if [[ $skip_own_install_name -eq 1 ]]; then
        skip_own_install_name=0
        continue
      fi
      # The one allowed ".." is the step from MacOS/ to Frameworks/.
      path=$lib
      if [[ "$lib" == @executable_path/../Frameworks/libonnxruntime.* ]]; then
        path=${lib#@executable_path/../}
      fi
      case "/$path/" in
        */../*) fail "unexpected linked library in $macho: $line" ;;
      esac
      case "$lib" in
        /System/Library/* | /usr/lib/* | @rpath/libonnxruntime.* | @executable_path/../Frameworks/libonnxruntime.* | @loader_path/*libonnxruntime.*)
          libraries=$((libraries + 1))
          ;;
        *)
          fail "unexpected linked library in $macho: $line"
          ;;
      esac
    done <<<"${otool_out#*$'\n'}"
  fi
  # Counted after the loop, so a loop that never ran fails too.
  [[ $libraries -gt 0 ]] || fail "no usable otool -L output for $macho"
done

echo "== No executable files under models/ =="
if [[ -d "$APP/Contents/Resources" ]]; then
  if ! find "$APP/Contents/Resources" -ipath '*/models/*' -type f -print0 > "$WORK_DIR/model-files"; then
    echo "release-mac: failed to enumerate bundled model files" >&2
    exit 1
  fi
  while IFS= read -r -d '' f; do
    classify "$f"
    if [[ "$KIND" == *"Mach-O"* ]]; then
      echo "release-mac: executable Mach-O found under a models directory: $f" >&2
      exit 1
    fi
  done < "$WORK_DIR/model-files"
fi

echo "== macOS version gates =="
plist_min=$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$APP/Contents/Info.plist")
if [[ "$plist_min" != "13.0" ]]; then
  echo "release-mac: LSMinimumSystemVersion is $plist_min, expected 13.0" >&2
  exit 1
fi
otool_load_commands=$(otool -l "$MAIN_EXE" 2>&1) || { echo "release-mac: otool -l failed: $otool_load_commands" >&2; exit 1; }
minos=$(printf '%s\n' "$otool_load_commands" \
  | awk '$1 == "cmd" { build = ($2 == "LC_BUILD_VERSION") } build && $1 == "minos" { print $2 }')
if [[ "$minos" != "13.0" ]]; then
  echo "release-mac: main executable's LC_BUILD_VERSION is not minos 13.0" >&2
  exit 1
fi

echo "== Bundle metadata gates =="
plist_bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Contents/Info.plist")
if [[ "$plist_bundle_id" != "$BUNDLE_ID" ]]; then
  echo "release-mac: CFBundleIdentifier is $plist_bundle_id, expected $BUNDLE_ID" >&2
  exit 1
fi
plist_ui_element=$(/usr/libexec/PlistBuddy -c 'Print :LSUIElement' "$APP/Contents/Info.plist")
if [[ "$plist_ui_element" != "true" ]]; then
  echo "release-mac: LSUIElement is not true" >&2
  exit 1
fi
mic_usage=$(/usr/libexec/PlistBuddy -c 'Print :NSMicrophoneUsageDescription' "$APP/Contents/Info.plist")
if [[ -z "$mic_usage" ]]; then
  echo "release-mac: NSMicrophoneUsageDescription is empty" >&2
  exit 1
fi
plist_short_version=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")
if [[ "$plist_short_version" != "$VERSION" ]]; then
  echo "release-mac: CFBundleShortVersionString ($plist_short_version) != Cargo.toml version ($VERSION)" >&2
  exit 1
fi

echo "== Signing gates =="
codesign --verify --deep --strict "$APP"
requirement=$(codesign -d -r- "$APP" 2>&1) || { echo "release-mac: could not read designated requirement: $requirement" >&2; exit 1; }
if ! grep -qF "certificate leaf" <<<"$requirement"; then
  echo "release-mac: designated requirement doesn't pin a specific certificate leaf (looks ad-hoc)" >&2
  exit 1
fi
codesign_details=$(codesign -dvv "$APP" 2>&1) || { echo "release-mac: could not inspect signature: $codesign_details" >&2; exit 1; }
if ! grep -q '^Authority=kikigaki$' <<<"$codesign_details"; then
  echo "release-mac: signature Authority is not exactly $IDENTITY_NAME" >&2
  exit 1
fi
# `codesign -d -vvv` reports the flags on the CodeDirectory line: `... flags=0x10000(runtime) ...`
codesign_verbose=$(codesign -d -vvv "$APP" 2>&1) || fail "could not inspect signature: $codesign_verbose"
codesign_flags=$(printf '%s\n' "$codesign_verbose" | grep -oE 'flags=0x[0-9a-f]+\([^)]*\)' | head -n 1 || true)
if ! grep -q 'runtime' <<<"$codesign_flags"; then
  echo "release-mac: hardened runtime flag missing ($codesign_flags)" >&2
  exit 1
fi
# `--xml` (macOS 13+) prints a plain XML plist; older releases only know the deprecated `:-` form.
entitlements_xml=$(codesign -d --entitlements - --xml "$APP" 2>/dev/null) \
  || entitlements_xml=$(codesign -d --entitlements :- "$APP" 2>&1) \
  || { echo "release-mac: could not read entitlements: $entitlements_xml" >&2; exit 1; }
python3 - "$entitlements_xml" <<'PY' || { echo "release-mac: audio-input and disable-library-validation entitlements must both be literal true" >&2; exit 1; }
import plistlib
import sys

raw = sys.argv[1]
start = raw.find("<?xml")
if start < 0:
    start = raw.find("<plist")
end = raw.rfind("</plist>")
if start < 0 or end < 0:
    raise SystemExit(1)
doc = plistlib.loads(raw[start : end + len("</plist>")].encode())
required = (
    "com.apple.security.device.audio-input",
    "com.apple.security.cs.disable-library-validation",
)
raise SystemExit(0 if all(doc.get(key) is True for key in required) else 1)
PY

echo "== NOTICE/license bundling gate =="
RESOURCES="$APP/Contents/Resources"
for required in \
  "$RESOURCES/NOTICE" \
  "$RESOURCES/licenses/sherpa-onnx.LICENSE" \
  "$RESOURCES/licenses/onnxruntime.LICENSE" \
  "$RESOURCES/licenses/silero-vad.LICENSE" \
  "$RESOURCES/licenses/hayamimi.LICENSE" \
  "$RESOURCES/licenses/README"; do
  if [[ -L "$required" || ! -f "$required" || ! -s "$required" ]]; then
    echo "release-mac: required notice/license file missing or empty: $required" >&2
    exit 1
  fi
done

echo "== DMG =="
TEMP_DMG="$WORK_DIR/$DMG_NAME"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname "$PRODUCT_NAME" -srcfolder "$STAGE" -fs HFS+ -format UDZO "$TEMP_DMG"
hdiutil verify -quiet "$TEMP_DMG"
# The copy inside the image must still carry the exact signature that passed the gates above.
mkdir "$WORK_DIR/mnt"
# Arm cleanup before attach in case it fails after mounting.
MOUNT="$WORK_DIR/mnt"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$MOUNT" "$TEMP_DMG"
if [[ ! -d "$MOUNT/${PRODUCT_NAME}.app" ]]; then
  echo "release-mac: ${PRODUCT_NAME}.app is missing inside $TEMP_DMG" >&2
  exit 1
fi
codesign --verify --deep --strict "$MOUNT/${PRODUCT_NAME}.app"
hdiutil detach -quiet "$MOUNT"
MOUNT=""

# Record only the final basename so shasum -c also works after download.
# No subshell: macOS Bash 3.2 does not apply set -e to a failing one.
cd "$WORK_DIR"
shasum -a 256 "$DMG_NAME" > "$DMG_NAME.sha256"
cat "$DMG_NAME.sha256"
# -c alone would accept a correct record of some other file.
[[ $(cat "$DMG_NAME.sha256") == *"  $DMG_NAME" ]] || fail "checksum record does not name $DMG_NAME"
shasum -a 256 -c "$DMG_NAME.sha256" || fail "checksum record does not match $DMG_NAME"
cd "$ROOT"
# Hard links create each name exclusively, even if a competing release passed preflight.
# Publish the DMG last so its presence signals that the checksum is ready.
python3 - "$TEMP_DMG" "$FINAL_DMG" <<'PY'
import os
import signal
import sys

# An interruption between the two links would leave a checksum without its image.
signal.pthread_sigmask(signal.SIG_BLOCK, signal.valid_signals())
source, dest = sys.argv[1:]
checksum = dest + ".sha256"
try:
    # Taken from the private file, so nothing that appears at the public name passes for ours.
    ours = os.lstat(source + ".sha256")
    os.link(source + ".sha256", checksum)
    try:
        os.link(source, dest)
    except OSError:
        if os.path.samestat(ours, os.lstat(checksum)):
            os.unlink(checksum)
        raise
except FileExistsError as error:
    sys.exit(f"release-mac: refusing to overwrite {error.filename2}")
PY
echo "release-mac: $FINAL_DMG ready"
