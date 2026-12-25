/**
 * AikoQL Sovereign Ask — Embeddable zero-dependency widget.
 *
 * Drop into any internal portal or app:
 *   <script
 *     src="https://your-aikoql-host/studio-next/ask-widget.js"
 *     data-endpoint="https://your-aikoql-host/api/v1/intelligence/ask"
 *     data-mode="fusion"
 *     data-tenant=""
 *     data-title="Ask Enterprise KB"
 *   ></script>
 *
 * Never embeds credentials: relies on same-origin session cookies or
 * an optional runtime token via `window.AIKOQL_ASK_TOKEN`.
 */
(function () {
  "use strict";
  if (window.__aikoqlAskWidgetMounted) return;
  window.__aikoqlAskWidgetMounted = true;

  const script = document.currentScript;
  const endpoint =
    (script && script.getAttribute("data-endpoint")) ||
    "/api/v1/intelligence/ask";
  const mode = (script && script.getAttribute("data-mode")) || "fusion";
  const tenant = (script && script.getAttribute("data-tenant")) || "";
  const title =
    (script && script.getAttribute("data-title")) || "Ask AikoQL";

  const style = document.createElement("style");
  style.textContent = `
    #akw-btn{position:fixed;right:20px;bottom:20px;z-index:2147483000;background:#10b981;color:#fff;border:none;border-radius:999px;padding:12px 18px;font:600 13px/1 system-ui,-apple-system,sans-serif;box-shadow:0 8px 24px rgba(0,0,0,.22);cursor:pointer}
    #akw-panel{position:fixed;right:20px;bottom:72px;z-index:2147483000;width:360px;max-width:calc(100vw - 32px);height:440px;max-height:calc(100vh - 100px);display:none;flex-direction:column;background:#0f172a;color:#e2e8f0;border:1px solid #334155;border-radius:14px;overflow:hidden;box-shadow:0 16px 40px rgba(0,0,0,.4);font:13px/1.45 system-ui,-apple-system,sans-serif}
    #akw-hdr{padding:10px 14px;background:#1e293b;border-bottom:1px solid #334155;display:flex;justify-content:space-between;align-items:center}
    #akw-log{flex:1;overflow-y:auto;padding:12px;display:flex;flex-direction:column;gap:10px}
    .akw-msg{padding:8px 10px;border-radius:10px;background:#1e293b;white-space:pre-wrap;word-break:break-word}
    .akw-meta{margin-top:6px;font-size:10px;color:#34d399;font-family:ui-monospace,monospace}
    #akw-form{display:flex;gap:6px;padding:10px;border-top:1px solid #334155;background:#0f172a}
    #akw-in{flex:1;border:1px solid #475569;border-radius:8px;padding:8px 10px;background:#1e293b;color:#f8fafc;font:inherit;outline:none}
    #akw-send{border:none;border-radius:8px;padding:8px 12px;background:#10b981;color:#fff;font-weight:600;cursor:pointer}
  `;
  document.head.appendChild(style);

  const btn = document.createElement("button");
  btn.id = "akw-btn";
  btn.type = "button";
  btn.textContent = title;

  const panel = document.createElement("div");
  panel.id = "akw-panel";
  panel.innerHTML =
    '<div id="akw-hdr"><strong></strong><button type="button" id="akw-close" style="background:none;border:none;color:#94a3b8;font-size:16px;cursor:pointer">×</button></div>' +
    '<div id="akw-log"><div class="akw-msg" style="color:#94a3b8">Sovereign Ask — zero DB rows leave AikoQL.</div></div>' +
    '<form id="akw-form"><input id="akw-in" placeholder="Ask about your KB..." autocomplete="off"/><button id="akw-send" type="submit">Ask</button></form>';
  panel.querySelector("strong").textContent = title;

  document.body.appendChild(btn);
  document.body.appendChild(panel);

  const log = panel.querySelector("#akw-log");
  const input = panel.querySelector("#akw-in");

  btn.addEventListener("click", () => {
    panel.style.display = panel.style.display === "flex" ? "none" : "flex";
    if (panel.style.display === "flex") input.focus();
  });
  panel.querySelector("#akw-close").addEventListener("click", () => {
    panel.style.display = "none";
  });

  panel.querySelector("#akw-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const q = input.value.trim();
    if (!q) return;
    input.value = "";
    const u = document.createElement("div");
    u.className = "akw-msg";
    u.style.background = "#064e3b";
    u.textContent = q;
    log.appendChild(u);

    const headers = { "Content-Type": "application/json", "X-Aikoql-Csrf": "1" };
    if (tenant) headers["X-Aikoql-Tenant"] = tenant;
    if (window.AIKOQL_ASK_TOKEN) {
      headers["Authorization"] = "Bearer " + window.AIKOQL_ASK_TOKEN;
    }

    const body = { question: q };
    if (mode === "documents") {
      body.mode = "documents";
      body.evidence_only = true;
    } else if (mode === "fusion" || mode === "knowledge") {
      body.mode = mode;
    }

    const card = document.createElement("div");
    card.className = "akw-msg";
    try {
      const res = await fetch(endpoint, {
        method: "POST",
        credentials: "same-origin",
        headers,
        body: JSON.stringify(body),
      });
      const json = await res.json();
      const data = json.data || json;
      const b = data.boundary || {};
      const lines = [];
      if (data.generated_query && data.generated_query.query) {
        lines.push("Query: " + data.generated_query.query);
      }
      const ev = Array.isArray(data.evidence) ? data.evidence : [];
      if (ev.length === 0) {
        lines.push(
          (data.error && data.error.message) || "No matching results found."
        );
      } else {
        ev.slice(0, 4).forEach((item) => {
          const txt =
            (item.properties && item.properties.excerpt) ||
            item.excerpt ||
            JSON.stringify(item).slice(0, 180);
          lines.push("• " + txt);
        });
      }
      card.textContent = lines.join("\n");
      const meta = document.createElement("div");
      meta.className = "akw-meta";
      meta.textContent =
        (b.rows_sent_externally ?? 0) +
        " rows sent · " +
        (b.prompt_bytes_sent ?? 0) +
        " B prompt" +
        (b.verified_cache_hit ? " · verified cache" : "");
      card.appendChild(meta);
    } catch (err) {
      card.textContent =
        "Request failed: " + (err instanceof Error ? err.message : String(err));
    }
    log.appendChild(card);
    log.scrollTop = log.scrollHeight;
  });
})();
