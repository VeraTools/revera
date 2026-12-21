#!/usr/bin/env bash
set -euo pipefail

version=${1:?usage: install-revera.sh VERSION TARGET_DIR}
target_dir=${2:?usage: install-revera.sh VERSION TARGET_DIR}
version="${version#v}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "invalid revera version: $1" >&2
  exit 1
fi
if [ -z "${REVERA_DOWNLOAD_BASE:-}" ] && [ "$(uname -s)" != "Linux" ]; then
  echo "unsupported operating system: $(uname -s) (Linux only)" >&2
  exit 1
fi
base=${REVERA_DOWNLOAD_BASE:-"https://github.com/VeraTools/revera/releases/download/v${version}"}
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
# 0.1.0 is the only release that shipped a GNU asset; 0.2.0+ ship static musl.
if [ "$version" = "0.1.0" ]; then
  archive="revera-${arch}-unknown-linux-gnu.tar.gz"
else
  archive="revera-${arch}-unknown-linux-musl.tar.gz"
fi
checksum="${archive}.sha256"
tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT

curl -fsSL --retry 3 --retry-delay 2 "$base/$archive" -o "$tmp_dir/$archive"
curl -fsSL --retry 3 --retry-delay 2 "$base/$checksum" -o "$tmp_dir/$checksum"

want=$(awk -v f="$archive" 'NF == 2 && ($2 == f || $2 == "*" f) { print tolower($1) }' "$tmp_dir/$checksum")
want_lines=$(printf '%s\n' "$want" | grep -c . || true)
if [ "$want_lines" -ne 1 ] || [[ ! "$want" =~ ^[0-9a-f]{64}$ ]]; then
  echo "revera checksum file must contain a single sha256 entry for $archive" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp_dir/$archive" | awk '{print tolower($1)}')
else
  got=$(shasum -a 256 "$tmp_dir/$archive" | awk '{print tolower($1)}')
fi
if [ "$want" != "$got" ]; then
  echo "revera sha256 mismatch: got $got want $want" >&2
  exit 1
fi

mkdir -p "$tmp_dir/extract"
tar -xzf "$tmp_dir/$archive" -C "$tmp_dir/extract" revera
if [ -L "$tmp_dir/extract/revera" ] || [ ! -f "$tmp_dir/extract/revera" ]; then
  echo "revera archive must contain a regular revera binary" >&2
  exit 1
fi
chmod +x "$tmp_dir/extract/revera"
"$tmp_dir/extract/revera" --version
mkdir -p "$target_dir"
install -m755 "$tmp_dir/extract/revera" "$target_dir/revera"
