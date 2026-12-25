#!/usr/bin/env python3
"""Minimal zero-dependency Microsoft Teams outgoing webhook adapter for AikoQL Ask.

Verifies Teams HMAC-SHA256 Authorization header, forwards the message text to
`/api/v1/intelligence/ask` (`mode: "fusion"` by default), and replies with the
query, top evidence excerpts, and Data Boundary Receipt.

Environment:
  AIKOQL_URL              e.g. http://127.0.0.1:8080
  AIKOQL_TOKEN            scoped AikoQL bearer token
  AIKOQL_TENANT           optional tenant header (X-Aikoql-Tenant)
  AIKOQL_MODE             "fusion" (default), "documents", or "knowledge"
  TEAMS_WEBHOOK_SECRET    base64-encoded Teams outgoing webhook secret (required)
  PORT                    listen port (default: 8092)
"""

import base64
import hashlib
import hmac
import json
import os
import re
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

AIKOQL_URL = os.environ.get("AIKOQL_URL", "http://127.0.0.1:8080").rstrip("/")
AIKOQL_TOKEN = os.environ.get("AIKOQL_TOKEN", "")
AIKOQL_TENANT = os.environ.get("AIKOQL_TENANT", "")
AIKOQL_MODE = os.environ.get("AIKOQL_MODE", "fusion")
TEAMS_WEBHOOK_SECRET = os.environ.get("TEAMS_WEBHOOK_SECRET", "")


def verify_teams_signature(body: bytes, auth_header: str) -> bool:
    if not TEAMS_WEBHOOK_SECRET or not auth_header.startswith("HMAC "):
        return False
    try:
        key = base64.b64decode(TEAMS_WEBHOOK_SECRET)
    except Exception:
        return False
    expected = base64.b64encode(hmac.new(key, body, hashlib.sha256).digest()).decode("ascii")
    return hmac.compare_digest(expected, auth_header[5:].strip())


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


def format_teams_reply(result: dict) -> dict:
    data = result.get("data", result)
    boundary = data.get("boundary") or {}
    lines = []
    gen = data.get("generated_query") or {}
    if gen.get("query"):
        lines.append(f"**Query:** `{gen['query']}`")
    evidence = data.get("evidence") or []
    if not evidence:
        err = (data.get("error") or {}).get("message")
        lines.append(err or "No matching results found.")
    else:
        for item in evidence[:4]:
            props = item.get("properties") or {}
            txt = props.get("excerpt") or item.get("excerpt") or json.dumps(item)[:180]
            lines.append(f"- {txt}")
    lines.append(
        f"*Boundary:* {boundary.get('rows_sent_externally', 0)} rows sent · "
        f"{boundary.get('prompt_bytes_sent', 0)} B prompt · "
        f"{boundary.get('secrets_redacted', 0)} redacted"
        + (" · verified cache" if boundary.get("verified_cache_hit") else "")
    )
    return {"type": "message", "text": "\n\n".join(lines)}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:
        if self.path != "/teams/ask":
            self.send_response(404)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if not verify_teams_signature(body, self.headers.get("Authorization", "")):
            self.send_response(401)
            self.end_headers()
            return
        msg = json.loads(body.decode("utf-8"))
        # Strip Teams <at>BotName</at> mention markup before sending to AikoQL.
        question = re.sub(r"<at>[^<]*</at>", "", msg.get("text", "")).strip()
        if not question:
            reply = {"type": "message", "text": "Please include a question after mentioning the bot."}
        else:
            try:
                reply = format_teams_reply(ask_aikoql(question))
            except Exception as exc:
                reply = {"type": "message", "text": f"AikoQL error: {exc}"}
        encoded = json.dumps(reply).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def log_message(self, fmt: str, *args) -> None:
        return


if __name__ == "__main__":
    port = int(os.environ.get("PORT", "8092"))
    print(f"AikoQL Teams adapter listening on 127.0.0.1:{port}/teams/ask")
    HTTPServer(("127.0.0.1", port), Handler).serve_forever()
