//! MCP tool implementations — extracted from main.rs (R7 modularization).
//! No behavior changes.

use crate::helpers::*;
use crate::session::*;
use crate::tools::entity_graph;
use crate::{
    json, ExtensionMap, Kernel, Metadata, Origin, PropertyMap, ReferentialPolicy, RememberRequest,
    SecurityDescriptor, Value, J, MEMORY_DIR,
};
use aikoql_kernel::kernel::{mmr_rerank, MMR_LAMBDA};
pub(crate) fn tool_agent_memory(kernel: &Kernel, args: &J) -> Result<J, String> {
    if args.get("revision").is_some()
        && args.get("key").is_none()
        && args.get("value").is_none()
        && args.get("expected_version").is_none()
    {
        let subject = subject_of(args);
        let agent_id = args
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or(subject.name.as_str());
        let rev = args
            .get("revision")
            .and_then(J::as_str)
            .filter(|v| !v.trim().is_empty() && v.len() <= 160)
            .ok_or_else(|| {
                "checkpoint revision must be a non-empty string of at most 160 bytes".to_string()
            })?;
        let (checkpoints, expired_dropped) =
            list_checkpoints(kernel, &subject, agent_id, Some(rev))?;
        return Ok(json!({
            "checkpoints": checkpoints,
            "count": checkpoints.len(),
            "expired_dropped": expired_dropped,
        }));
    }
    if args.get("revision").is_some() || args.get("expected_version").is_some() {
        return tool_checkpoint(kernel, args);
    }
    // MEM-AGENT: defaults to the caller; over TCP it is always the caller
    // (forced by the session — see fill_identity)
    let subject_name = subject_of(args).name;
    let agent_id = args
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or(subject_name.as_str());
    let key = args.get("key").and_then(|v| v.as_str());
    let value = args.get("value");
    let ttl = args.get("ttl").and_then(|v| v.as_i64()).unwrap_or(3600);

    // Write mode: store a memory.
    if let (Some(mem_key), Some(mem_val)) = (key, value) {
        let mut props = PropertyMap::new();
        props.insert("agent_id".into(), Value::Text(agent_id.to_string()));
        props.insert("key".into(), Value::Text(mem_key.to_string()));
        props.insert(
            "value".into(),
            json_to_value(mem_val).unwrap_or(Value::Null),
        );
        props.insert("ttl".into(), Value::Int(ttl));
        // MEM-TTL: the TTL runs from the latest write by the caller — stamped
        // here, so a background re-commit of the object cannot move it
        props.insert(
            "written_ms".into(),
            Value::Int(kernel.clock_now().min(i64::MAX as u64) as i64),
        );
        // MEM-TENANT: the memory belongs to the caller's tenant (the
        // session's, as `remember`): stored tenantless, a tenant-scoped
        // reader — the writer itself — could never read it back. The
        // kernel scopes the idempotency key by that tenant (T-52).
        let tenant = args
            .get("tenant")
            .and_then(|t| t.as_str())
            .map(String::from);
        // Writing a key again is an update (a new version of the same object),
        // not an idempotent replay that keeps the old value: find this
        // agent's memory under the key, if any, and write over it.
        let existing = kernel
            .scan_by_type(&subject_of(args), "aikoql:memory")
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|ko| {
                ko.properties.get("agent_id") == Some(&Value::Text(agent_id.to_string()))
                    && ko.properties.get("key") == Some(&Value::Text(mem_key.to_string()))
            });
        let (koid, expected_version, idempotency_key) = match &existing {
            Some(ko) => (Some(ko.koid), Some(ko.version), None),
            None => (
                None,
                Some(0),
                Some(format!("agent-mem-{}-{}", agent_id, mem_key)),
            ),
        };
        let r = kernel
            .remember(RememberRequest {
                context: subject_of(args).into(),
                koid,
                expected_version,
                idempotency_key,
                metadata: Metadata {
                    type_name: "aikoql:memory".into(),
                    tenant,
                    schema_version: 1,
                    tags: vec!["agent-memory".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: Some(SecurityDescriptor {
                    owner: agent_id.to_string(),
                    acl: vec![],
                    classification: None,
                }),
                extensions: ExtensionMap::new(),
                origin: Origin::Human,
                note: Some(format!("Agent memory: {}", mem_key)),
                referential_policy: ReferentialPolicy::Permissive,
            })
            .map_err(|e| e.to_string())?;
        return Ok(json!({"koid": r.koid.to_hex(), "stored": true}));
    }

    // Read mode: retrieve memories for this agent.
    let subject = subject_of(args);
    let all = kernel
        .scan_by_type(&subject, "aikoql:memory")
        .map_err(|e| e.to_string())?;
    // v0.3 K5: TTL is now enforced on the read path — a memory whose
    // creation + ttl has passed is dropped from the result, never returned
    // as if it were still live.
    let now = kernel.clock_now();
    let mut expired_dropped = 0usize;
    let memories: Vec<J> = all.iter()
        .filter(|ko| ko.properties.get("agent_id") == Some(&Value::Text(agent_id.to_string())))
        .filter(|ko| {
            let ttl_ms = ko
                .properties
                .get("ttl")
                .and_then(|v| match v {
                    Value::Int(i) => Some((*i).max(0) as u64),
                    _ => None,
                })
                .unwrap_or(3600)
                * 1000;
            // MEM-TTL: from the caller's latest write (`written_ms`), not the
            // object's latest commit — a background re-commit must not
            // restart it. A memory written before the stamp existed falls
            // back to its KOID's mint instant.
            let written = ko
                .properties
                .get("written_ms")
                .and_then(|v| match v {
                    Value::Int(i) => Some((*i).max(0) as u64),
                    _ => None,
                })
                .unwrap_or_else(|| ko.koid.created_ms());
            let alive = written + ttl_ms > now;
            if !alive {
                expired_dropped += 1;
            }
            alive
        })
        .map(|ko| json!({
            "koid": ko.koid.to_hex(),
            "key": ko.properties.get("key").and_then(|v| match v { Value::Text(s) => Some(s.as_str()), _ => None }),
            // MEM-SECRET: a stored credential is never handed back raw
            "value": ko.properties.get("value").map(value_to_json).map(|mut v| {
                crate::helpers::mask_credentials(&mut v);
                v
            }),
            "ttl": ko.properties.get("ttl").and_then(|v| match v { Value::Int(i) => Some(i), _ => None }),
        }))
        .collect();
    let (checkpoints, ckpt_expired) = list_checkpoints(kernel, &subject, agent_id, None)?;
    Ok(json!({
        "memories": memories,
        "count": memories.len(),
        "expired_dropped": expired_dropped + ckpt_expired,
        "checkpoints": checkpoints,
        "checkpoint_count": checkpoints.len()
    }))
}

const CHECKPOINT_TYPE: &str = "aikoql:memory_checkpoint";

fn list_checkpoints(
    kernel: &Kernel,
    subject: &aikoql_kernel::Subject,
    agent_id: &str,
    revision_filter: Option<&str>,
) -> Result<(Vec<J>, usize), String> {
    let now = kernel.clock_now();
    let tenant = subject.tenant.as_deref();
    let all = kernel
        .scan_by_type(subject, CHECKPOINT_TYPE)
        .map_err(|e| e.to_string())?;
    let mut expired_dropped = 0usize;
    let mut checkpoints: Vec<J> = all
        .into_iter()
        .filter(|ko| {
            ko.security.owner == agent_id
                && ko.metadata.tenant.as_deref() == tenant
                && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
                && revision_filter.is_none_or(|rev| text_prop(ko, "revision") == rev)
        })
        .filter(|ko| {
            let alive = matches!(
                ko.properties.get("expires_ms"),
                Some(Value::Int(ms)) if u64::try_from(*ms).is_ok_and(|ms| ms > now)
            );
            if !alive {
                expired_dropped += 1;
            }
            alive
        })
        .map(|ko| {
            json!({
                "koid": ko.koid.to_hex(),
                "key": text_prop(&ko, "key"),
                "revision": text_prop(&ko, "revision"),
                "version": ko.version,
                "owner": ko.security.owner,
                "ttl": ko.properties.get("ttl").and_then(|v| match v { Value::Int(i) => Some(*i), _ => None }),
                "expires_ms": ko.properties.get("expires_ms").and_then(|v| match v { Value::Int(i) => Some(*i), _ => None }),
            })
        })
        .collect();
    checkpoints.sort_by(|a, b| {
        b["expires_ms"]
            .as_i64()
            .cmp(&a["expires_ms"].as_i64())
            .then_with(|| a["key"].as_str().cmp(&b["key"].as_str()))
    });
    Ok((checkpoints, expired_dropped))
}

fn tool_checkpoint(kernel: &Kernel, args: &J) -> Result<J, String> {
    let identity = subject_of(args);
    let agent = identity.name.clone();
    let tenant = identity.tenant.as_deref();
    let bounded_string = |field: &str, max: usize| {
        args.get(field)
            .and_then(J::as_str)
            .filter(|value| !value.trim().is_empty() && value.len() <= max)
            .ok_or_else(|| {
                format!("checkpoint {field} must be a non-empty string of at most {max} bytes")
            })
    };
    let key = bounded_string("key", 128)?;
    let revision = bounded_string("revision", 160)?;
    let index_key = format!(
        "agent-checkpoint:{}:{agent}:{}:{key}:{revision}",
        agent.len(),
        key.len()
    );
    let resolved = kernel
        .resolve_idempotency_scoped(tenant, &index_key)
        .map_err(|e| e.to_string())?;
    let found = match resolved {
        Some((koid, _, _)) => match kernel.get(identity.clone(), &koid) {
            Ok(ko)
                if ko.metadata.type_name == CHECKPOINT_TYPE
                    && ko.security.owner == agent
                    && ko.metadata.tenant.as_deref() == tenant
                    && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
                    && text_prop(&ko, "key") == key
                    && text_prop(&ko, "revision") == revision =>
            {
                Some(ko)
            }
            Ok(_)
            | Err(
                aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. },
            ) => None,
            Err(error) => return Err(error.to_string()),
        },
        None => None,
    };
    let now = kernel.clock_now();
    let live = found.as_ref().filter(|ko| {
        matches!(ko.properties.get("expires_ms"), Some(Value::Int(ms)) if u64::try_from(*ms).is_ok_and(|ms| ms > now))
    });
    if args.get("value").is_none() {
        if args.get("expected_version").is_some() || args.get("ttl").is_some() {
            return Err("checkpoint reads accept key and revision only".into());
        }
        let checkpoint = live.map(|ko| {
            let value = aikoql_ingestion::redact_text(&text_prop(ko, "value"));
            let fence = Fence::new();
            json!({"version": ko.version, "value": fence.wrap(&value), "fence": fence.json()})
        });
        return Ok(json!({"checkpoint": checkpoint}));
    }

    let value = aikoql_ingestion::redact_credentials(bounded_string("value", 2048)?);
    let expected = args
        .get("expected_version")
        .and_then(J::as_u64)
        .ok_or("checkpoint writes require an unsigned expected_version")?;
    let ttl = match args.get("ttl") {
        Some(value) => value
            .as_u64()
            .filter(|seconds| (1..=86400).contains(seconds))
            .ok_or("checkpoint ttl must be between 1 and 86400 seconds")?,
        None => 3600,
    };
    if let Some(ko) = live {
        if text_prop(ko, "write_version") == expected.to_string()
            && text_prop(ko, "value") == value
            && ko.properties.get("ttl") == Some(&Value::Int(ttl as i64))
        {
            return Ok(json!({"stored": true, "version": ko.version}));
        }
    }
    if expected != live.map_or(0, |ko| ko.version) {
        return Err("checkpoint version conflict; read the checkpoint before retrying".into());
    }
    if resolved.is_some() && found.is_none() {
        return Err("checkpoint key is unavailable".into());
    }
    let expires_ms = now
        .checked_add(ttl * 1000)
        .and_then(|ms| i64::try_from(ms).ok())
        .ok_or("checkpoint expiry out of range")?;
    let properties = PropertyMap::from([
        ("key".into(), Value::Text(key.into())),
        ("revision".into(), Value::Text(revision.into())),
        ("value".into(), Value::Text(value.clone())),
        ("ttl".into(), Value::Int(ttl as i64)),
        ("expires_ms".into(), Value::Int(expires_ms)),
        ("write_version".into(), Value::Text(expected.to_string())),
    ]);
    let saved = kernel
        .remember(RememberRequest {
            context: identity.clone().into(),
            koid: found.as_ref().map(|ko| ko.koid),
            expected_version: Some(found.as_ref().map_or(0, |ko| ko.version)),
            idempotency_key: found.is_none().then_some(index_key),
            metadata: Metadata {
                type_name: CHECKPOINT_TYPE.into(),
                tenant: identity.tenant.clone(),
                schema_version: 1,
                tags: vec![],
            },
            properties,
            semantic: None,
            relationships: vec![],
            security: Some(SecurityDescriptor {
                owner: agent.clone(),
                acl: vec![],
                classification: None,
            }),
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::Permissive,
        })
        .map_err(|e| e.to_string())?;
    if found.is_none() {
        // The create retry key protects identity, not properties. Two callers
        // racing to create the same key can receive the same commit receipt.
        let original = kernel
            .get_at(identity, &saved.koid, saved.commit_ts)
            .map_err(|error| error.to_string())?;
        if original.metadata.type_name != CHECKPOINT_TYPE
            || original.security.owner != agent
            || text_prop(&original, "key") != key
            || text_prop(&original, "revision") != revision
            || text_prop(&original, "value") != value
            || original.properties.get("ttl") != Some(&Value::Int(ttl as i64))
        {
            return Err(
                "checkpoint version conflict; another writer created this checkpoint".into(),
            );
        }
    }
    Ok(json!({"stored": true, "version": saved.version}))
}

// ---- Memory Tools (MRFC-0070) ------------------------------------------

/// The directory the server itself serves memories from.
fn configured_memory_dir() -> String {
    MEMORY_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| "./memory".into())
}

/// Resolve the same mirror directory for a writer and for authorized erasure of its record.
pub(crate) fn memory_dir_for_owner(
    args: &J,
    tenant: Option<&str>,
    owner: &str,
) -> Result<String, String> {
    let confined = crate::confine::is_confined(args);
    let base = memory_base(args);
    let base = owner_root(std::path::Path::new(&base), tenant, owner);
    if confined {
        if let Some(requested) = args.get("memory_dir").and_then(J::as_str) {
            let path = crate::confine::within(&base, requested)?;
            // A network mirror has one directory so a later erase can locate it by identity.
            let absolute = std::path::absolute(&base).map_err(|error| error.to_string())?;
            crate::confine::within(&path, &absolute.to_string_lossy())?;
        }
    }
    Ok(base.to_string_lossy().into_owned())
}

fn memory_dir_for(args: &J) -> Result<String, String> {
    let subject = subject_of(args);
    memory_dir_for_owner(args, subject.tenant.as_deref(), &subject.name)
}

const DEFAULT_LOCAL_OWNER: &str = "mcp-agent";

fn tenant_root(root: &std::path::Path, tenant: Option<&str>) -> std::path::PathBuf {
    match tenant {
        Some(tenant) => root.join("tenants").join(tenant_segment(tenant)),
        None => root.to_path_buf(),
    }
}

fn owner_root(root: &std::path::Path, tenant: Option<&str>, owner: &str) -> std::path::PathBuf {
    let root = tenant_root(root, tenant);
    if tenant.is_none() && owner == DEFAULT_LOCAL_OWNER {
        root
    } else {
        root.join("owners").join(tenant_segment(owner))
    }
}

/// A tenant id as one safe directory name, `t-` then: lowercase letters, digits, `_` and `-` stay; every other byte (uppercase, `.`, `/`, a space, non-ASCII) becomes
/// `%XX`. Injective, never `.` or `..`, and the same on a case-insensitive file system.
fn tenant_segment(t: &str) -> String {
    // the `t-` prefix keeps a tenant named like a Windows device (con, nul, aux, com1 ...) from becoming a directory name that cannot exist there
    std::iter::once("t-".to_string())
        .chain(t.bytes().map(|b| match b {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        }))
        .collect()
}

pub(crate) fn resolve_memory_dir(args: &J) -> String {
    args.get("memory_dir")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            MEMORY_DIR
                .get()
                .cloned()
                .unwrap_or_else(|| "./memory".into())
        })
}

fn memory_frontmatter(raw: &str) -> Option<(&str, Option<&str>)> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (opening, remaining) = raw.split_once('\n')?;
    if opening.trim_end_matches('\r') != "---" {
        return None;
    }
    let mut offset = 0;
    for line in remaining.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((
                &remaining[..offset],
                Some(&remaining[offset + line.len()..]),
            ));
        }
        offset += line.len();
    }
    Some((remaining, None))
}

pub(crate) fn parse_memory_frontmatter(raw: &str) -> Option<(String, String, String, String)> {
    // Parse YAML frontmatter between --- delimiters.
    // Returns (name, description, type, trust).
    let (front, Some(_)) = memory_frontmatter(raw)? else {
        return None;
    };
    let mut name = String::new();
    let mut desc = String::new();
    let mut mtype = String::new();
    let mut trust = String::new();
    for line in front.lines() {
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("name:") {
            name = v.trim().trim_matches('"').to_string();
        } else if let Some(v) = trimmed.strip_prefix("description:") {
            desc = v.trim().trim_matches('"').to_string();
        } else if let Some(v) = trimmed.strip_prefix("type:") {
            // may appear under metadata: block
            mtype = v.trim().trim_matches('"').to_string();
        } else if let Some(v) = trimmed.strip_prefix("trust:") {
            // AG-33: may appear under metadata: block
            trust = v.trim().trim_matches('"').to_string();
        }
    }
    if name.is_empty() {
        None
    } else {
        Some((name, desc, mtype, trust))
    }
}

fn is_managed_path(path: &std::path::Path) -> bool {
    let root = configured_memory_dir();
    let root = std::path::Path::new(&root);
    path == root
        || root.canonicalize().is_ok_and(|base| {
            path.ancestors().any(|entry| {
                entry
                    .canonicalize()
                    .is_ok_and(|entry| entry.starts_with(&base))
            })
        })
}

fn readable_mirror(
    k: &Kernel,
    args: &J,
    id: &str,
    name: &str,
) -> Result<Option<crate::KnowledgeObject>, String> {
    let Ok(koid) = crate::KOID::from_hex(id) else {
        return Ok(None);
    };
    let subject = subject_of(args);
    let ko = match k.get(subject.clone(), &koid) {
        Ok(ko) => ko,
        Err(aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. }) => {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    Ok((ko.metadata.type_name == MEMORY_TYPE
        && ko.metadata.tenant == subject.tenant
        && ko.security.owner == subject.name
        && text_prop(&ko, "name") == name
        && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
        && ko.valid_at(k.clock_now())
        && in_this_session(&ko, args))
    .then_some(ko))
}

/// Search an external Markdown collection. Generated mirrors are projections of canonical records.
fn search_memory_files(k: &Kernel, args: &J) -> Result<J, String> {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or("missing: query")?;
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as usize;
    let dir = memory_dir_for(args)?;

    let mut results: Vec<J> = Vec::new();
    let fence = Fence::new();
    let entries = std::fs::read_dir(&dir)
        .or_else(|error| {
            // A trusted local caller can still search a stand-alone collection of Markdown notes.
            if error.kind() == std::io::ErrorKind::NotFound
                && subject_of(args).tenant.is_none()
                && resolve_memory_dir(args) != configured_memory_dir()
            {
                std::fs::read_dir(resolve_memory_dir(args))
            } else {
                Err(error)
            }
        })
        .map_err(|error| format!("cannot read memory dir '{dir}': {error}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") || is_managed_path(&path) {
            continue;
        }
        let fname = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if fname == "MEMORY" {
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let (name, desc, trust, body) = if let Some(id) = mirror_id(&raw) {
            let Some(ko) = readable_mirror(k, args, id, fname)? else {
                continue;
            };
            (
                text_prop(&ko, "name"),
                text_prop(&ko, "description"),
                ko.trust_class().to_string(),
                text_prop(&ko, "content"),
            )
        } else {
            let (name, desc, _, trust) = parse_memory_frontmatter(&raw).unwrap_or_else(|| {
                (
                    fname.to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                )
            });
            (name, desc, trust, memory_body(&raw))
        };
        let trust = if trust.is_empty() {
            "undeclared"
        } else {
            &trust
        };
        // AG-33: a file without a declared trust class is untrusted data
        let wrap = |s: String| {
            if trust_is_untrusted(trust) {
                fence.wrap(&s)
            } else {
                s
            }
        };

        // Tokenized scoring: split both query and candidate on
        // whitespace/hyphens/underscores, score by token intersection.
        // "dogfooding e2e test" matches "e2e-dogfooding-session" because
        // tokens {dogfooding, e2e, test} ∩ {e2e, dogfooding, session} = {dogfooding, e2e}.
        fn tokenize(s: &str) -> Vec<String> {
            s.to_lowercase()
                .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        }
        let query_tokens: Vec<String> = tokenize(query);
        let token_score = |text: &str, weight: f64| -> f64 {
            let text_tokens = tokenize(text);
            if text_tokens.is_empty() || query_tokens.is_empty() {
                return 0.0;
            }
            let hits = query_tokens
                .iter()
                .filter(|qt| text_tokens.contains(qt))
                .count();
            (hits as f64) / (query_tokens.len() as f64) * weight
        };
        let name_score = token_score(&name, 3.0);
        let desc_score = token_score(&desc, 2.0);
        let body_score = token_score(&body, 0.5);
        let score = name_score + desc_score + body_score;

        if score > 0.0 {
            // Extract snippet: first line in body that matches a query token
            let snippet = body
                .lines()
                .find(|l| query_tokens.iter().any(|qt| l.to_lowercase().contains(qt)))
                .unwrap_or_else(|| body.lines().next().unwrap_or(""));
            let snippet = aikoql_ingestion::redact_text(snippet);
            let snippet = if let Some((end, _)) = snippet.char_indices().nth(200) {
                format!("{}…", &snippet[..end])
            } else {
                snippet
            };

            results.push(json!({
                "name": wrap(name.clone()),
                "description": wrap(desc.clone()),
                "file": wrap(path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string()),
                "snippet": wrap(snippet.clone()),
                "score": score,
                "trust": trust,
            }));
        }
    }

    results.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(max_results);

    let mut out = json!({"results": results, "count": results.len(), "query": query});
    out["fence"] = fence.json();
    Ok(out)
}

/// AG-10: the KO type a memory is stored as.
pub(crate) const MEMORY_TYPE: &str = "Memory";
const MANAGED_PROJECTION: &str = crate::KnowledgeObject::EXT_MANAGED_MEMORY_PROJECTION;

fn memory_ko(k: &Kernel, args: &J, name: &str) -> Result<Option<crate::KnowledgeObject>, String> {
    let subject = subject_of(args);
    Ok(k.named_memories(&subject, name, Some(&subject.name))
        .map_err(|error| error.to_string())?
        .into_iter()
        .next())
}

fn someone_elses(k: &Kernel, args: &J, name: &str) -> Result<bool, String> {
    let subject = subject_of(args);
    Ok(k.named_memories(&subject, name, None)
        .map_err(|error| error.to_string())?
        .iter()
        .any(|ko| ko.security.owner != subject.name))
}

/// AG-11: a session-scoped memory is seen only from its own session
/// (run_id); every other object passes.
pub(crate) fn in_this_session(ko: &crate::KnowledgeObject, args: &J) -> bool {
    if ko.metadata.type_name != MEMORY_TYPE {
        return true;
    }
    let scoped = match ko.properties.get("scope") {
        Some(Value::Text(scope)) if matches!(scope.as_str(), "private" | "shared" | "session") => {
            scope == "session"
        }
        _ => matches!(ko.extensions.get("scope"), Some(Value::Text(scope)) if scope == "session"),
    };
    if !scoped {
        return true;
    }
    let run = text_prop(ko, "session");
    !run.is_empty() && args.get("run_id").and_then(J::as_str) == Some(run.as_str())
}

fn check_memory_write(
    ko: Option<&crate::KnowledgeObject>,
    args: &J,
    name: &str,
) -> Result<(), String> {
    if ko.is_some_and(|ko| !in_this_session(ko, args)) {
        return Err(format!("memory '{name}' not found among your memories"));
    }
    Ok(())
}

/// AG-11: the memory scope, validated.
pub(crate) fn workstream_arg(args: &J) -> Result<Option<&str>, String> {
    args.get("workstream")
        .map(|value| {
            value
                .as_str()
                .filter(|name| !name.trim().is_empty() && name.len() <= 128)
                .ok_or_else(|| "workstream must be a non-empty string of at most 128 bytes".into())
        })
        .transpose()
}

fn scope_arg(args: &J) -> Result<Option<&str>, String> {
    match args.get("scope").and_then(|v| v.as_str()) {
        None => Ok(None),
        Some(s @ ("private" | "shared" | "session")) => Ok(Some(s)),
        Some(other) => Err(format!(
            "scope must be private, shared or session, got {other:?}"
        )),
    }
}

fn text_prop(ko: &crate::KnowledgeObject, key: &str) -> String {
    match ko.properties.get(key) {
        Some(Value::Text(t)) => t.clone(),
        _ => String::new(),
    }
}

/// A memory file's body: everything after the closing frontmatter `---`.
fn memory_body(raw: &str) -> String {
    memory_frontmatter(raw)
        .and_then(|(_, body)| body)
        .unwrap_or(raw)
        .trim()
        .to_string()
}

// A writer serializes the whole owner directory because its notes share MEMORY.md.
static MEMORY_WRITES: [std::sync::Mutex<()>; 64] = [const { std::sync::Mutex::new(()) }; 64];
static MEMORY_MAINTENANCE: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn memory_writer_slot(tenant: Option<&str>, owner: &str) -> usize {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    (tenant, owner).hash(&mut hasher);
    hasher.finish() as usize % MEMORY_WRITES.len()
}

enum MemoryWriteGuard {
    Managed {
        _maintenance: std::sync::RwLockReadGuard<'static, ()>,
        _owner: std::sync::MutexGuard<'static, ()>,
    },
    External {
        _maintenance: std::sync::RwLockWriteGuard<'static, ()>,
    },
}

fn configured_projection(args: &J) -> bool {
    let base = memory_base(args);
    let configured = configured_memory_dir();
    let resolve = |path: &str| {
        std::path::Path::new(path)
            .canonicalize()
            .or_else(|_| std::path::absolute(path))
    };
    base == configured
        || resolve(&base).is_ok_and(|base| resolve(&configured).is_ok_and(|p| p == base))
}

fn lock_memory_writer(args: &J) -> Result<MemoryWriteGuard, String> {
    // External roots can alias another owner's output; the global barrier also covers that case.
    if !configured_projection(args) {
        return Ok(MemoryWriteGuard::External {
            _maintenance: lock_memory_maintenance()?,
        });
    }
    let subject = subject_of(args);
    lock_projection_owner(subject.tenant.as_deref(), &subject.name)
}

fn lock_projection_owner(tenant: Option<&str>, name: &str) -> Result<MemoryWriteGuard, String> {
    let maintenance = MEMORY_MAINTENANCE
        .read()
        .map_err(|error| error.to_string())?;
    let owner = MEMORY_WRITES[memory_writer_slot(tenant, name)]
        .lock()
        .map_err(|error| error.to_string())?;
    Ok(MemoryWriteGuard::Managed {
        _maintenance: maintenance,
        _owner: owner,
    })
}

/// Startup reconciliation and authorized erasure may touch more than one owner.
pub(crate) fn lock_memory_maintenance() -> Result<std::sync::RwLockWriteGuard<'static, ()>, String>
{
    MEMORY_MAINTENANCE
        .write()
        .map_err(|error| error.to_string())
}

/// Upsert the memory into the knowledge base: a new KO, a new version when
/// something changed, nothing when it did not. A new memory is private
/// unless a scope is given; an existing one keeps its scope. AG-33: the
/// trust class is the declared source, else the existing class, else
/// undeclared (untrusted). Returns {koid, version, scope, trust}.
fn mirror(
    k: &Kernel,
    args: &J,
    name: &str,
    description: &str,
    content: &str,
    mtype: &str,
    existing: Option<&crate::KnowledgeObject>,
    trust: Option<&str>,
) -> Result<J, String> {
    let trust = trust
        .map(str::to_string)
        .filter(|t| !t.is_empty())
        .or_else(|| existing.map(|ko| ko.trust_class().to_string()))
        .unwrap_or_else(|| "undeclared".into());
    let scope = scope_arg(args)?
        .map(String::from)
        .or_else(|| {
            existing
                .map(|ko| text_prop(ko, "scope"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "private".into());
    let session = if scope == "session" {
        args.get("run_id")
            .and_then(|r| r.as_str())
            .ok_or("scope session needs a session: call session_init with a run_id first")?
            .to_string()
    } else {
        String::new()
    };
    // Keep the projection obligation in the same commit as the canonical note.
    // User-selected external directories are outside automatic startup repair.
    let managed_projection = configured_projection(args)
        || existing
            .is_some_and(|ko| ko.extensions.get(MANAGED_PROJECTION) == Some(&Value::Bool(true)));
    let mut props = json!({"name": name, "description": description, "content": content,
        "memory_type": mtype, "scope": scope, "session": session});
    let workstream = workstream_arg(args)?
        .map(str::to_owned)
        .or_else(|| existing.map(|ko| text_prop(ko, "workstream")))
        .filter(|name| !name.is_empty());
    if let Some(name) = workstream {
        props["workstream"] = json!(name);
    }
    // the entities this memory mentions, when a model is loaded: ids, not names, so no text path (search, embedding,
    // reranking) reads them. A memory with none from the current model is stored again to get them.
    let extractor = crate::tools::query::entity_extractor();
    let model = extractor
        .as_ref()
        .map(|e| entity_graph::model_key(&e.model_id()));
    let mut req = args.clone();
    if let Some(ko) = existing {
        let same = [
            "description",
            "content",
            "memory_type",
            "scope",
            "session",
            "workstream",
        ]
        .iter()
        .all(|key| text_prop(ko, key) == props[*key].as_str().unwrap_or(""))
            && ko.trust_class() == trust
            && ko.extensions.get(MANAGED_PROJECTION) == Some(&Value::Bool(managed_projection))
            && model.is_none_or(|m| {
                ko.properties.get(entity_graph::ENTITIES_MODEL) == Some(&Value::Int(m))
            });
        if same {
            let current = k
                .get(subject_of(args), &ko.koid)
                .map_err(|e| e.to_string())?;
            if current.version != ko.version {
                return Err(aikoql_kernel::KError::VersionConflict {
                    koid: ko.koid,
                    expected: ko.version,
                    found: current.version,
                }
                .to_string());
            }
            return Ok(json!({
                "koid": ko.koid.to_hex(), "version": ko.version, "scope": scope,
                "trust": trust,
            }));
        }
        req["koid"] = json!(ko.koid.to_hex());
        req["expected_version"] = json!(ko.version);
    }
    req["type_name"] = json!(MEMORY_TYPE);
    if let (Some(ex), Some(model)) = (&extractor, model) {
        let text = format!("{description}\n{content}");
        match ex.extract(&text) {
            Ok(found) => {
                let mut ids: Vec<i64> = found
                    .iter()
                    .filter_map(|e| entity_graph::entity_key(e))
                    .collect();
                ids.dedup();
                props[entity_graph::ENTITIES] = json!(ids);
                props[entity_graph::ENTITIES_MODEL] = json!(model);
            }
            // a memory is stored without entities rather than not at all; the next store tries again
            Err(e) => tracing::warn!(error = %e, "entities could not be extracted"),
        }
    }
    req["properties"] = props;
    req["trust"] = json!(trust);
    // AG-61: embed at write time — an agent searches what it just stored,
    // and the semantic engine attaches embeddings later (ms001). Without a
    // model, or while it stays busy, the asynchronous path still runs.
    // shortcut: the embedding carries no model name (indexed under the ""
    // model, which memory_search matches); thread the provider's model id
    // through the kernel if a caller ever scopes memory search by model
    let text = if content.starts_with(description) {
        content.to_string()
    } else {
        format!("{description}\n{content}")
    };
    if let (Some(v), _) = crate::tools::query::embed_query(k, &text) {
        req["semantic"] = json!({ "embedding": v });
    }
    req["embed"] = json!(true);
    req["visibility"] = json!(if scope == "shared" {
        "shared"
    } else {
        "private"
    });
    let r = crate::tools::knowledge::remember_projection(k, &req, managed_projection)?;
    Ok(json!({"koid": r["koid"], "version": r["version"], "scope": scope, "trust": trust}))
}

fn sync_memory_directory(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::fs::File::open(dir)?.sync_all();
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn write_memory_projection(path: &std::path::Path, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().expect("memory projection has a directory");
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(value.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.into_temp_path().persist(path)?;
    sync_memory_directory(dir)
}

fn read_projection(path: &std::path::Path) -> std::io::Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => std::fs::read_to_string(path).map(Some),
        Ok(_) => Err(std::io::Error::other("expected a regular memory file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn memory_index_has_link(line: &str, filename: &str) -> bool {
    line.strip_prefix("- [")
        .and_then(|line| line.split_once("]("))
        .and_then(|(_, rest)| rest.strip_prefix(filename))
        .is_some_and(|rest| rest.starts_with(')'))
}

fn generated_index_prefix(name: &str) -> String {
    format!("- [{}]({name}.md) — ", name_to_title(name))
}

fn legacy_description_fingerprint(description: &str) -> Option<(usize, [u8; 32])> {
    description.contains('\n').then(|| {
        (
            description.len(),
            aikoql_kernel::kom::sha256(description.as_bytes()),
        )
    })
}

fn legacy_index_description_len(
    text: &str,
    fingerprint: Option<(usize, [u8; 32])>,
) -> Option<usize> {
    let (len, hash) = fingerprint?;
    let description = text.get(..len)?;
    let ending = text.get(len..)?;
    ((ending.starts_with('\n') || ending.starts_with("\r\n"))
        && aikoql_kernel::kom::sha256(description.as_bytes()) == hash)
        .then_some(len)
}

fn legacy_mirror_description(raw: &str, name: &str) -> Option<(usize, [u8; 32])> {
    let (front, _) = memory_frontmatter(raw)?;
    let description = front
        .strip_prefix(&format!("name: {name}\ndescription: \""))?
        .rsplit_once("\"\nmetadata:\n  type: ")?
        .0;
    legacy_description_fingerprint(description)
}

fn ensure_memory_index(
    dir: &std::path::Path,
    name: &str,
    description: &str,
    previous_description: Option<(usize, [u8; 32])>,
) -> Result<(), String> {
    let path = dir.join("MEMORY.md");
    let filename = format!("{name}.md");
    let previous = read_projection(&path)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let legacy_description = legacy_description_fingerprint(description);
    let description = description.lines().collect::<Vec<_>>().join(" ");
    let prefix = generated_index_prefix(name);
    let mut offset = 0;
    for line in previous.split_inclusive('\n') {
        if let Some(first_line) = line.strip_prefix(&prefix) {
            let start = offset + prefix.len();
            let text = &previous[start..];
            let length = legacy_index_description_len(text, previous_description)
                .or_else(|| legacy_index_description_len(text, legacy_description))
                .unwrap_or_else(|| {
                    first_line
                        .strip_suffix("\r\n")
                        .or_else(|| first_line.strip_suffix('\n'))
                        .unwrap_or(first_line)
                        .len()
                });
            if text[..length] != description {
                let mut updated = previous.clone();
                updated.replace_range(start..start + length, &description);
                write_memory_projection(&path, &updated).map_err(|error| error.to_string())?;
            }
            return Ok(());
        }
        offset += line.len();
    }
    if previous
        .lines()
        .any(|line| memory_index_has_link(line, &filename))
    {
        return Ok(());
    }
    let separator = if previous.is_empty() || previous.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let new = format!("{previous}{separator}{prefix}{description}\n");
    write_memory_projection(&path, &new).map_err(|error| error.to_string())
}

/// Write the memory's file view and its MEMORY.md index line.
fn write_memory_file(
    dir: &str,
    name: &str,
    description: &str,
    mtype: &str,
    content: &str,
    trust: &str,
    koid: &str,
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create memory dir '{}': {}", dir, e))?;
    let filename = format!("{}.md", name);
    let filepath = std::path::PathBuf::from(dir).join(&filename);
    let previous_description = read_projection(&filepath)
        .ok()
        .flatten()
        .filter(|raw| mirror_id(raw) == Some(koid))
        .and_then(|raw| legacy_mirror_description(&raw, name));
    let frontmatter =
        format!(
        "---\nname: {}\ndescription: \"{}\"\nmetadata:\n  type: {}\n  trust: {}\n  mirror_koid: {}\n  modified: {}\n---\n\n{}\n",
        name, description, mtype, trust, koid, system_time_iso8601(), content
    );
    let directory = std::path::Path::new(dir);
    if previous_description.is_some() {
        ensure_memory_index(directory, name, description, previous_description)?;
    }
    write_memory_projection(&filepath, &frontmatter)
        .map_err(|e| format!("cannot write memory '{}': {e}", filepath.display()))?;
    if previous_description.is_none() {
        ensure_memory_index(directory, name, description, None)?;
    }
    Ok(filepath)
}

fn slug(args: &J) -> Result<&str, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("missing: name")?;
    if !valid_slug(name) {
        return Err(
            "name must be a kebab-case slug (no whitespace, slashes, or backslashes)".into(),
        );
    }
    Ok(name)
}

pub(crate) fn valid_slug(name: &str) -> bool {
    !name.is_empty()
        && !name.eq_ignore_ascii_case("MEMORY")
        && !name.contains(char::is_whitespace)
        && !name.contains(['\\', '/', ':', '\0'])
}

/// Search canonical memory, or a local caller's explicitly external Markdown collection.
pub(crate) fn tool_memory_search(k: &Kernel, args: &J) -> Result<J, String> {
    if args.get("memory_dir").is_some() {
        if crate::confine::is_confined(args) {
            memory_dir_for(args)?;
        } else if !is_managed_path(std::path::Path::new(&resolve_memory_dir(args)))
            && !is_managed_path(std::path::Path::new(&memory_dir_for(args)?))
        {
            return search_memory_files(k, args);
        }
    }
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or("missing: query")?;
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(10) as usize;
    // a memory is searched right after it is stored: wait briefly for the index
    crate::tools::query::wait_fresh(
        k,
        args.get("wait_for_freshness_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(1000),
    );
    let mmr_lambda = match args.get("mmr_lambda") {
        None => None,
        Some(v) => match v.as_f64() {
            Some(l) if (0.0..=1.0).contains(&l) => Some(l),
            _ => {
                return Err(
                    "mmr_lambda must be a number from 0 (pure novelty) to 1 (score order)".into(),
                )
            }
        },
    };
    let (vector, _) = crate::tools::query::embed_recall_query(k, args, query);
    let semantic = vector.is_some();
    let q = crate::SimilarityQuery {
        context: subject_of(args).into(),
        filter: None,
        text: Some(query.to_string()),
        vector,
        embedding_model: None,
        k: if semantic && crate::tools::query::reranker().is_some() {
            (max_results * 3).max(crate::tools::query::RERANK_POOL * 2)
        } else {
            max_results * 3
        },
        fusion: crate::Fusion::TextOnly,
    };
    // MEM-RYW: semantic-led, a memory not yet embedded ranked by its text
    let hits = if semantic {
        crate::tools::query::vector_led(k, q)
    } else {
        k.find_similar(q)
    }
    .map_err(|e| e.to_string())?;
    // AG-33: agents may filter by trust class; untrusted content is fenced
    let trust_want = args.get("trust").and_then(|v| v.as_str());
    let fence = Fence::new();
    // AG-22: diversify the oversampled candidates before the cut — filter
    // first (a dropped hit must not eat a diversity slot), then MMR.
    let hits: Vec<_> = hits
        .into_iter()
        .filter(|h| {
            h.score > 0.0
                && h.ko.metadata.type_name == MEMORY_TYPE
                && in_this_session(&h.ko, args)
                && trust_want.is_none_or(|w| h.ko.trust_class() == w)
        })
        .collect();
    // a cross-encoder re-scores the fused candidates before diversification; with an entity model the memories the
    // best hits share entities with join its pool
    let mut graph_info = J::Null;
    let mut walked = false;
    let hits = match (semantic, crate::tools::query::reranker()) {
        // no first-stage hits: nothing to walk from, so no scan to build the graph from either
        (true, _) if hits.is_empty() => hits,
        (true, reranker) => {
            let t0 = std::time::Instant::now();
            let leg = entity_leg(k, args, query, trust_want);
            let build_ms = t0.elapsed().as_millis() as u64;
            if let Some(l) = &leg {
                graph_info = json!({
                    "model": crate::tools::query::entity_extractor().map(|e| e.model_id()),
                    "memories": l.total, "memories_with_entities": l.with_entities, "build_ms": build_ms
                });
            }
            match (reranker, leg) {
                (Some(r), leg) => {
                    crate::tools::query::rerank_hits_graph(&*r, query, hits, leg.as_ref())
                }
                // no reranker: the walk still places its best find fourth (a strong embedder needs no cross-encoder)
                (None, Some(l)) => {
                    let before: Vec<_> = hits.iter().map(|h| h.ko.koid).collect();
                    let after = crate::tools::query::promote_walk_find(hits, &l);
                    // MMR is skipped only when the walk changed the answer; a walk that found nothing leaves the ordinary path alone
                    walked = after.iter().map(|h| h.ko.koid).ne(before.iter().copied());
                    after
                }
                (None, None) => hits,
            }
        }
        _ => hits,
    };
    // After a rerank the list is already ordered by relevance to the question, and MMR's novelty penalty only costs
    // recall: on HotpotQA it cut both-gold-in-the-top-10 from 87.2% to 77.6%, because the two supporting passages of a
    // bridge question share words. Diversify only a list the cross-encoder has not seen.
    // A call can name its own `mmr_lambda` (0 = pure novelty ... 1 = score order): it applies MMR on whatever path ran, which is
    // how its effect is measured on each; without one the rule above stands.
    let hits = if let Some(lambda) = mmr_lambda {
        mmr_rerank(hits, max_results, lambda)
    } else if semantic && (crate::tools::query::reranker().is_some() || walked) {
        hits.into_iter().take(max_results).collect()
    } else {
        mmr_rerank(hits, max_results, MMR_LAMBDA)
    };
    let results: Vec<J> = hits
        .iter()
        .map(|h| {
            let name = text_prop(&h.ko, "name");
            let content = text_prop(&h.ko, "content");
            let trust = h.ko.trust_class();
            let wrap = |s: String| {
                if trust_is_untrusted(trust) {
                    fence.wrap(&s)
                } else {
                    s
                }
            };
            json!({
                "name": wrap(name.clone()),
                "description": wrap(text_prop(&h.ko, "description")),
                "file": wrap(format!("{name}.md")),
                // MEM-SECRET: never hand a stored secret back raw
                "snippet": wrap(aikoql_ingestion::redact_text(&content).chars().take(200).collect()),
                "score": h.score,
                "koid": h.ko.koid.to_hex(),
                "scope": text_prop(&h.ko, "scope"),
                "owner": h.ko.security.owner,
                "trust": trust,
            })
        })
        .collect();
    let mut out = json!({"results": results, "count": results.len(), "query": query});
    out["semantic"] = json!(semantic);
    out["reranked_by"] = match (semantic, crate::tools::query::reranker()) {
        (true, Some(r)) => json!(r.model_id()),
        _ => J::Null,
    };
    out["entity_graph"] = graph_info;
    out["text_weight"] = json!(crate::tools::query::text_weight());
    out["fence"] = fence.json();
    Ok(out)
}

/// The entity graph over the memories the caller may read, for this question; `None` without an entity model.
fn entity_leg(
    k: &Kernel,
    args: &J,
    query: &str,
    trust_want: Option<&str>,
) -> Option<entity_graph::EntityLeg> {
    let ex = crate::tools::query::entity_extractor()?;
    // The full authorized scan remains the security boundary. EntityLeg can
    // reuse identical masked topology across requests, without caching readable content.
    // current truth, as the first stage answers: a superseded or expired memory (its valid time ended) neither returns
    // nor carries the walk, and neither does one the caller may not read (the scan is access-checked)
    let now = k.clock_now();
    let kos: Vec<_> = k
        .scan_by_type(&subject_of(args), MEMORY_TYPE)
        .ok()?
        .into_iter()
        .filter(|ko| {
            ko.valid_at(now)
                && in_this_session(ko, args)
                && trust_want.is_none_or(|w| ko.trust_class() == w)
        })
        .collect();
    let question = ex
        .extract(query)
        .ok()?
        .iter()
        .filter_map(|e| entity_graph::entity_key(e))
        .collect();
    Some(entity_graph::EntityLeg::new(
        kos,
        entity_graph::model_key(&ex.model_id()),
        question,
    ))
}

pub(crate) fn tool_memory_store(k: &Kernel, args: &J) -> Result<J, String> {
    let name = slug(args)?;
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .ok_or("missing: description")?;
    let content = args
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or("missing: content")?;
    let mtype = args
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("project");
    let dir = memory_dir_for(args)?;
    let _guard = lock_memory_writer(args)?;
    let existing = memory_ko(k, args, name)?;
    check_memory_write(existing.as_ref(), args, name)?;
    check_memory_mirror(args, &dir, name, existing.as_ref())?;
    if let (Some(ko), Some(workstream)) = (&existing, workstream_arg(args)?) {
        let current = text_prop(ko, "workstream");
        if !current.is_empty() && current != workstream {
            return Err(
                "memory belongs to another workstream; use memory_update to move it".into(),
            );
        }
    }
    // the knowledge base first: a file never claims a memory it does not hold
    let ko = mirror(
        k,
        args,
        name,
        description,
        content,
        mtype,
        existing.as_ref(),
        args.get("trust").and_then(|v| v.as_str()),
    )?;
    let trust = ko["trust"].as_str().unwrap_or("undeclared");
    let koid = ko["koid"].as_str().ok_or("missing committed memory id")?;
    let filepath = write_memory_file(&dir, name, description, mtype, content, trust, koid)?;
    Ok(json!({
        "stored": true,
        "name": name,
        "file": format!("{name}.md"),
        "path": filepath.to_string_lossy(),
        "koid": ko["koid"],
        "version": ko["version"],
        "scope": ko["scope"],
    }))
}

/// memory_update: only the given fields change; the current values come
/// from the knowledge base (else the file, for a not-yet-imported one).
pub(crate) fn tool_memory_update(k: &Kernel, args: &J) -> Result<J, String> {
    let name = slug(args)?;
    let dir = memory_dir_for(args)?;
    let _guard = lock_memory_writer(args)?;
    let existing = memory_ko(k, args, name)?;
    check_memory_write(existing.as_ref(), args, name)?;
    check_memory_mirror(args, &dir, name, existing.as_ref())?;
    update_from_snapshot(k, args, name, &dir, existing.as_ref())
}

fn update_from_snapshot(
    k: &Kernel,
    args: &J,
    name: &str,
    dir: &str,
    existing: Option<&crate::KnowledgeObject>,
) -> Result<J, String> {
    let filepath = std::path::Path::new(dir).join(format!("{name}.md"));
    let (cur_desc, cur_content, cur_type, cur_trust) = match existing {
        Some(ko) => (
            text_prop(ko, "description"),
            text_prop(ko, "content"),
            text_prop(ko, "memory_type"),
            args.get("trust").and_then(|v| v.as_str()).map(String::from),
        ),
        // the file fallback is for a local user's own hand-edited files; for a network caller a file of that name is some agent's mirror, and `someone_elses`
        // only sees the memories the caller can read, so adopting it would copy another agent's private text into the caller's own memory
        None if filepath.exists()
            && can_use_file_fallback(args)
            && !someone_elses(k, args, name)? =>
        {
            let raw = std::fs::read_to_string(&filepath)
                .map_err(|e| format!("cannot read '{}': {}", filepath.display(), e))?;
            let (_, desc, mtype, trust) = parse_memory_frontmatter(&raw).unwrap_or_default();
            (
                desc,
                memory_body(&raw),
                mtype,
                if trust.is_empty() { None } else { Some(trust) },
            )
        }
        None => return Err(format!("memory '{}' not found among your memories", name)),
    };
    let pick = |key: &str, cur: String| {
        args.get(key)
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or(cur)
    };
    let (desc, content) = (pick("description", cur_desc), pick("content", cur_content));
    let mtype = pick(
        "type",
        if cur_type.is_empty() {
            "project".into()
        } else {
            cur_type
        },
    );
    let ko = mirror(
        k,
        args,
        name,
        &desc,
        &content,
        &mtype,
        existing,
        cur_trust.as_deref(),
    )?;
    let trust = ko["trust"].as_str().unwrap_or("undeclared");
    let koid = ko["koid"].as_str().ok_or("missing committed memory id")?;
    write_memory_file(dir, name, &desc, &mtype, &content, trust, koid)?;
    Ok(json!({
        "updated": true,
        "name": name,
        "file": format!("{name}.md"),
        "path": filepath.to_string_lossy(),
        "koid": ko["koid"],
        "version": ko["version"],
        "scope": ko["scope"],
    }))
}

pub(crate) fn tool_memory_delete(k: &Kernel, args: &J) -> Result<J, String> {
    let name = slug(args)?;
    let dir = memory_dir_for(args)?;
    let _guard = lock_memory_writer(args)?;
    let filename = format!("{}.md", name);
    let filepath = std::path::PathBuf::from(&dir).join(&filename);
    let ko = memory_ko(k, args, name)?;
    check_memory_write(ko.as_ref(), args, name)?;
    if ko.is_none() && !can_use_file_fallback(args) {
        // a network caller deletes only a memory it owns: a file of that name may be another agent's mirror, and removing it is not this caller's to do
        return Err(format!("memory '{name}' not found among your memories"));
    }
    if ko.is_none() && !filepath.exists() {
        return Err(format!(
            "memory '{}' not found at {}",
            name,
            filepath.display()
        ));
    }
    check_memory_mirror(args, &dir, name, ko.as_ref())?;
    let mut description = String::new();
    if let Some(ko) = &ko {
        description = text_prop(ko, "description");
        let mut req = args.clone();
        req["koid"] = json!(ko.koid.to_hex());
        req["mode"] = json!("tombstone");
        crate::tools::tool_forget(k, &req)?;
    }
    let from_file = remove_memory_file(&dir, name)?;
    if description.is_empty() {
        description = from_file;
    }
    Ok(json!({"deleted": true, "name": name, "file": filename, "description": description}))
}

/// Remove a memory's file and its MEMORY.md line; returns the file's description ("" when there was none).
/// Also run when a memory's record is legally erased (AK-7): the next start's import would otherwise bring it back.
pub(crate) fn remove_memory_file(dir: &str, name: &str) -> Result<String, String> {
    let dir = std::path::Path::new(dir);
    let filepath = dir.join(format!("{name}.md"));
    let mut description = String::new();
    if filepath.exists() {
        let raw = std::fs::read_to_string(&filepath)
            .map_err(|e| format!("cannot read '{}': {}", filepath.display(), e))?;
        description = parse_memory_frontmatter(&raw)
            .map(|(_, d, _, _)| d)
            .unwrap_or_default();
        let fingerprint = mirror_id(&raw).and_then(|_| legacy_mirror_description(&raw, name));
        remove_memory_index(dir, name, fingerprint)?;
        std::fs::remove_file(&filepath)
            .map_err(|e| format!("cannot delete '{}': {}", filepath.display(), e))?;
        sync_memory_directory(dir).map_err(|error| error.to_string())?;
    } else {
        remove_memory_index(dir, name, None)?;
    }
    Ok(description)
}

fn remove_memory_index(
    dir: &std::path::Path,
    name: &str,
    legacy_description: Option<(usize, [u8; 32])>,
) -> Result<(), String> {
    let path = dir.join("MEMORY.md");
    let Some(existing) = read_projection(&path).map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let filename = format!("{name}.md");
    let prefix = generated_index_prefix(name);
    let mut cleaned = String::with_capacity(existing.len());
    let mut remaining = existing.as_str();
    while let Some(line) = remaining.split_inclusive('\n').next() {
        if let Some(description) = remaining.strip_prefix(&prefix) {
            if let Some(len) = legacy_index_description_len(description, legacy_description) {
                remaining = description[len..]
                    .split_once('\n')
                    .expect("verified line ending")
                    .1;
                continue;
            }
        }
        if !memory_index_has_link(line, &filename) {
            cleaned.push_str(line);
        }
        remaining = &remaining[line.len()..];
    }
    if cleaned != existing {
        write_memory_projection(&path, &cleaned).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn flat_default(args: &J) -> bool {
    let subject = subject_of(args);
    subject.tenant.is_none() && subject.name == DEFAULT_LOCAL_OWNER
}

fn can_use_file_fallback(args: &J) -> bool {
    !crate::confine::is_confined(args)
        && (!flat_default(args) || resolve_memory_dir(args) != configured_memory_dir())
}

fn mirror_id(raw: &str) -> Option<&str> {
    let (frontmatter, _) = memory_frontmatter(raw)?;
    frontmatter
        .lines()
        .find_map(|line| line.trim().strip_prefix("mirror_koid:").map(str::trim))
}

fn matches_legacy_file(ko: &crate::KnowledgeObject, raw: &str) -> bool {
    mirror_id(raw).is_none_or(|id| id == ko.koid.to_hex())
        && parse_memory_frontmatter(raw).is_some_and(|(name, desc, kind, trust)| {
            name == text_prop(ko, "name")
                && desc == text_prop(ko, "description")
                && (if kind.is_empty() { "project" } else { &kind }) == text_prop(ko, "memory_type")
                && (if trust.is_empty() {
                    "undeclared"
                } else {
                    &trust
                }) == ko.trust_class()
                && memory_body(raw) == text_prop(ko, "content").trim()
        })
}

fn legacy_owner<'a>(
    raw: &str,
    candidates: impl Iterator<Item = &'a crate::KnowledgeObject>,
) -> Option<&'a crate::KnowledgeObject> {
    let id = mirror_id(raw);
    let mut matches = candidates.filter(|ko| match id {
        Some(id) => ko.koid.to_hex() == id,
        None => matches_legacy_file(ko, raw),
    });
    let owner = matches.next()?;
    matches.next().is_none().then_some(owner)
}

fn memory_base(args: &J) -> String {
    if crate::confine::is_confined(args) {
        configured_memory_dir()
    } else {
        resolve_memory_dir(args)
    }
}

/// Locate an attributable older flat copy before the authorized record is erased.
pub(crate) fn legacy_mirror_for_erase(
    k: &Kernel,
    args: &J,
    koid: &crate::KOID,
    target: &aikoql_kernel::kernel::MemoryMirrorIdentity,
    active_dir: &str,
) -> Result<Option<String>, String> {
    let dir = tenant_root(
        std::path::Path::new(&memory_base(args)),
        target.tenant.as_deref(),
    );
    let name = &target.name;
    if dir == std::path::Path::new(active_dir) {
        return Ok(None);
    }
    let file = dir.join(format!("{name}.md"));
    let raw = match std::fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot read legacy mirror '{}': {error}",
                file.display()
            ))
        }
    };
    if let Some(id) = mirror_id(&raw) {
        return Ok((id == koid.to_hex()).then(|| dir.to_string_lossy().into_owned()));
    }
    let operator = crate::Subject::scoped(
        "memory-migration".into(),
        vec!["admin".into()],
        target.tenant.clone(),
    )
    .internal();
    let objects = k
        .scan_by_type(&operator, MEMORY_TYPE)
        .map_err(|error| error.to_string())?;
    let candidates = objects
        .iter()
        .filter(|item| item.metadata.tenant == target.tenant && text_prop(item, "name") == *name);
    let owner = legacy_owner(&raw, candidates)
        .ok_or_else(|| format!("legacy mirror '{}' has no verified owner", file.display()))?;
    Ok((owner.koid == *koid).then(|| dir.to_string_lossy().into_owned()))
}

fn check_memory_mirror(
    args: &J,
    dir: &str,
    name: &str,
    existing: Option<&crate::KnowledgeObject>,
) -> Result<(), String> {
    let path = std::path::Path::new(dir).join(format!("{name}.md"));
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            verify_mirror_identity(&raw, name, existing.map(|ko| ko.koid))?;
            if flat_default(args)
                && mirror_id(&raw).is_none()
                && !existing.is_some_and(|ko| matches_legacy_file(ko, &raw))
                && !can_use_file_fallback(args)
            {
                return Err(format!(
                    "legacy memory file '{}' needs an owner before it can be replaced",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot read '{}': {error}", path.display())),
    }
}

fn verify_mirror_identity(raw: &str, name: &str, koid: Option<crate::KOID>) -> Result<(), String> {
    if !parse_memory_frontmatter(raw).is_some_and(|(stored_name, ..)| stored_name == name)
        || mirror_id(raw).is_some_and(|id| koid.is_none_or(|koid| koid.to_hex() != id))
    {
        return Err(format!(
            "Markdown mirror identity does not match memory '{name}'"
        ));
    }
    Ok(())
}

pub(crate) fn remove_record_mirror(
    dir: &str,
    name: &str,
    koid: crate::KOID,
) -> Result<String, String> {
    let path = std::path::Path::new(dir).join(format!("{name}.md"));
    match std::fs::read_to_string(&path) {
        Ok(raw) => verify_mirror_identity(&raw, name, Some(koid))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot read '{}': {error}", path.display())),
    }
    remove_memory_file(dir, name)
}

fn legacy_markdown(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "md")
                && path.file_name().is_some_and(|name| name != "MEMORY.md")
        })
        .collect()
}

fn migrate_memory_projection(
    source: &std::path::Path,
    destination: &std::path::Path,
    ko: &crate::KnowledgeObject,
    name: &str,
) -> Result<(), String> {
    let source_dir = source.parent().expect("legacy file has a parent");
    let relative = destination
        .strip_prefix(source_dir)
        .map_err(|error| error.to_string())?;
    std::fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let real_source = source_dir
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let real_destination = destination
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if relative.as_os_str().is_empty() || real_destination != real_source.join(relative) {
        return Err(
            "owner directory is not the expected descendant of the legacy directory".into(),
        );
    }
    let filename = format!("{name}.md");
    let file = destination.join(&filename);
    let expected_id = ko.koid.to_hex();
    let description = text_prop(ko, "description");
    let current = read_projection(&file).map_err(|error| error.to_string())?;
    if current
        .as_deref()
        .is_some_and(|raw| mirror_id(raw) != Some(&expected_id))
    {
        return Err("owner file has an absent or conflicting record identity".into());
    }
    if current
        .as_deref()
        .is_none_or(|raw| !matches_legacy_file(ko, raw))
    {
        write_memory_file(
            &destination.to_string_lossy(),
            name,
            &description,
            &text_prop(ko, "memory_type"),
            &text_prop(ko, "content"),
            ko.trust_class(),
            &expected_id,
        )?;
    } else {
        ensure_memory_index(destination, name, &description, None)?;
    }
    let verified = read_projection(&file)
        .map_err(|error| error.to_string())?
        .is_some_and(|raw| mirror_id(&raw) == Some(&expected_id) && matches_legacy_file(ko, &raw));
    let indexed = read_projection(&destination.join("MEMORY.md"))
        .map_err(|error| error.to_string())?
        .is_some_and(|index| {
            index
                .lines()
                .any(|line| memory_index_has_link(line, &filename))
        });
    if !verified || !indexed {
        return Err("owner file or index entry could not be verified".into());
    }
    for published in [&file, &destination.join("MEMORY.md")] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(published)
            .and_then(|file| file.sync_all())
            .map_err(|error| error.to_string())?;
    }
    // A previous attempt can have created these directories before it was interrupted.
    for dir in real_destination.ancestors() {
        sync_memory_directory(dir).map_err(|error| error.to_string())?;
        if dir == real_source {
            break;
        }
    }
    remove_memory_index(
        source_dir,
        name,
        legacy_description_fingerprint(&description),
    )?;
    std::fs::remove_file(source).map_err(|error| error.to_string())?;
    sync_memory_directory(source_dir).map_err(|error| error.to_string())
}

fn check_projection_directory(
    root: &std::path::Path,
    directory: &std::path::Path,
) -> Result<(), String> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|error| error.to_string())?;
    let resolved_root = root.canonicalize().map_err(|error| error.to_string())?;
    if directory
        .canonicalize()
        .map_err(|error| error.to_string())?
        != resolved_root.join(relative)
    {
        return Err("owner directory is not the expected projection path".into());
    }
    Ok(())
}

fn reconcile_managed_projection(
    root: &std::path::Path,
    ko: &crate::KnowledgeObject,
) -> Result<bool, String> {
    let name = text_prop(ko, "name");
    let directory = owner_root(root, ko.metadata.tenant.as_deref(), &ko.security.owner);
    let absolute = std::path::absolute(&directory).map_err(|error| error.to_string())?;
    crate::confine::within(root, &absolute.to_string_lossy())?;
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    check_projection_directory(root, &directory)?;
    let file = directory.join(format!("{name}.md"));
    let current = read_projection(&file).map_err(|error| error.to_string())?;
    let id = ko.koid.to_hex();
    if current
        .as_deref()
        .is_some_and(|raw| mirror_id(raw) != Some(&id))
    {
        return Err("an unrelated or handwritten file occupies the owner projection path".into());
    }
    let desc = text_prop(ko, "description");
    if current
        .as_deref()
        .is_some_and(|raw| matches_legacy_file(ko, raw))
    {
        ensure_memory_index(&directory, &name, &desc, None)?;
        return Ok(false);
    }
    write_memory_file(
        &directory.to_string_lossy(),
        &name,
        &desc,
        &text_prop(ko, "memory_type"),
        &text_prop(ko, "content"),
        ko.trust_class(),
        &id,
    )?;
    Ok(true)
}

fn clean_deleted_projection(
    root: &std::path::Path,
    directory: &std::path::Path,
    name: &str,
    expected_id: crate::KOID,
    legacy_description: Option<(usize, [u8; 32])>,
    owner_directory: bool,
) -> Result<(), String> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => check_projection_directory(root, directory)?,
        Ok(_) => return Err("expected a regular memory projection directory".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::read_dir(root).map_err(|error| error.to_string())?;
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    }
    let filename = format!("{name}.md");
    let file = directory.join(&filename);
    match read_projection(&file).map_err(|error| error.to_string())? {
        Some(raw) => {
            let id = mirror_id(&raw)
                .filter(|id| id.len() == 2 * aikoql_kernel::kom::KOID_LEN)
                .and_then(|id| crate::KOID::from_hex(id).ok());
            if id != Some(expected_id) {
                if id.is_none() && owner_directory {
                    return Err("unmarked owner file requires reconciliation".into());
                }
                return Ok(());
            }
            // Keep the file as ownership evidence until the legacy index entry is cleaned.
            let description = legacy_mirror_description(&raw, name).or(legacy_description);
            remove_memory_index(directory, name, description)?;
            std::fs::remove_file(&file).map_err(|error| error.to_string())?;
        }
        None if owner_directory => remove_memory_index(directory, name, legacy_description)?,
        _ => return Ok(()),
    }
    sync_memory_directory(directory).map_err(|error| error.to_string())
}

pub(crate) fn reconcile_projection_cleanup_page(
    k: &Kernel,
    root: &std::path::Path,
    cursor: &mut Option<crate::KOID>,
) -> Result<(), String> {
    let jobs = k
        .memory_projection_cleanup_page(*cursor, PROJECTION_PAGE_SIZE)
        .map_err(|error| error.to_string())?;
    if jobs.is_empty() {
        *cursor = None;
        return Ok(());
    }
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    *cursor = jobs.last().map(|job| job.koid);
    for job in jobs {
        let cleanup = || {
            let name = k
                .memory_projection_cleanup_name(&job)
                .map_err(|error| error.to_string())?;
            if !valid_slug(&name) {
                return Err("invalid managed memory name".into());
            }
            let owner = owner_root(&root, job.tenant(), job.owner());
            let legacy = tenant_root(&root, job.tenant());
            {
                let _guard = lock_projection_owner(job.tenant(), job.owner())?;
                if !crate::node::state().write_ready() {
                    return Ok(());
                }
                clean_deleted_projection(
                    &root,
                    &owner,
                    &name,
                    job.koid,
                    job.legacy_description(),
                    true,
                )?;
            }
            if legacy != owner {
                // Untenanted legacy files share the default owner's index.
                let _guard = lock_memory_maintenance()?;
                if !crate::node::state().write_ready() {
                    return Ok(());
                }
                clean_deleted_projection(
                    &root,
                    &legacy,
                    &name,
                    job.koid,
                    job.legacy_description(),
                    false,
                )?;
            }
            if crate::node::state().write_ready() {
                k.acknowledge_memory_projection_cleanup(&job)
                    .map_err(|error| error.to_string())?;
            }
            Ok::<(), String>(())
        };
        if let Err(error) = cleanup() {
            tracing::warn!(koid = %job.koid, %error, "managed memory cleanup will retry");
        }
    }
    Ok(())
}

const PROJECTION_PAGE_SIZE: usize = 64;

fn is_managed_projection(ko: &crate::KnowledgeObject) -> bool {
    ko.metadata.type_name == MEMORY_TYPE
        && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
        && ko.extensions.get(MANAGED_PROJECTION) == Some(&Value::Bool(true))
        && valid_slug(&text_prop(ko, "name"))
}

fn projection_operator() -> crate::Subject {
    crate::Subject::with_roles("memory-migration", &["admin"]).internal()
}

pub(crate) fn reconcile_projection_page(
    k: &Kernel,
    root: &std::path::Path,
    cursor: &mut Option<Vec<u8>>,
) -> Result<usize, String> {
    let page = k
        .type_koids_page(MEMORY_TYPE, cursor.as_deref(), PROJECTION_PAGE_SIZE)
        .map_err(|error| error.to_string())?;
    let operator = projection_operator();
    let mut repaired = 0;
    for id in page.koids {
        let ko = match k.get(operator.clone(), &id) {
            Ok(ko) if is_managed_projection(&ko) => ko,
            Ok(_)
            | Err(
                aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. },
            ) => continue,
            Err(error) => {
                tracing::warn!(koid = %id, %error, "managed memory projection could not read candidate");
                continue;
            }
        };
        let _guard = lock_projection_owner(ko.metadata.tenant.as_deref(), &ko.security.owner)?;
        let current = match k.get(operator.clone(), &ko.koid) {
            Ok(current) => current,
            Err(
                aikoql_kernel::KError::NotFound(_) | aikoql_kernel::KError::AccessDenied { .. },
            ) => {
                continue;
            }
            Err(error) => {
                tracing::warn!(koid = %ko.koid, %error, "managed memory projection could not read current record");
                continue;
            }
        };
        if !is_managed_projection(&current)
            || current.security.owner != ko.security.owner
            || current.metadata.tenant != ko.metadata.tenant
            || !crate::node::state().write_ready()
        {
            continue;
        }
        match reconcile_managed_projection(root, &current) {
            Ok(changed) => repaired += usize::from(changed),
            Err(error) => {
                tracing::warn!(koid = %ko.koid, %error, "managed memory projection did not reconcile")
            }
        }
    }
    *cursor = page.last;
    Ok(repaired)
}

pub(crate) fn run_projection_worker(
    k: &Kernel,
    root: &std::path::Path,
    mut cursor: Option<Vec<u8>>,
) {
    use std::time::Duration;
    let mut cleanup_cursor = None;
    while crate::node::state().write_ready() {
        std::thread::sleep(if cursor.is_some() || cleanup_cursor.is_some() {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(5)
        });
        if !crate::node::state().write_ready() {
            break;
        }
        if let Err(error) = reconcile_projection_cleanup_page(k, root, &mut cleanup_cursor) {
            tracing::warn!(%error, "managed memory cleanup page could not reconcile");
        }
        if let Err(error) = reconcile_projection_page(k, root, &mut cursor) {
            tracing::warn!(%error, "managed memory projection page could not reconcile");
            std::thread::sleep(Duration::from_secs(5));
        }
    }
}

fn pending_local_import_paths(
    k: &Kernel,
    root: &std::path::Path,
) -> Result<std::collections::HashSet<std::path::PathBuf>, String> {
    let mut blocked = std::collections::HashSet::new();
    let mut after = None;
    loop {
        let jobs = k
            .memory_projection_cleanup_page(after, PROJECTION_PAGE_SIZE)
            .map_err(|error| error.to_string())?;
        let Some(last) = jobs.last() else {
            return Ok(blocked);
        };
        after = Some(last.koid);
        for job in jobs {
            // Only the standalone default owner's flat notes can be auto-imported.
            if job.tenant().is_some() || job.owner() != DEFAULT_LOCAL_OWNER {
                continue;
            }
            let name = k
                .memory_projection_cleanup_name(&job)
                .map_err(|error| error.to_string())?;
            if !valid_slug(&name) {
                return Err("invalid managed memory name".into());
            }
            let path = root.join(format!("{name}.md"));
            match path.canonicalize() {
                Ok(path) => {
                    blocked.insert(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            blocked.insert(path);
        }
    }
}

/// Reconcile older flat mirrors at startup. Owner-scoped files are projections of database records.
pub(crate) fn import_memory_dir(
    k: &Kernel,
    dir: &str,
    allow_local_import: bool,
) -> Result<usize, String> {
    let _guard = lock_memory_maintenance()?;
    let root = std::path::Path::new(dir);
    let mut files = legacy_markdown(root);
    if let Ok(tenants) = std::fs::read_dir(root.join("tenants")) {
        for entry in tenants
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        {
            files.extend(legacy_markdown(&entry.path()));
        }
    }
    let operator = projection_operator();
    files.retain(|file| {
        let managed = read_projection(file)
            .ok()
            .flatten()
            .as_deref()
            .and_then(mirror_id)
            .and_then(|id| crate::KOID::from_hex(id).ok())
            .and_then(|id| k.get(operator.clone(), &id).ok())
            .filter(is_managed_projection)
            .is_some_and(|ko| {
                *file
                    == owner_root(root, ko.metadata.tenant.as_deref(), &ko.security.owner)
                        .join(format!("{}.md", text_prop(&ko, "name")))
            });
        !managed
    });
    if files.is_empty() {
        return Ok(0);
    }
    let blocked = pending_local_import_paths(k, root)?;
    let mut by_path = std::collections::BTreeMap::<_, Vec<_>>::new();
    for ko in k
        .scan_by_type_temporal(&operator, MEMORY_TYPE)
        .map_err(|e| e.to_string())?
    {
        let name = text_prop(&ko, "name");
        if valid_slug(&name) {
            let flat = tenant_root(root, ko.metadata.tenant.as_deref()).join(format!("{name}.md"));
            by_path.entry(flat).or_default().push(ko);
        }
    }
    let args = json!({});
    let mut changed = 0;
    for path in files {
        if !blocked.is_empty()
            && path.parent() == Some(root)
            && (blocked.contains(&path)
                || blocked.contains(&path.canonicalize().map_err(|error| error.to_string())?))
        {
            continue;
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
        let Some((name, desc, kind, trust)) = parse_memory_frontmatter(&raw) else {
            continue;
        };
        if !valid_slug(&name) || !path.file_stem().is_some_and(|stem| stem == name.as_str()) {
            continue;
        }
        let stored = by_path.get(&path).map(Vec::as_slice).unwrap_or_default();
        let kind = if kind.is_empty() { "project" } else { &kind };
        if let Some(ko) = legacy_owner(&raw, stored.iter())
            .filter(|ko| ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted)
        {
            let destination = owner_root(root, ko.metadata.tenant.as_deref(), &ko.security.owner);
            if path.parent() != Some(destination.as_path()) && matches_legacy_file(ko, &raw) {
                match migrate_memory_projection(&path, &destination, ko, &name) {
                    Ok(()) => changed += 1,
                    Err(error) => tracing::warn!(source = %path.display(), %error,
                        "legacy memory migration did not complete"),
                }
                continue;
            }
        }
        // A generated mirror follows the committed record even after an interrupted file write.
        if let Some(id) = mirror_id(&raw) {
            if let [ko] = stored {
                if id == ko.koid.to_hex()
                    && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
                    && path.parent() == Some(root)
                    && ko.security.owner == DEFAULT_LOCAL_OWNER
                    && !matches_legacy_file(ko, &raw)
                {
                    write_memory_file(
                        dir,
                        &name,
                        &text_prop(ko, "description"),
                        &text_prop(ko, "memory_type"),
                        &text_prop(ko, "content"),
                        ko.trust_class(),
                        id,
                    )?;
                    changed += 1;
                }
            }
            continue;
        }
        let matches_default = matches!(stored, [ko]
            if ko.security.owner == DEFAULT_LOCAL_OWNER
                && ko.lifecycle.state != aikoql_kernel::LifecycleState::Deleted
                && matches_legacy_file(ko, &raw)
        );
        let belongs_to_default = stored.is_empty() || matches_default;
        if path.parent() == Some(root) && !belongs_to_default {
            let isolated = root.join("legacy-unassigned");
            std::fs::create_dir_all(&isolated).map_err(|error| error.to_string())?;
            let saved = isolated.join(format!("{name}.md"));
            if saved.exists() {
                return Err(format!(
                    "cannot archive another legacy file at '{}'",
                    saved.display()
                ));
            }
            std::fs::rename(&path, &saved).map_err(|error| error.to_string())?;
            remove_memory_file(dir, &name)?;
            continue;
        }
        // A standalone default owner may import a hand-written note with no database record.
        if allow_local_import && path.parent() == Some(root) && stored.is_empty() {
            mirror(
                k,
                &args,
                &name,
                &desc,
                &memory_body(&raw),
                kind,
                None,
                if trust.is_empty() {
                    None
                } else {
                    Some(trust.as_str())
                },
            )?;
            changed += 1;
        }
    }
    Ok(changed)
}

pub(crate) fn name_to_title(name: &str) -> String {
    name.split('-')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().to_string() + c.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn system_time_iso8601() -> String {
    // ponytail: avoid chrono dep — format manually from UNIX epoch. Good enough for memory timestamps.
    use std::time::SystemTime;
    let dur = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        // justified: clock before epoch is impossible in practice → epoch
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let days_since_epoch = (total_secs / 86400) as i64;
    let time_of_day = total_secs % 86400;
    let h = time_of_day / 3600;
    let mi = (time_of_day % 3600) / 60;
    let s = time_of_day % 60;

    // civil_from_days algorithm (Hinnant) — all i64 arithmetic
    let z = days_since_epoch + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64; // day of era, non-negative
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::{ManualClock, MemoryEngine, KOID};
    use std::sync::Arc;

    #[test]
    fn missing_projection_root_keeps_cleanup_pending() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        let owner = crate::Subject::new("alice");
        let mut req = RememberRequest::create(
            owner.clone(),
            Metadata {
                type_name: "Memory".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
        );
        req.properties
            .insert("name".into(), Value::Text("handoff".into()));
        let id = k.remember_named_memory(req, true).unwrap().koid;
        k.forget(owner, &id, aikoql_kernel::ForgetMode::Tombstone, None, None)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(
            reconcile_projection_cleanup_page(&k, &dir.path().join("missing"), &mut None).is_err()
        );
        let pending = k.memory_projection_cleanup_page(None, 1).unwrap();
        assert_eq!(pending[0].koid, id);
    }

    #[test]
    fn memory_index_refreshes_the_generated_description() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        let previous = "Intro\r\n- [Other](other.md) — keep\r\n- [Handoff](handoff.md) — old\ncontinuation\r\n";
        std::fs::write(&path, previous).unwrap();
        ensure_memory_index(dir.path(), "handoff", "old\ncontinuation", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            previous.replace("old\ncontinuation", "old continuation")
        );
        std::fs::write(&path, previous).unwrap();
        write_memory_file(
            dir.path().to_str().unwrap(),
            "handoff",
            "old\ncontinuation",
            "project",
            "content",
            "user",
            "same-id",
        )
        .unwrap();
        std::fs::write(&path, previous).unwrap();
        write_memory_file(
            dir.path().to_str().unwrap(),
            "handoff",
            "new\nsummary",
            "project",
            "content",
            "user",
            "same-id",
        )
        .unwrap();
        for _ in 0..2 {
            ensure_memory_index(dir.path(), "handoff", "new\nsummary", None).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                previous.replace("old\ncontinuation", "new summary")
            );
        }
        remove_memory_index(dir.path(), "handoff", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "Intro\r\n- [Other](other.md) — keep\r\n"
        );
    }

    #[test]
    fn memory_writes_serialize_the_owner_without_locking_other_stripes() {
        let first = memory_writer_slot(Some("tenant"), "alice");
        let other = (0..64)
            .map(|i| memory_writer_slot(Some("tenant"), &format!("owner-{i}")))
            .find(|slot| *slot != first)
            .unwrap();
        let same = memory_writer_slot(Some("tenant"), "alice");
        let stripes: [std::sync::Mutex<()>; MEMORY_WRITES.len()] =
            [const { std::sync::Mutex::new(()) }; MEMORY_WRITES.len()];
        let _held = stripes[first].lock().unwrap();
        assert!(stripes[same].try_lock().is_err());
        assert!(stripes[other].try_lock().is_ok());
    }

    #[test]
    fn stale_partial_update_cannot_replay_older_content() {
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xBEEF).unwrap();
        let dir = std::env::temp_dir().join(format!("stale-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.to_str().unwrap();
        let name = "deployment";
        let initial = json!({
            "subject": "admin", "name": name, "description": "deployment",
            "content": "original runbook", "workstream": "kernel", "memory_dir": path
        });
        let first = tool_memory_store(&k, &initial).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let stale_result = std::thread::scope(|scope| {
            let stale = scope.spawn(|| {
                let snapshot = memory_ko(&k, &initial, name);
                barrier.wait();
                barrier.wait();
                let snapshot = snapshot.unwrap().unwrap();
                let mut move_request = initial.clone();
                move_request.as_object_mut().unwrap().remove("content");
                move_request["workstream"] = json!("studio");
                update_from_snapshot(&k, &move_request, name, path, Some(&snapshot))
            });
            barrier.wait();
            let winner = tool_memory_update(
                &k,
                &json!({
                    "subject": "admin", "name": name, "memory_dir": path, "content": "revised runbook"
                }),
            );
            barrier.wait();
            assert_eq!(winner.unwrap()["version"], 2);
            stale.join().unwrap()
        });
        let error = stale_result.unwrap_err();
        assert!(error.starts_with("VERSION_CONFLICT:"), "{error}");
        let head = memory_ko(&k, &initial, name).unwrap().unwrap();
        assert_eq!(head.version, 2);
        assert_eq!(text_prop(&head, "content"), "revised runbook");
        assert_eq!(text_prop(&head, "workstream"), "kernel");
        assert!(std::fs::read_to_string(first["path"].as_str().unwrap())
            .unwrap()
            .contains("revised runbook"));
        let original = crate::tools::knowledge::tool_get(
            &k,
            &json!({"subject": "admin", "koid": first["koid"], "version": 1}),
        )
        .unwrap();
        assert_eq!(original["commit_ts"], commit_ts_millis(head.commit_ts));
        assert!(original["properties"]["content"]
            .as_str()
            .unwrap()
            .contains("original runbook"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// MEM-TTL (C1 CHAT-MEM-005): an agent memory's TTL runs from when it
    /// was stored. A later commit of the same object (a background writer
    /// re-commits fresh objects) must not restart it — measured: the first
    /// memory of a run outlived its 2 s TTL by its v2 commit 2.4 s later.
    #[test]
    fn a_recommit_does_not_restart_an_agent_memorys_ttl() {
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xBEEF).unwrap();
        let who = json!({"subject": "a1", "agent_id": "a1"});
        let mut w = who.clone();
        w["key"] = json!("env");
        w["value"] = json!("AWS");
        w["ttl"] = json!(2);
        let koid = tool_agent_memory(&k, &w).unwrap()["koid"]
            .as_str()
            .unwrap()
            .to_string();
        let koid = KOID::from_hex(&koid).unwrap();

        clock.tick(1_500);
        let ko = k.get(subject_of(&who), &koid).unwrap();
        let mut again = RememberRequest::update(subject_of(&who), koid, ko.metadata.clone());
        again.properties = ko.properties.clone();
        k.remember(again).unwrap();

        clock.tick(1_000); // 2.5 s after the write, 1 s after the re-commit
        let read = tool_agent_memory(&k, &who).unwrap();
        assert_eq!(read["count"], 0, "expired 2 s after it was stored: {read}");
        assert_eq!(read["expired_dropped"], 1, "{read}");
    }

    #[test]
    fn checkpoint_expires_at_its_deadline_and_duplicate_write_does_not_refresh_it() {
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xBEEF).unwrap();
        let write = json!({
            "subject": "alice", "tenant": "acme", "key": "task", "revision": "head1",
            "expected_version": 0, "value": "source state", "ttl": 1
        });
        let read =
            json!({"subject": "alice", "tenant": "acme", "key": "task", "revision": "head1"});
        assert_eq!(tool_agent_memory(&k, &write).unwrap()["version"], 1);
        let mut other = read.clone();
        other["subject"] = json!("bob");
        other["agent_id"] = json!("alice");
        assert!(tool_agent_memory(&k, &other).unwrap()["checkpoint"].is_null());
        let mut other_tenant = read.clone();
        other_tenant["tenant"] = json!("other");
        assert!(tool_agent_memory(&k, &other_tenant).unwrap()["checkpoint"].is_null());
        clock.tick(999);
        assert!(tool_agent_memory(&k, &read).unwrap()["checkpoint"].is_object());
        assert_eq!(tool_agent_memory(&k, &write).unwrap()["version"], 1);
        clock.tick(1);
        assert!(tool_agent_memory(&k, &read).unwrap()["checkpoint"].is_null());
        assert_eq!(tool_agent_memory(&k, &write).unwrap()["version"], 2);
        assert_eq!(tool_agent_memory(&k, &write).unwrap()["version"], 2);
    }

    #[test]
    fn agent_memory_lists_live_checkpoint_metadata_with_revision_and_isolation() {
        let clock = Arc::new(ManualClock::new(10_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xBEEF).unwrap();
        let w1 = json!({
            "subject": "alice", "tenant": "acme", "key": "handoff-a", "revision": "rev-1",
            "expected_version": 0, "value": "secret-payload-a", "ttl": 60
        });
        let w2 = json!({
            "subject": "alice", "tenant": "acme", "key": "handoff-b", "revision": "rev-2",
            "expected_version": 0, "value": "secret-payload-b", "ttl": 10
        });
        assert_eq!(tool_agent_memory(&k, &w1).unwrap()["version"], 1);
        assert_eq!(tool_agent_memory(&k, &w2).unwrap()["version"], 1);

        // Plain read lists both live checkpoints without exposing raw values
        let all = tool_agent_memory(&k, &json!({"subject": "alice", "tenant": "acme"})).unwrap();
        assert_eq!(all["checkpoint_count"], 2);
        assert_eq!(all["count"], 0);
        let list = all["checkpoints"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|c| c.get("value").is_none()));
        assert_eq!(list[0]["key"], "handoff-a");
        assert_eq!(list[1]["key"], "handoff-b");

        // Revision-filtered read returns only matching checkpoint
        let rev1 = tool_agent_memory(
            &k,
            &json!({"subject": "alice", "tenant": "acme", "revision": "rev-1"}),
        )
        .unwrap();
        assert_eq!(rev1["count"], 1);
        assert_eq!(rev1["checkpoints"][0]["key"], "handoff-a");

        // Other agent and other tenant see nothing
        let other_agent =
            tool_agent_memory(&k, &json!({"subject": "bob", "tenant": "acme"})).unwrap();
        assert_eq!(other_agent["checkpoint_count"], 0);
        let other_tenant =
            tool_agent_memory(&k, &json!({"subject": "alice", "tenant": "other"})).unwrap();
        assert_eq!(other_tenant["checkpoint_count"], 0);

        // Expired checkpoint is dropped and counted
        clock.tick(10_000);
        let after = tool_agent_memory(&k, &json!({"subject": "alice", "tenant": "acme"})).unwrap();
        assert_eq!(after["checkpoint_count"], 1);
        assert_eq!(after["expired_dropped"], 1);
        assert_eq!(after["checkpoints"][0]["key"], "handoff-a");
    }

    #[test]
    fn concurrent_checkpoint_creates_cannot_both_claim_different_values() {
        use aikoql_kernel::Clock;
        use std::{cell::Cell, sync::Barrier};
        thread_local! { static WAIT_ONCE: Cell<bool> = const { Cell::new(false) }; }
        struct CreateClock(Barrier);
        impl Clock for CreateClock {
            fn millis(&self) -> u64 {
                if WAIT_ONCE.with(|wait| wait.replace(false)) {
                    self.0.wait();
                }
                10_000
            }
        }
        let k = Arc::new(
            Kernel::open(
                Arc::new(MemoryEngine::new()),
                Arc::new(CreateClock(Barrier::new(2))),
                0xBEEF,
            )
            .unwrap(),
        );
        let writers = ["first", "second"].map(|value| {
            let k = k.clone();
            std::thread::spawn(move || {
                WAIT_ONCE.with(|wait| wait.set(true));
                tool_agent_memory(
                    &k,
                    &json!({
                        "subject": "alice", "key": "task", "revision": "head1",
                        "expected_version": 0, "value": value,
                    }),
                )
            })
        });
        let outcomes = writers.map(|writer| writer.join().unwrap());
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
            1,
            "{outcomes:?}"
        );
        assert!(outcomes
            .iter()
            .flatten()
            .any(|outcome| outcome["version"] == 1));
    }

    use crate::tools::query::TEST_STATICS as EXTRACTOR;

    fn store(k: &Kernel, dir: &std::path::Path, content: &str) -> J {
        tool_memory_store(
            k,
            &json!({"subject": "alice", "name": "ed", "description": "a note", "content": content,
                    "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap()
    }

    /// AK-7 step 4: erasing a memory's record removes its file and its MEMORY.md line, so the next start's import
    /// cannot bring it back.
    #[test]
    fn erasing_a_memory_removes_its_file_so_an_import_cannot_bring_it_back() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("ak7-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = tool_memory_store(
            &k,
            &json!({"subject": "alice", "name": "secret-note", "description": "CANARY-desc", "content": "CANARY-body",
                    "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        let file = std::path::PathBuf::from(r["path"].as_str().unwrap());
        assert!(file.exists());
        crate::tools::tool_forget(
            &k,
            &json!({"subject": "alice", "koid": r["koid"], "mode": "erase", "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        assert!(!file.exists(), "the erased memory's file stayed");
        let index = std::fs::read_to_string(file.with_file_name("MEMORY.md")).unwrap_or_default();
        assert!(
            !index.contains("CANARY"),
            "MEMORY.md still names the erased memory: {index}"
        );
        assert_eq!(
            import_memory_dir(&k, dir.to_str().unwrap(), true).unwrap(),
            0,
            "the import brought it back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_admin_erasing_a_tenants_memory_removes_the_file_in_that_tenants_directory() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("ak7-memory-tenant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = tool_memory_store(
            &k,
            &json!({"subject": "alice", "tenant": "t1", "name": "tenant-note", "description": "d", "content": "CANARY-tenant",
                    "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        let file = std::path::PathBuf::from(r["path"].as_str().unwrap());
        assert!(
            file.exists() && file.starts_with(dir.join("tenants")),
            "{r}"
        );
        crate::tools::tool_forget(
            &k,
            &json!({"subject": "root", "roles": ["admin"], "koid": r["koid"], "mode": "erase", "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        assert!(
            !file.exists(),
            "the tenant's memory file stayed after an admin erased the record"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_memory_file_the_erase_cannot_remove_is_reported_and_the_erase_still_succeeds() {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("ak7-memory-stuck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = tool_memory_store(
            &k,
            &json!({"subject": "alice", "name": "stuck", "description": "d", "content": "c", "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        // a directory where the file was: removing it as a file fails
        let file = std::path::Path::new(r["path"].as_str().unwrap());
        std::fs::remove_file(file).unwrap();
        std::fs::create_dir(file).unwrap();
        let out = crate::tools::tool_forget(
            &k,
            &json!({"subject": "alice", "koid": r["koid"], "mode": "erase", "memory_dir": dir.to_str().unwrap()}),
        )
        .expect("the erase happened: it must not read as failed");
        assert!(
            out["memory_file_left"]
                .as_str()
                .is_some_and(|m| m.contains("stuck.md")),
            "{out}"
        );
        let koid = KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
        assert!(
            k.get(subject_of(&json!({"subject": "alice"})), &koid)
                .is_err(),
            "the record must be erased"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entities_of(k: &Kernel, r: &J) -> (Option<Value>, Option<Value>) {
        let koid = KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
        let ko = k
            .get(subject_of(&json!({"subject": "alice"})), &koid)
            .unwrap();
        (
            ko.properties.get("entities").cloned(),
            ko.properties.get("entities_model").cloned(),
        )
    }

    #[test]
    fn a_stored_memory_carries_its_entities_and_a_memory_without_them_is_rewritten_once_a_model_is_loaded(
    ) {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-ent-{}", std::process::id()));
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        // no model: no entities, as before
        crate::tools::query::set_entity_extractor(None);
        let plain = store(&k, &dir, "Ed Wood met Bela Lugosi");
        assert_eq!(entities_of(&k, &plain), (None, None));
        // a model arrives: the unchanged memory is stored again, once, with its entities
        crate::tools::query::set_entity_extractor(Some(Arc::new(
            aikoql_semantic::MockEntityExtractor,
        )));
        let with = store(&k, &dir, "Ed Wood met Bela Lugosi");
        assert_eq!(with["koid"], plain["koid"]);
        assert_ne!(
            with["version"], plain["version"],
            "a memory with no entities is rewritten"
        );
        let (ents, model) = entities_of(&k, &with);
        let key = crate::tools::entity_graph::entity_key;
        assert_eq!(
            ents,
            Some(Value::List(vec![
                Value::Int(key("Ed Wood").unwrap()),
                Value::Int(key("Bela Lugosi").unwrap())
            ]))
        );
        assert_eq!(
            model,
            Some(Value::Int(crate::tools::entity_graph::model_key(
                "mock-capitalised"
            )))
        );
        // stored again unchanged: nothing is written
        let again = store(&k, &dir, "Ed Wood met Bela Lugosi");
        assert_eq!(again["version"], with["version"]);
        // changed text: the entities follow it
        let changed = store(&k, &dir, "Paris has the Eiffel Tower");
        assert_ne!(changed["version"], with["version"]);
        assert_eq!(
            entities_of(&k, &changed).0,
            Some(Value::List(vec![
                Value::Int(key("Paris").unwrap()),
                Value::Int(key("Eiffel Tower").unwrap())
            ]))
        );
        crate::tools::query::set_entity_extractor(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A provider whose vector says whether a text is about a film: enough to make one memory invisible to the question.
    struct FilmOrNot;
    impl aikoql_kernel::embedding::EmbeddingProvider for FilmOrNot {
        fn embed(&self, t: &str, _m: Option<&str>) -> aikoql_kernel::KResult<Vec<f32>> {
            Ok(if t.contains("film") {
                vec![1.0, 0.0]
            } else {
                vec![0.0, 1.0]
            })
        }
    }

    #[test]
    fn memory_search_brings_in_a_memory_that_shares_an_entity_with_the_best_hit_and_says_so() {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-ent-search-{}", std::process::id()));
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap()
        .with_embedding_provider(Arc::new(FilmOrNot));
        let put = |name: &str, content: &str| {
            tool_memory_store(
                &k,
                &json!({"subject": "alice", "name": name, "description": "note", "content": content,
                        "trust": "user", "memory_dir": dir.to_str().unwrap()}),
            )
            .unwrap()
        };
        crate::tools::query::set_reranker(Some(Arc::new(aikoql_semantic::MockReranker)));
        crate::tools::query::set_entity_extractor(Some(Arc::new(
            aikoql_semantic::MockEntityExtractor,
        )));
        put(
            "a",
            "the film was directed by Ed Wood and starred Bela Lugosi",
        );
        put("b", "Bela Lugosi became famous as Dracula");
        put("c", "Paris has a tower");
        let ask = |who: &str| {
            tool_memory_search(&k, &json!({"subject": who, "query": "which film did Ed Wood direct", "max_results": 5}))
                .unwrap()
        };
        let names = |r: &J| -> Vec<String> {
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["name"].as_str().unwrap().to_string())
                .collect()
        };
        let with = ask("alice");
        assert_eq!(with["semantic"], true, "{with}");
        assert_eq!(names(&with)[0], "a");
        assert!(
            names(&with).contains(&"b".to_string()),
            "b shares Bela Lugosi with a: {with}"
        );
        assert!(!names(&with).contains(&"c".to_string()), "{with}");
        assert_eq!(with["entity_graph"]["memories"], 3);
        assert_eq!(with["entity_graph"]["memories_with_entities"], 3);
        assert_eq!(
            with["entity_graph"]["model"], "mock-capitalised",
            "the response names the entity model, as reranked_by names the reranker"
        );
        // a memory that is superseded, or deleted, is not walked to (the first stage already leaves it out)
        let koid_of = |name: &str| {
            with["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["name"] == name)
                .and_then(|h| h["koid"].as_str().map(String::from))
                .unwrap()
        };
        let (a_koid, b_koid) = (koid_of("a"), koid_of("b"));
        put("d", "Bela Lugosi was born in Lugos");
        let with_d = ask("alice");
        assert!(
            names(&with_d).contains(&"d".to_string()),
            "d shares Bela Lugosi too: {with_d}"
        );
        crate::tools::tool_supersede(
            &k,
            &json!({"subject": "alice", "old": b_koid, "superseded_by": a_koid, "type_name": "Memory",
                    "evidence": [{"source_artifact": "test", "method": "agent_analysis"}]}),
        )
        .unwrap();
        tool_memory_delete(
            &k,
            &json!({"subject": "alice", "name": "d", "memory_dir": dir.to_str().unwrap()}),
        )
        .unwrap();
        let after = ask("alice");
        assert!(
            !names(&after).contains(&"b".to_string()),
            "a superseded memory is not walked to: {after}"
        );
        assert!(
            !names(&after).contains(&"d".to_string()),
            "a deleted memory is not walked to: {after}"
        );
        assert_eq!(names(&after), ["a"], "{after}");
        // another caller cannot read alice's private memories: nothing of them is walked
        let other = ask("bob");
        assert!(names(&other).is_empty(), "{other}");
        // no entity model: the first stage's answer, and the response says there was no graph
        crate::tools::query::set_entity_extractor(None);
        let without = ask("alice");
        assert!(!names(&without).contains(&"b".to_string()), "{without}");
        assert!(without["entity_graph"].is_null());
        crate::tools::query::set_reranker(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A search with no reranker still follows a shared entity to a second memory, and says there was no reranker.
    #[test]
    fn memory_search_without_a_reranker_follows_a_shared_entity() {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-ent-norr-{}", std::process::id()));
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap()
        .with_embedding_provider(Arc::new(FilmOrNot));
        let put = |name: &str, content: &str| {
            tool_memory_store(
                &k,
                &json!({"subject": "alice", "name": name, "description": "note", "content": content,
                        "trust": "user", "memory_dir": dir.to_str().unwrap()}),
            )
            .unwrap()
        };
        crate::tools::query::set_reranker(None);
        crate::tools::query::set_entity_extractor(Some(Arc::new(
            aikoql_semantic::MockEntityExtractor,
        )));
        put(
            "a",
            "the film was directed by Ed Wood and starred Bela Lugosi",
        );
        put("b", "Bela Lugosi became famous as Dracula");
        put("c", "Paris has a tower");
        let ask = || {
            tool_memory_search(&k, &json!({"subject": "alice", "query": "which film did Ed Wood direct", "max_results": 5})).unwrap()
        };
        let names = |r: &J| -> Vec<String> {
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["name"].as_str().unwrap().to_string())
                .collect()
        };
        let with = ask();
        assert_eq!(with["semantic"], true, "{with}");
        assert!(with["reranked_by"].is_null(), "no reranker ran: {with}");
        assert_eq!(
            names(&with),
            ["a", "b"],
            "b shares Bela Lugosi with a: {with}"
        );
        assert_eq!(with["entity_graph"]["memories_with_entities"], 3);
        crate::tools::query::set_entity_extractor(None);
        let without = ask();
        assert_eq!(names(&without), ["a"], "{without}");
        assert!(without["entity_graph"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The keyword list's weight: at 0 a memory only the keywords find is out of the answer; at the default 1.0 it is in.
    #[test]
    fn a_zero_text_weight_leaves_out_what_only_the_keywords_find() {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-textw-{}", std::process::id()));
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap()
        .with_embedding_provider(Arc::new(FilmOrNot));
        let put = |name: &str, content: &str| {
            tool_memory_store(
                &k,
                &json!({"subject": "alice", "name": name, "description": "note", "content": content,
                        "trust": "user", "memory_dir": dir.to_str().unwrap()}),
            )
            .unwrap()
        };
        crate::tools::query::set_reranker(None);
        crate::tools::query::set_entity_extractor(None);
        put("a", "a film about quokkas");
        put("z", "the quokka rota"); // no 'film': its vector is orthogonal to the question's, only its words match
        let ask = || {
            tool_memory_search(
                &k,
                &json!({"subject": "alice", "query": "film quokka", "max_results": 5}),
            )
            .unwrap()
        };
        let names = |r: &J| -> Vec<String> {
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["name"].as_str().unwrap().to_string())
                .collect()
        };
        crate::tools::query::set_text_weight(1.0);
        assert!(
            names(&ask()).contains(&"z".to_string()),
            "weight 1.0 is the plain fusion"
        );
        crate::tools::query::set_text_weight(0.0);
        let r = ask();
        crate::tools::query::set_text_weight(1.0);
        assert_eq!(
            names(&r),
            ["a"],
            "weight 0: only the vector list counts: {r}"
        );
        assert_eq!(r["text_weight"], 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `mmr_lambda` on a call overrides the diversification: 1.0 keeps score order (duplicates stay together), 0.0 is pure novelty (a
    /// distinct memory goes ahead of a near-duplicate), and anything outside 0..=1 is refused.
    #[test]
    fn memory_search_takes_an_optional_mmr_lambda() {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-mmr-{}", std::process::id()));
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap()
        .with_embedding_provider(Arc::new(FilmOrNot));
        let put = |name: &str, content: &str| {
            tool_memory_store(
                &k,
                &json!({"subject": "alice", "name": name, "description": "note", "content": content,
                        "trust": "user", "memory_dir": dir.to_str().unwrap()}),
            )
            .unwrap()
        };
        crate::tools::query::set_reranker(None);
        crate::tools::query::set_entity_extractor(None);
        put("a1", "film one two three four");
        put("a2", "film one two three four"); // a duplicate of a1
        put("c", "film other words entirely");
        let ask = |lambda: Option<f64>| {
            let mut args =
                json!({"subject": "alice", "query": "film one two three four", "max_results": 5});
            if let Some(l) = lambda {
                args["mmr_lambda"] = json!(l);
            }
            tool_memory_search(&k, &args)
        };
        let names = |r: &J| -> Vec<String> {
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["name"].as_str().unwrap().to_string())
                .collect()
        };
        let by_score = names(&ask(Some(1.0)).unwrap());
        assert_eq!(by_score.len(), 3, "{by_score:?}");
        assert_eq!(
            &by_score[..2],
            ["a1", "a2"],
            "score order keeps the duplicates together: {by_score:?}"
        );
        let by_novelty = names(&ask(Some(0.0)).unwrap());
        assert_eq!(
            by_novelty[1], "c",
            "pure novelty puts the distinct memory ahead of the duplicate: {by_novelty:?}"
        );
        for bad in [json!(1.5), json!(-0.1), json!("x")] {
            let mut args = json!({"subject": "alice", "query": "film", "max_results": 5});
            args["mmr_lambda"] = bad;
            assert!(tool_memory_search(&k, &args)
                .unwrap_err()
                .contains("mmr_lambda"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tenant isolation (probe finding): the memory files are a mirror in one directory keyed by name, so two tenants storing "customer-notes"
    /// shared one file: the second write replaced the first tenant's file, and a delete removed it. A tenant-scoped caller's files now live in
    /// `tenants/t-<encoded tenant>/`; an untenanted caller keeps `<dir>/<name>.md`.
    #[test]
    fn tenants_with_the_same_memory_name_do_not_share_a_file() {
        let _g = EXTRACTOR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aikoql-tenant-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            7,
        )
        .unwrap();
        let call = |tenant: Option<&str>, content: &str| {
            let mut a = json!({"name": "customer-notes", "description": "d", "content": content, "trust": "user", "memory_dir": dir.to_str().unwrap()});
            if let Some(t) = tenant {
                a["tenant"] = json!(t);
            }
            a
        };
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap_or_default();
        tool_memory_store(&k, &call(Some("acme"), "ACME only")).unwrap();
        tool_memory_store(&k, &call(Some("globex"), "GLOBEX only")).unwrap();
        tool_memory_store(&k, &call(None, "UNTENANTED only")).unwrap();
        assert!(read("tenants/t-acme/owners/t-mcp-agent/customer-notes.md").contains("ACME only"));
        assert!(
            read("tenants/t-globex/owners/t-mcp-agent/customer-notes.md").contains("GLOBEX only")
        );
        assert!(read("customer-notes.md").contains("UNTENANTED only"));
        assert!(!read("tenants/t-acme/owners/t-mcp-agent/customer-notes.md").contains("GLOBEX"));
        // an update and a delete by one tenant leave the others' files alone
        let mut upd = call(Some("globex"), "GLOBEX changed");
        upd["content"] = json!("GLOBEX changed");
        tool_memory_update(&k, &upd).unwrap();
        assert!(read("tenants/t-acme/owners/t-mcp-agent/customer-notes.md").contains("ACME only"));
        tool_memory_delete(&k, &call(Some("globex"), "")).unwrap();
        assert!(!dir
            .join("tenants/t-globex/owners/t-mcp-agent/customer-notes.md")
            .exists());
        assert!(
            read("tenants/t-acme/owners/t-mcp-agent/customer-notes.md").contains("ACME only"),
            "globex's delete removed acme's file"
        );
        assert!(read("customer-notes.md").contains("UNTENANTED only"));
        // a tenant that is a path ("../x", "a/b", ".") cannot leave its own directory or collide with another
        for t in ["../x", "a/b", ".", "..", "Acme", "acme ", "con", "nul"] {
            let mut a = call(Some(t), "odd tenant");
            a["name"] = json!("odd");
            tool_memory_store(&k, &a).unwrap();
        }
        // Windows device names (con, nul, com1 ...) cannot be a directory name there: every tenant directory carries a prefix
        assert!(dir.join("tenants/t-con").is_dir() && dir.join("tenants/t-nul").is_dir());
        assert!(!dir.join("odd.md").exists() && !dir.parent().unwrap().join("x").exists());
        let entries: Vec<_> = std::fs::read_dir(dir.join("tenants"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            2 + 8,
            "acme, globex and eight distinct odd tenants: {entries:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
