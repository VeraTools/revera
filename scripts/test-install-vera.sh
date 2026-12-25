#!/usr/bin/env bash
# Offline smoke test for install-vera.sh: fake releases served over file://
# via VERA_DOWNLOAD_BASE. Asserts install into a fresh (not-on-PATH)
# directory, supported manifest shapes, checksum/version/archive enforcement,
# and rejection of archives without exactly one regular vera file.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
target="${arch}-unknown-linux-gnu"
archive="vera-${target}.tar.gz"
fails=0

if out=$(VERA_DOWNLOAD_BASE="file://$tmp" "$HERE/install-vera.sh" '../9.9.9' "$tmp/bin" 2>&1) || [[ "$out" != *'invalid vera version'* ]]; then
    echo 'FAIL: malformed version was not rejected before download' >&2
    fails=1
fi
mkdir -p "$tmp/mock"
printf '#!/bin/sh\necho Darwin\n' > "$tmp/mock/uname"
chmod +x "$tmp/mock/uname"
if out=$(PATH="$tmp/mock:$PATH" VERA_DOWNLOAD_BASE='' "$HERE/install-vera.sh" 9.9.9 "$tmp/bin" 2>&1) || [[ "$out" != *'unsupported operating system: Darwin'* ]]; then
    echo 'FAIL: non-Linux install was not rejected before download' >&2
    fails=1
fi

# release NAME: start a fake release dir whose pkg/ becomes the archive.
release() {
    rel="$tmp/$1"
    mkdir -p "$rel/pkg/vera-$target"
    printf '#!/usr/bin/env bash\necho "vera 9.9.9-test"\n' > "$rel/pkg/vera-$target/vera"
    chmod +x "$rel/pkg/vera-$target/vera"
}
# pack MANIFEST: archive pkg/ and write MANIFEST with @SUM@ substituted.
pack() {
    tar -czf "$rel/$archive" -C "$rel/pkg" .
    sum=$(sha256sum "$rel/$archive" | cut -d' ' -f1)
    printf '%s\n' "${1//@SUM@/$sum}" > "$rel/release-manifest.json"
}
install_ok() {
    local out
    if ! out=$(PATH=/usr/bin:/bin VERA_DOWNLOAD_BASE="file://$rel" \
        "$HERE/install-vera.sh" 9.9.9 "$rel/bin/nested" 2>&1) \
        || [[ "$out" != *"vera 9.9.9-test"* ]] || [ ! -x "$rel/bin/nested/vera" ]; then
        echo "FAIL: $1 was rejected: $out" >&2
        fails=1
    fi
}
install_rejected() {
    local out
    if out=$(VERA_DOWNLOAD_BASE="file://$rel" "$HERE/install-vera.sh" 9.9.9 "$rel/bin" 2>&1) || [[ "$out" != *"$2"* ]]; then
        echo "FAIL: expected $1 rejection ($2), got: $out" >&2
        fails=1
    fi
}

std='{"version": "9.9.9", "assets": {"'$target'": {"archive": "'$archive'", "sha256": "@SUM@"}}}'

# clean PATH: the install must not rely on a vera already on PATH
release ok; pack "$std"; install_ok "assets map manifest"
release bare; pack '{"'$target'": {"sha256": "@SUM@"}}'; install_ok "bare target map manifest"
release list; pack '{"assets": [{"target": "'$target'.sha256", "sha256": "@SUM@"}, {"archive": "'$archive'", "sha256": "@SUM@"}]}'
install_ok "asset list manifest"

release badsum; pack "${std//@SUM@/$(printf 'de%.0s' {1..32})}"; install_rejected "checksum mismatch" "vera sha256 mismatch"
release badver; pack "${std/9.9.9/1.0.0}"; install_rejected "version mismatch" "does not match requested"
release malformed; pack "${std/\"9.9.9\"/123}"; install_rejected "non-string version" "does not match requested"
release badarchive; pack "${std/\"archive\": \"$archive\"/\"archive\": \"vera-other.tar.gz\"}"
install_rejected "archive name mismatch" "does not match $archive"
release ambiguous; pack '{"assets": [{"target": "'$target'", "sha256": "@SUM@"}, {"archive": "'$archive'", "sha256": "@SUM@"}]}'
install_rejected "ambiguous asset list" "expected exactly one entry"

release empty; rm "$rel/pkg/vera-$target/vera"; touch "$rel/pkg/vera-$target/readme"; pack "$std"
install_rejected "archive without binary" "must contain exactly one regular vera file"
release twice; mkdir -p "$rel/pkg/other"; cp "$rel/pkg/vera-$target/vera" "$rel/pkg/other/vera"; pack "$std"
install_rejected "archive with two vera files" "must contain exactly one regular vera file"
release link; mv "$rel/pkg/vera-$target/vera" "$rel/pkg/real"; ln -s ../real "$rel/pkg/vera-$target/vera"
pack "$std"; install_rejected "archive whose vera is a symlink" "must contain exactly one regular vera file"

[ "$fails" = 0 ] || exit 1
echo "install-vera.sh OK"
