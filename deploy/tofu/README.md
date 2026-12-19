# OpenTofu: EU infrastructure (Hetzner + Cloudflare)

This module provisions the Hetzner servers, private network, volumes, Cloudflare Tunnel, DNS, rate-limit and WAF rules, and the R2 buckets for one environment (`staging` or `production`). Ansible (`deploy/ansible/`) configures the servers after this module creates them.

## Network and exposure model

- **No public database, broker, or cache ingress.** Postgres (5432), ClickHouse (8123, 9000), NATS (4222, 6222, 8222) and Valkey (6379) listen only on the Hetzner private network `10.20.0.0/16` (subnet `10.20.0.0/24`). No firewall rule opens them to any public range. A search of `deploy/tofu/` for the all-addresses IPv4 and IPv6 ranges (see Verification) must return nothing.
- **Public HTTP only through Cloudflare Tunnel.** `cloudflared` dials out from the app tier to Cloudflare. Ingress rules map the public host names to `localhost:8081` (collector), `localhost:8080` (api) and `localhost:8082` (decision). The servers have no inbound public HTTP listener.
- **Admin access only over WireGuard.** The only inbound firewall rules are SSH (22) and WireGuard (UDP 51820), both restricted to `admin_source_cidrs`, which is empty by default. The WireGuard rule applies only to the ops node (`hcloud_firewall.wireguard_hub`). Ansible then binds sshd to the WireGuard address.
- Servers have public IPv4/IPv6 addresses for outbound traffic only (package mirrors, GHCR, Cloudflare, Grafana Cloud). The firewall does not allow them to accept traffic from the internet.

## Stage profiles

Sizing lives in `locals.stage_profiles` in `main.tf`. `var.stage` picks the profile.

| Role | Stage 1 (pilot) | Stage 2 (production) |
|---|---|---|
| app (collector, event-sink, api, workers, decision, Valkey, cloudflared) | 1 x cx32 | 2 x cx42 |
| NATS JetStream | co-located on app | 3 x cx22 |
| Postgres 17 (primary and replica) | co-located on data node, 400 GB volume | 2 x cx42, 200 GB volume each |
| ClickHouse | co-located on data node | 1 x cx52, 1000 GB volume |
| ops (WireGuard hub, operator entry) | 1 x cx22 | 1 x cx22 |

Node names are `<role>-<n>`, placed round-robin across `var.locations` (`fsn1`, `nbg1`, `hel1`). Private IPs are `cidrhost(private_subnet_cidr, ip_base + index)`, so they are stable across re-plans.

## Prerequisites

- OpenTofu `1.13.x` (the version used for the locked providers; `required_version >= 1.9.0`).
- Provider lock file: `.terraform.lock.hcl` is committed. Hetzner `hcloud` 1.71.0, Cloudflare `cloudflare` 5.30.0, `random` 3.9.1.
- Credentials as environment variables, never in files:
  - `HCLOUD_TOKEN`: Hetzner project token with read/write on the target project.
  - `CLOUDFLARE_API_TOKEN`: scoped to Tunnel, DNS, Rulesets (WAF and rate limiting), and R2 on the account and zone in the tfvars.
  - `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`: R2 S3 credentials for the state bucket.
- An age recipient list in `.sops.yaml` if you encrypt tfvars (`environments/*.enc.tfvars`).

## State backend

State is stored in a private Cloudflare R2 bucket, because the state holds the Cloudflare tunnel secret (`random_id.tunnel_secret`). Treat the state bucket like a secret store:

1. Create a private R2 bucket for state (not one of the `r2_buckets` managed here).
2. Copy the example and fill it in. The file is git-ignored:

   ```sh
   cp backend.hcl.example backend.hcl
   ```

3. Initialise:

   ```sh
   tofu init -backend-config=backend.hcl
   ```

R2 has no state locking, so never run two applies against one environment at the same time. Serialise applies in CI with a GitHub `environment` concurrency group, and do not apply from two laptops.

## Plan and apply

Fill in every `REPLACE_ME` in `environments/<env>.tfvars` first. No credentials belong in those files. Then:

```sh
tofu plan -var-file=environments/staging.tfvars -out=staging.tfplan
tofu show staging.tfplan
tofu apply staging.tfplan
```

Review the plan for any change to a firewall rule or a `hcloud_server` public address before applying.

## Outputs for Ansible

`tofu output -json nodes` gives the name, role, private IP, public IP and location of each server. Build the Ansible inventory from it (`deploy/ansible/inventory.example.ini` shows the shape). `tofu output r2_endpoint` and `tofu output r2_buckets` supply the R2 values used by Ansible group vars.

## Verification

Run these before committing any change under `deploy/tofu/`:

```sh
tofu fmt -check -recursive deploy/tofu
tofu -chdir=deploy/tofu init -backend=false
tofu -chdir=deploy/tofu validate
grep -rnE '(0\.){3}0/0|:{2}/0' deploy/tofu/
```

The last command must print nothing. Any match means a public rule was added, and the pattern covers both the all-IPv4 and all-IPv6 ranges.

## Known caveats

- The tunnel secret and any R2 keys end up in state. The state bucket must stay private and must have access logging.
- R2 has no state locking (see above).
- Hetzner private-network traffic to Postgres, ClickHouse and NATS is not TLS-encrypted. The network is private and firewalled, but this is a known exposure to revisit (see `deploy/ansible/README.md`).
- Changing `stage` changes the server counts per role, which can destroy servers. Read the plan first. Growing `volume_gb` resizes the volume in place, but the filesystem still has to be grown on the host (see `docs/runbooks/clickhouse-disk-full.md`).
