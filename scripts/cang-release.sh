#!/bin/bash
# cang release driver: the phases of docs/maintenance.md's "cang release scheme"
# as one command, so a release cannot skip a step or guess a value.
#
# The asset SRIs are never computed locally. Which patchelf normalizes a release
# asset depends on the host's flake registry (patchelf 0.18 moved where
# --set-interpreter places .interp), so a locally normalized asset is a different
# byte stream from CI's and a pin cut from it silently misses - v0.15.1 shipped
# that way. The driver takes the SRIs from the cang CI run that built the same
# source instead: a branch push publishes the alpha assets (byte-identical to the
# versioned ones, only the upload names differ), and their `.sha256` files are
# what the tag push publishes.
#
# One release publishes two assets and one pin carries both: the host `cang` ELF
# and the workspace relay's host half `relay-pump` (cang-relay-pump-*), which
# `.#cang-prebuilt` fetches instead of compiling it from this tree.
#
#   scripts/cang-release.sh plan   <version>
#   scripts/cang-release.sh all    <version>   gates, bump, pin, tag, verify
#   scripts/cang-release.sh gate               the static gates a release passes
#   scripts/cang-release.sh bump   <version>   version + cargoDeps hash + commit
#   scripts/cang-release.sh pin    <version>   SRIs from CI's alpha assets + commit
#   scripts/cang-release.sh push               push main, wait for its CI run
#   scripts/cang-release.sh tag    <version>   tag HEAD, push it, wait for its run
#   scripts/cang-release.sh verify <version>   published asset == pin, prebuilt runs
#   scripts/cang-release.sh status <sha> [branch]
#                                              report one CI run (branch: main)
#   scripts/cang-release.sh wait   <sha> [branch]
#                                              block until that CI run succeeds
#
# Environment:
#   CANG_RELEASE_SKIP_GATES=1   skip fmt/clippy/deny/test (already run)
#   CANG_RELEASE_SMOKE_OK=1     acknowledge the live GPU smokes after a
#                               deps/libkrun or deps/libkrunfw move
#   CANG_RELEASE_SKIP_REGISTRY_SMOKE=1  skip the service-registry smoke the driver
#                               runs when the registry surface moved
#   CANG_RELEASE_SKIP_NIX_LOWER_SMOKE=1  skip the block-lower smoke the driver
#                               otherwise runs itself when that surface moved
#   CANG_RELEASE_SMOKE_DIR=<dir>  output root for that smoke (default
#                               <repo>/.smoke/nix-lower-release); it must be on a
#                               btrfs filesystem
#   CANG_RELEASE_ASSUME_YES=1   do not ask before pushing
#   CANG_RELEASE_CI_TIMEOUT     seconds to wait for one CI run (default 2400)
#   CANG_RELEASE_CI_POLL        seconds between polls (default 20)
#   CANG_RELEASE_SLUG           owner/repo override when origin is not GitHub
#   GITHUB_TOKEN / GH_TOKEN     raise the unauthenticated API rate limit
set -euo pipefail

self="${BASH_SOURCE[0]}"
repo_root="$(cd "$(dirname "$self")/.." && pwd)"
cd "$repo_root"

die() {
  printf 'cang-release: %s\n' "$*" >&2
  exit 1
}

say() {
  printf 'cang-release: %s\n' "$*"
}

usage() {
  awk 'NR > 1 { if ($0 !~ /^#/) exit; sub(/^# ?/, ""); print }' "$self"
}

# Recipes run outside `nix develop` (and `just` itself is only on that PATH), so
# re-enter the devshell rather than failing on a missing cargo.
if ! command -v cargo >/dev/null 2>&1 && [ -z "${CANG_RELEASE_NO_REEXEC-}" ]; then
  export CANG_DISABLE_AUTO_FISH=1 CANG_RELEASE_NO_REEXEC=1
  exec nix develop --command "$self" "$@"
fi

for cmd in cargo curl git jq nix python3; do
  command -v "$cmd" >/dev/null 2>&1 || die "missing required command: $cmd"
done

workflow="Publish release binaries"

origin_url="$(git remote get-url origin 2>/dev/null || true)"
slug="${CANG_RELEASE_SLUG:-}"
if [ -z "$slug" ]; then
  case "$origin_url" in
    *github.com*) slug="$(printf '%s' "$origin_url" | sed -E 's#^.*[:/]([^/:]+/[^/:]+?)(\.git)?$#\1#')" ;;
  esac
fi
if ! printf '%s' "$slug" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$'; then
  die "cannot derive owner/repo from origin url '$origin_url'; set CANG_RELEASE_SLUG=owner/repo"
fi

asset_arch() {
  case "$(uname -m)" in
    x86_64) printf 'x86_64' ;;
    aarch64 | arm64) printf 'aarch64' ;;
    *) die "unsupported architecture: $(uname -m)" ;;
  esac
}

workspace_version() {
  python3 - "$repo_root/Cargo.toml" <<'PY'
import re
import sys

text = open(sys.argv[1]).read()
match = re.search(r'\[workspace\.package\]\n(?:.*\n)*?version = "([^"]+)"', text)
if match is None:
    raise SystemExit("failed to read [workspace.package] version from Cargo.toml")
print(match.group(1))
PY
}

pinned_tag() {
  nix eval --raw --impure --expr "(import $repo_root/nix/pins.nix).cangPrebuiltRelease.tag"
}

# `systems."x86_64-linux".hash` needs the quotes: an unquoted dashed attribute
# name parses as subtraction.
pinned_sri() {
  nix eval --raw --impure --expr "(import $repo_root/nix/pins.nix).cangPrebuiltRelease.systems.\"$(asset_system)\".hash"
}

# A pin carries the cang ELF and the workspace relay's host half together: one
# release publishes both, and .#cang-prebuilt fetches both.
pinned_pump_sri() {
  nix eval --raw --impure --expr "(import $repo_root/nix/pins.nix).cangPrebuiltRelease.systems.\"$(asset_system)\".relayPumpHash"
}

# Asset names as publish_release.yml writes them: a branch push publishes the
# unversioned pair on the rolling `alpha` prerelease, a tag push the versioned
# pair on its own release.
cang_asset_name() {
  printf 'cang-%s-unknown-linux-gnu' "$(asset_arch)"
}

relay_pump_asset_name() {
  printf 'cang-relay-pump-%s-unknown-linux-gnu' "$(asset_arch)"
}

versioned_cang_asset_name() {
  printf 'cang-v%s-%s-unknown-linux-gnu' "$1" "$(asset_arch)"
}

versioned_relay_pump_asset_name() {
  printf 'cang-relay-pump-v%s-%s-unknown-linux-gnu' "$1" "$(asset_arch)"
}

asset_system() {
  case "$(asset_arch)" in
    x86_64) printf 'x86_64-linux' ;;
    aarch64) printf 'aarch64-linux' ;;
  esac
}

gh_api() {
  local token="${GITHUB_TOKEN:-${GH_TOKEN-}}"
  if [ -n "$token" ]; then
    curl -fsSL -H "Authorization: Bearer $token" -H 'Accept: application/vnd.github+json' \
      "https://api.github.com$1"
  else
    curl -fsSL -H 'Accept: application/vnd.github+json' "https://api.github.com$1"
  fi
}

# Read the `.sha256` a CI run published for one asset, as an SRI. The rolling
# `alpha` release is rewritten by every main push, so only read it once the run
# for the revision under test has finished - and read it a few times before
# giving up, because the read can race the release update.
release_asset_sri() {
  local tag="$1" asset="$2"
  local url payload code hex attempt
  url="https://github.com/$slug/releases/download/$tag/$asset.sha256"
  for attempt in 1 2 3 4 5; do
    payload="$(curl -sSL -w $'\n%{http_code}' "$url" 2>/dev/null || true)"
    code="${payload##*$'\n'}"
    hex="$(printf '%s\n' "$payload" | awk 'NR == 1 {print $1}')"
    if [ "$code" = 200 ] && [ "${#hex}" -eq 64 ]; then
      case "$hex" in
        *[!0-9a-f]*) ;;
        *) nix hash convert --hash-algo sha256 --to sri "$hex" && return 0 ;;
      esac
    fi
    say "$asset.sha256 fetch returned HTTP $code, retrying ($attempt/5): $url"
    sleep 10
  done
  die "could not read $url (last HTTP $code)"
}

run_for() {
  local sha
  sha="$(git rev-parse --verify "$1^{commit}")"
  gh_api "/repos/$slug/actions/runs?head_sha=$sha&per_page=50" |
    jq -r --arg branch "$2" --arg workflow "$workflow" '
      [.workflow_runs[]
        | select(.name == $workflow)
        | select(.head_branch == $branch)]
      | sort_by(.created_at)
      | last
      | .id // empty'
}

wait_run() {
  local sha="$1" branch="$2" label="$3"
  local deadline=$((SECONDS + ${CANG_RELEASE_CI_TIMEOUT:-2400}))
  local poll="${CANG_RELEASE_CI_POLL:-20}"
  local id status conclusion
  while :; do
    id="$(run_for "$sha" "$branch")"
    if [ -n "$id" ]; then
      read -r status conclusion < <(gh_api "/repos/$slug/actions/runs/$id" |
        jq -r '"\(.status) \(.conclusion // "-")"')
      if [ "$status" = completed ]; then
        [ "$conclusion" = success ] ||
          die "CI $label run $id concluded $conclusion: https://github.com/$slug/actions/runs/$id"
        say "CI $label run $id succeeded"
        return 0
      fi
      say "waiting for CI $label run $id ($status)"
    else
      say "waiting for the CI $label run of $(printf '%.12s' "$sha") to appear"
    fi
    [ "$SECONDS" -lt "$deadline" ] ||
      die "timed out after ${CANG_RELEASE_CI_TIMEOUT:-2400}s waiting for the CI $label run of $sha"
    sleep "$poll"
  done
}

# The vendored lock records the workspace-member versions, so a version bump
# invalidates cargoDeps.hash; take the value out of the build's own mismatch.
set_cargo_deps_hash() {
  python3 - "$repo_root/nix/pkgs/cang-rust.nix" "$1" <<'PY'
import re
import sys

path, value = sys.argv[1], sys.argv[2]
text = open(path).read()
replacement = "hash = pkgs.lib.fakeHash;" if value == "fake" else f'hash = "{value}";'
marker = "cargoDeps = pkgs.rustPlatform.fetchCargoVendor {"
start = text.index(marker)
end = text.index("};", start)
block, count = re.subn(r"hash = (?:pkgs\.lib\.fakeHash|\"[^\"]*\");", replacement, text[start:end], count=1)
if count != 1:
    raise SystemExit("failed to locate the cang cargoDeps hash in nix/pkgs/cang-rust.nix")
open(path, "w").write(text[:start] + block + text[end:])
PY
}

set_workspace_version() {
  python3 - "$repo_root/Cargo.toml" "$1" <<'PY'
import re
import sys

path, version = sys.argv[1], sys.argv[2]
text = open(path).read()
match = re.search(r'(\[workspace\.package\]\n(?:.*\n)*?version = ")[^"]+(")', text)
if match is None:
    raise SystemExit("failed to locate [workspace.package] version in Cargo.toml")
open(path, "w").write(text[: match.start()] + match.group(1) + version + match.group(2) + text[match.end() :])
PY
}

require_clean_tree() {
  git diff --quiet && git diff --cached --quiet || die "worktree is dirty; commit or stash first"
}

require_version_arg() {
  case "${1-}" in
    '') die "missing release version (for example: 0.15.2)" ;;
    *[!0-9.]* | .* | *. | *..*) die "unsupported release version: $1" ;;
  esac
  [ "$(printf '%s' "$1" | awk -F. '{print NF}')" -eq 3 ] ||
    die "release versions are three-part (Cargo rejects four): $1"
}

confirm() {
  [ "${CANG_RELEASE_ASSUME_YES:-0}" = 1 ] && return 0
  [ -t 0 ] || return 0
  local answer
  read -r -p "$1 [y/N] " answer
  case "$answer" in
    y | Y | yes | YES) return 0 ;;
    *) die "aborted" ;;
  esac
}

gate() {
  if [ "${CANG_RELEASE_SKIP_GATES:-0}" = 1 ]; then
    say "skipping gates (CANG_RELEASE_SKIP_GATES=1)"
    return 0
  fi
  say "gate: cargo fmt --check"
  cargo fmt --check
  say "gate: cargo clippy --all-targets --all-features -- -D warnings"
  cargo clippy --all-targets --all-features -- -D warnings
  say "gate: cargo deny check"
  cargo deny check
  say "gate: cargo test"
  cargo test
}

# Live smokes. The /nix block-lower smoke is cheap (four boots) and gates the
# surfaces it covers, so the driver runs it itself; the GPU smokes are 25-40
# minute jobs, so a move in the libkrun or libkrunfw pins asks for the
# acknowledgement rather than pretending to run them.
require_smoke_ack() {
  local previous
  previous="$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || true)"
  [ -n "$previous" ] || return 0

  # The block lower's host half, its guest half, the lost-page check and the
  # smoke that scores them.
  if ! git diff --quiet "$previous" HEAD -- \
    crates/cang-guest-init \
    crates/cang/src/runtime/launch/components/persistent_disks \
    crates/cang/src/runtime/launch/components/disk \
    tools/nix-lower-cang-smoke; then
    if [ "${CANG_RELEASE_SKIP_NIX_LOWER_SMOKE:-0}" = 1 ]; then
      say "/nix lower surface moved since $previous, block-lower smoke skipped on request"
    else
      # The smoke's output root must be on btrfs (cang's only task-rootfs
      # backend keeps its image cache on the state root), and the repo checkout
      # need not be.
      local out
      out="${CANG_RELEASE_SMOKE_DIR:-$repo_root/.smoke/nix-lower-release}/$(git rev-parse --short HEAD)"
      say "/nix lower surface moved since $previous: running tools/nix-lower-cang-smoke"
      # A lost page is the runtime's descriptor handling, not this change; it is
      # recorded as KNOWN so that defect cannot block a release forever.
      # Import its own image from the flake: cang's shared image store need not
      # already hold one, and the smoke is hermetic when it imports `.#container`.
      # Root both the image and the smoke's own builds: this gate runs several
      # boots, and a store GC in between must not pull them out from under it.
      local container
      mkdir -p "$(dirname "$out")"
      container="$(nix build "$repo_root#container" -o "$(dirname "$out")/container.tgz" --print-out-paths)" ||
        die "could not build .#container for the block-lower smoke"
      CANG_LENIENT_NIX_LOWER_LOSS=1 \
        "$repo_root/tools/nix-lower-cang-smoke/nix-lower-smoke.sh" \
        --container "$container" \
        --out-dir "$out" >&2 ||
        die "tools/nix-lower-cang-smoke failed (evidence: $out); a FAIL here is cang's own side, not the known kernel loss"
      say "block-lower smoke passed (evidence: $out)"
    fi
  fi

  # The service registry's host half, its contract docs and the smoke that scores
  # them: a green unit suite says nothing about the address a guest must dial, the
  # daemon's Landlock/seccomp ordering, or a lease expiring on a real clock.
  if ! git diff --quiet "$previous" HEAD -- \
    crates/cang/src/runtime/registry \
    crates/cang/assets/registry-guide.md \
    crates/cang/assets/seccomp/registry.json \
    tools/registry-cang-smoke; then
    if [ "${CANG_RELEASE_SKIP_REGISTRY_SMOKE:-0}" = 1 ]; then
      say "registry surface moved since $previous, registry smoke skipped on request"
    else
      local out
      out="${CANG_RELEASE_SMOKE_DIR:-$repo_root/.smoke/nix-lower-release}/$(git rev-parse --short HEAD)-registry"
      say "registry surface moved since $previous: running tools/registry-cang-smoke"
      mkdir -p "$(dirname "$out")"
      local container
      container="$(nix build "$repo_root#container" -o "$(dirname "$out")/container.tgz" --print-out-paths)" ||
        die "could not build .#container for the registry smoke"
      "$repo_root/tools/registry-cang-smoke/registry-smoke.sh" \
        --container "$container" \
        --out-dir "$out" >&2 ||
        die "tools/registry-cang-smoke failed (evidence: $out)"
      say "registry smoke passed (evidence: $out)"
    fi
  fi

  if git diff --quiet "$previous" HEAD -- deps/libkrun deps/libkrunfw; then
    return 0
  fi
  [ "${CANG_RELEASE_SMOKE_OK:-0}" = 1 ] ||
    die "deps/libkrun or deps/libkrunfw moved since $previous: run tools/chromium-cang-smoke, tools/virglrenderer-cang-smoke and tools/zg-vulkan-cang-smoke (the zg + qwen3-embedding-0.6b on the guest Vulkan device), then re-run with CANG_RELEASE_SMOKE_OK=1"
  say "deps/libkrun/libkrunfw moved since $previous, live GPU smokes acknowledged (chromium, virglrenderer, zg-vulkan)"
}

# The tag gate in publish_release.yml refuses a tagged release while the
# libkrunfw pin is a rolling one.
require_permanent_libkrunfw_pin() {
  local tag
  tag="$(nix eval --raw --impure --expr "(import $repo_root/nix/pins.nix).libkrunfwRelease.tag")"
  # The fork publishes one permanent line per kernel branch - v<version>-cang.<n>
  # for the newest kernel and v<version>-cang-lts.<n> for the LTS one - and a
  # rolling cang-<sha> prerelease for every branch push, which its CI prunes.
  if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-cang(-lts)?\.[0-9]+$ ]]; then
    die "libkrunfwRelease.tag is rolling ($tag); publish a permanent v<version>-cang.<n> or v<version>-cang-lts.<n> fork release and re-pin first"
  fi
}

cmd_plan() {
  require_version_arg "${1-}"
  local version="$1" current tag_sha_lookalike
  current="$(workspace_version)"
  say "cang release plan for v$version (current workspace version: $current)"
  cat <<PLAN
  phase 1  gates      cargo fmt --check, clippy -D warnings, cargo deny check, cargo test
  phase 2  bump       Cargo.toml + Cargo.lock workspace members -> $version,
                      cargoDeps.hash from the fakeHash build, commit
  phase 3  push       git push origin main, wait for the "$workflow" run
  phase 4  pin        SRIs = CI's alpha asset .sha256 files (cang and cang-relay-pump)
                      for phase 3's revision, scripts/update-cang-prebuilt.sh
                      --tag v$version --hash <cang-sri> --pump-hash <pump-sri>, commit
  phase 5  push       git push origin main, wait for the pin commit's run and
                      re-check both alpha .sha256 files against the pin
  phase 6  tag        git tag v$version on the pin commit, git push origin v$version,
                      wait for the tag run
  phase 7  verify     the published cang-v$version-$(asset_arch)-unknown-linux-gnu and
                      cang-relay-pump-v$version-$(asset_arch)-unknown-linux-gnu .sha256
                      files == pin, scripts/update-cang-prebuilt.sh --tag v$version is a
                      no-op, nix build .#cang-prebuilt reports $version from \`cang
                      --version\` and from the pinned helper's \`relay-pump --version\`
PLAN
  if git rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
    say "note: tag v$version already exists locally"
  fi
}

cmd_bump() {
  local version="$1" current got
  require_version_arg "$version"
  require_clean_tree
  current="$(workspace_version)"
  [ "$current" != "$version" ] || die "workspace version is already $version"

  say "bump: workspace version $current -> $version"
  set_workspace_version "$version"
  cargo update -w >/dev/null

  say "bump: cargoDeps.hash from the fakeHash build"
  set_cargo_deps_hash fake
  got="$(nix build .#cang --no-link 2>&1 |
    grep -o 'got: *sha256-[A-Za-z0-9+/=]*' | head -1 | sed 's/got: *//')" || true
  [ -n "$got" ] ||
    die "the fakeHash build reported no hash mismatch; the version bump may not have invalidated cargoDeps (see nix/pkgs/cang-rust.nix)"
  set_cargo_deps_hash "$got"
  say "bump: cargoDeps.hash = $got"

  say "bump: rebuilding .#cang with the new hash"
  nix build .#cang --no-link >/dev/null

  git add Cargo.toml Cargo.lock nix/pkgs/cang-rust.nix
  git commit -q -m "cang: bump the version to $version"
  say "bump: committed $(git rev-parse --short HEAD)"
}

cmd_push() {
  timeout 300 git push origin main </dev/null >&2
  wait_run "$(git rev-parse HEAD)" main "branch ($(git rev-parse --short HEAD))"
}

cmd_pin() {
  local version="$1" sri pump_sri
  require_version_arg "$version"
  require_clean_tree
  sri="$(release_asset_sri alpha "$(cang_asset_name)")"
  pump_sri="$(release_asset_sri alpha "$(relay_pump_asset_name)")"
  say "pin: CI alpha asset SRIs = $sri (cang), $pump_sri (relay-pump)"
  ./scripts/update-cang-prebuilt.sh --tag "v$version" \
    --hash "$sri" --pump-hash "$pump_sri" >/dev/null
  [ "$(pinned_tag)" = "v$version" ] || die "pins.nix was not updated to v$version"
  [ "$(pinned_sri)" = "$sri" ] || die "pins.nix does not carry the cang asset $sri"
  [ "$(pinned_pump_sri)" = "$pump_sri" ] || die "pins.nix does not carry the relay-pump asset $pump_sri"
  git add nix/pins.nix
  git commit -q -m "pins: pin the cang v$version prebuilt at the CI-published bytes"
  say "pin: committed $(git rev-parse --short HEAD)"
}

cmd_tag() {
  local version="$1"
  require_version_arg "$version"
  require_clean_tree
  # The live smokes gate the tag, not just `all`. `push` and `pin` legitimately run
  # without them - they publish alpha assets nothing consumes - but the tag is the
  # release, and a phased cut (bump, push, pin, tag) used to reach it without ever
  # asking for the smokes a deps/libkrun or deps/libkrunfw move demands. v0.27.0 was
  # published that way: the smokes passed when run afterwards, but the driver would
  # have let a failing set through.
  require_smoke_ack
  git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "tag v$version already exists"
  [ "$(pinned_tag)" = "v$version" ] ||
    die "nix/pins.nix does not pin v$version yet; run the pin phase first"
  git tag "v$version"
  timeout 300 git push origin "v$version" </dev/null >&2
  wait_run "$(git rev-parse HEAD)" "v$version" "tag"
}

cmd_status() {
  local sha="${1-}" branch="${2:-main}" id
  [ -n "$sha" ] || die "missing commit sha"
  id="$(run_for "$sha" "$branch")"
  [ -n "$id" ] || die "no \"$workflow\" run for $sha on $branch"
  gh_api "/repos/$slug/actions/runs/$id" |
    jq -r '"run \(.id) \(.status) \(.conclusion // "-") \(.html_url)"'
}

cmd_wait() {
  local sha="${1-}" branch="${2:-main}"
  [ -n "$sha" ] || die "missing commit sha"
  wait_run "$(git rev-parse --verify "$sha^{commit}")" "$branch" "$branch"
}

cmd_verify() {
  local version="$1"
  local pin_sri pin_hex published_hex
  local pump_pin_sri pump_pin_hex pump_published_hex
  local target output helper_target pump_output
  require_version_arg "$version"

  pin_sri="$(pinned_sri)"
  pin_hex="$(nix hash convert --to base16 "$pin_sri")"
  published_hex="$(nix hash convert --to base16 "$(release_asset_sri "v$version" "$(versioned_cang_asset_name "$version")")")"
  [ "$pin_hex" = "$published_hex" ] ||
    die "cang pin $pin_hex != published $published_hex"

  pump_pin_sri="$(pinned_pump_sri)"
  pump_pin_hex="$(nix hash convert --to base16 "$pump_pin_sri")"
  pump_published_hex="$(nix hash convert --to base16 "$(release_asset_sri "v$version" "$(versioned_relay_pump_asset_name "$version")")")"
  [ "$pump_pin_hex" = "$pump_published_hex" ] ||
    die "relay-pump pin $pump_pin_hex != published $pump_published_hex"

  say "verify: re-deriving the pin from the published assets"
  ./scripts/update-cang-prebuilt.sh --tag "v$version" >/dev/null
  git diff --exit-code -- nix/pins.nix >/dev/null ||
    die "nix/pins.nix does not match the published v$version assets; the pin is stale or an asset was rebuilt"

  say "verify: nix build .#cang-prebuilt"
  target="$(nix build .#cang-prebuilt -o "$repo_root/result-cang-prebuilt-release" --print-out-paths)"
  output="$("$target/bin/cang" --version)"
  [ "$output" = "cang $version" ] || die "the prebuilt reports '$output'"

  # The workspace relay's host half has to be the release asset, not a build from
  # this tree's source: publishing it is the whole point.
  helper_target="$(readlink -f "$target/libexec/cang-helpers/relay-pump")"
  case "$helper_target" in
    *"-cang-relay-pump-$version-prebuilt-v$version/bin/relay-pump") ;;
    *) die "the prebuilt's relay-pump is not the pinned v$version asset: $helper_target" ;;
  esac
  pump_output="$("$target/libexec/cang-helpers/relay-pump" --version)"
  [ "$pump_output" = "relay-pump $version" ] || die "the prebuilt's relay-pump reports '$pump_output'"

  say "verify: v$version is published and pinned (cang $published_hex, relay-pump $pump_published_hex)"
}

cmd_all() {
  local version="$1" hash_after pump_after attempt converged
  require_version_arg "$version"
  cmd_plan "$version"
  require_clean_tree
  require_smoke_ack
  require_permanent_libkrunfw_pin
  [ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "releases are cut from main"
  git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "tag v$version already exists"

  gate
  confirm "cut and publish v$version?"

  cmd_bump "$version"
  cmd_push
  say "CI built $(release_asset_sri alpha "$(cang_asset_name)") (cang) and $(release_asset_sri alpha "$(relay_pump_asset_name)") (relay-pump) for $(git rev-parse --short HEAD)"

  cmd_pin "$version"
  # The pin commit is itself a new push, so its own CI run has to reproduce the
  # pinned bytes before the tag can name them - and each re-pin is another push.
  # Every revision is measured against the pin it carries, never against a
  # previous hash, and the loop is bounded.
  converged=0
  attempt=0
  while [ "$attempt" -lt 3 ]; do
    attempt=$((attempt + 1))
    cmd_push
    hash_after="$(release_asset_sri alpha "$(cang_asset_name)")"
    pump_after="$(release_asset_sri alpha "$(relay_pump_asset_name)")"
    if [ "$hash_after" = "$(pinned_sri)" ] && [ "$pump_after" = "$(pinned_pump_sri)" ]; then
      converged=1
      break
    fi
    say "CI built $hash_after / $pump_after for the pin commit; re-pinning to that"
    cmd_pin "$version"
  done
  [ "$converged" = 1 ] ||
    die "the asset hashes still move after $attempt pin commits; the build is not reproducible"

  cmd_tag "$version"
  cmd_verify "$version"
}

command="${1-}"
[ "$#" -gt 0 ] && shift

case "$command" in
  plan) cmd_plan "${1-}" ;;
  gate) gate ;;
  bump) cmd_bump "${1-}" ;;
  pin) cmd_pin "${1-}" ;;
  push) require_clean_tree && cmd_push ;;
  tag) cmd_tag "${1-}" ;;
  verify) cmd_verify "${1-}" ;;
  status) cmd_status "${1-}" "${2-}" ;;
  wait) cmd_wait "${1-}" "${2-}" ;;
  all) cmd_all "${1-}" ;;
  -h | --help | help | '') usage ;;
  *) usage >&2; die "unknown command: $command" ;;
esac
