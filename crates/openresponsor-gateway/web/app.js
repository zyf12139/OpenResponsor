(() => {
  "use strict";

  const TOKEN_STORAGE_KEY = "openresponsor.adminToken";
  const PLAYGROUND_KEY_STORAGE_KEY = "openresponsor.playgroundApiKey";
  const PLAYGROUND_MAX_UPLOAD_BYTES = 10 * 1024 * 1024;
  const IMAGE_UPLOAD_TYPES = new Set(["image/png", "image/jpeg", "image/webp", "image/avif"]);
  const AUDIO_UPLOAD_EXTENSIONS = [".mp3", ".mp4", ".mpeg", ".mpga", ".m4a", ".wav", ".webm"];
  const views = {
    dashboard: ["Dashboard", "A live view of your gateway control plane."],
    playground: ["Playground", "Send a client request through the gateway from this browser tab."],
    providers: ["Providers", "Configure upstream connections and encrypted credentials."],
    models: ["Models", "Review and edit the canonical model catalog."],
    "virtual-models": ["Virtual models", "Create aliases and edit their route targets."],
    keys: ["API keys", "Create, update and revoke client credentials."],
    usage: ["Usage & logs", "Review token usage, cost and recent requests."],
    settings: ["Settings", "Check access and local control-plane configuration."],
  };
  const initialView = window.location.hash.slice(1);

  const state = {
    token: sessionStorage.getItem(TOKEN_STORAGE_KEY) || "",
    playgroundKey: sessionStorage.getItem(PLAYGROUND_KEY_STORAGE_KEY) || "",
    view: views[initialView] ? initialView : "dashboard",
    providers: [],
    models: [],
    virtualModels: [],
    keys: [],
    playgroundModels: [],
    playgroundRequestController: null,
    playgroundAudioObjectUrl: null,
    modalSubmit: null,
  };

  const $ = (selector) => document.querySelector(selector);
  const $$ = (selector) => Array.from(document.querySelectorAll(selector));

  function escapeHtml(value) {
    return String(value ?? "")
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;")
      .replaceAll("'", "&#039;");
  }

  function formatNumber(value) {
    return Number(value || 0).toLocaleString();
  }

  function formatCost(micros, currency = "USD") {
    return `${currency} ${(Number(micros || 0) / 1_000_000).toFixed(4)}`;
  }

  function formatDate(value) {
    if (!value) return "Never";
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? String(value) : date.toLocaleString();
  }

  function toDateTimeInput(value) {
    if (!value) return "";
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? "" : date.toISOString().slice(0, 16);
  }

  function splitList(value) {
    return String(value || "").split(",").map((item) => item.trim()).filter(Boolean);
  }

  function optionalNumber(value, integer = false) {
    const text = String(value || "").trim();
    if (!text) return null;
    const number = integer ? Number.parseInt(text, 10) : Number.parseFloat(text);
    if (!Number.isFinite(number) || (integer && !Number.isInteger(number)) || number < 0) {
      throw new Error("Numeric fields must be non-negative values.");
    }
    return number;
  }

  function readRoutingConstraints(form) {
    const minContextWindow = optionalNumber(form.elements.min_context_window?.value, true);
    const providerAllow = splitList(form.elements.provider_allow?.value);
    const providerDeny = splitList(form.elements.provider_deny?.value);
    return {
      min_context_window: minContextWindow,
      provider_allow: providerAllow.length ? providerAllow : null,
      provider_deny: providerDeny,
    };
  }

  function routingConstraintsSummary(constraints = {}) {
    const parts = [];
    if (constraints.min_context_window) parts.push(`min context ${formatNumber(constraints.min_context_window)}`);
    if (Array.isArray(constraints.provider_allow) && constraints.provider_allow.length) {
      parts.push(`allow ${constraints.provider_allow.join(", ")}`);
    }
    if (Array.isArray(constraints.provider_deny) && constraints.provider_deny.length) {
      parts.push(`deny ${constraints.provider_deny.join(", ")}`);
    }
    return parts.length ? parts.join(" · ") : "No routing constraints";
  }

  function readRouteTargetConditions(form) {
    const user = String(form.elements.condition_user?.value || "").trim();
    return {
      user: user || null,
      max_tokens_min: optionalNumber(form.elements.condition_max_tokens_min?.value, true),
      max_tokens_max: optionalNumber(form.elements.condition_max_tokens_max?.value, true),
      temperature_min: optionalNumber(form.elements.condition_temperature_min?.value),
      temperature_max: optionalNumber(form.elements.condition_temperature_max?.value),
      top_p_min: optionalNumber(form.elements.condition_top_p_min?.value),
      top_p_max: optionalNumber(form.elements.condition_top_p_max?.value),
      context_window_min: optionalNumber(form.elements.condition_context_window_min?.value, true),
      context_window_max: optionalNumber(form.elements.condition_context_window_max?.value, true),
    };
  }

  function routeTargetConditionsSummary(conditions = {}) {
    const parts = [];
    if (conditions.user) parts.push(`user ${conditions.user}`);
    if (conditions.max_tokens_min !== null && conditions.max_tokens_min !== undefined
      || conditions.max_tokens_max !== null && conditions.max_tokens_max !== undefined) {
      parts.push(`max tokens ${conditions.max_tokens_min ?? 1}..${conditions.max_tokens_max ?? "∞"}`);
    }
    if (conditions.temperature_min !== null && conditions.temperature_min !== undefined
      || conditions.temperature_max !== null && conditions.temperature_max !== undefined) {
      parts.push(`temp ${conditions.temperature_min ?? 0}..${conditions.temperature_max ?? 2}`);
    }
    if (conditions.top_p_min !== null && conditions.top_p_min !== undefined
      || conditions.top_p_max !== null && conditions.top_p_max !== undefined) {
      parts.push(`top-p ${conditions.top_p_min ?? 0}..${conditions.top_p_max ?? 1}`);
    }
    if (conditions.context_window_min !== null && conditions.context_window_min !== undefined
      || conditions.context_window_max !== null && conditions.context_window_max !== undefined) {
      parts.push(`context ${conditions.context_window_min ?? 1}..${conditions.context_window_max ?? "∞"}`);
    }
    return parts.length ? parts.join(" · ") : "No dynamic conditions";
  }

  function readParameterPolicy(form) {
    return {
      max_tokens: optionalNumber(form.elements.max_tokens?.value, true),
      temperature_min: optionalNumber(form.elements.temperature_min?.value),
      temperature_max: optionalNumber(form.elements.temperature_max?.value),
      top_p_min: optionalNumber(form.elements.top_p_min?.value),
      top_p_max: optionalNumber(form.elements.top_p_max?.value),
    };
  }

  function parameterPolicySummary(policy = {}) {
    const parts = [];
    if (policy.max_tokens) parts.push(`max ${formatNumber(policy.max_tokens)} tokens`);
    if (policy.temperature_min !== null && policy.temperature_min !== undefined) {
      parts.push(`temp ${policy.temperature_min}..${policy.temperature_max ?? "2"}`);
    } else if (policy.temperature_max !== null && policy.temperature_max !== undefined) {
      parts.push(`temp 0..${policy.temperature_max}`);
    }
    if (policy.top_p_min !== null && policy.top_p_min !== undefined) {
      parts.push(`top-p ${policy.top_p_min}..${policy.top_p_max ?? "1"}`);
    } else if (policy.top_p_max !== null && policy.top_p_max !== undefined) {
      parts.push(`top-p 0..${policy.top_p_max}`);
    }
    return parts.length ? parts.join(" · ") : "No parameter policy";
  }

  function setMessage(id, message = "", type = "") {
    const element = $(`#${id}`);
    if (!element) return;
    element.textContent = message;
    element.className = `form-message ${type}`.trim();
  }

  function toast(message) {
    const element = $("#toast");
    element.textContent = message;
    element.classList.add("show");
    window.clearTimeout(toast.timer);
    toast.timer = window.setTimeout(() => element.classList.remove("show"), 2600);
  }

  function setConnection(status, message) {
    const dot = $("#connection-dot");
    const label = $("#connection-label");
    dot.className = `status-dot ${status}`.trim();
    label.textContent = message;
    $("#settings-token").textContent = state.token ? "Connected in this browser tab" : "Not connected";
  }

  async function api(path, options = {}) {
    const headers = new Headers(options.headers || {});
    headers.set("Accept", "application/json");
    if (options.body && !headers.has("Content-Type")) headers.set("Content-Type", "application/json");
    if (state.token) headers.set("x-admin-token", state.token);
    const response = await fetch(path, { ...options, headers });
    let body = null;
    try {
      body = await response.json();
    } catch (_) {
      body = null;
    }
    if (!response.ok) {
      const message = body?.error?.message || body?.message || `Request failed (${response.status})`;
      const error = new Error(message);
      error.status = response.status;
      throw error;
    }
    return body;
  }

  async function publicApi(path) {
    const response = await fetch(path, { headers: { Accept: "application/json" } });
    let body = null;
    try {
      body = await response.json();
    } catch (_) {
      body = null;
    }
    if (!response.ok) {
      const error = new Error(body?.status || `Request failed (${response.status})`);
      error.status = response.status;
      throw error;
    }
    return body;
  }

  function requireToken() {
    if (state.token) return true;
    setConnection("error", "Admin token required");
    $("#token-heading").textContent = "Connect this browser to the gateway";
    setMessage("token-message", "Enter the token from `openresponsor init` to load control-plane data.", "error");
    return false;
  }

  function renderShell(view) {
    const [title, subtitle] = views[view];
    $("#view-title").textContent = title;
    $("#view-subtitle").textContent = subtitle;
    $$(".nav-item").forEach((item) => item.classList.toggle("active", item.dataset.view === view));
    $$(".view-panel").forEach((panel) => panel.classList.toggle("active", panel.dataset.panel === view));
  }

  async function loadView(view = state.view) {
    state.view = view;
    if (window.location.hash !== `#${view}`) {
      window.history.replaceState(null, "", `#${view}`);
    }
    renderShell(view);
    if (view === "playground") {
      setConnection(state.token ? "connected" : "", state.token ? "Admin connected" : "Playground only");
      setMessage("token-message", "");
      await loadPlayground();
      return;
    }
    if (!requireToken()) return;
    setMessage("token-message", "");
    try {
      if (view === "dashboard") await loadDashboard();
      if (view === "providers") await loadProviders();
      if (view === "models") await loadModels();
      if (view === "virtual-models") await loadVirtualModels();
      if (view === "keys") await loadKeys();
      if (view === "usage") await loadUsage();
      if (view === "settings") await loadSettings();
      setConnection("connected", "Connected");
      $("#token-heading").textContent = "Admin token connected";
    } catch (error) {
      setConnection("error", error.status === 401 ? "Invalid admin token" : "Gateway error");
      setMessage("token-message", error.message, "error");
      if (error.status === 401) $("#token-heading").textContent = "Admin token rejected";
    }
  }

  async function loadDashboard() {
    const data = await api("/api/v1/overview");
    const counts = data.counts || {};
    const usage = data.usage || {};
    $("#overview-cards").innerHTML = [
      ["Providers", counts.providers],
      ["Models", counts.models],
      ["Virtual models", counts.virtual_models],
      ["API keys", counts.api_keys],
    ].map(([label, value]) => `<article class="card stat-card"><span class="label">${escapeHtml(label)}</span><div class="value">${formatNumber(value)}</div></article>`).join("");
    $("#overview-usage").innerHTML = [
      ["Requests", formatNumber(usage.requests)],
      ["Input tokens", formatNumber(usage.input_tokens)],
      ["Output tokens", formatNumber(usage.output_tokens)],
      ["Recorded cost", formatCost(usage.cost_micros)],
    ].map(([label, value]) => `<div class="metric-row"><span>${escapeHtml(label)}</span><strong>${escapeHtml(value)}</strong></div>`).join("");
    $("#gateway-status").innerHTML = `<span class="badge success">Ready</span><span>Admin API responded successfully at ${escapeHtml(new Date().toLocaleTimeString())}.</span>`;
    $("#first-run-card").hidden = !(Number(counts.providers || 0) === 0 || Number(counts.models || 0) === 0 || Number(counts.api_keys || 0) === 0);
  }

  async function loadProviders() {
    const response = await api("/api/v1/providers");
    state.providers = response.data || [];
    $("#providers-table").innerHTML = state.providers.length ? state.providers.map((provider) => {
      const credentials = provider.credentials || [];
      const credentialHtml = credentials.length
        ? `<div class="stack">${credentials.map((credential) => `<div class="credential-row"><span><strong>${escapeHtml(credential.label)}</strong> <span class="badge ${credential.enabled ? "success" : "danger"}">${credential.enabled ? "Enabled" : "Disabled"}</span><small>priority ${escapeHtml(credential.priority)} · expires ${escapeHtml(formatDate(credential.expires_at))}</small></span><span class="credential-actions"><button class="inline-button neutral" type="button" data-provider-action="edit-credential" data-provider-name="${escapeHtml(provider.name)}" data-credential-id="${escapeHtml(credential.id)}">Edit</button><button class="inline-button" type="button" data-provider-action="delete-credential" data-provider-name="${escapeHtml(provider.name)}" data-credential-id="${escapeHtml(credential.id)}">Delete</button></span></div>`).join("")}</div>`
        : '<span class="muted">None</span>';
      return `<tr>
        <td><strong>${escapeHtml(provider.display_name || provider.name)}</strong><div class="muted">${escapeHtml(provider.name)}</div></td>
        <td>${escapeHtml(provider.kind)}</td>
        <td><code>${escapeHtml(provider.base_url)}</code></td>
        <td>${credentialHtml}</td>
        <td><span class="badge ${provider.enabled ? "success" : "danger"}">${provider.enabled ? "Enabled" : "Disabled"}</span></td>
        <td><div class="action-list">
          <button class="inline-button" type="button" data-provider-action="add-credential" data-provider-name="${escapeHtml(provider.name)}">Credential</button>
          <button class="inline-button neutral" type="button" data-provider-action="test" data-provider-name="${escapeHtml(provider.name)}">Test</button>
          <button class="inline-button neutral" type="button" data-provider-action="sync" data-provider-name="${escapeHtml(provider.name)}">Sync</button>
          ${provider.kind === "azure_openai" ? `<button class="inline-button neutral" type="button" data-provider-action="deployments" data-provider-name="${escapeHtml(provider.name)}">Deployments</button>` : ""}
          <button class="inline-button neutral" type="button" data-provider-action="toggle" data-provider-name="${escapeHtml(provider.name)}" data-provider-enabled="${provider.enabled}">${provider.enabled ? "Disable" : "Enable"}</button>
        </div></td>
      </tr>`;
    }).join("") : emptyRow(6, "No providers configured.");
  }

  async function loadModels() {
    const response = await api("/api/v1/models");
    state.models = response.data || [];
    $("#models-table").innerHTML = state.models.length ? state.models.map((model) => {
      const capabilities = model.capabilities || {};
      const enabledCapabilities = ["chat", "streaming", "tools", "vision", "embeddings", "images", "image_edit", "image_variation", "audio"].filter((name) => capabilities[name]).join(", ");
      return `<tr>
        <td><strong>${escapeHtml(model.display_name || model.id)}</strong><div class="muted"><code>${escapeHtml(model.id)}</code></div></td>
        <td>${escapeHtml(model.id.split("/")[0] || "")}</td>
        <td>${escapeHtml(enabledCapabilities || "—")}</td>
        <td>${escapeHtml(model.context_window ? formatNumber(model.context_window) : "—")}</td>
        <td>${escapeHtml(model.source)}</td>
        <td><span class="badge ${model.enabled ? "success" : "danger"}">${model.enabled ? "Enabled" : "Disabled"}</span></td>
        <td><button class="inline-button neutral" type="button" data-model-action="edit" data-model-id="${escapeHtml(model.id)}">Edit</button></td>
      </tr>`;
    }).join("") : emptyRow(7, "No models in the catalog.");
  }

  async function modelCatalogAction(action) {
    setMessage("model-catalog-message", action === "apply" ? "Applying built-in catalog..." : "Probing provider model lists...");
    try {
      const response = await api(`/api/v1/model-catalog/${action}`, {
        method: "POST",
        body: JSON.stringify({}),
      });
      if (action === "apply") {
        const result = response || {};
        setMessage(
          "model-catalog-message",
          `Catalog ${result.catalog_version || ""}: updated ${formatNumber(result.updated || 0)}, skipped ${formatNumber(result.skipped_manual || 0)} manual, unknown ${formatNumber(result.unknown || 0)}.`,
          "success",
        );
        toast("Model catalog applied");
        await loadModels();
      } else {
        const results = response.results || [];
        const discovered = results.reduce((count, item) => count + (item.models || []).length, 0);
        const known = results.reduce((count, item) => count + (item.models || []).filter((model) => model.known).length, 0);
        setMessage("model-catalog-message", `Probe found ${formatNumber(discovered)} model(s); ${formatNumber(known)} matched built-in presets.`, "success");
      }
    } catch (error) {
      setMessage("model-catalog-message", error.message, "error");
    }
  }

  async function loadVirtualModels() {
    const response = await api("/api/v1/virtual-models");
    state.virtualModels = response.data || [];
    $("#virtual-models-table").innerHTML = state.virtualModels.length ? state.virtualModels.map((model) => `
      <tr>
        <td><strong>${escapeHtml(model.display_name || model.id)}</strong><div class="muted">${escapeHtml(model.description || model.id)}</div><small class="muted">${escapeHtml(routingConstraintsSummary(model.constraints))}</small><small class="muted">${escapeHtml(parameterPolicySummary(model.parameter_policy))}</small></td>
        <td>${escapeHtml(model.strategy)}</td>
        <td><span class="badge ${model.enabled ? "success" : "danger"}">${model.enabled ? "Enabled" : "Disabled"}</span></td>
        <td><div class="target-list">${(model.targets || []).length ? model.targets.map((target) => `<div class="target"><span><code>${escapeHtml(target.model_id)}</code><small>priority ${escapeHtml(target.priority)} · weight ${escapeHtml(target.weight)}</small><small>${escapeHtml(routingConstraintsSummary(target.constraints))}</small><small>${escapeHtml(routeTargetConditionsSummary(target.conditions))}</small></span><span class="target-actions"><button class="inline-button neutral" type="button" data-target-action="edit" data-virtual-name="${escapeHtml(model.id)}" data-target-id="${escapeHtml(target.id)}">Edit</button><button class="inline-button" type="button" data-target-action="delete" data-virtual-name="${escapeHtml(model.id)}" data-model-id="${escapeHtml(target.model_id)}">Delete</button></span></div>`).join("") : '<span class="muted">No route targets.</span>'}</div></td>
        <td><div class="action-list">
          <button class="inline-button neutral" type="button" data-virtual-action="edit" data-virtual-name="${escapeHtml(model.id)}">Edit</button>
          <button class="inline-button neutral" type="button" data-virtual-action="add-target" data-virtual-name="${escapeHtml(model.id)}">Add target</button>
          <button class="inline-button" type="button" data-virtual-action="delete" data-virtual-name="${escapeHtml(model.id)}">Delete</button>
        </div></td>
      </tr>`).join("") : emptyRow(5, "No virtual models configured.");
  }

  async function loadKeys() {
    const response = await api("/api/v1/keys");
    state.keys = response.data || [];
    $("#keys-table").innerHTML = state.keys.length ? state.keys.map((key) => `
      <tr>
        <td><strong>${escapeHtml(key.name)}</strong><div class="muted">${escapeHtml(key.id)}</div><small class="muted">${escapeHtml(parameterPolicySummary(key.parameter_policy))}</small></td>
        <td><code>${escapeHtml(key.key_prefix)}</code></td>
        <td>${escapeHtml((key.scopes || []).join(", ") || "—")}</td>
        <td>${escapeHtml((key.allowed_models || []).join(", ") || "All models")}</td>
        <td><span class="stack"><small>RPM ${escapeHtml(key.rpm_limit ?? "∞")}</small><small>TPM ${escapeHtml(key.tpm_limit ?? "∞")}</small><small>Concurrent ${escapeHtml(key.concurrency_limit ?? "∞")}</small></span></td>
        <td>${escapeHtml(formatDate(key.last_used_at))}</td>
        <td><span class="badge ${key.enabled ? "success" : "danger"}">${key.enabled ? "Active" : "Revoked"}</span></td>
        <td><div class="action-list">${key.enabled ? '<button class="inline-button" type="button" data-key-action="revoke" data-key-id="' + escapeHtml(key.id) + '">Revoke</button>' : ""}<button class="inline-button neutral" type="button" data-key-action="edit" data-key-id="${escapeHtml(key.id)}">Edit</button></div></td>
      </tr>`).join("") : emptyRow(8, "No API keys configured.");
  }

  async function loadUsage() {
    const usage = await api("/api/v1/usage");
    const summary = usage.summary || {};
    $("#usage-cards").innerHTML = [
      ["Requests", formatNumber(summary.requests)],
      ["Input tokens", formatNumber(summary.input_tokens)],
      ["Output tokens", formatNumber(summary.output_tokens)],
      ["Cost", formatCost(summary.cost_micros)],
    ].map(([label, value]) => `<article class="card stat-card"><span class="label">${escapeHtml(label)}</span><div class="value">${escapeHtml(value)}</div></article>`).join("");
    renderBreakdown("#usage-model-table", usage.by_model || []);
    renderBreakdown("#usage-key-table", usage.by_api_key || []);
    const logs = await api("/api/v1/logs?limit=50");
    const rows = logs.data || [];
    $("#logs-table").innerHTML = rows.length ? rows.map((log) => `
      <tr>
        <td>${escapeHtml(formatDate(log.created_at))}</td>
        <td>${escapeHtml(log.method)}</td>
        <td><code>${escapeHtml(log.path)}</code></td>
        <td>${escapeHtml(log.resolved_model || log.model || "—")}</td>
        <td><span class="badge ${log.status >= 200 && log.status < 400 ? "success" : "danger"}">${escapeHtml(log.status)}</span></td>
        <td>${escapeHtml(log.latency_ms)} ms</td>
      </tr>`).join("") : emptyRow(6, "No request logs recorded.");
    const audit = await api("/api/v1/audit?limit=100");
    const auditRows = audit.data || [];
    $("#audit-table").innerHTML = auditRows.length ? auditRows.map((entry) => `
      <tr>
        <td>${escapeHtml(formatDate(entry.created_at))}</td>
        <td><strong>${escapeHtml(entry.action)}</strong></td>
        <td>${escapeHtml(entry.resource_type)}${entry.resource_id ? `<div class="muted">${escapeHtml(entry.resource_id)}</div>` : ""}</td>
        <td>${escapeHtml(entry.actor)}</td>
        <td>${escapeHtml(entry.ip || "—")}</td>
      </tr>`).join("") : emptyRow(5, "No audit entries recorded.");
  }

  async function loadSettings() {
    const status = await api("/api/v1/status");
    renderConfiguration(status);
    await probeRuntime();
  }

  function renderConfiguration(status) {
    const cleanup = status.retention_cleanup || {};
    const deleted = cleanup.last_deleted || {};
    const build = status.build || {};
    const schema = status.schema || {};
    const items = [
      ["Version", status.version || "Unknown"],
      ["Build profile", build.profile || "Unknown"],
      ["Build commit", build.commit || "Not set"],
      ["Database schema", schema.compatible
        ? `Compatible (${schema.current_version ?? "none"}/${schema.latest_version ?? "none"})`
        : `Review required (${schema.current_version ?? "none"}/${schema.latest_version ?? "none"})`],
      ["Listen", status.listen],
      ["Remote access", status.allow_remote ? "Allowed" : "Loopback only"],
      ["Web UI", status.web_enabled ? "Enabled" : "Disabled"],
      ["Metrics", status.metrics_enabled ? "Enabled" : "Disabled"],
      ["Anonymous localhost", status.allow_anonymous_localhost ? "Allowed" : "Disabled"],
      ["Request limit", `${formatNumber(status.request_body_limit_bytes)} bytes`],
      ["Log retention", `${formatNumber(status.logging_retention_days)} days`],
      ["Retention cleanup", cleanup.enabled ? "Enabled" : "Disabled"],
      ["Cleanup interval", cleanup.enabled ? `${formatNumber(cleanup.interval_secs)} seconds` : "—"],
      ["Cleanup on start", cleanup.enabled && cleanup.run_on_start ? "Yes" : "No"],
      ["Cleanup last run", formatDate(cleanup.last_run_at)],
      ["Cleanup last window", cleanup.last_run_retention_days == null ? "—" : `${formatNumber(cleanup.last_run_retention_days)} days`],
      ["Cleanup deleted", `${formatNumber(deleted.request_logs_deleted)} logs · ${formatNumber(deleted.usage_records_deleted)} usage · ${formatNumber(deleted.response_states_deleted)} responses`],
      ["Cleanup error", cleanup.last_error || "None"],
      ["Admin token", status.admin_token_configured ? "Configured (hash only)" : "Not configured"],
    ];
    $("#configuration-info").innerHTML = items.map(([label, value]) => `<div><span>${escapeHtml(label)}</span><strong>${escapeHtml(value)}</strong></div>`).join("");
  }

  async function probeRuntime() {
    const health = $("#runtime-health");
    const ready = $("#runtime-ready");
    const admin = $("#runtime-admin");
    setRuntimeState(health, "Checking...");
    setRuntimeState(ready, "Checking...");
    setRuntimeState(admin, "Checking...");
    const checks = await Promise.allSettled([
      publicApi("/healthz"),
      publicApi("/readyz"),
      api("/api/v1/overview"),
    ]);
    setRuntimeState(health, checks[0].status === "fulfilled" ? "Healthy" : "Unavailable", checks[0].status === "fulfilled");
    setRuntimeState(ready, checks[1].status === "fulfilled" ? "Ready" : "Unavailable", checks[1].status === "fulfilled");
    setRuntimeState(admin, checks[2].status === "fulfilled" ? "Authenticated" : "Unavailable", checks[2].status === "fulfilled");
    const failures = checks.filter((check) => check.status === "rejected");
    setMessage("runtime-message", failures.length ? failures.map((check) => check.reason.message).join(" ") : "All runtime checks passed.", failures.length ? "error" : "success");
  }

  function setRuntimeState(element, value, healthy = null) {
    element.textContent = value;
    element.className = healthy === null ? "" : healthy ? "runtime-ok" : "runtime-error";
  }

  function renderBreakdown(selector, rows) {
    $(selector).innerHTML = rows.length ? rows.map((row) => `
      <tr><td><code>${escapeHtml(row.key || "Unknown")}</code></td><td>${formatNumber(row.requests)}</td><td>${formatNumber(Number(row.input_tokens || 0) + Number(row.output_tokens || 0))}</td><td>${escapeHtml(formatCost(row.cost_micros))}</td></tr>
    `).join("") : emptyRow(4, "No usage recorded.");
  }

  function emptyRow(columns, message) {
    return `<tr><td colspan="${columns}" class="muted">${escapeHtml(message)}</td></tr>`;
  }

  function playgroundErrorMessage(status, body) {
    const detail = body?.error?.message || body?.message || body?.error || "";
    const suffix = typeof detail === "string" ? detail : "";
    if (status === 401) return `401 Unauthorized${suffix ? `: ${suffix}` : ""}`;
    if (status === 413) return `413 Payload too large${suffix ? `: ${suffix}` : ""}`;
    if (status === 429) return `429 Rate limited${suffix ? `: ${suffix}` : ""}`;
    if (status === 400 && /unsupported/i.test(suffix)) return `Unsupported request: ${suffix}`;
    return suffix || `Request failed (${status})`;
  }

  function playgroundHeaders(body = false) {
    const headers = new Headers({ Accept: "application/json, text/event-stream" });
    if (body) headers.set("Content-Type", "application/json");
    if (state.playgroundKey) headers.set("Authorization", `Bearer ${state.playgroundKey}`);
    return headers;
  }

  async function readResponseBody(response) {
    const text = await response.text();
    if (!text) return null;
    try {
      return JSON.parse(text);
    } catch (_) {
      return { message: text.slice(0, 400) };
    }
  }

  async function playgroundJson(path, options = {}) {
    const response = await fetch(path, {
      ...options,
      headers: new Headers(options.headers || playgroundHeaders(Boolean(options.body))),
    });
    const body = await readResponseBody(response);
    if (!response.ok) {
      const error = new Error(playgroundErrorMessage(response.status, body));
      error.status = response.status;
      throw error;
    }
    return body;
  }

  async function fetchPlaygroundResponse(path, options = {}) {
    const response = await fetch(path, {
      ...options,
      headers: new Headers(options.headers || playgroundHeaders(options.body instanceof FormData)),
    });
    if (!response.ok) {
      const body = await readResponseBody(response);
      const error = new Error(playgroundErrorMessage(response.status, body));
      error.status = response.status;
      throw error;
    }
    return response;
  }

  function textFromContent(content) {
    if (typeof content === "string") return content;
    if (!Array.isArray(content)) return "";
    return content.map((part) => {
      if (typeof part === "string") return part;
      if (typeof part?.text === "string") return part.text;
      if (typeof part?.content === "string") return part.content;
      return "";
    }).join("");
  }

  function parsePlaygroundTools(raw) {
    const text = String(raw || "").trim();
    if (!text) return [];
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch (_) {
      throw new Error("Tools must be a valid JSON array.");
    }
    if (!Array.isArray(parsed)) throw new Error("Tools must be a JSON array.");
    return parsed.map((tool, index) => {
      if (!tool || typeof tool !== "object" || Array.isArray(tool)) {
        throw new Error(`Tool ${index + 1} must be an object.`);
      }
      const source = tool.function && typeof tool.function === "object" ? tool.function : tool;
      const name = typeof source.name === "string" ? source.name.trim() : "";
      if (!name) throw new Error(`Tool ${index + 1} must include a non-empty name.`);
      if (source.description != null && typeof source.description !== "string") {
        throw new Error(`Tool ${name} description must be a string.`);
      }
      const parameters = source.parameters ?? source.input_schema ?? { type: "object", properties: {} };
      if (!parameters || typeof parameters !== "object" || Array.isArray(parameters)) {
        throw new Error(`Tool ${name} parameters must be a JSON Schema object.`);
      }
      return {
        name,
        description: source.description || "",
        parameters,
      };
    });
  }

  function playgroundToolChoice(choice, toolName, protocol, tools) {
    if (!tools.length) {
      if (choice !== "auto") throw new Error("Add at least one tool before selecting a tool choice.");
      return null;
    }
    if (choice === "auto") return "auto";
    if (choice === "none") {
      if (protocol === "anthropic") {
        throw new Error("Anthropic Messages does not support tool_choice 'none'.");
      }
      return "none";
    }
    if (choice === "required") return protocol === "anthropic" ? { type: "any" } : "required";
    if (choice === "function") {
      const name = String(toolName || "").trim();
      if (!name) throw new Error("Enter a function tool name for a specific tool choice.");
      if (!tools.some((tool) => tool.name === name)) {
        throw new Error(`Tool choice '${name}' is not present in the tools JSON.`);
      }
      if (protocol === "anthropic") return { type: "tool", name };
      if (protocol === "responses") return { type: "function", name };
      return { type: "function", function: { name } };
    }
    throw new Error("Choose a supported tool choice.");
  }

  function playgroundToolPayload(tools, protocol) {
    if (protocol === "anthropic") {
      return tools.map((tool) => {
        const payload = { name: tool.name, input_schema: tool.parameters };
        if (tool.description) payload.description = tool.description;
        return payload;
      });
    }
    if (protocol === "responses") {
      return tools.map((tool) => {
        const payload = { type: "function", name: tool.name, parameters: tool.parameters };
        if (tool.description) payload.description = tool.description;
        return payload;
      });
    }
    return tools.map((tool) => ({
      type: "function",
      function: {
        name: tool.name,
        ...(tool.description ? { description: tool.description } : {}),
        parameters: tool.parameters,
      },
    }));
  }

  function buildPlaygroundRequest(form) {
    const protocol = String(form.get("protocol") || "chat");
    const model = String(form.get("model") || "").trim();
    const prompt = String(form.get("prompt") || "");
    const system = String(form.get("system") || "").trim();
    const stream = $("#playground-stream").checked;
    let temperature = optionalNumber(form.get("temperature"));
    const maxTokens = optionalNumber(form.get("max_tokens"), true);
    if (temperature !== null && temperature > 2) throw new Error("Temperature must be between 0 and 2.");
    const tools = parsePlaygroundTools(form.get("tools"));
    const body = { model, stream };
    if (temperature !== null) body.temperature = temperature;
    if (protocol === "chat") {
      body.messages = [];
      if (system) body.messages.push({ role: "system", content: system });
      body.messages.push({ role: "user", content: prompt });
      if (maxTokens !== null) body.max_tokens = maxTokens;
    } else if (protocol === "responses") {
      body.input = prompt;
      if (system) body.instructions = system;
      if (maxTokens !== null) body.max_output_tokens = maxTokens;
    } else if (protocol === "anthropic") {
      body.messages = [{ role: "user", content: prompt }];
      body.max_tokens = maxTokens ?? 4096;
      if (system) body.system = system;
    } else {
      throw new Error(`Unsupported Playground protocol '${protocol}'.`);
    }
    if (tools.length) {
      body.tools = playgroundToolPayload(tools, protocol);
      const choice = playgroundToolChoice(
        String(form.get("tool_choice") || "auto"),
        form.get("tool_name"),
        protocol,
        tools,
      );
      if (choice !== null) body.tool_choice = choice;
    } else if (String(form.get("tool_choice") || "auto") !== "auto") {
      throw new Error("Add at least one tool before selecting a tool choice.");
    }
    return { protocol, body };
  }

  function playgroundToolCallText(name, argumentsValue) {
    const argumentsText = typeof argumentsValue === "string"
      ? argumentsValue
      : JSON.stringify(argumentsValue ?? {});
    return `[tool call: ${name || "function"}] ${argumentsText}`;
  }

  function playgroundOutputText(body, protocol) {
    if (!body) return "";
    if (protocol === "chat") {
      const message = body.choices?.[0]?.message || {};
      const text = textFromContent(message.content);
      const calls = Array.isArray(message.tool_calls)
        ? message.tool_calls.map((call) => playgroundToolCallText(
          call?.function?.name || call?.name,
          call?.function?.arguments ?? call?.arguments,
        ))
        : [];
      return [text, ...calls].filter(Boolean).join("\n");
    }
    if (protocol === "anthropic") {
      const blocks = Array.isArray(body.content) ? body.content : [];
      return blocks.map((block) => {
        if (block?.type === "text") return block.text || "";
        if (block?.type === "tool_use") return playgroundToolCallText(block.name, block.input);
        return "";
      }).filter(Boolean).join("\n");
    }
    if (typeof body.output_text === "string" && body.output_text) return body.output_text;
    const output = Array.isArray(body.output) ? body.output : [];
    return output.map((item) => {
      if (item?.type === "message") return textFromContent(item.content);
      if (item?.type === "function_call") {
        const name = item.name || "function";
        const argumentsText = item.arguments || "{}";
        return `[tool call: ${name}] ${argumentsText}`;
      }
      return "";
    }).filter(Boolean).join("\n");
  }

  function updatePlaygroundPreview() {
    const preview = $("#playground-request-preview");
    try {
      const { body } = buildPlaygroundRequest(new FormData($("#playground-form")));
      preview.textContent = JSON.stringify(body, null, 2);
    } catch (error) {
      preview.textContent = `Invalid request preview: ${error.message}`;
    }
  }

  function setPlaygroundTab(tab) {
    $$(".playground-tab").forEach((button) => button.classList.toggle("active", button.dataset.playgroundTab === tab));
    $$("[data-playground-panel]").forEach((panel) => {
      panel.hidden = panel.dataset.playgroundPanel !== tab;
    });
    if (tab === "images") updateImageOperation();
    if (tab === "audio") updateAudioOperation();
  }

  function fileMetadata(file) {
    return file ? { name: file.name, size: file.size, type: file.type || "unknown" } : null;
  }

  function validatePlaygroundFile(file, kind, required) {
    if (!file) {
      if (required) throw new Error(`${kind === "image" ? "Image" : "Audio"} file is required.`);
      return null;
    }
    if (!file.size) throw new Error(`${kind === "image" ? "Image" : "Audio"} file must not be empty.`);
    if (file.size > PLAYGROUND_MAX_UPLOAD_BYTES) {
      throw new Error(`${kind === "image" ? "Image" : "Audio"} file exceeds the 10 MiB browser limit.`);
    }
    const type = String(file.type || "").toLowerCase();
    const name = String(file.name || "").toLowerCase();
    if (kind === "image") {
      const validType = type ? IMAGE_UPLOAD_TYPES.has(type) : [".png", ".jpg", ".jpeg", ".webp", ".avif"].some((suffix) => name.endsWith(suffix));
      if (!validType) throw new Error("Image must be PNG, JPEG, WebP, or AVIF.");
    } else {
      const validExtension = AUDIO_UPLOAD_EXTENSIONS.some((suffix) => name.endsWith(suffix));
      const validType = type.startsWith("audio/") || type === "video/mp4" || type === "application/octet-stream";
      if (!validType && !validExtension) throw new Error("Choose a supported audio file.");
    }
    return file;
  }

  function imagePreviewData(form) {
    const operation = String(form.get("operation") || "generations");
    const fields = {
      model: String(form.get("model") || "").trim(),
      n: String(form.get("n") || "1"),
      size: String(form.get("size") || ""),
      response_format: String(form.get("response_format") || ""),
    };
    const prompt = String(form.get("prompt") || "").trim();
    const user = String(form.get("user") || "").trim();
    if (prompt && operation !== "variations") fields.prompt = prompt;
    if (user) fields.user = user;
    if (operation === "generations") {
      fields.quality = String(form.get("quality") || "");
      fields.style = String(form.get("style") || "");
    }
    return {
      operation,
      fields,
      files: {
        image: fileMetadata($("#playground-images-image").files[0]),
        mask: operation === "edits" ? fileMetadata($("#playground-images-mask").files[0]) : null,
      },
    };
  }

  function updateImagePreview() {
    const preview = $("#playground-images-preview");
    try {
      preview.textContent = JSON.stringify(imagePreviewData(new FormData($("#playground-images-form"))), null, 2);
    } catch (error) {
      preview.textContent = `Invalid image request preview: ${error.message}`;
    }
  }

  function updateImageOperation() {
    const operation = $("#playground-images-operation").value;
    $("#playground-images-image-field").hidden = operation === "generations";
    $("#playground-images-mask-field").hidden = operation !== "edits";
    $("#playground-images-quality-field").hidden = operation !== "generations";
    $("#playground-images-style-field").hidden = operation !== "generations";
    $("#playground-images-prompt").placeholder = operation === "variations"
      ? "Not used for variations"
      : "Required for generations and edits";
    updateImagePreview();
  }

  function buildImageRequest(form) {
    const operation = String(form.get("operation") || "generations");
    const model = String(form.get("model") || "").trim();
    if (!model) throw new Error("Choose an image model first.");
    const n = optionalNumber(form.get("n"), true) ?? 1;
    if (n < 1 || n > 10) throw new Error("Image count must be between 1 and 10.");
    const size = String(form.get("size") || "").trim();
    const responseFormat = String(form.get("response_format") || "url");
    const user = String(form.get("user") || "").trim();
    const fields = { model, n, size, response_format: responseFormat };
    if (user) fields.user = user;
    if (operation === "generations") {
      const prompt = String(form.get("prompt") || "").trim();
      if (!prompt) throw new Error("A prompt is required for image generations.");
      fields.prompt = prompt;
      fields.quality = String(form.get("quality") || "standard");
      fields.style = String(form.get("style") || "vivid");
      return { endpoint: "/v1/images/generations", kind: "json", body: fields };
    }
    const image = validatePlaygroundFile($("#playground-images-image").files[0], "image", true);
    const prompt = String(form.get("prompt") || "").trim();
    if (operation === "edits" && !prompt) throw new Error("A prompt is required for image edits.");
    const mask = operation === "edits"
      ? validatePlaygroundFile($("#playground-images-mask").files[0], "image", false)
      : null;
    if (mask && image.size + mask.size > PLAYGROUND_MAX_UPLOAD_BYTES) {
      throw new Error("Image and mask together exceed the 10 MiB browser limit.");
    }
    if (operation === "edits" && mask && mask.type && !IMAGE_UPLOAD_TYPES.has(mask.type.toLowerCase())) {
      throw new Error("Mask must be PNG, JPEG, WebP, or AVIF.");
    }
    if (operation !== "edits" && operation !== "variations") throw new Error("Choose a supported image operation.");
    if (operation === "edits") fields.prompt = prompt;
    const body = new FormData();
    Object.entries(fields).forEach(([key, value]) => body.append(key, String(value)));
    body.append("image", image, image.name);
    if (mask) body.append("mask", mask, mask.name);
    return {
      endpoint: operation === "edits" ? "/v1/images/edits" : "/v1/images/variations",
      kind: "multipart",
      body,
    };
  }

  function safeMediaUrl(value) {
    if (typeof value !== "string" || !value) return null;
    if (/^data:image\/(?:png|jpeg|webp|avif);base64,/i.test(value)) return value;
    try {
      const url = new URL(value, window.location.href);
      return ["http:", "https:"].includes(url.protocol) ? url.toString() : null;
    } catch (_) {
      return null;
    }
  }

  function addMediaActions(container, url, filename) {
    const actions = document.createElement("div");
    actions.className = "playground-media-actions";
    const copy = document.createElement("button");
    copy.className = "button secondary";
    copy.type = "button";
    copy.textContent = "Copy URL/data";
    copy.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(url);
        toast("Media reference copied");
      } catch (_) {
        toast("Copy failed; use the download link");
      }
    });
    const download = document.createElement("a");
    download.className = "button secondary";
    download.href = url;
    download.download = filename;
    download.textContent = "Download";
    actions.append(copy, download);
    container.append(actions);
  }

  function renderImageResult(body) {
    const output = $("#playground-images-output");
    output.replaceChildren();
    const items = Array.isArray(body?.data) ? body.data : [];
    if (body?.revised_prompt) {
      const revised = document.createElement("p");
      revised.textContent = `Revised prompt: ${body.revised_prompt}`;
      output.append(revised);
    }
    if (!items.length) {
      output.textContent = "The image response did not contain data.";
      return;
    }
    items.forEach((item, index) => {
      const card = document.createElement("div");
      card.className = "playground-media-item";
      const raw = item?.b64_json || item?.url;
      const url = item?.b64_json
        ? (String(raw).startsWith("data:") ? raw : `data:image/png;base64,${raw}`)
        : safeMediaUrl(raw);
      if (url) {
        const image = document.createElement("img");
        image.src = url;
        image.alt = `Generated image ${index + 1}`;
        image.loading = "lazy";
        card.append(image);
        addMediaActions(card, url, `openresponsor-image-${index + 1}.png`);
      } else {
        const message = document.createElement("p");
        message.textContent = raw ? "The returned media URL was not safe to preview." : "Image item has no url or b64_json.";
        card.append(message);
      }
      output.append(card);
    });
  }

  function clearImageResult() {
    $("#playground-images-output").textContent = "Choose an image operation and send a request.";
    $("#playground-images-result-heading").textContent = "No request yet";
    $("#playground-images-status").textContent = "—";
    $("#playground-images-duration").textContent = "—";
    setMessage("playground-images-message", "Image result cleared.", "success");
  }

  async function sendImageRequest(event) {
    event.preventDefault();
    if (!state.playgroundKey) {
      setMessage("playground-images-message", "Enter a client API key first.", "error");
      return;
    }
    let request;
    try {
      request = buildImageRequest(new FormData(event.currentTarget));
    } catch (error) {
      setMessage("playground-images-message", error.message, "error");
      return;
    }
    if (state.playgroundRequestController) state.playgroundRequestController.abort();
    const controller = new AbortController();
    state.playgroundRequestController = controller;
    const started = performance.now();
    const operation = $("#playground-images-operation").value;
    $("#playground-images-result-heading").textContent = `Image ${operation} request`;
    $("#playground-images-status").textContent = "In progress";
    $("#playground-images-duration").textContent = "—";
    setMessage("playground-images-message", "Sending...");
    $("#playground-images-output").textContent = "Waiting for image response...";
    try {
      const response = await fetchPlaygroundResponse(request.endpoint, {
        method: "POST",
        headers: playgroundHeaders(request.kind === "json"),
        body: request.body,
        signal: controller.signal,
      });
      const body = await readResponseBody(response);
      renderImageResult(body);
      $("#playground-images-status").textContent = "Completed";
      setMessage("playground-images-message", "Image request completed.", "success");
    } catch (error) {
      $("#playground-images-status").textContent = error.name === "AbortError" ? "Cancelled" : (error.status ? `Error ${error.status}` : "Error");
      setMessage("playground-images-message", error.name === "AbortError" ? "Image request cancelled." : error.message, "error");
      $("#playground-images-output").textContent = error.message;
    } finally {
      $("#playground-images-duration").textContent = `${formatNumber(Math.max(0, Math.round(performance.now() - started)))} ms`;
      if (state.playgroundRequestController === controller) state.playgroundRequestController = null;
    }
  }

  function audioPreviewData(form) {
    const operation = String(form.get("operation") || "transcriptions");
    const fields = { model: String(form.get("model") || "").trim() };
    const file = $("#playground-audio-file").files[0];
    if (operation === "transcriptions") {
      fields.language = String(form.get("language") || "").trim();
      fields.prompt = String(form.get("prompt") || "");
      fields.response_format = String(form.get("response_format") || "");
      return { operation, fields, file: fileMetadata(file) };
    }
    fields.input = String(form.get("input") || "");
    fields.voice = String(form.get("voice") || "");
    fields.response_format = String(form.get("speech_response_format") || "");
    fields.speed = String(form.get("speed") || "");
    return { operation, fields };
  }

  function updateAudioPreview() {
    const preview = $("#playground-audio-preview");
    try {
      preview.textContent = JSON.stringify(audioPreviewData(new FormData($("#playground-audio-form"))), null, 2);
    } catch (error) {
      preview.textContent = `Invalid audio request preview: ${error.message}`;
    }
  }

  function updateAudioOperation() {
    const speech = $("#playground-audio-operation").value === "speech";
    $("#playground-audio-transcription-fields").hidden = speech;
    $("#playground-audio-speech-fields").hidden = !speech;
    updateAudioPreview();
  }

  function buildAudioRequest(form) {
    const operation = String(form.get("operation") || "transcriptions");
    const model = String(form.get("model") || "").trim();
    if (!model) throw new Error("Choose an audio model first.");
    if (operation === "transcriptions") {
      const file = validatePlaygroundFile($("#playground-audio-file").files[0], "audio", true);
      const responseFormat = String(form.get("response_format") || "json");
      const body = new FormData();
      body.append("file", file, file.name);
      body.append("model", model);
      ["language", "prompt"].forEach((field) => {
        const value = String(form.get(field) || "");
        if (value.trim()) body.append(field, value);
      });
      body.append("response_format", responseFormat);
      return { endpoint: "/v1/audio/transcriptions", kind: "multipart", body };
    }
    if (operation !== "speech") throw new Error("Choose a supported audio operation.");
    const input = String(form.get("input") || "").trim();
    if (!input) throw new Error("Speech input is required.");
    const speed = optionalNumber(form.get("speed")) ?? 1;
    if (speed < 0.25 || speed > 4) throw new Error("Speech speed must be between 0.25 and 4.");
    return {
      endpoint: "/v1/audio/speech",
      kind: "json",
      body: {
        model,
        input,
        voice: String(form.get("voice") || "alloy").trim() || "alloy",
        response_format: String(form.get("speech_response_format") || "mp3"),
        speed,
      },
    };
  }

  function renderAudioText(text, isJson) {
    const output = $("#playground-audio-output");
    output.replaceChildren();
    const pre = document.createElement("pre");
    pre.className = "playground-output";
    pre.textContent = isJson ? JSON.stringify(text, null, 2) : text;
    output.append(pre);
  }

  function renderAudioSpeech(blob, contentType) {
    if (state.playgroundAudioObjectUrl) URL.revokeObjectURL(state.playgroundAudioObjectUrl);
    state.playgroundAudioObjectUrl = URL.createObjectURL(blob);
    const output = $("#playground-audio-output");
    output.replaceChildren();
    const audio = document.createElement("audio");
    audio.controls = true;
    audio.src = state.playgroundAudioObjectUrl;
    audio.preload = "metadata";
    const details = document.createElement("p");
    details.textContent = `${formatNumber(blob.size)} bytes · ${contentType || blob.type || "audio/octet-stream"}`;
    const actions = document.createElement("div");
    actions.className = "playground-media-actions";
    const download = document.createElement("a");
    download.className = "button secondary";
    download.href = state.playgroundAudioObjectUrl;
    download.download = "openresponsor-speech";
    download.textContent = "Download audio";
    actions.append(download);
    output.append(audio, details, actions);
  }

  function clearAudioResult() {
    if (state.playgroundAudioObjectUrl) {
      URL.revokeObjectURL(state.playgroundAudioObjectUrl);
      state.playgroundAudioObjectUrl = null;
    }
    $("#playground-audio-output").textContent = "Choose transcription or speech and send a request.";
    $("#playground-audio-result-heading").textContent = "No request yet";
    $("#playground-audio-status").textContent = "—";
    $("#playground-audio-duration").textContent = "—";
    setMessage("playground-audio-message", "Audio result cleared.", "success");
  }

  async function sendAudioRequest(event) {
    event.preventDefault();
    if (!state.playgroundKey) {
      setMessage("playground-audio-message", "Enter a client API key first.", "error");
      return;
    }
    let request;
    try {
      request = buildAudioRequest(new FormData(event.currentTarget));
    } catch (error) {
      setMessage("playground-audio-message", error.message, "error");
      return;
    }
    if (state.playgroundRequestController) state.playgroundRequestController.abort();
    const controller = new AbortController();
    state.playgroundRequestController = controller;
    const started = performance.now();
    const operation = $("#playground-audio-operation").value;
    $("#playground-audio-result-heading").textContent = `Audio ${operation} request`;
    $("#playground-audio-status").textContent = "In progress";
    $("#playground-audio-duration").textContent = "—";
    setMessage("playground-audio-message", "Sending...");
    $("#playground-audio-output").textContent = "Waiting for audio response...";
    try {
      const response = await fetchPlaygroundResponse(request.endpoint, {
        method: "POST",
        headers: playgroundHeaders(request.kind === "json"),
        body: request.kind === "json" ? JSON.stringify(request.body) : request.body,
        signal: controller.signal,
      });
      if (operation === "speech") {
        const blob = await response.blob();
        renderAudioSpeech(blob, response.headers.get("content-type"));
      } else {
        const contentType = response.headers.get("content-type") || "";
        const text = await response.text();
        let parsed = null;
        if (contentType.includes("json") || text.trim().startsWith("{")) {
          try {
            parsed = JSON.parse(text);
          } catch (_) {
            parsed = null;
          }
        }
        renderAudioText(parsed ?? text, Boolean(parsed));
      }
      $("#playground-audio-status").textContent = "Completed";
      setMessage("playground-audio-message", "Audio request completed.", "success");
    } catch (error) {
      $("#playground-audio-status").textContent = error.name === "AbortError" ? "Cancelled" : (error.status ? `Error ${error.status}` : "Error");
      setMessage("playground-audio-message", error.name === "AbortError" ? "Audio request cancelled." : error.message, "error");
      $("#playground-audio-output").textContent = error.message;
    } finally {
      $("#playground-audio-duration").textContent = `${formatNumber(Math.max(0, Math.round(performance.now() - started)))} ms`;
      if (state.playgroundRequestController === controller) state.playgroundRequestController = null;
    }
  }

  function playgroundUsageText(usage) {
    if (!usage || typeof usage !== "object") return "";
    const input = usage.input_tokens ?? usage.prompt_tokens;
    const output = usage.output_tokens ?? usage.completion_tokens;
    const total = usage.total_tokens ?? (Number.isFinite(Number(input)) && Number.isFinite(Number(output))
      ? Number(input) + Number(output)
      : null);
    const parts = [];
    if (input != null) parts.push(`input ${formatNumber(input)}`);
    if (output != null) parts.push(`output ${formatNumber(output)}`);
    if (total != null) parts.push(`total ${formatNumber(total)}`);
    return parts.length ? `Usage: ${parts.join(" · ")}` : "";
  }

  function setPlaygroundOutput(text) {
    $("#playground-output").textContent = text || "No text output.";
  }

  function renderPlaygroundModels() {
    ["playground-model", "playground-images-model", "playground-audio-model"].forEach((id) => {
      const select = $(`#${id}`);
      if (!select) return;
      const previous = select.value;
      select.replaceChildren();
      if (!state.playgroundModels.length) {
        const option = document.createElement("option");
        option.value = "";
        option.textContent = state.playgroundKey ? "No enabled models available" : "Enter a client API key to load models";
        select.append(option);
        return;
      }
      state.playgroundModels.forEach((model) => {
        const option = document.createElement("option");
        option.value = model.id;
        option.textContent = model.display_name ? `${model.display_name} (${model.id})` : model.id;
        select.append(option);
      });
      if (state.playgroundModels.some((model) => model.id === previous)) select.value = previous;
    });
  }

  async function loadPlaygroundModels() {
    if (!state.playgroundKey) {
      state.playgroundModels = [];
      renderPlaygroundModels();
      setMessage("playground-key-message", "Enter a client API key to load enabled models.");
      return;
    }
    setMessage("playground-key-message", "Loading enabled models...");
    try {
      const response = await playgroundJson("/v1/models");
      state.playgroundModels = Array.isArray(response?.data) ? response.data.filter((model) => model?.id) : [];
      renderPlaygroundModels();
      setMessage("playground-key-message", `Loaded ${formatNumber(state.playgroundModels.length)} enabled model(s).`, "success");
    } catch (error) {
      state.playgroundModels = [];
      renderPlaygroundModels();
      setMessage("playground-key-message", error.message, "error");
    }
  }

  async function loadPlayground() {
    const input = $("#playground-api-key");
    input.value = state.playgroundKey;
    renderPlaygroundModels();
    if (state.playgroundKey) await loadPlaygroundModels();
    else setMessage("playground-key-message", "The client API key is kept only in this browser tab.");
  }

  async function savePlaygroundKey(event) {
    event.preventDefault();
    const key = $("#playground-api-key").value.trim();
    if (!key) {
      clearPlaygroundKey();
      return;
    }
    state.playgroundKey = key;
    sessionStorage.setItem(PLAYGROUND_KEY_STORAGE_KEY, key);
    setMessage("playground-key-message", "Client API key saved for this tab. Loading models...");
    await loadPlaygroundModels();
  }

  function clearPlaygroundKey() {
    if (state.playgroundRequestController) state.playgroundRequestController.abort();
    state.playgroundRequestController = null;
    clearImageResult();
    clearAudioResult();
    state.playgroundKey = "";
    sessionStorage.removeItem(PLAYGROUND_KEY_STORAGE_KEY);
    $("#playground-api-key").value = "";
    $("#playground-system").value = "";
    $("#playground-prompt").value = "";
    $("#playground-tools").value = "";
    $("#playground-images-form").reset();
    $("#playground-audio-form").reset();
    updateImageOperation();
    updateAudioOperation();
    state.playgroundModels = [];
    renderPlaygroundModels();
    setPlaygroundOutput("Enter a client API key and send a request to see the gateway response.");
    $("#playground-result-heading").textContent = "No request yet";
    $("#playground-status").textContent = "—";
    $("#playground-duration").textContent = "—";
    $("#playground-usage").textContent = "";
    updatePlaygroundPreview();
    setMessage("playground-key-message", "Client API key cleared from this browser tab.", "success");
  }

  function updatePlaygroundProtocol() {
    const protocol = $("#playground-protocol").value;
    $("#playground-system-label").textContent = protocol === "responses" ? "Instructions" : "System message";
    const noneOption = $("#playground-tool-choice option[value='none']");
    noneOption.disabled = protocol === "anthropic";
    if (protocol === "anthropic" && $("#playground-tool-choice").value === "none") {
      $("#playground-tool-choice").value = "auto";
    }
    $("#playground-tool-name-field").hidden = $("#playground-tool-choice").value !== "function";
    updatePlaygroundPreview();
  }

  function normalizePlaygroundStreamEvent(sseEvent) {
    const data = sseEvent.data.trim();
    if (!data) return { empty: true };
    if (data === "[DONE]") return { done: true };
    let payload;
    try {
      payload = JSON.parse(data);
    } catch (_) {
      throw new Error("Invalid SSE JSON received from gateway.");
    }
    const type = sseEvent.name || payload.type || "";
    if (payload.error || type === "error") {
      throw new Error(payload.error?.message || "Gateway stream error.");
    }
    return { done: false, payload, type };
  }

  async function consumePlaygroundStream(response, onEvent) {
    if (!response.body) throw new Error("Streaming response body is unavailable.");
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let eventName = "";
    let dataLines = [];
    const dispatch = () => {
      if (!dataLines.length) {
        eventName = "";
        return;
      }
      const event = { name: eventName, data: dataLines.join("\n") };
      eventName = "";
      dataLines = [];
      onEvent(event);
    };
    try {
      while (true) {
        const result = await reader.read();
        buffer += decoder.decode(result.value || new Uint8Array(), { stream: !result.done });
        while (true) {
          const newline = buffer.indexOf("\n");
          if (newline < 0) break;
          let line = buffer.slice(0, newline);
          buffer = buffer.slice(newline + 1);
          if (line.endsWith("\r")) line = line.slice(0, -1);
          if (!line) {
            dispatch();
          } else if (line.startsWith(":")) {
            continue;
          } else if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
        }
        if (result.done) break;
      }
      if (buffer) {
        const line = buffer.endsWith("\r") ? buffer.slice(0, -1) : buffer;
        if (line.startsWith("event:")) eventName = line.slice(6).trim();
        else if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
      }
      dispatch();
    } finally {
      reader.releaseLock();
    }
  }

  async function runPlayground(event) {
    event.preventDefault();
    if (!state.playgroundKey) {
      setMessage("playground-message", "Enter a client API key first.", "error");
      setMessage("playground-key-message", "A client API key is required for /v1 requests.", "error");
      return;
    }
    const form = new FormData(event.currentTarget);
    const model = String(form.get("model") || "").trim();
    const prompt = String(form.get("prompt") || "");
    if (!model) {
      setMessage("playground-message", "Choose a model first.", "error");
      return;
    }
    if (!prompt.trim()) {
      setMessage("playground-message", "A user prompt is required.", "error");
      return;
    }
    let request;
    try {
      request = buildPlaygroundRequest(form);
    } catch (error) {
      setMessage("playground-message", error.message, "error");
      return;
    }
    const { protocol, body } = request;
    const stream = body.stream;
    const endpoint = protocol === "chat"
      ? "/v1/chat/completions"
      : protocol === "responses" ? "/v1/responses" : "/v1/messages";
    if (state.playgroundRequestController) state.playgroundRequestController.abort();
    const controller = new AbortController();
    state.playgroundRequestController = controller;
    const started = performance.now();
    setMessage("playground-message", "Sending...");
    const protocolName = protocol === "chat"
      ? "Chat Completions"
      : protocol === "responses" ? "Responses" : "Anthropic Messages";
    $("#playground-result-heading").textContent = `${protocolName} request`;
    $("#playground-status").textContent = "In progress";
    $("#playground-duration").textContent = "—";
    $("#playground-usage").textContent = "";
    setPlaygroundOutput("");
    try {
      const response = await fetch(endpoint, {
        method: "POST",
        headers: playgroundHeaders(true),
        body: JSON.stringify(body),
        signal: controller.signal,
      });
      if (!response.ok) {
        const errorBody = await readResponseBody(response);
        const error = new Error(playgroundErrorMessage(response.status, errorBody));
        error.status = response.status;
        throw error;
      }
      let output = "";
      let usage = null;
      if (stream) {
        const streamState = { text: "", toolCalls: new Map() };
        const renderStreamOutput = () => {
          const calls = Array.from(streamState.toolCalls.values()).map((call) => playgroundToolCallText(call.name, call.arguments));
          return [streamState.text, ...calls].filter(Boolean).join("\n");
        };
        await consumePlaygroundStream(response, (sseEvent) => {
          const normalized = normalizePlaygroundStreamEvent(sseEvent);
          if (normalized.empty || normalized.done) return;
          const { payload, type } = normalized;
          usage = payload.usage || payload.message?.usage || usage;
          if (protocol === "chat") {
            const delta = textFromContent(payload.choices?.[0]?.delta?.content);
            if (delta) streamState.text += delta;
            const toolCalls = payload.choices?.[0]?.delta?.tool_calls;
            if (Array.isArray(toolCalls)) {
              toolCalls.forEach((call, index) => {
                const key = `chat-${call?.index ?? index}`;
                const current = streamState.toolCalls.get(key) || { name: "", arguments: "" };
                if (call?.function?.name) current.name = call.function.name;
                if (typeof call?.function?.arguments === "string") current.arguments += call.function.arguments;
                streamState.toolCalls.set(key, current);
              });
            }
          } else if (type === "response.output_text.delta") {
            streamState.text += typeof payload.delta === "string" ? payload.delta : "";
          } else if (type === "response.output_text.done" && !streamState.text) {
            streamState.text = typeof payload.text === "string" ? payload.text : streamState.text;
          } else if (type === "response.output_item.added" || type === "response.output_item.done") {
            const item = payload.item;
            if (item?.type === "function_call") {
              const key = item.id || item.call_id || `responses-${payload.output_index ?? streamState.toolCalls.size}`;
              const current = streamState.toolCalls.get(key) || { name: "", arguments: "" };
              current.name = item.name || current.name;
              if (item.arguments != null) current.arguments = typeof item.arguments === "string" ? item.arguments : JSON.stringify(item.arguments);
              streamState.toolCalls.set(key, current);
            }
          } else if (type === "response.function_call_arguments.delta") {
            const key = payload.item_id || `responses-${payload.output_index ?? streamState.toolCalls.size}`;
            const current = streamState.toolCalls.get(key) || { name: "", arguments: "" };
            if (typeof payload.delta === "string") current.arguments += payload.delta;
            streamState.toolCalls.set(key, current);
          } else if (type === "response.function_call_arguments.done") {
            const key = payload.item_id || `responses-${payload.output_index ?? streamState.toolCalls.size}`;
            const current = streamState.toolCalls.get(key) || { name: "", arguments: "" };
            if (payload.arguments != null) current.arguments = typeof payload.arguments === "string" ? payload.arguments : JSON.stringify(payload.arguments);
            streamState.toolCalls.set(key, current);
          } else if (type === "response.completed") {
            usage = payload.response?.usage || payload.usage || usage;
          } else if (type === "response.failed") {
            throw new Error(payload.response?.error?.message || payload.error?.message || "Gateway stream error.");
          } else if (protocol === "anthropic" && type === "content_block_start") {
            const block = payload.content_block;
            if (block?.type === "tool_use") {
              const key = `anthropic-${payload.index ?? streamState.toolCalls.size}`;
              streamState.toolCalls.set(key, {
                name: block.name || "",
                arguments: block.input && Object.keys(block.input).length ? JSON.stringify(block.input) : "",
              });
            }
          } else if (protocol === "anthropic" && type === "content_block_delta") {
            const delta = payload.delta || {};
            if (delta.type === "text_delta" && typeof delta.text === "string") {
              streamState.text += delta.text;
            } else if (delta.type === "input_json_delta") {
              const key = `anthropic-${payload.index ?? streamState.toolCalls.size}`;
              const current = streamState.toolCalls.get(key) || { name: "", arguments: "" };
              if (typeof delta.partial_json === "string") current.arguments += delta.partial_json;
              streamState.toolCalls.set(key, current);
            }
          }
          output = renderStreamOutput();
          setPlaygroundOutput(output);
        });
      } else {
        const responseBody = await readResponseBody(response);
        if (responseBody?.error) throw new Error(responseBody.error.message || "Gateway request error.");
        output = playgroundOutputText(responseBody, protocol);
        usage = responseBody?.usage || null;
        setPlaygroundOutput(output);
      }
      const duration = Math.max(0, Math.round(performance.now() - started));
      $("#playground-status").textContent = "Completed";
      $("#playground-duration").textContent = `${formatNumber(duration)} ms`;
      $("#playground-usage").textContent = playgroundUsageText(usage);
      setMessage("playground-message", "Request completed.", "success");
    } catch (error) {
      const duration = Math.max(0, Math.round(performance.now() - started));
      $("#playground-duration").textContent = `${formatNumber(duration)} ms`;
      if (error.name === "AbortError") {
        $("#playground-status").textContent = "Cancelled";
        setMessage("playground-message", "Request cancelled.", "error");
      } else {
        $("#playground-status").textContent = error.status ? `Error ${error.status}` : "Error";
        setMessage("playground-message", error.message, "error");
        setPlaygroundOutput(error.message);
      }
    } finally {
      if (state.playgroundRequestController === controller) state.playgroundRequestController = null;
    }
  }

  async function createProvider(event) {
    event.preventDefault();
    setMessage("provider-message", "Creating...");
    const form = new FormData(event.currentTarget);
    const secret = String(form.get("credential_secret") || "").trim();
    const body = {
      name: String(form.get("name")).trim(),
      kind: form.get("kind"),
      base_url: String(form.get("base_url")).trim(),
      auth_type: form.get("auth_type"),
    };
    const azureResource = String(form.get("azure_resource") || "").trim();
    if (azureResource) body.azure_resource = azureResource;
    const apiVersion = String(form.get("api_version") || "").trim();
    if (apiVersion) body.api_version = apiVersion;
    if (secret) body.credential = { label: "default", secret, priority: 1 };
    try {
      await api("/api/v1/providers", { method: "POST", body: JSON.stringify(body) });
      event.currentTarget.reset();
      setMessage("provider-message", "Provider created.", "success");
      toast("Provider created");
      await loadProviders();
    } catch (error) {
      setMessage("provider-message", error.message, "error");
    }
  }

  async function createVirtualModel(event) {
    event.preventDefault();
    setMessage("virtual-model-message", "Creating...");
    const form = new FormData(event.currentTarget);
    const body = {
      name: String(form.get("name")).trim(),
      strategy: form.get("strategy"),
    };
    const displayName = String(form.get("display_name") || "").trim();
    const description = String(form.get("description") || "").trim();
    if (displayName) body.display_name = displayName;
    if (description) body.description = description;
    body.constraints = readRoutingConstraints(event.currentTarget);
    body.parameter_policy = readParameterPolicy(event.currentTarget);
    try {
      await api("/api/v1/virtual-models", { method: "POST", body: JSON.stringify(body) });
      event.currentTarget.reset();
      setMessage("virtual-model-message", "Virtual model created.", "success");
      toast("Virtual model created");
      await loadVirtualModels();
    } catch (error) {
      setMessage("virtual-model-message", error.message, "error");
    }
  }

  async function createKey(event) {
    event.preventDefault();
    setMessage("key-message", "Creating...");
    const form = new FormData(event.currentTarget);
    const body = { name: String(form.get("name")).trim() };
    const scopes = splitList(form.get("scopes"));
    const allowedModels = splitList(form.get("allowed_models"));
    if (scopes.length) body.scopes = scopes;
    if (allowedModels.length) body.allowed_models = allowedModels;
    body.parameter_policy = readParameterPolicy(event.currentTarget);
    try {
      const response = await api("/api/v1/keys", { method: "POST", body: JSON.stringify(body) });
      const reveal = $("#new-key-secret");
      reveal.hidden = false;
      reveal.querySelector("code").textContent = response.api_key;
      event.currentTarget.reset();
      setMessage("key-message", "API key created. Copy the plaintext now.", "success");
      toast("API key created");
      await loadKeys();
    } catch (error) {
      setMessage("key-message", error.message, "error");
    }
  }

  async function providerAction(action, name, credentialId, providerEnabled) {
    try {
      if (action === "add-credential") {
        openCredentialModal(name);
        return;
      }
      if (action === "edit-credential") {
        const provider = state.providers.find((item) => item.name === name);
        const credential = provider?.credentials?.find((item) => item.id === credentialId);
        if (credential) openCredentialEditModal(name, credential);
        return;
      }
      if (action === "delete-credential") {
        await deleteCredential(name, credentialId);
        return;
      }
      if (action === "deployments") {
        await openDeploymentModal(name);
        return;
      }
      if (action === "toggle") {
        await api(`/api/v1/providers/${encodeURIComponent(name)}`, {
          method: "PATCH",
          body: JSON.stringify({ enabled: providerEnabled !== "true" }),
        });
        toast(`${name}: ${providerEnabled === "true" ? "disabled" : "enabled"}`);
        await loadProviders();
        return;
      }

      async function openDeploymentModal(providerName) {
        const response = await api(`/api/v1/providers/${encodeURIComponent(providerName)}/deployments`);
        const deployments = response.data || [];
        openModal(
          `Azure deployments · ${providerName}`,
          `<p class="muted">OpenResponsor stores deployment metadata locally and never creates or changes Azure resources.</p>
           <div class="stack">${deployments.length
             ? deployments.map((deployment) => `<div class="credential-row"><span><strong>${escapeHtml(deployment.deployment_name)}</strong><small>${escapeHtml(deployment.display_name || deployment.model_id)} · ${deployment.enabled ? "enabled" : "disabled"}</small></span></div>`).join("")
             : '<span class="muted">No deployments configured.</span>'}</div>
           <hr>
           <div class="modal-grid">
             <label><span>Deployment name</span><input name="deployment_name" required placeholder="my-gpt4o-deployment" /></label>
             <label><span>Display name</span><input name="display_name" placeholder="Production GPT-4o" /></label>
             <label><span>Context window</span><input name="context_window" type="number" min="1" /></label>
             <label><span>Max output tokens</span><input name="max_output_tokens" type="number" min="1" /></label>
           </div>`,
          async (form) => {
            const body = { deployment_name: String(form.elements.deployment_name.value).trim() };
            const displayName = String(form.elements.display_name.value || "").trim();
            const contextWindow = optionalNumber(form.elements.context_window.value, true);
            const maxOutputTokens = optionalNumber(form.elements.max_output_tokens.value, true);
            if (displayName) body.display_name = displayName;
            if (contextWindow !== null) body.context_window = contextWindow;
            if (maxOutputTokens !== null) body.max_output_tokens = maxOutputTokens;
            await api(`/api/v1/providers/${encodeURIComponent(providerName)}/deployments`, {
              method: "POST",
              body: JSON.stringify(body),
            });
            closeModal();
            toast("Azure deployment added");
            await loadProviders();
            await loadModels();
          },
          "Add deployment",
        );
      }
      const response = await api(`/api/v1/providers/${encodeURIComponent(name)}/${action}`, { method: "POST" });
      if (action === "test") {
        toast(`${name}: ${formatNumber((response.models || []).length)} model(s) returned`);
      } else {
        const result = (response.results || []).map((item) => `${item.provider}: ${item.stored}/${item.discovered}`).join(", ");
        toast(result || `${name}: sync complete`);
        await loadModels();
      }
      await loadProviders();
    } catch (error) {
      toast(error.message);
    }
  }

  async function deleteCredential(providerName, credentialId) {
    if (!window.confirm(`Delete credential ${credentialId} from ${providerName}?`)) return;
    try {
      await api(`/api/v1/providers/${encodeURIComponent(providerName)}/credentials/${encodeURIComponent(credentialId)}`, { method: "DELETE" });
      toast("Credential deleted");
      await loadProviders();
    } catch (error) {
      toast(error.message);
    }
  }

  function openCredentialModal(providerName) {
    openModal(
      `Add credential to ${providerName}`,
      `<div class="modal-grid"><label><span>Label</span><input name="label" required placeholder="primary" /></label><label><span>Priority</span><input name="priority" type="number" min="0" value="100" /></label><label class="wide"><span>Secret</span><input name="secret" type="password" required autocomplete="off" /></label></div>`,
      async (form) => {
        const body = {
          label: String(form.elements.label.value).trim(),
          priority: optionalNumber(form.elements.priority.value, true) ?? 100,
          secret: form.elements.secret.value,
        };
        await api(`/api/v1/providers/${encodeURIComponent(providerName)}/credentials`, { method: "POST", body: JSON.stringify(body) });
        closeModal();
        toast("Credential added");
        await loadProviders();
      },
      "Add credential",
    );
  }

  function openCredentialEditModal(providerName, credential) {
    openModal(
      `Edit credential ${credential.label}`,
      `<div class="modal-grid">
        <label><span>Priority</span><input name="priority" type="number" value="${escapeHtml(credential.priority)}" /></label>
        <label><span>Status</span><select name="enabled"><option value="true" ${credential.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!credential.enabled ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Expires at</span><input name="expires_at" type="datetime-local" value="${escapeHtml(toDateTimeInput(credential.expires_at))}" /></label>
      </div>`,
      async (form) => {
        const body = {
          priority: optionalNumber(form.elements.priority.value, true) ?? 0,
          enabled: form.elements.enabled.value === "true",
          expires_at: form.elements.expires_at.value ? new Date(form.elements.expires_at.value).toISOString() : null,
        };
        await api(`/api/v1/providers/${encodeURIComponent(providerName)}/credentials/${encodeURIComponent(credential.id)}`, {
          method: "PATCH",
          body: JSON.stringify(body),
        });
        closeModal();
        toast("Credential updated");
        await loadProviders();
      },
    );
  }

  function openModelModal(model) {
    const pricing = model.pricing || {};
    openModal(
      `Edit ${model.id}`,
      `<div class="modal-grid">
        <label><span>Display name</span><input name="display_name" value="${escapeHtml(model.display_name || "")}" /></label>
        <label><span>Status</span><select name="enabled"><option value="true" ${model.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!model.enabled ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Tools</span><select name="tools"><option value="true" ${model.capabilities?.tools ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.tools ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Vision</span><select name="vision"><option value="true" ${model.capabilities?.vision ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.vision ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Streaming</span><select name="streaming"><option value="true" ${model.capabilities?.streaming ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.streaming ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Audio transcription</span><select name="audio"><option value="true" ${model.capabilities?.audio ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.audio ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Image edit</span><select name="image_edit"><option value="true" ${model.capabilities?.image_edit ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.image_edit ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Image variation</span><select name="image_variation"><option value="true" ${model.capabilities?.image_variation ? "selected" : ""}>Enabled</option><option value="false" ${!model.capabilities?.image_variation ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Context window</span><input name="context_window" type="number" min="1" value="${escapeHtml(model.context_window || "")}" /></label>
        <label><span>Max output tokens</span><input name="max_output_tokens" type="number" min="1" value="${escapeHtml(model.max_output_tokens || "")}" /></label>
        <label><span>Input price / million</span><input name="input_price" type="number" min="0" step="any" value="${escapeHtml(pricing.input_per_million ?? "")}" /></label>
        <label><span>Output price / million</span><input name="output_price" type="number" min="0" step="any" value="${escapeHtml(pricing.output_per_million ?? "")}" /></label>
        <label><span>Cached input price</span><input name="cached_input_price" type="number" min="0" step="any" value="${escapeHtml(pricing.cached_input_per_million ?? "")}" /></label>
        <label><span>Currency</span><input name="currency" value="${escapeHtml(pricing.currency || "USD")}" /></label>
      </div>`,
      async (form) => {
        const body = {
          display_name: String(form.elements.display_name.value).trim() || undefined,
          enabled: form.elements.enabled.value === "true",
          tools: form.elements.tools.value === "true",
          vision: form.elements.vision.value === "true",
          streaming: form.elements.streaming.value === "true",
          audio: form.elements.audio.value === "true",
          image_edit: form.elements.image_edit.value === "true",
          image_variation: form.elements.image_variation.value === "true",
        };
        const contextWindow = optionalNumber(form.elements.context_window.value, true);
        const maxOutput = optionalNumber(form.elements.max_output_tokens.value, true);
        const inputPrice = optionalNumber(form.elements.input_price.value);
        const outputPrice = optionalNumber(form.elements.output_price.value);
        const cachedPrice = optionalNumber(form.elements.cached_input_price.value);
        if (contextWindow !== null) body.context_window = contextWindow;
        if (maxOutput !== null) body.max_output_tokens = maxOutput;
        if (inputPrice !== null || outputPrice !== null) {
          if (inputPrice === null || outputPrice === null) throw new Error("Input and output prices must be provided together.");
          body.input_price = inputPrice;
          body.output_price = outputPrice;
        }
        if (cachedPrice !== null) body.cached_input_price = cachedPrice;
        if (String(form.elements.currency.value).trim()) body.currency = String(form.elements.currency.value).trim();
        await api(`/api/v1/models/${encodeURIComponent(model.id)}`, { method: "PATCH", body: JSON.stringify(body) });
        closeModal();
        toast("Model updated");
        await loadModels();
      },
    );
  }

  function openVirtualModal(model) {
    const constraints = model.constraints || {};
    const policy = model.parameter_policy || {};
    openModal(
      `Edit ${model.id}`,
      `<div class="modal-grid">
        <label><span>Display name</span><input name="display_name" value="${escapeHtml(model.display_name || "")}" /></label>
        <label><span>Strategy</span><select name="strategy"><option value="failover" ${model.strategy === "failover" ? "selected" : ""}>Failover</option><option value="weighted" ${model.strategy === "weighted" ? "selected" : ""}>Weighted</option><option value="round_robin" ${model.strategy === "round_robin" ? "selected" : ""}>Round robin</option></select></label>
        <label class="wide"><span>Description</span><input name="description" value="${escapeHtml(model.description || "")}" /></label>
        <label><span>Status</span><select name="enabled"><option value="true" ${model.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!model.enabled ? "selected" : ""}>Disabled</option></select></label>
        <label><span>Minimum context window</span><input name="min_context_window" type="number" min="1" value="${escapeHtml(constraints.min_context_window || "")}" /></label>
        <label><span>Provider allow list</span><input name="provider_allow" value="${escapeHtml((constraints.provider_allow || []).join(", "))}" placeholder="openai-main,anthropic-main" /></label>
        <label><span>Provider deny list</span><input name="provider_deny" value="${escapeHtml((constraints.provider_deny || []).join(", "))}" placeholder="local-legacy" /></label>
        <label><span>Max output tokens</span><input name="max_tokens" type="number" min="1" value="${escapeHtml(policy.max_tokens ?? "")}" /></label>
        <label><span>Temperature range</span><input name="temperature_min" type="number" min="0" max="2" step="0.01" value="${escapeHtml(policy.temperature_min ?? "")}" /><input name="temperature_max" type="number" min="0" max="2" step="0.01" value="${escapeHtml(policy.temperature_max ?? "")}" /></label>
        <label><span>Top-p range</span><input name="top_p_min" type="number" min="0" max="1" step="0.01" value="${escapeHtml(policy.top_p_min ?? "")}" /><input name="top_p_max" type="number" min="0" max="1" step="0.01" value="${escapeHtml(policy.top_p_max ?? "")}" /></label>
      </div>`,
      async (form) => {
        const body = {
          display_name: String(form.elements.display_name.value).trim() || undefined,
          description: String(form.elements.description.value).trim() || undefined,
          strategy: form.elements.strategy.value,
          enabled: form.elements.enabled.value === "true",
          constraints: readRoutingConstraints(form),
          parameter_policy: readParameterPolicy(form),
        };
        await api(`/api/v1/virtual-models/${encodeURIComponent(model.id)}`, { method: "PATCH", body: JSON.stringify(body) });
        closeModal();
        toast("Virtual model updated");
        await loadVirtualModels();
      },
    );
  }

  async function openTargetAddModal(model) {
    if (!state.models.length) await loadModels();
    const options = state.models.map((item) => `<option value="${escapeHtml(item.id)}">${escapeHtml(item.id)}</option>`).join("");
    openModal(
      `Add route target to ${model.id}`,
      `<div class="modal-grid"><label class="wide"><span>Canonical model</span><select name="model" required>${options || '<option value="">No models available</option>'}</select></label><label><span>Priority</span><input name="priority" type="number" value="1" /></label><label><span>Weight</span><input name="weight" type="number" min="1" value="1" /></label><label><span>Minimum context window</span><input name="min_context_window" type="number" min="1" /></label><label><span>Provider allow list</span><input name="provider_allow" placeholder="openai-main" /></label><label><span>Provider deny list</span><input name="provider_deny" placeholder="legacy" /></label><label class="wide"><span>Exact request user</span><input name="condition_user" placeholder="optional user value" /></label><label><span>Condition max tokens min</span><input name="condition_max_tokens_min" type="number" min="1" /></label><label><span>Condition max tokens max</span><input name="condition_max_tokens_max" type="number" min="1" /></label><label><span>Condition temperature min</span><input name="condition_temperature_min" type="number" min="0" max="2" step="0.01" /></label><label><span>Condition temperature max</span><input name="condition_temperature_max" type="number" min="0" max="2" step="0.01" /></label><label><span>Condition top-p min</span><input name="condition_top_p_min" type="number" min="0" max="1" step="0.01" /></label><label><span>Condition top-p max</span><input name="condition_top_p_max" type="number" min="0" max="1" step="0.01" /></label><label><span>Condition context min</span><input name="condition_context_window_min" type="number" min="1" /></label><label><span>Condition context max</span><input name="condition_context_window_max" type="number" min="1" /></label></div>`,
      async (form) => {
        const body = {
          model: form.elements.model.value,
          priority: optionalNumber(form.elements.priority.value, true) ?? 1,
          weight: optionalNumber(form.elements.weight.value, true) ?? 1,
          constraints: readRoutingConstraints(form),
          conditions: readRouteTargetConditions(form),
        };
        await api(`/api/v1/virtual-models/${encodeURIComponent(model.id)}/targets`, { method: "POST", body: JSON.stringify(body) });
        closeModal();
        toast("Route target added");
        await loadVirtualModels();
      },
      "Add target",
    );
  }

  function openTargetEditModal(model, target) {
    const constraints = target.constraints || {};
    const conditions = target.conditions || {};
    openModal(
      `Edit route target ${target.model_id}`,
      `<div class="modal-grid"><label><span>Priority</span><input name="priority" type="number" value="${escapeHtml(target.priority)}" /></label><label><span>Weight</span><input name="weight" type="number" min="1" value="${escapeHtml(target.weight)}" /></label><label><span>Status</span><select name="enabled"><option value="true" ${target.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!target.enabled ? "selected" : ""}>Disabled</option></select></label><label><span>Minimum context window</span><input name="min_context_window" type="number" min="1" value="${escapeHtml(constraints.min_context_window || "")}" /></label><label><span>Provider allow list</span><input name="provider_allow" value="${escapeHtml((constraints.provider_allow || []).join(", "))}" /></label><label><span>Provider deny list</span><input name="provider_deny" value="${escapeHtml((constraints.provider_deny || []).join(", "))}" /></label><label class="wide"><span>Exact request user</span><input name="condition_user" value="${escapeHtml(conditions.user || "")}" /></label><label><span>Condition max tokens min</span><input name="condition_max_tokens_min" type="number" min="1" value="${escapeHtml(conditions.max_tokens_min ?? "")}" /></label><label><span>Condition max tokens max</span><input name="condition_max_tokens_max" type="number" min="1" value="${escapeHtml(conditions.max_tokens_max ?? "")}" /></label><label><span>Condition temperature min</span><input name="condition_temperature_min" type="number" min="0" max="2" step="0.01" value="${escapeHtml(conditions.temperature_min ?? "")}" /></label><label><span>Condition temperature max</span><input name="condition_temperature_max" type="number" min="0" max="2" step="0.01" value="${escapeHtml(conditions.temperature_max ?? "")}" /></label><label><span>Condition top-p min</span><input name="condition_top_p_min" type="number" min="0" max="1" step="0.01" value="${escapeHtml(conditions.top_p_min ?? "")}" /></label><label><span>Condition top-p max</span><input name="condition_top_p_max" type="number" min="0" max="1" step="0.01" value="${escapeHtml(conditions.top_p_max ?? "")}" /></label><label><span>Condition context min</span><input name="condition_context_window_min" type="number" min="1" value="${escapeHtml(conditions.context_window_min ?? "")}" /></label><label><span>Condition context max</span><input name="condition_context_window_max" type="number" min="1" value="${escapeHtml(conditions.context_window_max ?? "")}" /></label></div>`,
      async (form) => {
        const body = {
          priority: optionalNumber(form.elements.priority.value, true) ?? 1,
          weight: optionalNumber(form.elements.weight.value, true) ?? 1,
          enabled: form.elements.enabled.value === "true",
          constraints: readRoutingConstraints(form),
          conditions: readRouteTargetConditions(form),
        };
        await api(`/api/v1/route-targets/${encodeURIComponent(target.id)}`, { method: "PATCH", body: JSON.stringify(body) });
        closeModal();
        toast("Route target updated");
        await loadVirtualModels();
      },
    );
  }

  async function deleteVirtualModel(model) {
    if (!window.confirm(`Delete virtual model ${model.id} and all of its route targets?`)) return;
    try {
      await api(`/api/v1/virtual-models/${encodeURIComponent(model.id)}`, { method: "DELETE" });
      toast("Virtual model deleted");
      await loadVirtualModels();
    } catch (error) {
      toast(error.message);
    }
  }

  async function deleteRouteTarget(modelName, targetModel) {
    if (!window.confirm(`Delete route target ${targetModel}?`)) return;
    try {
      await api(`/api/v1/virtual-models/${encodeURIComponent(modelName)}/targets/${encodeURIComponent(targetModel)}`, { method: "DELETE" });
      toast("Route target deleted");
      await loadVirtualModels();
    } catch (error) {
      toast(error.message);
    }
  }

  function openKeyModal(key) {
    const policy = key.parameter_policy || {};
    openModal(
      `Edit ${key.name}`,
      `<div class="modal-grid">
        <label><span>Name</span><input name="name" required value="${escapeHtml(key.name)}" /></label>
        <label><span>Enabled</span><select name="enabled"><option value="true" ${key.enabled ? "selected" : ""}>Active</option><option value="false" ${!key.enabled ? "selected" : ""}>Revoked</option></select></label>
        <label class="wide"><span>Scopes</span><input name="scopes" value="${escapeHtml((key.scopes || []).join(", "))}" placeholder="models,chat" /></label>
        <label class="wide"><span>Allowed models</span><input name="allowed_models" value="${escapeHtml((key.allowed_models || []).join(", "))}" placeholder="Empty means all models" /></label>
        <label><span>RPM limit</span><input name="rpm_limit" type="number" min="0" value="${escapeHtml(key.rpm_limit ?? "")}" /></label>
        <label><span>TPM limit</span><input name="tpm_limit" type="number" min="0" value="${escapeHtml(key.tpm_limit ?? "")}" /></label>
        <label><span>Concurrency limit</span><input name="concurrency_limit" type="number" min="0" value="${escapeHtml(key.concurrency_limit ?? "")}" /></label>
        <label><span>Expires at</span><input name="expires_at" type="datetime-local" value="${escapeHtml(toDateTimeInput(key.expires_at))}" /></label>
        <label><span>Daily budget (micros)</span><input name="daily_budget" type="number" min="0" value="${escapeHtml(key.budget?.daily_cost_micros ?? "")}" /></label>
        <label><span>Monthly budget (micros)</span><input name="monthly_budget" type="number" min="0" value="${escapeHtml(key.budget?.monthly_cost_micros ?? "")}" /></label>
        <label><span>Max output tokens</span><input name="max_tokens" type="number" min="1" value="${escapeHtml(policy.max_tokens ?? "")}" /></label>
        <label><span>Temperature range</span><input name="temperature_min" type="number" min="0" max="2" step="0.01" value="${escapeHtml(policy.temperature_min ?? "")}" /><input name="temperature_max" type="number" min="0" max="2" step="0.01" value="${escapeHtml(policy.temperature_max ?? "")}" /></label>
        <label><span>Top-p range</span><input name="top_p_min" type="number" min="0" max="1" step="0.01" value="${escapeHtml(policy.top_p_min ?? "")}" /><input name="top_p_max" type="number" min="0" max="1" step="0.01" value="${escapeHtml(policy.top_p_max ?? "")}" /></label>
      </div>`,
      async (form) => {
        const body = {
          name: String(form.elements.name.value).trim(),
          scopes: splitList(form.elements.scopes.value),
          allowed_models: splitList(form.elements.allowed_models.value).length ? splitList(form.elements.allowed_models.value) : null,
          rpm_limit: optionalNumber(form.elements.rpm_limit.value, true),
          tpm_limit: optionalNumber(form.elements.tpm_limit.value, true),
          concurrency_limit: optionalNumber(form.elements.concurrency_limit.value, true),
          budget: {
            daily_cost_micros: optionalNumber(form.elements.daily_budget.value, true),
            monthly_cost_micros: optionalNumber(form.elements.monthly_budget.value, true),
          },
          expires_at: form.elements.expires_at.value ? new Date(form.elements.expires_at.value).toISOString() : null,
          enabled: form.elements.enabled.value === "true",
          parameter_policy: readParameterPolicy(form),
        };
        await api(`/api/v1/keys/${encodeURIComponent(key.id)}`, { method: "PATCH", body: JSON.stringify(body) });
        closeModal();
        toast("API key updated");
        await loadKeys();
      },
    );
  }

  async function revokeKey(id) {
    if (!window.confirm("Revoke this API key? Existing clients will stop authenticating.")) return;
    try {
      await api(`/api/v1/keys/${encodeURIComponent(id)}/revoke`, { method: "POST" });
      toast("API key revoked");
      await loadKeys();
    } catch (error) {
      toast(error.message);
    }
  }

  async function exportControlPlane() {
    setMessage("export-message", "Preparing export...");
    try {
      const bundle = await api("/api/v1/export");
      const blob = new Blob([JSON.stringify(bundle, null, 2)], { type: "application/json" });
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = `openresponsor-control-plane-${new Date().toISOString().replaceAll(":", "-")}.json`;
      document.body.appendChild(link);
      link.click();
      link.remove();
      URL.revokeObjectURL(url);
      setMessage("export-message", "Export downloaded. Secrets and plaintext client keys are excluded.", "success");
    } catch (error) {
      setMessage("export-message", error.message, "error");
    }
  }

  async function importControlPlane() {
    const file = $("#import-file").files[0];
    if (!file) {
      setMessage("import-message", "Choose a JSON bundle first.", "error");
      return;
    }
    if (!window.confirm(`Import ${file.name}? Existing entries will be skipped.`)) return;
    setMessage("import-message", "Importing...");
    try {
      const bundle = JSON.parse(await file.text());
      const summary = await api("/api/v1/import", { method: "POST", body: JSON.stringify(bundle) });
      $("#import-file").value = "";
      setMessage("import-message", `Imported ${formatNumber(summary.providers_created || 0)} provider(s), ${formatNumber(summary.models_created || 0)} model(s), ${formatNumber(summary.virtual_models_created || 0)} virtual model(s), and ${formatNumber(summary.api_keys_created || 0)} key(s).`, "success");
      toast("Control plane imported");
      await loadDashboard();
    } catch (error) {
      setMessage("import-message", error.message, "error");
    }
  }

  async function pruneObservability(event) {
    event.preventDefault();
    setMessage("prune-message", "Pruning...");
    const form = new FormData(event.currentTarget);
    try {
      const days = optionalNumber(form.get("days"), true);
      if (days === null) throw new Error("Retention days is required.");
      const result = await api("/api/v1/maintenance/prune", {
        method: "POST",
        body: JSON.stringify({ days }),
      });
      setMessage("prune-message", `Deleted ${formatNumber(result.request_logs_deleted)} request log(s) and ${formatNumber(result.usage_records_deleted)} usage record(s).`, "success");
      toast("Observability data pruned");
    } catch (error) {
      setMessage("prune-message", error.message, "error");
    }
  }

  function openModal(title, body, submit, submitLabel = "Save") {
    $("#modal-title").textContent = title;
    $("#modal-body").innerHTML = body;
    $("#modal-submit-button").textContent = submitLabel;
    setMessage("modal-message", "");
    state.modalSubmit = submit;
    $("#modal").hidden = false;
    $("#modal").classList.add("open");
    $("#modal-body input, #modal-body select")?.focus();
  }

  function closeModal() {
    $("#modal").hidden = true;
    $("#modal").classList.remove("open");
    $("#modal-body").innerHTML = "";
    state.modalSubmit = null;
  }

  async function submitModal(event) {
    event.preventDefault();
    if (!state.modalSubmit) return;
    setMessage("modal-message", "Saving...");
    try {
      await state.modalSubmit(event.currentTarget);
    } catch (error) {
      setMessage("modal-message", error.message, "error");
    }
  }

  async function connect(event) {
    event.preventDefault();
    const token = $("#admin-token").value.trim();
    if (!token) {
      setMessage("token-message", "Admin token is required.", "error");
      return;
    }
    state.token = token;
    sessionStorage.setItem(TOKEN_STORAGE_KEY, token);
    await loadView(state.view);
  }

  function logout() {
    state.token = "";
    sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    $("#admin-token").value = "";
    setConnection("error", "Not connected");
    $("#token-heading").textContent = "Connect this browser to the gateway";
    setMessage("token-message", "Token cleared from this browser tab.", "success");
  }

  function bind() {
    $$(".nav-item").forEach((button) => button.addEventListener("click", () => loadView(button.dataset.view)));
    $$(".wizard-step").forEach((button) => button.addEventListener("click", () => loadView(button.dataset.wizardView)));
    $("#token-form").addEventListener("submit", connect);
    $("#logout-button").addEventListener("click", logout);
    $("#refresh-button").addEventListener("click", () => loadView(state.view));
    $("#provider-form").addEventListener("submit", createProvider);
    $("#virtual-model-form").addEventListener("submit", createVirtualModel);
    $("#key-form").addEventListener("submit", createKey);
    $("#playground-key-form").addEventListener("submit", savePlaygroundKey);
    $("#playground-clear-key").addEventListener("click", clearPlaygroundKey);
    $("#playground-reload-models").addEventListener("click", loadPlaygroundModels);
    $("#playground-form").addEventListener("submit", runPlayground);
    $("#playground-protocol").addEventListener("change", updatePlaygroundProtocol);
    $("#playground-tool-choice").addEventListener("change", updatePlaygroundProtocol);
    $("#playground-form").addEventListener("input", updatePlaygroundPreview);
    $("#playground-form").addEventListener("change", updatePlaygroundPreview);
    $$(".playground-tab").forEach((button) => button.addEventListener("click", () => setPlaygroundTab(button.dataset.playgroundTab)));
    $("#playground-images-form").addEventListener("submit", sendImageRequest);
    $("#playground-images-operation").addEventListener("change", updateImageOperation);
    $("#playground-images-form").addEventListener("input", updateImagePreview);
    $("#playground-images-form").addEventListener("change", updateImagePreview);
    $("#playground-images-clear").addEventListener("click", clearImageResult);
    $("#playground-audio-form").addEventListener("submit", sendAudioRequest);
    $("#playground-audio-operation").addEventListener("change", updateAudioOperation);
    $("#playground-audio-form").addEventListener("input", updateAudioPreview);
    $("#playground-audio-form").addEventListener("change", updateAudioPreview);
    $("#playground-audio-clear").addEventListener("click", clearAudioResult);
    $("#probe-runtime-button").addEventListener("click", probeRuntime);
    $("#reload-config-button").addEventListener("click", loadSettings);
    $("#export-button").addEventListener("click", exportControlPlane);
    $("#import-button").addEventListener("click", importControlPlane);
    $("#prune-form").addEventListener("submit", pruneObservability);
    $("#modal-form").addEventListener("submit", submitModal);
    $("#close-modal-button").addEventListener("click", closeModal);
    $("#cancel-modal-button").addEventListener("click", closeModal);
    $("#modal").addEventListener("click", (event) => {
      if (event.target === $("#modal")) closeModal();
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && !$("#modal").hidden) closeModal();
    });
    $("#copy-key-button").addEventListener("click", async () => {
      const secret = $("#new-key-secret code").textContent;
      try {
        await navigator.clipboard.writeText(secret);
        toast("API key copied");
      } catch (_) {
        toast("Copy failed; select the key manually");
      }
    });
    $$("[data-refresh]").forEach((button) => button.addEventListener("click", () => loadView(button.dataset.refresh)));
    $$("[data-model-catalog-action]").forEach((button) => button.addEventListener("click", () => modelCatalogAction(button.dataset.modelCatalogAction)));
    $("#providers-table").addEventListener("click", async (event) => {
      const button = event.target.closest("button[data-provider-action]");
      if (!button) return;
      await providerAction(button.dataset.providerAction, button.dataset.providerName, button.dataset.credentialId, button.dataset.providerEnabled);
    });
    $("#models-table").addEventListener("click", (event) => {
      const button = event.target.closest("button[data-model-action]");
      if (!button) return;
      const model = state.models.find((item) => item.id === button.dataset.modelId);
      if (model) openModelModal(model);
    });
    $("#virtual-models-table").addEventListener("click", async (event) => {
      const targetButton = event.target.closest("button[data-target-action]");
      if (targetButton) {
        const model = state.virtualModels.find((item) => item.id === targetButton.dataset.virtualName);
        const target = model?.targets?.find((item) => item.id === targetButton.dataset.targetId);
        if (!model || !target) return;
        if (targetButton.dataset.targetAction === "edit") openTargetEditModal(model, target);
        else await deleteRouteTarget(model.id, target.model_id);
        return;
      }
      const button = event.target.closest("button[data-virtual-action]");
      if (!button) return;
      const model = state.virtualModels.find((item) => item.id === button.dataset.virtualName);
      if (!model) return;
      if (button.dataset.virtualAction === "edit") openVirtualModal(model);
      if (button.dataset.virtualAction === "add-target") await openTargetAddModal(model);
      if (button.dataset.virtualAction === "delete") await deleteVirtualModel(model);
    });
    $("#keys-table").addEventListener("click", async (event) => {
      const button = event.target.closest("button[data-key-action]");
      if (!button) return;
      const key = state.keys.find((item) => item.id === button.dataset.keyId);
      if (!key) return;
      if (button.dataset.keyAction === "edit") openKeyModal(key);
      if (button.dataset.keyAction === "revoke") await revokeKey(key.id);
    });
  }

  bind();
  if (state.token) $("#admin-token").value = state.token;
  if (state.playgroundKey) $("#playground-api-key").value = state.playgroundKey;
  updatePlaygroundProtocol();
  updateImageOperation();
  updateAudioOperation();
  setPlaygroundTab("text");
  loadView();
})();
