(() => {
  "use strict";

  const TOKEN_STORAGE_KEY = "openresponsor.adminToken";
  const views = {
    dashboard: ["Dashboard", "A live view of your gateway control plane."],
    providers: ["Providers", "Configure upstream connections and encrypted credentials."],
    models: ["Models", "Review and edit the canonical model catalog."],
    "virtual-models": ["Virtual models", "Create aliases and edit their route targets."],
    keys: ["API keys", "Create, update and revoke client credentials."],
    usage: ["Usage & logs", "Review token usage, cost and recent requests."],
    settings: ["Settings", "Check access and local control-plane configuration."],
  };

  const state = {
    token: sessionStorage.getItem(TOKEN_STORAGE_KEY) || "",
    view: "dashboard",
    providers: [],
    models: [],
    virtualModels: [],
    keys: [],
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
    renderShell(view);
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
        <td><strong>${escapeHtml(model.display_name || model.id)}</strong><div class="muted">${escapeHtml(model.description || model.id)}</div></td>
        <td>${escapeHtml(model.strategy)}</td>
        <td><span class="badge ${model.enabled ? "success" : "danger"}">${model.enabled ? "Enabled" : "Disabled"}</span></td>
        <td><div class="target-list">${(model.targets || []).length ? model.targets.map((target) => `<div class="target"><span><code>${escapeHtml(target.model_id)}</code><small>priority ${escapeHtml(target.priority)} · weight ${escapeHtml(target.weight)}</small></span><span class="target-actions"><button class="inline-button neutral" type="button" data-target-action="edit" data-virtual-name="${escapeHtml(model.id)}" data-target-id="${escapeHtml(target.id)}">Edit</button><button class="inline-button" type="button" data-target-action="delete" data-virtual-name="${escapeHtml(model.id)}" data-model-id="${escapeHtml(target.model_id)}">Delete</button></span></div>`).join("") : '<span class="muted">No route targets.</span>'}</div></td>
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
        <td><strong>${escapeHtml(key.name)}</strong><div class="muted">${escapeHtml(key.id)}</div></td>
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
    const items = [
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
      if (action === "toggle") {
        await api(`/api/v1/providers/${encodeURIComponent(name)}`, {
          method: "PATCH",
          body: JSON.stringify({ enabled: providerEnabled !== "true" }),
        });
        toast(`${name}: ${providerEnabled === "true" ? "disabled" : "enabled"}`);
        await loadProviders();
        return;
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
    openModal(
      `Edit ${model.id}`,
      `<div class="modal-grid">
        <label><span>Display name</span><input name="display_name" value="${escapeHtml(model.display_name || "")}" /></label>
        <label><span>Strategy</span><select name="strategy"><option value="failover" ${model.strategy === "failover" ? "selected" : ""}>Failover</option><option value="weighted" ${model.strategy === "weighted" ? "selected" : ""}>Weighted</option><option value="round_robin" ${model.strategy === "round_robin" ? "selected" : ""}>Round robin</option></select></label>
        <label class="wide"><span>Description</span><input name="description" value="${escapeHtml(model.description || "")}" /></label>
        <label><span>Status</span><select name="enabled"><option value="true" ${model.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!model.enabled ? "selected" : ""}>Disabled</option></select></label>
      </div>`,
      async (form) => {
        const body = {
          display_name: String(form.elements.display_name.value).trim() || undefined,
          description: String(form.elements.description.value).trim() || undefined,
          strategy: form.elements.strategy.value,
          enabled: form.elements.enabled.value === "true",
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
      `<div class="modal-grid"><label class="wide"><span>Canonical model</span><select name="model" required>${options || '<option value="">No models available</option>'}</select></label><label><span>Priority</span><input name="priority" type="number" value="1" /></label><label><span>Weight</span><input name="weight" type="number" min="1" value="1" /></label></div>`,
      async (form) => {
        const body = {
          model: form.elements.model.value,
          priority: optionalNumber(form.elements.priority.value, true) ?? 1,
          weight: optionalNumber(form.elements.weight.value, true) ?? 1,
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
    openModal(
      `Edit route target ${target.model_id}`,
      `<div class="modal-grid"><label><span>Priority</span><input name="priority" type="number" value="${escapeHtml(target.priority)}" /></label><label><span>Weight</span><input name="weight" type="number" min="1" value="${escapeHtml(target.weight)}" /></label><label><span>Status</span><select name="enabled"><option value="true" ${target.enabled ? "selected" : ""}>Enabled</option><option value="false" ${!target.enabled ? "selected" : ""}>Disabled</option></select></label></div>`,
      async (form) => {
        const body = {
          priority: optionalNumber(form.elements.priority.value, true) ?? 1,
          weight: optionalNumber(form.elements.weight.value, true) ?? 1,
          enabled: form.elements.enabled.value === "true",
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
  loadView();
})();
