# Property policies

A property policy hides some properties of a type from a principal while
the object itself stays readable. It is a deployed Deny on read with a
property list.

```json
{"tool": "deploy_policy", "arguments": {
  "name": "hide-ssn", "effect": "deny", "principal": "analyst",
  "action": "read", "resource_type": "Person",
  "properties": ["ssn", "salary"]}}
```

Use `except_properties` instead to hide every property but the ones listed.
`principal` and `resource_type` take `*` for "everyone" and "every type".
A tenant-scoped deploy binds only that tenant's objects. Deploying any Deny
needs the admin role.

## What the reader gets

- **Reads**: every read (get, history, scans, queries, search, traces,
  graph walks, job results) returns the object without the hidden
  properties. It also drops the derived summary and embedding, which are
  built from every property, and any edge whose relationship type is
  hidden.
- **Queries**: a query that filters, sorts, groups, aggregates, joins on or
  returns a hidden property is refused with `ACCESS_DENIED`. The refusal is
  decided on the query alone, never on the data.
- **Search**: a reader bound by a rule is scored only on what they may see,
  so a match on a hidden value never ranks or returns an object.
- **Writes**: a write that names a hidden property is refused. A write that
  does not name it keeps the stored value: a masked reader cannot erase
  what they cannot see.
- **Studio**: an object shown to a masked reader carries a "hidden by
  policy" badge. Its tooltip lists the policy's names, never the values or
  which of them this object holds.

The answer never depends on the hidden values: two stores that differ only
in them answer the reader identically.

## Rules that combine

Named lists add up. `except_properties` lists intersect. A rule reaches a
principal through their roles and the roles' parents. Names match exactly
(`SSN` is not `ssn`). Roles and policies themselves are never masked.

`deploy_policy` refuses a property list it could not enforce as written:
both lists, an Allow, an action other than `read` or `*`, or an empty list
or name. A policy written by hand that is malformed in one of these ways
hides **every** property of its type from its principals, so it fails
closed. A binary older than property policies reads any property policy as
a Deny of the whole type, which also fails closed.

## Operating

- `metrics` reports `masked_objects_served`: how many objects were masked
  while answering since the server started. A search or filtered scan masks
  every object it considers, before it filters, so this counts objects
  examined, not only objects returned.
- Each tool call's audit line ends with `masked=N` when masking took part in
  its answer (N counted the same way). The line never names the hidden
  properties.
- A policy change takes effect on the next read, including the results of
  jobs that already finished. The same job request after a change runs
  again under the new rules.

## Known limits

- The server's own services are outside property rules: imports,
  source and ontology configuration, discovery, document bookkeeping and
  triggers' scans. They return only names, counts and ids to a caller. A
  source mapping that copies a column into another class carries the value
  there: give that class its own rule.
- The rules are enforced at the server's wire (MCP, REST, Studio). Rust code
  that embeds the kernel is trusted like an admin: it can build an internal
  subject, and the kernel's job methods take a job id with no caller, so an
  embedding server must check that a job belongs to its caller, as the MCP
  tools do.
- An erase follows "derived from" links even when a rule hides them, because
  an erasure must reach everything derived from the record.
- `prove` withholds the chain head hash from a reader any property rule
  binds: the hash commits to every payload, so it could check a guess at a
  hidden value. The verdicts (`chain_valid`, `signatures_verified`) stay.
- Hidden property **names** are not secret: the refusal message, the Studio
  badge and the schema views name them.
- The journal feeds (`subscribe`, `replay`) and the proof export carry no
  reader and are not masked: grant them only to principals no property rule
  needs to bind.
- Extensions (evidence, derivation notes) are not masked. Do not quote a
  hidden value into one.
- A masked reader's searches scan instead of using the search indexes.
  Expect them to be slower on large stores.
