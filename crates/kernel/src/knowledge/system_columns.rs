//! System, ingestion and provenance columns: plumbing, never business data (AIKOQL-005).
//!
//! The one rule every ontology discovery path applies (source drafts and suggestions, record
//! discovery runs, a profile run's link checks, and discovery from stored objects), so a loader's
//! row numbers and record hashes, and the importer's own carriers, are never proposed as class
//! properties, identity keys or links:
//!
//! - **Reserved prefix.** A physical name whose first character is ASCII `_` (U+005F) is reserved
//!   for system and ingestion columns. Exactly that character, on the physical name, before any
//!   canonicalisation (`_source_row_number` is reserved, `source_row_number` is not). A look-alike
//!   (fullwidth `＿`, a zero-width character first) is a business name. MongoDB's `_id` is the
//!   source's own identity and stays. Over stored objects the rule applies to imported objects
//!   only (tag `imported`): a property the owner wrote with `remember` is their data.
//! - **Importer-added.** On an object the aikoql importer wrote from a graph (tags `imported` and
//!   `source:neo4j`), the keys the importer adds itself: `labels` and `rel:<TYPE>`. The same names
//!   on any other object are the owner's.
//!
//! Nothing here guesses from words: a column called `source`, `hash` or `created_at` is business.
//! A reserved column the owner does want proposed is re-admitted by exact name by the operator
//! (`[sources.admit_reserved]`). What was left out is reported by name and reason, never a value.

/// The first character that marks a system or ingestion column.
pub const RESERVED_PREFIX: char = '_';

/// Why a column is not a business candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Exclusion {
    /// The physical name starts with [`RESERVED_PREFIX`].
    ReservedPrefix,
    /// The aikoql importer wrote it onto the object (graph labels, relationship properties).
    ImporterAdded,
}

impl Exclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Exclusion::ReservedPrefix => "reserved_prefix",
            Exclusion::ImporterAdded => "importer_added",
        }
    }
}

/// One column left out of discovery: where it is and why. Names only. `source` is the configured
/// source's name wherever one is known (the sources endpoints; over stored objects, the importer's
/// `src:<name>` tag) and the source kind otherwise (a CLI import, tagged `source:<kind>` only).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExcludedColumn {
    pub source: String,
    pub container: String,
    pub field: String,
    pub reason: Exclusion,
}

/// Is the physical column `name` of a `source_kind` source ("postgres", "mongodb", ...) reserved?
pub fn reserved(name: &str, source_kind: &str) -> Option<Exclusion> {
    let source_identity = source_kind == "mongodb" && name == "_id";
    (name.starts_with(RESERVED_PREFIX) && !source_identity).then_some(Exclusion::ReservedPrefix)
}

/// Did the importer add the key `name` to an object carrying `tags`?
pub fn importer_added(tags: &[String], name: &str) -> Option<Exclusion> {
    let graph_import =
        tags.iter().any(|t| t == "imported") && tags.iter().any(|t| t == "source:neo4j");
    (graph_import && (name == "labels" || name.starts_with("rel:")))
        .then_some(Exclusion::ImporterAdded)
}

/// A tag that says an importer wrote the object: `imported`, `source:<kind>`, `src:<source>`.
/// Discovery trusts them, so only the importer's path (`Kernel::remember_imported`) may set
/// them; [`provenance_checked`] enforces that on every kernel write.
pub fn is_provenance_tag(tag: &str) -> bool {
    tag == "imported" || tag.starts_with("source:") || tag.starts_with("src:")
}

/// The source-name rule, for configured source names and provenance values alike: 1-64
/// characters of `[A-Za-z0-9_-]`.
pub fn valid_source_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// One answer for every refusal: it names no tag value and no source.
const PROVENANCE_REFUSED: &str = "provenance tags are set only by an importer: `imported`, one \
     source kind and at most one source name, never changed by a later write";

/// The importer's refusal to write over an object it did not import (or cannot read): an
/// import id is computed from the source, so another writer may already hold it.
pub const IMPORT_TARGET_REFUSED: &str =
    "an import writes only objects it imported: this id holds another object";

/// The tags a write stores, or a refusal. Called where the kernel builds the stored version,
/// after the write is authorized, so a refusal never tells a caller who may not write anything
/// about the object. `importer` says the write came through `remember_imported`; `readable`
/// says the caller may read the stored version (always true for a create).
///
/// - Any other write may not add a provenance tag: a create carries none, and an update's are a
///   subset of the stored version's. The stored ones are always kept, so no write strips them.
///   A caller who may write but not read the object has its provenance tags dropped, as the
///   MCP and REST handlers do, so its answer never depends on the stored tags.
/// - The importer writes only a new object or one it imported and may read
///   ([`IMPORT_TARGET_REFUSED`]). Its tags have one shape: `imported`, exactly one
///   `source:<kind>`, at most one `src:<name>`, each value passing [`valid_source_name`]; and an
///   object that already has a source kind or name keeps it.
///
/// Provenance tags are a set: duplicates collapse and they are stored after the other tags in
/// one order (`imported`, `source:*`, `src:*`). The other tags keep the caller's order.
pub fn provenance_checked(
    tags: &[String],
    head: Option<&crate::KnowledgeObject>,
    importer: bool,
    readable: bool,
) -> crate::KResult<Vec<String>> {
    use std::collections::BTreeSet;
    let refuse = || Err(crate::KError::InvalidObject(PROVENANCE_REFUSED.into()));
    let mut asked: BTreeSet<&str> = BTreeSet::new();
    let mut stored_tags: Vec<String> = Vec::with_capacity(tags.len());
    for t in tags {
        if is_provenance_tag(t) {
            asked.insert(t);
        } else {
            stored_tags.push(t.clone());
        }
    }
    let kept: BTreeSet<&str> = head
        .into_iter()
        .flat_map(|h| &h.metadata.tags)
        .map(String::as_str)
        .filter(|t| is_provenance_tag(t))
        .collect();
    if importer {
        if head.is_some() && (!readable || !kept.contains("imported")) {
            return Err(crate::KError::InvalidObject(IMPORT_TARGET_REFUSED.into()));
        }
        let of = |set: &BTreeSet<&str>, prefix: &str| -> Vec<String> {
            set.iter()
                .filter_map(|t| t.strip_prefix(prefix))
                .map(String::from)
                .collect()
        };
        let (kinds, names) = (of(&asked, "source:"), of(&asked, "src:"));
        let shaped = asked.contains("imported")
            && kinds.len() == 1
            && names.len() <= 1
            && kinds.iter().chain(&names).all(|v| valid_source_name(v));
        let moved = ["source:", "src:"]
            .iter()
            .any(|p| !of(&kept, p).is_empty() && of(&kept, p) != of(&asked, p));
        if !shaped || moved {
            return refuse();
        }
    } else if !readable {
        asked.clear();
    } else if !asked.is_subset(&kept) {
        return refuse();
    }
    // `BTreeSet` order is the fixed order: "imported" < "source:…" < "src:…"
    let all: BTreeSet<&str> = asked.union(&kept).copied().collect();
    stored_tags.extend(all.into_iter().map(String::from));
    Ok(stored_tags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::ontology::{discover_ontology, discover_ontology_with};
    use crate::{KnowledgeObject, Metadata, SecurityDescriptor, Value, KOID};

    fn ko(ty: &str, tags: &[&str], props: &[&str]) -> KnowledgeObject {
        let mut k = KnowledgeObject::new(
            KOID::ZERO,
            Metadata {
                type_name: ty.into(),
                tenant: None,
                schema_version: 1,
                tags: tags.iter().map(|t| t.to_string()).collect(),
            },
            SecurityDescriptor {
                owner: "s".into(),
                acl: vec![],
                classification: None,
            },
        );
        for p in props {
            k.properties.insert(p.to_string(), Value::Text("v".into()));
        }
        k
    }

    #[test]
    fn a005_unreadable_or_native_targets_never_depend_on_stored_tags() {
        let tags = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let imported = ko("crm:c", &["imported", "source:postgres", "src:crm"], &[]);
        let native = ko("Note", &["mine"], &[]);
        // a writer who may not read: every guess is dropped, the stored tags stay
        for guess in [
            tags(&["src:crm"]),
            tags(&["src:other"]),
            tags(&["imported"]),
        ] {
            assert_eq!(
                provenance_checked(&guess, Some(&imported), false, false).unwrap(),
                tags(&["imported", "source:postgres", "src:crm"])
            );
        }
        // the importer writes only a new object or one it imported and may read
        let want = tags(&["imported", "source:sqlite", "src:crm"]);
        let refused = Err(crate::KError::InvalidObject(IMPORT_TARGET_REFUSED.into()));
        assert_eq!(
            provenance_checked(&want, Some(&native), true, true),
            refused
        );
        assert_eq!(
            provenance_checked(&want, Some(&imported), true, false),
            refused
        );
        assert!(provenance_checked(&want, None, true, false).is_ok());
    }

    #[test]
    fn a005_reserved_prefix_is_exactly_ascii_underscore_on_the_physical_name() {
        for name in [
            "_source_row_number",
            "_source_record_hash",
            "_",
            "__",
            "_ID",
            "_Id",
            "_x y",
        ] {
            assert_eq!(
                reserved(name, "postgres"),
                Some(Exclusion::ReservedPrefix),
                "{name:?}"
            );
        }
        // words never decide: these are business columns
        for name in [
            "source",
            "source_row_number",
            "row_number",
            "hash",
            "created_at",
            "labels",
            "rel:x",
            "id",
            "x_",
            "a_b",
            "",
            "\u{FF3F}x",  // fullwidth low line
            "\u{200B}_x", // zero-width space, then '_'
            "\u{2017}x",  // double low line
            "\u{FE4D}x",  // dashed low line
            " _x",        // a leading space
        ] {
            assert_eq!(reserved(name, "postgres"), None, "{name:?}");
        }
    }

    #[test]
    fn a005_mongodb_id_is_the_source_identity_and_only_exactly_that() {
        assert_eq!(reserved("_id", "mongodb"), None);
        for name in ["_ID", "_Id", "__id", "_id_", "_idx"] {
            assert_eq!(
                reserved(name, "mongodb"),
                Some(Exclusion::ReservedPrefix),
                "{name:?}"
            );
        }
        // `_id` of any other kind is a loader's column like any other
        for kind in [
            "postgres",
            "sqlite",
            "clickhouse",
            "neo4j",
            "native",
            "MongoDB",
            "",
        ] {
            assert_eq!(
                reserved("_id", kind),
                Some(Exclusion::ReservedPrefix),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a005_importer_added_only_on_objects_the_graph_importer_wrote() {
        let imported = ["imported".to_string(), "source:neo4j".to_string()];
        assert_eq!(
            importer_added(&imported, "labels"),
            Some(Exclusion::ImporterAdded)
        );
        assert_eq!(
            importer_added(&imported, "rel:KNOWS"),
            Some(Exclusion::ImporterAdded)
        );
        assert_eq!(importer_added(&imported, "name"), None);
        assert_eq!(importer_added(&imported, "relations"), None);
        // the owner's own `labels` / `rel:x`: not imported, or not from a graph
        for tags in [
            vec![],
            vec!["source:neo4j".to_string()],
            vec!["imported".to_string()],
            vec!["imported".to_string(), "source:postgres".to_string()],
        ] {
            assert_eq!(importer_added(&tags, "labels"), None, "{tags:?}");
            assert_eq!(importer_added(&tags, "rel:KNOWS"), None, "{tags:?}");
        }
    }

    #[test]
    fn a005_discovery_from_stored_objects_leaves_out_and_reports_plumbing() {
        let kos = vec![
            ko(
                "raw:district",
                &["imported", "source:postgres"],
                &[
                    "district_code",
                    "name",
                    "_source_row_number",
                    "_source_record_hash",
                ],
            ),
            ko(
                "Person",
                &["imported", "source:neo4j"],
                &["name", "labels", "rel:KNOWS"],
            ),
            ko(
                "events",
                &["imported", "source:mongodb"],
                &["_id", "_ts", "kind"],
            ),
            // a native object's own `labels`, `source` and `_draft` are business
            ko("Note", &[], &["labels", "source", "_draft"]),
        ];
        let (def, excluded) = discover_ontology_with(&kos, &|_, _| false);
        let pd = &def.property_defs;
        for kept in [
            "district_code",
            "name",
            "_id",
            "kind",
            "labels",
            "source",
            "_draft",
        ] {
            assert!(pd.contains_key(kept), "{kept} must stay a candidate");
        }
        for gone in [
            "_source_row_number",
            "_source_record_hash",
            "rel:KNOWS",
            "_ts",
        ] {
            assert!(!pd.contains_key(gone), "{gone} must not be a candidate");
        }
        let got: Vec<(&str, &str, &str)> = excluded
            .iter()
            .map(|e| (e.container.as_str(), e.field.as_str(), e.reason.as_str()))
            .collect();
        assert_eq!(
            got,
            // ordered by source kind, type, property
            vec![
                ("events", "_ts", "reserved_prefix"),
                ("Person", "labels", "importer_added"),
                ("Person", "rel:KNOWS", "importer_added"),
                ("raw:district", "_source_record_hash", "reserved_prefix"),
                ("raw:district", "_source_row_number", "reserved_prefix"),
            ]
        );
        let sources: Vec<&str> = excluded.iter().map(|e| e.source.as_str()).collect();
        assert_eq!(
            sources,
            ["mongodb", "neo4j", "neo4j", "postgres", "postgres"]
        );
        // the plain entry point is the same rule with nothing re-admitted
        assert_eq!(discover_ontology(&kos).property_defs, def.property_defs);
    }

    /// PR #76 review: over stored objects the `_id` exception holds only for imported MongoDB
    /// objects. An imported object of any other kind loses its `_id` like any loader column; a
    /// native object is never filtered, so the exception never applies to it (it keeps `_id`, and
    /// every other `_` property, as its owner's data), whatever `source:` tag it carries.
    #[test]
    fn a005_stored_id_is_the_identity_only_of_imported_mongodb_objects() {
        let left_out = |tags: &[&str]| {
            let (def, excluded) =
                discover_ontology_with(&[ko("T", tags, &["_id", "_x"])], &|_, _| false);
            let gone: Vec<String> = excluded.into_iter().map(|e| e.field).collect();
            assert_eq!(
                def.property_defs.contains_key("_id"),
                !gone.contains(&"_id".to_string()),
                "{tags:?}"
            );
            gone
        };
        assert_eq!(left_out(&["imported", "source:mongodb"]), ["_x"]);
        for kind in ["postgres", "sqlite", "neo4j", "clickhouse", "MongoDB"] {
            let tag = format!("source:{kind}");
            assert_eq!(left_out(&["imported", &tag]), ["_id", "_x"], "{kind}");
        }
        for tags in [&[][..], &["source:mongodb"][..], &["source:postgres"][..]] {
            assert!(left_out(tags).is_empty(), "native {tags:?}");
        }
    }

    #[test]
    fn a005_discovery_readmits_exactly_what_the_operator_names() {
        let kos = vec![ko(
            "crm:customers",
            &["imported", "source:sqlite"],
            &["_score", "_source_row_number", "name"],
        )];
        let admit = |m: &Metadata, p: &str| m.type_name == "crm:customers" && p == "_score";
        let (def, excluded) = discover_ontology_with(&kos, &admit);
        assert!(def.property_defs.contains_key("_score"));
        assert!(!def.property_defs.contains_key("_source_row_number"));
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].field, "_source_row_number");
    }

    /// A property the owner wrote with `remember` is their data, whatever its name: the prefix
    /// rule is about what a loader put into a source, so it applies to imported objects only.
    #[test]
    fn a005_native_objects_keep_their_own_underscore_properties() {
        let kos = vec![
            ko("Note", &[], &["_foo", "name"]),
            // a kind tag without `imported` is the owner's own tag, not an import
            ko("Memo", &["source:sqlite"], &["_bar"]),
            ko(
                "crm:customers",
                &["imported", "source:sqlite", "src:crm"],
                &["_source_row_number", "name"],
            ),
        ];
        let (def, excluded) = discover_ontology_with(&kos, &|_, _| false);
        for kept in ["_foo", "_bar", "name"] {
            assert!(
                def.property_defs.contains_key(kept),
                "{kept} is the owner's"
            );
        }
        assert!(!def.property_defs.contains_key("_source_row_number"));
        let fields: Vec<&str> = excluded.iter().map(|e| e.field.as_str()).collect();
        assert_eq!(fields, ["_source_row_number"]);
    }

    /// `excluded[].source` names the configured source an object was imported through (the
    /// importer's `src:<name>` tag, the instance `find_source` looks up), and falls back to the
    /// source kind only for an import with no configured source (a CLI import).
    #[test]
    fn a005_excluded_source_names_the_configured_source_else_the_kind() {
        let kos = vec![
            ko(
                "crm:customers",
                &["imported", "source:sqlite", "src:crm"],
                &["_source_row_number", "name"],
            ),
            ko("raw", &["imported", "source:postgres"], &["_load_ts", "id"]),
            ko(
                "Person",
                &["imported", "source:neo4j", "src:graph"],
                &["labels", "name"],
            ),
        ];
        let (_, excluded) = discover_ontology_with(&kos, &|_, _| false);
        let got: std::collections::BTreeSet<(&str, &str)> = excluded
            .iter()
            .map(|e| (e.container.as_str(), e.source.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("Person", "graph"),
                ("crm:customers", "crm"),
                ("raw", "postgres")
            ]
            .into_iter()
            .collect()
        );
    }

    /// Provenance tags are kernel-kept on update, like kernel-managed edges: an update (single or
    /// in a transaction) that restates no tags, or other tags, never strips `imported`,
    /// `source:*` or `src:*` from the stored version.
    #[test]
    fn a005_an_update_never_strips_provenance_tags() {
        use crate::{Kernel, ManualClock, MemoryEngine, RememberRequest, Subject};
        use std::sync::Arc;
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10_000)),
            0xA005,
        )
        .unwrap();
        let who = Subject::with_roles("importer", &["admin"]);
        let meta = |tags: &[&str]| Metadata {
            type_name: "crm:customers".into(),
            tenant: None,
            schema_version: 1,
            tags: tags.iter().map(|t| t.to_string()).collect(),
        };
        let made = k
            .remember_imported(
                RememberRequest::create(
                    who.clone(),
                    meta(&["imported", "source:sqlite", "src:crm", "theirs"]),
                ),
                &crate::ImportGrant::for_importer(),
            )
            .unwrap();
        let tags = || {
            let mut t = k.get(who.clone(), &made.koid).unwrap().metadata.tags;
            t.sort();
            t
        };
        k.remember(RememberRequest::update(who.clone(), made.koid, meta(&[])))
            .unwrap();
        assert_eq!(tags(), ["imported", "source:sqlite", "src:crm"]);
        k.remember(RememberRequest::update(
            who.clone(),
            made.koid,
            meta(&["mine"]),
        ))
        .unwrap();
        assert_eq!(tags(), ["imported", "mine", "source:sqlite", "src:crm"]);
        let mut t = k.begin_transaction(who.clone(), "a005").unwrap();
        t.stage(RememberRequest::update(who.clone(), made.koid, meta(&[])))
            .unwrap();
        t.commit().unwrap();
        assert_eq!(tags(), ["imported", "source:sqlite", "src:crm"]);
    }

    /// Seeded: hostile names (control characters, look-alikes, case variants, colliding
    /// canonical forms, very long names) never panic; a property is a candidate exactly when the
    /// rule keeps it, and every left-out one is reported once.
    #[test]
    fn a005_fuzz_discovery_matches_the_rule_and_reports_every_exclusion() {
        let alphabet: [&str; 14] = [
            "_", "a", "B", "\u{FF3F}", "\u{200B}", "\0", "\n", "rel:", "labels", "id", "é", ".",
            " ", "_id",
        ];
        let kinds = ["postgres", "mongodb", "neo4j", "sqlite"];
        let mut s: u64 = 0x5EED_A005;
        let mut next = |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        for _ in 0..400 {
            let mut kos = Vec::new();
            for t in 0..(1 + next(3)) {
                let kind = kinds[next(4) as usize];
                let imported = next(2) == 0;
                let tag = format!("source:{kind}");
                let tags: Vec<&str> = if imported {
                    vec!["imported", &tag]
                } else {
                    vec![&tag]
                };
                let props: Vec<String> = (0..next(6))
                    .map(|_| {
                        let mut n: String = (0..(1 + next(4)))
                            .map(|_| alphabet[next(alphabet.len() as u64) as usize])
                            .collect();
                        if next(20) == 0 {
                            n = n.repeat(200);
                        }
                        n
                    })
                    .collect();
                let refs: Vec<&str> = props.iter().map(String::as_str).collect();
                kos.push(ko(&format!("t{t}"), &tags, &refs));
            }
            let (def, excluded) = discover_ontology_with(&kos, &|_, _| false);
            let mut want_out = std::collections::BTreeSet::new();
            for k in &kos {
                let kind = k
                    .metadata
                    .tags
                    .iter()
                    .find_map(|t| t.strip_prefix("source:"));
                for p in k.properties.keys() {
                    let imported = k.metadata.tags.iter().any(|t| t == "imported");
                    let out = importer_added(&k.metadata.tags, p)
                        .or_else(|| reserved(p, kind.unwrap_or("native")).filter(|_| imported));
                    if let Some(r) = out {
                        want_out.insert((k.metadata.type_name.clone(), p.clone(), r));
                    }
                }
            }
            let got_out: std::collections::BTreeSet<(String, String, Exclusion)> = excluded
                .iter()
                .map(|e| (e.container.clone(), e.field.clone(), e.reason))
                .collect();
            assert_eq!(
                got_out.len(),
                excluded.len(),
                "each exclusion reported once"
            );
            assert_eq!(got_out, want_out);
            for (ty, p, _) in &want_out {
                // a name left out of one type may be another type's business column
                let elsewhere = kos.iter().any(|k| {
                    &k.metadata.type_name != ty
                        && k.properties.contains_key(p)
                        && !want_out
                            .iter()
                            .any(|(t2, p2, _)| t2 == &k.metadata.type_name && p2 == p)
                });
                if !elsewhere {
                    assert!(!def.property_defs.contains_key(p), "{p:?} leaked");
                }
            }
        }
    }
}
