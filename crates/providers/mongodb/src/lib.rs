//! MongoDB Import Connector — cross-db-support milestone 3.
//!
//! Connects to MongoDB, lists collections, samples documents to infer
//! properties, and imports BSON documents as Knowledge Objects.
//!
//! Design:
//! - Collection → type_name
//! - _id (ObjectId) → deterministic KOID
//! - BSON fields → PropertyMap (sub-docs → Map, arrays → List)
//! - Schemaless: properties auto-discovered from documents

use aikoql_kernel::knowledge::kom::*;
/// The BSON values a probe takes, so callers need no `mongodb` dependency of their own.
pub use mongodb::bson::Bson as ProbeValue;
use mongodb::bson::{doc, Bson, Document};
use mongodb::Client;
use std::collections::BTreeMap;
use tokio::runtime::Runtime;

#[derive(Clone, Debug)]
pub struct CollectionSchema {
    pub name: String,
    pub document_count: u64,
    pub properties: Vec<String>,
}

/// What a sample of documents showed about one (dotted) field.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldStats {
    pub name: String,
    /// Observed BSON type names, sorted (`Null` included when seen).
    pub types: Vec<String>,
    pub present: u64,
    pub nulls: u64,
    pub samples: u64,
}

impl FieldStats {
    pub fn presence_ratio(&self) -> f64 {
        if self.samples == 0 {
            0.0
        } else {
            self.present as f64 / self.samples as f64
        }
    }
    pub fn null_ratio(&self) -> f64 {
        if self.present == 0 {
            0.0
        } else {
            self.nulls as f64 / self.present as f64
        }
    }
}

/// Field statistics over a slice of documents (pure; no server needed), for at most `max_fields` fields:
/// `_id` and then the smallest names, so the same documents give the same fields in any order, each counted exactly;
/// `true` when fields were left out. Memory stays at `max_fields` names however many the documents hold.
pub fn profile_from_docs(docs: &[Document], max_fields: usize) -> (Vec<FieldStats>, bool) {
    use std::collections::{BTreeSet, HashSet};
    /// Deeper nesting is reported as a plain `Document`, not descended into.
    const MAX_DEPTH: usize = 64;
    #[derive(Default)]
    struct Acc {
        types: BTreeSet<String>,
        present: u64,
        nulls: u64,
    }
    fn walk(
        prefix: &str,
        doc: &Document,
        depth: usize,
        acc: &mut BTreeMap<(bool, String), Acc>,
        once: &mut HashSet<String>,
        max: usize,
        cut: &mut bool,
    ) {
        for (k, v) in doc.iter() {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            // full: a smaller name replaces the largest. The largest kept name only falls, so a name left
            // out (and its children, which sort after it) can never come back: kept counts are exact
            // the key sorts first, so no number of fields can push it out
            let key = (path != "_id", path.clone());
            if !acc.contains_key(&key) && acc.len() >= max {
                *cut = true;
                match acc.last_key_value() {
                    Some((last, _)) if *last > key => {
                        acc.pop_last();
                    }
                    _ => continue,
                }
            }
            let a = acc.entry(key).or_default();
            a.types.insert(bson_type_name(v));
            if once.insert(path.clone()) {
                a.present += 1;
                if matches!(v, Bson::Null) {
                    a.nulls += 1;
                }
            }
            if let Bson::Document(sub) = v {
                if depth < MAX_DEPTH {
                    walk(&path, sub, depth + 1, acc, once, max, cut);
                }
            }
        }
    }
    let mut acc: BTreeMap<(bool, String), Acc> = BTreeMap::new();
    let mut cut = false;
    for d in docs {
        walk(
            "",
            d,
            0,
            &mut acc,
            &mut HashSet::new(),
            max_fields,
            &mut cut,
        );
    }
    let stats = acc
        .into_iter()
        .map(|((_, name), a)| FieldStats {
            name,
            types: a.types.into_iter().collect(),
            present: a.present,
            nulls: a.nulls,
            samples: docs.len() as u64,
        })
        .collect();
    (stats, cut)
}

/// The value at a dotted `path` as text cut to `max_chars` characters; `None` when it is missing or null
/// (field statistics tell the two apart).
pub fn value_text(doc: &Document, path: &str, max_chars: usize) -> Option<String> {
    let mut parts = path.split('.');
    let mut v = doc.get(parts.next()?)?;
    for part in parts {
        v = match v {
            Bson::Document(d) => d.get(part)?,
            _ => return None,
        };
    }
    let text = match v {
        Bson::Null => return None,
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(x) => x.to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::ObjectId(o) => o.to_hex(),
        Bson::DateTime(t) => t.try_to_rfc3339_string().unwrap_or_else(|_| t.to_string()),
        other => other.clone().into_relaxed_extjson().to_string(),
    };
    Some(text.chars().take(max_chars).collect())
}

/// A text a sample read back (see [`value_text`]) as the value a field holding `types` stores:
/// an ObjectId from its hex, a string as itself, a number as a number (Mongo compares numbers by
/// value, whatever their width). `None` when the field holds more than one kind, a kind a text
/// cannot stand for, or a text that kind cannot read: the probe must not guess.
pub fn bson_from_text(text: &str, types: &[String]) -> Option<Bson> {
    let kinds: Vec<&str> = types
        .iter()
        .map(String::as_str)
        .filter(|t| *t != "Null")
        .collect();
    let numeric = |t: &str| matches!(t, "Int32" | "Int64" | "Double");
    match kinds.as_slice() {
        ["ObjectId"] => mongodb::bson::oid::ObjectId::parse_str(text)
            .ok()
            .map(Bson::ObjectId),
        ["String"] => Some(Bson::String(text.to_string())),
        ks if !ks.is_empty() && ks.iter().all(|t| numeric(t)) => match text.parse::<i64>() {
            Ok(n) => Some(Bson::Int64(n)),
            Err(_) => text
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .map(Bson::Double),
        },
        _ => None,
    }
}

/// What a key probe found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// How many of the values asked about the field holds; `None` when the time ran out first.
    pub found: Option<u64>,
}

fn bson_type_name(b: &Bson) -> String {
    match b {
        Bson::Document(_) => "Document".into(),
        Bson::Null => "Null".into(),
        other => format!("{:?}", other.element_type()),
    }
}

/// A bounded sample of a collection's documents.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocSample {
    pub docs: Vec<Document>,
    /// BSON bytes of the documents kept.
    pub bytes: u64,
    /// The budget that ended the read early: `"bytes"` or `"time"`.
    pub stopped: Option<&'static str>,
    /// The documents came in `_id` order, not first documents.
    pub ordered: bool,
}

/// The shortest set of paths that covers `paths`: a parent covers its children (the server refuses a
/// projection naming both).
fn covering(paths: &[&str]) -> Vec<String> {
    let mut v: Vec<&str> = paths.to_vec();
    v.sort_unstable();
    v.dedup();
    let mut out: Vec<String> = Vec::new();
    for p in v {
        if !out.iter().any(|q| {
            p.strip_prefix(q.as_str())
                .is_some_and(|r| r.starts_with('.'))
        }) {
            out.push(p.to_string());
        }
    }
    out
}

pub struct MongoConnector {
    rt: Runtime,
    #[allow(dead_code)]
    client: Client, // held for lifetime; db borrows from it
    db: mongodb::Database,
    /// Absolute time after which this connector abandons its own work.
    deadline: Option<std::time::Instant>,
}

impl MongoConnector {
    pub fn connect(uri: &str, database: &str) -> Result<Self, String> {
        Self::connect_with_timeout(uri, database, None)
    }

    /// Connect with an optional timeout (CON-005): the driver's default
    /// server selection waits 30s — `--timeout-ms` must bound it.
    pub fn connect_with_timeout(
        uri: &str,
        database: &str,
        timeout_ms: Option<u64>,
    ) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| format!("tokio runtime: {}", e))?;
        // Client construction needs a tokio reactor context (mongodb 3.8) —
        // parse + with_options stay inside block_on.
        let (client, db) = rt.block_on(async {
            let mut opts = mongodb::options::ClientOptions::parse(uri)
                .await
                .map_err(|e| format!("MongoDB connection failed: {}", e))?;
            if let Some(ms) = timeout_ms {
                opts.server_selection_timeout = Some(std::time::Duration::from_millis(ms));
            }
            let client = Client::with_options(opts)
                .map_err(|e| format!("MongoDB connection failed: {}", e))?;
            let db = client.database(database);
            Ok::<_, String>((client, db))
        })?;
        Ok(MongoConnector {
            rt,
            client,
            db,
            deadline: None,
        })
    }

    /// Give every operation of this connector until `d` from now; later ones fail
    /// with "timed out" and the in-flight future is dropped, so the caller's thread
    /// returns instead of waiting on an unresponsive server.
    pub fn with_deadline(mut self, d: std::time::Duration) -> Self {
        self.deadline = Some(std::time::Instant::now() + d);
        self
    }

    fn block<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let Some(deadline) = self.deadline else {
            return self.rt.block_on(fut);
        };
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        // the timer must be created inside the runtime, hence the async block
        self.rt
            .block_on(async { tokio::time::timeout(left, fut).await })
            .unwrap_or_else(|_| Err("timed out".to_string()))
    }

    pub fn list_collections(&self) -> Result<Vec<String>, String> {
        self.block(async {
            self.db
                .list_collection_names()
                .await
                .map_err(|e| format!("list collections: {}", e))
        })
    }

    pub fn introspect_collection(&self, name: &str) -> Result<CollectionSchema, String> {
        self.block(async {
            let coll = self.db.collection::<Document>(name);
            let count = coll
                .count_documents(doc! {})
                .await
                .map_err(|e| format!("count {}: {}", name, e))?;
            let mut props: Vec<String> = Vec::new();
            let opts = mongodb::options::FindOptions::builder().limit(100).build();
            let mut cursor = coll
                .find(doc! {})
                .with_options(opts)
                .await
                .map_err(|e| format!("sample {}: {}", name, e))?;
            use futures_util::StreamExt;
            while let Some(Ok(d)) = cursor.next().await {
                collect_keys("", &d, &mut props);
            }
            props.sort();
            props.dedup();
            Ok(CollectionSchema {
                name: name.to_string(),
                document_count: count,
                properties: props,
            })
        })
        .map_err(|e: String| e)
    }

    /// Field statistics from a random `$sample` of up to `sample_limit` documents.
    pub fn introspect_collection_sampled(
        &self,
        name: &str,
        sample_limit: u32,
        max_fields: usize,
    ) -> Result<(Vec<FieldStats>, bool), String> {
        let docs: Vec<Document> = self.block(async {
            use futures_util::StreamExt;
            let coll = self.db.collection::<Document>(name);
            let mut cursor = coll
                .aggregate(vec![
                    doc! { "$sample": { "size": sample_limit.clamp(1, 10_000) as i64 } },
                ])
                .await
                .map_err(|e| format!("sample {name}: {e}"))?;
            let mut out = Vec::new();
            while let Some(d) = cursor.next().await {
                out.push(d.map_err(|e| format!("sample {name}: {e}"))?);
            }
            Ok::<_, String>(out)
        })?;
        Ok(profile_from_docs(&docs, max_fields))
    }

    /// At most `limit` documents of `name` (in `_id` order when `by_id`, else first documents), with the
    /// `exclude` paths projected away on the server so they never reach this process. `maxTimeMS` bounds
    /// the server's time; the cursor fetches small batches and never keeps more than `max_bytes` of BSON (a document that would
    /// pass it ends the read).
    /// Either budget gives a partial sample, not an error.
    /// How many of `values` the field `field` of collection `name` holds, as Mongo compares them:
    /// the distinct field values `$in` finds. Two values Mongo compares equal would be found once,
    /// so they fail the probe; so does a field name that is not a plain path. `maxTimeMS` bounds the
    /// time; a spent budget is `found: None`, never a count.
    pub fn count_present(
        &self,
        name: &str,
        field: &str,
        values: &[Bson],
        max_ms: u64,
    ) -> Result<Probe, String> {
        use futures_util::StreamExt;
        const MAX_TIME_MS_EXPIRED: i32 = 50;
        if field.is_empty() || field.starts_with('$') || field.split('.').any(str::is_empty) {
            return Err(format!("probe {name}: not a field path"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for v in values {
            let same = match v {
                Bson::Int32(n) => format!("n:{}", f64::from(*n)),
                Bson::Int64(n) => format!("n:{}", *n as f64),
                Bson::Double(x) => format!("n:{x}"),
                other => format!("v:{}", other.clone().into_canonical_extjson()),
            };
            if !seen.insert(same) {
                return Err(format!("probe {name}: two values Mongo compares equal"));
            }
        }
        let opts = mongodb::options::AggregateOptions::builder()
            .max_time(std::time::Duration::from_millis(max_ms.max(1)))
            .build();
        let timed_out = |e: &mongodb::error::Error| matches!(&*e.kind, mongodb::error::ErrorKind::Command(c) if c.code == MAX_TIME_MS_EXPIRED);
        let pipeline = vec![
            doc! { "$match": { field: { "$in": values.to_vec() } } },
            doc! { "$group": { "_id": format!("${field}") } },
            doc! { "$count": "n" },
        ];
        self.block(async {
            use mongodb::results::CollectionType;
            let mut specs = self
                .db
                .list_collections()
                .filter(doc! { "name": name })
                .await
                .map_err(|e| format!("probe {name}: {e}"))?;
            match specs.next().await {
                Some(Ok(spec))
                    if matches!(
                        spec.collection_type,
                        CollectionType::Collection | CollectionType::Timeseries
                    ) => {}
                Some(Ok(_)) => return Err(format!("probe {name}: not a stored collection")),
                Some(Err(e)) => return Err(format!("probe {name}: {e}")),
                None => return Err(format!("probe {name}: no such collection")),
            }
            if values.is_empty() {
                return Ok(Probe { found: Some(0) });
            }
            let coll = self.db.collection::<Document>(name);
            let mut cursor = match coll.aggregate(pipeline).with_options(opts).await {
                Ok(c) => c,
                Err(e) if timed_out(&e) => return Ok(Probe { found: None }),
                Err(e) => return Err(format!("probe {name}: {e}")),
            };
            let n = match cursor.next().await {
                None => 0,
                Some(Ok(d)) => match d.get("n") {
                    Some(Bson::Int32(n)) => u64::try_from(*n).unwrap_or(0),
                    Some(Bson::Int64(n)) => u64::try_from(*n).unwrap_or(0),
                    _ => return Err(format!("probe {name}: unexpected reply")),
                },
                Some(Err(e)) if timed_out(&e) => return Ok(Probe { found: None }),
                Some(Err(e)) => return Err(format!("probe {name}: {e}")),
            };
            Ok(Probe { found: Some(n) })
        })
    }

    pub fn sample_docs(
        &self,
        name: &str,
        exclude: &[&str],
        by_id: bool,
        limit: u64,
        max_bytes: u64,
        max_ms: u64,
    ) -> Result<DocSample, String> {
        use futures_util::StreamExt;
        const MAX_TIME_MS_EXPIRED: i32 = 50;
        let mut pipeline = Vec::new();
        if by_id {
            pipeline.push(doc! { "$sort": { "_id": 1 } });
        }
        pipeline.push(doc! { "$limit": i64::try_from(limit).unwrap_or(i64::MAX).max(1) });
        let hidden = covering(exclude);
        if !hidden.is_empty() {
            let mut p = Document::new();
            for h in hidden {
                p.insert(h, 0);
            }
            pipeline.push(doc! { "$project": p });
        }
        let opts = mongodb::options::AggregateOptions::builder()
            .max_time(std::time::Duration::from_millis(max_ms.max(1)))
            .batch_size(64)
            .build();
        let timed_out = |e: &mongodb::error::Error| matches!(&*e.kind, mongodb::error::ErrorKind::Command(c) if c.code == MAX_TIME_MS_EXPIRED);
        // the catalog call and every cursor step share the one budget, as the server's maxTimeMS does
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(max_ms);
        self.block(async {
            use mongodb::results::CollectionType;
            let time_stop = || DocSample {
                ordered: by_id,
                stopped: Some("time"),
                ..Default::default()
            };
            // only stored documents: a view runs a pipeline of its own
            let lookup = async {
                let mut specs = self
                    .db
                    .list_collections()
                    .filter(doc! { "name": name })
                    .await?;
                specs.next().await.transpose()
            };
            let spec = match tokio::time::timeout_at(deadline, lookup).await {
                Err(_) => return Ok(time_stop()),
                Ok(Err(e)) if timed_out(&e) => return Ok(time_stop()),
                Ok(r) => r,
            };
            match spec {
                Ok(Some(spec))
                    if matches!(
                        spec.collection_type,
                        CollectionType::Collection | CollectionType::Timeseries
                    ) => {}
                Ok(Some(_)) => return Err(format!("sample {name}: not a stored collection")),
                Err(e) => return Err(format!("sample {name}: {e}")),
                Ok(None) => return Err(format!("sample {name}: no such collection")),
            }
            let coll = self.db.collection::<Document>(name);
            let mut s = DocSample {
                ordered: by_id,
                ..Default::default()
            };
            let mut cursor = match coll.aggregate(pipeline).with_options(opts).await {
                // measured as the server sent it: only a document that is kept is decoded
                Ok(c) => c.with_type::<mongodb::bson::RawDocumentBuf>(),
                Err(e) if timed_out(&e) => {
                    s.stopped = Some("time");
                    return Ok(s);
                }
                Err(e) => return Err(format!("sample {name}: {e}")),
            };
            loop {
                let Ok(next) = tokio::time::timeout_at(deadline, cursor.next()).await else {
                    s.stopped = Some("time");
                    break;
                };
                let Some(d) = next else { break };
                let d = match d {
                    Ok(d) => d,
                    Err(e) if timed_out(&e) => {
                        s.stopped = Some("time");
                        break;
                    }
                    Err(e) => return Err(format!("sample {name}: {e}")),
                };
                // a document is kept whole or not at all: one that would pass the budget ends the read
                let size = d.as_bytes().len() as u64;
                if s.bytes.saturating_add(size) > max_bytes {
                    s.stopped = Some("bytes");
                    break;
                }
                s.bytes += size;
                s.docs
                    .push(d.to_document().map_err(|e| format!("sample {name}: {e}"))?);
            }
            Ok(s)
        })
    }

    pub fn introspect_all(&self) -> Result<Vec<CollectionSchema>, String> {
        let names = self.list_collections()?;
        let mut schemas = Vec::new();
        for n in &names {
            schemas.push(self.introspect_collection(n)?);
        }
        Ok(schemas)
    }

    pub fn import_collection(
        &self,
        schema: &CollectionSchema,
        tenant: Option<&str>,
    ) -> Result<Vec<KnowledgeObject>, String> {
        self.import_collection_limited(schema, tenant, u64::MAX)
            .map(|(objects, _)| objects)
    }

    /// At most `max_rows` documents; the flag says the collection had more.
    pub fn import_collection_limited(
        &self,
        schema: &CollectionSchema,
        tenant: Option<&str>,
        max_rows: u64,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        let limit = max_rows.saturating_add(1).min(i64::MAX as u64) as i64;
        self.block(async {
            let coll = self.db.collection::<Document>(&schema.name);
            let mut cursor = coll
                .find(doc! {})
                .limit(limit)
                .await
                .map_err(|e| format!("import {}: {}", schema.name, e))?;
            let (docs, truncated) = drain_documents(&mut cursor, &schema.name, max_rows).await?;
            let mut objects = Vec::with_capacity(docs.len());
            for doc in &docs {
                let (props, koid) = document_to_ko(doc, &schema.name);
                objects.push(KnowledgeObject {
                    koid,
                    version: 0,
                    commit_ts: 0,
                    metadata: Metadata {
                        type_name: schema.name.clone(),
                        tenant: tenant.map(String::from),
                        schema_version: 1,
                        tags: vec!["imported".into(), "source:mongodb".into()],
                    },
                    properties: props,
                    semantic: None,
                    relationships: vec![],
                    event_refs: vec![],
                    security: SecurityDescriptor {
                        // Must equal the runner subject "mongo-importer" —
                        // a mismatch makes every commit ACCESS_DENIED and
                        // the whole import a silent no-op (item 2 lesson).
                        owner: "mongo-importer".into(),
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
            Ok((objects, truncated))
        })
        .map_err(|e: String| e)
    }

    /// Execute a parameterized, read-only federated query against a MongoDB collection
    /// without importing documents into the kernel (P1-1). Validates every field path
    /// (rejecting `$`-prefixed operator injection and empty segments), builds typed BSON
    /// filter/sort/projection documents, and caps rows at `limit`.
    #[allow(clippy::too_many_arguments)]
    pub fn query_collection_federated(
        &self,
        collection: &str,
        physical_type: &str,
        columns: Option<&[String]>,
        predicates: &[aikoql_kernel::ir::Predicate],
        sort: &[aikoql_kernel::ir::SortKey],
        limit: u64,
        offset: u64,
        tenant: Option<&str>,
    ) -> Result<(Vec<KnowledgeObject>, bool), String> {
        use aikoql_kernel::ir::{PredOp, Predicate};
        use futures_util::StreamExt;
        fn valid_path(field: &str) -> Result<(), String> {
            if field.is_empty()
                || field.contains('\0')
                || field
                    .split('.')
                    .any(|seg| seg.is_empty() || seg.starts_with('$'))
            {
                return Err(format!(
                    "federated pushdown: invalid MongoDB field path '{field}'"
                ));
            }
            Ok(())
        }
        fn value_to_bson(v: &Value) -> Result<Bson, String> {
            match v {
                Value::Null => Ok(Bson::Null),
                Value::Bool(b) => Ok(Bson::Boolean(*b)),
                Value::Int(i) => Ok(Bson::Int64(*i)),
                Value::Float(f) if f.is_finite() => Ok(Bson::Double(*f)),
                Value::Text(s) => Ok(Bson::String(s.clone())),
                other => Err(format!(
                    "federated pushdown: unsupported MongoDB literal value kind ({})",
                    std::any::type_name_of_val(other)
                )),
            }
        }
        fn compile_pred(p: &Predicate) -> Result<Document, String> {
            match p {
                Predicate::And(a, b) => Ok(doc! {
                    "$and": [compile_pred(a)?, compile_pred(b)?]
                }),
                Predicate::Or(a, b) => Ok(doc! {
                    "$or": [compile_pred(a)?, compile_pred(b)?]
                }),
                Predicate::Cmp {
                    property,
                    op,
                    value,
                } => {
                    valid_path(property)?;
                    if matches!(value, Value::Null) {
                        return match op {
                            PredOp::Eq => Ok(doc! { property.as_str(): { "$eq": Bson::Null } }),
                            PredOp::Neq => Ok(doc! { property.as_str(): { "$ne": Bson::Null } }),
                            _ => Err(
                                "federated pushdown: unsupported ordering comparison on NULL"
                                    .into(),
                            ),
                        };
                    }
                    if matches!(op, PredOp::Neq) {
                        let b = value_to_bson(value)?;
                        return Ok(doc! {
                            "$and": [
                                { property.as_str(): { "$ne": Bson::Null } },
                                { property.as_str(): { "$ne": b } }
                            ]
                        });
                    }
                    let op_key = match op {
                        PredOp::Eq => "$eq",
                        PredOp::Neq => unreachable!(),
                        PredOp::Gt => "$gt",
                        PredOp::Lt => "$lt",
                        PredOp::Gte => "$gte",
                        PredOp::Lte => "$lte",
                    };
                    let b = value_to_bson(value)?;
                    Ok(doc! { property.as_str(): { op_key: b } })
                }
            }
        }

        let filter = if predicates.is_empty() {
            doc! {}
        } else if predicates.len() == 1 {
            compile_pred(&predicates[0])?
        } else {
            let mut parts = Vec::with_capacity(predicates.len());
            for p in predicates {
                parts.push(Bson::Document(compile_pred(p)?));
            }
            doc! { "$and": parts }
        };

        let mut sort_doc = Document::new();
        for sk in sort {
            valid_path(&sk.field)?;
            sort_doc.insert(sk.field.clone(), if sk.desc { -1i32 } else { 1i32 });
        }

        let requested_names: Option<std::collections::BTreeSet<&str>> = columns
            .filter(|l| !l.is_empty())
            .map(|l| l.iter().map(String::as_str).collect());
        let mut projection: Option<Document> = None;
        if let Some(req) = &requested_names {
            let mut pd = Document::new();
            let refs: Vec<&str> = req.iter().copied().collect();
            for f in &refs {
                valid_path(f)?;
            }
            for f in covering(&refs) {
                pd.insert(f, 1i32);
            }
            pd.insert("_id", 1i32);
            projection = Some(pd);
        }

        let fetch_limit = limit.saturating_add(1).min(i64::MAX as u64) as i64;
        self.block(async {
            // Refuse views and system collections (matching count_present / sample_docs).
            let mut meta_cur = self
                .db
                .list_collections()
                .filter(doc! { "name": collection })
                .await
                .map_err(|e| format!("federated mongodb {collection}: {e}"))?;
            let Some(Ok(spec)) = meta_cur.next().await else {
                return Err(format!(
                    "federated pushdown: collection '{collection}' not found"
                ));
            };
            if !matches!(
                spec.collection_type,
                mongodb::results::CollectionType::Collection
                    | mongodb::results::CollectionType::Timeseries
            ) {
                return Err(format!(
                    "federated pushdown: '{collection}' is not a stored collection"
                ));
            }
            let coll = self.db.collection::<Document>(collection);
            let mut find = coll.find(filter).limit(fetch_limit);
            if offset > 0 {
                find = find.skip(offset);
            }
            if !sort_doc.is_empty() {
                find = find.sort(sort_doc);
            }
            if let Some(pd) = projection {
                find = find.projection(pd);
            }
            let mut cursor = find
                .await
                .map_err(|e| format!("federated mongodb {collection}: {e}"))?;
            let (docs, truncated) = drain_documents(&mut cursor, collection, limit).await?;
            let mut objects = Vec::with_capacity(docs.len());
            for d in &docs {
                let (mut props, koid) = document_to_ko(d, physical_type);
                if let Some(req) = &requested_names {
                    props.retain(|k, _| {
                        let prefix = format!("{k}.");
                        req.iter().any(|r| *r == k || r.starts_with(&prefix))
                    });
                }
                objects.push(KnowledgeObject {
                    koid,
                    version: 0,
                    commit_ts: 0,
                    metadata: Metadata {
                        type_name: physical_type.to_string(),
                        tenant: tenant.map(String::from),
                        schema_version: 1,
                        tags: vec!["federated".into(), "source:mongodb".into()],
                    },
                    properties: props,
                    semantic: None,
                    relationships: vec![],
                    event_refs: vec![],
                    security: SecurityDescriptor {
                        owner: "mongo-federated".into(),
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
            Ok((objects, truncated))
        })
        .map_err(|e: String| e)
    }
}

// ---------------------------------------------------------------------------
// BSON → Aikoql Value
// ---------------------------------------------------------------------------

/// Every document of a cursor, at most `max_rows`; the flag says there were more.
/// A cursor error (killed cursor, dropped connection, bad BSON) FAILS the import:
/// ending the loop at the first `Err` would report a partial copy as complete.
async fn drain_documents<S, E>(
    mut stream: S,
    collection: &str,
    max_rows: u64,
) -> Result<(Vec<Document>, bool), String>
where
    S: futures_util::Stream<Item = Result<Document, E>> + Unpin,
    E: std::fmt::Display,
{
    use futures_util::StreamExt;
    let mut docs = Vec::new();
    while let Some(item) = stream.next().await {
        docs.push(item.map_err(|e| format!("import {collection}: {e}"))?);
        if docs.len() as u64 > max_rows {
            break;
        }
    }
    let truncated = docs.len() as u64 > max_rows;
    docs.truncate(usize::try_from(max_rows).unwrap_or(usize::MAX));
    Ok((docs, truncated))
}

fn document_to_ko(doc: &Document, collection: &str) -> (PropertyMap, KOID) {
    let mut props = PropertyMap::new();
    let mut id_str: Option<String> = None;
    for (key, value) in doc.iter() {
        if key == "_id" {
            id_str = Some(bson_id_to_string(value));
        }
        // `_id` stays a property too: the source identity must be readable
        // from the object, not only recoverable through the KOID hash.
        props.insert(key.clone(), bson_to_value(value));
    }
    // ponytail: the fallback key is non-deterministic across re-imports, but
    // it cannot occur in practice — MongoDB always assigns _id on insert.
    let pk = vec![id_str.unwrap_or_else(|| format!("{}:{}", collection, props.len()))];
    (props, deterministic_koid(collection, &pk))
}

fn bson_to_value(bson: &Bson) -> Value {
    match bson {
        Bson::Double(f) => Value::Float(*f),
        Bson::String(s) => Value::Text(s.clone()),
        Bson::Array(arr) => Value::List(arr.iter().map(bson_to_value).collect()),
        Bson::Document(doc) => {
            let mut m = BTreeMap::new();
            for (k, v) in doc.iter() {
                m.insert(k.clone(), bson_to_value(v));
            }
            Value::Map(m)
        }
        Bson::Boolean(b) => Value::Bool(*b),
        Bson::Null => Value::Null,
        Bson::Int32(i) => Value::Int(*i as i64),
        Bson::Int64(i) => Value::Int(*i),
        Bson::Binary(bin) => Value::Bytes(bin.bytes.clone()),
        Bson::ObjectId(oid) => Value::Text(oid.to_hex()),
        Bson::DateTime(dt) => Value::Text(
            dt.try_to_rfc3339_string()
                .unwrap_or_else(|_| dt.timestamp_millis().to_string()),
        ),
        Bson::Decimal128(d) => Value::Text(d.to_string()),
        Bson::Timestamp(t) => Value::Map(BTreeMap::from([
            ("t".to_string(), Value::Int(i64::from(t.time))),
            ("i".to_string(), Value::Int(i64::from(t.increment))),
        ])),
        Bson::RegularExpression(re) => Value::Text(format!("/{}/{}", re.pattern, re.options)),
        Bson::Symbol(s) | Bson::JavaScriptCode(s) => Value::Text(s.clone()),
        // remaining exotic types (MinKey, MaxKey, Undefined, DBPointer, scoped
        // JS): their canonical extended-JSON text, never the Rust Debug form
        other => Value::Text(other.clone().into_canonical_extjson().to_string()),
    }
}

fn bson_id_to_string(bson: &Bson) -> String {
    match bson {
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::String(s) => s.clone(),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        other => format!("{:?}", other),
    }
}

fn collect_keys(prefix: &str, doc: &Document, keys: &mut Vec<String>) {
    for (k, v) in doc.iter() {
        let fk = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{}.{}", prefix, k)
        };
        keys.push(fk.clone());
        if let Bson::Document(sub) = v {
            collect_keys(&fk, sub, keys);
        }
    }
}

fn deterministic_koid(table: &str, parts: &[String]) -> KOID {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in table.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= 0x3a;
    hash = hash.wrapping_mul(0x100000001b3);
    for p in parts {
        for b in p.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0x2f;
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
    fn value_text_reads_dotted_paths_and_tells_nothing_from_null() {
        let d = doc! {"a": {"b": 1.5, "n": Bson::Null}, "s": "é漢字", "x": [1, 2], "i": 7i64};
        assert_eq!(value_text(&d, "a.b", 64).as_deref(), Some("1.5"));
        assert_eq!(value_text(&d, "a.n", 64), None);
        assert_eq!(value_text(&d, "a.missing", 64), None);
        assert_eq!(value_text(&d, "s.deeper", 64), None);
        assert_eq!(
            value_text(&d, "s", 2).as_deref(),
            Some("é漢"),
            "cut by characters"
        );
        assert_eq!(value_text(&d, "x", 64).as_deref(), Some("[1,2]"));
        assert_eq!(
            value_text(&d, "a", 64).as_deref(),
            Some(r#"{"b":1.5,"n":null}"#)
        );
        assert_eq!(value_text(&d, "i", 64).as_deref(), Some("7"));
    }

    #[test]
    fn an_operation_that_never_returns_fails_at_the_deadline() {
        let c = MongoConnector::connect_with_timeout("mongodb://127.0.0.1:1", "d", Some(500))
            .unwrap()
            .with_deadline(std::time::Duration::from_millis(300));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r: Result<(), String> = c.block(std::future::pending());
            let _ = tx.send(r);
        });
        let r = rx.recv_timeout(std::time::Duration::from_secs(5));
        let err = r
            .expect("still blocked 5s after a 300ms deadline")
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }

    #[test]
    fn a_connector_without_a_deadline_is_unbounded_by_it() {
        let c =
            MongoConnector::connect_with_timeout("mongodb://127.0.0.1:1", "d", Some(500)).unwrap();
        let r: Result<u8, String> = c.block(async { Ok(7) });
        assert_eq!(r, Ok(7));
    }

    #[test]
    fn bson_scalars_to_value() {
        assert_eq!(bson_to_value(&Bson::Int32(42)), Value::Int(42));
        assert_eq!(
            bson_to_value(&Bson::Double(std::f64::consts::PI)),
            Value::Float(std::f64::consts::PI)
        );
        assert_eq!(
            bson_to_value(&Bson::String("hi".into())),
            Value::Text("hi".into())
        );
        assert_eq!(bson_to_value(&Bson::Boolean(true)), Value::Bool(true));
        assert_eq!(bson_to_value(&Bson::Null), Value::Null);
    }

    #[test]
    fn bson_array_to_value() {
        let arr = Bson::Array(vec![Bson::Int32(1), Bson::String("x".into())]);
        match bson_to_value(&arr) {
            Value::List(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0], Value::Int(1));
            }
            other => panic!("expected List, got {:?}", other),
        }
    }

    #[test]
    fn bson_document_to_map() {
        let doc = Bson::Document(doc! { "k": "v", "n": 1 });
        match bson_to_value(&doc) {
            Value::Map(m) => {
                assert_eq!(m.get("k"), Some(&Value::Text("v".into())));
            }
            other => panic!("expected Map, got {:?}", other),
        }
    }

    #[test]
    fn bson_objectid_to_hex() {
        let oid = mongodb::bson::oid::ObjectId::new();
        let hex = oid.to_hex();
        assert_eq!(bson_to_value(&Bson::ObjectId(oid)), Value::Text(hex));
    }

    #[test]
    fn bson_decimal_dates_timestamps_and_regex_are_readable_values() {
        use mongodb::bson::{DateTime, Decimal128, Regex, Timestamp};
        let dec: Decimal128 = "12345.6789".parse().unwrap();
        assert_eq!(
            bson_to_value(&Bson::Decimal128(dec)),
            Value::Text("12345.6789".into())
        );
        let dt = DateTime::parse_rfc3339_str("2026-01-02T03:04:05Z").unwrap();
        assert_eq!(
            bson_to_value(&Bson::DateTime(dt)),
            Value::Text("2026-01-02T03:04:05Z".into())
        );
        let ts = Bson::Timestamp(Timestamp {
            time: 1,
            increment: 2,
        });
        assert_eq!(
            bson_to_value(&ts),
            Value::Map(BTreeMap::from([
                ("t".to_string(), Value::Int(1)),
                ("i".to_string(), Value::Int(2)),
            ]))
        );
        let re = Bson::RegularExpression(Regex {
            pattern: "^a".into(),
            options: "i".into(),
        });
        assert_eq!(bson_to_value(&re), Value::Text("/^a/i".into()));
        // nothing is ever rendered with the Rust Debug form
        for b in [
            Bson::MinKey,
            Bson::MaxKey,
            Bson::Undefined,
            Bson::Symbol("s".into()),
        ] {
            let v = bson_to_value(&b);
            assert!(!format!("{v:?}").contains("Symbol("), "{b:?} -> {v:?}");
        }
    }

    #[test]
    fn the_source_id_is_kept_as_a_property() {
        let (props, _) = document_to_ko(&doc! { "_id": 7_i32, "a": 1 }, "c");
        assert_eq!(props.get("_id"), Some(&Value::Int(7)));
        let oid = mongodb::bson::oid::ObjectId::new();
        let (props, _) = document_to_ko(&doc! { "_id": oid, "a": 1 }, "c");
        assert_eq!(props.get("_id"), Some(&Value::Text(oid.to_hex())));
    }

    #[test]
    fn a_cursor_error_fails_the_import_instead_of_ending_it_quietly() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let items: Vec<Result<Document, String>> = vec![
            Ok(doc! { "_id": 1 }),
            Err("cursor killed".into()),
            Ok(doc! { "_id": 2 }),
        ];
        let err = rt
            .block_on(drain_documents(
                futures_util::stream::iter(items),
                "c",
                u64::MAX,
            ))
            .unwrap_err();
        assert!(err.contains("cursor killed") && err.contains("c"), "{err}");
        let ok: Vec<Result<Document, String>> = vec![Ok(doc! { "_id": 1 }), Ok(doc! { "_id": 2 })];
        let (docs, truncated) = rt
            .block_on(drain_documents(futures_util::stream::iter(ok), "c", 1))
            .unwrap();
        assert_eq!(
            (docs.len(), truncated),
            (1, true),
            "the cap is reported, not an error"
        );
    }

    #[test]
    fn deterministic_koid_consistent() {
        assert_eq!(
            deterministic_koid("c", &["x".into()]),
            deterministic_koid("c", &["x".into()])
        );
    }

    #[test]
    fn collect_keys_flattens_nested() {
        let doc = doc! { "name": "A", "addr": { "city": "B" } };
        let mut keys = Vec::new();
        collect_keys("", &doc, &mut keys);
        assert!(keys.contains(&"name".into()));
        assert!(keys.contains(&"addr.city".into()));
    }

    #[test]
    fn a_field_cap_keeps_the_smallest_names_with_exact_counts_in_any_document_order() {
        // 3000 fields spread over documents, some nested; names are zero-padded so text order is number order
        let mut docs: Vec<Document> = (0..30)
            .map(|d| {
                let mut doc = Document::new();
                for i in (d * 100)..(d * 100 + 100) {
                    doc.insert(format!("k{i:05}"), i as i64);
                }
                doc.insert("k00000", Bson::Null); // in every document
                doc.insert("a", doc! { "z": 1, "b": d as i64 });
                doc
            })
            .collect();
        let (all, cut) = profile_from_docs(&docs, usize::MAX);
        assert!(!cut);
        assert_eq!(all.len(), 3_003);
        let (kept, cut) = profile_from_docs(&docs, 1_000);
        assert!(cut);
        let names: Vec<&str> = kept.iter().map(|f| f.name.as_str()).collect();
        let want: Vec<&str> = all.iter().take(1_000).map(|f| f.name.as_str()).collect();
        assert_eq!(names, want, "the 1000 smallest names");
        assert_eq!(&kept[..], &all[..1_000], "counts of what is kept are exact");
        let k0 = kept.iter().find(|f| f.name == "k00000").unwrap();
        assert_eq!((k0.present, k0.nulls, k0.samples), (30, 30, 30));
        docs.reverse();
        assert_eq!(
            profile_from_docs(&docs, 1_000),
            (kept, true),
            "order does not matter"
        );
        // the key is kept whatever sorts before it
        let caps: Vec<Document> = vec![{
            let mut d = doc! { "_id": 1 };
            for i in 0..50 {
                d.insert(format!("A{i:02}"), 1);
            }
            d
        }];
        let (k, _) = profile_from_docs(&caps, 10);
        assert_eq!(k[0].name, "_id");
        assert_eq!(k.len(), 10);
        // exactly at the cap is not a cut; a cap of none keeps nothing
        assert!(!profile_from_docs(&docs, 3_003).1);
        assert_eq!(profile_from_docs(&docs, 0), (Vec::new(), true));
    }

    #[test]
    fn seeded_fuzz_of_the_field_cap_matches_a_whole_walk_cut_afterwards() {
        // xorshift: no dependency, the same cases every run
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..1_000 {
            let docs: Vec<Document> = (0..next(6))
                .map(|_| {
                    let mut d = Document::new();
                    for _ in 0..next(12) {
                        let k = ["_id", "A", "b", "c", "_x", "1", "é"][next(7) as usize]
                            .to_string()
                            + &next(4).to_string();
                        let v = match next(3) {
                            0 => Bson::Null,
                            1 => Bson::Int64(1),
                            _ => Bson::Document(doc! { "z": next(2) as i64, "a": Bson::Null }),
                        };
                        d.insert(if next(5) == 0 { "_id".to_string() } else { k }, v);
                    }
                    d
                })
                .collect();
            let (all, _) = profile_from_docs(&docs, usize::MAX);
            let max = next(all.len() as u64 + 2) as usize;
            let (kept, cut) = profile_from_docs(&docs, max);
            assert_eq!(cut, all.len() > max);
            assert_eq!(&kept[..], &all[..max.min(all.len())]);
            if max > 0 && all.iter().any(|f| f.name == "_id") {
                assert_eq!(kept[0].name, "_id");
            }
        }
    }

    #[test]
    fn profile_reports_types_presence_and_nulls() {
        let docs = vec![
            doc! { "_id": 1, "age": 30, "name": "a", "addr": { "city": "X" } },
            doc! { "_id": 2, "age": Bson::Null, "name": "b" },
            doc! { "_id": 3, "age": "unknown", "addr": { "city": "Y" } },
            doc! { "_id": 4 },
        ];
        let (stats, _) = profile_from_docs(&docs, usize::MAX);
        let get = |n: &str| {
            stats
                .iter()
                .find(|s| s.name == n)
                .unwrap_or_else(|| panic!("no {n}: {stats:?}"))
        };
        let age = get("age");
        assert_eq!(age.types, ["Int32", "Null", "String"]);
        assert_eq!((age.present, age.nulls, age.samples), (3, 1, 4));
        assert!((age.presence_ratio() - 0.75).abs() < 1e-9);
        assert!((age.null_ratio() - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(get("name").types, ["String"]);
        assert_eq!(get("addr.city").present, 2);
        assert_eq!(get("addr").types, ["Document"]);
        assert_eq!(get("_id").presence_ratio(), 1.0);
        assert!(profile_from_docs(&[], usize::MAX).0.is_empty());
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn fuzz_iters() -> u64 {
        std::env::var("AIKOQL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000)
    }

    fn random_bson(r: &mut Rng, depth: u32) -> Bson {
        match r.next() % if depth > 5 { 6 } else { 8 } {
            0 => Bson::Null,
            1 => Bson::Int32(r.next() as i32),
            2 => Bson::Int64(r.next() as i64),
            3 => Bson::Double(
                *[f64::NAN, f64::INFINITY, -0.0, 1.5]
                    .get((r.next() % 4) as usize)
                    .unwrap_or(&0.0),
            ),
            4 => Bson::String(["", "a\u{0}b", "💥", "x.y"][(r.next() % 4) as usize].to_string()),
            5 => Bson::Boolean(r.next().is_multiple_of(2)),
            6 => Bson::Array(
                (0..r.next() % 3)
                    .map(|_| random_bson(r, depth + 1))
                    .collect(),
            ),
            _ => Bson::Document(random_doc(r, depth + 1)),
        }
    }

    fn random_doc(r: &mut Rng, depth: u32) -> Document {
        let mut d = Document::new();
        for _ in 0..r.next() % 5 {
            let key = ["a", "b", "c", "x.y", "", "k$", "ü"][(r.next() % 7) as usize];
            d.insert(key, random_bson(r, depth));
        }
        d
    }

    #[test]
    fn profile_fuzz_keeps_its_invariants() {
        for seed in 1..=fuzz_iters() {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let docs: Vec<Document> = (0..r.next() % 8).map(|_| random_doc(&mut r, 0)).collect();
            let (stats, _) = profile_from_docs(&docs, usize::MAX); // must not panic
            for s in &stats {
                assert_eq!(s.samples, docs.len() as u64, "seed {seed}");
                assert!(
                    s.present <= s.samples && s.nulls <= s.present,
                    "seed {seed}: {s:?}"
                );
                assert!(
                    (0.0..=1.0).contains(&s.presence_ratio())
                        && (0.0..=1.0).contains(&s.null_ratio())
                );
                assert!(
                    !s.types.is_empty() && s.types.windows(2).all(|w| w[0] < w[1]),
                    "seed {seed}: {s:?}"
                );
            }
            let mut names: Vec<&str> = stats.iter().map(|s| s.name.as_str()).collect();
            let n = names.len();
            names.sort();
            names.dedup();
            assert_eq!(n, names.len(), "seed {seed}: one entry per field");
        }
    }

    #[test]
    fn profile_survives_200_levels_of_nesting_and_bounds_the_keys() {
        let mut inner = doc! { "leaf": 1 };
        for _ in 0..200 {
            inner = doc! { "n": inner };
        }
        let (stats, _) = profile_from_docs(&[inner], usize::MAX);
        assert!(!stats.is_empty());
        assert!(
            stats.len() <= 66,
            "depth is capped, got {} fields",
            stats.len()
        );
    }
}
