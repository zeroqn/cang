#!/bin/sh
# Guest arm for tools/registry-cang-smoke. Reads the registry address cang handed
# over, exercises the contract a client sees, and prints `RESULT key=value` lines
# the host scores. Nothing here is read back off the guest's filesystem.
#
# SMOKE_ARM selects the run: "discover" (the five contract arms) or "off" (a
# launch that was told not to hand over a registry).
R="${CANG_REGISTRY_ADDR:-}"
T="${CANG_REGISTRY_TOKEN:-}"

echo "RESULT hostname=$(hostname)"
echo "RESULT addr=${R}"

echo "RESULT token_len=${#T}"
echo "RESULT token_label=${T%%.*}"

if [ "${SMOKE_ARM:-discover}" = "off" ]; then
  [ -z "$R" ] && echo "RESULT withheld=yes" || echo "RESULT withheld=no"
  exit 0
fi

[ -n "$R" ] || { echo "RESULT missing_addr=1"; exit 0; }

auth="Authorization: Bearer $T"
tmp="$(mktemp -d)"

# 1. discover, with the token cang minted for this guest's label.
code="$(curl -sS -D "$tmp/h1" -H "$auth" "$R/v1/discover" -o "$tmp/d1" -w '%{response_code}')"
echo "RESULT discover_rc=${code}"
echo "RESULT generation=$(sed -n 's/.*"generation":\([0-9]*\).*/\1p' "$tmp/d1" | head -1)"
echo "RESULT service_count=$(grep -o '"name"' "$tmp/d1" | wc -l | tr -d ' ')"

# The catalogue must carry this guest's service and must not carry one registered
# for another label.
echo "RESULT local_service=$(grep -c '"name":"foo"' "$tmp/d1" | tr -d ' ')"
echo "RESULT foreign_visible=$(grep -c '"name":"foreign"' "$tmp/d1" | tr -d ' ')"

# 2. dial the endpoint the catalogue named, not the DNS-SD name.
addr="$(sed -n 's/.*"addr":"\([^"]*\)".*/\1/p' "$tmp/d1" | head -1)"
port="$(sed -n 's/.*"port":\([0-9]*\).*/\1/p' "$tmp/d1" | head -1)"
echo "RESULT endpoint=${addr}:${port}"
# The body is recorded so a 401 or an empty catalogue is diagnosable from the
# evidence alone, without a second boot.
body="$(curl -sS -H "Authorization: Bearer $T" "$R/v1/discover")"
echo "RESULT discover_body=$(printf '%s' "$body" | head -c 200)"
body="$(curl -fsS -m 5 "http://$addr:$port/" 2>&1)"
echo "RESULT call_body=${body}"

# 3. an unauthenticated ask is refused, not filtered.
echo "RESULT unauth_rc=$(curl -sS "$R/v1/discover" -o "$tmp/d3" -w '%{response_code}')"

# 4. a conditional ask against the generation in hand is free. `foo` and
# `foreign` renew every ten seconds and every renewal bumps the generation, so a
# ask that lands across one legitimately gets a fresh body: re-ask back to back
# with the ETag the last answer carried, rather than reporting the renewal as a
# broken 304.
etag="$(sed -n 's/^[Ee][Tt][Aa][Gg]:[[:space:]]*//p' "$tmp/h1" | tr -d '\r' | head -1)"
echo "RESULT etag=${etag}"
attempt=0
code=0
while [ "$attempt" -lt 5 ]; do
  attempt=$((attempt + 1))
  code="$(curl -sS -o /dev/null -D "$tmp/h4" -w '%{response_code}' -H "$auth" \
    -H "If-None-Match: $etag" "$R/v1/discover")"
  [ "$code" = 304 ] && break
  etag="$(sed -n 's/^[Ee][Tt][Aa][Gg]:[[:space:]]*//p' "$tmp/h4" | tr -d '\r' | head -1)"
done
echo "RESULT conditional_rc=${code}"
echo "RESULT conditional_attempts=${attempt}"

# 5. a lease nobody renews disappears. `expiring` is registered (ttl 240s, no
# keepalive) before the boot, so the TTL has to outlive the boot for the probe to
# see it at all; it then watches it go within the reaper interval.
seen="$(grep -c '"name":"expiring"' "$tmp/d1" | tr -d ' ')"
echo "RESULT expiring_seen=${seen}"
if [ "${seen:-0}" -gt 0 ]; then
  start="$(date +%s)"
  gone=no
  while [ $(( $(date +%s) - start )) -lt 240 ]; do
    n="$(curl -sS -H "$auth" "$R/v1/discover" | grep -c '"name":"expiring"' | tr -d ' ')"
    if [ "${n:-1}" = 0 ]; then gone=yes; break; fi
    sleep 2
  done
  echo "RESULT expiry_gone=${gone}"
  echo "RESULT expiry_elapsed_s=$(( $(date +%s) - start ))"
fi
exit 0
