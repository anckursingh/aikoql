// The Fabric panel (ADR-0008 in the india-gov-data-fabric repository).
//
// Studio groups AIKOQL applications under Applications: Chat (the Ask panel) and Fabric
// (Catalog, Governed Query), with knowledge tools under Work/Govern/Tune.
//
// Same-origin by design: Studio's CSP is connect-src 'self', so every request goes to
// /fabric/... and the server relays an allowlisted path to the fabric service. This script never
// builds markup from server data: every value is inserted with textContent, so a publisher's
// field name cannot become HTML.
//
// Loaded after app.js; the function declarations below are global, which is how app.js's
// switchPanel and ACTIONS reach them.
"use strict";

var fabricCatalog = null;
var fabricSession = 0;
var fabricCatalogRequest = 0;
var fabricQueryRequest = 0;
var fabricPreviewRequest = 0;
var fabricDesiredDatasets = {};

function invalidateFabricQuery() {
  fabricQueryRequest++;
  for (var id of ["fabric-result", "fabric-plan", "fabric-trace", "fabric-query-msg"]) {
    var el = document.getElementById(id);
    if (el) el.textContent = "";
  }
}

function clearFabricWorkspace() {
  fabricSession++;
  fabricCatalogRequest++;
  fabricPreviewRequest++;
  invalidateFabricQuery();
  fabricCatalog = null;
  fabricDesiredDatasets = {};
  ["fabric-catalog", "fabric-detail", "fabric-preview", "fabric-result",
   "fabric-plan", "fabric-trace", "fabric-msg", "fabric-query-msg"].forEach(function (id) {
    var element = document.getElementById(id);
    if (element) element.textContent = "";
  });
  var datasets = document.getElementById("fabric-datasets");
  if (datasets) datasets.replaceChildren();
}

function fabricEl(tag, cls, text) {
  var n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined && text !== null) n.textContent = String(text).slice(0, 2048);
  return n;
}

function fabricBadge(text, cls) {
  return fabricEl("span", "badge " + (cls || ""), text);
}

function fabricStatusClass(status) {
  var s = String(status || "").toUpperCase();
  if (s === "LOADED" || s === "DISCOVERED" || s === "VALIDATED" || s === "ACQUIRED") return "badge-cyan";
  if (s === "BLOCKED") return "badge-red";
  if (s === "PENDING" || s === "NOT_ACQUIRED") return "badge-purple";
  return "";
}

function fabricWhen(ts) {
  if (!ts) return "—";
  var d = new Date(ts);
  if (isNaN(d.getTime())) return String(ts);
  return d.toISOString().replace("T", " ").slice(0, 19) + "Z";
}

// One transport: the session CSRF header, a 401 returns to sign-in, and the server's error text is
// surfaced rather than replaced.
async function fabricFetch(path, init) {
  var session = fabricSession;
  var opts = init || {};
  var headers = opts.body ? { "Content-Type": "application/json" } : {};
  if (tenantContext) headers["X-Aikoql-Tenant"] = tenantContext;
  opts.headers = authHeaders(headers);
  var res = await fetch(path, opts);
  if (session !== fabricSession) throw new Error("session changed");
  if (res.status === 401 && res.headers.get("X-Aikoql-Fabric-Upstream") !== "1") {
    showLogin();
    var box = document.getElementById("login-error");
    if (box) box.textContent = "Session expired — sign in again";
    throw new Error("session expired");
  }
  var text = await res.text();
  if (session !== fabricSession) throw new Error("session changed");
  var data = {};
  try { data = text ? JSON.parse(text) : {}; } catch (_) {
    if (res.ok) throw new Error("Fabric returned malformed JSON");
    data = { error: "Fabric returned a malformed error response" };
  }
  if (!res.ok) {
    var msg = data.error || ("HTTP " + res.status);
    if (data.detail) msg += " — " + data.detail;
    var err = new Error(msg);
    err.payload = data;
    err.status = res.status;
    throw err;
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) throw new Error("Fabric returned malformed JSON");
  return data;
}

function fabricTable(headers, rows) {
  var table = fabricEl("table");
  var thead = fabricEl("thead");
  var htr = fabricEl("tr");
  headers.slice(0, 100).forEach(function (h) { htr.appendChild(fabricEl("th", null, h)); });
  thead.appendChild(htr);
  table.appendChild(thead);
  var tbody = fabricEl("tbody");
  rows.slice(0, 200).forEach(function (cells) {
    var tr = fabricEl("tr");
    cells.slice(0, 100).forEach(function (cell) {
      var td = fabricEl("td");
      if (cell instanceof Node) td.appendChild(cell);
      else td.textContent = cell === undefined || cell === null ? "" : String(cell).slice(0, 2048);
      tr.appendChild(td);
    });
    tbody.appendChild(tr);
  });
  table.appendChild(tbody);
  return table;
}

function fabricColumns(rows) {
  var keys = [], seen = new Set();
  for (var i = 0; i < rows.length && i < 200 && keys.length < 100; i++) {
    var row = rows[i] || {};
    for (var key in row) {
      if (!Object.prototype.hasOwnProperty.call(row, key) || seen.has(key)) continue;
      seen.add(key);
      keys.push(key);
      if (keys.length >= 100) break;
    }
  }
  return keys;
}

function fabricSetMessage(id, text, isError) {
  var box = document.getElementById(id);
  if (!box) return;
  box.textContent = String(text || "").slice(0, 2048);
  box.className = isError ? "error-text" : "";
}

function fabricFillDatasets(previousSelection) {
  var select = document.getElementById("fabric-datasets");
  if (!select || !fabricCatalog) return;
  var previous = previousSelection || {};
  if (!previousSelection) Array.prototype.forEach.call(select.options, function (o) { if (o.selected) previous[o.value] = true; });
  select.textContent = "";
  (fabricCatalog.datasets || []).slice(0, 200).forEach(function (d) {
    var opt = document.createElement("option");
    opt.value = d.dataset_id;
    opt.textContent = d.dataset_id + " (" + d.manifest_status + ")";
    if (!d.usable) opt.disabled = true;
    if (previous[d.dataset_id]) opt.selected = true;
    select.appendChild(opt);
  });
}

function invalidateFabricCatalogDependents() {
  fabricPreviewRequest++;
  invalidateFabricQuery();
  for (var id of ["fabric-detail", "fabric-preview"]) {
    var el = document.getElementById(id);
    if (el) el.textContent = "";
  }
}

async function loadFabricCatalog() {
  var session = fabricSession;
  var request = ++fabricCatalogRequest;
  var box = document.getElementById("fabric-catalog");
  if (!box) return;
  var selected = fabricDesiredDatasets;
  var datasetSelect = document.getElementById("fabric-datasets");
  if (datasetSelect) {
    if (datasetSelect.options.length) {
      selected = {};
      Array.prototype.forEach.call(datasetSelect.options, function (o) { if (o.selected) selected[o.value] = true; });
      fabricDesiredDatasets = selected;
    }
    datasetSelect.replaceChildren();
  }
  fabricCatalog = null;
  invalidateFabricCatalogDependents();
  fabricSetMessage("fabric-msg", "Loading…", false);
  box.textContent = "";
  box.appendChild(fabricEl("div", "loading", "Loading the fabric catalog…"));
  try {
    var data = await fabricFetch("/fabric/v1/catalog");
    if (session !== fabricSession || request !== fabricCatalogRequest) return;
    if (!Array.isArray(data.datasets) || !data.datasets.every(function (d) {
      return d && typeof d.dataset_id === "string" && d.dataset_id.length > 0 && d.dataset_id.length <= 256
        && typeof d.manifest_status === "string" && d.manifest_status.length <= 64
        && typeof d.usable === "boolean";
    })) throw new Error("Fabric returned a malformed catalog");
    invalidateFabricCatalogDependents();
    fabricCatalog = data;
    fabricFillDatasets(selected);
    fabricSetMessage("fabric-msg", "Updated " + fabricWhen(data.generated_at), false);
    box.textContent = "";

    var counts = data.counts || {};
    var summary = fabricEl("div", "card");
    summary.appendChild(fabricEl("div", null,
      (counts.total || 0) + " datasets · " + (counts.usable || 0) + " usable · " +
      (counts.blocked || 0) + " blocked · " + (counts.not_acquired || 0) + " not acquired · " +
      (counts.with_schema || 0) + " with schema"));
    var p = data.principal || {};
    summary.appendChild(fabricEl("div", "muted",
      "Principal: " + (p.id || "?") + " · " + (p.verified ? "verified" : "UNVERIFIED (local operator mode)") +
      " · policy engine: " + (data.policy_engine || "?")));
    summary.appendChild(fabricEl("p", "muted", data.note || ""));
    box.appendChild(summary);

    var rows = data.datasets.slice(0, 200).map(function (d) {
      var open = fabricEl("button", "btn btn-sec btn-sm", "Open");
      open.dataset.click = "fabricOpen";
      open.dataset.source = d.dataset_id;
      var status = fabricEl("span");
      status.appendChild(fabricBadge(d.manifest_status, fabricStatusClass(d.manifest_status)));
      if (d.usable) { status.appendChild(document.createTextNode(" ")); status.appendChild(fabricBadge("usable", "badge-cyan")); }
      if (d.blocked) { status.appendChild(document.createTextNode(" ")); status.appendChild(fabricBadge("blocked evidence", "badge-red")); }
      return [
        d.dataset_id,
        d.domain || "—",
        d.publisher || "—",
        status,
        d.row_count === undefined || d.row_count === null ? "—" : String(d.row_count),
        d.schema_available ? "known" : "none",
        open
      ];
    });
    var card = fabricEl("div", "card");
    card.appendChild(fabricEl("h3", null, "Data products"));
    card.appendChild(fabricTable(
      ["Dataset", "Domain", "Publisher", "Status", "Rows", "Schema", ""], rows));
    box.appendChild(card);
  } catch (e) {
    if (session !== fabricSession || request !== fabricCatalogRequest) return;
    fabricCatalog = null;
    if (datasetSelect) datasetSelect.replaceChildren();
    box.textContent = "";
    var card2 = fabricEl("div", "card");
    card2.appendChild(fabricEl("h3", null, "Fabric is not available"));
    card2.appendChild(fabricEl("p", "error-text", e.message));
    var hint = "The Studio server must be started with AIKOQL_FABRIC_URL pointing at the fabric " +
      "service and AIKOQL_FABRIC_TOKEN set to the fabric's bridge token; the mount relays only " +
      "the paths this panel uses and forwards no Studio cookie.";
    if (e.status === 401) {
      hint = "The fabric refused the signed statement of this Studio session. Check that " +
        "AIKOQL_FABRIC_TOKEN (Studio) and FABRIC_TOKEN_SPEC (fabric) carry the same token.";
    } else if (e.status === 403) {
      hint = "The fabric policy refused this Studio user. The fabric decides per user; this is " +
        "not a Studio permission error.";
    } else if (e.status === 503) {
      hint = "The Studio server is missing AIKOQL_FABRIC_URL or AIKOQL_FABRIC_TOKEN, so /fabric " +
        "is not bridged. Set both and restart Studio.";
    }
    card2.appendChild(fabricEl("p", "muted", hint));
    box.appendChild(card2);
    fabricSetMessage("fabric-msg", "Unavailable", true);
  }
}

async function loadFabricQueryPanel() {
  if (!fabricCatalog) { await loadFabricCatalog(); return; }
  fabricFillDatasets();
}


function fabricDataset(id) {
  var list = (fabricCatalog && fabricCatalog.datasets) || [];
  for (var i = 0; i < list.length; i++) if (list[i].dataset_id === id) return list[i];
  return null;
}

function openFabricDataset(id) {
  var box = document.getElementById("fabric-detail");
  if (!box) return;
  var d = fabricDataset(id);
  box.textContent = "";
  if (!d) { box.appendChild(fabricEl("p", "error-text", "Unknown dataset: " + id)); return; }

  var card = fabricEl("div", "card");
  card.appendChild(fabricEl("h3", null, d.dataset_id));
  card.appendChild(fabricBadge(d.manifest_status, fabricStatusClass(d.manifest_status)));
  function line(label, value) {
    var row = fabricEl("div", "muted", label + ": " + (value === undefined || value === null || value === "" ? "—" : value));
    row.style.fontSize = "11px";
    card.appendChild(row);
  }
  line("Publisher", d.publisher);
  line("Licence", d.license);
  line("Domain", d.domain);
  line("Classification", d.category + " · " + d.classification);
  line("Source / table", (d.source || "—") + " / " + (d.table || "—"));
  line("Manifest", d.manifest_status + (d.usable ? " · usable" : " · not usable"));
  line("Snapshot", d.snapshot_id);
  line("Rows", d.row_count);
  line("Retrieved", fabricWhen(d.retrieved_at));
  line("SHA-256", d.sha256 ? d.sha256.slice(0, 16) + "…" : "—");
  line("Schema", d.schema_available ? "known" : "none");

  if (d.blocked) {
    card.appendChild(fabricEl("p", "error-text", "Blocked: " + d.blocked.reason + " — " + d.blocked.detail));
    if (d.blocked.operator_action) card.appendChild(fabricEl("p", "muted", "Operator action: " + d.blocked.operator_action));
  }
  if (d.warnings && d.warnings.length) {
    card.appendChild(fabricEl("p", "muted", "Warnings: " + d.warnings.join("; ")));
  }

  if (d.usable) {
    var btn = fabricEl("button", "btn btn-sec btn-sm", "Preview 20 rows");
    btn.dataset.click = "fabricPreview";
    btn.dataset.source = d.dataset_id;
    var actions = fabricEl("div");
    actions.style.marginTop = "8px";
    actions.appendChild(btn);
    card.appendChild(actions);
    var preview = fabricEl("div");
    preview.id = "fabric-preview";
    card.appendChild(preview);
    var note = fabricEl("p", "muted",
      "A preview is the raw ingested rows the fabric holds (path: source_preview), authorised at " +
      "dataset level. It is not an ontology answer, and column-level obligations are not applied.");
    note.style.fontSize = "11px";
    card.appendChild(note);
  }
  box.appendChild(card);
}

async function previewFabricDataset(id) {
  var session = fabricSession;
  var request = ++fabricPreviewRequest;
  var box = document.getElementById("fabric-preview");
  if (!box) return;
  box.textContent = "";
  box.appendChild(fabricEl("div", "loading", "Reading rows…"));
  try {
    var res = await fetch("/fabric/v1/sources/" + encodeURIComponent(id) + "/rows/stream?limit=20",
      { headers: authHeaders(tenantContext ? { "X-Aikoql-Tenant": tenantContext } : {}) });
    if (session !== fabricSession || request !== fabricPreviewRequest) return;
    if (res.status === 401 && res.headers.get("X-Aikoql-Fabric-Upstream") !== "1") {
      showLogin(); throw new Error("session expired");
    }
    if (!res.ok) {
      var body = await res.text();
      if (session !== fabricSession || request !== fabricPreviewRequest) return;
      throw new Error(body || ("HTTP " + res.status));
    }
    var raw = await res.text();
    if (session !== fabricSession || request !== fabricPreviewRequest) return;
    var meta = null, failure = null, rows = [];
    var malformed = false;
    var pos = 0;
    for (var scanned = 0; scanned < 100 && pos < raw.length && pos < 262144; scanned++) {
      var end = raw.indexOf("\n", pos);
      if (end < 0 || end > 262144) end = Math.min(raw.length, 262144);
      var line = raw.slice(pos, end);
      pos = end + 1;
      if (!line.trim()) continue;
      var evt;
      try { evt = JSON.parse(line); } catch (_) { malformed = true; break; }
      if (!evt || typeof evt !== "object" || Array.isArray(evt)) { malformed = true; break; }
      if (evt.event === "source") {
        if (typeof evt.snapshot_id !== "string" || !evt.snapshot_id) { malformed = true; break; }
        meta = evt;
      }
      if (evt.event === "error") failure = evt;
      if (evt.event === "row") {
        if (!evt.row || typeof evt.row !== "object" || Array.isArray(evt.row)) { malformed = true; break; }
        if (rows.length < 20) rows.push(evt.row);
      }
    }
    if (malformed) throw new Error("Fabric returned a malformed preview");
    if (pos < raw.length) throw new Error("Fabric preview exceeded the display budget");
    if (failure) {
      meta = failure;
      if (typeof meta.error !== "string" || !meta.error) meta.error = "Source preview refused";
    }
    if (!meta || (meta.event !== "source" && meta.event !== "error"))
      throw new Error("Fabric returned a malformed preview");
    box.textContent = "";
    if (meta && meta.error) {
      if (meta.code === "SOURCE_DB_UNAVAILABLE") {
        var dbCard = fabricEl("div", "card");
        dbCard.appendChild(fabricEl("h3", null, "Source database is not running"));
        dbCard.appendChild(fabricEl("p", "error-text", meta.detail || meta.error));
        dbCard.appendChild(fabricEl("p", "muted",
          "The catalogue and governance work without it. Start PostgreSQL with " +
          "docker compose up -d postgres (or point SOURCE_PG_PORT at a running server), then retry."));
        box.appendChild(dbCard);
      } else {
        box.appendChild(fabricEl("p", "error-text",
          meta.error + (meta.detail ? " — " + meta.detail : "")));
      }
      return;
    }
    box.appendChild(fabricEl("div", "muted",
      "source_preview · snapshot " + ((meta && meta.snapshot_id) || "—") + " · " + rows.length + " row(s)"));
    var keys = fabricColumns(rows.slice(0, 20));
    box.appendChild(fabricTable(keys, rows.slice(0, 20).map(function (r) {
      return keys.map(function (k) {
        var v = r[k];
        return v !== null && typeof v === "object" ? JSON.stringify(v) : v;
      });
    })));
  } catch (e) {
    if (session !== fabricSession || request !== fabricPreviewRequest) return;
    box.textContent = "";
    box.appendChild(fabricEl("p", "error-text", "Preview failed: " + e.message));
  }
}


function fabricTrace(states) {
  var box = document.getElementById("fabric-trace");
  if (!box) return;
  var steps = [
    ["request", "Request received"],
    ["policy", "Policy decision"],
    ["scope", "Ontology / scope check"],
    ["executed", "Executed"],
    ["provenance", "Provenance"]
  ];
  box.textContent = "";
  steps.forEach(function (s) {
    var state = states[s[0]] || "pending";
    var cls = state === "done" ? "badge-cyan" : state === "fail" ? "badge-red" : "badge-purple";
    box.appendChild(fabricBadge(s[1], cls));
    box.appendChild(document.createTextNode(" "));
  });
}

function fabricError(box, payload, statusText) {
  box.textContent = "";
  var card = fabricEl("div", "card");
  card.appendChild(fabricEl("h3", null, (payload && payload.error) || statusText || "Request refused"));
  if (payload && payload.code) card.appendChild(fabricEl("div", "muted", "code: " + payload.code));
  if (payload && payload.rule) card.appendChild(fabricEl("div", "muted", "rule: " + payload.rule));
  if (payload && Array.isArray(payload.reasons)) {
    payload.reasons.slice(0, 40).forEach(function (r) { card.appendChild(fabricEl("div", "muted", "· " + r)); });
  }
  if (payload && payload.detail) card.appendChild(fabricEl("p", "muted", payload.detail));
  if (payload && Array.isArray(payload.unenforced) && payload.unenforced.length) {
    card.appendChild(fabricEl("p", "error-text", "Controls NOT checked: " +
      payload.unenforced.slice(0, 40).map(function (v) { return String(v).slice(0, 128); }).join(", ")));
  }
  card.appendChild(fabricEl("p", "muted", "No rows were returned. This is a refusal, not an empty result."));
  box.appendChild(card);
}

async function runFabricQuery() {
  var session = fabricSession;
  var request = ++fabricQueryRequest;
  var out = document.getElementById("fabric-result");
  var plan = document.getElementById("fabric-plan");
  if (!out || !plan) return;
  out.textContent = "";
  plan.textContent = "";
  fabricSetMessage("fabric-query-msg", "", false);

  if (!fabricCatalog) { fabricSetMessage("fabric-query-msg", "Load the Fabric catalog first.", true); return; }

  var entity = (document.getElementById("fabric-entity").value || "").trim();
  if (!entity) { fabricSetMessage("fabric-query-msg", "Entity is required.", true); return; }
  var select = document.getElementById("fabric-datasets");
  var datasets = [];
  if (select) {
    Array.prototype.forEach.call(select.options, function (o) { if (o.selected) datasets.push(o.value); });
  }
  if (!datasets.length) { fabricSetMessage("fabric-query-msg", "Select at least one dataset.", true); return; }
  var body = { entity: entity, datasets: datasets };
  var limit = parseInt(document.getElementById("fabric-limit").value, 10);
  if (!isNaN(limit) && limit > 0) body.limit = limit;

  fabricTrace({ request: "done" });
  fabricSetMessage("fabric-query-msg", "Authorising…", false);
  var data;
  try {
    data = await fabricFetch("/fabric/v1/query", { method: "POST", body: JSON.stringify(body) });
    if (session !== fabricSession || request !== fabricQueryRequest) return;
    if (!data.plan || typeof data.plan !== "object" || Array.isArray(data.plan)
        || !data.result || typeof data.result !== "object" || Array.isArray(data.result)
        || !Array.isArray(data.result.results)
        || !data.result.results.every(function (r) {
          return r && typeof r === "object" && !Array.isArray(r);
        }) || !Array.isArray(data.unenforced || []))
      throw new Error("Fabric returned a malformed query response");
  } catch (e) {
    if (session !== fabricSession || request !== fabricQueryRequest) return;
    var payload = e.payload || { error: e.message };
    var states = { request: "done", policy: "done" };
    if (e.status === 403 || e.status === 401) states = { request: "done", policy: "fail" };
    if (e.status === 409) states.scope = "fail";
    if (e.status === 422) { states.scope = "done"; states.executed = "fail"; }
    fabricTrace(states);
    fabricSetMessage("fabric-query-msg", "Refused", true);
    fabricError(out, payload, payload.error);
    return;
  }

  fabricTrace({ request: "done", policy: "done", scope: "done", executed: "done", provenance: "done" });
  fabricSetMessage("fabric-query-msg", "Executed", false);
  plan.textContent = String((data.plan && data.plan.text) || "").slice(0, 8192);

  var meta = fabricEl("div", "card");
  meta.appendChild(fabricEl("div", null, "Allowed by " + (data.policy || "policy")));
  meta.appendChild(fabricEl("div", "muted", "plan hash: " + ((data.plan && data.plan.hash) || "—")));
  meta.appendChild(fabricEl("div", "muted", "ontology version: " +
    ((data.plan && data.plan.ontology_version) || "not established")));
  var un = data.unenforced || [];
  if (un.length) {
    meta.appendChild(fabricEl("div", "error-text", "Controls NOT checked on this request: " +
      un.slice(0, 40).map(function (v) { return String(v).slice(0, 128); }).join(", ")));
  } else {
    meta.appendChild(fabricEl("div", "muted", "Every control this authorizer knows was evaluated."));
  }
  if (data.provenance_gap) {
    meta.appendChild(fabricEl("div", "error-text",
      "Known provenance gap: per-row mapping provenance (" + data.provenance_gap + ")"));
  }
  out.appendChild(meta);

  var rows = data.result.results;
  var keys = fabricColumns(rows.slice(0, 200));
  var card = fabricEl("div", "card");
  card.appendChild(fabricEl("h3", null, rows.length + " row(s)"));
  if (!rows.length) {
    card.appendChild(fabricEl("p", "muted", "The engine returned no rows."));
  } else {
    card.appendChild(fabricTable(keys, rows.slice(0, 200).map(function (r) {
      return keys.map(function (k) {
        var v = r[k];
        return v !== null && typeof v === "object" ? JSON.stringify(v) : v;
      });
    })));
  }
  out.appendChild(card);
}

