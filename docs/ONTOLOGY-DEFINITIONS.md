# Ontology definitions: terms, metrics, dimensions, rules and constraints

An ontology holds classes, relationships, property definitions and source mappings. It can also
hold the business vocabulary built on them:

| Section | What one item says |
|---|---|
| `terms` | A business word or phrase (with aliases and locales) and the class, property, metric or dimension it means |
| `metrics` | A typed, checked calculation: its expression, grain, dimensions, filters, aggregation class, unit or currency, time semantics and what it returns when nothing contributes |
| `dimensions` | A property that metrics are sliced by, with an optional level hierarchy (day → month → year) |
| `rules` | A business statement about a class, and the constraints that check it |
| `constraints` | A checkable condition: allowed values, required, range, unique, maximum cardinality, requires a mapping |

Each section is a top-level key of the stored ontology, written only when it has items. Every
item has an `id` and a `status` (`discovered`, `draft`, `review_required`, `approved`,
`certified`, `published`, `deprecated`; `draft` when unset).

## A metric, as stored

```json
{
  "id": "revenue",
  "name": "Revenue",
  "expression": {
    "op": "sum",
    "arg": {"op": "property", "class": "Order", "property": "amount"}
  },
  "grain": [{"kind": "class", "class": "Order"}],
  "dimensions": ["region"],
  "aggregation": {"class": "additive"},
  "on_empty": "zero",
  "status": "draft"
}
```

An expression is a tree of nodes keyed by `op`:

- **Reads:** `property`, `metric` (another metric, by `id`) and `literal`. A literal has a `type`
  (`null`, `bool`, `int`, `decimal`, `text`, `date`, `timestamp`) and an optional `unit` or
  `currency`.
- **Arithmetic and comparison:** `add`, `sub`, `mul`, `div`, `eq`, `ne`, `lt`, `le`, `gt`, `ge`.
- **Logic:** `and`, `or`, `not`, `if`.
- **Aggregates:** `sum`, `count`, `count_distinct`, `min`, `max`, `avg`, each with an optional
  `filter`.
- **Functions:** `call` with one of three approved functions: `cast`, `time_bucket` and
  `convert_currency`. No other function and no SQL text is accepted.

The aggregation class is one of:
- `additive`;
- `semi_additive`, with what it cannot be summed across in `non_additive_over` (dimension ids,
  or `time` for the metric's own time), a required `period_value` and a required `entity`;
- `non_additive`;
- `derived`, for an expression over other metrics.

## Balances: semi-additive over time

A balance is summed across accounts but never across time. Declare it semi-additive over
`time`, name the property that identifies what one balance is about (the `entity`, a property of
the one class in the metric's grain), and say which row stands for each entity in a time bucket:

```json
{"class": "semi_additive", "non_additive_over": ["time"], "period_value": "last_in_period",
 "entity": {"kind": "property", "class": "AccountBalance", "property": "account_id"}}
```

- `last_in_period`: the entity's latest row inside the bucket. An entity with no row in a bucket
  adds nothing to it.
- `carry_forward`: the entity's latest row on or before the bucket's end, so a balance stands
  until a new row replaces it. A closed account needs an explicit zero row.

A question about a semi-additive metric needs a time grain of a day or coarser
(`time_range_unsupported` otherwise). Its window selects whole buckets and must start and end on
bucket boundaries, given as dates; rows before the window still carry forward into it. The
question's filters apply to the row picked for each entity, so an account that moved region
counts only where its picked row puts it. Rows are ordered by their full time: of two rows on
one day, the later instant is picked. Two rows of one entity at its latest time in a bucket (the
same date, or the same instant) stop the query with an error naming the time property, never a
value; so does a row with no entity. The metric's time may be a `Date`, which is bucketed as it is, never shifted by a time
zone. Not evaluated yet (refused as unsupported): semi-additive over a dimension, a derived metric
over a semi-additive part, and `convert_currency` inside a semi-additive metric.

## Amounts in several currencies

A money property has either a fixed `currency` (an ISO 4217 code) or a `currency_property`: the
name of a Text property of the same class that holds each row's code. Use the second when one
table holds amounts in several currencies.

```json
{"name": "amount", "type": "Float", "precision": 18, "scale": 2, "currency_property": "currency"}
```

Amounts of one row may be added, subtracted, divided by each other or multiplied by a number
before a conversion. They may also be counted. They are never summed, averaged, ranged or compared
until `convert_currency` turns each row into one currency (`ONT-TYPE-012`). When a metric runs, a
row with an amount and no code, or a code that is not three upper-case letters, stops the metric
with an error that names the property and never the stored value.

Codes are written as ISO 4217 codes, but the server checks only their shape: three upper-case
letters. It does not hold a list of ISO 4217 codes. The rate table decides which codes convert: a
well-formed code that no rate row names, such as `ZZZ`, stops the metric as `rate_missing`. An
amount already in the target currency is its own value, and no rate is looked up for it.

### Exchange rates by date

`convert_currency(amount, "USD", "FxRate")` reads the rate class `FxRate`: properties
`from_currency`, `to_currency` and `rate`. A rate is never inverted and never taken through a third
currency. Converting a currency to itself needs no rate. Each converted row is rounded half away
from zero to the larger of the amount's scale and 6, then summed.

- **Undated table:** exactly one row per pair; none or two is an error.
- **Dated table:** the rate class has `effective_from` and may have `effective_to`, each a `Date`
  or `DateTime` property. A row's rate is the one whose interval `[effective_from, effective_to)`
  holds the row's time; an empty `effective_to` runs on. The metric must have time semantics with
  a zone (`ONT-TYPE-007`).
  - A `YYYY-MM-DD` bound is compared with the row's local date in the metric's zone. An RFC 3339
    bound is an instant, compared with the row's instant, so a rate can change during a day.
  - No covering rate, more than one, or a date-only row against an instant bound is an error that
    names the date. A table mixing dated and undated rows, or a row with no time, is an error that
    names the table and the currencies. A rate is never picked silently.
- **Rate types:** when the rate class has a Text `rate_type` property, the conversion names one as
  a fourth argument, a non-empty text literal: `convert_currency(amount, "USD", "FxRate",
  "closing")`. Rows of other types are ignored. Naming a type when the class has no such property,
  or leaving it out when it does, is `ONT-TYPE-007`.

A `Date` property holds a calendar date with no time of day, written `YYYY-MM-DD`; any other
text is refused when written. A mapped `date` column fits it; a `timestamp` column does not,
because it would drop the time of day.

## Validation

Every write of an ontology is decoded and validated, whichever tool makes it: `save_ontology`,
Studio, source publishing, rediscovery, or a generic `remember`, `supersede` or `merge` of an
`Ontology` object. An error refuses the write and names its code. A warning never refuses.

The checks run in stages, and each finding is a stable code naming the section and the item's
position. A finding never carries a stored value or a literal.

1. **Structure.**
   - Every item decodes, with no unknown keys or kinds.
   - Ids are well formed and unique.
   - References resolve.
   - Required text is present.
   - Each metric declares its aggregation class and `on_empty`.
2. **Types.**
   - Units and currencies never mix.
   - A plain number never combines with a currency amount.
   - A float comes only from a float property or an explicit cast.
   - Decimals keep exact scale, with precision clamped at 38 as SQL engines do; a product that
     needs more than 38 decimal places is refused.
   - Integer literals stay within 2^53, so Studio's JSON can hold them exactly.
   - Division is always nullable.
3. **Graph.**
   - No metric refers to itself through other metrics.
   - Dimension hierarchies are acyclic.
   - Every metric's lineage (the properties and metrics it reads, through every metric it refers
     to) is computed on request rather than stored.
4. **Mappings.** Each mapped container, and each column a mapping names (renamed columns, identity
   columns, asserted columns and link columns), must exist in the source's recorded schema.
5. **Relationships.**
   - A link's target container and column must exist in the target source's recorded schema.
   - A one-to-one relationship's link should target a unique column.
6. **Metric semantics.**
   - The grain names what one value is about.
   - The aggregation class matches the expression.
   - A non-additive metric is never summed again.
   - A semi-additive metric is never summed across the dimension it cannot sum over.
   - A derived metric combines metrics of one grain.
7. **Security, for the caller.** A metric that reads a property a property rule hides from the
   caller is reported. This is checked on the class and on every container mapped to it, because
   imported rows are typed by their container.

Stages 1 to 3 and 6 run in the kernel on every write. Stages 4, 5 and 7 need the server's source
records and property rules, so they run on saves through `save_ontology` (REST, MCP, Studio and
source publishing) and in `validate_ontology`.

### When a source finding refuses a save

- **A schema that was not seen is never an error.** There may be no configured source of the
  mapping's kind in the scope, no recorded schema for it yet, or a container list cut short by
  `max_containers` (or a field list cut short when it was recorded). Each of these gives the
  warning `ONT-MAP-003`. Another tenant's sources are never consulted.
- **Only an admin's check reads recorded schemas.** They are admin data, as the source routes
  are. For any other caller every source mapping is unchecked (`ONT-MAP-003`), so a present
  container cannot be told from a missing one.
- **Only a mapping the save adds or changes can be refused.** A source that drifted under an
  unchanged mapping is reported as a warning. It never blocks an unrelated edit.
- **Mappings with source `native` are not checked.** They describe objects written to this server
  directly.

### Ontologies whose classes list no properties

Discovery writes classes without property lists, and older ontologies may have them too. When no
class lists its properties, every property definition belongs to every class, as the query
compiler has always read it. References are resolved that way too.

## Checking without saving

`POST /api/v1/ontology/validate` (MCP: `validate_ontology`) checks the scope's active ontology, or
a draft sent as `definition`. It writes nothing. A read-scoped token may call it.

```json
{
  "valid": false,
  "diagnostics": [
    {"code": "ONT-MAP-001", "severity": "error", "section": "mappings", "item": 2,
     "message": "...", "remediation": "..."}
  ],
  "metric_types": {
    "revenue": {"kind": "int", "unit": null, "currency": null, "nullable": true}
  },
  "lineage": {"metric": "revenue", "properties": [["Order", "amount"]], "metrics": []}
}
```

- `lineage` is returned only for the `metric` named in the request.
- A draft that does not decode is refused with status 400 and its code.
- With no active ontology and no draft, the answer is `{"active": null}`.

A save returns the same findings as `warnings`.

Studio's Ontology panel shows the tenant scope before its review and edit actions. Its structured
editor changes one class, relationship, physical mapping, or metric in a copy of the active
definition. Existing class names and metric IDs are permanent. **Check draft** calls the server
validator; **Publish checked draft** is enabled only for the checked content. Changing a field
invalidates that check. Switching section or element with unpublished edits asks before discarding
them. The server checks the active object ID and revision under the save lock, including the first
manual edit of an auto-discovered ontology; a stale draft receives `409` and must be reloaded.
The full JSON editor remains under **Advanced**. Typed metric expressions, grain, aggregation, and
the physical-to-canonical property map are JSON fields within the structured form.
Certification history is capped at 20,000 records per ontology so the governance view has a
bounded index walk; a further certification act is refused at that limit.

**Check** runs the validator on the active ontology and lists every finding with what to do about
it. **Try a semantic query** runs or explains a class query in the selected ontology tenant; its
raw toggle returns physical names. The result names the ontology revision, and Explain shows the
class and source mappings used. **Ask a metric** has a separate answerability check that reads no
rows.

## Asking a metric question

`POST /api/v1/metrics/query` (MCP: `metric_query`) answers one question over the scope's published
ontology. `POST /api/v1/metrics/answerable` (MCP: `metric_answerable`) takes the same arguments and
says whether it could be answered, without reading a row. Neither writes; a read-scoped token or a
viewer may call them.

```json
{"metric": "revenue", "group_by": ["region"],
 "filters": [{"dimension": "region", "op": "!=", "value": "TEST"}],
 "time": {"from": "2026-01-01", "to": "2026-04-01", "grain": "month"},
 "limits": {"max_rows_read": 100000}}
```

- **Names, not text.** `metric` is a metric id or alias; `group_by` and filters name dimension ids.
  No query text reaches the engine. A question groups by at most 32 dimensions and carries at most 64
  filters; more is refused as `invalid_question` before any name is looked up.
- **Filter values.** A string is text and a whole number an integer. A number with a fraction is a
  decimal as JSON reads it: `2.50` arrives as `2.5`, and exponent forms are refused. Write
  `{"decimal": "10.50"}` for an exact decimal, and `{"date": "2026-01-31"}` or
  `{"timestamp": "2026-01-31T10:00:00Z"}` for those kinds. `op` is one of `=`, `!=`, `<`, `<=`,
  `>`, `>=`.
- **Time.** The window is half-open, `[from, to)`. A `YYYY-MM-DD` bound is a local date in the
  metric's zone; RFC 3339 is an instant. Grains: `hour`, `day`, `week`, `month`, `quarter`, `year`.
- **Limits.** The server's limits come from `[metric_query]`. A question may lower them, never
  raise them, except `max_index_entries`, which a question cannot name.
- **Rows.** Rows are read as the caller, under its tenant and property rules. A column the caller
  may not read refuses the question before any row is read.

Every outcome is an answer, never an error. Only malformed arguments are `INVALID_ARGUMENT`
(status 400).

| `outcome` | What it carries |
|---|---|
| `answered` | `groups` (each `key`, `value`, `rows`), `usage`, `provenance` |
| `answerable` | `metric_answerable` only: the metric id and its definition's `digest` |
| `refused` | `code`, every answerability `categories` entry, `findings` |
| `unsupported` | `code: unsupported` and a `message` |
| `failed` | a stable `code` (see [error codes](error-codes.md#metric-query-codes)) and a `message` |

Groups come in the value order of their keys, dimension by dimension: text by its characters,
numbers by value, an empty (null) key last. A group's `rows` is the rows the metric took a value
from: SUM skips a row whose amount is null, so its rows leave that row out, while COUNT of a
column every row has counts it. A group whose rows passed the metric's filters is listed even
when every value in it was null; its SUM is then null, as in SQL (`on_empty` decides only a
group with no rows at all).

```json
{"outcome": "answered", "answerable": true,
 "groups": [{"key": {"region": "EU"}, "value": "100.25", "rows": 1}],
 "usage": {"rows_read": 6, "bytes": 386, "groups": 3, "max_group_rows": 2, "rate_lookups": 0},
 "provenance": {"ontology": {"koid": "...", "version": 2},
                "metrics": [{"id": "revenue", "digest": "5ddc..."}],
                "snapshot": 655360013, "tz_database": "2026f", "rate_rows": []}}
```

- A decimal value is exact text. An integer or a float is a JSON number.
- A group key names each dimension and, with a grain, `time` (the bucket's first day).
- The provenance names the ontology version, each metric's definition digest, the snapshot every
  row was read at, the zone database and each rate row a conversion used. The same question
  replayed at the same snapshot gives the same answer, or a resource refusal: the deadline, or
  `scan_limit` when the tenant's own writes since the snapshot have grown its type index past the
  cap. Another tenant's data never changes either.
- One moment per answer: the server pins the snapshot first, reads the ontology that was active at
  that snapshot, and reads every row and rate row at it. So the answer is computed from the
  ontology version in `provenance.ontology` over the rows at `provenance.snapshot`, and that
  version was the active one at that snapshot. A publication or a write after the snapshot is not
  seen: a row deleted or re-typed since still counts, also after the derived indexes are rebuilt.
  A legal erasure is the exception: it removes the record and its history, so no answer counts it
  again, at any snapshot (docs/AK7-PHYSICAL-ERASURE-DESIGN.md).

Server limits, each a positive number. A missing one keeps its default.

```toml
[metric_query]
max_rows_read = 1000000        # rows read, joins and rate rows included
max_rows_per_group = 1000000
max_groups = 100000
max_bytes = 268435456          # bytes held while the query runs
deadline_ms = 30000
max_index_entries = 10000000   # the tenant's type-index entries examined, ontology lookup included
```

A query reads each class's type index a page at a time, checking the deadline before each page.
It walks only its tenant's part of the index (the untenanted part for an untenanted question), so
the entries it examines, its pages and its deadline checks depend on that tenant's data alone; a
join target in another tenant and one that does not exist miss that index alike and are never
read. Finding the scope's active ontology reads the tenant's ontology and activation indexes the
same way, under the same deadline and the same cap: one question, one deadline and one
`max_index_entries`, the lookup's entries and the rows' together. `max_index_entries` is the
server's guard on index work, and a question cannot name it. Past it the answer is `failed` with
code `scan_limit`, naming no count. The deadline is the bound a question sets on its own work. An
ontology lookup that cannot be read is `failed` with code `internal`, never `concept_absent`. A
store opened before the tenant index existed builds it once on open; until it is built (a standby,
or a backup from before it restored in place) a question is `failed` with code `internal`, never
answered from an empty index.

Each question writes one `metric_question` audit line: who asked, the tool, the metric, the outcome
and its code, never a value or a filter. Over MCP the call also gets the tool-call line every tool
gets. Malformed arguments are refused before the question and write no `metric_question` line.
`aikoql_metric_queries_total{outcome}` counts questions by outcome.

## Rediscovery

Rediscovery replaces only the auto-discovered ontology, never one a person saved.

- Definitions someone added to the auto-discovered ontology are carried into the new one while
  they still validate against what discovery found.
- When they no longer validate, the new ontology is written without them and the answer reports
  `sections_dropped: true`.
- Rediscovery that finds no objects writes nothing.

## Size

Definitions are stored inline in the ontology object. Measured on an Apple M4 in a release build,
median of five runs, with metrics that are a third sums and two thirds derived:

| Metrics | Stored bytes | Save JSON bytes | Decode and validate |
|---:|---:|---:|---:|
| 100 | 17,324 | 27,837 | 0.38 ms |
| 1,000 | 163,123 | 261,536 | 2.6 ms |
| 10,000 | 1,645,122 | 2,622,535 | 17.9 ms |

The limit is the 1 MiB request body of REST and MCP, not checking time. A save carries the whole
ontology, so about 4,000 small metrics fit in one save, and fewer with descriptions and aliases.
An ontology that outgrows this needs its definitions stored as separate objects; that is future
work.

## Codes added

| Code | Severity | Meaning |
|---|---|---|
| `ONT-STRUCT-003` | error | a term, metric, dimension, rule or constraint does not decode |
| `ONT-STRUCT-004` | error | a metric expression is nested too deeply or has too many nodes |
| `ONT-STRUCT-005` | error | an id is not a letter followed by up to 127 letters, digits, '_', '.', ':' or '-' |
| `ONT-STRUCT-006` | error | two items of one section share an id |
| `ONT-STRUCT-007` | error | an item refers to a class, property, relationship, metric, dimension or constraint the ontology does not define |
| `ONT-STRUCT-008` | error | a name, label, statement, alias or list that must not be empty is empty |
| `ONT-STRUCT-009` | error | a term's label or alias names a different class than the class of that name, or than another term with the same text |
| `ONT-STRUCT-010` | warning | a term's text means something else in another term of its domain and locale, or the term prefers two aliases in one locale |
| `ONT-STRUCT-011` | error | a property's `currency_property` is not a Text property its class lists, the property is not a number, or it also has a fixed currency |
| `ONT-METRIC-001` | error | a metric does not declare its aggregation class or what it returns when nothing contributes |
| `ONT-METRIC-002` | warning | a metric divides by a literal zero, which always gives null |
| `ONT-METRIC-003` | error | a metric's grain is empty, or names a metric, a relationship or a dimension the metric is not sliced by |
| `ONT-METRIC-004` | error | a non-additive or derived metric is summed or averaged again |
| `ONT-METRIC-005` | error | a semi-additive metric is summed across a dimension it cannot sum over, or cannot be sliced by it |
| `ONT-METRIC-006` | error | a metric's aggregation class does not match its expression |
| `ONT-METRIC-007` | error | a derived metric combines metrics of different grains |
| `ONT-METRIC-008` | error | a semi-additive metric over time has no time, or its entity is not a property of the one class in its grain |
| `ONT-TYPE-001` | error | an operand's kind does not fit its operator, aggregate or function |
| `ONT-TYPE-002` | error | values in two units are combined, or a metric's declared unit is not the unit it gives |
| `ONT-TYPE-003` | error | amounts in two currencies are combined without a conversion |
| `ONT-TYPE-004` | error | a float meets another numeric kind without an explicit cast |
| `ONT-TYPE-005` | error | a decimal's precision or scale is out of range, a product needs more than 38 decimal places, or an integer literal is beyond 2^53 |
| `ONT-TYPE-006` | error | a function is not one of cast, time_bucket and convert_currency, or its arguments do not fit it |
| `ONT-TYPE-007` | error | a currency conversion has no amount with a currency, no ISO 4217 target code or no declared rate table; a rate type is named without a `rate_type` property or missing with one; a dated rate table has bounds that are not dates or timestamps, or the metric has no time with a zone |
| `ONT-TYPE-008` | error | a time bucket or a metric's time property is not a timestamp, the grain is unknown, or the time zone is missing or malformed |
| `ONT-TYPE-009` | error | a condition or filter is not a boolean |
| `ONT-TYPE-010` | error | an aggregate is nested in another or in a filter, or a row value escapes every aggregate |
| `ONT-TYPE-011` | error | a metric that is not a number returns zero when nothing contributes |
| `ONT-TYPE-012` | error | an amount whose currency varies by row is summed, averaged, ranged, compared or combined with another currency before a conversion |
| `ONT-GRAPH-001` | error | a metric refers to itself through other metrics, or to a metric that does |
| `ONT-GRAPH-003` | error | a derived metric nests more than 64 metrics deep, or expands to more than 256 parts counting each use |
| `ONT-GRAPH-002` | error | a dimension hierarchy repeats a level, names a parent level it does not have, or loops |
| `ONT-MAP-001` | error | a mapping names a container its source's recorded schema does not have |
| `ONT-MAP-002` | error | a mapping names a column its container does not have in the recorded schema |
| `ONT-MAP-003` | warning | a mapping could not be checked: its source's schema is not recorded or was cut short |
| `ONT-REL-004` | error | a link names a target container or column its source's recorded schema does not have |
| `ONT-REL-005` | warning | a one-to-one or many-to-one link's target column is not unique, so one row may link to several |
| `ONT-SEC-002` | warning | a metric reads a property a rule hides from you, so you cannot compute it in full |

The metrics endpoint counts findings by severity (`aikoql_ontology_findings_total`) and refused
saves (`aikoql_ontology_saves_refused_total`).

## Known limits

- **Not checked yet:**
  - Mapped column types are not compared with property types; only existence is checked.
  - A time zone is checked for its shape (`UTC`, `±HH:MM` up to 14 hours, or `Area/Location`), not
    against the time zone database.
- **Lineage is not stored.** It is computed from the expressions, so it cannot go stale.
- **Expressions built in code:**
  - Only stored expressions are depth-capped when decoded. An expression built in memory past the
    cap is reported (`ONT-STRUCT-004`) and is not type-checked, but encoding it recurses.
  - Calls with no arguments are accepted; `and` and `or` need at least one operand.
- **Auditing:** saves and checks through MCP are audited like every tool call. REST writes,
  including ontology saves, are not.
- **Metric questions read the published ontology only.** A draft cannot be asked; publish it
  first. A semi-additive part of a derived metric, a semi-additive metric over a dimension, and a
  currency conversion inside a semi-additive metric are refused as `unsupported`.
