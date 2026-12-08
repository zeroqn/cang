#!/bin/bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
pins_file="$repo_root/nix/pins.nix"
owner="zeroqn"
repo="pi"
release_tag=""
completed=0
original_pins="$(mktemp)"
cp "$pins_file" "$original_pins"
cleanup() {
  if [ "$completed" -ne 1 ]; then
    cp "$original_pins" "$pins_file"
  fi
  rm -f "$original_pins"
}
trap cleanup EXIT

usage() {
  cat <<'USAGE'
Usage: update-pi-tui.sh [--tag <tui-release-tag>]

Refresh the pinned zeroqn/pi terminal client (nix/pins.nix `piTuiRelease`,
`nix/pkgs/pi-tui.nix`) from the per-system entries of that repository's
`tui/nix/manifest-tui.nix`, which is what its `tui/flake.nix` publishes for the
client's own release stream:

  pi-tui-<version>-<system>.tar.gz     the client (`rpi`) and its `pi` wrapper

The client is released apart from the AOT host: a `tui-v<version>` tag carries
only this asset, while the pi host is a `pi-v<version>` one (see
scripts/update-pi-aot.sh). `nix/pkgs/pi-tui.nix` pairs them by wrapping the
client with `PI_TUI_HOST` naming the pinned host, so moving one pin without the
other changes which host a guest's `rpi` starts.

The manifest on `main` is the authority for which bytes pair with which system,
and each download is checked against both its SRI hash there and the digest
GitHub reports for the asset.

Defaults:
  --tag     the `tui-v*` release the manifest's asset URLs name. Passing another
            tag is refused: the manifest lives on `main`, so it describes the
            newest release, not an older one.
USAGE
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag)
      release_tag="${2:?missing value for --tag}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

for cmd in curl nix python3; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "missing required command: $cmd" >&2
    exit 1
  fi
done

# The manifest is a plain attrset, so `import` of the fetched file is the parse:
# nothing here reads Nix source by hand. It is on `main` rather than at the
# release tag, because a release's own tree still carries the empty stub.
manifest_json="$(
  nix eval --impure --json --expr \
    "import (builtins.fetchurl { url = \"https://raw.githubusercontent.com/$owner/$repo/main/tui/nix/manifest-tui.nix\"; })"
)"

manifest_tag="$(
  MANIFEST_JSON="$manifest_json" python3 - <<'PY' || exit 1
import json
import os

manifest = json.loads(os.environ["MANIFEST_JSON"])
if not manifest:
    raise SystemExit("the repository's tui/nix/manifest-tui.nix is empty: no client asset is published yet")
tags = {
    entry["piTui"]["url"].split("/download/")[1].split("/")[0] for entry in manifest.values()
}
if len(tags) != 1:
    raise SystemExit(f"the manifest's assets disagree about their release: {sorted(tags)}")
print(tags.pop())
PY
)"

if [ -z "$release_tag" ]; then
  release_tag="$manifest_tag"
elif [ "$release_tag" != "$manifest_tag" ]; then
  echo "the manifest on main describes $manifest_tag, not $release_tag: it is rewritten at each release, so an older release cannot be pinned from it" >&2
  exit 1
fi

release_json="$(curl -fsSL "https://api.github.com/repos/$owner/$repo/releases/tags/$release_tag")"

MANIFEST_JSON="$manifest_json" RELEASE_JSON="$release_json" python3 - "$pins_file" "$release_tag" <<'PY'
import base64
import hashlib
import json
import os
import re
import sys
import urllib.request
from pathlib import Path

pins_path = Path(sys.argv[1])
release_tag = sys.argv[2]
manifest = json.loads(os.environ["MANIFEST_JSON"])
release = json.loads(os.environ["RELEASE_JSON"])


def sha256_of(url):
    with urllib.request.urlopen(url) as response:
        return hashlib.sha256(response.read()).hexdigest()


assets = {asset["name"]: asset for asset in release.get("assets", [])}
per_system = {}
versions = set()
for system, entry in manifest.items():
    url = entry.get("piTui", {}).get("url")
    if not url:
        raise SystemExit(f"the manifest's {system} entry has no piTui")
    asset = url.rsplit("/", 1)[1]
    if f"/download/{release_tag}/" not in url:
        raise SystemExit(f"the manifest's {system} piTui is not an asset of {release_tag}: {url}")
    if asset not in assets:
        raise SystemExit(f"{release_tag} publishes no asset named {asset}")
    digest = sha256_of(url)
    sri = "sha256-" + base64.b64encode(bytes.fromhex(digest)).decode()
    if sri != entry["piTui"]["hash"]:
        raise SystemExit(f"{url}: sha256 {digest} does not match the manifest hash {entry['piTui']['hash']}")
    # GitHub's digest for that asset: the download is the bytes the release
    # published, not a same-named replacement.
    if assets[asset].get("digest") and assets[asset]["digest"].removeprefix("sha256:") != digest:
        raise SystemExit(f"{url}: sha256 {digest} does not match the release digest {assets[asset]['digest']}")
    per_system[system] = (asset, sri)
    versions.add(entry["piTui"].get("version") or "")

if "" in versions or len(versions) != 1:
    raise SystemExit(f"the manifest's client assets carry no single version: {sorted(versions)}")
version = versions.pop()

text = pins_path.read_text()
lines = [
    "  piTuiRelease = {",
    '    owner = "zeroqn";',
    '    repo = "pi";',
    f'    tag = "{release_tag}";',
    f'    version = "{version}";',
    "    systems = {",
]
for system, (asset, sri) in per_system.items():
    lines.extend([
        f"      {system} = {{",
        "        piTui = {",
        f'          asset = "{asset}";',
        f'          hash = "{sri}";',
        "        };",
        "      };",
    ])
lines.extend(["    };", "  };"])

updated, count = re.subn(r"  piTuiRelease = \{.*?\n  \};", "\n".join(lines), text, count=1, flags=re.S)
if count != 1:
    raise SystemExit("failed to replace piTuiRelease block; expected exactly one match")
pins_path.write_text(updated)

print("updated nix/pins.nix:")
print(f'  tag = "{release_tag}";')
print(f'  version = "{version}";')
for system, (asset, sri) in per_system.items():
    print(f'  {system}.piTui = "{asset}" {sri}')
PY

completed=1
echo "updated nix/pins.nix:"
echo "  piTuiRelease.tag = \"$release_tag\""
