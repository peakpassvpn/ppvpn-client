#!/usr/bin/env bash
# Installs the pinned Flutter SDK into $1 (reuse only a matching install)
# and puts it on GITHUB_PATH. The archive's SHA-256 is
# pinned here, from Flutter's release index for this version.
set -euo pipefail

version=3.50.4
dir=$1
base=https://storage.googleapis.com/flutter_infra_release/releases

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64)
    archive=stable/linux/flutter_linux_$version-stable.tar.xz
    sha=42e2c5ae1fb14b1653570b17d5f7b30d11cc3fb412d03e695ef8150bb8abf468 ;;
  Darwin/arm64)
    archive=stable/macos/flutter_macos_arm64_$version-stable.zip
    sha=1a2b7f8d79929ac65234d9e779f88be6f7ef94b1244abd694637c371ed72f8ed ;;
  MINGW*/x86_64 | MSYS*/x86_64)
    archive=stable/windows/flutter_windows_$version-stable.zip
    sha=e0a7cffff696d6ecb906d4d67b1366a2b35889927f833c47aa994266693bece2 ;;
  *) echo "no pinned Flutter for $(uname -s)/$(uname -m)" >&2; exit 1 ;;
esac

if [ ! -x "$dir/flutter/bin/flutter" ]; then
  tmp=$(mktemp -d)
  curl -fsSL --retry 3 -o "$tmp/sdk" "$base/$archive"
  echo "$sha  $tmp/sdk" | sha256sum -c - 2>/dev/null || echo "$sha  $tmp/sdk" | shasum -a 256 -c -
  mkdir -p "$dir"
  case $archive in
    *.tar.xz) tar -xJf "$tmp/sdk" -C "$dir" ;;
    *)
      if command -v unzip >/dev/null 2>&1; then
        unzip -q "$tmp/sdk" -d "$dir"
      elif [ -x /c/Windows/System32/tar.exe ]; then
        /c/Windows/System32/tar.exe -xf "$(cygpath -w "$tmp/sdk")" -C "$(cygpath -w "$dir")"
      else
        tar -xf "$tmp/sdk" -C "$dir"
      fi
      ;;
  esac
  rm -rf "$tmp"
fi
# The SDK is a git checkout owned by another user on some runners.
git config --global --add safe.directory '*'
# An executable in a reused directory might be from a different SDK pin.
# Check before making it available to the remaining build steps.
report=$("$dir/flutter/bin/flutter" --version)
printf '%s\n' "$report"
actual=$(printf '%s\n' "$report" | sed -n 's/^Flutter \([0-9][^[:space:]]*\).*/\1/p')
if [ "$actual" != "$version" ]; then
  echo "Expected Flutter $version, found ${actual:-unknown version} in $dir/flutter. Use a fresh SDK directory." >&2
  exit 1
fi
echo "$dir/flutter/bin" >> "$GITHUB_PATH"
