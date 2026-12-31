//! Aikoql Studio Next — The Knowledge OS Desktop.
//!
//! Built with React + Vite + TS + Tailwind + Radix + TanStack Table under
//! `web/studio-next/`, committed to `assets/studio-next/`, embedded in the
//! binary, and served same-origin at `/`, `/studio`, and `/studio-next/`
//! under `STUDIO_HEADERS`.

pub(crate) const STUDIO_NEXT_HTML: &str = include_str!("../assets/studio-next/index.html");
pub(crate) const STUDIO_NEXT_JS: &str = include_str!("../assets/studio-next/assets/app.js");
pub(crate) const STUDIO_NEXT_CSS: &str = include_str!("../assets/studio-next/assets/app.css");
pub(crate) const STUDIO_NEXT_ASK_WIDGET_JS: &str =
    include_str!("../assets/studio-next/ask-widget.js");
pub(crate) const STUDIO_NEXT_VIS_JS: &str = include_str!("../assets/studio-next/vis-network.js");

pub(crate) const STUDIO_NEXT_MEMORY_BENCHMARK: &str =
    include_str!("../assets/studio-next/agent-memory-benchmark-2026-12-31.json");

/// Security headers for the Studio page itself (`GET /`, `/studio`, and
/// `/studio-next/`). Everything the page loads is same-origin (bundled scripts
/// and `/api/*`), so scripts and connections are confined to the origin.
pub(crate) const STUDIO_HEADERS: &[(&str, &str)] = &[
    (
        "Content-Security-Policy",
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'; \
         base-uri 'none'; object-src 'none'; form-action 'self'",
    ),
    ("X-Frame-Options", "DENY"),
    ("Referrer-Policy", "no-referrer"),
    ("X-Content-Type-Options", "nosniff"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_next_assets_are_embedded_and_csp_safe() {
        assert!(
            STUDIO_NEXT_HTML.contains("/studio-next/assets/app.js"),
            "Studio Next HTML must reference /studio-next/assets/app.js"
        );
        assert!(
            STUDIO_NEXT_HTML.contains("/studio-next/assets/app.css"),
            "Studio Next HTML must reference /studio-next/assets/app.css"
        );
        assert!(
            !STUDIO_NEXT_HTML.contains("<script>"),
            "Studio Next HTML must not contain inline scripts (CSP script-src 'self')"
        );
        assert!(
            STUDIO_NEXT_JS.len() > 10_000,
            "Studio Next JS bundle should be non-empty"
        );
        assert!(
            STUDIO_NEXT_CSS.len() > 1_000,
            "Studio Next CSS bundle should be non-empty"
        );
        assert!(
            STUDIO_NEXT_VIS_JS.len() > 100_000,
            "Studio Next vis-network.js should be embedded"
        );
        assert!(
            STUDIO_NEXT_ASK_WIDGET_JS.len() > 1_000,
            "Studio Next ask-widget.js should be embedded"
        );
    }
}
