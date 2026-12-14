# The Fabric mount in Studio

This is the upstream note for the Studio side of ADR-0008 in the
`india-gov-data-fabric` repository. It adds an **Applications** menu with **Chat** (the Ask panel)
and **Fabric** (Catalog, Governed Query), plus the same-origin `/fabric/*` mount they use.

## Configuration

| Variable | Meaning |
|---|---|
| `AIKOQL_FABRIC_URL` | base URL of the fabric service, e.g. `http://127.0.0.1:8088` (no trailing slash). Unset → the mount answers 503 with instructions. |
| `AIKOQL_FABRIC_TOKEN` | the bridge token: HMAC key used to sign a short-lived statement of the signed-in Studio user. Must equal the fabric's `FABRIC_TOKEN_SPEC` token. Never exposed to the browser and never sent raw. |
| `AIKOQL_FABRIC_TENANT` | organisation asserted when the Studio session has no tenant. Default `local`. |

## Security posture

- `/fabric/*` requires a valid Studio session; unauthenticated requests get 401 before any relay.
- The session's user is the fabric identity: Studio signs
  `{v:1, aud:"fabric", sub, org, roles, iat, exp}` with the bridge token and sends
  `X-Fabric-Assertion`. No shared service credential speaks for everyone, so the same login works
  for both products.
- The fabric verifies the HMAC, audience, version, 60 s expiry and clock skew. A bad assertion is
  refused even if a bearer token is also present.
- Only an allowlist of paths is relayed; dataset segments are validated; `..`, `//`, backslashes and
  control characters are refused.
- No Cookie header is forwarded. The upstream host comes from the environment, never the request.
- Responses are capped at 8 MiB; 2 s connect timeout and 20 s overall.
- Redirects from the configured Fabric endpoint are refused before another origin can receive
  the signed user assertion.
- The CSP is unchanged (`connect-src 'self'`), and neither UI is framed.

## Files

- `src/fabric.rs` — allowlist, URL construction, per-user assertion signing, relay and tests.
- `src/http.rs` — session check + relay + `/studio/assets/fabric.js`.
- `src/studio.rs` — nav group, two panels, script tag, tests.
- `assets/studio/fabric.js` — the panel itself (textContent only; no inline handlers).
- `assets/studio/app.js` — titles, panel loaders, four `ACTIONS` entries.

## Run

```bash
AIKOQL_FABRIC_URL=http://127.0.0.1:8088 \
AIKOQL_FABRIC_TOKEN=change-me \
  aikoql serve --listen 127.0.0.1:9090 --tcp-token 'svc:local:admin' --metrics-addr 127.0.0.1:9091 ./kb
# Studio: http://127.0.0.1:9091/
```

The fabric side must carry the same token, e.g. `FABRIC_TOKEN_SPEC=change-me:local:analyst`. A
plain reverse proxy cannot mint a per-user assertion; use the built-in mount, or terminate the
signed assertion in the proxy. See the fabric repository's
`docs/product/STUDIO-FABRIC-PANEL.md`.
