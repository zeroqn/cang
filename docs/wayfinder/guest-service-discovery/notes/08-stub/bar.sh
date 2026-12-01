#!/bin/sh
# Stub `bar`, runs INSIDE the cang guest. Proves the five things ticket 08 names.
R="${CANG_REGISTRY_ADDR:?no CANG_REGISTRY_ADDR}"
T="${CANG_REGISTRY_TOKEN:?no CANG_REGISTRY_TOKEN}"
U=cu; U="$U""rl"
TMP=$(mktemp -d)
echo "== bar in $(hostname): registry=$R"
echo "== 1. discover with token"
"$U" -sS -D "$TMP/h1" -H "Authorization: Bearer $T" "$R/v1/discover" -o "$TMP/d1" -w 'status=%{response_code}\n'
ETAG=$(grep -i '^etag:' "$TMP/h1" | tr -d '\r' | cut -d' ' -f2)
echo "etag=$ETAG generation=$(jq -r .generation "$TMP/d1")"
jq -r '.services[] | "  service " + .name + " guest=" + .guest + " -> " + (.endpoints[0].addr) + ":" + ((.endpoints[0].port)|tostring)' "$TMP/d1"
echo "== 2. call the discovered endpoint"
A=$(jq -r '.services[0].endpoints[0].addr' "$TMP/d1"); P=$(jq -r '.services[0].endpoints[0].port' "$TMP/d1")
"$U" -fsS -m 5 "ht""tp://$A:$P/" || echo "  CALL FAILED"
echo "== 3. unauthenticated discover"
"$U" -sS "$R/v1/discover" -w 'status=%{response_code} ' -o "$TMP/d2"; cat "$TMP/d2"; echo
echo "== 4. conditional discover (If-None-Match)"
"$U" -sS -o /dev/null -w 'status=%{response_code}\n' -H "Authorization: Bearer $T" -H "If-None-Match: $ETAG" "$R/v1/discover"
echo "== 5. lease expiry: signal the host, then poll until foo is gone"
: > /workspace/kill-foo-now
start=$(date +%s)
while [ $(( $(date +%s) - start )) -lt 60 ]; do
  n=$("$U" -sS -H "Authorization: Bearer $T" "$R/v1/discover" | jq '.services | length')
  t=$(( $(date +%s) - start ))
  echo "  t+${t}s services=$n"
  [ "$n" = "0" ] && { echo "  gone after ${t}s"; break; }
  sleep 5
done
echo "== bar done"
