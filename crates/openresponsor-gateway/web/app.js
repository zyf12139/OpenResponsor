(() => {
  "use strict";

  const TOKEN_STORAGE_KEY = "openresponsor.adminToken";
  const views = {
    dashboard: ["Dashboard", "A live view of your gateway control plane."],
    providers: ["Providers", "Configure upstream connections and encrypted credentials."],
    models: ["Models", "Review the canonical model catalog exposed by the gateway."],
    "virtual-models": ["Virtual models", "Inspect aliases and their route targets."],
    keys: ["API keys", "Create and revoke client credentials."],
    usage: ["Usage & logs", "Review token usage, cost and recent requests."],
    settings: ["Settings", "Check access and local control-plane configuration."],
  };

  const state = {
    token: sessionStorage.getItem(TOKEN_STORAGE_KEY) || "",
    view: "dashboard",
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

  function splitList(value) {
    return value.split(",").map((item) => item.trim()).filter(Boolean);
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
      if (view === "settings") {
        await api("/api/v1/overview");
        setConnection("connected", "Connected");
      }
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
  }

  async function loadProviders() {
    const response = await api("/api/v1/providers");
    const rows = response.data || [];
    $("#providers-table").innerHTML = rows.length ? rows.map((provider) => `
      <tr>
        <td><strong>${escapeHtml(provider.display_name || provider.name)}</strong><div class="muted">${escapeHtml(provider.name)}</div></td>
        <td>${escapeHtml(provider.kind)}</td>
        <td><code>${escapeHtml(provider.base_url)}</code></td>
        <td>${formatNumber((provider.credentials || []).length)}</td>
        <td><span class="badge ${provider.enabled ? "success" : "danger"}">${provider.enabled ? "Enabled" : "Disabled"}</span></td>
      </tr>`).join("") : emptyRow(5, "No providers configured.");
  }

  async function loadModels() {
    const response = await api("/api/v1/models");
    const rows = response.data || [];
    $("#models-table").innerHTML = rows.length ? rows.map((model) => {
      const capabilities = model.capabilities || {};
      const enabledCapabilities = ["chat", "streaming", "tools", "vision"].filter((name) => capabilities[name]).join(", ");
      return `<tr>
        <td><strong>${escapeHtml(model.display_name || model.id)}</strong><div class="muted"><code>${escapeHtml(model.id)}</code></div></td>
        <td>${escapeHtml(model.id.split("/")[0] || "")}</td>
        <td>${escapeHtml(enabledCapabilities || "—")}</td>
        <td>${escapeHtml(model.context_window ? formatNumber(model.context_window) : "—")}</td>
        <td>${escapeHtml(model.source)}</td>
        <td><span class="badge ${model.enabled ? "success" : "danger"}">${model.enabled ? "Enabled" : "Disabled"}</span></td>
      </tr>`;
    }).join("") : emptyRow(6, "No models in the catalog.");
  }

  async function loadVirtualModels() {
    const response = await api("/api/v1/virtual-models");
    const rows = response.data || [];
    $("#virtual-models-table").innerHTML = rows.length ? rows.map((model) => `
      <tr>
        <td><strong>${escapeHtml(model.display_name || model.id)}</strong><div class="muted">${escapeHtml(model.description || model.id)}</div></td>
        <td>${escapeHtml(model.strategy)}</td>
        <td><span class="badge ${model.enabled ? "success" : "danger"}">${model.enabled ? "Enabled" : "Disabled"}</span></td>
        <td><div class="target-list">${(model.targets || []).length ? model.targets.map((target) => `<div class="target"><span><code>${escapeHtml(target.model_id)}</code></span><small>priority ${escapeHtml(target.priority)} · weight ${escapeHtml(target.weight)} · ${target.enabled ? "enabled" : "disabled"}</small></div>`).join("") : '<span class="muted">No route targets.</span>'}</div></td>
      </tr>`).join("") : emptyRow(4, "No virtual models configured.");
  }

  async function loadKeys() {
    const response = await api("/api/v1/keys");
    const rows = response.data || [];
    $("#keys-table").innerHTML = rows.length ? rows.map((key) => `
      <tr>
        <td><strong>${escapeHtml(key.name)}</strong><div class="muted">${escapeHtml(key.id)}</div></td>
        <td><code>${escapeHtml(key.key_prefix)}</code></td>
        <td>${escapeHtml((key.scopes || []).join(", ") || "—")}</td>
        <td>${escapeHtml((key.allowed_models || []).join(", ") || "All models")}</td>
        <td>${escapeHtml(formatDate(key.last_used_at))}</td>
        <td><span class="badge ${key.enabled ? "success" : "danger"}">${key.enabled ? "Active" : "Revoked"}</span></td>
        <td>${key.enabled ? `<button class="inline-button" type="button" data-revoke-key="${escapeHtml(key.id)}">Revoke</button>` : ""}</td>
      </tr>`).join("") : emptyRow(7, "No API keys configured.");
    $$("[data-revoke-key]").forEach((button) => button.addEventListener("click", () => revokeKey(button.dataset.revokeKey)));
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
    const secret = form.get("credential_secret").trim();
    const body = {
      name: form.get("name").trim(),
      kind: form.get("kind"),
      base_url: form.get("base_url").trim(),
      auth_type: form.get("auth_type"),
    };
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

  async function createKey(event) {
    event.preventDefault();
    setMessage("key-message", "Creating...");
    const form = new FormData(event.currentTarget);
    const body = { name: form.get("name").trim() };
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
    $("#token-form").addEventListener("submit", connect);
    $("#logout-button").addEventListener("click", logout);
    $("#refresh-button").addEventListener("click", () => loadView(state.view));
    $("#provider-form").addEventListener("submit", createProvider);
    $("#key-form").addEventListener("submit", createKey);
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
  }

  bind();
  if (state.token) $("#admin-token").value = state.token;
  loadView();
})();
