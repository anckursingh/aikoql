# Data sources — discover external schemas, publish a canonical ontology

An operator names external databases in `aikoql.toml`, or an admin registers one while
the server runs (see [Registering a source at runtime](#registering-a-source-at-runtime)). Studio's **Data Sources**
panel (or the REST routes below) then **discovers** each source's schema, records
it as versioned knowledge, **previews** an ontology with one class per table,
lets a person **merge** classes and **publish**, and optionally **imports**
chosen tables. After publishing, `MATCH Customer` reads every source mapped to
`Customer`.

Supported kinds: `postgres`, `mongodb`, `neo4j`, `sqlite`, `clickhouse`.

In Studio, each configured source has a **Next action** selector. **Schema only**
records table and field metadata without reading rows; **Sample/profile** reads a
bounded sample and reports measurements; **Import rows** requires selecting
containers and copies their rows under the source's import limits. These are
separate server operations. Switching the Studio tenant clears its pending
source preview and merge draft before another tenant's sources are loaded.

Each discovered table has a **History** control. Its revision list reads at most
20 versions at a time through bounded predecessor seeks; **View** reads one
exact commit timestamp. Both reads require access to the current table and
the selected historical version. Timestamp cursors are decimal strings so
JavaScript does not round the kernel's 64-bit commit timestamps.

## Configure

```toml
[[sources]]
name = "crm"                 # [A-Za-z0-9_-]{1,64}, unique
kind = "postgres"            # postgres | mongodb | neo4j | sqlite | clickhouse
url_env = "CRM_DSN"          # the NAME of an environment variable that holds the connection string
# url_file = "/etc/aikoql/sources/crm.url"  # or: a file that holds it (canonical absolute path); set one of the two
# database = "analytics"     # required for mongodb and clickhouse
# tenant = "acme"            # the source belongs to one tenant; omit for the global scope
# sample_limit = 100         # records sampled per container for schemaless kinds (1-10000)
# max_containers = 500       # cap on tables/collections/labels read (1-100000)
# timeout_secs = 15          # per call (1-600)
# import_max_rows = 10000    # per container, per import (1-100000000)
# profile_max_bytes = 1048576  # bytes a profile run keeps per container (1-67108864)

# [sources.exclude]            # columns a profile never reads, by container
# customers = ["ssn"]          # a path covers its children: "address" covers "address.city"
# [sources.reveal]             # columns whose raw values (min, max, quantiles, top values) a profile may keep
# orders = ["status"]
# [sources.admit_reserved]     # system / ingestion columns (leading `_`) discovery may still propose, exact names
# customers = ["_score"]
```

Connection strings per kind (always read from the environment variable named by `url_env`):

| kind | value |
|---|---|
| postgres | `host=db user=ro password=… dbname=crm` |
| mongodb | `mongodb://user:pass@host:27017` (+ `database = "…"`) |
| neo4j | `http://user:pass@host:7474` |
| sqlite | a file path |
| clickhouse | `http://user:pass@host:8123` (+ `database = "…"`) |

Unknown keys are rejected. With no `[[sources]]`, nothing changes and Studio says
"No sources configured".

A `url_file` is read at each use, so rotating the secret needs no restart. It must be a regular file
of at most 64 KiB, named by its canonical path. The checks apply to the file actually opened: the open
does not follow a symlink in the file's place or wait on a FIFO, and after it the path must still be
canonical and name the same file (device and inode) as the one opened, so a symlink put in its place,
or in place of a directory above it, is refused. (On Windows only the canonical-path check applies.)
A hard link is a file in its own right, so these checks can't tell one from the original: an operator
who lets others create files inside an allow-listed directory lets them link any file they can read on
that file system into it. Keep those directories writable by the operator only.
A runtime registration's secret must also still be inside the `[source_registration]` allow-list its
scope has each time it is read, a file and an `env:` variable alike: narrowing the allow-list stops
existing registrations that point outside it, and so does a record restored from a backup or replicated
from a node with a wider list (they stay listed and can be updated or removed).

## Registering a source at runtime

An admin can add, change and remove sources while the server runs, in the caller's own tenant. A
registration is the same entry as a `[[sources]]` one, checked by the same rules, and it is durable: it
is stored in the database, so it survives a restart, rides backups and replication, and discovery,
import and every other sources call see it at once.

| MCP tool | REST | |
|---|---|---|
| `register_source` (`source_register` alias for existing SDKs) | `POST /api/v1/sources/register` `{name, kind, connection, database?, sample_limit?, …, exclude?, reveal?, admit_reserved?, tenant?}` | add a source; an exact retry returns the existing version |
| `source_update` | `POST /api/v1/sources/update` `{name, …fields to change, expected_version?, tenant?}` | change one |
| `source_remove` | `POST /api/v1/sources/remove` `{name, tenant?}` | remove one |
| `source_list` | `GET /api/v1/sources[?tenant=]` | list the scope's sources |

An exact `register_source` retry returns the existing version and fingerprint without testing the
connection again or writing another registry version. A different descriptor with the same name
is refused; use `source_update` with `expected_version` to change it. The runtime registry accepts
up to 256 active names per tenant; removal frees a slot while preserving history. Registration
refuses the next active name before connection testing, and source listing stays bounded by that limit.
An admin can reclaim a prior-release unverified registration name by registering it again; the
server tests the connection and writes a new trusted version. The old row stays in history.
The REST/MCP `source_register` path performs the connector schema check before storage. The
embedded kernel registry writer requires an admin caller to supply that check callback and
validates the full stored descriptor before recording writer provenance.

**Secrets by reference only.** `connection` says where the connection string is, never what it is:

- `env:NAME`: an environment variable of the server process;
- `file:/absolute/path`: a file holding it (read at each use, at most 64 KiB, stored by its canonical
  path).

Both must be inside the operator's allow-list, which is off (empty) by default, so runtime registration
is refused until the operator turns it on:

```toml
[source_registration]
env_prefixes = ["AIKOQL_SRC_{tenant}_"]        # see below for what env:NAME each entry allows
file_dirs = ["/etc/aikoql/sources/{tenant}"]   # file:PATH must be inside one of these
```

An entry holding `{tenant}` serves tenant registrations, with the caller's tenant put in its place
(for `env_prefixes` only a tenant name of `[A-Za-z0-9_]` fits; for `file_dirs` one of `[A-Za-z0-9_.-]`).
An entry without `{tenant}` serves only untenanted registrations (the operator's own token or stdio). So
one tenant can never name another tenant's, or the operator's, secret:

- An `env_prefixes` entry with `{tenant}` allows exactly the expanded prefix plus a suffix holding no `_`
  (`AIKOQL_SRC_acme_PG`, not `AIKOQL_SRC_acme_eu_PG`), so tenant `acme` never names a variable of tenant
  `acme_eu`. At most one entry may hold `{tenant}`, once, and it must end in `_` after it; the server
  refuses to start on any other shape, because only then does each variable belong to one tenant.
- An `env_prefixes` entry without `{tenant}` allows any longer name that starts with it.
- A `file:` path is checked against the directories as written, and as their canonical paths, before
  anything about it is looked up, and its canonical path is checked again after: a path outside the
  allow-list gets the same answer whether or not it exists. Choose a prefix of its own:
an entry like `AIKOQL_` would let a registration read the server's own settings.

A literal connection string or credential is refused in **any** field (a URL with `://`, `password=`,
`pwd=`, `token=`, `secret=`, `apikey=`, a `user:pass@` authority), and so is an unknown field
such as `password`. No refusal echoes the value.

**Tested before stored.** Registering or updating reads the source's schema once through the reference
(`tested.containers` in the reply). If that fails, nothing is stored and the error is scrubbed of the
connection string (`502 source <name>: connection test failed, nothing was stored: …`).

**Semantics.**

- A name is unique within its scope. Registering one already registered, or given in the server's
  file, is `FAILED_PRECONDITION` (`409`); concurrent registrations of one name meet at the store's
  version check, so exactly one wins.
- `source_update` replaces the fields given and keeps the rest; `kind` can't change (remove and register
  again). With `expected_version` (the `version` from the reply or the list), a registration changed since
  is a `409` conflict. Sources of the server's file are changed only in the file (`FAILED_PRECONDITION`).
- `source_remove` is `FAILED_PRECONDITION` while the scope's **active** ontology maps the source; the
  message names the classes. A source is seen only in its own scope, so that is the ontology that can read
  it; a tenant with no ontology of its own compiles against the global one, so until it saves one the
  global active ontology holds its sources. An inactive ontology (an auto-discovered one beside a saved
  one, say) does not block removal. An active ontology that can't be read refuses the removal. A mapping maps the source when it names the source, or names the source's kind
  (`sqlite`, `postgres`, ...) and a container the source's recorded schema has; with no recorded schema, a
  kind-named mapping blocks removal too. The recorded schema snapshots, profiles and imported objects stay: registering the
  name again carries on from them (and is the next version of the same registration record).
- A call resolves its source when it starts: an update or removal applies to calls that start after it.
- If the server's file later gives a name that is also registered in the same scope, the file's entry is
  used and the registered one is ignored (a warning is logged). Startup never fails over it.

**Governed and audited.** A registration is an `aikoql:source-registration` record written only by the
kernel's registry writer. No other write (`remember`, a transaction, `batch`, `observe`, `assert_knowledge`,
`supersede`, `merge`, `forget`, `evolve`) can create, change or forget one, so a registration can't be forged
past the admin check, the allow-list or the connection test. Its version history records each change with
its actor, operation and a fingerprint of the non-secret configuration; each act also writes an audit line
(`tool: sources`, `op=register|update|remove source=… tenant=… kind=… ref=env|file v=… fp=…`). A refused
call's line names the source only when the name is a valid source name (else `?`), and shows `?` for a
tenant or subject shaped like a secret. Over stdio, where the caller chooses its own tenant and subject,
a literal secret in either is refused like one in any other field. The list shows
`origin` (`config` or `registered`), the record `version`, the limits, and `secret` (`env` or `file`), never the
variable name, path or value.

## Security model

- **Operator-defined hosts.** Studio users pick a source *by name*; they can never choose a host,
  port or path, so the server cannot be steered at internal addresses (no SSRF).
- **No secrets stored or shown.** The connection string lives only in the environment or a secret file. It is never
  written to a knowledge object, the audit log or the server log, and never appears in a response or
  an error message (`source <name>: <short reason>`; passwords and URLs are scrubbed).
- **Read-only.** SQLite is opened `READ_ONLY` (the file is byte-identical afterwards), the Postgres session
  is set read-only, ClickHouse requests carry `readonly=1`. Use a read-only database account anyway:
  MongoDB and Neo4j cannot be forced read-only from the client.
- **Admin only.** Every sources route and tool, listing and registration included, needs the `admin` role in multi-user mode. A tenant's sources are invisible to other tenants; a missing and a foreign source answer
  identically (`404 source not found`).
- **Bounded.** Every call has a deadline. A source that accepts a connection and then goes silent fails
  at its timeout. The driver also stops its own work just inside that limit (a SQLite interrupt, a MongoDB
  operation deadline, PostgreSQL `statement_timeout`, ClickHouse `max_execution_time`, the Neo4j request
  timeout), so the thread returns and its slot frees. As a backstop the call runs behind a gate: at most 8
  abandoned calls may be stuck at once, after which new calls are refused until they clear. Containers are capped at
  `max_containers`; imports at `import_max_rows`.
- **Audited.** Each call writes one id-only line (`tool: sources`): source, outcome, fingerprint prefix.

## What discovery records

Per source, as ordinary knowledge objects in the source's tenant (queryable, versioned, `AS_OF`-able):

| type | one per | holds |
|---|---|---|
| `aikoql:source` | source | name, kind, schema fingerprint, container count, references |
| `aikoql:source-table` | container | fields (type, nullability, keys, provenance), unique groups, schema namespace, **indexes**, **CHECK constraints**, view kind, storage properties |
| `aikoql:schema-run` | change | fingerprint, previous fingerprint, the diff |

What each kind reports beyond columns and keys (all part of the schema fingerprint and the diff):

| kind | indexes | constraints | other |
|---|---|---|---|
| postgres | every secondary index, with method, uniqueness, key columns or expressions, and a partial index's predicate | CHECK constraints (named); a full unique index on plain columns counts as a uniqueness guarantee, an expression or partial one is recorded but never claimed | schema namespace |
| neo4j | property indexes (range, text, point, vector, fulltext) | uniqueness and node-key (unique groups), existence and node-key (mandatory properties) — best effort: older servers or a role without `SHOW` privileges report none, which here means unknown (see Known limits) | |
| clickhouse | data-skipping indexes; a user without `SELECT` on `system.data_skipping_indices` gets them as **unknown**, with a warning | — | engine, sorting / primary / partition key, views and materialized views with their defining query and `derived_from` lineage to the tables they read; a materialized view's hidden `.inner*` storage table is not a container |
| mongodb | — | — | observed field types as a union (`Int32|String`), presence and null ratios in `sample` mode |
| sqlite | unique indexes only | — | |

Re-running discovery with an unchanged schema writes **nothing**. A changed schema updates the affected
table objects in place (new version), tombstones removed containers (history kept) and adds a run with the
diff. Row counts are not part of the schema fingerprint.

`mode`: `"schema"` (default) reads catalogs only for SQL kinds; for MongoDB and Neo4j, which have no
catalog, it infers names and types from a small sample (≤20 records) and keeps no ratios. `"sample"`
samples `sample_limit` records and keeps a value profile (observed types, presence and null ratios).
Declared types (SQL, ClickHouse) and observed types (Mongo, Neo4j) are marked differently.

A MongoDB schema keeps at most 1 000 fields per collection: `_id`, then the first fields by name. A cut
collection says so (`fields_truncated`, and the source's `truncated`), and the diff never reports fields
past the last name it kept as removed or added: there, absent means unknown. SQL schemas are not cut; the
engines bound their column counts themselves.

### Warnings

A discovery that succeeds can still know less than usual. The reply's `warnings` list says what, and the
source list (`GET /api/v1/sources`, the Studio card) repeats it for the last run until a run no longer has it:

- **indexes unknown** — the source's user may not read its index catalog. The indexes are recorded as
  unknown, never as none, so a later run with the grant reports them as becoming known, not as added. For
  ClickHouse the warning names the grant: `SELECT ON system.data_skipping_indices`.
- **fields cut** — a collection had more than 1 000 fields.

### Profiles

`mode: "profile"` records the `sample` schema and also reads a bounded sample of each container's values,
storing one profile per container (`aikoql:source-profile`). It never moves the schema fingerprint.

- **Bounded.** Per container at most `sample_limit` rows and `profile_max_bytes` bytes of values, and the
  whole run three quarters of `timeout_secs`, shared out evenly so one slow table cannot starve the rest.
  Values are cut to 64 characters in the query. A call may ask for less with `budget: {rows?, bytes?, ms?}`
  (each 1 to the source's own limit; profile mode only), never for more. At most 1 000 fields a container
  are profiled; past that the profile says `exhausted: "fields"`.
- **Read in key order** where the container has a key (`method: "key_order"`), else its first rows
  (`first_rows`). Each profile records what it read: method, rows, bytes, the budget it ran under and the
  one that ran out (`rows`, `bytes`, `time`, `fields`).
- **Private by default.** A profile stores counts, ratios and **masked patterns** (letters become `A`/`a`,
  digits `9`, runs collapsed: never a character of a value). Raw values — min, max, quantiles, top values —
  only for columns listed in `[sources.reveal]`. Columns in `[sources.exclude]` are never asked for: the
  query does not name them. For SQLite, Postgres and ClickHouse this is proven against the engine's own
  record of what was read; MongoDB projects them away on the server, and Neo4j is never sent their names.
- **Unknown is never zero.** A statistic that was not measured is absent and named with its reason:
  `unsupported`, `budget`, `excluded`, `not_permitted` (the source refused the read; the schema is still
  recorded), `privacy`. Studio shows it as "unknown".
- **Type and personal-data candidates.** Each profiled field lists `semantic_types`: what kind of value
  it may hold (`email`, `phone`, `url`, `country`, `region`, `currency`, `unit`, `date`, `timestamp`,
  `identifier`, `uuid`, `enumeration`, `boolean`, `postal_code`, `address`), each with how many of the
  values tried matched it (`matched` of `of`), the detector and its version. A value type needs at least
  4 in 5 of those values; the declared type, the name and the key are weaker signals. Empty means measured,
  nothing matched; absent means not measured. `pii` lists personal-data classes (`email`, `phone`,
  `person_name`, `address`, `date_of_birth`, `government_id`, `payment_card`, `ip_address`) with their
  `basis`: `values` or the field's `name` alone. An excluded field is never read, so its classes, from its
  name only, are in the container's `pii`. Both are candidates for a person to review, never facts, and a
  personal-data class is never a reason to read or reveal a field. Studio shows them as
  "type (candidate)" and "personal data (candidate)".

What each kind can do:

| kind | rows chosen by | the source's own work stops at the deadline | a refused read | notes |
|---|---|---|---|---|
| postgres | primary key (from `pg_constraint`, so a SELECT-only role sees it) | **proven**: the statement is cancelled on the server (tested against `pg_stat_activity`) | `not_permitted` | |
| clickhouse | the plain-column prefix of the primary key | by server setting (`max_execution_time`); not proven by a test | `not_permitted` (exception 497 only) | a string column that is not valid UTF-8 is profiled; importing it still fails (Known limits) |
| sqlite | primary key | **proven**: the read is interrupted in this process | — (a file the server can open is readable) | |
| mongodb | `_id` | by server setting (`maxTimeMS`); not proven by a test | — a refusal is an ordinary failure (`unsupported`) | excluded paths are projected away on the server; profiles the fields of the documents it read, and a field it did not reach before the budget ran out is `budget`; a document larger than the byte budget is never kept, so a collection of only such documents profiles as all `budget` |
| neo4j | first nodes (a label has no key) | by server setting (`max-execution-time`) plus a client timeout; not proven by a test | — a refusal is an ordinary failure (`unsupported`) | the reply is capped at twice the byte budget plus 1 MiB |

Only stored tables are read. A view, a foreign or integration table, a dictionary or a queue runs work of
its own (a view may aggregate a whole table), so Postgres and ClickHouse never sample one: its profile
reads `method none` and its fields `unsupported`.

"Not proven" means the setting is sent and honoured by the engines we tested, but no test watches the
server stop. The time budget always ends our side of the read.

Read the stored profiles with `POST /api/v1/sources/profiles {source, tenant?}` (or the `source_profiles`
MCP tool). A run reports `rows_read`, `bytes_read` and `duration_ms`, writes them to the audit line, and
adds them to the metrics scrape (`aikoql_source_discoveries_total{mode}`, `aikoql_source_discovery_seconds_total`,
`aikoql_source_profile_rows_total`, `aikoql_source_profile_bytes_total`).

## From schema to ontology

`POST /api/v1/sources/ontology {sources, merges?, preview, fingerprints?, expected_version?, tenant?}`

- **One class per container** (singular PascalCase: `customers` → `Customer`), with typed properties,
  relationships from references, and a mapping from each physical container to its class.
- **No automatic cross-source merging.** The same class name in two sources stays two classes
  (`CrmCustomer`, `ShopCustomer`, flagged *possible duplicate*). A person merges concepts explicitly with
  `merges: [["crm.customers", "shop.clients"]]` → one class, two mappings. A merge can also align
  properties: `merges: [{"a": "crm.customers", "b": "shop.clients", "properties": [["email", "email_address"]]}]`
  folds `email_address` into the canonical `email`, so the canonical property answers in both databases.
  A fold that would make two columns of one container collide is refused with a warning.
- **Suggestions, never decisions.** A preview lists `suggestions`: pairs of containers from *different* sources
  that look like one concept (equal or synonym class names such as customer/client, aligned fields, key
  roles, value types), each with a `confidence`, the `evidence` behind it and the property matches that
  would need an alignment. A shared `id` alone is never evidence. Nothing is applied until a person sends
  it back as a merge (Studio: **Apply this merge**). Union types observed in a Mongo field (`Int32|String`)
  publish as `Text`, `Int|Double` as `Float`, with a warning.
- **Preview writes nothing.** It returns the classes, what would be added / refreshed / left untouched,
  warnings (type conflicts, name clashes, composite foreign keys, observed-only fields) and the schema
  `fingerprints` it was computed from.
- **Publish needs the fingerprints you reviewed** (else `409 schema changed since preview`) and, when a
  ontology is active, its `expected_version` (the preview's `active_version`; `base` says whether that is a
  `manual` or an `auto-discovered` ontology, whose classes are carried over). It merges into the tenant's ontology and
  **never changes what a human wrote**: existing classes, properties, relationships and mappings win;
  classes discovery itself created earlier are refreshed with new columns (a class counts as discovery's only if its
  description names containers that the ontology's mappings tie to that class; typing "Discovered from…" is not enough); identical content writes nothing.
- **System and ingestion columns are never candidates** (AIKOQL-005). A column whose physical name starts
  with ASCII `_` (U+005F) is reserved for the plumbing a loader or importer adds (`_source_row_number`,
  `_source_record_hash`): it is never proposed as a class property, identity key or link, by the preview,
  `record_discovery_run`, a profile run's link checks or `discover_ontology`, and a unique index or key that
  names one is no identity. The rule is that one character on the physical name, before any renaming:
  `source`, `hash` or `created_at` are business columns, and so are look-alikes (fullwidth `＿`, a zero-width
  character first). MongoDB's `_id` is the collection's own identity and stays. On objects the graph importer
  wrote (tags `imported` + `source:neo4j`), the `labels` and `rel:<TYPE>` keys it adds are left out of
  `discover_ontology` the same way. Over stored objects the `_` rule applies to imported objects only (tag
  `imported`): a property written with `remember` is its owner's data, whatever its name. System types
  (the reserved `aikoql:` namespace, including a failed run's `aikoql:connector_run` marker) are never
  discovered as classes. Every response lists what it left out under `excluded`
  (`source`, `container`, `field`, `reason`: `reserved_prefix` or `importer_added`; names only, at most 1000,
  the rest counted in `excluded_cut`). `source` is the configured source's name wherever one is known (the
  sources endpoints; for `discover_ontology`, the source the server imported the object through) and the
  source kind (`postgres`, `sqlite`, ...) only for objects a CLI import wrote. The tags discovery relies on (`imported`,
  `source:<kind>`, `src:<source>`) are provenance only an importer sets: `remember` (directly, in a batch, over
  REST, stdio, HTTP or the native protocol) refuses them with `INVALID_ARGUMENT`, naming the argument, never the tag. They are immutable
  through native writes: an update (remember with a `koid`, a batch operation, a staged transaction update) keeps
  the stored version's provenance tags whatever it sends or leaves out, may send them back, and may not add one. The schema snapshot still records the columns, so its fingerprint does
  not move. A reserved column that is genuinely business data is re-admitted by the operator, by container and
  exact name, in `[sources.admit_reserved]`; it then shows under `readmitted`, and the audit line of the
  preview / publish / recording carries `excluded=N readmitted=M`.
- **Drift never rewrites the ontology.** A schema change after publishing is recorded and reported; the
  ontology stays as approved until someone previews and publishes again.
- **Background jobs never version a governed record.** Only publication writes the ontology, the impact
  report, decision and active-version record stored with it, certifications and governance policies. The
  embedder skips them (they get no vector, so similarity search never finds them; they are read by id and type), and the
  kernel refuses `attach_semantic` and `refresh_salience` on them with `ONT-GOV-009`, whoever calls, an
  admin included. A caller outside the record's tenant gets `not found`, as for an id nothing was stored
  under. So the version `GET /api/v1/ontology` reports is the `expected_version` a save names, however long
  after an import or publish the save comes. Ordinary imported objects still get a second version about a
  second after they are written, when the embedder stores their vector. A background job's access count for a
  record that has since been deleted, or that the job may no longer read or write, is skipped and counted; the
  rest of the pass goes on. A database whose ontology was saved before this fix may keep returning
  `409 VERSION_CONFLICT` on every save until it is recreated: its active-version record already carries an
  enrichment version.
- **Field keys follow stored tenant identity.** An unscoped admin reading an ordinary encrypted
  object's history uses that object's recorded tenant key. A reader's absent tenant scope must not
  select the default key for a tenant object. New writes also use the recorded tenant, even when
  an admin writes without a tenant scope. Reads still accept prior-release ciphertext that such an
  admin wrote under the default key. The key-roll tests cover current and retired keys.
- **Governed records carry no field encryption.** An `[encryption.policies]` entry naming a governed type is
  refused when the config loads. An ontology saved with such a policy before governed writes holds ciphertext.
  To upgrade such a database:
  1. Remove the governed type from `[encryption.policies]` and name its encrypted fields, decrypt-only, under
     `[encryption.legacy_decrypt]` (for example `Ontology = ["version"]`). Decrypt-only fields are read on
     every get and never encrypted on a write; the setting is refused for a type that is not governed.
  2. Stop the server and run `aikoql key migrate-governed [DB]`. This is the one exception to "only a
     person's publication versions a governed record": it republishes each ontology that still holds
     ciphertext, as plaintext, through publication. Each gets one new version, an impact report that marks its
     dependents unknown, a decision, and a moved active-version record. It decodes every record before it
     writes anything, and refuses the whole run if one does not decode. A re-run republishes only what is
     left. An ontology that was forgotten before the upgrade is left as it is: it gets no publication, and
     its fields stay readable under the key generation the roll keeps.
  3. Then `aikoql key roll-deks` as usual. Until the migration has run, the roll refuses, names the command,
     and swaps no key. Earlier versions of a migrated ontology keep their ciphertext under the old keys. The
     roll keeps every retired key generation, so they stay recoverable. Every later roll is a new rotation:
     it mints another generation and moves every encrypted field again; a roll that stopped part-way is
     resumed by the next run under the same generation. No generation is ever retired: history keeps every
     version, so it may need any of them; the roll's output counts them as `generations_kept`.
  What counts as legacy ciphertext: a value of a governed record that an existing key really opens (the
  record's tenant, then the default key a tenant-less caller used). A value that only looks like ciphertext
  is plaintext and blocks nothing; both commands list such values by id as `unopened`. Only legacy
  ontologies hold up the roll. Another governed type with legacy ciphertext (a release before governed
  writes accepted any type name) is never republished: it stays readable by id under
  `[encryption.legacy_decrypt]`, is listed as `legacy_kept`, and blocks nothing.
  Scans and history (`GET /api/v1/ontology` among them) serve records as stored and never decrypt them. Until
  the migration has run, read a legacy ontology by id.
  The migration is the process's own service (`Subject::internal`): a tenant admin's deployed Deny on
  `aikoql-migrate` cannot block it, and cannot block the roll through it. It republishes the legacy head's
  properties and security only: the head's extensions (valid_from, trust) and outbound edges are not
  carried into the migrated version. A 0x01-tagged field value no key opens survives the migration as
  stored; reads of it fail closed until the value is repaired. No key generation is ever retired, so each
  roll keeps every generation it ever minted.

Querying: `MATCH Customer` reads every container mapped to the class, one plan each, and answers in the
class's names. Each source's `property_map` (physical column → canonical name) renames `WHERE`, `ORDER BY`,
`RETURN`, `GROUP BY` and `JOIN ON` names to that source's columns before the query runs (when several columns
claim one canonical name, the lexicographically first wins), and renames each result row back: a row carries
`class`, `source` and canonical `properties`. A column whose own name is a canonical name another column carries
(an old `email` beside a mapped `mail`) is kept under `shadowed`, with warning `AIKOQL1051`; nothing is dropped.
`ORDER BY` and `LIMIT`/`OFFSET` apply once to the rows of every source together. `GROUP BY` or an aggregate over
a class mapped to more than one container is refused (`AIKOQL1036`): query one container's type, or each
separately. A term (or alias) of the class answers as the class (`AIKOQL1050`); the old name of a renamed class
is a deprecated term and warns `AIKOQL1052`. `mode=raw` (REST `/api/aikoql?mode=raw`, the MCP `aikoql` tool's
`mode: "raw"`, Studio's **Raw names**) returns each source's own column names instead. `MATCH` on a physical
container name is unchanged in either mode. Explain (`/api/explain`, or `explain: true` on the `aikoql` tool)
names the ontology version the query compiled against and each plan's source, container and names.

## Identity keys and links

The ontology says which rows are *the same row* and which rows *relate*, independent of the source's own
keys (ClickHouse has none, and a view has no key at all). Both are declared on the ontology route and
recorded in the published mapping.

- **Identity key.** `identities: {"source.container": ["column", ...]}`. The preview proposes keys in
  `identities` with evidence: what the source declares (primary key, unique constraint, a replacing
  ClickHouse table's sorting key; a plain MergeTree "primary key" is only a sort prefix and is never
  claimed) and, for the rest, `<thing>_id`, `id`, or the key of the thing a per-thing container is about.
  An import then derives each object's identity from the key: a re-imported row **updates in place and
  builds a history** (even for a view), rows that vanished from a complete import are retired (this also
  retires the twins an earlier content-keyed import left), and a key that is **not unique** or has **no
  value** is refused for that container, writing nothing, rather than silently collapsing rows.
- **Links.** `relationships: [{"name": "for_account", "from": "olap.device_accounts.account_id",
  "to": "crm.accounts.id"}]`. The preview proposes them in `links` when a column names the
  target (`<thing>_id`, including case and joined-word variants), or has a distinctive target key
  name. A bare `id` match is insufficient. A column that is its own sole identity needs table-name
  evidence before a same-key match becomes a link. A unique same-source target wins over an
  equivalent cross-source target; unresolved ties produce no proposal. These are unchecked hints,
  and explicit owner-declared relationships remain available. Same-key role inference also abstains
  for table names above 256 bytes or 16 words, and a name shared by more than 64 potential targets
  is treated as ambiguous; a non-identity named column can still select a unique same-source
  parent. These bounds prevent large
  catalogs from turning preview into an unbounded candidate scan; they can cause false negatives.
  An import gives each row a relationship `name` to the **one** target row whose
  key equals its column, across sources; the response reports `linked`, `dangling`, `ambiguous` and
  `no_value` per link, and no edge is ever guessed. Import the target container first (or re-import the
  referring one afterwards: only rows that gained an edge change). `TRAVERSE for_account` walks them.

### Checking links against the data (profile mode)

A `mode: "profile"` discovery also checks the source's own links against its values, before it drops
the rows it read. A candidate is a child column whose name ties it to a parent's declared identity
(`<thing>_<key>`, the key's own name, a role before it such as `manager_employee_id`, or the parent's
name), or, for text identifiers only, whose profile says both columns are identifiers of one kind. The
child's sampled values are then compared with the parent's key:

- **in memory**, when the profile read the parent in full and both columns are declared the same kind;
- otherwise **by the engine**: one bounded statement per link asks how many of the child's values the
  parent's key holds, each value cast to the key column's own type, so the key's index answers.

More than 10% of the child's values missing from the parent rejects the link (`reason: "dangling"`).
A parent read only in part, a parent read in full that holds no row (`empty_parent`), a spent budget, an
excluded key or an engine that cannot be asked leaves the
link **unverified**, never rejected, and an unverified link scores no higher than the name rule's 0.7.
Two keys that could reference each other equally well (`a.x → b.x` and `b.x → a.x`) are both checked:
a way the values contradict is rejected, and if both ways hold, both stay unverified with
`reason: "direction"`, since nothing says which way the reference runs.
The check has its own deadline inside the source's timeout, at most 200 engine probes of at most 2 s each,
and holds at most 64 MiB of read rows; nothing it stores holds a value, only names, counts and ratios.

A shortened entity name with a complete key suffix (for example `cust_id` to `customer.id`)
can be recovered in profile mode when at least ten distinct child values are checked, every value
matches, and all other candidate parents are ruled out. Missing or excluded data, an ambiguous
parent, or candidate truncation leaves the weak candidate out of the preview.

The approximate ten-value threshold also has a complete-data exception for a single-column
reference with a class, class-and-key, or explicit role name. At least four distinct uncut values
must be read from the entire child table, every value must match the declared parent key, and
the remaining candidate must have an unambiguous parent and direction. Same-key coincidences,
self-references, incomplete samples, and composite joins retain their existing verification rules.

A value-only text relationship may also be discovered without matching column names. A fully read
child must contain at least four distinct, uncut text values with alphabetic characters, all found
in a single compatible declared key. Numeric-looking text domains remain outside this rule. Text
identifier candidates admitted by semantic profiles require at least ten checked values, exact
inclusion and a single possible parent before being offered.

A bounded second pass reconsiders named parents after all first-choice candidates for the same
child columns have been contradicted. It also checks alternate declared unique groups and, in a
keyless table, a table-named observed integer identifier whose complete domain is non-null, unique, uncut,
and the only qualifying identifier column. Observed keys are evidence about the profiled data,
not enforced constraints. These recovery candidates require exact inclusion from a fully read
child into a fully read unique parent and a single viable parent. Qualified composite names map
each component individually to one parent key column, then verify the entire tuple. Composite
recovery requires at least ten distinct tuples.

Candidate retention uses a bounded ranked queue and one column's tied best candidates at a time.
Parent name tokens are prepared once. The second pass caches complete domains and abstains if its
key, work, copied-value-cell, candidate or deadline budget is exhausted. Child-domain caches are
released after each child container. This abstention is surfaced as `recovery_limited`.

| Source | Parent read in full | Asked of the engine | A value is sent as |
| --- | --- | --- | --- |
| SQLite | compared in memory | yes | a bound parameter, compared as SQLite compares the columns |
| Postgres | compared in memory | yes, under `statement_timeout` | a bound parameter cast to the key column's type |
| ClickHouse | compared in memory | yes, a time limit that throws | a query parameter cast to the key column's type |
| MongoDB | compared in memory | yes, single-field keys, under `maxTimeMS` | the BSON type the key field holds (ObjectId, string or number) |
| Neo4j | compared in memory | no: `unsupported` | — |

A value the key's type cannot hold, or two values the engine compares equal, makes the probe
`unsupported` rather than counting a miss. The discovery reply reports `links: {verified, unverified,
rejected, junctions, candidates_cut, recovery_limited, kept_cut, probes, probes_cut, written}`. The verdict is stored per
source and schema (`aikoql:source-links`); the same verdict on the same data writes nothing.

The preview and a recorded run then choose links the same way: within a source whose check applies to its
current schema, a checked link replaces the name rule's from the same column to the same table; every
other name-rule link (to a table the check did not try, from a column it did not look at, or across
sources) stands, unchecked. An unverified profile-only candidate stays out of the preview and recorded
proposals until verified. A checked link whose name another link from its table already has is renamed
`<name>_<column>` (then `_2`, `_3`, ...), since links are matched by name on publish. Rejected links are shown apart in
`rejected_links` (what was measured, no score) and never proposed; a link over a composite key is shown
in `composite_links` (whole only in its `join`, so it is not offered for Accept) and recorded with its
whole join; `junctions` names the tables whose key is made of their links. A checked link carries `predicate`, `join {from, to, cardinality}`, its
`signals`, `score`, `policy_version` (`suggest_links/2`) and `verification {status, reason, method,
checked, found, observed_at}`. A recorded run that used a check names its digest and the
verification policy (`verify_links/4` for new checks, earlier versions for existing checks), so a new
verdict on an unchanged schema is a new run.

## Recording what discovery proposes

The preview shows suggestions and writes nothing. To keep them, with their evidence, record a run:
`POST /api/v1/sources/proposals {sources, type_model?, type_model_budget_ms?, tenant?}`. It stores one record per proposal (a key, a link, a
class merge, and each class, mapping, property definition and relationship of the draft), one record per
piece of evidence behind them, and one record for the run, all in one transaction: a run is stored whole or
not at all. The response is
`{run, proposals, evidence, written, already_recorded, fingerprints, warnings}`.
Over MCP the same call is the `record_discovery_run` tool (same arguments), admin only. Over the network the token's tenant applies and `tenant` is ignored: a tenant's token records in
its own tenant, and a token with no tenant records only untenanted sources.

Studio's **Record proposals for review** returns an **Open review** action that opens the run in
Ontology → **Review discovery evidence** and moves keyboard focus to its proposal list.
`POST /api/v1/ontology/review-run` pages the run's manifest
or one member's evidence (1–100 per page). The candidate and every displayed
evidence record show their versions. Studio loads every evidence page before
enabling **Approve** and sends `expected_target_version` plus
`expected_evidence_versions` to `POST /api/v1/ontology/review`. The kernel
refuses a decision when any of those versions changed, including a change
between the initial read and the write lock. Review records a decision; source
publication remains a separate explicit action. A review-run page reads at most
100 proposals; each state is a bounded predecessor lookup in the persisted
decision index. On upgrade, the kernel backfills that index in fixed pages before
serving reviews, including proposals with long histories.

- **What is recorded.** Only what discovery proposes from the sources' recorded schemas. The owner's merges,
  keys, links and assertions are decisions, made on publish, and are not proposals.
- **Machine-derived.** Every record is stored as derived by discovery (`authority: agent_derived`,
  `epistemic_status: inferred`; evidence `observed`), never as a person's assertion: recording a run
  approves nothing.
- **Scores, not confidences.** Each proposal keeps the suggester's number as `score`, with the
  `policy_version` that computed it and its per-signal parts. None of these numbers is calibrated, so none
  is stored as a confidence.
- **Evidence holds names, never values.** Evidence records say where something was seen and why (a column's
  name, a declared key, a naming match), with counts. No row value read from a source is stored, in any mode.
- **Links.** A run proposes every link the preview shows, and also links to keys the same run only
  suggests, each with that key's own proposal. The preview shows links only to declared or pinned keys, so
  a run over sources without declared keys still proposes how they connect.
- **Impact.** Each proposal says what publishing it would do to the published ontology the run read:
  `new`, `already_published` or `conflicts_with_published`.
- **Ids come from content.** The same proposal from the same tenant always has the same id, so recording the
  same sources again (same schemas, same published ontology) is the same run and writes nothing
  (`already_recorded: true`). A changed schema or a publish in between makes a new run: proposals it sees
  again gain its evidence as one new version; ones it adds nothing to are left alone.
- **Only discovery writes them.** These records and the `EVIDENCES` edges between them can't be written,
  changed, retyped, merged or superseded through any other route or tool (`403`, `ONT-SEC-001`). They can
  be forgotten; a later run that sees an erased proposal proposes it again.
- **Tenants.** A run is recorded in its tenant. Another tenant's records read as not found, exactly like an
  id that was never stored.
- **Size.** One run names at most 200 sources and records at most 20 000 proposals (`ONT-GOV-002`); all
  166 Spider databases in one run make 6 626 proposals with their declared foreign keys, and 5 845 without them.
- **Terms.** Where the naming dictionary expanded a spelling (`qty` → quantity), the run proposes a term
  that lists every spelling it saw across the run's sources and how many names use it, with up to the first 50 of
  those containers and fields as evidence. A name the
  dictionary left alone, or changed only in case, proposes nothing. The run's policies record the
  dictionary's version (`terms/<version>`).
- **An optional type model.** `type_model: true` asks the configured `[chat]` model about the fields no
  detector typed (refused when none is configured). It is told only table and field names, declared types,
  masked patterns and counts, never a value; an excluded or unread field is sent by name only. At most
  1 000 fields per run, 50 per request, all within `type_model_budget_ms` (default 30 000, at most
  120 000). Its answer is kept only if every request answers in time and names only the fields it was
  asked about and types from the list above, at most one per field; otherwise all of it is dropped with a
  warning and the run records the deterministic result alone. Kept answers are semantic-type proposals
  with basis `model_assisted`, the model's provider and name as evidence, and no score; the run's
  policies record `type_model/<prompt version>:<model>`. The reply's `type_model` says what happened.
  Whether it helps depends on the model. On 200 sampled benchmark columns the detectors alone get 175
  right; with Claude Sonnet 5.5 the run got 178, with Claude Haiku 5.5 171, and with DeepSeek flash 135
  (2026-12-07, `benchmarks/results/ontology/2026-12-07-type-model-dev.json`). Use a model that answers
  without extended thinking: with thinking on, one request took up to a minute and runs at the default
  budget were dropped (for DeepSeek, the model name `deepseek-chat` answers with thinking off).
- **Merge suggestions** stop at the best 200 by score, in the preview and in a run alike; past that, both
  say how many were left out (`ONT-GOV-003`).

## Reconciling sources: claims and contradictions

Two sources often describe one thing (a CRM account and a risk engine's decisions about it). Declare
what each asserts, then resolve:

- `assertions: [{"from": "crm.accounts.id", "class": "Account", "properties": {"status": "status"},
  "rank": 20}, {"from": "olap.account_risk.account_id", "class": "Account", "properties":
  {"decision": "status"}, "rank": 5}]` on `POST /api/v1/sources/ontology`: rows of that container are
  claims about the `Account` named by that key column. **The lowest rank is the most authoritative.**
- `POST /api/v1/sources/resolve {"class": "Account"}` (after importing the containers) writes, under
  reserved types, one `aikoql:canonical` per entity, one `aikoql:source-identity` per claim (rule
  `exact-key`, confidence 1.0, edge `RESOLVES_TO`) and one `aikoql:contradiction` per property the
  sources disagree about, naming both values, both sources, the rule and the winner
  (`MATCH aikoql:contradiction RETURN *`). Equal ranks leave it `open` and the entity claims no value.
- Only an exactly equal key merges. A source giving one key several rows is reported `ambiguous` and
  contributes nothing (expose the latest row through a view); case or whitespace variants are listed in
  `proposals`, never merged. Re-running changes nothing, the import order is irrelevant, and a
  contradiction the sources stop having is retired.

## Importing

`POST /api/v1/sources/import {source, containers}` copies chosen, already-discovered tables as objects typed by
the **physical** container name, tagged `src:<source>`.

- Supported for every kind. Values keep their exact form: Postgres `numeric`, timestamps, `uuid`, `json`, arrays
  and enums are read as text and parsed (a decimal past 15 significant digits stays exact text, never a rounded
  float; timestamps are UTC, `ISO` style); MongoDB keeps `_id` as a property and writes Decimal128 and dates
  as text; ClickHouse reads each cell by its declared type (UInt64 and 128-bit integers, decimals and `nan` as
  exact text).
- **Neo4j** is read as a graph: the nodes of the chosen labels (capped, in `elementId` order) and the
  relationships whose *both* ends were imported; a relationship's properties ride on its start node as
  `rel:<TYPE>` lists tagged with the target's KOID. A node with several labels is one object.
- **ClickHouse** is one `SELECT … ORDER BY <sorting key> LIMIT cap+1`, so the rows are a single consistent
  snapshot as of the query's start, streamed with row, per-row and total-size bounds. `ReplacingMergeTree` and
  `CollapsingMergeTree` tables are read `FINAL` (rows are their latest versions) and keyed by their sorting key;
  any other table's rows are identified by content (a 128-bit hash), so an updated row is a *new* object and
  identical rows collapse. A reply that is cut short or unparseable is an error, never a smaller table. Views
  import too; for a very large table raise `import_max_rows` knowingly.
- Idempotent: identical rows write nothing; a changed row updates in place.
- **Capped and synchronous.** Default 10 000 rows per container; the response says which containers were cut
  (`truncated`). Commits are per row (~270 rows/s on the v2 engine), so raise `import_max_rows` knowingly.
  Use the CLI for bulk loads.
- A type that already holds objects from another source, or from a CLI import, is **skipped with a reason**
  rather than overwritten (object identity is `(container, primary key)`).

## REST

| route | role | |
|---|---|---|
| `GET /api/v1/sources[?tenant=]` | admin | configured sources + last run |
| `POST /api/v1/sources/discover` `{source, mode?, budget?, tenant?}` | admin | read and record the schema (and, with `mode: "profile"`, the profiles and the link check) |
| `POST /api/v1/sources/profiles` `{source, tenant?}` | admin | the profiles the last profile run stored |
| `POST /api/v1/sources/ontology` | admin | preview / publish |
| `POST /api/v1/sources/proposals` `{sources, type_model?, type_model_budget_ms?, tenant?}` | admin | record what discovery proposes |
| `POST /api/v1/sources/schema-history` `{koid, before?, at?, limit?, tenant?, legacy?}` | admin | bounded table revisions or an exact revision; timestamps are strings; `legacy: true` reads unverified pre-provenance history only |
| `POST /api/v1/sources/schema-tables` `{source, after?, limit?, tenant?, legacy?}` | admin | bounded pages of recorded table names and IDs, including dropped tables; `after` is a table ID cursor; `legacy: true` lists unverified pre-provenance records only |
| `POST /api/v1/sources/import` `{source, containers, tenant?}` | admin | copy tables |
| `POST /api/v1/sources/register` / `update` / `remove` | admin | runtime registration (see above) |

Recorded table pages use a tenant-and-source index of discovery-authored records. A database
upgraded from a release that allowed generic admin edits to source metadata starts with an empty
trusted source catalog. Run Discover for each configured source to re-record its current schema.
Studio's **Legacy unverified history** button reads older table revisions separately, including
dropped tables. The API requires `legacy: true` for that read-only view and labels its records
`legacy_unverified`; neither the list nor its revisions establish connector origin or become
discovery input. A trusted record is refused by the legacy history path, and an unverified record
is refused by the trusted history path. Historical revision reads check the current head and every
examined revision for tenant and read access. The legacy list scans at most `limit + 1` IDs in the
tenant's type index per call, so sparse sources can have an empty page with a next cursor.
Both catalogs check a deployed type-wide Read Deny before scanning, including when a source has no
tables. If any candidate or lookahead row is unreadable, they refuse the page without returning a
cursor or count.
The upgrade removes old trusted-index keys in bounded pages. Subsequent discovery retains tombstoned table
heads in the source catalog. Discovery metadata is
excluded from background embedding so a schema revision changes only when discovery records it.
Its source prefix is an HMAC under a database-local key, so an encrypted source name is not
written into an index key. The key is persisted with the store and travels with replication.
The generic remember, transaction and lifecycle paths reject recorded source-schema writes;
generic deletion rejects trusted source rows but permits admin hard erasure of legacy unverified rows.
The in-process connector writer carries the source grant. As with the importer grant, an
embedder that opens the kernel and owns its storage is trusted, while REST and MCP callers
cannot obtain the grant. Legal-erasure replay after a restore uses the grant to remove source
records before serving the restored store. A restored store uses its own persisted index key; field-key rotation
keeps prior keys for recorded source metadata and does not add schema revisions.

The offline `aikoql restore` CLI reopens the restored store before replaying local legal erasures,
so replay continues its journal. If the target has erasures, the verified backup's final audit
event must be an unchanged prefix of the target's journal. A foreign or diverged timeline is
refused before the swap; this also works for backups from before source-index provenance existed.
`meta.json` is outside snapshot verification and cannot attest lineage. The CLI restores from a
private copy of the exact verified rows it checked, so a changed backup directory cannot switch
the image between the check and the swap. Before replacing rows, it syncs an erasure-intent sidecar
outside the snapshot. If the CLI stops after the swap, the next CLI restore or server startup
replays that sidecar before serving records, then removes it. A failed replay leaves the sidecar
for the next attempt. Replay also invalidates the old physical-purge marker before consuming the
sidecar, so a restart purges restored bytes even when the new erasure has the old sequence number.
REST and MCP restore refuse before changing rows; stop the server and run the offline CLI command.
Studio displays that operator step beside the backup list.

MCP twins, admin only and in the session's own tenant: `discover_source` (discover), `source_profiles`
(profiles), `source_list` (the listing), `register_source` (`source_register` alias) / `source_update` / `source_remove`
(registration), beside `record_discovery_run` (proposals).

Metrics: `aikoql_source_links_total{status}` counts the links each check found verified, unverified and
rejected, and `aikoql_source_link_probes_total` the engine probes it asked; the audit line of a profile
run ends with `links=<verified>/<unverified>/<rejected>`. Only counts: no column name, link name or value.

Statuses: `400` invalid request / nothing to publish / not yet discovered, `404` source not found,
`409` stale preview, version conflict or `FAILED_PRECONDITION`, `502` the source failed (`source <name>: …`).

## Testing it

The always-on suites use SQLite sources and need nothing else. The live cells run when the
`AIKOQL_TEST_*` variables are set (CI's `connectors` job provides Postgres, MongoDB, Neo4j and ClickHouse):
`AIKOQL_TEST_PG_DSN`, `AIKOQL_TEST_MONGO_URI`/`_DB`, `AIKOQL_TEST_NEO4J_URI`/`_USER`/`_PASSWORD`,
`AIKOQL_TEST_CLICKHOUSE_URL`/`_DB`.

`bash scripts/fuzz-sources.sh [iterations]` runs the seeded fuzz and adversarial suites at volume
(default 50 000). Every suite is seeded; a failure prints its seed. The adversarial capstone
(`tests/source_hardening.rs`) attacks the assembled server: a canary connection string swept through every
response, log and stored file; read-only proof; a 5 000-table source; tenant and role matrices; `SIGKILL`
mid-import then resume; a silent source; and route fuzz.

## Known limits

- Result rows are not renamed to canonical property names (see Querying).
- MongoDB and Neo4j schemas are samples: a field absent from the sample is not reported.
- The shared `id` property definition widens to `Text` when any source's key is not an integer (a Mongo
  ObjectId `_id`); queries still compare the stored values, so `WHERE id > 10` works on integer ids.
- Merge suggestions need a class-name signal or two shared exact field names to be considered, so two
  containers that only resemble each other through contained field names (and nothing else) are not offered.
- Imports of a Mongo collection whose `_id` is the string `"1"` in one document and the integer `1` in another
  collide on one KOID (the id's text is the identity).
- Postgres composite foreign keys become one relationship (with a warning); `FieldProfile` ratios for
  Neo4j are not available (the schema procedure reports types and "mandatory" only).
- Imports are synchronous and per-row committed; see Importing.
- Two sources of the same kind with a same-named table pool their objects under one type; the second import
  is refused, and the ontology preview warns about the shared physical type.
- **Tenant isolation is by request parameter.** REST sessions carry no tenant claim of their own, so the caller
  chooses the tenant, exactly as for the ontology and graph routes. That is why every sources route is admin-only:
  an administrator is a global operator. A source's tenant keeps tenants' data apart, but it is not an
  authorization boundary between mutually untrusting tenants; per-user tenancy would be an auth-model change.
- No Studio form for adding a source: registration is through the MCP tools and REST routes above.
- Removal decides under the store's commit lock, which every write takes (one writing node per database; a
  standby refuses writes), so no ontology can be published between its mapping check and its write. An
  ontology saved *after* a removal that maps the removed name is treated like one naming any unknown source:
  it saves with a warning, and its drift check reports the missing source.
- A registration names a secret that lives on the server (an environment variable or a file); there is no vault
  reference yet.
- Publishing merges relationships by name: a discovered link whose name already connects other classes is
  not added, and the preview says so (`ONT-REL-003`).
- A Neo4j role that may not list indexes or constraints gets none recorded, not "unknown" as ClickHouse does.
- Importing a ClickHouse string column that is not valid UTF-8 fails the import; profiles read such columns.
  Replacing the bytes would change the imported data, so the fix (import as raw bytes, or name the column in
  the error) is still to be chosen.
- MongoDB and Neo4j cannot tell a refused read from other failures, so their profiles say `unsupported`
  where Postgres and ClickHouse say `not_permitted`.
- There is no request to cancel a running discovery; a profile ends at its time budget.
- A link check takes as parents only containers with a declared identity (see Identity keys): a key the
  preview only guesses, and a plain ClickHouse MergeTree sort key, are never parents, so links to them stay
  the name rule's, unchecked.
- Composite links and junction tables are shown and recorded, but publishing takes single-column links
  only (a published relationship joins one column to one key).
- A MongoDB key field seen holding more than one kind of value (strings and numbers) cannot be asked, and
  its links stay unverified.
- The check never compares a text column with an integer key (`'1'` against `1`): such a link is only
  ever the name rule's, unchecked.
- Real data with more than 10% of a column's distinct values missing from its parent (a placeholder `0`
  or `''`, rows deleted from the parent) is rejected as dangling, though the link is real.
- Bare generic-key matches (`a.id → b.id`) are no longer name-rule proposals. A prior
  recorded proposal remains historical; the `suggest_links/3` policy version produces new
  proposals on a fresh run without silently reusing the old name-only rule.
- Historical 2026-12-07 measurement, before `suggest_links/3` (Spider and BIRD, foreign keys
  stripped; release build): on the held-out split, profile mode scored F1 0.838 on Spider against
  0.829 for the old name rule alone (recall 0.878 against 0.802,
  precision 0.801 against 0.859), and 0.917 against 0.936 on BIRD's three held-out databases (one more
  wrong link; both find every true one). Record: `benchmarks/results/ontology/2026-12-07-links-heldout.json`.
- A review decision does not publish a proposal. Source preview and publication
  are separate operations and still require explicit owner action.
