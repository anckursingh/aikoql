// The REST router's route table, read from its source. Shared by the router's own session test and
// the tenant sweep (each `include!`s this file), so the two can never read the table differently.

/// Every `(method, path)` the router in `src` matches. A prefix route gets a sample path under its
/// prefix (`x` for the variable part).
fn every_route(src: &str) -> Vec<(String, String)> {
    let body = &src[src.find("fn route_inner(").unwrap()..src.find("fn check_auth(").unwrap()];
    let mut out = Vec::new();
    for line in body.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("(\"") else {
            continue;
        };
        let Some((method, rest)) = rest.split_once("\", ") else {
            continue;
        };
        let path = if let Some(p) = rest.strip_prefix('"') {
            p.split('"').next().unwrap().to_string()
        } else if let Some(i) = rest.find("starts_with(\"") {
            let prefix = rest[i + 13..].split('"').next().unwrap();
            let mut p = format!("{}{}", prefix, if prefix.ends_with('/') { "x" } else { "" });
            if rest.contains("ends_with(\"/status\")") {
                p.push_str("/status");
            }
            p
        } else {
            continue;
        };
        if path.starts_with("/api/v1/") {
            out.push((method.to_string(), path));
        }
    }
    out
}
