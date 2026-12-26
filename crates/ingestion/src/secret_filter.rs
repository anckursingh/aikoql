//! MRFC-0070 Phase A7: Secret/PII Filtering.
//!
//! Scans KnowledgeIr for secrets, API keys, tokens, emails, credit card
//! numbers, and other sensitive data. Redacts them before KO creation.
//!
//! Strategy: regex-based detection with redaction markers. This is a
//! defense-in-depth layer — connector-level filtering is the primary
//! defense; this catches what leaks through.
//!
//! Known limits (R8.1): pattern-based detection catches known formats only.
//! It does not decode URL-encoded or base64-encoded text or reassemble
//! secrets split across lines, so a determined adversary can bypass it.
//! Document-level filtering is the real boundary; this layer redacts
//! plain-text leaks.

use crate::ir::KnowledgeIr;

/// A detected secret/PII item with its redacted replacement.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SecretFinding {
    /// What was found (type category).
    pub kind: SecretKind,
    /// Where it was found (entity name or fact id).
    pub location: String,
    /// The redacted text (original replaced with [REDACTED:<kind>]).
    pub redacted: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum SecretKind {
    ApiKey,
    BearerToken,
    JwtToken,
    AwsKey,
    PrivateKey,
    Password,
    Email,
    CreditCard,
    Ssn,
    ConnectionString,
    GenericToken,
}

/// The full detector inventory — the PII-filtering configuration the
/// compliance evidence pack reports (MRFC-0020 Phase 4). Single source of
/// truth; the pack tool maps this, it does not keep its own list.
pub const ALL_KINDS: &[SecretKind] = &[
    SecretKind::ApiKey,
    SecretKind::BearerToken,
    SecretKind::JwtToken,
    SecretKind::AwsKey,
    SecretKind::PrivateKey,
    SecretKind::Password,
    SecretKind::Email,
    SecretKind::CreditCard,
    SecretKind::Ssn,
    SecretKind::ConnectionString,
    SecretKind::GenericToken,
];

impl SecretKind {
    pub fn as_str(&self) -> &str {
        match self {
            SecretKind::ApiKey => "API_KEY",
            SecretKind::BearerToken => "BEARER_TOKEN",
            SecretKind::JwtToken => "JWT_TOKEN",
            SecretKind::AwsKey => "AWS_KEY",
            SecretKind::PrivateKey => "PRIVATE_KEY",
            SecretKind::Password => "PASSWORD",
            SecretKind::Email => "EMAIL",
            SecretKind::CreditCard => "CREDIT_CARD",
            SecretKind::Ssn => "SSN",
            SecretKind::ConnectionString => "CONNECTION_STRING",
            SecretKind::GenericToken => "GENERIC_TOKEN",
        }
    }
}

impl SecretKind {
    /// A credential (something that grants access), as opposed to personal
    /// data (email, SSN, card number): the first is never handed back, the
    /// second is a per-scope policy.
    pub fn is_credential(&self) -> bool {
        !matches!(
            self,
            SecretKind::Email | SecretKind::CreditCard | SecretKind::Ssn
        )
    }
}

/// Like [`redact_text`], but masks credentials only (keys, tokens, passwords,
/// private keys, connection strings); personal data is left as it is.
pub fn redact_credentials(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|piece| {
            let token = piece.trim_end();
            match detect_secret(token) {
                Some(kind) if !token.is_empty() && kind.is_credential() => {
                    format!("[REDACTED:{}]{}", kind.as_str(), &piece[token.len()..])
                }
                _ => piece.to_string(),
            }
        })
        .collect()
}

/// Redact contiguous credit card digit spans (including space/NBSP/dash/dot/underscore
/// separated cards) before per-token splitting in [`redact_text`].
fn redact_credit_cards_in_text(text: &str) -> String {
    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].1.is_ascii_digit() {
            i += 1;
            continue;
        }
        // Collect digit groups (byte_start, byte_end, digits) within one run.
        let mut groups: Vec<(usize, usize, String)> = Vec::new();
        while i < chars.len() && chars[i].1.is_ascii_digit() {
            let g_start = chars[i].0;
            let mut g = String::new();
            let mut g_end = g_start;
            while i < chars.len() && chars[i].1.is_ascii_digit() {
                g.push(chars[i].1);
                g_end = chars[i].0 + chars[i].1.len_utf8();
                i += 1;
            }
            groups.push((g_start, g_end, g));
            let mut sep = i;
            while sep < chars.len() && is_card_separator(chars[sep].1) {
                sep += 1;
            }
            if sep > i && sep < chars.len() && chars[sep].1.is_ascii_digit() {
                i = sep;
            } else {
                break;
            }
        }
        let mut start = 0;
        while start < groups.len() {
            let mut acc = String::new();
            let mut matched_end: Option<usize> = None;
            for (end, (_, _, digits)) in groups.iter().enumerate().skip(start) {
                acc.push_str(digits);
                if acc.len() > 19 {
                    break;
                }
                let is_luhn =
                    (13..=19).contains(&acc.len()) && is_card_prefix(&acc) && luhn_ok(&acc);
                let is_4x4_dash = end - start == 3
                    && groups[start..=end].iter().all(|(_, _, g)| g.len() == 4)
                    && text[groups[start].0..groups[end].1].contains('-');
                if is_luhn || is_4x4_dash {
                    matched_end = Some(end);
                }
            }
            if let Some(end) = matched_end {
                replacements.push((groups[start].0, groups[end].1));
                start = end + 1;
            } else {
                start += 1;
            }
        }
    }
    if replacements.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (s, e) in replacements {
        out.push_str(&text[cursor..s]);
        out.push_str("[REDACTED:CREDIT_CARD]");
        cursor = e;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redact secrets from free text: each whitespace-separated token that
/// looks like a secret becomes `[REDACTED:<KIND>]`; the rest is verbatim.
pub fn redact_text(text: &str) -> String {
    let pre = redact_credit_cards_in_text(text);
    pre.split_inclusive(char::is_whitespace)
        .map(|piece| {
            let token = piece.trim_end();
            match detect_secret(token) {
                Some(kind) if !token.is_empty() => {
                    format!("[REDACTED:{}]{}", kind.as_str(), &piece[token.len()..])
                }
                _ => piece.to_string(),
            }
        })
        .collect()
}

/// Scan and redact secrets from a KnowledgeIr.
/// Returns the redacted IR and a list of findings.
pub fn filter_secrets(ir: &KnowledgeIr) -> (KnowledgeIr, Vec<SecretFinding>) {
    let mut redacted = ir.clone();
    let mut findings = Vec::new();

    // Scan entity names
    for entity in &mut redacted.entities {
        if let Some(kind) = detect_secret(&entity.name) {
            let original = entity.name.clone();
            entity.name = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: format!("entity.name: {}", original),
                redacted: entity.name.clone(),
            });
        }
        // Scan entity mentions
        for mention in &mut entity.mentions {
            if let Some(kind) = detect_secret(mention) {
                let _original = mention.clone();
                *mention = format!("[REDACTED:{}]", kind.as_str());
                findings.push(SecretFinding {
                    kind,
                    location: format!("entity.{}.mentions", entity.name),
                    redacted: mention.clone(),
                });
            }
        }
    }

    // Scan fact statements and their evidence snippets (SEC-004). The whole
    // field is replaced, not marker-prefixed: a prefixed statement still
    // embeds the raw value, and the snippet is raw source text.
    for fact in &mut redacted.facts {
        if let Some(kind) = detect_secret(&fact.statement) {
            fact.statement = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: "fact.statement".to_string(),
                redacted: fact.statement.clone(),
            });
        }
        if let Some(snippet) = &fact.snippet {
            if let Some(kind) = detect_secret(snippet) {
                fact.snippet = Some(format!("[REDACTED:{}]", kind.as_str()));
                findings.push(SecretFinding {
                    kind,
                    location: "fact.snippet".to_string(),
                    redacted: fact.snippet.clone().unwrap_or_default(),
                });
            }
        }
    }

    // Same boundary for the remaining rendered fields: relation endpoints,
    // event descriptions/triggers, temporal text.
    for rel in &mut redacted.relations {
        if let Some(kind) = detect_secret(&rel.subject) {
            rel.subject = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: "relation.subject".to_string(),
                redacted: rel.subject.clone(),
            });
        }
        if let Some(kind) = detect_secret(&rel.object) {
            rel.object = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: "relation.object".to_string(),
                redacted: rel.object.clone(),
            });
        }
    }
    for ev in &mut redacted.events {
        if let Some(kind) = detect_secret(&ev.description) {
            ev.description = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: "event.description".to_string(),
                redacted: ev.description.clone(),
            });
        }
        if let Some(trigger) = &ev.trigger {
            if let Some(kind) = detect_secret(trigger) {
                ev.trigger = Some(format!("[REDACTED:{}]", kind.as_str()));
                findings.push(SecretFinding {
                    kind,
                    location: "event.trigger".to_string(),
                    redacted: ev.trigger.clone().unwrap_or_default(),
                });
            }
        }
    }
    for t in &mut redacted.temporal {
        if let Some(kind) = detect_secret(&t.text) {
            t.text = format!("[REDACTED:{}]", kind.as_str());
            findings.push(SecretFinding {
                kind,
                location: "temporal.text".to_string(),
                redacted: t.text.clone(),
            });
        }
    }

    (redacted, findings)
}

/// Detect if a string contains a secret pattern.
fn detect_secret(text: &str) -> Option<SecretKind> {
    // API keys: common patterns. "sk-" matches on a word boundary —
    // "disk-", "task-" etc. must not trigger it.
    let lower = text.to_lowercase();
    let sk_api_key = lower.match_indices("sk-").any(|(i, _)| {
        i == 0
            || !lower[..i].chars().last().unwrap_or('a').is_alphanumeric()
            || (i >= 2 && matches!(&lower.as_bytes()[i - 2..i], b"\\n" | b"\\r" | b"\\t"))
    });
    if sk_api_key && text.len() > 20 {
        return Some(SecretKind::ApiKey);
    }
    if contains_pattern(text, "api_key=")
        || contains_pattern(text, "apikey=")
        || contains_pattern(text, "api-key=")
        || contains_pattern(text, "api-key:")
    {
        return Some(SecretKind::ApiKey);
    }
    // GitHub PATs
    if text.contains("github_pat_") || text.contains("ghp_") {
        return Some(SecretKind::ApiKey);
    }
    // Slack tokens: xoxb- (bot), xoxp- (user), xoxa- (app), xoxr- (refresh)
    if contains_pattern(text, "xoxb-")
        || contains_pattern(text, "xoxp-")
        || contains_pattern(text, "xoxa-")
        || contains_pattern(text, "xoxr-")
    {
        return Some(SecretKind::ApiKey);
    }
    // Stripe keys: sk_live_ / sk_test_ / pk_live_ / pk_test_ / rk_*
    if contains_pattern(text, "sk_live_")
        || contains_pattern(text, "sk_test_")
        || contains_pattern(text, "pk_live_")
        || contains_pattern(text, "pk_test_")
        || contains_pattern(text, "rk_live_")
        || contains_pattern(text, "rk_test_")
    {
        return Some(SecretKind::ApiKey);
    }

    // Google OAuth access tokens
    if contains_pattern(text, "ya29.") {
        return Some(SecretKind::BearerToken);
    }
    // Bearer tokens — require ≥20 contiguous non-whitespace chars after
    // "Bearer " to avoid matching prose like "Bearer of good news".
    if let Some(idx) = text.to_lowercase().find("bearer ") {
        let first_token: String = text[idx + 7..]
            .chars()
            .take_while(|c| !c.is_whitespace())
            .collect();
        if first_token.len() >= 20 {
            return Some(SecretKind::BearerToken);
        }
    }

    // JWT tokens (header.payload.signature pattern)
    if is_jwt(text) {
        return Some(SecretKind::JwtToken);
    }

    // AWS keys
    if has_aws_access_key_id(text)
        || (contains_pattern(text, "aws_access_key") || contains_pattern(text, "AWS_ACCESS_KEY"))
    {
        return Some(SecretKind::AwsKey);
    }

    // Private keys
    if text.contains("-----BEGIN") && (text.contains("PRIVATE KEY") || text.contains("RSA PRIVATE"))
    {
        return Some(SecretKind::PrivateKey);
    }

    // Connection strings (before password — Server=...Password= is a conn string)
    if contains_pattern(text, "mongodb://")
        || contains_pattern(text, "mongodb+srv://")
        || contains_pattern(text, "postgresql://")
        || contains_pattern(text, "mysql://")
        || contains_pattern(text, "postgres://")
        || (contains_pattern(text, "Server=") && contains_pattern(text, "Password="))
    {
        return Some(SecretKind::ConnectionString);
    }

    // Passwords
    if contains_pattern(text, "password=")
        || contains_pattern(text, "passwd=")
        || contains_pattern(text, "pwd=")
    {
        return Some(SecretKind::Password);
    }

    // Email addresses
    if is_email(text) {
        return Some(SecretKind::Email);
    }

    // Credit card numbers (basic Luhn-like patterns)
    if is_credit_card(text) {
        return Some(SecretKind::CreditCard);
    }

    // SSN (US)
    if is_ssn(text) {
        return Some(SecretKind::Ssn);
    }

    // Generic token: long base64-like strings
    if is_likely_token(text) {
        return Some(SecretKind::GenericToken);
    }

    None
}

/// An AWS access key id: AKIA (long-term) or ASIA (temporary) followed by
/// 16 uppercase letters/digits, as a whole token — never a substring of
/// prose ("Asia Pacific", "Malaysia").
fn has_aws_access_key_id(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        w.len() == 20
            && (w.starts_with("AKIA") || w.starts_with("ASIA"))
            && w.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    })
}

fn contains_pattern(text: &str, pattern: &str) -> bool {
    text.to_lowercase().contains(&pattern.to_lowercase())
}

fn is_jwt(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3
        && parts[0].len() > 10
        && parts[1].len() > 10
        && parts[2].len() > 10
        && parts[0]
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        && parts[1]
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

fn is_email(text: &str) -> bool {
    // Simple email detection: word@domain.tld
    let words: Vec<&str> = text.split_whitespace().collect();
    for w in &words {
        if w.contains('@') {
            let parts: Vec<&str> = w.split('@').collect();
            if parts.len() == 2
                && !parts[0].is_empty()
                && parts[1].contains('.')
                && parts[0]
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '+')
            {
                return true;
            }
        }
    }
    false
}

fn luhn_ok(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        let Some(mut d) = b.is_ascii_digit().then(|| (b - b'0') as u32) else {
            return false;
        };
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn is_card_separator(c: char) -> bool {
    matches!(c, ' ' | '-' | '.' | '_' | '\u{00A0}' | '\u{2013}')
}

fn is_card_prefix(digits: &str) -> bool {
    digits.starts_with('3')
        || digits.starts_with('4')
        || digits.starts_with('5')
        || digits.starts_with('6')
}

fn is_credit_card(text: &str) -> bool {
    // Scan contiguous runs of digits separated only by card separators (never
    // crossing prose letters/commas), so unrelated numbers scattered across a
    // sentence cannot merge into a fake card number. Inside each run, check
    // digit-group-aligned sub-windows of 13..=19 digits so an adjacent year or
    // ID (e.g. "4111-1111-1111-1111 2026") cannot hide a valid card.
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // Collect digit groups within one contiguous digit+separator run.
        let mut groups: Vec<String> = Vec::new();
        while i < chars.len() && chars[i].is_ascii_digit() {
            let mut g = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                g.push(chars[i]);
                i += 1;
            }
            groups.push(g);
            let mut sep = i;
            while sep < chars.len() && is_card_separator(chars[sep]) {
                sep += 1;
            }
            if sep > i && sep < chars.len() && chars[sep].is_ascii_digit() {
                i = sep;
            } else {
                break;
            }
        }
        // Check every group-aligned contiguous window of groups.
        for start in 0..groups.len() {
            let mut acc = String::new();
            for end in start..groups.len() {
                acc.push_str(&groups[end]);
                if acc.len() > 19 {
                    break;
                }
                if (13..=19).contains(&acc.len()) && is_card_prefix(&acc) && luhn_ok(&acc) {
                    return true;
                }
                // Preserve exact 4x4 dash-separated group match (even if synthetic non-Luhn).
                if end - start == 3
                    && groups[start..=end].iter().all(|g| g.len() == 4)
                    && text.contains('-')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_ssn(text: &str) -> bool {
    // Match XXX-XX-XXXX pattern
    let parts: Vec<&str> = text.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 3
        && parts[1].len() == 2
        && parts[2].len() == 4
        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit()))
}

fn is_likely_token(text: &str) -> bool {
    // Long strings (>30 chars) that are mostly alphanumeric or base64 chars
    let clean: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    // Pure hex (0-9a-f) is a checksum/hash (sha256, git oids), not a
    // base64 token — engineering docs are full of them.
    if !clean.is_empty() && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    // ponytail: token detection threshold — 40+ char base64-like strings
    // with no spaces are likely tokens/secrets. A '/' or '+' inside an
    // unspaced 40+ char string is a strong base64 signal (AWS secret keys
    // are exactly 40 chars with no '=' suffix).
    if clean.len() >= 40
        && !text.contains(' ')
        && (clean.ends_with('=') || clean.len() > 60 || clean.contains('+') || clean.contains('/'))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    /// A credential is masked; personal data is a separate policy and stays.
    #[test]
    fn redact_credentials_masks_keys_but_not_personal_data() {
        let out =
            redact_credentials("key AKIAIOSFODNN7EXAMPLE mail dana@example.com ssn 123-45-6789");
        assert!(out.contains("[REDACTED:AWS_KEY]"), "{out}");
        assert!(out.contains("dana@example.com"), "{out}");
        assert!(out.contains("123-45-6789"), "{out}");
        assert!(SecretKind::AwsKey.is_credential());
        assert!(!SecretKind::Email.is_credential());
    }

    #[test]
    fn redact_text_hides_aws_key_email_jwt_and_keeps_asia_pacific() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijklmnop";
        let out = redact_text(&format!(
            "key AKIAIOSFODNN7EXAMPLE mail bob@example.com jwt {jwt} region Asia Pacific Malaysia"
        ));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"), "{out}");
        assert!(!out.contains("bob@example.com"), "{out}");
        assert!(!out.contains("eyJhbGci"), "{out}");
        assert!(out.contains("[REDACTED:AWS_KEY]"), "{out}");
        assert!(out.contains("[REDACTED:EMAIL]"), "{out}");
        assert!(out.contains("[REDACTED:JWT_TOKEN]"), "{out}");
        assert!(out.ends_with("region Asia Pacific Malaysia"), "{out}");
    }

    use super::*;

    #[test]
    fn redacts_api_key_in_entity_names() {
        let ir = KnowledgeIr {
            entities: vec![crate::EntityCandidate {
                name: "sk-proj-abcdef1234567890abcdef1234567890".into(),
                type_hint: Some("ApiKey".into()),
                mentions: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (filtered, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert!(filtered.entities[0].name.contains("REDACTED"));
    }

    #[test]
    fn redacts_email_in_mentions() {
        let ir = KnowledgeIr {
            entities: vec![crate::EntityCandidate {
                name: "Contact".into(),
                type_hint: Some("Person".into()),
                mentions: vec!["Email: admin@example.com for support".into()],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::Email);
    }

    #[test]
    fn redacts_jwt_in_facts() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8s".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::JwtToken);
    }

    #[test]
    fn redacts_connection_string() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "Server=prod-db.example.com;Password=superSecret123;Database=mydb"
                    .into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::ConnectionString);
    }

    #[test]
    fn clean_text_passes_through() {
        let ir = KnowledgeIr {
            entities: vec![crate::EntityCandidate {
                name: "TransactionEngine".into(),
                type_hint: Some("Struct".into()),
                mentions: vec!["Handles MVCC transaction isolation".into()],
                confidence: 0.9,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (filtered, findings) = filter_secrets(&ir);
        assert!(findings.is_empty());
        assert_eq!(filtered.entities[0].name, "TransactionEngine");
    }

    #[test]
    fn redacts_aws_key() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::AwsKey);
    }

    #[test]
    fn place_names_containing_asia_are_not_aws_keys() {
        // "asia" matched case-insensitively anywhere: Asia Pacific,
        // Malaysia and Eurasia were redacted as [REDACTED:AWS_KEY].
        for text in [
            "Asia Pacific",
            "Revenue in Malaysia grew",
            "Eurasia Group",
            "ASIA",
        ] {
            assert_eq!(detect_secret(text), None, "{text}");
        }
        assert_eq!(
            detect_secret("key ASIAIOSFODNN7EXAMPLE here"),
            Some(SecretKind::AwsKey)
        );
        assert_eq!(
            detect_secret("AKIAIOSFODNN7EXAMPLE"),
            Some(SecretKind::AwsKey)
        );
    }

    // ---- adversarial / edge-case tests (R8 remediation) ----

    #[test]
    fn base64_encoded_api_key_is_redacted() {
        // base64("sk-proj-" + 30 random chars) ≈ 50-54 chars ending with =
        let encoded = "c2stcHJvai1hYmNkZWYxMjM0NTY3ODkwYWJjZGVmMTIzNDU2Nzg5MA==";
        assert!(encoded.len() > 50);
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: encoded.into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        // Long base64 with suffix = is flagged GenericToken
        assert!(!findings.is_empty());
    }

    #[test]
    fn short_base64_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "aGVsbG8=".into(), // base64("hello") — only 8 chars
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        // Short base64 should not trigger GenericToken (below 40-char threshold)
        assert!(findings.is_empty());
    }

    #[test]
    fn multi_line_private_key_is_redacted() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA...\n-----END RSA PRIVATE KEY-----".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::PrivateKey);
    }

    #[test]
    fn bearer_in_prose_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "Bearer of good news to the entire team".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        // "Bearer " followed by short prose should NOT trigger BearerToken
        for f in &findings {
            assert_ne!(f.kind, SecretKind::BearerToken);
        }
    }

    #[test]
    fn api_key_in_prose_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "the api-key is not a secret here".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        // Bare "api-key" in prose (no = or :) should NOT trigger ApiKey
        for f in &findings {
            assert_ne!(f.kind, SecretKind::ApiKey);
        }
    }

    #[test]
    fn github_pat_is_redacted() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "github_pat_11ABCDEFG1234567890abcdefghijklmnopqrstuv".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::ApiKey);
    }

    #[test]
    fn clean_uuid_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "550e8400-e29b-41d4-a716-446655440000".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        // UUIDs have dashes but aren't SSNs; shouldn't match anything
        assert!(findings.is_empty());
    }

    #[test]
    fn credit_card_with_spaces_is_redacted() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "4111 1111 1111 1111".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(!findings.is_empty());
        assert_eq!(findings[0].kind, SecretKind::CreditCard);
    }

    #[test]
    fn prose_numbers_are_not_redacted_as_credit_card() {
        for text in [
            "Split Orders processed 435 invoices across 59 customers and 2,241 invoice line items. Split Catalog tracks 3,503 tracks, 347 albums, and 275 artists.",
            "ENTERPRISE SLA TARGETS 2026 UPTIME GUARANTEE: 99.95 PERCENT RECOVERY TIME OBJECTIVE RTO: 15 MINUTES RECOVERY POINT OBJECTIVE RPO: 5 MINUTES",
        ] {
            let ir = KnowledgeIr {
                facts: vec![crate::FactCandidate {
                    snippet: None,
                    statement: text.into(),
                    entities: vec![],
                    confidence: 0.5,
                    evidence: Default::default(),
                }],
                ..Default::default()
            };
            let (_, findings) = filter_secrets(&ir);
            assert!(
                findings.is_empty(),
                "false positive on prose: {text} -> {findings:?}"
            );
        }
    }

    #[test]
    fn utf8_before_sk_does_not_panic_and_card_bypasses_are_caught() {
        // UTF-8 multibyte chars immediately before sk- must never panic on char boundaries.
        for s in [
            "aéask-proj-DEMO1234567890ABCDEFGHIJ",
            "a日sk-proj-DEMO1234567890ABCDEFGHIJ",
            "aé\\nsk-proj-DEMO1234567890ABCDEFGHIJ",
        ] {
            let _ = redact_text(s);
        }
        assert!(redact_text("aé\\nsk-proj-DEMO1234567890ABCDEFGHIJ").contains("REDACTED:API_KEY"));

        // Adjacent numbers and alternate separators must still catch valid cards.
        for card in [
            "card 4111111111111111 2026",
            "card 4111-1111-1111-1111 2026",
            "4111.1111.1111.1111",
            "4111_1111_1111_1111",
            "4111  1111  1111  1111",
            "4111\u{00A0}1111\u{00A0}1111\u{00A0}1111",
        ] {
            let out = redact_text(card);
            assert!(
                out.contains("REDACTED:CREDIT_CARD"),
                "card bypass on {card:?} -> {out:?}"
            );
        }
    }

    // ---- R8.1: real-world secret formats ----

    /// Assert that `statement` is detected as exactly `kind`.
    fn assert_redacted_as(statement: &str, kind: SecretKind) {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: statement.into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(
            !findings.is_empty(),
            "expected '{}' to be redacted",
            statement
        );
        assert_eq!(
            findings[0].kind, kind,
            "expected '{:?}' for '{}', got '{:?}'",
            kind, statement, findings[0].kind
        );
    }

    #[test]
    fn slack_bot_token_is_redacted() {
        // R8.1: fixtures built at runtime — GitHub push protection blocks
        // literal token-shaped strings in source even as test fixtures.
        let slack = format!(
            "{}{}-{}-{}-{}",
            "xox", "b", 1234567890u64, 1234567890u64, "abcdefghijklmnopqrstuvwx"
        );
        assert_redacted_as(&slack, SecretKind::ApiKey);
    }

    #[test]
    fn stripe_secret_and_publishable_keys_are_redacted() {
        let stripe = format!("{}{}{}", "sk_", "live_", "51H7abcdEFGHijklMNOPqrst");
        assert_redacted_as(&stripe, SecretKind::ApiKey);
        assert_redacted_as("pk_test_51H7abcdEFGHijklMNOPqrst", SecretKind::ApiKey);
    }

    #[test]
    fn oauth_access_token_is_redacted() {
        assert_redacted_as(
            "ya29.a0AfH6SMB_abcdefghijklmnopqrstuvwxyz0123456789",
            SecretKind::BearerToken,
        );
    }

    #[test]
    fn mongodb_srv_connection_is_redacted() {
        assert_redacted_as(
            "mongodb+srv://user:pass@cluster0.mongodb.net/db",
            SecretKind::ConnectionString,
        );
    }

    #[test]
    fn postgres_url_is_redacted() {
        assert_redacted_as(
            "postgresql://user:pass@host:5432/db",
            SecretKind::ConnectionString,
        );
    }

    #[test]
    fn ghp_fine_grained_pat_is_redacted() {
        assert_redacted_as(
            "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
            SecretKind::ApiKey,
        );
    }

    #[test]
    fn aws_secret_key_is_redacted() {
        // The 40-char AWS secret key is base64-like (no "=" suffix) — the
        // generic-token threshold must catch it at exactly 40 chars.
        assert_redacted_as(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            SecretKind::GenericToken,
        );
    }

    #[test]
    fn ssn_is_redacted() {
        assert_redacted_as("123-45-6789", SecretKind::Ssn);
    }

    #[test]
    fn password_assignment_is_redacted() {
        assert_redacted_as("password=Sup3rSecret!", SecretKind::Password);
    }

    #[test]
    fn bearer_token_is_redacted() {
        assert_redacted_as(
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789",
            SecretKind::BearerToken,
        );
    }

    // ---- R8.1: false positives ----

    #[test]
    fn sha256_hex_hash_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement:
                    "sha256: a3f5c8d2e1b6490f7a6c5d4e3b2a1908f7e6d5c4b3a29182736455463728190a"
                        .into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(
            findings.is_empty(),
            "pure-hex checksums must not be redacted: {:?}",
            findings
        );
    }

    #[test]
    fn disk_word_passes_through() {
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "the disk-usage metrics report is ready".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(
            findings.is_empty(),
            "'disk-' must not match 'sk-': {:?}",
            findings
        );
    }

    #[test]
    fn url_encoded_secret_is_documented_bypass() {
        // KNOWN LIMIT (R8.1): pattern-based detection does not decode URL
        // encoding — "admin@example.com" encoded as "admin%40example.com"
        // passes through. Document-level filtering is the primary defense.
        let ir = KnowledgeIr {
            facts: vec![crate::FactCandidate {
                snippet: None,
                statement: "contact admin%40example.com".into(),
                entities: vec![],
                confidence: 0.5,
                evidence: Default::default(),
            }],
            ..Default::default()
        };
        let (_, findings) = filter_secrets(&ir);
        assert!(findings.is_empty(), "documented bypass: {:?}", findings);
    }
}
