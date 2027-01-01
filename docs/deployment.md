# OpenResponsor deployment

This document covers the single binary, Docker, and service-template deployment
paths. It does not install a system service or contact an external service.

## Data and secrets

OpenResponsor stores its SQLite database at `<data-dir>/data/openresponsor.db`.
The bootstrap configuration is `<data-dir>/config.toml`. With the default
`master_key_source = "auto"`, Linux uses `<data-dir>/master.key` when no
`OPENRESPONSOR_MASTER_KEY` or OS keychain is available. The master key encrypts
provider credentials and must be retained with the data directory.

Run initialization once for a new data directory:

```text
openresponsor --data-dir ./data init
```

The command prints the admin token only when it creates one. Save it in a
password manager. Later `init` runs keep the existing token and do not print it.
The token hash is stored in SQLite; the plaintext token is not recoverable from
the database.

For unattended environments, set `OPENRESPONSOR_MASTER_KEY` in the process
environment and use `master_key_source = "env"` or `"auto"`. Do not put the
value in a Dockerfile, image build argument, source file, or committed compose
file. A file-backed key in the persistent data volume is the simpler container
default.

## Docker

The Dockerfile pins the Rust toolchain patch version, uses `Cargo.lock`, embeds
the SPA and migrations in the release binary, and runs as the unprivileged
`openresponsor` user. The image has no application data or credentials in its
layers. The default image bind is `127.0.0.1:8787`; this is safe inside the
container but is not reachable through a published port until the bind is
overridden.

Using the compose template:

```text
docker compose -f deploy/docker-compose.example.yml build
docker compose -f deploy/docker-compose.example.yml run --rm openresponsor init
docker compose -f deploy/docker-compose.example.yml up -d
docker compose -f deploy/docker-compose.example.yml ps
```

The initialization command prints the one-time admin token. The named volume
`openresponsor-data` contains the database, configuration, and file-backed
master key. The template publishes the service only on the host loopback
address, even though the process binds `0.0.0.0` inside the container. If the
service should be reachable from another machine, put it behind a TLS reverse
proxy and choose an explicit host exposure policy.

To use an environment-backed master key, uncomment the compose
`OPENRESPONSOR_MASTER_KEY` entry and export the same value before both `run
--rm ... init` and every `up`:

```text
$env:OPENRESPONSOR_MASTER_KEY = "<base64url-32-byte-key>"  # PowerShell
export OPENRESPONSOR_MASTER_KEY="<base64url-32-byte-key>" # POSIX shells
```

Do not paste a real key into the compose file or shell history. Prefer a secret
manager or a protected environment file supplied by the container runtime.

## Portable binary

Build the release binary locally:

```text
cargo build --locked --release --bin openresponsor
```

Copy `target/release/openresponsor` on Linux, `target/release/openresponsor`
on macOS, or `target\release\openresponsor.exe` on Windows to the target
machine. Initialize a data directory there before starting the service:

```text
openresponsor --data-dir /var/lib/openresponsor init
openresponsor --data-dir /var/lib/openresponsor doctor
openresponsor --data-dir /var/lib/openresponsor serve
```

On Windows, use a path such as `C:\ProgramData\OpenResponsor`. The same
`--data-dir` and `OPENRESPONSOR_DATA_DIR` rules apply on every platform.
The repository includes service templates for systemd, launchd, and Windows
`New-Service` under `deploy/`; review paths and the service account before
installing them.

## Network and TLS

The default listen address is `127.0.0.1:8787`. A non-loopback address is
rejected unless `server.allow_remote = true` or
`OPENRESPONSOR_ALLOW_REMOTE=true` is set. A container commonly uses:

```text
OPENRESPONSOR_LISTEN=0.0.0.0:8787
OPENRESPONSOR_ALLOW_REMOTE=true
```

Treat that as an internal bind, not as TLS. Terminate HTTPS at a reverse proxy
such as nginx, Caddy, or a cloud load balancer. Restrict the upstream network
path, forward SSE without buffering, allow long request and upstream timeouts
for streaming/audio operations, and keep `/healthz` and `/readyz` available for
probes. Do not expose the admin API or management UI to an untrusted network
without TLS, network access control, and the admin token.

## Upgrade

1. Stop the process and wait for graceful shutdown.
2. Back up the complete data directory.
3. Replace only the binary, keeping the data directory and master key.
4. Run `openresponsor --data-dir <data-dir> doctor`.
5. Start the new binary and inspect `/readyz` and the logs.

SQLite migrations run when the application opens the database. Do not copy an
old `config.toml` over a newer one without reviewing new defaults. Keep the
previous binary until the new process has passed readiness checks.

## Backup and restore

For a consistent filesystem backup, stop the gateway first and copy the whole
data directory, including `config.toml`, `master.key` when file-backed, and
`data/openresponsor.db`. Copying only the database without its master key makes
encrypted provider credentials unusable. A control-plane export is useful for
auditable migration, but it is not a replacement for a full backup of the
SQLite database and key material.

To restore, stop the gateway, replace the data directory with the backup,
restore ownership and permissions for the service account, run `doctor`, and
start the same or a compatible release. If the master key is lost, encrypted
provider credentials cannot be recovered; add them again after restoring the
database.
