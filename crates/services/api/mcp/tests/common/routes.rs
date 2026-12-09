// The REST router's route table, read from its source. Shared by the router's own session test and
// the tenant sweep (each `include!`s this file), so the two can never read the table differently.

/// Every `(method, path)` the router in `src` matches. A prefix route gets a sample path under its
/// prefix (`x` for the variable part). Every arm of the router's match is read, however rustfmt
/// wraps it; an arm this cannot read is a panic, never a route the sweeps silently miss.
fn every_route(src: &str) -> Vec<(String, String)> {
    let body = &src[src.find("fn route_inner(").unwrap()..src.find("fn check_auth(").unwrap()];
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut lines = body.lines().skip_while(|l| !l.contains("match (method, path"));
    // rustfmt puts every arm of the router's match one level in from the `match`
    let arm_indent = indent(lines.next().expect("the router's match")) + 4;
    let lines: Vec<&str> = lines.collect();
    let end = lines
        .iter()
        .position(|l| indent(l) == arm_indent && l.trim_start().starts_with("_ =>"))
        .expect("the router's match ends in a catch-all arm");
    let mut out = Vec::new();
    let mut i = 0;
    while i < end {
        let line = lines[i];
        let t = line.trim();
        i += 1;
        if t.is_empty() || indent(line) != arm_indent || t.starts_with("//") || t.starts_with('}') || t == "{" {
            continue;
        }
        // the arm's pattern: this line and the ones after it, up to its `=>`
        let mut pattern = t.to_string();
        while !pattern.contains("=>") && i < end {
            pattern.push(' ');
            pattern.push_str(lines[i].trim());
            i += 1;
        }
        let pattern = pattern.split("=>").next().unwrap().trim();
        let route = read_arm(pattern)
            .unwrap_or_else(|| panic!("cannot read the route arm `{pattern}`"));
        if route.1.starts_with("/api/v1/") {
            out.push(route);
        }
    }
    out
}

/// `("METHOD", "/path")` or `("METHOD", p) if p.starts_with("/prefix") ...`, however spaced.
fn read_arm(pattern: &str) -> Option<(String, String)> {
    if pattern.contains(" | ") {
        return None;
    }
    let rest = pattern.strip_prefix('(')?.trim_start().strip_prefix('"')?;
    let (method, rest) = rest.split_once('"')?;
    let rest = rest.trim_start().strip_prefix(',')?.trim_start();
    let path = if let Some(p) = rest.strip_prefix('"') {
        p.split('"').next()?.to_string()
    } else {
        let i = rest.find("starts_with(\"")?;
        let prefix = rest[i + 13..].split('"').next()?;
        let mut p = format!("{}{}", prefix, if prefix.ends_with('/') { "x" } else { "" });
        if rest.contains("ends_with(\"/status\")") {
            p.push_str("/status");
        }
        p
    };
    Some((method.to_string(), path))
}
