# PR90 Fabric cookie CSRF RED

The stage-2 red team sent a cookie-authenticated POST to `/fabric/v1/query?not_token=1` without `X-Aikoql-Csrf`. The pre-fix server returned 502 after entering the relay instead of rejecting the request with 403: `cookie_write_without_csrf` had used `path.contains("token=")`. The real-server regression in `crates/services/api/mcp/tests/fabric_relay.rs` now checks 403 with no upstream request and a valid CSRF control.
