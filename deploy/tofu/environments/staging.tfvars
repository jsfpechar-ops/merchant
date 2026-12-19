# Staging: same module as production, smaller sizing profile (stage1) and staging hostnames.
# Every REPLACE_ME must be filled in before `tofu plan`. No credentials belong in this file:
# HCLOUD_TOKEN, CLOUDFLARE_API_TOKEN and AWS_* (R2 state keys) come from the environment.

environment = "staging"
stage       = "stage1"
locations   = ["fsn1"]
base_domain = "REPLACE_ME"

public_hostnames = {
  collector = "collect-staging.REPLACE_ME"
  api       = "app-staging.REPLACE_ME"
  decision  = "decide-staging.REPLACE_ME"
}

cloudflare_account_id = "REPLACE_ME"
cloudflare_zone_id    = "REPLACE_ME"

operator_ssh_public_key = "REPLACE_ME"

# Operator public egress CIDRs, e.g. ["203.0.113.7/32"]. Empty keeps the bootstrap SSH and WireGuard rules off.
admin_source_cidrs = []
