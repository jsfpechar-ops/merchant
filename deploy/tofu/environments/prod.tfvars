# Production: identical module to staging. Only sizing (stage2 = dedicated NATS, Postgres primary and
# replica, ClickHouse, two app nodes), replica counts and hostnames differ.
# Every REPLACE_ME must be filled in before `tofu plan`. No credentials belong in this file.

environment = "production"
stage       = "stage2"
locations   = ["fsn1", "nbg1", "hel1"]
base_domain = "REPLACE_ME"

public_hostnames = {
  collector = "collect.REPLACE_ME"
  api       = "app.REPLACE_ME"
  decision  = "decide.REPLACE_ME"
}

cloudflare_account_id = "REPLACE_ME"
cloudflare_zone_id    = "REPLACE_ME"

operator_ssh_public_key = "REPLACE_ME"

# Operator public egress CIDRs, e.g. ["203.0.113.7/32"]. Empty keeps the bootstrap SSH and WireGuard rules off.
admin_source_cidrs = []
