#!/usr/bin/env bash
#
# Fetch the official 7-Zip console binary (`7zz`) that Corkscrew bundles as a
# Tauri sidecar for fast .7z extraction (see src-tauri/src/installer.rs).
#
# The binary is NOT committed to the repository — it is downloaded here,
# verified against a pinned SHA-256, and placed under src-tauri/binaries/ with
# the per-target-triple names Tauri's `externalBin` expects. Run this once
# before `tauri build` (CI should run it as a build prerequisite).
#
# 7-Zip is Copyright (c) 1999-2023 Igor Pavlov and is distributed under the
# GNU LGPL, with the unRAR code under the unRAR license (extraction only). The
# full license text is committed at src-tauri/resources/7-Zip-License.txt and
# shipped with the app; see NOTICE.md for attribution. Source for this binary:
# https://www.7-zip.org/download.html
#
# Usage: scripts/fetch-7zz.sh
set -euo pipefail

# --- Pinned release -----------------------------------------------------------
# 7-Zip 23.01 (2023-06-20) — the current official macOS/Linux console release.
# The macOS tarball ships a universal (arm64 + x86_64) `7zz`.
VERSION="23.01"
URL="https://www.7-zip.org/a/7z2301-mac.tar.xz"
# SHA-256 of the downloaded tarball (7z2301-mac.tar.xz).
EXPECTED_SHA256="343eae9ccbbd8f68320adaaa3c87e0244cf39fad0fbec6b9d2cd3e5b0f8a5fbf"

# Target-triple names Tauri resolves for the host/build target. The same
# universal binary serves both macOS architectures.
TRIPLES=("aarch64-apple-darwin" "x86_64-apple-darwin")
# ------------------------------------------------------------------------------

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest_dir="$repo_root/src-tauri/binaries"
mkdir -p "$dest_dir"

# Skip if already present and all triples exist.
all_present=1
for t in "${TRIPLES[@]}"; do
  [ -x "$dest_dir/7zz-$t" ] || all_present=0
done
if [ "$all_present" -eq 1 ]; then
  echo "7zz already present in $dest_dir (7-Zip $VERSION) — nothing to do."
  exit 0
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

echo "Downloading 7-Zip $VERSION from $URL ..."
curl -fsSL --max-time 120 -o "$work/7z-mac.tar.xz" "$URL"

echo "Verifying SHA-256 ..."
actual="$(shasum -a 256 "$work/7z-mac.tar.xz" | awk '{print $1}')"
if [ "$actual" != "$EXPECTED_SHA256" ]; then
  echo "ERROR: checksum mismatch for $URL" >&2
  echo "  expected: $EXPECTED_SHA256" >&2
  echo "  actual:   $actual" >&2
  exit 1
fi

echo "Extracting 7zz ..."
mkdir -p "$work/x"
tar -xJf "$work/7z-mac.tar.xz" -C "$work/x" 7zz
if [ ! -f "$work/x/7zz" ]; then
  echo "ERROR: 7zz not found in archive" >&2
  exit 1
fi

for t in "${TRIPLES[@]}"; do
  install -m 0755 "$work/x/7zz" "$dest_dir/7zz-$t"
  echo "  placed $dest_dir/7zz-$t"
done

echo "Done. Bundled 7-Zip $VERSION ($(uname -m) host)."
