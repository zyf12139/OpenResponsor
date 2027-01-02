# Changelog

All notable changes are recorded here. The release version is sourced from the
workspace `Cargo.toml` and is also reported by `openresponsor --version`,
`openresponsor about`, `/api/v1/status`, and the Web UI Settings page.

## [0.1.0] - 2027-01-03

### M0–M1: foundation and OpenAI-compatible gateway

- Added a cross-platform Rust workspace and single binary CLI.
- Added initialization, configuration precedence, SQLite persistence, embedded
  migrations, encrypted provider credentials, master key handling, and admin
  token initialization.
- Added OpenAI-compatible model listing and Chat Completions proxying with
  non-streaming and SSE streaming paths.

### M2: providers, protocols, and routing

- Added OpenAI, OpenAI-compatible, Anthropic, Gemini, Ollama, and Azure OpenAI
  provider handling.
- Added OpenAI Responses, Anthropic Messages, embeddings, image generation,
  image edits/variations, audio transcription, and audio speech endpoints.
- Added protocol conversion, virtual models, failover/weighted/round-robin
  routing, credential rotation, health tracking, and capability filtering.

### M3–M4: control plane and embedded Web UI

- Added API key scopes, allowed models, RPM/TPM/concurrency limits, budgets,
  expiry, request logs, usage/cost records, audit logs, and admin APIs.
- Added the embedded vanilla SPA with provider, credential, model, virtual
  model, route target, API key, usage, audit, import/export, retention, and
  runtime settings workflows.
- Added the browser-tab Playground for text, tools, images, and audio without a
  Node build dependency.

### M5: protocol and model management

- Added Responses metadata, reasoning, function calls, streaming event ordering,
  and same-key `previous_response_id` persistence for stored responses.
- Added local model catalog presets, explicit unknown pricing, manual metadata
  precedence, provider discovery, and safe capability probing.

### M6: hardening, retention, and release operations

- Added JSON, multipart, SSE, body-limit, cancellation, timeout, and sensitive
  header/logging hardening with regression coverage.
- Added disabled-by-default observability retention cleanup with status,
  graceful shutdown, and manual pruning.
- Added reproducible Docker and portable binary deployment artifacts, non-root
  container defaults, health checks, backup/restore guidance, version/about
  reporting, migration status, and `upgrade-check`.
- Added the native Windows desktop management and model-testing application,
  including its vertical navigation sidebar and portable Windows x64 release
  bundle with SHA-256 checksums.

## Known limitations

- The project is a local-first control plane without multi-user admin RBAC.
- TLS termination is expected at a reverse proxy or platform ingress.
- Losing the master key makes encrypted provider credentials unrecoverable;
  environment-backed and keychain-backed keys must be restored through their
  original secret-management mechanism.
- Control-plane exports do not contain client API Key plaintext. Responses state
  persistence is limited to successful stored responses and same-key state.
- Azure deployment discovery remains manual when a deployment name does not
  exactly match a built-in catalog entry.
