# Ansible: host configuration and application deploy

Ansible configures the servers that `deploy/tofu/` creates. It runs in three situations: the first bootstrap of an environment, configuration changes to infrastructure roles, and the application deploy from CI (`--tags app`, which pins each container by digest).

## Layout

| Path | Purpose |
|---|---|
| `playbook.yml` | One play per role, each tagged. Order: wireguard, hardening, alloy, nats, postgres, clickhouse, app |
| `inventory.example.ini` | Example for staging at Stage 1 sizing. Real inventories are generated from `tofu output -json nodes` and kept out of git |
| `group_vars/all/main.yml` | Environment-wide settings, component versions with SHA-256 pins, and image digests (`sc_image_digests`, set at deploy time) |
| `group_vars/all/app.yml` | `sc_deploy_mode` (topology switch), per-service environment allowlists, the combined `sc_combined_service` allowlist and mounts, and connection strings |
| `roles/wireguard` | Hub-and-spoke WireGuard mesh (ops is the hub) |
| `roles/hardening` | Unattended upgrades, sysctl, sshd bound to the WireGuard address, UFW default-deny |
| `roles/alloy` | Grafana Alloy: OTLP receiver on loopback, forwarding to Grafana Cloud EU |
| `roles/nats` | NATS 2.15.4 JetStream, cluster routes on the private network when more than one node |
| `roles/postgres` | Postgres 17 (PGDG), streaming replica via `pg_basebackup -R`, pgBackRest to R2 (encrypted, full nightly, check) |
| `roles/clickhouse` | ClickHouse LTS package, SHA-256 user hashes, nightly `BACKUP DATABASE` to R2 |
| `roles/app` | Docker-based application tier as systemd units (the combined `sc-merchant` unit or the four per-role units, selected by `sc_deploy_mode`), schema gates, cloudflared tunnel, Valkey 8 |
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

Secrets are written to root-only files: `/etc/wireguard/wg0.conf` (0600), `/etc/sc/<service>.env` (root:sc 0640), `/etc/sc/merchant.env` (root:sc 0640, combined mode), `/etc/sc/postgres-migrate.env` and `/etc/sc/clickhouse-migrate.env` (root 0600, the migration owner credentials), `/etc/sc/clickhouse-verify.env` (root 0600), `/etc/sc/cloudflared.env`, `/etc/sc/clickhouse-backup.env`, and `/etc/pgbackrest/pgbackrest.conf`. Tasks that handle them use `no_log`.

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

`digests.json` holds `sc_image_digests` (for example `{"sc_image_digests": {"merchant": "sha256:...", "collector": "sha256:..."}}`). Every service is pulled and run by digest, never by tag. The role fails if a digest is missing for a service it manages.

### Deploy topology (`sc_deploy_mode`)

`sc_deploy_mode` in `group_vars/all/app.yml` selects one of two topologies. Both run on the same host paths (`/var/lib/sc/spool`, `archive`, `media`, `cdn`, `exports`, `ivt`) and the same database schemas, so switching between them is a redeploy and not a data migration.

| | `separate` (default, rollback target) | `combined` |
|---|---|---|
| Containers | `sc-collector`, `sc-event-sink`, `sc-api`, `sc-workers`, each from its own image | `sc-merchant`, one `merchant` image running `merchant serve` |
| Env files | `/etc/sc/<service>.env`, one allowlist per service | `/etc/sc/merchant.env`, the explicit `sc_combined_service.env` allowlist |
| Schema gates (run before any switch) | `migrate-ch` image, then the ClickHouse `events`, `agg_hourly`, `agg_hourly_mv` check | `merchant migrate pg` (owner role, `/etc/sc/postgres-migrate.env`), `merchant migrate ch`, then the same ClickHouse check |
| Required digests | `migrate-ch` and the four per-role images | `merchant` (the per-role images are kept for rollback) |

Both modes run `sc-decision` and Valkey only when `sc_enable_live_decision: true`, and both keep `cloudflared` running.

The app role makes the switch in this order, so a failed gate or render leaves the running topology untouched:

1. Assert `sc_deploy_mode` is `separate` or `combined`, and that the combined allowlist excludes `MIGRATION_DATABASE_URL` and `VALKEY_URL` and names only keys that a role reads.
2. Run the schema gates for the selected mode, then the ClickHouse three-table verification.
3. Render the env files and units for the selected mode. In combined mode, `/etc/sc/merchant.env` and `sc-merchant.service` are rendered. In separate mode, the per-role env files and units are rendered.
4. Cut over: stop and disable the other topology's units (`sc-merchant` in separate mode, `sc-collector`, `sc-event-sink`, `sc-api`, and `sc-workers` in combined mode) before anything starts, so ports 8080, 8081, and 8083 never collide under host networking.
5. Start `cloudflared`, then Valkey and `sc-decision` if enabled, then the selected topology's units.

The handler that restarts services after a config change follows the same mode, so it never starts a unit that the cutover disabled.

**Combined mode allowlist.** `sc_combined_service.env` is the explicit, sorted union of the runtime keys of the four roles. It never contains `MIGRATION_DATABASE_URL` (owner credential, used only by the migrate-pg gate), `VALKEY_URL`, or the ClickHouse migration password. The migration credentials live only in the root-only `postgres-migrate.env` and `clickhouse-migrate.env`, and they are passed to the one-shot migrate containers. They never reach `sc-merchant`.

**Rollback.** To return to the per-role topology, set `sc_deploy_mode: separate` and redeploy the app tier with the same release digests. The role stops and disables `sc-merchant`, re-renders the per-role env files and units, runs the separate-mode `migrate-ch` gate, and starts the four legacy units on the same `/var/lib/sc/*` directories. Rollback does not run any down-migration; schema changes are forward-only and must stay compatible with the per-role binaries.

Preflight checks the static shape of this switch without a host:

```sh
deploy/scripts/preflight.sh --static-only
```

CI reaches the hosts over a WireGuard peer named in `DEPLOY_WG_CONFIG`. That peer's public key must be in `wireguard_admin_peers`, and its address must fall inside `wireguard_admin_cidr` (`10.100.0.0/24`). The hub routes only that range, and sshd listens only on the WireGuard address of each host, so a peer outside the range cannot reach SSH.

## Verification

Run these before committing any change under `deploy/ansible/`:

```sh
ansible-playbook --syntax-check -i inventory.example.ini playbook.yml
ansible-lint --profile production .
yamllint .
deploy/scripts/preflight.sh --static-only
```

The render check exercises every template against sample variables without touching a host. Use a throwaway inventory and fake secrets outside the repository, then run `ansible-playbook --check --diff` with `-e @fake-secrets.yml` and confirm the rendered files have no unresolved variables. Render both topologies: with `sc_deploy_mode: combined`, `merchant.env` must have no blank `KEY=` lines and no `MIGRATION_DATABASE_URL` or `VALKEY_URL`, and `sc-merchant.service` must reference the merchant image by digest.

## Known caveats

- **Combined mode trades isolation for one process.** `sc-merchant` holds the runtime secrets of all four roles in one env file, and every role shares one process and one mount set. In particular the IVT classifier lists (`sc_ivt_dir`, read-only) are visible to the api, workers, and event-sink code paths as well as the collector. In separate mode the IVT mount reaches only `sc-collector`, as the P0-02 audit requires. Combined mode accepts this only because the lists are read-only and non-secret. Review it in the security sign-off, and use separate mode if that is not acceptable.
- Combined mode does not delete the per-role env files and unit files that an earlier separate deploy wrote. They are stopped and disabled, which keeps rollback free of re-provisioning, but they still hold their runtime secrets on disk. Remove them only after a combined release has been stable through the rollback window.

- Postgres, ClickHouse and NATS traffic on the Hetzner private network is not TLS-encrypted. The network is private and firewalled, but this is an accepted risk to revisit, for example with TLS on the Postgres and NATS listeners.
- The ClickHouse nightly backup passes the R2 keys in the `BACKUP` SQL, so they are visible in the process list for the duration of the command. Move them to a ClickHouse named collection or a server-side credential when that is available.
- Grafana Cloud's EU OTLP endpoint in `group_vars/all/main.yml` must be checked against the stack's own settings before the first production run.
- `cloudflared` has no upstream checksum file; its SHA-256 was computed from the pinned release artifact. Re-verify it when you bump the version.
- Valkey runs in a container with persistence off and `noeviction`. Losing it drops the live decision caps for the window (the storefront falls back to the static setup, as designed).
