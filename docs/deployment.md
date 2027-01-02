# OpenResponsor deployment

This document covers the gateway binary, Windows desktop window, Docker, and
service-template deployment paths. It does not install a system service or
contact an external service.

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

Check the binary and its resolved paths without starting the gateway:

```text
openresponsor --version
openresponsor --data-dir ./data about
```

The version comes from the workspace package metadata. Optional commit and
build timestamp fields are only shown when the binary was built with
`OPENRESPONSOR_BUILD_COMMIT` or `OPENRESPONSOR_BUILD_TIMESTAMP`; no secret is
read or printed by these commands.

## Unified Windows desktop window

The repository includes a native Rust `openresponsor-desktop` window. It is a
local launcher and connection tool, not a second gateway implementation and not
a cloud client. The same window contains a **Management** view and a
**Model Testing** view (also called **Model Test** in short labels). Management calls the existing `/api/v1/*` Admin API for
overview, providers, models, virtual models/routes, API keys, usage/logs, and
runtime status. Model Testing calls the existing client endpoints for model
selection, connection tests, and text/image chat. Connection tests use a
protocol-compatible one-token output limit, report HTTP status, errors, latency,
and returned usage, and may still incur provider charges. Text/image chat accepts
PNG, JPEG, GIF, and WebP files, validates their content and size, converts them
to bounded data URLs, and sends them with the prompt through Chat Completions or
Responses. Vision support depends on the selected model. The browser helper is
optional and does not form the main desktop path.

The desktop management workspace uses a project management layout: a compact
top status bar, one adjustable vertical tree sidebar, and a central work area.
Providers are
shown as cards with health, model and credential counts, filtering, grouping,
enable/disable, testing and sync actions. Models are grouped by provider with
search and capability labels. Routing provides an egui drag and drop canvas:
drag a model from the palette onto a selected virtual model, move route nodes,
inspect priority/weight/conditions/constraints in the central workspace, validate
duplicate or empty routes, and save route order through the Admin API. The
desktop edits no SQLite directly.
The Overview page refreshes health/readiness, Admin status, provider health,
route targets, usage totals, and recent request logs through existing Admin API
endpoints. It supports pause and 5/10/30/60 second refresh intervals. Settings
supports Chinese and English (Chinese by default), 80/90/100/110/125/150%
interface scaling, an explicit API base URL, local listen host/port, remote
binding warnings, and visible `/healthz`, `/readyz`, and status URLs.
The scale controls apply immediately to text, controls, and layout and are
persisted with the other non-sensitive desktop preferences. On Windows, the
desktop probes common installed Chinese fonts in this order: Microsoft YaHei,
DengXian, SimSun, and Noto Sans CJK. The selected font is registered as the
egui proportional and monospace fallback. If no usable font is installed, the
desktop keeps its built-in fonts and reports the missing Chinese font in the
status bar instead of panicking; install one of those fonts to render Chinese
text reliably.

```text
cargo build --locked --release --bin openresponsor --bin openresponsor-desktop
```

Run `target\release\openresponsor-desktop.exe` on Windows or the corresponding
`target/release/openresponsor-desktop` binary on Linux/macOS. The window accepts
the data directory, server address, port, admin token, and an optional explicit
server binary path. `Initialize data dir` runs the local `openresponsor init`
command and holds a newly generated admin token in memory. `Start local serve`
and `Stop local serve` manage only the process started by this window; the
window can also refresh health/status for an already running gateway.
The bottom-right gear switches the central work area to Settings, where the API
base URL and local listen configuration can be saved.
The desktop persists only language, scale, connection metadata and layout
preferences in the operating system user configuration directory. Admin tokens,
client keys, and provider secrets are never included in that file.

Provider cards use bundled, locally rendered vendor logos selected from the
provider kind, name, or API URL. Common mappings include OpenAI, Anthropic,
Google/Gemini, Azure, AWS/Bedrock, Mistral, Groq, DeepSeek, Qwen, Zhipu,
Ollama, and OpenRouter; unknown providers get a generic `Provider` icon and
wordmark. The `logos` assets come from the pinned
`@iconify-json/logos` 1.2.21 package and its CC0-1.0 collection license.
Zhipu comes from the pinned `@iconify-json/thesvg` 1.2.28 package and its MIT
license. The extracted SVGs and source records are in
`crates/openresponsor-desktop/assets/provider-logos/`. `egui_extras` rasterizes
them locally, so the desktop does not download logo images, use a WebView, or
invent numeric marks. Cards show connection health, endpoint, credential/model
counts, recent test or sync activity, and edit, test, sync, enable, and
add-model actions. Adding a model starts from a provider connection and submits
the entered upstream model ID through the existing Admin API.

The Models view folds resources through **provider → API/connection → model
owner → protocol → model**. Each level shows counts; search and sorting are
available alongside the provider filter. Model cards show protocol, context,
enabled state, and chat/vision/reasoning/embedding/audio capability badges.
Routing palette cards keep the canonical model ID and existing drag payload
while displaying provider, protocol, and capability context.

Settings includes **Prefer graphic mode**, saved with the other desktop
preferences. Enabled mode uses color-coded vendor logos, locally painted
gear/display/network/refresh/add/edit/delete/test/sync/expand/filter icons, and
protocol/capability badges with tooltips. Action labels stay visible,
especially for ambiguous or impactful operations. The left navigation is one
vertical tree: broad categories such as **Workbench**, **Model resources**,
**Routing orchestration**, **Access control**, **Observability and operations**,
and **System settings** contain function groups such as Overview, Model Testing,
Providers and connections, Model catalog, Route rules, Logs and usage, and
Gateway connection. The selected group expands to show its third-level
shortcuts, including connection test, provider/model sync, route validation,
filtering, and preferences. The sidebar has its own vertical scroll area and a
visible right-edge drag handle. Its expanded width is clamped to 220–320px and
persisted with other layout preferences. Dragging below the collapse threshold,
or opening a narrow window, switches it to a roughly 64px vertical icon rail;
clicking the rail restores the tree. The layout preserves at least 600px for
the central operation area. The top bar is intentionally compact and retains only the current
workspace, health/admin status, and minimal connection/refresh/serve controls.
Hover and keyboard focus apply visible background, border, and icon emphasis to
navigation rows, icon buttons, cards, and the bottom-right Settings control.
Settings is opened by a fixed gear button at the bottom right. Provider, model,
virtual model, route target, and connection forms replace the central workspace
content with a back/cancel path; no right inspector or popup covers the main
workspace. Disabled mode keeps the more text-forward layout. Navigation columns
only select a workspace or action; provider/model cards, testing, routing, API
key forms, and settings render in the remaining central area. The language
control retains Chinese and English choices; the existing 80/90/100/110/125/150%
scale presets and Chinese font fallback are unchanged.

The Model Testing view exposes a `Connection test · minimal tokens` mode and a
`Text and image chat` mode. The first uses `max_tokens: 1` for Chat Completions
or `max_output_tokens: 1` for Responses, while preserving non-2xx status and
error details. The second accepts PNG, JPEG, GIF, and WebP images up to 5 MiB
each, validates and previews them locally, and enforces an 8 MiB JSON request
limit before sending a data URL. Provider charges may still apply.

For a Windows 11 x64 local deployment, build the two binaries, place them and
the release instructions in the repository root, and make a matching
`artifacts\windows-x64\` copy:

```powershell
cargo build --locked --release --target x86_64-pc-windows-msvc --bin openresponsor --bin openresponsor-desktop
Copy-Item target\x86_64-pc-windows-msvc\release\openresponsor.exe, target\x86_64-pc-windows-msvc\release\openresponsor-desktop.exe .
New-Item -ItemType Directory -Force artifacts\windows-x64 | Out-Null
@'
OpenResponsor 0.1.0 - Windows x64

Files:
- openresponsor.exe: gateway CLI and local server.
- openresponsor-desktop.exe: desktop management and model testing window.
- README.txt: these local run instructions.
- SHA256SUMS.txt: SHA-256 checksums for both executables and README.txt.

Run these commands from the directory containing these files:
1. .\openresponsor.exe --data-dir .\data init
   Save the one-time admin token shown by the command.
2. .\openresponsor-desktop.exe --data-dir .\data --server-bin .\openresponsor.exe
3. Enter the admin token in the desktop Connection panel.

The desktop keeps admin and client keys in memory and does not write them to
the release directory. Provider charges may apply when testing or chatting.
'@ | Set-Content -Encoding utf8 README.txt
$releaseFiles = @("openresponsor-desktop.exe", "openresponsor.exe", "README.txt")
$hashLines = foreach ($file in $releaseFiles) {
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
    "$hash  $file"
}
$hashLines | Set-Content -Encoding ascii SHA256SUMS.txt
Copy-Item openresponsor-desktop.exe, openresponsor.exe, README.txt, SHA256SUMS.txt artifacts\windows-x64\
```

Run the deployment from the repository root with
`.\openresponsor.exe --data-dir .\data init`, then launch
`.\openresponsor-desktop.exe --data-dir .\data --server-bin .\openresponsor.exe`.
The gateway executable provides the CLI and local server; the desktop executable
provides management and model testing. `README.txt` contains the standalone run
steps, and `SHA256SUMS.txt` verifies both executables and `README.txt`. The
`artifacts\windows-x64\` directory contains the same files for archive and
GitHub Release uploads. Generated root files and the artifacts directory are
ignored by Git.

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

Before replacing the binary:

```text
openresponsor --data-dir <data-dir> about
openresponsor --data-dir <data-dir> doctor
openresponsor --data-dir <data-dir> export --output <backup-dir>/control-plane.json
```

Stop the process and wait for graceful shutdown, then copy the complete
`<data-dir>` directory to a protected backup location. A metadata-only export
is useful for an auditable migration but does not replace the filesystem
backup.

Replace only the binary, keeping the data directory and master key. Before
starting the new process, run:

```text
openresponsor --data-dir <data-dir> about
openresponsor --data-dir <data-dir> upgrade-check
openresponsor --data-dir <data-dir> doctor
```

`upgrade-check` opens the database using the new binary, runs the embedded
SQLite migrations, validates the migration table, and reports pending,
unexpected, or failed schema entries. Keep the previous binary until this
check passes. Start the service only after the check and inspect `/readyz`.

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
restore ownership and permissions for the service account, then run:

```text
openresponsor --data-dir <restored-dir> upgrade-check
openresponsor --data-dir <restored-dir> doctor
```

Start the same or a compatible release only after both checks pass. If the
master key is lost, encrypted provider credentials cannot be recovered; add
them again after restoring the database. An environment-backed key must be
re-injected with the same value, and a keychain-backed key must be available
from the same OS account/keychain.

For a control-plane migration into a newly initialized directory:

```text
openresponsor --data-dir <new-dir> init
openresponsor --data-dir <new-dir> import <backup-dir>/control-plane.json
openresponsor --data-dir <new-dir> upgrade-check
```

The import skips entries that already exist. Provider secrets can be included
only with the explicitly sensitive `--include-secrets` export option; client
API Key plaintext is never exported, so recreate those keys when a metadata
only export is used.

## Release verification

The release binary embeds the SPA and migrations. Run these checks from the
repository before packaging:

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --locked --release --target x86_64-pc-windows-msvc --bin openresponsor --bin openresponsor-desktop
node --check crates\openresponsor-gateway\web\app.js
target\x86_64-pc-windows-msvc\release\openresponsor.exe --help
target\x86_64-pc-windows-msvc\release\openresponsor.exe --version
target\x86_64-pc-windows-msvc\release\openresponsor-desktop.exe --help
target\x86_64-pc-windows-msvc\release\openresponsor-desktop.exe --version
```

The Dockerfile copies `Cargo.lock` and the complete `crates` tree, uses the
release binary as its only application artifact, creates a persistent data
volume, runs as `openresponsor`, and probes `/healthz`. Docker platform
selection is explicit at build time; for example:

```text
docker buildx build --platform linux/amd64 --tag openresponsor:local .
```

The resulting image still needs a runtime smoke check with a persistent
volume. The repository's integration tests statically verify the embedded Web
UI markers, migrations, Docker inputs, non-root user, volume, and documented
upgrade commands when Docker is not installed on the development machine.
