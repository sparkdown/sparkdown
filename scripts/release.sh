#!/bin/bash
# Cut a SparkDown release from this machine (macOS builds are local-only;
# CI covers tests/lints but has no macOS runners by design).
#
# Usage: bash scripts/release.sh <version> [--notes "release body markdown"]
#        bash scripts/release.sh <version> --manifest-only
# Example: bash scripts/release.sh 0.4.9
#
# Release notes come from the version's entry in CHANGELOG.md, which opens
# with a Highlights section (scripts/release-notes.py checks it first):
#   - the GitHub release body: `release-notes.py <version> body` (Highlights,
#     then all changes). --notes replaces the body only.
#   - latest.json `notes` (the app's update prompt):
#     `release-notes.py <version> latest` (Highlights only).
#   - the What's new entry on sparkdown.dev, in the website PR after the
#     release: `release-notes.py <version> whats-new website/whats-new/index.html`.
# The entry's date is the release date in America/Chicago; the script warns
# when it is not today's date there.
#
# Steps: verify clean tree on main, HEAD on origin/main -> check that a strict
# release-gate PASS is on record for HEAD (scripts/check-gate-pass.py; the
# gate itself runs in the Strict release gate workflow, never on the Mac) ->
# load the updater signing key -> run full test suite -> check the versions
# (already bumped on main) -> build + package .dmg and the signed updater
# .app.tar.gz -> tag v<version> and push only the tag (scripts/release-tag.sh;
# main is never pushed) -> create GitHub release -> wait for the Linux workflow ->
# write + upload latest.json (the auto-update manifest).
#
# Updater signing key: TAURI_SIGNING_PRIVATE_KEY (key content) if set, else
# the file ~/.tauri/sparkdown-updater.key (override: UPDATER_KEY_FILE). The
# password comes from TAURI_SIGNING_PRIVATE_KEY_PASSWORD, or a hidden prompt
# (press Enter for a key without a password). Neither is ever echoed.
#
# latest.json covers three platforms built in three places: darwin-aarch64
# (this Mac), linux-x86_64 (the AppImage, built + signed by the tag-triggered
# .github/workflows/linux-package.yml) and windows-x86_64 (the NSIS installer,
# built + signed by .github/workflows/windows-package.yml). Only ONE writer
# exists, to avoid a race: this script. After the CI assets are attached, it
# downloads every .sig from the release (the release is the source of truth),
# writes one latest.json and uploads it with --clobber. A platform whose
# signature is missing (CI secrets not set, or a workflow is slow) is left
# out, so without the CI key latest.json has only the macOS entry; re-run
# later with --manifest-only to add the others.
#
# A SHA256SUMS asset listing every artifact is written by
# .github/workflows/release-checksums.yml after the package workflows finish
# (scripts/install-linux.sh checks the .deb against it).
#
# Each platform entry also carries `size` (bytes), read from the release's
# asset list (`gh release view --json assets`), so the app can show a download
# percentage, cap the download and reject a file of the wrong length. For the
# macOS artifact built here, the local `stat -f %z` must match the uploaded
# asset. Older apps ignore the field.
set -euo pipefail
cd "$(dirname "$0")/.."

REPO="${SPARKDOWN_REPO:-sparkdown/sparkdown}"
VERSION="${1:?usage: release.sh <version> [--notes <markdown>] [--manifest-only]}"
shift
NOTES=""
MANIFEST_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --notes) NOTES="${2:?--notes requires a value}"; shift 2 ;;
    --manifest-only) MANIFEST_ONLY=1; shift ;;
    *) echo "error: unknown argument '$1'" >&2; exit 1 ;;
  esac
done

if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: version must be semver (X.Y.Z), got '$VERSION'" >&2
  exit 1
fi

# Release notes from CHANGELOG.md (see the header). Fails here, before any
# build, when the version's entry is missing or has no valid Highlights.
MANIFEST_NOTES=$(python3 scripts/release-notes.py "$VERSION" latest) || {
  echo "error: CHANGELOG.md needs a $VERSION entry that opens with ### Highlights (3 to 5 bullets)" >&2
  exit 1
}
if [ -z "$NOTES" ]; then
  NOTES=$(python3 scripts/release-notes.py "$VERSION" body)
fi
NOTES_DATE=$(python3 scripts/release-notes.py "$VERSION" date)
TODAY_CT=$(TZ=America/Chicago date +%F)
if [ "$NOTES_DATE" != "$TODAY_CT" ]; then
  echo "WARNING: CHANGELOG.md dates $VERSION $NOTES_DATE; today in America/Chicago is $TODAY_CT." >&2
fi

MAC_TGZ_ASSET="SparkDown_${VERSION}_aarch64.app.tar.gz"
APPIMAGE_ASSET="SparkDown_${VERSION}_amd64.AppImage"
WINDOWS_ASSET="SparkDown_${VERSION}_x64-setup.exe"

# The public key compiled into the app (src-tauri/src/updates.rs).
UPDATER_PUBKEY_FILE="src-tauri/updater-pubkey.txt"
updater_pubkey() {
  tr -d '[:space:]' < "$UPDATER_PUBKEY_FILE"
}

# Fail if the .sig was made by a different key than the pubkey the app ships
# with (the app would reject every update). Compares minisign key IDs.
check_sig_key() {
  python3 - "$(updater_pubkey)" "$1" <<'PY'
import base64, sys

def key_id(tauri_b64):
    text = base64.b64decode(tauri_b64.strip()).decode()
    line = next(l for l in text.splitlines() if l and not l.endswith(":") and "comment:" not in l)
    return base64.b64decode(line)[2:10]

pub, sig = sys.argv[1], open(sys.argv[2]).read()
if key_id(pub) != key_id(sig):
    sys.exit(f"error: {sys.argv[2]} was not signed by the key in src-tauri/updater-pubkey.txt")
PY
}

# Write latest.json from the .sig assets on the release and upload it.
publish_manifest() {
  local tmp
  tmp=$(mktemp -d)
  gh release download "v$VERSION" --repo "$REPO" --dir "$tmp" \
    --pattern "$MAC_TGZ_ASSET.sig" --pattern "$APPIMAGE_ASSET.sig" \
    --pattern "$WINDOWS_ASSET.sig" 2>/dev/null || true
  if [ ! -f "$tmp/$MAC_TGZ_ASSET.sig" ]; then
    echo "error: $MAC_TGZ_ASSET.sig is not on release v$VERSION; cannot write latest.json" >&2
    rm -rf "$tmp"
    return 1
  fi
  # Explicit `|| return`: this function is also called as `publish_manifest ||
  # warn`, where `set -e` does not apply inside it.
  check_sig_key "$tmp/$MAC_TGZ_ASSET.sig" || { rm -rf "$tmp"; return 1; }
  local asset
  for asset in "$APPIMAGE_ASSET" "$WINDOWS_ASSET"; do
    if [ -f "$tmp/$asset.sig" ]; then
      check_sig_key "$tmp/$asset.sig" || { rm -rf "$tmp"; return 1; }
    else
      echo "WARNING: $asset.sig not on the release; latest.json will not list that platform." >&2
      echo "         Once it is attached: bash scripts/release.sh $VERSION --manifest-only" >&2
    fi
  done
  # Asset sizes (bytes) as GitHub stores them. On failure the manifest is
  # written without sizes (the app then shows MB and skips the length check).
  gh release view "v$VERSION" --repo "$REPO" --json assets > "$tmp/assets.json" 2>/dev/null \
    || echo '{"assets":[]}' > "$tmp/assets.json"
  local notes="$MANIFEST_NOTES"
  python3 - "$tmp" "$VERSION" "$REPO" "$notes" "$MAC_TGZ_ASSET" "$APPIMAGE_ASSET" \
    "${MAC_TGZ_LOCAL_SIZE:-}" "$WINDOWS_ASSET" <<'PY' || { rm -rf "$tmp"; return 1; }
import json, os, sys, datetime
tmp, version, repo, notes, mac, appimage, mac_local, windows = sys.argv[1:9]
base = f"https://github.com/{repo}/releases/download/v{version}"
with open(os.path.join(tmp, "assets.json")) as f:
    sizes = {a["name"]: a.get("size") for a in json.load(f).get("assets", [])}
if mac_local:
    # The artifact built on this Mac must be the one on the release.
    local, uploaded = int(mac_local), sizes.get(mac)
    if uploaded is not None and uploaded != local:
        sys.exit(f"error: {mac} is {uploaded} bytes on the release, {local} locally")
    sizes[mac] = local
def entry(asset):
    with open(os.path.join(tmp, asset + ".sig")) as f:
        e = {"signature": f.read().strip(), "url": f"{base}/{asset}"}
    size = sizes.get(asset)
    if isinstance(size, int) and size > 0:
        e["size"] = size
    else:
        print(f"    WARNING: no size for {asset}; the app will show MB only", file=sys.stderr)
    return e
platforms = {"darwin-aarch64": entry(mac)}
if os.path.exists(os.path.join(tmp, appimage + ".sig")):
    platforms["linux-x86_64"] = entry(appimage)
if os.path.exists(os.path.join(tmp, windows + ".sig")):
    platforms["windows-x86_64"] = entry(windows)
manifest = {
    "version": version,
    "notes": notes,
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": platforms,
}
with open(os.path.join(tmp, "latest.json"), "w") as f:
    json.dump(manifest, f, indent=2)
print("    platforms:", ", ".join(f"{k} ({v.get('size', '?')} bytes)" for k, v in platforms.items()))
PY
  [ -f "$tmp/latest.json" ] || { rm -rf "$tmp"; return 1; }
  gh release upload "v$VERSION" "$tmp/latest.json" --repo "$REPO" --clobber \
    || { rm -rf "$tmp"; return 1; }
  rm -rf "$tmp"
}

if [ "$MANIFEST_ONLY" -eq 1 ]; then
  # latest.json is the update channel: only a gated release commit gets one.
  git fetch -q --tags origin
  TAG_SHA=$(git rev-parse "v$VERSION^{commit}" 2>/dev/null) || { echo "error: no tag v$VERSION" >&2; exit 1; }
  echo "==> Checking for a strict release-gate PASS on v$VERSION ($TAG_SHA)"
  python3 scripts/check-gate-pass.py "$TAG_SHA" || { echo "error: v$VERSION is not a gated commit; latest.json was not written" >&2; exit 1; }
  echo "==> Writing latest.json for v$VERSION from the release's .sig assets"
  publish_manifest
  exit 0
fi

# One release, no piecemeal: refuse while any open issue or pull request has
# the pending-release label (scripts/check-pending-release.sh, docs/rules.md).
bash scripts/check-pending-release.sh || exit 1

BRANCH=$(git branch --show-current)
if [ "$BRANCH" != "main" ]; then
  echo "error: releases are cut from main (currently on '$BRANCH')" >&2
  exit 1
fi
if [ -n "$(git status --porcelain)" ]; then
  echo "error: working tree not clean; commit or stash first" >&2
  exit 1
fi
if git rev-parse "v$VERSION" >/dev/null 2>&1; then
  echo "error: tag v$VERSION already exists" >&2
  exit 1
fi

# The release gate does not run here: releases are cut on the Mac and the gate
# is Linux only. A strict PASS must already be on record for this exact commit:
# the Release gate workflow (.github/workflows/release-gate.yml) ran
# scripts/release-gate.sh --release on it, posted the release-gate/strict
# commit status and added the ledger row. scripts/check-gate-pass.py reads all
# three with gh api. It runs here, before anything is built or signed, and
# again right before the tag. The version bump must already be on main and
# gated, so the tag goes on the gated commit itself. GATE_ALLOW_PENDING is for
# local gate runs only.
if [ -n "${GATE_ALLOW_PENDING:-}" ]; then
  echo "error: GATE_ALLOW_PENDING is set; it is for local gate runs only. Unset it to cut a release." >&2
  exit 1
fi
RELEASE_SHA=$(git rev-parse HEAD)
# The gated commit must be on main at GitHub (the workflow gates only commits of main).
git fetch -q origin main
if ! git merge-base --is-ancestor "$RELEASE_SHA" origin/main; then
  echo "error: HEAD $RELEASE_SHA is not on origin/main; release a commit of main" >&2
  exit 1
fi
CONF_VERSION=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' src-tauri/tauri.conf.json)
if [ "$CONF_VERSION" != "$VERSION" ]; then
  echo "error: src-tauri/tauri.conf.json is at $CONF_VERSION, not $VERSION. Bump the versions on main," >&2
  echo "       run the Release gate workflow on that commit, then run release.sh again from it." >&2
  exit 1
fi
echo "==> Checking for a strict release-gate PASS on $RELEASE_SHA"
if ! python3 scripts/check-gate-pass.py "$RELEASE_SHA"; then
  echo "error: run the Release gate workflow on $RELEASE_SHA first:" >&2
  echo "       gh workflow run release-gate.yml --repo sparkdown/sparkdown --ref main -f sha=$RELEASE_SHA" >&2
  exit 1
fi

echo "==> Loading the updater signing key"
if [ "$(updater_pubkey)" = "REPLACE_WITH_UPDATER_PUBLIC_KEY" ]; then
  echo "error: $UPDATER_PUBKEY_FILE is still the placeholder." >&2
  echo "       Generate a key pair (npx tauri signer generate -w ~/.tauri/sparkdown-updater.key)" >&2
  echo "       and paste the PUBLIC key (~/.tauri/sparkdown-updater.key.pub) there." >&2
  exit 1
fi
# Kept as plain (unexported) shell variables. The key is then unset before
# running checks and the build, so npm/vite/cargo never inherit it; it is
# passed only inline to the signing step's env.
SIGN_KEY="${TAURI_SIGNING_PRIVATE_KEY:-}"
if [ -z "$SIGN_KEY" ]; then
  UPDATER_KEY_FILE="${UPDATER_KEY_FILE:-$HOME/.tauri/sparkdown-updater.key}"
  if [ ! -f "$UPDATER_KEY_FILE" ]; then
    echo "error: no updater signing key: set TAURI_SIGNING_PRIVATE_KEY or create $UPDATER_KEY_FILE" >&2
    exit 1
  fi
  SIGN_KEY=$(cat "$UPDATER_KEY_FILE")
fi
if [ -n "${TAURI_SIGNING_PRIVATE_KEY_PASSWORD+set}" ]; then
  SIGN_PASSWORD="$TAURI_SIGNING_PRIVATE_KEY_PASSWORD"
elif SIGN_PASSWORD=$(security find-generic-password -a "$USER" -s sparkdown-updater-key -w 2>/dev/null); then
  # Stored by scripts/setup-updater-key.sh (macOS may ask to allow access).
  :
else
  read -rsp "Updater signing key password (Enter if none): " SIGN_PASSWORD </dev/tty
  echo
fi

# Unset the key so checks and build never inherit it.
unset TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD

echo "==> Reconciling frontend/node_modules with package-lock.json"
# The signed macOS bundle is built from frontend/node_modules, which is gitignored
# and so not covered by the clean-worktree check above. Reinstall it from the
# committed lockfile so the published build matches frontend/package-lock.json,
# whatever was left in the local tree. --ignore-scripts skips install-time
# package scripts.
(cd frontend && rm -rf node_modules && npm ci --ignore-scripts)

echo "==> Running the full check suite (matches CI)"
# Mirror CI so a release can't ship something CI would have failed.
# --no-install: a missing local typescript devDependency fails the release
# instead of npx downloading a different package named `tsc`.
(cd frontend && npx --no-install tsc --noEmit && npm test && npm run build && npm audit --audit-level=high)
(cd src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test)
if command -v cargo-audit >/dev/null 2>&1 || cargo audit --version >/dev/null 2>&1; then
  (cd src-tauri && cargo audit)
else
  echo "warning: cargo-audit not installed; skipping (CI still runs it)" >&2
fi

echo "==> Bumping versions to $VERSION"
# tauri.conf.json drives the bundle; Cargo.toml and package.json follow.
sed -i '' "s/^  \"version\": \".*\",/  \"version\": \"$VERSION\",/" src-tauri/tauri.conf.json
sed -i '' "s/^version = \".*\"/version = \"$VERSION\"/" src-tauri/Cargo.toml
# --allow-same-version so a re-run after a partial release (versions already
# bumped) doesn't abort here.
(cd frontend && npm version "$VERSION" --allow-same-version --no-git-tag-version >/dev/null)
# Refresh Cargo.lock's own-package version entry.
(cd src-tauri && cargo update --workspace --quiet)

echo "==> Building release bundle"
bash scripts/package-macos.sh

# Sign the updater tarball with its final published name. Key and password
# are passed only to the signer (not the build), then unset.
TAURI_SIGNING_PRIVATE_KEY="$SIGN_KEY" TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$SIGN_PASSWORD" \
  bash scripts/sign-macos-updater.sh "$VERSION"
unset SIGN_KEY SIGN_PASSWORD

DMG="src-tauri/target/release/bundle/dmg/SparkDown_${VERSION}_aarch64.dmg"
APP="src-tauri/target/release/bundle/macos/SparkDown.app"
UPDATER_TGZ="src-tauri/target/release/bundle/macos/SparkDown_${VERSION}_aarch64.app.tar.gz"
if [ ! -f "$DMG" ]; then
  echo "error: expected $DMG after build" >&2
  exit 1
fi
if [ ! -f "$UPDATER_TGZ" ] || [ ! -f "$UPDATER_TGZ.sig" ]; then
  echo "error: expected $UPDATER_TGZ and .sig after build" >&2
  exit 1
fi
check_sig_key "$UPDATER_TGZ.sig"
# The updater tarball is already named for the release (SparkDown_<ver>_aarch64.app.tar.gz).
# Upload it directly.
UPLOAD_DIR=$(mktemp -d)
# Checked against the uploaded asset when latest.json is written.
MAC_TGZ_LOCAL_SIZE=$(stat -f %z "$UPDATER_TGZ")
cp "$UPDATER_TGZ" "$UPDATER_TGZ.sig" "$UPLOAD_DIR/"

echo "==> Tagging v$VERSION and pushing the tag"
git add src-tauri/tauri.conf.json src-tauri/Cargo.toml src-tauri/Cargo.lock \
        frontend/package.json frontend/package-lock.json
# The versions were bumped on main before the gate ran, so there is nothing to
# commit: the tag goes on the gated commit. release-tag.sh checks that nothing
# is staged, that HEAD is still the gated commit and that the PASS is on record
# (scripts/check-gate-pass.py, again), then pushes only the tag. main is never
# pushed from here.
bash scripts/release-tag.sh "$VERSION" "$RELEASE_SHA"

echo "==> Creating GitHub release"
ASSETS_MAC=("$DMG" "$UPLOAD_DIR/$MAC_TGZ_ASSET" "$UPLOAD_DIR/$MAC_TGZ_ASSET.sig")
gh release create "v$VERSION" "${ASSETS_MAC[@]}" --title "SparkDown v$VERSION" --notes "$NOTES"
rm -rf "$UPLOAD_DIR"

# The tag push triggers the Linux package workflow, which builds the .deb +
# AppImage and attaches them to this release. Poll until they show up (or warn),
# then refresh the AUR PKGBUILD from the published .deb.
echo "==> Waiting for the Linux package workflow to attach .deb + AppImage"
echo "    (the Windows package workflow attaches the installer + .sig in parallel)"
DEADLINE=$(( $(date +%s) + 20 * 60 ))   # up to 20 minutes
LINUX_READY=0
while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  ASSETS=$(gh release view "v$VERSION" --json assets --jq '.assets[].name' 2>/dev/null || true)
  if printf '%s\n' "$ASSETS" | grep -q '\.deb$' && printf '%s\n' "$ASSETS" | grep -q '\.AppImage$'; then
    LINUX_READY=1
    # The AppImage .sig is uploaded in the same step; give it a moment.
    for _ in 1 2 3 4; do
      printf '%s\n' "$ASSETS" | grep -qF "$APPIMAGE_ASSET.sig" && break
      sleep 15
      ASSETS=$(gh release view "v$VERSION" --json assets --jq '.assets[].name' 2>/dev/null || true)
    done
    break
  fi
  echo "    ... not attached yet; checking again in 30s"
  sleep 30
done

if [ "$LINUX_READY" -eq 1 ]; then
  # AUR publishing is off (docs/rules.md), and release.sh pushes nothing but
  # the tag, so the PKGBUILD is not updated, committed or pushed here.
  echo "==> Linux assets attached (AUR is off: PKGBUILD not updated)"
else
  echo "WARNING: Linux .deb/.AppImage were not attached to v$VERSION within 20 minutes." >&2
  echo "         Check the 'Linux package' workflow run." >&2
fi

# The Windows installer (+ .sig) comes from the Windows package workflow.
echo "==> Waiting for the Windows package workflow to attach the installer"
DEADLINE=$(( $(date +%s) + 25 * 60 ))   # a Windows build is slower
while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  ASSETS=$(gh release view "v$VERSION" --json assets --jq '.assets[].name' 2>/dev/null || true)
  if printf '%s\n' "$ASSETS" | grep -qF "$WINDOWS_ASSET"; then
    for _ in 1 2 3 4; do
      printf '%s\n' "$ASSETS" | grep -qF "$WINDOWS_ASSET.sig" && break
      sleep 15
      ASSETS=$(gh release view "v$VERSION" --json assets --jq '.assets[].name' 2>/dev/null || true)
    done
    break
  fi
  echo "    ... not attached yet; checking again in 30s"
  sleep 30
done

echo "==> Writing the auto-update manifest (latest.json)"
publish_manifest || echo "WARNING: latest.json not published; fix, then: bash scripts/release.sh $VERSION --manifest-only" >&2

# SHA256SUMS (all release artifacts) is written by the Release checksums
# workflow once the package workflows finish. Give it a moment, then say how
# to run it by hand if it has not appeared.
echo "==> Checking for SHA256SUMS"
CHECKSUMS_SEEN=0
for _ in 1 2 3 4 5 6 7 8; do
  if gh release view "v$VERSION" --repo "$REPO" --json assets --jq '.assets[].name' 2>/dev/null | grep -qx 'SHA256SUMS'; then
    CHECKSUMS_SEEN=1
    break
  fi
  sleep 15
done
if [ "$CHECKSUMS_SEEN" -ne 1 ]; then
  echo "WARNING: SHA256SUMS is not on v$VERSION yet. Check the 'Release checksums' workflow run, or start it:" >&2
  echo "           gh workflow run release-checksums.yml --repo $REPO -f tag=v$VERSION" >&2
fi

echo "==> Done: v$VERSION released. Install locally with:"
echo "    rm -rf /Applications/SparkDown.app && cp -R $APP /Applications/"
