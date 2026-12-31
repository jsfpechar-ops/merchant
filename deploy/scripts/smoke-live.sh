#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  API_URL=https://api-staging.example.invalid \
  COLLECTOR_URL=https://collector-staging.example.invalid \
  CDN_URL=https://cdn-staging.example.invalid \
  SMOKE_SHOP_ID=<synthetic-shop-id> \
  deploy/scripts/smoke-live.sh

API_URL and COLLECTOR_URL are required. CDN_URL and SMOKE_SHOP_ID must be set together.
SMOKE_ORIGIN optionally overrides the CORS origin (default: https://shop.example.invalid).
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

fetch() {
  local url=$1
  local headers=$2
  local body=$3
  shift 3
  curl -fsS --max-time 10 -D "$headers" -o "$body" -w '%{http_code}' "$@" "$url"
}

get_200() {
  local label=$1
  local url=$2
  local headers=$3
  local body=$4
  local status
  if ! status=$(fetch "$url" "$headers" "$body"); then
    fail "$label request failed: $url"
  fi
  [[ "$status" == 200 ]] || fail "$label returned HTTP $status; expected 200"
  printf 'OK: %s returned HTTP 200\n' "$label"
}

require_header() {
  local headers=$1
  local name=$2
  local label=$3
  grep -iqE "^${name}:[[:space:]]*[^[:space:]]" "$headers" || \
    fail "$label is missing the $name header"
}

valid_version_json() {
  local body=$1
  local compact string number value pair
  compact=$(tr -d '[:space:]' < "$body")
  string='"([^"\\]|\\.)*"'
  number='-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?'
  value="($string|$number|true|false|null)"
  pair="$string:$value"
  [[ "$compact" =~ ^\{$pair(,$pair)*\}$ ]]
}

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

tmp_dir=$(mktemp -d)
trap 'rm -rf "$tmp_dir"' EXIT

get_200 'API health' "$API_URL/healthz" "$tmp_dir/api-health.headers" "$tmp_dir/api-health.body"
get_200 'API readiness' "$API_URL/readyz" "$tmp_dir/api-ready.headers" "$tmp_dir/api-ready.body"
get_200 'API llms.txt' "$API_URL/llms.txt" "$tmp_dir/llms.headers" "$tmp_dir/llms.body"
grep -q '# merchant' "$tmp_dir/llms.body" || fail 'API llms.txt does not contain # merchant'
printf 'OK: API llms.txt contains the required heading\n'

get_200 'API login' "$API_URL/login" "$tmp_dir/login.headers" "$tmp_dir/login.body"
require_header "$tmp_dir/login.headers" 'Strict-Transport-Security' 'API login'
require_header "$tmp_dir/login.headers" 'Content-Security-Policy' 'API login'
grep -iqE '^X-Content-Type-Options:[[:space:]]*nosniff[[:space:]]*$' "$tmp_dir/login.headers" || \
  fail 'API login is missing X-Content-Type-Options: nosniff'
printf 'OK: API login security headers\n'

get_200 'collector health' "$COLLECTOR_URL/healthz" \
  "$tmp_dir/collector-health.headers" "$tmp_dir/collector-health.body"

if ! status=$(fetch "$COLLECTOR_URL/v1/e" "$tmp_dir/cors.headers" "$tmp_dir/cors.body" \
  -X OPTIONS \
  -H "Origin: $SMOKE_ORIGIN" \
  -H 'Access-Control-Request-Method: POST'); then
  fail 'collector CORS preflight request failed'
fi
[[ "$status" == 204 || "$status" == 200 ]] || \
  fail "collector CORS preflight returned HTTP $status; expected 204 or 200"
require_header "$tmp_dir/cors.headers" 'Access-Control-Allow-Origin' 'collector CORS preflight'
printf 'OK: collector CORS preflight returned HTTP %s with an allow-origin header\n' "$status"

if ! status=$(curl -sS --max-time 10 \
  -D "$tmp_dir/malformed.headers" \
  -o "$tmp_dir/malformed.body" \
  -w '%{http_code}' \
  -X POST \
  -H 'Content-Type: application/json' \
  --data-binary '{}' \
  "$COLLECTOR_URL/v1/e"); then
  fail 'collector malformed-event request failed'
fi
[[ "$status" == 400 ]] || \
  fail "collector malformed event returned HTTP $status; expected 400"
printf 'OK: collector rejected a malformed event with HTTP 400; no synthetic event was accepted\n'

if [[ -n "${CDN_URL:-}" ]]; then
  version_url="$CDN_URL/v/${SMOKE_SHOP_ID}.json"
  get_200 'CDN version document' "$version_url" "$tmp_dir/cdn.headers" "$tmp_dir/cdn.body"
  require_header "$tmp_dir/cdn.headers" 'Cache-Control' 'CDN version document'
  valid_version_json "$tmp_dir/cdn.body" || \
    fail 'CDN version document is not a valid flat JSON object'
  grep -Eq '"version"[[:space:]]*:[[:space:]]*[0-9]+' "$tmp_dir/cdn.body" || \
    fail 'CDN version document has no numeric version field'
  grep -Eq '"kill"[[:space:]]*:[[:space:]]*(true|false)([[:space:]]*[,}])' "$tmp_dir/cdn.body" || \
    fail 'CDN version document has no boolean kill field'
  printf 'OK: CDN cache control and version/kill JSON fields\n'
fi

printf 'Live smoke passed; no valid synthetic events were submitted\n'
