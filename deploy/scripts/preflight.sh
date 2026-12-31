#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$ROOT_DIR"

usage() {
  cat <<'EOF'
Usage:
  deploy/scripts/preflight.sh --static-only
  deploy/scripts/preflight.sh --env staging [--strict-secrets] [--live]
  deploy/scripts/preflight.sh --env prod    [--strict-secrets] [--live]

Static checks need no cloud credentials and run in CI (deploy-lint). --env adds per-environment
checks. Values of credentials are never printed.
EOF
}

fail() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

static_only=false
environment=
strict_secrets=false
live=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --static-only)
      static_only=true
      ;;
    --env)
      [[ $# -ge 2 ]] || { usage >&2; fail '--env requires staging or prod'; }
      environment=$2
      shift
      ;;
    --env=*)
      environment=${1#*=}
      ;;
    --strict-secrets)
      strict_secrets=true
      ;;
    --live)
      live=true
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      fail "unknown argument: $1"
      ;;
  esac
  shift
done

if [[ "$static_only" == true ]]; then
  [[ -z "$environment" && "$strict_secrets" == false && "$live" == false ]] || {
    usage >&2
    fail '--static-only cannot be combined with --env, --strict-secrets, or --live'
  }
else
  [[ "$environment" == staging || "$environment" == prod ]] || {
    usage >&2
    fail 'select --static-only or --env staging|prod'
  }
fi

if ingress_matches=$(grep -rnE '(0\.){3}0/0|:{2}/0' deploy/tofu/); then
  printf 'ERROR: forbidden all-address ingress found at:\n%s\n' \
    "$(cut -d: -f1,2 <<< "$ingress_matches")" >&2
  exit 1
else
  grep_status=$?
  [[ $grep_status -eq 1 ]] || fail 'could not scan deploy/tofu/ for public ingress'
fi
printf 'OK: no all-address IPv4 or IPv6 ingress in OpenTofu configuration\n'

app_vars=deploy/ansible/group_vars/all/app.yml
[[ -f "$app_vars" ]] || fail "missing $app_vars"

if grep -Eq '^[[:space:]]*sc_enable_live_decision:[[:space:]]*false[[:space:]]*(#.*)?$' "$app_vars"; then
  printf 'OK: Phase 2 live decisions are disabled\n'
elif grep -Eq '^[[:space:]]*sc_enable_live_decision:[[:space:]]*true[[:space:]]*(#.*)?$' "$app_vars"; then
  printf 'NOTICE: Phase 2 live decisions are intentionally enabled; verify the 150 ms fallback and Valkey capacity\n'
else
  fail "$app_vars must set sc_enable_live_decision to true or false"
fi

if grep -Eq '^[[:space:]]*sc_deploy_mode:[[:space:]]*separate[[:space:]]*(#.*)?$' "$app_vars"; then
  printf 'OK: sc_deploy_mode is separate (four per-role containers; rollback target)\n'
elif grep -Eq '^[[:space:]]*sc_deploy_mode:[[:space:]]*combined[[:space:]]*(#.*)?$' "$app_vars"; then
  printf 'NOTICE: sc_deploy_mode is combined (single merchant container); the separate topology is the rollback target\n'
else
  fail "$app_vars must set sc_deploy_mode to separate or combined"
fi

combined_block=$(awk '/^sc_combined_service:/{in_block=1; next} in_block && /^[^[:space:]#]/{in_block=0} in_block' "$app_vars")
[[ -n "$combined_block" ]] || fail "$app_vars is missing the sc_combined_service block"
if grep -Eq '^[[:space:]]*-[[:space:]]*(MIGRATION_DATABASE_URL|VALKEY_URL)[[:space:]]*$' <<< "$combined_block"; then
  fail "sc_combined_service.env must not include MIGRATION_DATABASE_URL or VALKEY_URL"
fi
printf 'OK: sc_combined_service.env excludes MIGRATION_DATABASE_URL and VALKEY_URL\n'

merchant_dockerfile=deploy/docker/Dockerfile.merchant
[[ -f "$merchant_dockerfile" ]] || fail "missing $merchant_dockerfile"
grep -Eq '^USER 10001:10001[[:space:]]*$' "$merchant_dockerfile" || \
  fail "$merchant_dockerfile must run as USER 10001:10001"
grep -Eq 'APP_ENV=production' "$merchant_dockerfile" || \
  fail "$merchant_dockerfile must set APP_ENV=production"
if grep -Eiq '(PASSWORD|SECRET|TOKEN|API_KEY|_KEY)=' "$merchant_dockerfile"; then
  fail "$merchant_dockerfile must not hardcode secrets in ENV or ARG values"
fi
printf 'OK: merchant image runs as 10001:10001 with APP_ENV=production and no hardcoded secrets\n'

[[ -d deploy/secrets ]] || fail 'missing deploy/secrets/ directory'
plaintext_secrets=$(find deploy/secrets -maxdepth 1 -type f -name '*.yaml' \
  ! -name 'example.yaml' ! -name '*.enc.yaml' -print | sort)
if [[ -n "$plaintext_secrets" ]]; then
  printf 'ERROR: plaintext secret files are not allowed:\n%s\n' "$plaintext_secrets" >&2
  exit 1
fi
printf 'OK: no plaintext environment secret YAML files\n'

bash -n deploy/scripts/preflight.sh deploy/scripts/smoke-live.sh
printf 'OK: deployment script syntax\n'

if command -v ansible-playbook >/dev/null 2>&1; then
  ansible-playbook --syntax-check \
    -i deploy/ansible/inventory.example.ini \
    deploy/ansible/playbook.yml
  printf 'OK: Ansible playbook syntax\n'
else
  printf 'NOTICE: ansible-playbook is not installed; playbook syntax check skipped\n'
fi

if [[ "$static_only" == true ]]; then
  printf 'Static preflight passed\n'
  exit 0
fi

tfvars="deploy/tofu/environments/${environment}.tfvars"
[[ -f "$tfvars" ]] || fail "missing $tfvars"
if replacement_lines=$(grep -n 'REPLACE_ME' "$tfvars"); then
  printf 'ERROR: unresolved REPLACE_ME values in %s on line(s): %s\n' "$tfvars" \
    "$(cut -d: -f1 <<< "$replacement_lines" | paste -sd, -)" >&2
  exit 1
else
  grep_status=$?
  [[ $grep_status -eq 1 ]] || fail "could not read $tfvars"
fi
printf 'OK: %s has no unresolved placeholders\n' "$tfvars"

if [[ "$live" == true ]]; then
  [[ -f deploy/tofu/backend.hcl ]] || fail 'missing deploy/tofu/backend.hcl required by --live'
  missing_variables=()
  [[ -n "${HCLOUD_TOKEN:-}" ]] || missing_variables+=(HCLOUD_TOKEN)
  [[ -n "${CLOUDFLARE_API_TOKEN:-}" ]] || missing_variables+=(CLOUDFLARE_API_TOKEN)
  if [[ ${#missing_variables[@]} -gt 0 ]]; then
    fail "missing required environment variables: ${missing_variables[*]}"
  fi
  printf 'OK: live backend and required cloud credential variables are present\n'
fi

if [[ "$strict_secrets" == true ]]; then
  encrypted_secrets="deploy/secrets/${environment}.enc.yaml"
  [[ -f "$encrypted_secrets" ]] || fail "missing $encrypted_secrets required by --strict-secrets"
  [[ -f .sops.yaml ]] || fail 'missing .sops.yaml required by --strict-secrets'

  recipients=$(sed 's/#.*$//' .sops.yaml | grep -oE 'age1[[:alnum:]_]+' | sort -u || true)
  [[ -n "$recipients" ]] || fail '.sops.yaml has no age recipients'
  recipient_count=0
  while IFS= read -r recipient; do
    [[ "$recipient" =~ ^age1[023456789acdefghjklmnpqrstuvwxyz]{58}$ ]] || \
      fail '.sops.yaml contains a placeholder or invalid age recipient'
    recipient_count=$((recipient_count + 1))
  done <<< "$recipients"
  printf 'OK: %s exists and .sops.yaml has %d valid age recipient(s)\n' \
    "$encrypted_secrets" "$recipient_count"
fi

if command -v tofu >/dev/null 2>&1; then
  tofu fmt -check -recursive deploy/tofu
  tofu -chdir=deploy/tofu init -backend=false
  tofu -chdir=deploy/tofu validate
  printf 'OK: OpenTofu formatting, initialization, and validation\n'
else
  printf 'NOTICE: tofu is not installed; OpenTofu checks skipped\n'
fi

printf 'Preflight passed for %s\n' "$environment"
