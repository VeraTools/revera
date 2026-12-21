#!/usr/bin/env bash
# Installs the Vera Linux release for this machine (x86_64 or aarch64) into
# TARGET_DIR/vera, verifying the archive against the release manifest's sha256.
# Also used by the Dockerfile build stage. VERA_DOWNLOAD_BASE overrides the
# release URL (tests point it at a file:// directory).
set -euo pipefail

version=${1:?usage: install-vera.sh VERSION TARGET_DIR}
target_dir=${2:?usage: install-vera.sh VERSION TARGET_DIR}
version="${version#v}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "invalid vera version: $1" >&2
  exit 1
fi
if [ -z "${VERA_DOWNLOAD_BASE:-}" ] && [ "$(uname -s)" != "Linux" ]; then
  echo "unsupported operating system: $(uname -s) (Linux only)" >&2
  exit 1
fi
case "$(uname -m)" in
  x86_64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
base=${VERA_DOWNLOAD_BASE:-"https://github.com/VeraTools/Vera/releases/download/v${version}"}
target="${arch}-unknown-linux-gnu"
archive="vera-${target}.tar.gz"
tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT

curl -fsSL --retry 3 --retry-delay 2 "$base/$archive" -o "$tmp_dir/$archive"
curl -fsSL --retry 3 --retry-delay 2 "$base/release-manifest.json" -o "$tmp_dir/manifest.json"

# Supported manifests: {"assets": {TARGET: entry}}, a bare {TARGET: entry}
# map, or {"assets": [entry, ...]} where an entry names the target or archive.
# Optional "version"/"archive" fields must agree with what was requested.
want=$(python3 -I - "$tmp_dir/manifest.json" "$version" "$target" "$archive" <<'PY'
import json, re, sys
path, version, target, archive = sys.argv[1:]
m = json.load(open(path))
def fail(msg):
    sys.exit(f"vera manifest: {msg}")
if not isinstance(m, dict):
    fail("not a JSON object")
v = m.get("version")
if "version" in m and (not isinstance(v, str) or v.removeprefix("v") != version.removeprefix("v")):
    fail(f"version {v} does not match requested {version}")
assets = m.get("assets", m)
if isinstance(assets, dict):
    entry = assets.get(target)
    if not isinstance(entry, dict):
        fail(f"no entry for {target}")
elif isinstance(assets, list):
    matches = [a for a in assets if isinstance(a, dict) and (
        target in (a.get("target"), a.get("name"))
        or archive in (a.get("archive"), a.get("name")))]
    if len(matches) != 1:
        fail(f"expected exactly one entry for {target}, found {len(matches)}")
    entry = matches[0]
else:
    fail("assets must be an object or a list")
if "archive" in entry and entry["archive"] != archive:
    fail(f"archive {entry['archive']} does not match {archive}")
sha = entry.get("sha256")
if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", sha):
    fail(f"invalid sha256 for {target}")
print(sha.lower())
PY
)
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp_dir/$archive" | awk '{print tolower($1)}')
else
  got=$(shasum -a 256 "$tmp_dir/$archive" | awk '{print tolower($1)}')
fi
if [ "$want" != "$got" ]; then
  echo "vera sha256 mismatch: got $got want $want" >&2
  exit 1
fi

# Extract only the single regular file named vera, streamed to a fixed path so
# member names (absolute paths, .., links) never touch the filesystem.
python3 -I - "$tmp_dir/$archive" "$tmp_dir/vera" <<'PY'
import posixpath, shutil, sys, tarfile
src, dest = sys.argv[1:]
with tarfile.open(src, "r:gz") as tf:
    found = [m for m in tf.getmembers()
             if posixpath.basename(m.name.rstrip("/")) == "vera" and not m.isdir()]
    if len(found) != 1 or not found[0].isreg():
        sys.exit(f"vera archive must contain exactly one regular vera file, found "
                 f"{[(m.name, 'file' if m.isreg() else 'non-file') for m in found]}")
    with tf.extractfile(found[0]) as r, open(dest, "wb") as w:
        shutil.copyfileobj(r, w)
PY
chmod +x "$tmp_dir/vera"
"$tmp_dir/vera" --version
mkdir -p "$target_dir"
install -m755 "$tmp_dir/vera" "$target_dir/vera"
