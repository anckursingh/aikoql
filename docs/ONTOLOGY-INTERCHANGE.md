# Ontology interchange

Ontology interchange converts a published AikoQL ontology to Ossie 0.3.0.dev0,
JSON-LD or Turtle, and converts Ossie or dbt Core 1.12 declarations to reviewed
ontology proposals. Import preview does not write. `persist_proposals: true`
records untrusted proposals; a separate approved batch adoption publishes them.

The Ossie adapter targets the Apache Ossie draft at
[`225f0d1b666db3e32137b899aff8777097f5d960`](https://github.com/apache/ossie/tree/225f0d1b666db3e32137b899aff8777097f5d960/core-spec),
including its [schema](https://github.com/apache/ossie/blob/225f0d1b666db3e32137b899aff8777097f5d960/core-spec/ossie-schema.json)
and [expression language](https://github.com/apache/ossie/blob/225f0d1b666db3e32137b899aff8777097f5d960/core-spec/expression_language.md).
The draft is unreleased. The checked-in schema fixture records the pin. The dbt
adapter targets the [model-embedded semantic model layout in dbt Core 1.12](https://docs.getdbt.com/reference/semantic-model-properties).

## API

`POST /api/v1/ontology/interchange/export` takes `format` (`ossie_0_3`,
`jsonld`, `rdf_turtle`), optional `syntax: "yaml"` for Ossie (JSON is the default),
optional positive ontology `version`,
`allow_approximation` and `allow_drop`. It exports the active ontology for the
authenticated tenant. Historical versions additionally require admin rights.
The caller must be able to read the entire selected ontology definition;
masked properties cause a generic access denial.

`POST /api/v1/ontology/interchange/import` takes `format` (`ossie_0_3`,
`dbt_1_12`), `document`, `source_bindings` (dataset or model name to registered
source name), `allow_approximation`, `allow_drop`, and optional
`persist_proposals`. Import currently requires an admin session. Every mapping
requires an explicit binding. A successful preview returns a typed candidate
`definition` and `report`; persistence adds `recorded` proposal identifiers.
The matching MCP tools are `ontology_export` and `ontology_import`.
Missing bindings and bindings that disagree with a verified AikoQL extension
are `unsupported` losses. `allow_drop` cannot override their refusal.

Every report contains `format`, `format_version`, `source_digest`, and sorted
`losses`. Each entry names its path, construct, disposition, portability,
reason code and explanation. `mapped` means exact representation; a
nonportable mapped entry relies on an AikoQL extension. `approximated` and
`dropped` require their respective opt-in flags. A conversion refused for loss
returns HTTP 422 with the complete report. Parse and limit errors return only
a document diagnostic. Unknown options, malformed requests and wrong types are
rejected. The decoded input document limit is 1 MiB; the JSON request envelope
allows up to 8 MiB for escaping and bindings. The 8 MiB wire cap applies to all
`/mcp` calls because the HTTP listener reads the envelope before tool dispatch;
other routes retain their existing caps (usually 1 MiB; document uploads have
their separate 64 MiB cap). The listener admits at most 32 ordinary
HTTP handlers and 256 long-lived MCP event streams. Header and body reads have a
5-second idle timeout and a 30-second request deadline. Structure depth is 32, construct
budget 10,000, and serialized output limit 4 MiB. YAML aliases, tags, duplicate keys
and multiple documents are rejected.

A caller-supplied AikoQL extension is checked against the portable Ossie
projection. Additional vendor extensions enter the loss report. Imported
metric, dimension, term, rule and constraint status, plus metric certification
and metric, dimension and term evidence references, are untrusted: the default
import refuses them; `allow_drop: true` resets status to draft, removes the
other claims and reports each change. Approval of an import proposal does not
restore a published constraint status.

## Conversion coverage

| Format | Exact subset | Reported losses |
|---|---|---|
| Ossie export | Bound datasets, direct typed fields and identity keys, relationships backed by typed physical links, and closed aggregate metrics over field references, numeric literals and arithmetic | Unmapped classes, untyped or missing joins, unsupported metric expressions, ontology-only sections and metadata |
| Ossie import | Bound datasets and direct typed fields, single-column physical relationships, and closed SUM, COUNT, COUNT DISTINCT, MIN, MAX and AVG expressions over field references, numeric literals and arithmetic | Computed field SQL, unsupported relationship joins, model/field metadata and unsupported extensions |
| dbt 1.12 import | Model-embedded semantic model, bound model columns, primary entity, categorical dimensions, local and uniquely bound top-level simple aggregate metrics | Time semantics, unsupported entity and metric forms, ambiguous top-level metrics, arbitrary Jinja and SQL |
| JSON-LD and Turtle export | Stable ontology, class, property and relationship IRIs; declared OWL class/property axioms and inheritance | Metric and governance semantics, and relationship details that OWL cannot state exactly |

### Ossie schema property coverage

The pinned schema's top-level properties are `version`, `name`, `description`,
`ai_context`, `datasets`, `relationships`, `metrics`, and
`nonportable_extensions`. `version` and `name` are required and checked on
import; the export writes the pinned version and ontology namespace.

| Schema location | Portable mapping or explicit disposition |
|---|---|
| Model `description`, `ai_context` | Import reports these as metadata losses; export preserves AikoQL-only metadata in the vendor extension |
| `datasets[]`: `name`, `source`, `primary_key`, `fields` | Bound model, physical source, identity keys and fields; unsupported or ambiguous bindings are refused or reported |
| `datasets[]`: `unique_keys`, `description`, `ai_context`, `metrics`, `nonportable_extensions` | Published unique constraints map to keys; class description and term synonyms map where possible; other metadata and extensions are inventoried |
| `fields[]`: `name`, `expression`, `dimension`, `label`, `display_name`, `description`, `datatype`, `ai_context`, `extended_metadata`, `nonportable_extensions` | Direct typed field expressions map; a uniquely associated dimension is approximated as a categorical marker, with no inferred time role; other metadata, expressions and extensions receive individual loss entries |
| `relationships[]`: `name`, `from`, `to`, `from_columns`, `to_columns`, `cardinality`, `ai_context`, `nonportable_extensions` | Exact physical link and cardinality map; other relationship details and extensions are reported |
| `metrics[]`: `name`, `expression`, `display_name`, `description`, `datatype`, `ai_context`, `extended_metadata`, `nonportable_extensions` | Closed aggregate subset maps; status, certification, provenance and unsupported metadata are reported |
| `nonportable_extensions[]`: `vendor_name`, `data` | AikoQL's tagged exact property map is nonportable; other vendors' entries are reported and require the corresponding loss opt-in |

The schema's nested `Expression` (SQL and dialect variants), `Dimension`,
`AIContext`, and extended metadata properties are covered by their parent
field, metric, dataset or relationship row. Export never forwards arbitrary
source SQL. The loss report remains the authoritative disposition for each
construct in a particular document. Supported SQL expressions with additional
`nonportable_dialects` explicitly report those dialect variants as dropped.
Two field names that resolve to the same physical column are refused.

The graph exports share one triple set. Metrics, terms, dimensions and governance
declarations are carried as tagged AikoQL extension literals with an
approximation report; RDF consumers do not enforce their operational semantics.
Their IRIs encode namespace and names
as hex UTF-8 bytes under `urn:aikoql:ontology:`. A relationship IRI includes
both domain and name, keeping same-named relationships distinct. The graph
contains descriptive AikoQL annotations where an OWL axiom would imply more
than the ontology declares.

## Review and adoption

`POST /api/v1/ontology/interchange/adopt` (MCP:
`ontology_adopt_import_batch`) takes approved proposal IDs, namespace,
semantic version, optional existing ontology ID and expected version, and a
rationale. The kernel checks every approval and proposal against the current
policy under the publication lock, applies all candidates to one ontology
version, and records the decision. A new ontology gets `origin=imported`; an
extension gets `origin=hybrid`. A later reviewed term adoption changes an
imported ontology to hybrid. Import itself never approves or publishes a
proposal. An exact retry returns the original publication outcome. The batch
must contain the exact proposal IDs in its immutable recorded run manifest;
partial or substituted batches are refused. The reviewed proposals carry all
ten ontology sections. An extending
import refuses identifiers already present in the stored ontology; its
proposals only add declarations. A recorded run identifies the document,
format version and each dataset-to-source assignment, so changing a binding
creates a distinct review batch. Proposal source references are bounded before
any records are written. An idempotent import checks the stored run manifest
and complete reviewer-facing proposal and evidence contents against the planned
import, allowing only observation times and kernel-owned stamps to differ. Approval
pins each proposal's version and every referenced evidence version, including
when the review request supplies no additional evidence. Crosswalks
use approved identity proposals and require both endpoint sources to be bound
to tenant-visible mapped datasets. Schema version and inert `x_` top-level
extension keys are separately reviewed as metadata; other unknown top-level
keys cannot be persisted through interchange. The kernel derives origin and
semantic version during publication.
Generic discovery runs written before proposal manifests existed retain their
unchanged retry behavior after upgrade. Generic discovery also retains its
first-run-wins retry behavior when a model's later suggestions differ; import
runs require an exact manifest.

The Studio Ontology panel has an import preview with the loss report and
clickable explanations. It does not publish the preview.

## Verification fixtures

The checked-in Ossie schema and dbt YAML fixtures pin their source revisions
and digests in `crates/ingestion/tests/fixtures/README.md`. The interchange
tests parse JSON-LD and Turtle independently and compare their canonical
triples. Ossie JSON and YAML exports parse to the same typed document and
report. The import round-trip test compares the supported portable subset;
the exact AikoQL property map remains in the explicitly nonportable vendor
extension. A separate REST test loads the previous-release
`ontology-legacy/multi_mapping.json` property map, reopens the storage engine,
and exports its three datasets through the normal route.

The BIRD dev `card_games.cards` and Spider `coffee_shop` tests run against
prepared SQLite datasets in place. The 100,000-row SQLite and PostgreSQL
tests discover a live source, review and adopt the resulting proposals, then
exercise the existing source importer. Run both with
`AIKOQL_PR15_PG_DSN=<isolated PostgreSQL DSN> bash scripts/pr15-interchange-load.sh`.
The separate million-row SQLite test
locks its source after discovery and requires proposal import to succeed while
any source read is blocked; CI runs that test on Linux. Tests also check that
the secret tenant canary is absent from another tenant's response, logs and
visible store. `benchmarks/tests/interchange_scale.rs` records input bytes,
construct counts, allocations, peak live bytes and output bytes at 10, 100
and 1,000 fields, plus the 10 MiB refusal result in
`benchmarks/results/pr15-interchange-scale-2026-12-16.json`.
