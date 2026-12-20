//! Authenticated REST boundary for ontology interchange.
//! The ingestion adapters remain proposal-only; no import can save an ontology.

use aikoql_ingestion::interchange::{
    self, catalog, dbt, graph, odcs, ossie, Error, ErrorKind, Format,
};
use aikoql_ingestion::proposal_adapters::Proposed;
use aikoql_kernel::knowledge::definitions::SemanticRef;
use aikoql_kernel::knowledge::kom::Value as KernelValue;
use aikoql_kernel::knowledge::proposal::{
    Basis, EvidenceDef, EvidenceKind, ProposalDef, ProposalKind, RunDef, SourceRef,
};
use aikoql_kernel::{KError, Kernel, KnowledgeContext, KnowledgeObject, Subject, KOID};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

struct ImportSourceIndex<'a> {
    by_class: BTreeMap<&'a str, Vec<&'a SourceRef>>,
    property_classes: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

struct ExpandedProposalBudget {
    used: usize,
}

impl ExpandedProposalBudget {
    fn charge(&mut self, bytes: usize) -> Result<(), (u16, Value)> {
        self.used = self.used.saturating_add(bytes);
        if self.used > interchange::MAX_OUTPUT_BYTES {
            return Err(failure(
                &Error {
                    kind: ErrorKind::TooLarge,
                    code: "INTERCHANGE_PROPOSAL_TOO_LARGE",
                    message: "expanded import proposal references exceed output limit",
                },
                None,
            ));
        }
        Ok(())
    }

    fn source_ref(&mut self, source: &SourceRef) -> Result<(), (u16, Value)> {
        self.charge(
            source
                .source
                .len()
                .saturating_add(source.container.as_ref().map_or(0, String::len))
                .saturating_add(source.snapshot.as_ref().map_or(0, String::len)),
        )
    }
}

impl<'a> ImportSourceIndex<'a> {
    fn new(definition: &'a aikoql_kernel::OntologyDef, sources: &'a [SourceRef]) -> Self {
        let mut by_class = BTreeMap::<&str, Vec<&SourceRef>>::new();
        for (mapping, source) in definition.mappings.iter().zip(sources) {
            by_class
                .entry(mapping.class.as_str())
                .or_default()
                .push(source);
        }
        let mut property_classes = BTreeMap::<&str, BTreeSet<&str>>::new();
        for class in definition.classes.values() {
            for property in &class.properties {
                property_classes
                    .entry(property)
                    .or_default()
                    .insert(&class.name);
            }
        }
        Self {
            by_class,
            property_classes,
        }
    }
}

fn candidate_sources(
    definition: &aikoql_kernel::OntologyDef,
    sources: &[SourceRef],
    source_index: &ImportSourceIndex<'_>,
    section: &str,
    index: usize,
    candidate: &KernelValue,
    budget: &mut ExpandedProposalBudget,
) -> Result<Vec<SourceRef>, (u16, Value)> {
    if section == "mappings" {
        if let Some(source) = sources.get(index) {
            budget.source_ref(source)?;
            budget.source_ref(source)?; // the proposal and its evidence each retain a copy
        }
        return Ok(sources.get(index).cloned().into_iter().collect());
    }
    if section == "crosswalks" {
        let KernelValue::Map(pair) = candidate else {
            return Ok(Vec::new());
        };
        let mut refs = BTreeMap::new();
        for side in ["a", "b"] {
            let Some(KernelValue::Map(endpoint)) = pair.get(side) else {
                continue;
            };
            let (Some(KernelValue::Text(source)), Some(KernelValue::Text(container))) =
                (endpoint.get("source"), endpoint.get("container"))
            else {
                continue;
            };
            let snapshot = sources
                .first()
                .and_then(|reference| reference.snapshot.as_ref());
            budget.charge(
                source
                    .len()
                    .saturating_add(container.len())
                    .saturating_add(snapshot.map_or(0, String::len)),
            )?;
            refs.insert(
                (source.clone(), container.clone()),
                SourceRef {
                    source: source.clone(),
                    container: Some(container.clone()),
                    snapshot: sources
                        .first()
                        .and_then(|reference| reference.snapshot.clone()),
                    ..SourceRef::default()
                },
            );
        }
        if let Some(source) = refs.values().next() {
            budget.source_ref(source)?;
        }
        return Ok(refs.into_values().collect());
    }
    let name = match candidate {
        KernelValue::Map(map) => match map.get("name") {
            Some(KernelValue::Text(name)) => Some(name.as_str()),
            _ => None,
        },
        _ => None,
    };
    let mut classes = BTreeSet::new();
    match section {
        "classes" => {
            if let Some(name) = name {
                classes.insert(name);
            }
        }
        "property_defs" => {
            if let Some(owners) = name.and_then(|name| source_index.property_classes.get(name)) {
                classes.extend(owners.iter().copied());
            }
        }
        "relationships" => {
            if let Some(relationship) = definition.relationships.values().nth(index) {
                if let Some(domain) = &relationship.domain {
                    classes.insert(domain.as_str());
                }
                if let Some(range) = &relationship.range {
                    classes.insert(range.as_str());
                }
            }
        }
        "dimensions" => {
            if let Some(dimension) = definition.dimensions.get(index) {
                match &dimension.property {
                    SemanticRef::Class(class) | SemanticRef::Property { class, .. } => {
                        classes.insert(class.as_str());
                    }
                    _ => {}
                }
            }
        }
        "metrics" => {
            if let Some(metric) = definition.metrics.get(index) {
                for grain in &metric.grain {
                    match grain {
                        SemanticRef::Class(class) | SemanticRef::Property { class, .. } => {
                            classes.insert(class.as_str());
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
    let matched: Vec<_> = classes
        .into_iter()
        .flat_map(|class| source_index.by_class.get(class).into_iter().flatten())
        .collect();
    for source in &matched {
        budget.source_ref(source)?;
    }
    if let Some(source) = matched.first() {
        budget.source_ref(source)?;
    }
    Ok(matched
        .into_iter()
        .map(|source| (*source).clone())
        .collect())
}

fn failure(error: &Error, report: Option<&interchange::LossReport>) -> (u16, Value) {
    let mut body = json!({"error": {"code": error.code, "message": error.message}});
    if error.kind == ErrorKind::LossRefused {
        if let Some(report) = report {
            body["report"] = json!(report);
        }
    }
    (error.status(), body)
}

fn invalid(code: &'static str, message: &'static str) -> (u16, Value) {
    failure(
        &Error {
            kind: ErrorKind::Invalid,
            code,
            message,
        },
        None,
    )
}

fn options(args: &Value) -> Result<(bool, bool), (u16, Value)> {
    let flag = |name| match args.get(name) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "conversion option must be a boolean",
        )),
    };
    Ok((flag("allow_approximation")?, flag("allow_drop")?))
}

fn persist_import(
    kernel: &Kernel,
    subject: Subject,
    tenant: Option<&str>,
    definition: &aikoql_kernel::OntologyDef,
    digest: &str,
    format: Format,
    version: &str,
) -> Result<Value, (u16, Value)> {
    if !subject.roles.iter().any(|role| role == "admin") {
        return Err((403, json!({"error": {"code": "ACCESS_DENIED"}})));
    }
    let properties = definition.to_property_map();
    let mut expanded_budget = ExpandedProposalBudget { used: 0 };
    // Sources are retained by the run, its input, and the per-mapping index.
    // Budget them before the first owned SourceRef is built.
    for mapping in &definition.mappings {
        expanded_budget.charge(
            mapping
                .source
                .len()
                .saturating_add(mapping.physical_type.len())
                .saturating_add(digest.len())
                .saturating_mul(3),
        )?;
    }
    let sources: Vec<SourceRef> = definition
        .mappings
        .iter()
        .map(|mapping| SourceRef {
            source: mapping.source.clone(),
            container: Some(mapping.physical_type.clone()),
            snapshot: Some(digest.into()),
            ..SourceRef::default()
        })
        .collect();
    let source_index = ImportSourceIndex::new(definition, &sources);
    let method = format!("{}_import", format.as_wire());
    // RunDef hashes a source set, so swapping two dataset bindings leaves its
    // source component unchanged. Pin each dataset-to-source assignment in the
    // run policy and proposal ID, keeping both batches independently reviewable.
    let mut assignment = Sha256::new();
    for mapping in &definition.mappings {
        for value in [&mapping.class, &mapping.physical_type, &mapping.source] {
            assignment.update((value.len() as u64).to_le_bytes());
            assignment.update(value.as_bytes());
        }
    }
    let policy_version = format!("{method}/{version}/{digest}/{:x}", assignment.finalize());
    let policies = vec![policy_version.clone()];
    let created_at = kernel.snapshot_now();
    let run_id = RunDef {
        sources: sources.clone(),
        policies: policies.clone(),
        created_at,
        ..RunDef::default()
    }
    .id(tenant);
    let mut proposals = Vec::new();
    let mut total_source_refs = sources.len();
    for (section, kind) in [
        ("classes", ProposalKind::Class),
        ("property_defs", ProposalKind::Property),
        ("mappings", ProposalKind::Mapping),
        ("relationships", ProposalKind::Relationship),
        ("dimensions", ProposalKind::Dimension),
        ("metrics", ProposalKind::Metric),
        ("terms", ProposalKind::Term),
        ("rules", ProposalKind::Rule),
        ("constraints", ProposalKind::Constraint),
        ("crosswalks", ProposalKind::Identity),
    ] {
        let Some(KernelValue::List(items)) = properties.get(section) else {
            continue;
        };
        for (index, candidate) in items.iter().enumerate() {
            // These strings are retained in every proposal; charge before any clone.
            expanded_budget.charge(
                definition
                    .namespace
                    .len()
                    .saturating_add(definition.version.len())
                    .saturating_add(method.len())
                    .saturating_add(version.len())
                    .saturating_add(policy_version.len())
                    .saturating_add(digest.len()),
            )?;
            let source_refs = candidate_sources(
                definition,
                &sources,
                &source_index,
                section,
                index,
                candidate,
                &mut expanded_budget,
            )?;
            total_source_refs = total_source_refs.saturating_add(source_refs.len());
            if total_source_refs > interchange::MAX_CONSTRUCTS {
                return Err(failure(
                    &Error {
                        kind: ErrorKind::TooLarge,
                        code: "INTERCHANGE_PROPOSAL_TOO_LARGE",
                        message: "import proposal source references exceed construct limit",
                    },
                    None,
                ));
            }
            let evidence = EvidenceDef {
                subject: format!("/{section}/{index}"),
                kind: EvidenceKind::Documentation,
                source_ref: source_refs.first().cloned(),
                method: method.clone(),
                method_version: version.into(),
                observed_at: created_at,
                summary: BTreeMap::from([(
                    "document_digest".into(),
                    KernelValue::Text(digest.into()),
                )]),
                ..EvidenceDef::default()
            };
            let evidence_id = evidence.id(tenant).map_err(|_| {
                invalid("INTERCHANGE_PROPOSAL_INVALID", "import evidence is invalid")
            })?;
            let proposal = ProposalDef {
                namespace: definition.namespace.clone(),
                target_version: Some(definition.version.clone()),
                kind: kind.clone(),
                candidate: candidate.clone(),
                source_refs,
                evidence_refs: vec![evidence_id],
                method: method.clone(),
                method_version: version.into(),
                basis: Basis::ImportedDeclaration,
                policy_version: policy_version.clone(),
                created_at,
                run: run_id,
                ..ProposalDef::default()
            };
            proposal.id(tenant).map_err(|_| {
                invalid(
                    "INTERCHANGE_PROPOSAL_INVALID",
                    "import candidate is invalid",
                )
            })?;
            proposals.push(Proposed {
                proposal,
                evidence: vec![evidence],
            });
        }
    }
    let mut metadata = BTreeMap::new();
    if let Some(schema_version) = definition.schema_version {
        metadata.insert(
            "schema_version".into(),
            KernelValue::Int(i64::from(schema_version)),
        );
    }
    let extra: BTreeMap<_, _> = definition
        .extra
        .iter()
        .filter(|(key, _)| key.as_str() != "semantic_version")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if !extra.is_empty() {
        metadata.insert("extra".into(), KernelValue::Map(extra));
    }
    if !metadata.is_empty() {
        expanded_budget.charge(
            definition
                .namespace
                .len()
                .saturating_add(definition.version.len())
                .saturating_add(method.len())
                .saturating_add(version.len())
                .saturating_add(policy_version.len())
                .saturating_add(digest.len()),
        )?;
        let evidence = EvidenceDef {
            subject: "/ontology_metadata".into(),
            kind: EvidenceKind::Documentation,
            method: method.clone(),
            method_version: version.into(),
            observed_at: created_at,
            summary: BTreeMap::from([("document_digest".into(), KernelValue::Text(digest.into()))]),
            ..EvidenceDef::default()
        };
        let evidence_id = evidence.id(tenant).map_err(|_| {
            invalid(
                "INTERCHANGE_PROPOSAL_INVALID",
                "import metadata evidence is invalid",
            )
        })?;
        let proposal = ProposalDef {
            namespace: definition.namespace.clone(),
            target_version: Some(definition.version.clone()),
            kind: ProposalKind::OntologyMetadata,
            candidate: KernelValue::Map(metadata),
            evidence_refs: vec![evidence_id],
            method: method.clone(),
            method_version: version.into(),
            basis: Basis::ImportedDeclaration,
            policy_version: policy_version.clone(),
            created_at,
            run: run_id,
            ..ProposalDef::default()
        };
        proposal.id(tenant).map_err(|_| {
            invalid(
                "INTERCHANGE_PROPOSAL_INVALID",
                "import metadata candidate is invalid",
            )
        })?;
        proposals.push(Proposed {
            proposal,
            evidence: vec![evidence],
        });
    }
    let input = crate::sources::proposals::RunInput {
        tenant: tenant.map(str::to_owned),
        sources,
        policies,
        created_at,
        proposals,
        warnings: Vec::new(),
    };
    let context = KnowledgeContext::from(subject);
    let result = crate::sources::proposals::record_run(kernel, &context, &input).map_err(|_| {
        invalid(
            "INTERCHANGE_PROPOSAL_WRITE_FAILED",
            "proposal run could not be recorded",
        )
    })?;
    Ok(json!({
        "run": result.run.to_hex(),
        "proposals": result.proposals,
        "evidence": result.evidence,
        "already_recorded": result.already_recorded,
    }))
}

fn adopt_import_batch(kernel: &Kernel, args: &Value, subject: Subject) -> (u16, Value) {
    use aikoql_kernel::knowledge::governance::ImportBatchAdoption;
    let Some(object) = args.as_object() else {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "request body must be an object",
        );
    };
    let allowed = [
        "namespace",
        "version",
        "expected_version",
        "ontology",
        "proposals",
        "rationale",
        "tenant",
        "subject",
        "roles",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "request has an unknown option",
        );
    }
    let (Some(namespace), Some(version), Some(expected_version), Some(proposals)) = (
        args.get("namespace").and_then(Value::as_str),
        args.get("version").and_then(Value::as_str),
        args.get("expected_version").and_then(Value::as_u64),
        args.get("proposals").and_then(Value::as_array),
    ) else {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "batch adoption needs namespace, version, expected_version and proposals",
        );
    };
    if namespace.is_empty()
        || version.is_empty()
        || proposals.is_empty()
        || proposals.len() > interchange::MAX_CONSTRUCTS
    {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "batch adoption arguments are invalid",
        );
    }
    let ontology = match args.get("ontology") {
        None => None,
        Some(Value::String(hex)) => match KOID::from_hex(hex) {
            Ok(id) => Some(id),
            Err(_) => return invalid("INTERCHANGE_ARGUMENT_INVALID", "ontology id is invalid"),
        },
        _ => return invalid("INTERCHANGE_ARGUMENT_INVALID", "ontology id is invalid"),
    };
    let mut ids = Vec::with_capacity(proposals.len());
    for value in proposals {
        let Some(id) = value.as_str().and_then(|hex| KOID::from_hex(hex).ok()) else {
            return invalid("INTERCHANGE_ARGUMENT_INVALID", "proposal id is invalid");
        };
        ids.push(id);
    }
    let rationale = match args.get("rationale") {
        None => None,
        Some(Value::String(value)) => Some(value.clone()),
        _ => return invalid("INTERCHANGE_ARGUMENT_INVALID", "rationale must be text"),
    };
    let adoption = ImportBatchAdoption {
        context: KnowledgeContext::from(subject),
        ontology,
        expected_version,
        namespace: namespace.into(),
        version: version.into(),
        proposals: ids,
        rationale,
    };
    let _ontology_write = crate::tools::ONTOLOGY_WRITE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match kernel.adopt_import_batch(adoption) {
        Ok(published) => {
            crate::http::refresh_ontologies(kernel);
            (
                200,
                json!({"data": {"koid": published.koid.to_hex(), "version": published.version,
                "semantic_version": published.semantic_version, "decision": published.decision.to_hex()}}),
            )
        }
        Err(KError::VersionConflict { .. } | KError::IdempotencyConflict(_)) => (
            409,
            json!({"error": {"code": "INTERCHANGE_ADOPTION_CONFLICT"}}),
        ),
        Err(_) => (
            403,
            json!({"error": {"code": "INTERCHANGE_ADOPTION_DENIED"}}),
        ),
    }
}

/// Find the first snapshot carrying `version` with a bounded number of
/// indexed point reads. A full history scan would allocate every past version.
fn historical_version(
    kernel: &Kernel,
    subject: &Subject,
    koid: &KOID,
    snapshot: u64,
    version: u64,
) -> Result<Option<KnowledgeObject>, ()> {
    let mut lower = 0_u64;
    let mut upper = snapshot;
    while lower < upper {
        let midpoint = lower + (upper - lower) / 2;
        let before = aikoql_kernel::masked_on_this_thread();
        let at = kernel.get_at(KnowledgeContext::from(subject.clone()), koid, midpoint);
        if aikoql_kernel::masked_on_this_thread() != before {
            return Err(());
        }
        match at {
            Ok(object) if object.version >= version => upper = midpoint,
            Ok(_) | Err(KError::NotFound(_)) => lower = midpoint + 1,
            Err(_) => return Err(()),
        }
    }
    let before = aikoql_kernel::masked_on_this_thread();
    let result = kernel.get_at(KnowledgeContext::from(subject.clone()), koid, lower);
    if aikoql_kernel::masked_on_this_thread() != before {
        return Err(());
    }
    match result {
        Ok(object) if object.version == version => Ok(Some(object)),
        Ok(_) | Err(KError::NotFound(_)) => Ok(None),
        Err(_) => Err(()),
    }
}

pub(crate) fn route(
    kernel: &Kernel,
    path: &str,
    body: &str,
    subject: Subject,
    tenant: Option<&str>,
) -> (u16, Value) {
    // Schema bindings and conversion reports reveal source names and structure.
    // This check is shared by REST and MCP and precedes document parsing.
    if matches!(
        path,
        "/api/v1/ontology/interchange/import" | "/api/v1/ontology/interchange/adopt"
    ) && !subject.roles.iter().any(|role| role == "admin")
    {
        return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
    }
    // Refuse the network request before parsing even if its document value is
    // malformed or hidden in a large JSON envelope.
    if body.len() > interchange::MAX_REQUEST_BYTES {
        return failure(
            &Error {
                kind: ErrorKind::TooLarge,
                code: "INTERCHANGE_REQUEST_TOO_LARGE",
                message: "interchange request exceeds byte limit",
            },
            None,
        );
    }
    let args = match interchange::parse_json_request(body) {
        Ok(args) => args,
        Err(error) => return failure(&error, None),
    };
    let Some(arguments) = args.as_object() else {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "request body must be an object",
        );
    };
    if path == "/api/v1/ontology/interchange/adopt" {
        return adopt_import_batch(kernel, &args, subject);
    }
    let allowed: &[&str] = if path.ends_with("/export") {
        &[
            "format",
            "syntax",
            "version",
            "allow_approximation",
            "allow_drop",
            "tenant",
            "subject",
            "roles",
        ]
    } else {
        &[
            "format",
            "version",
            "document",
            "source_bindings",
            "allow_approximation",
            "allow_drop",
            "persist_proposals",
            "tenant",
            "subject",
            "roles",
        ]
    };
    if arguments.keys().any(|key| !allowed.contains(&key.as_str())) {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "request has an unknown option",
        );
    }
    let requested_version = match arguments.get("version") {
        None => None,
        Some(value) if path.ends_with("/export") => match value.as_u64() {
            Some(version) if version > 0 => Some(version),
            _ => {
                return invalid(
                    "INTERCHANGE_ARGUMENT_INVALID",
                    "version must be a positive integer",
                )
            }
        },
        Some(_) => {
            return failure(
                &Error {
                    kind: ErrorKind::UnsupportedVersion,
                    code: "INTERCHANGE_ONTOLOGY_VERSION_UNSUPPORTED",
                    message: "requested ontology version is unsupported",
                },
                None,
            )
        }
    };
    let Some(format) = args.get("format").and_then(Value::as_str) else {
        return invalid("INTERCHANGE_ARGUMENT_INVALID", "format is required");
    };
    let Some(format) = Format::from_wire(format) else {
        return failure(
            &Error {
                kind: ErrorKind::UnsupportedFormat,
                code: "INTERCHANGE_FORMAT_UNSUPPORTED",
                message: "format is unsupported",
            },
            None,
        );
    };
    let syntax = match args.get("syntax") {
        None => "json",
        Some(Value::String(value)) if value == "json" && path.ends_with("/export") => "json",
        Some(Value::String(value))
            if value == "yaml"
                && matches!(format, Format::Ossie03 | Format::Odcs31 | Format::Odcs30)
                && path.ends_with("/export") =>
        {
            "yaml"
        }
        _ => {
            return invalid(
                "INTERCHANGE_ARGUMENT_INVALID",
                "syntax must be json, or yaml for Ossie/ODCS export",
            )
        }
    };
    let Ok((allow_approximation, allow_drop)) = options(&args) else {
        return invalid(
            "INTERCHANGE_ARGUMENT_INVALID",
            "conversion option must be a boolean",
        );
    };
    match path {
        "/api/v1/ontology/interchange/export" => {
            if !matches!(
                format,
                Format::Ossie03
                    | Format::JsonLd
                    | Format::RdfTurtle
                    | Format::Dbt112
                    | Format::Odcs31
                    | Format::Odcs30
                    | Format::DataHub
                    | Format::OpenMetadata
            ) {
                return failure(
                    &Error {
                        kind: ErrorKind::UnsupportedFormat,
                        code: "INTERCHANGE_FORMAT_UNSUPPORTED",
                        message: "export adapter is unavailable for this format",
                    },
                    None,
                );
            }
            let limits = aikoql_kernel::metric_exec::Limits {
                deadline_ms: None,
                max_index_entries: interchange::MAX_CONSTRUCTS,
                ..Default::default()
            };
            let snapshot = kernel.snapshot_now();
            let mut budget = aikoql_kernel::metric_exec::IndexBudget::start(&limits, None);
            let selected =
                match crate::http::active_ontology_bounded(kernel, tenant, snapshot, &mut budget) {
                    Ok(selected) => selected,
                    Err(_) => {
                        return (
                            500,
                            json!({"error": {"code": "INTERCHANGE_ONTOLOGY_LOOKUP_FAILED"}}),
                        );
                    }
                };
            let Some((selected, _)) = selected else {
                return (
                    404,
                    json!({"error": {"code": "INTERCHANGE_ONTOLOGY_NOT_FOUND"}}),
                );
            };
            let before = aikoql_kernel::masked_on_this_thread();
            let context = KnowledgeContext::from(subject.clone());
            // Current permissions still govern export if a restored store
            // holds a newer unactivated head with a revoked ACL.
            let Ok(current) = kernel.get_at(context.clone(), &selected.koid, snapshot) else {
                return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
            };
            if aikoql_kernel::masked_on_this_thread() != before {
                return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
            }
            let readable = if current.version == selected.version {
                current
            } else {
                let Ok(activated) = kernel.get_at(context, &selected.koid, selected.commit_ts)
                else {
                    return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
                };
                activated
            };
            if aikoql_kernel::masked_on_this_thread() != before {
                return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
            }
            if readable.version != selected.version
                || readable.metadata.tenant.as_deref() != tenant
                || readable.commit_ts > snapshot
            {
                return (
                    409,
                    json!({"error": {"code": "INTERCHANGE_ONTOLOGY_CHANGED"}}),
                );
            }
            let readable = if let Some(version) = requested_version {
                if version > readable.version {
                    return failure(
                        &Error {
                            kind: ErrorKind::UnsupportedVersion,
                            code: "INTERCHANGE_ONTOLOGY_VERSION_UNSUPPORTED",
                            message: "requested ontology version is unsupported",
                        },
                        None,
                    );
                }
                if version < readable.version {
                    if !subject.roles.iter().any(|role| role == "admin") {
                        return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
                    }
                    match historical_version(kernel, &subject, &selected.koid, snapshot, version) {
                        Ok(Some(historical)) => historical,
                        Ok(None) => {
                            return failure(
                                &Error {
                                    kind: ErrorKind::UnsupportedVersion,
                                    code: "INTERCHANGE_ONTOLOGY_VERSION_UNSUPPORTED",
                                    message: "requested ontology version is unsupported",
                                },
                                None,
                            )
                        }
                        Err(()) => return (403, json!({"error": {"code": "ACCESS_DENIED"}})),
                    }
                } else {
                    readable
                }
            } else {
                readable
            };
            match format {
                Format::Ossie03 => {
                    let converted = if syntax == "yaml" {
                        ossie::export_yaml(&readable.properties, allow_approximation, allow_drop)
                    } else {
                        ossie::export(&readable.properties, allow_approximation, allow_drop)
                    };
                    match converted {
                        Ok(output) => (
                            200,
                            json!({"data": {"document": output.document, "report": output.report}}),
                        ),
                        Err(failed) => failure(&failed.error, Some(&failed.report)),
                    }
                }
                Format::Dbt112 => {
                    match aikoql_ingestion::interchange::dbt::export(
                        &readable.properties,
                        allow_approximation,
                        allow_drop,
                    ) {
                        Ok(output) => (
                            200,
                            json!({"data": {"document": output.document, "report": output.report}}),
                        ),
                        Err(failed) => failure(&failed.error, Some(&failed.report)),
                    }
                }
                Format::Odcs31 | Format::Odcs30 => {
                    let converted = if syntax == "yaml" {
                        odcs::export_yaml(
                            &readable.properties,
                            format,
                            allow_approximation,
                            allow_drop,
                        )
                    } else {
                        odcs::export(
                            &readable.properties,
                            format,
                            allow_approximation,
                            allow_drop,
                        )
                    };
                    match converted {
                        Ok(output) => (
                            200,
                            json!({"data": {"document": output.document, "report": output.report}}),
                        ),
                        Err(failed) => failure(&failed.error, Some(&failed.report)),
                    }
                }
                Format::DataHub | Format::OpenMetadata => match catalog::export(
                    &readable.properties,
                    format,
                    allow_approximation,
                    allow_drop,
                ) {
                    Ok(output) => (
                        200,
                        json!({"data": {"document": output.document, "report": output.report}}),
                    ),
                    Err(failed) => failure(&failed.error, Some(&failed.report)),
                },
                Format::JsonLd | Format::RdfTurtle => match graph::export(
                    &readable.properties,
                    format,
                    allow_approximation,
                    allow_drop,
                ) {
                    Ok(output) => (
                        200,
                        json!({"data": {"document": output.document, "report": output.report}}),
                    ),
                    Err(failed) => failure(&failed.error, Some(&failed.report)),
                },
            }
        }
        "/api/v1/ontology/interchange/import" => {
            let Some(document) = args.get("document").and_then(Value::as_str) else {
                return invalid("INTERCHANGE_ARGUMENT_INVALID", "document is required");
            };
            let parsed = match interchange::preflight_import(format, document) {
                Ok(parsed) => parsed,
                Err(error) => return failure(&error, None),
            };
            let mut bindings = BTreeMap::new();
            if let Some(Value::Object(items)) = args.get("source_bindings") {
                for (dataset, source) in items {
                    let Some(source) = source.as_str() else {
                        return invalid(
                            "INTERCHANGE_ARGUMENT_INVALID",
                            "source binding must be a string",
                        );
                    };
                    bindings.insert(dataset.clone(), source.to_owned());
                }
            } else if args.get("source_bindings").is_some() {
                return invalid(
                    "INTERCHANGE_ARGUMENT_INVALID",
                    "source bindings must be a mapping",
                );
            }
            let candidates = match format {
                Format::Ossie03 => parsed.document()["datasets"].as_array(),
                Format::Dbt112 => parsed.document()["models"].as_array(),
                Format::Odcs31 | Format::Odcs30 => parsed.document()["schema"].as_array(),
                Format::DataHub => parsed.document()["datasets"].as_array(),
                Format::OpenMetadata => parsed.document()["tables"].as_array(),
                _ => None,
            };
            if let Some(candidates) = candidates {
                let names: std::collections::BTreeSet<_> = candidates
                    .iter()
                    .filter_map(|candidate| candidate["name"].as_str())
                    .collect();
                if bindings.keys().any(|name| !names.contains(name.as_str())) {
                    return invalid(
                        "INTERCHANGE_ARGUMENT_INVALID",
                        "source binding names no dataset or model",
                    );
                }
            }
            for source in bindings.values() {
                if crate::sources::find_source(kernel, source, tenant).is_err() {
                    return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
                }
            }
            if !matches!(
                format,
                Format::Ossie03
                    | Format::Dbt112
                    | Format::Odcs31
                    | Format::Odcs30
                    | Format::DataHub
                    | Format::OpenMetadata
            ) {
                return failure(
                    &Error {
                        kind: ErrorKind::UnsupportedFormat,
                        code: "INTERCHANGE_FORMAT_UNSUPPORTED",
                        message: "import adapter is unavailable for this format",
                    },
                    None,
                );
            }
            let persist = match args.get("persist_proposals") {
                None | Some(Value::Bool(false)) => false,
                Some(Value::Bool(true)) => true,
                _ => {
                    return invalid(
                        "INTERCHANGE_ARGUMENT_INVALID",
                        "persist_proposals must be a boolean",
                    )
                }
            };
            let converted = match format {
                Format::Ossie03 => {
                    ossie::import(&parsed, &bindings, allow_approximation, allow_drop)
                        .map(|output| (output.definition, output.report))
                        .map_err(|failed| (failed.error, failed.report))
                }
                Format::Dbt112 => dbt::import(&parsed, &bindings, allow_approximation, allow_drop)
                    .map(|output| (output.definition, output.report))
                    .map_err(|failed| (failed.error, failed.report)),
                Format::Odcs31 | Format::Odcs30 => {
                    odcs::import(&parsed, &bindings, allow_approximation, allow_drop)
                        .map(|output| (output.definition, output.report))
                        .map_err(|failed| (failed.error, failed.report))
                }
                Format::DataHub | Format::OpenMetadata => {
                    catalog::import(&parsed, &bindings, allow_approximation, allow_drop)
                        .map(|output| (output.definition, output.report))
                        .map_err(|failed| (failed.error, failed.report))
                }
                _ => unreachable!("format checked above"),
            };
            match converted {
                Ok((definition, report)) => {
                    if persist {
                        if definition
                            .extra
                            .iter()
                            .any(|(key, _)| key != "semantic_version" && !key.starts_with("x_"))
                        {
                            return invalid(
                                "INTERCHANGE_EXTENSION_UNSAFE",
                                "ontology metadata key is not an inert extension",
                            );
                        }
                        let bound_sources: BTreeSet<_> =
                            bindings.values().map(String::as_str).collect();
                        let mapped: BTreeSet<_> = definition
                            .mappings
                            .iter()
                            .map(|mapping| {
                                (
                                    mapping.source.as_str(),
                                    mapping.physical_type.as_str(),
                                    mapping.class.as_str(),
                                )
                            })
                            .collect();
                        for crosswalk in &definition.crosswalks {
                            for endpoint in [&crosswalk.a, &crosswalk.b] {
                                if !bound_sources.contains(endpoint.source.as_str())
                                    || !mapped.contains(&(
                                        endpoint.source.as_str(),
                                        endpoint.container.as_str(),
                                        endpoint.class.as_str(),
                                    ))
                                {
                                    return (403, json!({"error": {"code": "ACCESS_DENIED"}}));
                                }
                            }
                        }
                    }
                    let properties = definition.to_property_map();
                    let candidate = interchange::LosslessPropertyMap(&properties);
                    if let Err(error) = interchange::bounded_json(&candidate) {
                        return failure(&error, None);
                    }
                    let recorded = if persist {
                        match persist_import(
                            kernel,
                            subject,
                            tenant,
                            &definition,
                            parsed.digest(),
                            format,
                            parsed.version(),
                        ) {
                            Ok(recorded) => Some(recorded),
                            Err(reply) => return reply,
                        }
                    } else {
                        None
                    };
                    (
                        200,
                        json!({"data": {"definition": candidate, "report": report, "recorded": recorded}}),
                    )
                }
                Err((error, report)) => failure(&error, Some(&report)),
            }
        }
        _ => (
            404,
            json!({"error": {"code": "INTERCHANGE_ROUTE_NOT_FOUND"}}),
        ),
    }
}
