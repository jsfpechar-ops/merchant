# Container images (`deploy/docker/`)

Release images for the five Rust services. Each Dockerfile is a two-stage build:

| File | Binary | Runtime base | Port | Health |
|---|---|---|---|---|
| `Dockerfile.collector` | `sc-collector` | `debian:bookworm-slim` | 8081 | `HEALTHCHECK` on `/healthz` |
| `Dockerfile.api` | `sc-api` | `debian:bookworm-slim` | 8080 | `HEALTHCHECK` on `/healthz` |
| `Dockerfile.decision` | `sc-decision` | `debian:bookworm-slim` | 8082 | `HEALTHCHECK` on `/healthz` |
| `Dockerfile.event-sink` | `sc-event-sink` | `gcr.io/distroless/cc-debian12:nonroot` | none | none (non-HTTP) |
| `Dockerfile.workers` | `sc-workers` | `gcr.io/distroless/cc-debian12:nonroot` | none | none (non-HTTP) |

## Invariants every Dockerfile keeps

- **Builder:** `rust:${RUST_VERSION}-bookworm`, then `cargo build --release --locked --bin <name>`. `--locked` means the image uses exactly the committed `Cargo.lock`.
- **Non-root runtime:** `USER 10001:10001` (user and group `sc`). The HTTP images create the group and user explicitly; distroless uses the numeric ID directly.
- **No secrets in layers:** no `ENV`, `ARG` default, or `COPY` carries credentials. Runtime secrets are injected by Ansible from SOPS-encrypted files at container start (see `deploy/ansible/README.md`).
- **Only non-secret defaults in `ENV`:** listen addresses (`0.0.0.0:<port>`), data directories under `/var/lib/sc`, and `APP_ENV=production` for `sc-api`.
- **Pinned toolchain:** `RUST_VERSION` defaults to `1.100`. `rust-toolchain.toml` says `channel = "stable"`, so the builder deletes it before building. The image tag is the compiler pin and must be bumped together with the locally verified toolchain.

## Build locally

Build from the repository root so the whole workspace is in context:

```sh
docker build -f deploy/docker/Dockerfile.collector -t sc-collector:local .
docker build -f deploy/docker/Dockerfile.api -t sc-api:local .
docker build -f deploy/docker/Dockerfile.event-sink -t sc-event-sink:local .
docker build -f deploy/docker/Dockerfile.workers -t sc-workers:local .
docker build -f deploy/docker/Dockerfile.decision -t sc-decision:local .
```

Smoke-test an HTTP service (the collector needs NATS for `/readyz`, but `/healthz` only needs the process):

```sh
docker run --rm -d --name sc-collector-smoke -p 127.0.0.1:8081:8081 sc-collector:local
curl -fsS http://127.0.0.1:8081/healthz
docker inspect --format '{{.State.Health.Status}}' sc-collector-smoke   # becomes "healthy" after start-period
docker stop sc-collector-smoke
```

## Run hardening (applied by Ansible in production)

- `--read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges:true`
- Mount data directories as volumes owned by UID `10001`: `/var/lib/sc/spool` (collector), `/var/lib/sc/archive` (event-sink), `/var/lib/sc/media` (api), `/var/lib/sc/cdn` (workers).
- Publish ports only on the Hetzner private interface or to `127.0.0.1` for the local `cloudflared` connector. Never publish to a public interface.

## Lint

```sh
hadolint deploy/docker/Dockerfile.*
```

The Docker-hosted form works too, when `hadolint` is not installed locally:

```sh
docker run --rm -i hadolint/hadolint hadolint - < deploy/docker/Dockerfile.collector
```

`DL3008` (pin apt package versions) is suppressed per file with an inline `# hadolint ignore=DL3008` comment above the apt-get `RUN` line, on purpose: Debian security updates should flow into the base image, and the base image itself is pinned by tag and rebuilt on each release.
