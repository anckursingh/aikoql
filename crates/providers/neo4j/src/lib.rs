//! Neo4j Import Connector — cross-db-support milestone 4.
#![allow(dead_code)]
//!
//! Connects to Neo4j via HTTP JSON API, imports nodes as KnowledgeObjects
//! and relationships as RelationshipRefs. Uses `ureq` for sync HTTP.
//!
//! Design:
//! - Node labels → type_name (multi-label nodes get primary label)
//! - Node properties → PropertyMap
//! - Node elementId → deterministic KOID
//! - Relationships → RelationshipRef with rel_type, source KOID, target KOID
//!
//! ponytail: HTTP API over Bolt driver — avoids native driver + tokio deps.

use aikoql_kernel::knowledge::kom::*;
use serde::Deserialize;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Neo4j HTTP JSON types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Neo4jResponse {
    results: Vec<Neo4jResult>,
    errors: Vec<Neo4jError>,
}

#[derive(Debug, Deserialize)]
struct Neo4jResult {
    columns: Vec<String>,
    data: Vec<Neo4jData>,
}

#[derive(Debug, Deserialize)]
struct Neo4jData {
    row: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Neo4jError {
    message: String,
    code: String,
}

// ---------------------------------------------------------------------------
// Connector
// ---------------------------------------------------------------------------

/// A label as a safe Cypher identifier body: every backtick doubled, so the
/// result can sit inside ``(n:`…`)`` without ending the identifier.
pub fn quote_label(label: &str) -> String {
    label.replace('`', "``")
}

/// A property index (or a constraint's backing index) on node labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaIndex {
    pub name: String,
    /// RANGE, TEXT, POINT, VECTOR, FULLTEXT (the token LOOKUP index is not listed).
    pub kind: String,
    pub labels: Vec<String>,
    pub properties: Vec<String>,
    /// The index backs a uniqueness / node-key constraint.
    pub unique: bool,
}

/// A node constraint: UNIQUENESS, NODE_KEY, NODE_PROPERTY_EXISTENCE, ...
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaConstraint {
    pub name: String,
    pub kind: String,
    pub labels: Vec<String>,
    pub properties: Vec<String>,
}

fn strings(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// One property of a label: observed value types and whether every node has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelProp {
    pub name: String,
    pub types: Vec<String>,
    pub mandatory: bool,
}

/// Property schema from a bounded sample of `properties(n)` maps (the fallback
/// when `db.schema.nodeTypeProperties()` is unavailable).
pub fn label_props_from_sample(rows: &[serde_json::Value]) -> Vec<LabelProp> {
    use std::collections::{BTreeMap, BTreeSet};
    let objects: Vec<&serde_json::Map<String, serde_json::Value>> =
        rows.iter().filter_map(|v| v.as_object()).collect();
    let mut seen: BTreeMap<&str, (BTreeSet<&'static str>, usize)> = BTreeMap::new();
    for o in &objects {
        for (k, v) in o.iter() {
            let e = seen.entry(k.as_str()).or_default();
            let ty = match v {
                serde_json::Value::Null => None,
                serde_json::Value::Bool(_) => Some("Boolean"),
                serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => Some("Long"),
                serde_json::Value::Number(_) => Some("Double"),
                serde_json::Value::String(_) => Some("String"),
                serde_json::Value::Array(_) => Some("List"),
                serde_json::Value::Object(_) => Some("Map"),
            };
            if let Some(t) = ty {
                e.0.insert(t);
                e.1 += 1;
            }
        }
    }
    seen.into_iter()
        .map(|(name, (types, non_null))| LabelProp {
            name: name.to_string(),
            types: types.into_iter().map(String::from).collect(),
            mandatory: non_null == objects.len(),
        })
        .collect()
}

/// Imported nodes, their elementId -> KOID map, and whether the label had more.
pub type NodeImport = (Vec<KnowledgeObject>, HashMap<String, KOID>, bool);

/// A bounded sample of a label's properties, every value as text (`None` is a missing property: Neo4j
/// stores no nulls).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub rows: Vec<Vec<Option<String>>>,
    /// Bytes of the values kept.
    pub bytes: u64,
    /// The budget that ended the read early: `"bytes"` or `"time"`.
    pub stopped: Option<&'static str>,
}

pub struct Neo4jConnector {
    base_url: String,
    auth: String, // "Basic <base64>"
    agent: ureq::Agent,
}

impl Neo4jConnector {
    /// Connect to Neo4j HTTP API.
    /// `uri`: e.g. "http://localhost:7474"
    /// `user`: e.g. "neo4j"
    /// `password`: e.g. "password"
    pub fn connect(uri: &str, user: &str, password: &str) -> Result<Self, String> {
        Self::connect_with_timeout(uri, user, password, None)
    }

    /// Connect with an optional timeout (CON-005): ureq has NO default
    /// timeout — a hung neo4j hangs forever — so `--timeout-ms` must bound
    /// every request.
    pub fn connect_with_timeout(
        uri: &str,
        user: &str,
        password: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Self, String> {
        let base_url = uri.trim_end_matches('/').to_string();
        let agent = match timeout_ms {
            // the connect too: ureq's `timeout` leaves it at its own 30 s default
            Some(ms) => ureq::AgentBuilder::new()
                .timeout_connect(std::time::Duration::from_millis(ms.min(30_000)))
                .timeout(std::time::Duration::from_millis(ms))
                .build(),
            None => ureq::Agent::new(),
        };
        // Verify connection.
        let resp = agent
            .get(&base_url)
            .set("Authorization", &basic_auth(user, password))
            .call()
            .map_err(|e| format!("Neo4j connection failed: {}", e))?;
        if resp.status() >= 400 {
            return Err(format!("Neo4j returned HTTP {}", resp.status()));
        }
        Ok(Neo4jConnector {
            base_url,
            auth: basic_auth(user, password),
            agent,
        })
    }

    /// Execute a Cypher query and return results.
    ///
    /// Neo4j 5 removed the legacy /db/data/transaction/commit alias — the
    /// db-scoped /db/neo4j/tx/commit endpoint is the only one that answers
    /// (verified live: legacy 404, db-scoped 200).
    fn cypher(&self, statement: &str) -> Result<Vec<serde_json::Value>, String> {
        Ok(self
            .cypher_rows(statement, serde_json::json!({}))?
            .into_iter()
            .flatten()
            .collect())
    }

    /// Like [`cypher`](Self::cypher) but keeps each result row's columns
    /// together and sends `parameters` (never interpolate user text).
    fn cypher_rows(
        &self,
        statement: &str,
        parameters: serde_json::Value,
    ) -> Result<Vec<Vec<serde_json::Value>>, String> {
        let body = serde_json::json!({
            "statements": [{"statement": statement, "parameters": parameters}]
        });
        let resp = self
            .agent
            .post(&format!("{}/db/neo4j/tx/commit", self.base_url))
            .set("Authorization", &self.auth)
            .set("Content-Type", "application/json")
            .send_json(&body)
            .map_err(|e| format!("cypher request: {}", e))?;
        let neo: Neo4jResponse = resp
            .into_json()
            .map_err(|e| format!("parse response: {}", e))?;
        if !neo.errors.is_empty() {
            return Err(format!("{}: {}", neo.errors[0].code, neo.errors[0].message));
        }
        Ok(neo
            .results
            .into_iter()
            .flat_map(|r| r.data.into_iter().map(|d| d.row))
            .collect())
    }

    /// At most `limit` nodes of `label` (first nodes; a label has no key to order by), the `props` passed
    /// as a parameter, strings cut to `max_chars` in the statement. `max-execution-time` makes the server
    /// end a read that runs past `max_ms`; a row that would take the kept rows past `max_bytes` ends the
    /// read (each cell charged at least a byte). Either budget gives a partial sample, not an error.
    pub fn sample_nodes(
        &self,
        label: &str,
        props: &[&str],
        limit: u64,
        max_chars: usize,
        max_bytes: u64,
        max_ms: u64,
    ) -> Result<Sample, String> {
        if props.is_empty() {
            return Err(format!("sample {label}: no properties"));
        }
        let statement = format!(
            "MATCH (n:`{}`) WITH n LIMIT $limit \
             RETURN [p IN $props | CASE WHEN n[p] IS :: STRING THEN left(n[p], $cut) ELSE n[p] END]",
            quote_label(label)
        );
        let body = serde_json::json!({"statements": [{"statement": statement, "parameters": {
            "limit": limit.min(i64::MAX as u64),
            "props": props,
            "cut": max_chars,
        }}]});
        // the server ends the transaction only when its transaction monitor next runs (every 2 s by
        // default), so the client also gives up a little after the budget and reports the time spent
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(max_ms.max(1));
        let out_of_time = || started.elapsed() >= budget;
        let mut s = Sample::default();
        let resp = match self
            .agent
            .post(&format!("{}/db/neo4j/tx/commit", self.base_url))
            .timeout(budget + std::time::Duration::from_millis(200))
            .set("Authorization", &self.auth)
            .set("Content-Type", "application/json")
            .set("max-execution-time", &max_ms.max(1).to_string())
            .send_json(&body)
        {
            Ok(r) => r,
            Err(ureq::Error::Transport(_)) if out_of_time() => {
                s.stopped = Some("time");
                return Ok(s);
            }
            Err(e) => return Err(format!("sample {label}: {e}")),
        };
        // lists are not cut in the statement: the reply is read only up to a cap tied to the budget
        let cap = max_bytes.saturating_mul(2).saturating_add(1 << 20);
        let mut body = Vec::new();
        if let Err(e) = std::io::Read::read_to_end(
            &mut std::io::Read::take(resp.into_reader(), cap.saturating_add(1)),
            &mut body,
        ) {
            if out_of_time() {
                s.stopped = Some("time");
                return Ok(s);
            }
            return Err(format!("sample {label}: {e}"));
        }
        if body.len() as u64 > cap {
            return Err(format!(
                "sample {label}: reply too large for the byte budget"
            ));
        }
        let neo: Neo4jResponse = serde_json::from_slice(&body)
            .map_err(|e| format!("sample {label}: parse response: {e}"))?;
        if let Some(e) = neo.errors.first() {
            if e.code.contains("TransactionTimedOut") {
                s.stopped = Some("time");
                return Ok(s);
            }
            return Err(format!("sample {label}: {}: {}", e.code, e.message));
        }
        let mut charged = 0u64;
        for row in neo.results.into_iter().flat_map(|r| r.data) {
            let cells = row.row.into_iter().next().and_then(|v| match v {
                serde_json::Value::Array(a) => Some(a),
                _ => None,
            });
            let vals: Vec<Option<String>> = cells
                .unwrap_or_default()
                .into_iter()
                .map(|v| {
                    let text = match v {
                        serde_json::Value::Null => return None,
                        serde_json::Value::String(t) => t,
                        other => other.to_string(),
                    };
                    Some(text.chars().take(max_chars).collect())
                })
                .collect();
            let lens = vals
                .iter()
                .map(|v| v.as_ref().map_or(0, |v| v.len() as u64));
            let (len, cost) = lens.fold((0u64, 0u64), |(l, c), n| (l + n, c + n.max(1)));
            // a row is kept whole or not at all: one that would pass the budget ends the read
            if charged.saturating_add(cost) > max_bytes {
                s.stopped = Some("bytes");
                break;
            }
            charged += cost;
            s.bytes += len;
            s.rows.push(vals);
        }
        Ok(s)
    }

    // ------------------------------------------------------------------
    // Schema discovery
    // ------------------------------------------------------------------

    /// List all node labels in the database.
    pub fn list_labels(&self) -> Result<Vec<String>, String> {
        let rows = self.cypher("CALL db.labels()")?;
        Ok(rows
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect())
    }

    /// List all relationship types.
    pub fn list_rel_types(&self) -> Result<Vec<String>, String> {
        let rows = self.cypher("CALL db.relationshipTypes()")?;
        Ok(rows
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect())
    }

    /// Get count of nodes for a label.
    pub fn count_nodes(&self, label: &str) -> Result<u64, String> {
        let rows = self.cypher(&format!(
            "MATCH (n:`{}`) RETURN count(n)",
            quote_label(label)
        ))?;
        rows.first()
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "unexpected count result".to_string())
    }

    /// Property names of a label (ONT-001 schema discovery).
    /// ponytail: samples ONE node — heterogeneous labels under-report props;
    /// switch to a per-label properties UNION scan if discovery completeness
    /// ever matters.
    pub fn introspect_label_props(&self, label: &str) -> Result<Vec<String>, String> {
        let rows = self.cypher(&format!(
            "MATCH (n:`{}`) RETURN properties(n) LIMIT 1",
            quote_label(label)
        ))?;
        let mut props: Vec<String> = rows
            .first()
            .and_then(|v| v.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        props.sort();
        Ok(props)
    }

    /// Property schema of a label: union over the whole label via
    /// `db.schema.nodeTypeProperties()`, else over a bounded sample.
    pub fn introspect_label_schema(
        &self,
        label: &str,
        sample_limit: u32,
    ) -> Result<Vec<LabelProp>, String> {
        Ok(self
            .introspect_label_schemas(&[label.to_string()], sample_limit)?
            .pop()
            .unwrap_or_default())
    }

    /// [`introspect_label_schema`](Self::introspect_label_schema) of each of `labels`, in their
    /// order, from ONE `db.schema.nodeTypeProperties()` call: the procedure reads every node in
    /// the database, so a call per label costs labels x nodes. Without the procedure, each label
    /// is sampled on its own.
    pub fn introspect_label_schemas(
        &self,
        labels: &[String],
        sample_limit: u32,
    ) -> Result<Vec<Vec<LabelProp>>, String> {
        let procedure = self.cypher_rows(
            "CALL db.schema.nodeTypeProperties() \
             YIELD nodeLabels, propertyName, propertyTypes, mandatory \
             WHERE propertyName IS NOT NULL AND any(l IN nodeLabels WHERE l IN $labels) \
             RETURN nodeLabels, propertyName, propertyTypes, mandatory",
            serde_json::json!({ "labels": labels }),
        );
        match procedure {
            Ok(rows) => {
                let mut out = vec![Vec::new(); labels.len()];
                for r in &rows {
                    let Some(prop) = (|| {
                        Some(LabelProp {
                            name: r.get(1)?.as_str()?.to_string(),
                            types: r
                                .get(2)?
                                .as_array()?
                                .iter()
                                .filter_map(|t| t.as_str().map(String::from))
                                .collect(),
                            mandatory: r.get(3)?.as_bool().unwrap_or(false),
                        })
                    })() else {
                        continue;
                    };
                    let on = r.first().and_then(|v| v.as_array());
                    for (i, label) in labels.iter().enumerate() {
                        if on.is_some_and(|ls| ls.iter().any(|l| l.as_str() == Some(label))) {
                            out[i].push(prop.clone());
                        }
                    }
                }
                for props in &mut out {
                    props.sort_by(|a, b| a.name.cmp(&b.name));
                }
                Ok(out)
            }
            Err(_) => labels
                .iter()
                .map(|label| {
                    let rows = self.cypher_rows(
                        &format!(
                            "MATCH (n:`{}`) RETURN properties(n) LIMIT {}",
                            quote_label(label),
                            sample_limit.clamp(1, 10_000)
                        ),
                        serde_json::json!({}),
                    )?;
                    let maps: Vec<serde_json::Value> = rows
                        .into_iter()
                        .filter_map(|r| r.into_iter().next())
                        .collect();
                    Ok(label_props_from_sample(&maps))
                })
                .collect(),
        }
    }

    /// Node property indexes (`SHOW INDEXES`), sorted by name. The token lookup
    /// index (no properties) is skipped.
    pub fn introspect_indexes(&self) -> Result<Vec<SchemaIndex>, String> {
        let rows = self.cypher_rows(
            "SHOW INDEXES YIELD name, type, entityType, labelsOrTypes, properties, owningConstraint \
             WHERE entityType = 'NODE' AND type <> 'LOOKUP' \
             RETURN name, type, labelsOrTypes, properties, owningConstraint IS NOT NULL",
            serde_json::json!({}),
        )?;
        let mut out: Vec<SchemaIndex> = rows
            .iter()
            .filter_map(|r| {
                Some(SchemaIndex {
                    name: r.first()?.as_str()?.to_string(),
                    kind: r.get(1)?.as_str()?.to_string(),
                    labels: strings(r.get(2)),
                    properties: strings(r.get(3)),
                    unique: r.get(4)?.as_bool().unwrap_or(false),
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Node constraints (`SHOW CONSTRAINTS`), sorted by name.
    pub fn introspect_constraints(&self) -> Result<Vec<SchemaConstraint>, String> {
        let rows = self.cypher_rows(
            "SHOW CONSTRAINTS YIELD name, type, entityType, labelsOrTypes, properties \
             WHERE entityType = 'NODE' RETURN name, type, labelsOrTypes, properties",
            serde_json::json!({}),
        )?;
        let mut out: Vec<SchemaConstraint> = rows
            .iter()
            .filter_map(|r| {
                Some(SchemaConstraint {
                    name: r.first()?.as_str()?.to_string(),
                    kind: r.get(1)?.as_str()?.to_string(),
                    labels: strings(r.get(2)),
                    properties: strings(r.get(3)),
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Distinct (relationship type, from label, to label) patterns, at most `limit`.
    pub fn introspect_rel_patterns(
        &self,
        limit: u32,
    ) -> Result<Vec<(String, String, String)>, String> {
        let rows = self.cypher_rows(
            &format!(
                "MATCH (a)-[r]->(b) \
                 UNWIND labels(a) AS la UNWIND labels(b) AS lb \
                 WITH DISTINCT type(r) AS t, la, lb RETURN t, la, lb LIMIT {}",
                limit.clamp(1, 10_000)
            ),
            serde_json::json!({}),
        )?;
        let mut out: Vec<(String, String, String)> = rows
            .iter()
            .filter_map(|r| {
                Some((
                    r.first()?.as_str()?.to_string(),
                    r.get(1)?.as_str()?.to_string(),
                    r.get(2)?.as_str()?.to_string(),
                ))
            })
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    // ------------------------------------------------------------------
    // Import
    // ------------------------------------------------------------------

    /// Import all nodes with a given label.
    /// Each node becomes one KnowledgeObject.
    pub fn import_nodes(
        &self,
        label: &str,
        tenant: Option<&str>,
    ) -> Result<(Vec<KnowledgeObject>, HashMap<String, KOID>), String> {
        self.import_nodes_limited(label, tenant, u64::MAX)
            .map(|(objects, ids, _)| (objects, ids))
    }

    /// At most `max_rows` nodes, in elementId order; the flag says the label had more.
    pub fn import_nodes_limited(
        &self,
        label: &str,
        tenant: Option<&str>,
        max_rows: u64,
    ) -> Result<NodeImport, String> {
        let limit = max_rows.saturating_add(1).min(i64::MAX as u64);
        let stmt = format!(
            "MATCH (n:`{}`) RETURN elementId(n), properties(n), labels(n) \
             ORDER BY elementId(n) LIMIT {limit}",
            quote_label(label)
        );
        let body = serde_json::json!({ "statements": [{"statement": stmt}] });
        let resp = self
            .agent
            .post(&format!("{}/db/neo4j/tx/commit", self.base_url))
            .set("Authorization", &self.auth)
            .set("Content-Type", "application/json")
            .send_json(&body)
            .map_err(|e| format!("import nodes: {}", e))?;
        let neo: Neo4jResponse = resp.into_json().map_err(|e| format!("parse: {}", e))?;
        if !neo.errors.is_empty() {
            return Err(format!("{}: {}", neo.errors[0].code, neo.errors[0].message));
        }

        let mut objects: Vec<KnowledgeObject> = Vec::new();
        let mut id_map: HashMap<String, KOID> = HashMap::new(); // elementId → KOID

        for result in &neo.results {
            for data in &result.data {
                if data.row.len() < 3 {
                    continue;
                }
                let elem_id = data.row[0].as_str().unwrap_or("").to_string();
                let props_val = &data.row[1];
                let labels_val = &data.row[2];

                let mut props = PropertyMap::new();
                if let Some(obj) = props_val.as_object() {
                    for (k, v) in obj {
                        props.insert(k.clone(), neo4j_json_to_value(v));
                    }
                }
                // Full label list, sorted. The runner iterates labels sorted,
                // so the first sorted label is the KO's type_name — the list
                // here keeps the other labels visible on the KO.
                let mut labels: Vec<String> = labels_val
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                labels.sort();
                props.insert(
                    "labels".into(),
                    Value::List(labels.into_iter().map(Value::Text).collect()),
                );

                // Label-independent KOID: the same node matched under two
                // label passes must yield the SAME KOID, or the runner would
                // import it once per label (type explosion).
                let koid = deterministic_koid("neo4j", &elem_id);
                id_map.insert(elem_id, koid);

                objects.push(KnowledgeObject {
                    koid,
                    version: 0,
                    commit_ts: 0,
                    metadata: Metadata {
                        type_name: label.to_string(),
                        tenant: tenant.map(String::from),
                        schema_version: 1,
                        tags: vec!["imported".into(), "source:neo4j".into()],
                    },
                    properties: props,
                    semantic: None,
                    relationships: vec![],
                    event_refs: vec![],
                    security: SecurityDescriptor {
                        owner: "neo4j-importer".into(),
                        acl: vec![],
                        classification: None,
                    },
                    lifecycle: Lifecycle {
                        state: LifecycleState::Draft,
                        origin: Origin::Human,
                    },
                    extensions: ExtensionMap::new(),
                });
            }
        }
        let truncated = objects.len() as u64 > max_rows;
        if truncated {
            // the extra row only proved there was more: it is not imported
            objects.truncate(usize::try_from(max_rows).unwrap_or(usize::MAX));
            let keep: std::collections::HashSet<KOID> = objects.iter().map(|o| o.koid).collect();
            id_map.retain(|_, k| keep.contains(k));
        }
        Ok((objects, id_map, truncated))
    }

    /// Execute a parameterized, read-only federated Cypher query against a Neo4j label
    /// without importing nodes into the kernel (P1-1). Passes every property name and
    /// literal value as a Cypher `$param` (zero identifier or value injection).
    #[allow(clippy::too_many_arguments)]
    pub fn query_nodes_federated(
        &self,
        label: &str,
        physical_type: &str,
        columns: Option<&[String]>,
        predicates: &[aikoql_kernel::ir::Predicate],
        sort: &[aikoql_kernel::ir::SortKey],
        limit: u64,
        offset: u64,
        tenant: Option<&str>,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        use aikoql_kernel::ir::{PredOp, Predicate};
        let mut params = serde_json::Map::new();
        let mut seq: usize = 0;
        let mut bind_val = |v: serde_json::Value| -> String {
            let k = format!("p{seq}");
            seq += 1;
            params.insert(k.clone(), v);
            format!("${k}")
        };
        fn compile_pred(
            p: &Predicate,
            bind: &mut dyn FnMut(serde_json::Value) -> String,
        ) -> Result<String, String> {
            match p {
                Predicate::And(a, b) => Ok(format!(
                    "({} AND {})",
                    compile_pred(a, bind)?,
                    compile_pred(b, bind)?
                )),
                Predicate::Or(a, b) => Ok(format!(
                    "({} OR {})",
                    compile_pred(a, bind)?,
                    compile_pred(b, bind)?
                )),
                Predicate::Cmp {
                    property,
                    op,
                    value,
                } => {
                    if property.is_empty() || property.contains('\0') {
                        return Err("federated pushdown: invalid Neo4j property name".into());
                    }
                    let kparam = bind(serde_json::Value::String(property.clone()));
                    if matches!(value, Value::Null) {
                        return match op {
                            PredOp::Eq => Ok(format!("n[{kparam}] IS NULL")),
                            PredOp::Neq => Ok(format!("n[{kparam}] IS NOT NULL")),
                            _ => Err(
                                "federated pushdown: unsupported ordering comparison on NULL"
                                    .into(),
                            ),
                        };
                    }
                    let c_op = match op {
                        PredOp::Eq => "=",
                        PredOp::Neq => "<>",
                        PredOp::Gt => ">",
                        PredOp::Lt => "<",
                        PredOp::Gte => ">=",
                        PredOp::Lte => "<=",
                    };
                    let jv = match value {
                        Value::Bool(b) => serde_json::Value::Bool(*b),
                        Value::Int(i) => serde_json::json!(*i),
                        Value::Float(f) if f.is_finite() => serde_json::json!(*f),
                        Value::Text(s) => serde_json::Value::String(s.clone()),
                        other => {
                            return Err(format!(
                                "federated pushdown: unsupported Neo4j literal value kind ({})",
                                std::any::type_name_of_val(other)
                            ))
                        }
                    };
                    let vparam = bind(jv);
                    Ok(format!("n[{kparam}] {c_op} {vparam}"))
                }
            }
        }
        let mut where_parts = Vec::new();
        for p in predicates {
            where_parts.push(compile_pred(p, &mut bind_val)?);
        }
        let mut order_parts = Vec::new();
        for sk in sort {
            if sk.field.is_empty() || sk.field.contains('\0') {
                return Err("federated pushdown: invalid Neo4j sort property name".into());
            }
            let kp = bind_val(serde_json::Value::String(sk.field.clone()));
            let dir = if sk.desc { "DESC" } else { "ASC" };
            order_parts.push(format!("n[{kp}] {dir}"));
        }
        let fetch_limit = limit.saturating_add(1).min(i64::MAX as u64);
        let mut stmt = format!("MATCH (n:`{}`)", quote_label(label));
        if !where_parts.is_empty() {
            stmt.push_str(" WHERE ");
            stmt.push_str(&where_parts.join(" AND "));
        }
        stmt.push_str(" RETURN elementId(n), properties(n), labels(n)");
        if !order_parts.is_empty() {
            stmt.push_str(" ORDER BY ");
            stmt.push_str(&order_parts.join(", "));
        } else {
            stmt.push_str(" ORDER BY elementId(n)");
        }
        if offset > 0 {
            stmt.push_str(&format!(" SKIP {}", offset.min(i64::MAX as u64)));
        }
        stmt.push_str(&format!(" LIMIT {fetch_limit}"));

        let rows = self.cypher_rows(&stmt, serde_json::Value::Object(params))?;
        let requested_names: Option<std::collections::BTreeSet<&str>> = columns
            .filter(|l| !l.is_empty())
            .map(|l| l.iter().map(String::as_str).collect());
        let mut objects = Vec::with_capacity(rows.len());
        for row in &rows {
            if row.len() < 3 {
                continue;
            }
            let elem_id = row[0].as_str().ok_or_else(|| {
                "federated pushdown: Neo4j node missing string elementId".to_string()
            })?;
            let mut props = PropertyMap::new();
            if let Some(obj) = row[1].as_object() {
                for (k, v) in obj {
                    props.insert(k.clone(), neo4j_json_to_value(v));
                }
            }
            let mut labels: Vec<String> = row[2]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            labels.sort();
            props
                .entry("labels".into())
                .or_insert_with(|| Value::List(labels.into_iter().map(Value::Text).collect()));
            if let Some(req) = &requested_names {
                props.retain(|k, _| req.contains(k.as_str()));
            }
            objects.push(KnowledgeObject {
                koid: deterministic_koid("neo4j", elem_id),
                version: 0,
                commit_ts: 0,
                metadata: Metadata {
                    type_name: physical_type.to_string(),
                    tenant: tenant.map(String::from),
                    schema_version: 1,
                    tags: vec!["federated".into(), "source:neo4j".into()],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                event_refs: vec![],
                security: SecurityDescriptor {
                    owner: "neo4j-federated".into(),
                    acl: vec![],
                    classification: None,
                },
                lifecycle: Lifecycle {
                    state: LifecycleState::Active,
                    origin: Origin::Human,
                },
                extensions: ExtensionMap::new(),
            });
        }
        let truncated = objects.len() as u64 > limit;
        objects.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok((objects, truncated))
    }

    /// Import all relationships of a given type.
    /// Requires `id_map` from node import to resolve elementIds to KOIDs.
    /// Returns (ref, source KOID, target KOID, relationship properties) —
    /// the ref is pinned on the STORED start node.
    pub fn import_relationships(
        &self,
        rel_type: &str,
        id_map: &HashMap<String, KOID>,
    ) -> Result<Vec<(RelationshipRef, KOID, KOID, PropertyMap)>, String> {
        // startNode(r)/endNode(r) pin the stored direction — a Cypher arrow
        // in MATCH does NOT, the endpoints come back in elementId order and
        // inverted rels would land on the wrong KO. The undirected match
        // returns each relationship in BOTH orientations, so the WHERE keeps
        // exactly one row per rel (`<=`: a node's loop to itself has equal
        // ends and must not be filtered out); ORDER BY makes the order deterministic so
        // re-imports are byte-identical.
        let stmt = format!(
            "MATCH (a)-[r:`{}`]-(b) WHERE elementId(a) <= elementId(b) RETURN elementId(startNode(r)), elementId(endNode(r)), type(r), properties(r) ORDER BY elementId(startNode(r)), elementId(endNode(r))",
            quote_label(rel_type)
        );
        let body = serde_json::json!({ "statements": [{"statement": stmt}] });
        let resp = self
            .agent
            .post(&format!("{}/db/neo4j/tx/commit", self.base_url))
            .set("Authorization", &self.auth)
            .set("Content-Type", "application/json")
            .send_json(&body)
            .map_err(|e| format!("import rels: {}", e))?;
        let neo: Neo4jResponse = resp.into_json().map_err(|e| format!("parse: {}", e))?;
        if !neo.errors.is_empty() {
            return Err(format!("{}: {}", neo.errors[0].code, neo.errors[0].message));
        }

        let mut rels = Vec::new();
        for result in &neo.results {
            for data in &result.data {
                if data.row.len() < 4 {
                    continue;
                }
                let src_id = data.row[0].as_str().unwrap_or("");
                let tgt_id = data.row[1].as_str().unwrap_or("");
                let rtype = data.row[2].as_str().unwrap_or(rel_type);

                let src_koid = match id_map.get(src_id) {
                    Some(k) => *k,
                    None => continue,
                };
                let tgt_koid = match id_map.get(tgt_id) {
                    Some(k) => *k,
                    None => continue,
                };

                let mut rprops = PropertyMap::new();
                if let Some(obj) = data.row[3].as_object() {
                    for (k, v) in obj {
                        rprops.insert(k.clone(), neo4j_json_to_value(v));
                    }
                }

                rels.push((
                    RelationshipRef {
                        rel_type: rtype.to_string(),
                        target: tgt_koid,
                        direction: Direction::Outbound,
                    },
                    src_koid,
                    tgt_koid,
                    rprops,
                ));
            }
        }
        Ok(rels)
    }
}

// ---------------------------------------------------------------------------
// Neo4j JSON → Aikoql Value
// ---------------------------------------------------------------------------

fn neo4j_json_to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Text(n.to_string())
            }
        }
        serde_json::Value::String(s) => Value::Text(s.clone()),
        serde_json::Value::Array(arr) => Value::List(arr.iter().map(neo4j_json_to_value).collect()),
        serde_json::Value::Object(obj) => {
            let mut m = std::collections::BTreeMap::new();
            for (k, v) in obj {
                m.insert(k.clone(), neo4j_json_to_value(v));
            }
            Value::Map(m)
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn basic_auth(user: &str, pass: &str) -> String {
    let creds = format!("{}:{}", user, pass);
    let encoded = base64_encode(&creds);
    format!("Basic {}", encoded)
}

/// pub so the connector-certification harness can build its seed requests
/// with the same auth encoding the provider uses.
pub fn base64_encode(input: &str) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            CHARS[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CHARS[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn deterministic_koid(label: &str, elem_id: &str) -> KOID {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in label.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0x3a;
    hash = hash.wrapping_mul(0x100000001b3);
    for b in elem_id.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let mut k = [0u8; 16];
    k[..8].copy_from_slice(&hash.to_be_bytes());
    KOID(k)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encode_works() {
        assert_eq!(base64_encode("neo4j:password"), "bmVvNGo6cGFzc3dvcmQ=");
        assert_eq!(base64_encode("f"), "Zg==");
        assert_eq!(base64_encode("fo"), "Zm8=");
        assert_eq!(base64_encode("foo"), "Zm9v");
    }

    #[test]
    fn basic_auth_format() {
        let auth = basic_auth("neo4j", "secret");
        assert!(auth.starts_with("Basic "));
    }

    #[test]
    fn json_scalars_to_value() {
        assert_eq!(neo4j_json_to_value(&serde_json::json!(42)), Value::Int(42));
        assert_eq!(
            neo4j_json_to_value(&serde_json::json!(std::f64::consts::PI)),
            Value::Float(std::f64::consts::PI)
        );
        assert_eq!(
            neo4j_json_to_value(&serde_json::json!("hi")),
            Value::Text("hi".into())
        );
        assert_eq!(
            neo4j_json_to_value(&serde_json::json!(true)),
            Value::Bool(true)
        );
        assert_eq!(neo4j_json_to_value(&serde_json::json!(null)), Value::Null);
    }

    #[test]
    fn json_array_to_list() {
        let v = neo4j_json_to_value(&serde_json::json!([1, "two", true]));
        match v {
            Value::List(items) => {
                assert_eq!(items.len(), 3);
                assert_eq!(items[0], Value::Int(1));
            }
            other => panic!("expected List, got {:?}", other),
        }
    }

    #[test]
    fn json_object_to_map() {
        let v = neo4j_json_to_value(&serde_json::json!({"name": "Alice", "age": 30}));
        match v {
            Value::Map(m) => {
                assert_eq!(m.get("name"), Some(&Value::Text("Alice".into())));
                assert_eq!(m.get("age"), Some(&Value::Int(30)));
            }
            other => panic!("expected Map, got {:?}", other),
        }
    }

    #[test]
    fn deterministic_koid_consistent() {
        assert_eq!(
            deterministic_koid("Person", "4:abc:123"),
            deterministic_koid("Person", "4:abc:123")
        );
    }

    #[test]
    fn sample_props_union_types_and_mandatory() {
        let rows = vec![
            serde_json::json!({"name": "a", "age": 30}),
            serde_json::json!({"name": "b", "age": "old", "nick": null}),
            serde_json::json!({"name": "c"}),
        ];
        let props = label_props_from_sample(&rows);
        let get = |n: &str| {
            props
                .iter()
                .find(|p| p.name == n)
                .unwrap_or_else(|| panic!("no {n}: {props:?}"))
        };
        assert!(get("name").mandatory && get("name").types == ["String"]);
        assert!(!get("age").mandatory);
        assert_eq!(get("age").types, ["Long", "String"]);
        assert!(!get("nick").mandatory);
        assert!(label_props_from_sample(&[]).is_empty());
    }

    #[test]
    fn quote_label_doubles_backticks_so_it_cannot_leave_the_identifier() {
        assert_eq!(quote_label("Person"), "Person");
        assert_eq!(quote_label("a`b"), "a``b");
        let hostile = "x`) DETACH DELETE (m //";
        let q = format!("MATCH (n:`{}`) RETURN n", quote_label(hostile));
        // after removing escaped pairs, the only backticks left are the two delimiters
        assert_eq!(q.replace("``", "").matches('`').count(), 2, "{q}");
    }

    /// Seeded xorshift: reproducible, no unseeded RNG (env-hygiene gate).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
            &xs[(self.next() % xs.len() as u64) as usize]
        }
    }

    fn fuzz_iters() -> u64 {
        std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000)
    }

    fn random_json(r: &mut Rng, depth: u32) -> serde_json::Value {
        match r.next() % if depth > 4 { 5 } else { 7 } {
            0 => serde_json::Value::Null,
            1 => serde_json::json!(r.next().is_multiple_of(2)),
            2 => serde_json::json!(r.next() as i64),
            3 => serde_json::json!((r.next() % 1000) as f64 / 7.0),
            4 => serde_json::json!(*r.pick(&["", "a", "\u{0}", "x`y", "ünï", "💥"])),
            5 => serde_json::Value::Array(
                (0..r.next() % 4)
                    .map(|_| random_json(r, depth + 1))
                    .collect(),
            ),
            _ => serde_json::Value::Object(
                (0..r.next() % 4)
                    .map(|_| {
                        (
                            r.pick(&["a", "b", "c", "k`", "", "ü"]).to_string(),
                            random_json(r, depth + 1),
                        )
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn label_props_fuzz_keeps_its_invariants() {
        for seed in 1..=fuzz_iters() {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let rows: Vec<serde_json::Value> =
                (0..r.next() % 6).map(|_| random_json(&mut r, 0)).collect();
            let props = label_props_from_sample(&rows); // must not panic
            let objects: Vec<&serde_json::Map<String, serde_json::Value>> =
                rows.iter().filter_map(|v| v.as_object()).collect();
            for p in &props {
                assert!(!p.types.iter().any(|t| t == "Null"), "seed {seed}: {p:?}");
                let mut sorted = p.types.clone();
                sorted.sort();
                sorted.dedup();
                assert_eq!(sorted, p.types, "seed {seed}: types sorted and unique");
                if p.mandatory {
                    assert!(
                        !objects.is_empty()
                            && objects
                                .iter()
                                .all(|o| o.get(&p.name).is_some_and(|v| !v.is_null())),
                        "seed {seed}: mandatory {p:?} over {rows:?}"
                    );
                }
            }
        }
    }

    /// A server that answers the connect probe, then goes silent.
    fn silent_after_connect() -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for (n, conn) in l.incoming().enumerate() {
                let Ok(mut c) = conn else { break };
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf);
                if n == 0 {
                    let _ = c.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                } else {
                    held.push(c); // never answered
                }
            }
        });
        url
    }

    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).ok()
    }

    #[test]
    fn a_silent_server_ends_every_import_request_at_the_timeout() {
        let url = silent_after_connect();
        let c = Neo4jConnector::connect_with_timeout(&url, "u", "p", Some(400)).unwrap();
        let nodes = within(move || c.import_nodes("P", None).map(|_| ()));
        assert!(
            matches!(nodes, Some(Err(_))),
            "import_nodes hung past its timeout: {nodes:?}"
        );
        let url = silent_after_connect();
        let c = Neo4jConnector::connect_with_timeout(&url, "u", "p", Some(400)).unwrap();
        let rels = within(move || c.import_relationships("R", &HashMap::new()).map(|_| ()));
        assert!(
            matches!(rels, Some(Err(_))),
            "import_relationships hung past its timeout: {rels:?}"
        );
    }
}
