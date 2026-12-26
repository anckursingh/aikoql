#!/usr/bin/env python3
"""Minimal zero-dependency Slack slash-command adapter for AikoQL Sovereign Ask.

Verifies Slack HMAC-SHA256 request signatures, forwards the question to
`/api/v1/intelligence/ask` (`mode: "fusion"` by default) with zero raw DB rows
leaving AikoQL, and replies with the query + top excerpts + Data Boundary Receipt.

Environment:
  AIKOQL_URL              e.g. http://127.0.0.1:8080
  AIKOQL_TOKEN            scoped AikoQL bearer token for this workspace
  AIKOQL_TENANT           optional tenant header (X-Aikoql-Tenant)
  AIKOQL_MODE             "fusion" (default), "documents", or "knowledge"
  SLACK_SIGNING_SECRET    Slack app signing secret (required)
  PORT                    listen port (default: 8091)
"""

import hashlib
import hmac
import json
import os
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

AIKOQL_URL = os.environ.get("AIKOQL_URL", "http://127.0.0.1:8080").rstrip("/")
AIKOQL_TOKEN = os.environ.get("AIKOQL_TOKEN", "")
AIKOQL_TENANT = os.environ.get("AIKOQL_TENANT", "")
AIKOQL_MODE = os.environ.get("AIKOQL_MODE", "fusion")
SLACK_SIGNING_SECRET = os.environ.get("SLACK_SIGNING_SECRET", "")


def verify_slack_signature(body: bytes, timestamp: str, signature: str) -> bool:
    if not SLACK_SIGNING_SECRET or not timestamp or not signature:
        return False
    try:
        if abs(time.time() - int(timestamp)) > 300:
            return False
    except ValueError:
        return False
    base = f"v0:{timestamp}:{body.decode('utf-8', errors='replace')}".encode("utf-8")
    digest = hmac.new(SLACK_SIGNING_SECRET.encode("utf-8"), base, hashlib.sha256).hexdigest()
    return hmac.compare_digest(f"v0={digest}", signature)


def ask_aikoql(question: str) -> dict:
    payload = {"question": question}
    if AIKOQL_MODE == "documents":
        payload["mode"] = "documents"
        payload["evidence_only"] = True
    elif AIKOQL_MODE in ("fusion", "knowledge"):
        payload["mode"] = AIKOQL_MODE
    headers = {
        "Content-Type": "application/json",
        "X-Aikoql-Csrf": "1",
    }
    if AIKOQL_TOKEN:
        headers["Authorization"] = f"Bearer {AIKOQL_TOKEN}"
    if AIKOQL_TENANT:
        headers["X-Aikoql-Tenant"] = AIKOQL_TENANT
    req = urllib.request.Request(
        f"{AIKOQL_URL}/api/v1/intelligence/ask",
        data=json.dumps(payload).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def format_slack_reply(result: dict) -> dict:
    data = result.get("data", result)
    boundary = data.get("boundary") or {}
    lines = []
    gen = data.get("generated_query") or {}
    if gen.get("query"):
        lines.append(f"*Query:* `{gen['query']}`")
    evidence = data.get("evidence") or []
    if not evidence:
        err = (data.get("error") or {}).get("message")
        lines.append(err or "No matching results found.")
    else:
        for item in evidence[:4]:
            props = item.get("properties") or {}
            txt = props.get("excerpt") or item.get("excerpt") or json.dumps(item)[:180]
            lines.append(f"• {txt}")
    receipt = (
        f"_Boundary: {boundary.get('rows_sent_externally', 0)} rows sent · "
        f"{boundary.get('prompt_bytes_sent', 0)} B prompt · "
        f"{boundary.get('secrets_redacted', 0)} redacted"
        + (" · verified cache_" if boundary.get("verified_cache_hit") else "_")
    )
    lines.append(receipt)
    return {"response_type": "ephemeral", "text": "\n".join(lines)}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:
        if self.path != "/slack/ask":
            self.send_response(404)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        ts = self.headers.get("X-Slack-Request-Timestamp", "")
        sig = self.headers.get("X-Slack-Signature", "")
        if not verify_slack_signature(body, ts, sig):
            self.send_response(401)
            self.end_headers()
            return
        params = urllib.parse.parse_qs(body.decode("utf-8"))
        question = (params.get("text") or [""])[0].strip()
        if not question:
            reply = {"response_type": "ephemeral", "text": "Usage: `/ask <question>`"}
        else:
            try:
                reply = format_slack_reply(ask_aikoql(question))
            except Exception as exc:
                reply = {"response_type": "ephemeral", "text": f"AikoQL error: {exc}"}
        encoded = json.dumps(reply).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def log_message(self, fmt: str, *args) -> None:
        return


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "8091"))
    print(f"AikoQL Slack adapter listening on 127.0.0.1:{port}/slack/ask")
    HTTPServer(("127.0.0.1", port), Handler).serve_forever()
