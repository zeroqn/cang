#!/usr/bin/env bash
# Live smoke for the host-side service registry (`cang registry`).
#
# The unit tests cover the router, the lease table, the token and the config. They
# cannot cover what actually bit this feature on its first live run: the address a
# guest must dial is the host's default-route gateway, the daemon has to compile
# its seccomp policy before Landlock closes /nix/store, and a lease expires in a
# real guest rather than in a fake clock. Each of those is an arm here.
#
# Two boots, plus host-side arms around them:
#   A  `cang registry serve` starts, reports the address a guest will see, and a
#      service registered for one label is visible to that guest and not to a
#      service registered for another.
#   B  the guest's `CANG_REGISTRY_ADDR` equals the address `cang registry status`
#      prints - the hand-over and the advertisement cannot drift apart.
#   C  discover, dial the *discovered* endpoint, unauthenticated 401, conditional
#      304, and a lease nobody renews disappearing - all from inside the guest.
#   D  after `cang registry stop`, a launch with `--registry off` hands over
#      nothing and says so.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tool_dir="$repo_root/tools/registry-cang-smoke"
cang_bin="${CANG_BIN:-}"
guest_init="${CANG_GUEST_INIT:-}"
container_ref=""
out_dir=""
mem_gib=4
timeout_seconds=600

die() { echo "FATAL: $*" >&2; exit 1; }
say() { echo "== $*"; }

usage() {
  cat <<'USAGE'
Usage: registry-smoke.sh [OPTIONS]

Boots a guest with the service registry wired up and scores the contract a client
sees through it: discovery, dialling what was discovered, the label boundary, an
unauthenticated refusal, a conditional fetch, and a lease expiring. Then boots
one more with --registry off and checks that a launch says it has no registry.

Options:
  --cang <path>         cang binary, wrapper script, or package prefix
                        (default: $CANG_BIN or nix build .#cang)
  --guest-init <path>   cang-guest-init to run (default: .#cang-musl's)
  --container <path>    OCI archive to import, or an already-imported image reference
                        (default: localhost/cang:latest must be imported)
  --out-dir <path>      output root (default: .smoke/registry-cang/<ts>)
  --mem <gib>           guest memory (default: 4)
  --timeout <secs>      per-VM timeout (default: 600)
  -h, --help            show this help

Prerequisites: /dev/kvm, nix, and python3 (the smoke's stub service is a
few lines of python). Each missing prerequisite is a hard failure naming what is
missing, never a silent skip.
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --cang) cang_bin="${2:?missing value for --cang}"; shift 2 ;;
    --guest-init) guest_init="${2:?missing value for --guest-init}"; shift 2 ;;
    --container) container_ref="${2:?missing value for --container}"; shift 2 ;;
    --out-dir) out_dir="${2:?missing value for --out-dir}"; shift 2 ;;
    --mem) mem_gib="${2:?missing value for --mem}"; shift 2 ;;
    --timeout) timeout_seconds="${2:?missing value for --timeout}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

[ -z "$out_dir" ] && out_dir="$repo_root/.smoke/registry-cang/$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$out_dir/logs" "$out_dir/roots"

root_build() { # root_build <attr> -> the store path, rooted in the output directory
  local attr="$1" name="${1//\//-}" path log
  log="$out_dir/logs/resolve-$name.log"
  if path="$(nix build "$repo_root#$attr" -o "$out_dir/roots/$name" --print-out-paths 2>"$log")"; then
    printf '%s\n' "$path"
  else
    printf 'could not build %s#%s (nix output: %s)\n' "$repo_root" "$attr" "$log" >&2
  fi
}

[ -n "$cang_bin" ] || cang_bin="$(root_build cang)"
[ -n "$cang_bin" ] || die "could not resolve a cang binary; pass --cang <path> or set CANG_BIN"
if [ -d "$cang_bin" ]; then
  [ -x "$cang_bin/bin/cang" ] || die "$cang_bin is neither a cang binary nor a package prefix"
  cang_bin="$cang_bin/bin/cang"
fi
[ -x "$cang_bin" ] || die "cang is not executable: $cang_bin"

if [ -z "$guest_init" ]; then
  musl="$(root_build cang-musl)"
  [ -n "$musl" ] && [ -x "$musl/bin/cang-guest-init" ] && guest_init="$musl/bin/cang-guest-init"
fi
[ -z "$guest_init" ] || [ -x "$guest_init" ] || die "guest-init not executable: $guest_init"

# An unrooted store path is a race with the next GC, and this run is two boots
# long (the same reason tools/nix-lower-cang-smoke roots everything it builds).
if [ -z "$container_ref" ]; then
  container_ref="$(root_build container)"
  [ -n "$container_ref" ] || die "could not build $repo_root#container; pass --container <archive>"
fi

# A run builds a task root image (tens of GB) and cang's shared image store and
# btrfs snapshot cache beside it. Running out of space half way leaves both
# behind and reports a failure that is not cang's.
min_free_gb="${CANG_SMOKE_MIN_FREE_GB:-20}"
free_gb="$(df -Pk "$out_dir" | awk 'NR==2 {print int($4/1048576)}')"
[ "${free_gb:-0}" -ge "$min_free_gb" ] ||
  die "$out_dir has ${free_gb}GB free; this smoke needs about ${min_free_gb}GB (override with CANG_SMOKE_MIN_FREE_GB)"

[ -e /dev/kvm ] || die "/dev/kvm is not accessible"
command -v script >/dev/null 2>&1 || die "script(1) is not on PATH (util-linux)"
command -v python3 >/dev/null 2>&1 || die "python3 is not on PATH (the stub service is python)"

mkdir -p "$out_dir/config/cang"

image_in_store() { # image_in_store <reference>
  local ref="$1"
  env XDG_CONFIG_HOME="$out_dir/config" XDG_STATE_HOME="$out_dir/state" \
    "$cang_bin" images list 2>/dev/null |
    awk -v ref="$ref" '
      NR == 1 { next }
      {
        row = $1 ":" $2
        if ($2 == "<none>" || $2 == "<unknown>") row = $1
        if (row == ref || $1 == ref) found = 1
        else if (ref ~ /^sha256:/ && substr(ref, 8, 12) == $3) found = 1
        else if (ref ~ /@sha256:/) {
          split(ref, parts, "@")
          if ($1 == parts[1] && substr(parts[2], 8, 12) == $3) found = 1
        }
      }
      END { exit(found ? 0 : 1) }
    '
}

if [ -n "$container_ref" ] && [ -f "$container_ref" ]; then
  say "importing image archive $container_ref"
  env XDG_CONFIG_HOME="$out_dir/config" XDG_STATE_HOME="$out_dir/state" \
    "$cang_bin" images import "$container_ref" --name localhost/cang:latest \
    >"$out_dir/logs/images-import.log" 2>&1 || {
    cat "$out_dir/logs/images-import.log" >&2
    die "cang images import failed (log: $out_dir/logs/images-import.log)"
  }
  container_ref="localhost/cang:latest"
elif [ -n "$container_ref" ]; then
  image_in_store "$container_ref" || die "image $container_ref is not in cang's shared image store"
else
  container_ref="localhost/cang:latest"
  image_in_store "$container_ref" || die "no --container given and $container_ref is not imported;
       import it first: cang images import \$(nix build $repo_root#container --no-link --print-out-paths) --name localhost/cang:latest"
fi

cat > "$out_dir/config/cang/cang.toml" <<EOF
[state]
location = "$out_dir/state"

[task-rootfs]
backend = "btrfs-snapshot"

[registry]
bind = "127.0.0.1"
port = 47311
EOF

export XDG_CONFIG_HOME="$out_dir/config"
export XDG_STATE_HOME="$out_dir/state"

# ---- the stub service -----------------------------------------------------
# A service has to exist outside every guest for the arms to mean anything. It
# serves one endpoint and keeps its lease alive by re-registering, which is the
# contract's whole keepalive story (ticket 05: renewal *is* a re-PUT).
cat > "$out_dir/foo.py" <<'PY'
import json, os, signal, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import Request, urlopen

CFG = {"registry": os.environ["REGISTRY"], "name": os.environ.get("NAME", "foo"),
       "guest": os.environ["GUEST"], "port": int(os.environ.get("PORT", "18090")),
       "ttl": int(os.environ.get("TTL", "30")), "once": os.environ.get("ONCE") == "1"}

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        body = ("%s:ok\n" % CFG["name"]).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

def register():
    # `addr` is omitted on purpose: the registrant cannot know the host's
    # default-route gateway, so the daemon substitutes the dialable address.
    body = json.dumps({"name": CFG["name"], "guest": CFG["guest"],
                       "endpoints": [{"port": CFG["port"], "proto": "tcp"}],
                       "txt": {"smoke": "registry"}, "ttl_secs": CFG["ttl"]}).encode()
    req = Request(CFG["registry"] + "/v1/register", data=body,
                  headers={"Content-Type": "application/json"}, method="PUT")
    with urlopen(req, timeout=5) as r:
        return r.status

def keepalive():
    while True:
        try:
            register()
        except Exception as exc:
            print("renew failed: %s" % exc, flush=True)
        time.sleep(10)

print("stub %s registering for %s (ttl %ds, once=%s)" % (CFG["name"], CFG["guest"], CFG["ttl"], CFG["once"]), flush=True)
print("register: %s" % register(), flush=True)
if not CFG["once"]:
    threading.Thread(target=keepalive, daemon=True).start()
    ThreadingHTTPServer(("127.0.0.1", CFG["port"]), H).serve_forever()
PY

registry_url="http://127.0.0.1:47311"
start_foo() { # start_foo <name> <guest-label> <port> <ttl> <once>
  REGISTRY="$registry_url" NAME="$1" GUEST="$2" PORT="$3" TTL="$4" ONCE="$5" \
    python3 "$out_dir/foo.py" >"$out_dir/logs/foo-$1.log" 2>&1 &
  echo $!
}
stop_pid() { # stop_pid <pid>
  [ -n "${1:-}" ] || return 0
  kill "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

# ---- boot ----------------------------------------------------------------
probe_b64="$(base64 -w0 "$tool_dir/smoke/run-guest-registry.sh")"
run_boot() { # run_boot <label> <guest-arm> [cang args...]
  local label="$1" arm="$2" ws rc
  shift 2
  # The guest hostname is `cang-<slug>` and the slug is this directory's basename,
  # so the label the services register for has to be predictable BEFORE the boot.
  ws="$out_dir/arms/ws"
  rm -rf "$out_dir/$label"
  mkdir -p "$ws"

  local args=(--mem "$mem_gib" --seccomp=off --landlock=off --root)
  [ -n "$guest_init" ] && args+=(--guest-init "$guest_init")
  while [ "$#" -gt 0 ]; do args+=("$1"); shift; done
  # `%q` so the joined command survives script(1)'s `-c` string unsplit.
  args+=(-- sh -c "$(printf %q "echo $probe_b64 | base64 -d > /tmp/probe.sh; SMOKE_ARM=$arm sh /tmp/probe.sh")")

  say "boot $label (registry arm: $arm)"
  if ( cd "$ws" && env CANG_IMAGE="$container_ref" \
        timeout "$timeout_seconds" script -q -e -c "$cang_bin ${args[*]}" /dev/null ) \
      >"$out_dir/logs/cang-$label.console" 2>&1; then
    rc=0
  else
    rc=$?
  fi
  echo "$rc" > "$out_dir/logs/$label.rc"
  say "vm exit ($label): $rc (console: $out_dir/logs/cang-$label.console)"
}

value() { # value <label> <key>
  sed 's/\x1b\[[0-9;?]*[a-zA-Z]/ /g' "$out_dir/logs/cang-$1.console" 2>/dev/null |
    tr -d '\r' | grep -m1 "^RESULT $2=" | sed "s|^RESULT $2=||" || true
}
arm_rc() { cat "$out_dir/logs/$1.rc" 2>/dev/null || echo 1; }

fail=0
require() { # require <name> <ok 0|1> <desc> [detail]
  if [ "$2" -eq 0 ]; then
    echo "PASS  $1 ($3)"
  else
    echo "FAIL  $1 ($3)${4:+ -> $4}"
    fail=1
  fi
}

# ---- clean slate, then serve ---------------------------------------------
"$cang_bin" registry stop >"$out_dir/logs/stop-initial.log" 2>&1 || true
"$cang_bin" registry status >"$out_dir/logs/status-initial.log" 2>&1 || true
regdir="$(python3 -c 'import tempfile,os;print(os.path.join(tempfile.gettempdir(),"cang-%d"%os.getuid(),"registry"))')"
echo "REGISTRY_STATUS_DIR=$regdir" >>"$out_dir/logs/status-initial.log"
"$cang_bin" registry status >>"$out_dir/logs/status-initial.log" 2>&1 || true
require host-initially-absent \
  "$(grep -q 'not running' "$out_dir/logs/status-initial.log" && echo 0 || echo 1)" \
  "the smoke starts from no registry" "$(cat "$out_dir/logs/status-initial.log")"

say "starting the registry"
setsid "$cang_bin" registry serve >"$out_dir/logs/registry-serve.log" 2>&1 &
serve_pid=$!
for _ in $(seq 1 40); do
  "$cang_bin" registry status >"$out_dir/logs/status-serving.log" 2>&1 || true
  grep -q '^registry: running' "$out_dir/logs/status-serving.log" 2>/dev/null && break
  sleep 0.25
done
status_running="$(grep -q '^registry: running' "$out_dir/logs/status-serving.log" && echo 0 || echo 1)"
require host-serve-running "$status_running" \
  "cang registry serve is up and status reports it" "$(cat "$out_dir/logs/status-serving.log")"
# The address the daemon advertises is the one a guest must dial. Cross-checking
# the guest's environment against it is arm B, below.
status_guest_addr="$(sed -n 's/^[[:space:]]*guests use:[[:space:]]*//p' "$out_dir/logs/status-serving.log" | head -1)"

say "registering the services"
foo_pid="$(start_foo foo cang-ws 18090 30 0)"
expiring_pid="$(start_foo expiring cang-ws 18091 240 1)"
foreign_pid="$(start_foo foreign cang-someone-else 18092 30 0)"
sleep 3
for log in foo-foo foo-expiring foo-foreign; do
  require "host-registered-${log#foo-}" \
    "$(grep -q 'register: 200' "$out_dir/logs/$log.log" && echo 0 || echo 1)" \
    "${log#foo-} registered through the daemon" "$(head -2 "$out_dir/logs/$log.log" | tr '\n' ' ')"
done

# A daemon the smoke did not start (another state root's, or a leftover) can
# hold the port and answer everything while this run's `cang registry status`
# still says "running" - the guest then gets 401s from a foreign secret and the
# run reads as a contract failure. Assert the port is ours before trusting it.
listener_pid="$(ss -ltnp 2>/dev/null | awk '/:47311 / {print $NF}' | sed -n 's/.*pid=\([0-9]*\).*/\1/p' | head -1)"
status_pid="$(sed -n 's/^[[:space:]]*pid:[[:space:]]*//p' "$out_dir/logs/status-serving.log" | head -1)"
require host-serve-owns-port "$([ -n "$listener_pid" ] && [ -n "$status_pid" ] && [ "$listener_pid" = "$status_pid" ] && echo 0 || echo 1)" \
  "the process holding 47311 is the one this run started" "listener=$listener_pid status=$status_pid"

# ---- the same token from the host ----------------------------------------
# If the daemon's in-memory secret ever differs from the file a launch mints
# from, every guest is 401 and the guest arm alone would not say which side is
# wrong. This arm asks the daemon directly, with a token minted here.
host_token_script="$out_dir/mint-token.py"
cat >"$host_token_script" <<'PY'
import hashlib, hmac, os, sys, tempfile, urllib.request, urllib.error
secret_dir = os.path.join(tempfile.gettempdir(), "cang-%d" % os.getuid(), "registry")
# The file this run's app dir owns, not "whichever secret is in the directory":
# a machine can hold records for several state roots at once.
key = hashlib.sha256(sys.argv[3].encode()).hexdigest()
path = os.path.join(secret_dir, key + ".secret")
try:
    secret = open(path, "rb").read().strip()
except FileNotFoundError:
    sys.exit("no registry secret at %s (keys in %s: %s)" % (path, secret_dir, sorted(os.listdir(secret_dir))))
label = sys.argv[1]
token = label + "." + hmac.new(secret, label.encode(), hashlib.sha256).hexdigest()
req = urllib.request.Request(sys.argv[2] + "/v1/discover", headers={"Authorization": "Bearer " + token})
try:
    with urllib.request.urlopen(req, timeout=5) as response:
        print("status=%d" % response.status)
except urllib.error.HTTPError as excluded:
    print("status=%d" % excluded.code)
PY
host_token_out="$(python3 "$host_token_script" cang-ws "http://127.0.0.1:47311" "$out_dir/state/cang" 2>&1 || true)"
require host-token-accepted "$(printf '%s' "$host_token_out" | grep -q 'status=200' && echo 0 || echo 1)" \
  "the daemon accepts a token minted from the secret a launch would mint from" "$host_token_out"

# ---- boot 1: the contract, from inside the guest -------------------------
run_boot boot-contract discover --registry auto
require contract-vm-exit "$([ "$(arm_rc boot-contract)" = 0 ] && echo 0 || echo 1)" \
  "the launch with --registry auto ran to completion" \
  "exit $(arm_rc boot-contract), $out_dir/logs/cang-boot-contract.console"

guest_addr="$(value boot-contract addr)"
require guest-has-address "$([ -n "$guest_addr" ] && echo 0 || echo 1)" \
  "the guest carries CANG_REGISTRY_ADDR" "'$guest_addr'"
require guest-address-is-advertised \
  "$([ -n "$guest_addr" ] && [ -n "$status_guest_addr" ] && [ "$guest_addr" = "$status_guest_addr" ] && echo 0 || echo 1)" \
  "the address handed over is the one the daemon advertises" \
  "guest '$guest_addr' vs status '$status_guest_addr'"
require guest-discover "$([ "$(value boot-contract discover_rc)" = 200 ] && echo 0 || echo 1)" \
  "discover answered 200" "rc $(value boot-contract discover_rc)"
require guest-sees-own-service "$([ "$(value boot-contract local_service)" -gt 0 ] 2>/dev/null && echo 0 || echo 1)" \
  "the guest sees the service registered for its label" "count $(value boot-contract local_service)"
require guest-does-not-see-foreign "$([ "$(value boot-contract foreign_visible)" = 0 ] && echo 0 || echo 1)" \
  "a service registered for another label is invisible" "count $(value boot-contract foreign_visible)"
require guest-calls-discovered-endpoint \
  "$(printf '%s' "$(value boot-contract call_body)" | grep -q ':ok' && echo 0 || echo 1)" \
  "the guest dialled the endpoint the catalogue named" \
  "$(value boot-contract endpoint) -> $(value boot-contract call_body)"
require guest-unauthenticated-refused "$([ "$(value boot-contract unauth_rc)" = 401 ] && echo 0 || echo 1)" \
  "an unauthenticated discover is refused, not filtered" "rc $(value boot-contract unauth_rc)"
require guest-conditional-304 "$([ "$(value boot-contract conditional_rc)" = 304 ] && echo 0 || echo 1)" \
  "a conditional discover against the held generation is free" "rc $(value boot-contract conditional_rc)"
require guest-lease-expires \
  "$([ "$(value boot-contract expiry_gone)" = yes ] && echo 0 || echo 1)" \
  "a lease nobody renews disappears" \
  "seen=$(value boot-contract expiring_seen) gone=$(value boot-contract expiry_gone) after $(value boot-contract expiry_elapsed_s)s"

# ---- A stopped registry is a missing catalogue, said plainly -------------
"$cang_bin" registry status >"$out_dir/logs/status-before-stop.log" 2>&1 || true
"$cang_bin" registry stop >"$out_dir/logs/stop.log" 2>&1 || true
"$cang_bin" registry status >"$out_dir/logs/status-stopped.log" 2>&1 || true
require host-stop \
  "$(grep -q 'not running' "$out_dir/logs/status-stopped.log" && echo 0 || echo 1)" \
  "cang registry stop ends the daemon" "$(cat "$out_dir/logs/stop.log") $(cat "$out_dir/logs/status-stopped.log")"
port_open="$( (exec 3<>/dev/tcp/127.0.0.1/47311) 2>/dev/null && echo yes || echo no )"
require host-port-closed "$([ "$port_open" = no ] && echo 0 || echo 1)" \
  "the stopped daemon left nothing listening on 47311" "port 47311 open=$port_open"

run_boot boot-off off --registry off
require off-vm-exit "$([ "$(arm_rc boot-off)" = 0 ] && echo 0 || echo 1)" \
  "the launch with --registry off ran to completion" \
  "exit $(arm_rc boot-off), $out_dir/logs/cang-boot-off.console"
require off-withholds-address "$([ "$(value boot-off withheld)" = yes ] && echo 0 || echo 1)" \
  "--registry off hands the guest no address" "'$(value boot-off addr)'"

# ---- cleanup (never leave a daemon or a stub behind) ---------------------
stop_pid "$foo_pid"
stop_pid "$expiring_pid"
stop_pid "$foreign_pid"
kill "$serve_pid" 2>/dev/null || true
"$cang_bin" registry stop >/dev/null 2>&1 || true

# The task root image, shared image store and snapshot cache are tens of GB
# each; a passing run keeps the evidence and gives the disk back. A failing run
# keeps everything, because that is what gets investigated.
if [ "$fail" -eq 0 ] && [ "${CANG_SMOKE_KEEP_STATE:-0}" != 1 ]; then
  "$cang_bin" unshare -- rm -rf "$out_dir/state" "$out_dir/arms" 2>/dev/null || true
  rm -rf "$out_dir/boot-contract" "$out_dir/boot-off" 2>/dev/null || true
  echo "  reclaim: cang unshare -- rm -rf $out_dir"
fi

echo
if [ "$fail" -eq 0 ]; then
  echo "registry smoke: PASS (evidence: $out_dir)"
else
  echo "registry smoke: FAIL (evidence: $out_dir)" >&2
  exit 1
fi
