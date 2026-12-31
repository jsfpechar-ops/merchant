#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  API_URL=https://api-staging.example.invalid \
  COLLECTOR_URL=https://collector-staging.example.invalid \
  CDN_URL=https://cdn-staging.example.invalid \
  SMOKE_SHOP_ID=<synthetic-numeric-shop-id> \
  SINK_HEALTH_URL=http://127.0.0.1:8083 \
  deploy/scripts/smoke-live.sh

Environment:
  API_URL, COLLECTOR_URL       required; HTTPS only
  CDN_URL, SMOKE_SHOP_ID       optional pair; HTTPS URL and numeric shop id, set together
  SMOKE_ORIGIN                 optional CORS origin, HTTPS only (default https://shop.example.invalid)
  SINK_HEALTH_URL              optional event-sink probe; https://... or http://127.0.0.1:PORT or
                               http://localhost:PORT (loopback only, never a non-loopback http URL)

The script submits no valid synthetic events. Its only POST carries an empty object, which must be
rejected with HTTP 400.
EOF
}

fail() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

require_https() {
  local label=$1
  local url=$2
  [[ "$url" == https://* ]] || fail "$label must use HTTPS"
}

request() {
  local url=$1
  local headers=$2
  local body=$3
  shift 3
  curl -sS --max-time 10 -D "$headers" -o "$body" -w '%{http_code}' "$@" "$url"
}

expect_status() {
  local label=$1
  local expected=$2
  local url=$3
  local headers=$4
  local body=$5
  local status
  if ! status=$(request "$url" "$headers" "$body"); then
    fail "$label request failed"
  fi
  [[ "$status" == "$expected" ]] || fail "$label returned HTTP $status; expected $expected"
  printf 'OK: %s returned HTTP %s\n' "$label" "$expected"
}

require_header() {
  local headers=$1
  local name=$2
  local label=$3
  grep -iqE "^${name}:[[:space:]]*[^[:space:]]" "$headers" || \
    fail "$label is missing the $name header"
}

compact_body() {
  tr -d '[:space:]' < "$1"
}

is_flat_json_object() {
  local compact string number value pair
  compact=$(compact_body "$1")
  string='"([^"\\]|\\.)*"'
  number='-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?'
  value="($string|$number|true|false|null)"
  pair="$string:$value"
  [[ "$compact" =~ ^\{$pair(,$pair)*\}$ ]]
}

is_loopback_or_https() {
  local url=$1
  [[ "$url" == https://* ]] && return 0
  [[ "$url" =~ ^http://(127\.0\.0\.1|localhost):[0-9]{1,5}(/[^[:space:]]*)?$ ]]
}

if [[ "${1:-}" == -h || "${1:-}" == --help ]]; then
  usage
  exit 0
fi
if [[ $# -gt 0 ]]; then
  usage >&2
  fail "unexpected argument: $1"
fi

if [[ -z "${API_URL:-}" || -z "${COLLECTOR_URL:-}" ]]; then
  usage >&2
  fail 'API_URL and COLLECTOR_URL are required'
fi

[[ -n "${CDN_URL:-}" || -z "${SMOKE_SHOP_ID:-}" ]] || \
  fail 'CDN_URL is required when SMOKE_SHOP_ID is set'
[[ -z "${CDN_URL:-}" || -n "${SMOKE_SHOP_ID:-}" ]] || \
  fail 'SMOKE_SHOP_ID is required when CDN_URL is set'

command -v curl >/dev/null 2>&1 || fail 'curl is required'
require_https API_URL "$API_URL"
require_https COLLECTOR_URL "$COLLECTOR_URL"
API_URL=${API_URL%/}
COLLECTOR_URL=${COLLECTOR_URL%/}
SMOKE_ORIGIN=${SMOKE_ORIGIN:-https://shop.example.invalid}
require_https SMOKE_ORIGIN "$SMOKE_ORIGIN"

if [[ -n "${CDN_URL:-}" ]]; then
  require_https CDN_URL "$CDN_URL"
  CDN_URL=${CDN_URL%/}
  [[ "$SMOKE_SHOP_ID" =~ ^[0-9]+$ ]] || fail 'SMOKE_SHOP_ID must be numeric'
fi

if [[ -n "${SINK_HEALTH_URL:-}" ]]; then
  is_loopback_or_https "$SINK_HEALTH_URL" || \
    fail 'SINK_HEALTH_URL must be https:// or a loopback http://127.0.0.1:PORT or http://localhost:PORT URL'
  SINK_HEALTH_URL=${SINK_HEALTH_URL%/}
fi

tmp_dir=$(mktemp -d)
trap 'rm -rf -- "$tmp_dir"' EXIT

expect_status 'API health' 200 "$API_URL/healthz" \
  "$tmp_dir/api-health.headers" "$tmp_dir/api-health.body"
expect_status 'API readiness' 200 "$API_URL/readyz" \
  "$tmp_dir/api-ready.headers" "$tmp_dir/api-ready.body"

expect_status 'API llms.txt' 200 "$API_URL/llms.txt" \
  "$tmp_dir/llms.headers" "$tmp_dir/llms.body"
grep -Fq '# merchant' "$tmp_dir/llms.body" || fail 'API llms.txt does not contain # merchant'
printf 'OK: API llms.txt contains the required heading\n'

expect_status 'API login' 200 "$API_URL/login" \
  "$tmp_dir/login.headers" "$tmp_dir/login.body"
require_header "$tmp_dir/login.headers" 'Strict-Transport-Security' 'API login'
require_header "$tmp_dir/login.headers" 'Content-Security-Policy' 'API login'
grep -iqE '^X-Content-Type-Options:[[:space:]]*nosniff[[:space:]]*$' "$tmp_dir/login.headers" || \
  fail 'API login is missing X-Content-Type-Options: nosniff'
printf 'OK: API login security headers\n'

expect_status 'collector health' 200 "$COLLECTOR_URL/healthz" \
  "$tmp_dir/collector-health.headers" "$tmp_dir/collector-health.body"

expect_status 'collector readiness' 200 "$COLLECTOR_URL/readyz" \
  "$tmp_dir/collector-ready.headers" "$tmp_dir/collector-ready.body"
is_flat_json_object "$tmp_dir/collector-ready.body" || \
  fail 'collector readiness is not a valid flat JSON object'
ready_compact=$(compact_body "$tmp_dir/collector-ready.body")
[[ "$ready_compact" == *'"status":"ready"'* ]] || \
  fail 'collector readiness does not report "status":"ready"'
[[ "$ready_compact" == *'"nats_connected":true'* ]] || \
  fail 'collector readiness does not report "nats_connected":true'
printf 'OK: collector readiness reports ready with NATS connected\n'

if ! status=$(request "$COLLECTOR_URL/v1/e" "$tmp_dir/cors.headers" "$tmp_dir/cors.body" \
  -X OPTIONS \
  -H "Origin: $SMOKE_ORIGIN" \
  -H 'Access-Control-Request-Method: POST'); then
  fail 'collector CORS preflight request failed'
fi
[[ "$status" == 204 || "$status" == 200 ]] || \
  fail "collector CORS preflight returned HTTP $status; expected 204 or 200"
require_header "$tmp_dir/cors.headers" 'Access-Control-Allow-Origin' 'collector CORS preflight'
printf 'OK: collector CORS preflight returned HTTP %s with an allow-origin header\n' "$status"

if ! status=$(request "$COLLECTOR_URL/v1/e" "$tmp_dir/malformed.headers" "$tmp_dir/malformed.body" \
  -X POST \
  -H 'Content-Type: application/json' \
  --data-binary '{}'); then
  fail 'collector malformed-event request failed'
fi
[[ "$status" == 400 ]] || \
  fail "collector malformed event returned HTTP $status; expected 400"
printf 'OK: collector rejected a malformed event with HTTP 400; no synthetic event was accepted\n'

if [[ -n "${CDN_URL:-}" ]]; then
  expect_status 'CDN version document' 200 "$CDN_URL/v/${SMOKE_SHOP_ID}.json" \
    "$tmp_dir/cdn.headers" "$tmp_dir/cdn.body"
  require_header "$tmp_dir/cdn.headers" 'Cache-Control' 'CDN version document'
  is_flat_json_object "$tmp_dir/cdn.body" || \
    fail 'CDN version document is not a valid flat JSON object'
  cdn_compact=$(compact_body "$tmp_dir/cdn.body")
  version_pattern='"version":(0|[1-9][0-9]*)[,}]'
  kill_pattern='"kill":(true|false)[,}]'
  [[ "$cdn_compact" =~ $version_pattern ]] || \
    fail 'CDN version document has no numeric version field'
  [[ "$cdn_compact" =~ $kill_pattern ]] || \
    fail 'CDN version document has no boolean kill field'
  printf 'OK: CDN cache control and version/kill JSON fields\n'
fi

if [[ -n "${SINK_HEALTH_URL:-}" ]]; then
  expect_status 'event-sink liveness' 200 "$SINK_HEALTH_URL/healthz" \
    "$tmp_dir/sink-health.headers" "$tmp_dir/sink-health.body"
  [[ "$(compact_body "$tmp_dir/sink-health.body")" == '{"status":"ok"}' ]] || \
    fail 'event-sink liveness body is not {"status":"ok"}'
  expect_status 'event-sink readiness' 200 "$SINK_HEALTH_URL/readyz" \
    "$tmp_dir/sink-ready.headers" "$tmp_dir/sink-ready.body"
  [[ "$(compact_body "$tmp_dir/sink-ready.body")" == '{"status":"ready"}' ]] || \
    fail 'event-sink readiness body is not {"status":"ready"}'
  printf 'OK: event-sink probe reports live and ready\n'
fi

printf 'Live smoke passed; no valid synthetic events were submitted\n'
