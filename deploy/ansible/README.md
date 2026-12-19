# Ansible: host configuration and application deploy

Ansible configures the servers that `deploy/tofu/` creates. It runs in three situations: the first bootstrap of an environment, configuration changes to infrastructure roles, and the application deploy from CI (`--tags app`, which pins each container by digest).

## Layout

| Path | Purpose |
|---|---|
| `playbook.yml` | One play per role, each tagged. Order: wireguard, hardening, alloy, nats, postgres, clickhouse, app |
| `inventory.example.ini` | Example for staging at Stage 1 sizing. Real inventories are generated from `tofu output -json nodes` and kept out of git |
| `group_vars/all/main.yml` | Environment-wide settings, component versions with SHA-256 pins, and image digests (`sc_image_digests`, set at deploy time) |
| `group_vars/all/app.yml` | Per-service environment allowlists and connection strings |
| `roles/wireguard` | Hub-and-spoke WireGuard mesh (ops is the hub) |
| `roles/hardening` | Unattended upgrades, sysctl, sshd bound to the WireGuard address, UFW default-deny |
| `roles/alloy` | Grafana Alloy: OTLP receiver on loopback, forwarding to Grafana Cloud EU |
| `roles/nats` | NATS 2.15.4 JetStream, cluster routes on the private network when more than one node |
| `roles/postgres` | Postgres 17 (PGDG), streaming replica via `pg_basebackup -R`, pgBackRest to R2 (encrypted, full nightly, check) |
| `roles/clickhouse` | ClickHouse LTS package, SHA-256 user hashes, nightly `BACKUP DATABASE` to R2 |
| `roles/app` | Docker-based application services as systemd units, cloudflared tunnel, Valkey 8 |
| `requirements.yml` | Pinned Ansible collections |
| `../secrets/example.yaml` | Plaintext template of every secret variable. Never deployed as-is |

## Requirements

- ansible-core `2.21.7` (CI installs this exact version into a virtualenv).
- Collections from `requirements.yml`:

  ```sh
  ansible-galaxy collection install -r requirements.yml
  ```

  `ansible.posix` `>=2,<3`, `community.general` `>=10,<11`, `community.postgresql` `>=3,<4`.
- On the control machine: `sops` `3.13.3`, `wireguard-tools` (for the WireGuard path), and an age private key that can decrypt the environment's secrets file.

## Secrets flow

Secrets are never committed in plain text. They are stored as SOPS-encrypted YAML under `deploy/secrets/<env>.enc.yaml` (`staging.enc.yaml`, `prod.enc.yaml`), encrypted for the recipients in `.sops.yaml`.

```sh
sops --decrypt deploy/secrets/staging.enc.yaml > /run/sc/secrets.yml
ansible-playbook -i inventory.ini playbook.yml -e @/run/sc/secrets.yml
shred -u /run/sc/secrets.yml
```

The decrypted file is passed with `-e @file`. Keep it in a `tmpfs` path (`/run`) and delete it afterwards. The variables it provides are listed in `deploy/secrets/example.yaml`: per-host WireGuard private keys (`wg_private_keys`), database and broker passwords, pgBackRest cipher, R2 keys, Grafana Cloud OTLP credentials, the cloudflared tunnel token, GHCR pull credentials, and application-only secrets (`sc_env_secret`).

Secrets are written to root-only files: `/etc/wireguard/wg0.conf` (0600), `/etc/sc/<service>.env` (root:sc 0640), `/etc/sc/cloudflared.env`, `/etc/sc/clickhouse-backup.env`, and `/etc/pgbackrest/pgbackrest.conf`. Tasks that handle them use `no_log`.

## Inventory

- `ansible_host` is the WireGuard address (`10.100.0.x`). The admin path never uses a public IP.
- `private_ip` is the Hetzner private address (`10.20.x.x`). Data stores bind to it.
- `wg_public_key` is the public half only. The private key lives in the encrypted secrets file.
- `postgres_primary_ip` (in `[sc_hosts:vars]`) is the single source for the primary's address. Application connection strings are generated from it, so a failover changes this one value and then the app tier is redeployed (see `docs/runbooks/postgres-failover.md`).
- `sc_data_device` is the `/dev/disk/by-id/` path of the data volume on the data node. Get it from `ls -l /dev/disk/by-id/` on the host.

## Bootstrap a new environment

1. Create the servers and the network with `deploy/tofu/`. Build the inventory from `tofu output -json nodes`.
2. Generate WireGuard key pairs for each node and the CI peer. Put the public keys in the inventory (`wg_public_key`) and in `group_vars` (`wireguard_admin_peers`, for operator and CI peers). Put the private keys in the encrypted secrets file under `wg_private_keys`.
3. Bootstrap over the public SSH path only once, from an address in `admin_source_cidrs`, with public SSH temporarily allowed:

   ```sh
   ansible-playbook -i inventory.ini playbook.yml --tags hardening \
     -e @/run/sc/secrets.yml -e hardening_ufw_allow_public_ssh=true
   ```

   Once WireGuard is up and you can reach the host over `10.100.0.x`, run the full playbook without that variable. The hardening role then restricts sshd to the WireGuard address, and public SSH stays closed (`hardening_ufw_allow_public_ssh` defaults to `false`).

4. Run the full playbook:

   ```sh
   ansible-playbook -i inventory.ini playbook.yml -e @/run/sc/secrets.yml
   ```

5. On the first run of the postgres role on the primary, the role creates the roles and database and runs `pgbackrest stanza-create`. On a standby, it seeds from the primary with `pg_basebackup -R`. Run the postgres play on the primary before the standby.

## Application deploy (CI)

The release workflow (`.github/workflows/release.yml`) runs:

```sh
ansible-playbook -i inventory.ini playbook.yml --tags app -e @secrets.yml -e @digests.json
```

`digests.json` holds `sc_image_digests` (for example `{"sc_image_digests": {"collector": "sha256:..."}}`). Every service is pulled and run by digest, never by tag. The role fails if a digest is missing for a service it manages.

CI reaches the hosts over a WireGuard peer named in `DEPLOY_WG_CONFIG`. That peer's public key must be in `wireguard_admin_peers`, and its address must fall inside `wireguard_admin_cidr` (`10.100.0.0/24`). The hub routes only that range, and sshd listens only on the WireGuard address of each host, so a peer outside the range cannot reach SSH.

## Verification

Run these before committing any change under `deploy/ansible/`:

```sh
ansible-playbook --syntax-check -i inventory.example.ini playbook.yml
ansible-lint --profile production .
yamllint .
```

The render check exercises every template against sample variables without touching a host. Use a throwaway inventory and fake secrets outside the repository, then run `ansible-playbook --check --diff` with `-e @fake-secrets.yml` and confirm the rendered files have no unresolved variables.

## Known caveats

- Postgres, ClickHouse and NATS traffic on the Hetzner private network is not TLS-encrypted. The network is private and firewalled, but this is an accepted risk to revisit, for example with TLS on the Postgres and NATS listeners.
- The ClickHouse nightly backup passes the R2 keys in the `BACKUP` SQL, so they are visible in the process list for the duration of the command. Move them to a ClickHouse named collection or a server-side credential when that is available.
- Grafana Cloud's EU OTLP endpoint in `group_vars/all/main.yml` must be checked against the stack's own settings before the first production run.
- `cloudflared` has no upstream checksum file; its SHA-256 was computed from the pinned release artifact. Re-verify it when you bump the version.
- Valkey runs in a container with persistence off and `noeviction`. Losing it drops the live decision caps for the window (the storefront falls back to the static setup, as designed).
