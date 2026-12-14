//! Audit logging + tool-call detail rendering (A7 Agent Gateway).
//! Extracted from main.rs (R7 modularization). No behavior changes.

use crate::{json, Write, J};
pub(crate) fn tool_detail(name: &str, args: &J) -> String {
    let s = |key: &str| args.get(key).and_then(|v| v.as_str()).unwrap_or("");
    match name {
        "memory_search" => format!("query={}", s("query")),
        "memory_store" => format!("name={}", s("name")),
        "memory_update" => format!("name={}", s("name")),
        "memory_delete" => format!("name={}", s("name")),
        "remember" => format!("koid={}", s("koid")),
        "get" | "explain" | "trace" | "forget" | "evolve" | "verify" => {
            format!("koid={}", s("koid"))
        }
        "get_by_idem" => format!("key={}", s("key")),
        "find_similar" => format!("query={}", s("query")),
        "compile_context" => format!("task={}", s("task")),
        "document_ingest" => format!("path={}", s("path")),
        "session_init" => format!("agent={}", s("agent_id")),
        "import" => format!("source={}", s("source")),
        "restore" => format!("backup={}", s("backup")),
        _ => String::new(),
    }
}

/// Open-append-close per call costs ~300ms on Windows once the log grows
/// (AV rescans the file on every open) — dogfood-measured at 15MB/146K
/// lines. Keep one handle per process instead; the path is fixed per
/// server instance (one db dir), reopened only if it ever changes.
static AUDIT: std::sync::OnceLock<std::sync::Mutex<Option<(String, std::fs::File)>>> =
    std::sync::OnceLock::new();

/// `{db_path}.audit.log` — the one audit log path for this db.
pub(crate) fn audit_log_path(db_path: &str) -> String {
    format!("{db_path}.audit.log")
}

/// Plain caller text that an audit line may record: 1 to 64 chars of `[A-Za-z0-9_:./-]` (the
/// slash keeps method labels such as `session/init`). Anything else is recorded as a placeholder.
pub(crate) fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:./-".contains(&b))
}

/// Append a JSON line to the audit log. A `tool` label that is not [`plain`] (a tools/call name is
/// the caller's text, checked after the tenant) is recorded as `<invalid>`.
pub(crate) fn audit_log(db_path: &str, agent_id: &str, tool: &str, outcome: &str, detail: &str) {
    let tool = if plain(tool) { tool } else { "<invalid>" };
    let log_path = audit_log_path(db_path);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let entry = json!({
        "ts": ts,
        "agent": agent_id,
        "tool": tool,
        "outcome": outcome,
        // at most 200 bytes, cut on a character boundary
        "detail": &detail[..(0..=detail.len().min(200)).rev().find(|i| detail.is_char_boundary(*i)).unwrap_or(0)],
    });
    let mut guard = AUDIT
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap(); // justified: Mutex poison is unrecoverable
    if guard.as_ref().map(|(p, _)| p != &log_path).unwrap_or(true) {
        *guard = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok()
            .map(|f| (log_path.clone(), f));
    }
    if let Some((_, f)) = guard.as_mut() {
        let _ = writeln!(f, "{}", entry);
    }
}

/// Enterprise audit retention (Task 7): startup rotation. Rewrite the
/// audit log keeping only entries whose `ts` (unix seconds) is at or past
/// `now - retention_days * 86400`. A line that does not parse (or lacks a
/// numeric ts) is kept — rotation must never destroy evidence it cannot
/// date. Called once at serve start, license-gated in main.rs; community
/// mode never rotates (byte-for-byte v0.4.0).
pub(crate) fn rotate(db_path: &str, retention_days: u64) {
    let log_path = audit_log_path(db_path);
    let text = match std::fs::read_to_string(&log_path) {
        Ok(t) => t,
        Err(_) => return, // no log yet — nothing to rotate
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cutoff = now.saturating_sub(retention_days.saturating_mul(86_400));
    let kept: String = text
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|v| v.get("ts").and_then(|t| t.as_u64()))
                .map(|ts| ts >= cutoff)
                .unwrap_or(true)
        })
        .flat_map(|l| [l, "\n"])
        .collect();
    if kept == text {
        return; // nothing expired — leave the file byte-for-byte
    }
    if let Err(e) = std::fs::write(&log_path, &kept) {
        tracing::warn!(path = %log_path, "audit retention rotation failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    /// A long detail is cut to 200 bytes on a character boundary: text where byte 200 falls
    /// inside a character (an element name in another script) is logged, not a panic.
    #[test]
    fn a_long_detail_is_cut_on_a_character_boundary() {
        let db = std::env::temp_dir().join(format!("audit-cut-{}", std::process::id()));
        let db = db.to_string_lossy().to_string();
        for detail in [
            "é".repeat(150),
            format!("x{}", "€".repeat(100)),
            "a".repeat(300),
        ] {
            super::audit_log(&db, "alice", "certify_element", "error", &detail);
        }
        let log = std::fs::read_to_string(super::audit_log_path(&db)).unwrap();
        let _ = std::fs::remove_file(super::audit_log_path(&db));
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        for l in &lines {
            let d = l["detail"].as_str().unwrap();
            assert!(d.len() <= 200 && d.len() > 190, "{}", d.len());
        }
    }

    /// Seeded fuzz: whatever a caller names as the tool, its audit line is one parseable JSON
    /// line whose `tool` is the name when plain (1 to 64 chars of `[A-Za-z0-9_:./-]`, checked
    /// here by an independent oracle), else `<invalid>`.
    #[test]
    fn the_tool_label_is_the_name_when_plain_else_invalid_seeded() {
        const ALPHABET: &[char] = &[
            'a',
            'Z',
            '0',
            '9',
            '_',
            ':',
            '.',
            '-',
            '/',
            ' ',
            '\n',
            '\r',
            '\t',
            '"',
            '\\',
            '\u{0}',
            '\u{7f}',
            'é',
            '\u{202e}',
            '\u{1F600}',
            '{',
            '}',
        ];
        let db = std::env::temp_dir().join(format!("audit-tool-fuzz-{}", std::process::id()));
        let db = db.to_string_lossy().to_string();
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut names = Vec::new();
        for _ in 0..400 {
            // plain text near the 64-char edge; half the time one character in it is not plain
            let len = next(80) as usize;
            let mut name: Vec<char> = (0..len).map(|_| ALPHABET[next(9) as usize]).collect();
            if len > 0 && next(2) == 0 {
                let at = next(len as u64) as usize;
                name[at] = ALPHABET[9 + next(ALPHABET.len() as u64 - 9) as usize];
            }
            let name: String = name.into_iter().collect();
            super::audit_log(&db, "alice", &name, "error", "fuzz");
            names.push(name);
        }
        let log = std::fs::read_to_string(super::audit_log_path(&db)).unwrap();
        let _ = std::fs::remove_file(super::audit_log_path(&db));
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), names.len(), "one line per call");
        let oracle = |s: &str| {
            (1..=64).contains(&s.chars().count())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_:./-".contains(c))
        };
        let (mut kept, mut cut) = (0, 0);
        for (line, name) in lines.iter().zip(&names) {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let want = if oracle(name) {
                name.as_str()
            } else {
                "<invalid>"
            };
            assert_eq!(v["tool"], want, "name {name:?}");
            if want == "<invalid>" {
                cut += 1;
            } else {
                kept += 1;
            }
        }
        assert!(
            kept > 50 && cut > 50,
            "both sides exercised: {kept} kept, {cut} cut"
        );
    }
}
