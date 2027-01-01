# AGENTS.md — working on aikoql

Read this first when starting work on this repository. The canonical
documents live in `docs/` — this file is an index with a
current-vs-historical status, not a second copy. Agent-facing product docs
(using aikoql as an MCP server) are `AGENTIC-QUICKSTART.md` /
`QUICKSTART.md`; this file is for developing the system itself.

## What this is

AikoQL is an agent-first knowledge database: one kernel combining graph,
vector, and text storage with epistemic machinery (authority-graded
assertions, KOID version lineage, contradiction → Conflict → resolution,
hash-chained audit, `AS_OF`/`HISTORICAL`/`EPISTEMIC` queries) on the
aikoql-v2 LSM storage engine, with an aikoql query language, an MCP server,
and a Python SDK. The competitive position is measured, not claimed — see
the architect review.

## Start here (current docs)

| doc | what it is |
|---|---|
| `docs/IMPLEMENTATION-PLAN-LAUNCH.md` | **the active plan** (branch `feature/aikoql-db-launch`) — launch factors + phases S (storage-V2-only consolidation), CI (three-workflow redesign), L (TDD-001..034 correctness matrices) |
| `docs/TESTING-PLAN-LAUNCH.md` | the active test plan — RED→GREEN mechanics, standing rules, benchmark schema |
| `docs/IMPLEMENTATION-PLAN-AGENTIC.md`, `docs/TESTING-PLAN-AGENTIC.md` | **the next plan** (2026-10-30, post-launch) — AG-01..62: agent surface (tool profiles, one `recall`), one memory store + scopes + sampling extraction, ANN/indexed filters at 1M, trust debt (Ed25519, KEK rotation), multi-agent, platform, ecosystem; each milestone with its evidence, RED and gate |
| `docs/PR6-TDD-DISPOSITIONS.md` | historical PR6 review dispositions (R3-001..005, R2-008, follow-up milestones) |
| `docs/PRODUCTION_READINESS_AUDIT.md`, `docs/SUPPORTED_DEPLOYMENT_MODES.md`, `docs/HA_FAILURE_MATRIX.md` | productionisation Phase 0 (2026-11-11): evidence-based gap audit, what may be run together, and fault scenarios vs tests — read before any HA/identity/ops hardening |
| `docs/RUNBOOKS.md`, `deploy/prometheus/aikoql-alerts.yaml` | operator runbooks, one section per alert rule (PROD-7); `tests/helm_chart.rs` pins that every alert links a section and reads a series the server exports |
| `docs/ARCHITECT-REVIEW-2026-09.md` | project-level assessment vs the agentic-DB field (2026-09-20) |
| `docs/first-class-db-roadmap.md` | the honest primary-DB roadmap, phases 0–5, evidence-gated triggers |
| `docs/MRFC-0005-System-Architecture.md` | system architecture |
| `docs/MRFC-0001-Knowledge-Object-Model.md` | the knowledge object model |
| `docs/MRFC-0011-Knowledge-Syscall-ABI.md` | syscall ABI |
| `docs/AIKOQL_Storage_Engine_V2_Production_Design.md` | the v2 storage engine design (the only engine, per the launch plan phase S) |
| `docs/STORAGE-BACKENDS.md`, `docs/STORAGE-ENGINE-ARCHITECTURE-DECISION.md` | backend history — **being superseded** by the storage-V2-only decision; treat as historical once phase S lands |
| `docs/server-contract.md`, `docs/transaction-contract.md`, `docs/version-compatibility.md` | wire/transaction/version contracts |
| `docs/MRFC-0020-Encryption-Key-Management-Architecture.md`, `docs/checksum-threat-model.md` | security: key management, checksum guarantees and non-guarantees |
| `docs/MRFC-0060-Constraint-Engine-HLD-LLD.md`, `docs/MRFC-0070-Agent-Knowledge-Interface-and-Engineering-Knowledge-Compiler.md` | constraint engine; knowledge compiler |
| `docs/SOURCES.md` | external data sources: `[[sources]]` config, schema discovery as knowledge, the preview/merge/publish ontology flow, import, security model, `scripts/fuzz-sources.sh` |
| `docs/CHAT.md` | the Ask chat: `[chat]` config, the grounded query→answer flow, serving the model, known limits, `scripts/chat-eval.py` |
| `docs/sdk-proxy-decision.md` | why the Go/TS/Java SDKs and cluster proxy were deleted (re-adopt triggers included) |
| `docs/IMPLEMENTATION-PLAN-PHASE5.md`, `docs/TESTING-PLAN-PHASE5.md` | the M0–M47 campaign record (shipped; ledger rows and traps) |

## Repo conventions (agents must follow)

- **TDD**: RED first (real failing evidence — an assert or a measured
  counter), then GREEN, then docs. One milestone = one commit set
  (test(RED) → feat → docs).
- **PR6 disposition evidence**: `docs/PR6-TDD-DISPOSITIONS.md` is a historical
  review record. Run `python scripts/dogfood-review-loop.py full` when updating
  its compiled section; CI checks the section against the doc edit. Ordinary
  feature commits do not re-stamp this document.
- **Gates** (run before declaring anything done): the `scripts/check-*.sh`
  chain (architecture hygiene, red archives, skip drift, test-env hygiene,
  shuffle wiring, RustSec advisories — `cargo install cargo-audit --locked` to run it locally) + `cargo fmt --check` +
  `cargo clippy --workspace --all-targets -- -D warnings`.
- **Test hygiene**: no unseeded RNG or bare `set_var` in test code
  (`scripts/check-test-env-hygiene.sh`); env-gated cells register in
  `tests/gated.toml` with a reason and an `ungated_by` home.
- **Benchmarks**: laptop runs only the quick cells; 1M-scale rides CI.
  No performance claim without a structural metric (allocs/bytes/decodes)
  or a reproducible benchmark; no absolute timing pins on shared runners.
- **Rust guidance**: `.claude/skills/rust-coding/SKILL.md` (invoked as
  `/rust-coding` in Claude Code) — error classification, optimization
  discipline, scalability patterns, the verified trap ledger.
- **Pushing**: an agent may push its own branch once review-policy stages 0–6 and the local
  gates (`scripts/prepush.sh`) pass on that exact tip; the CI-only jobs are checked at stage 7. Never force-push, never rewrite history, never merge a
  PR; merging is the owner's call.
- **Residue**: commit-message files and smoke sidecars are deleted after
  the commit lands; `scripts/clean-residue.sh` exists for target/ sweeps.

## Review policy (every SDLC task)

Goal: no blocker is found after a change is handed over for review. This applies to every change,
whatever its kind: design, code, tests, docs, config, CI, dependency bumps, releases and incident
fixes. Passing tests show that code does what its author intended. They do not show that the
intent is complete. The stages below ask the questions that tests miss.

A branch may be pushed once stages 0–6 and the local gates (`scripts/prepush.sh`) pass on its tip.
It goes to review only when stage 7 (CI) is also green **on that exact commit**.
Each stage records its evidence (logs, test names, review output), named with the reviewed commit.

| Stage | When | What | Exit rule |
|---|---|---|---|
| 0. Plan review | before writing anything | Answer the boundary checklist below for the planned design; a second reviewer checks the answers | No item left unanswered. A boundary that can't be met is raised with the owner now, not after the build |
| 1. Build | during | TDD RED-first (above); tests enter through the production entry points | As above |
| 2. Red team by test | feature complete | A fresh reviewer with no build context gets only the public surfaces and the documented claims. Their job is to write tests that break the claims, not to read the diff | Every broken claim fixed RED-first; every attack test stays in the suite |
| 3. Whole-feature review | after stage 2 | An independent reviewer reviews the whole feature (`main...HEAD` plus the code it calls), not only the diff, using past review comments as examples where they exist (for example `gh pr view 76 --comments`, and the same for 77 and 78), and answers each checklist item with a concrete case or "checked: how" | No blocker or high finding left |
| 4. Second review | after stage 3 | A second independent reviewer reviews the feature and the stage 2–3 results | Same |
| 5. Re-review after fixes | any fix made in stages 2–4 | Stages 3 and 4 run again on the new tip; checking only that the fix works is not enough | One complete round with zero blocker or high findings |
| 6. Merge interaction | after merging another branch in | Check each merged branch's documented claims against the merged code | As stage 5 |
| 7. CI | after push | Full CI green; read every failed job of the last run before the next push | Green, or each red job shown red on `main` too (link the `main` run; fixing it is a separate change). Re-run a job at most once, and only for a named infrastructure failure, never to wait for a pass |

Small changes (a typo, a comment) may skip stages 2–4 only when they change no behaviour, no
claim and no boundary. When in doubt, run the stages.

### Boundary checklist

Answer each item for the change, with the test that pins the answer:

1. **Forgery.** Can a caller build or call any public type, function, field, endpoint or config
   value with values nothing validated? Is a caller-built object trusted later? When a request
   supplies IDs or version pins, is completeness checked against the stored authoritative set
   rather than against another caller-supplied list? A conditional review that pins evidence
   must also pin its target; otherwise a concurrent target update can change that evidence set.
   An audit actor name is caller-chosen data, never proof that a reserved writer ran; gate
   creation, update, retype, lifecycle and deletion at the shared kernel write boundary.
   Prior-release actor and owner fields cannot retroactively prove writer provenance; keep
   legacy records out of trusted views until a real writer re-records them. A public privileged
   writer that accepts caller-built properties must validate the complete record shape and
   cross-field identity before stamping it trusted; test the writer directly.
2. **Enforcement layer.** Is each rule enforced at the lowest layer that every path goes through,
   or only in one front end that another path skips? Preflight every protected input of a
   composite operation before its first persistent write, including both sides of a conflict.
   When adding a shared resource reservation, enumerate every public creator of that resource
   (CLI, REST/MCP, shell and background paths) and prove they use the same atomic boundary.
3. **Production entry point.** Does every test enter through the real entry point (config loader,
   public API, network handler, CLI), never through hand-built internal state production can't reach?
   Keep hand-built records used at a public writer's boundary aligned with its current validated
   format; test the accepted writer path as well as refusal paths.
4. **Upgrade and restart.** Start from data and config written by the previous release, load them
   with the supported new configuration, read them through the normal path, then restart and repeat
   any rotation or migration. If a trust migration removes old objects from operational indexes,
   test the historical read path after restart, label unverified data as such, and prove it cannot
   re-enter trusted operations. A database opener must distinguish missing metadata from an
   interrupted empty initialization before publishing or cleaning up files. Test missing and
   unreadable root metadata against flushed and WAL-only stores, compare the durable files
   after refusal, then restore the original metadata and reopen.
   A read-only catalog must advance past stale index entries left by
   pre-upgrade retypes without making its page unavailable. When adding a field to an idempotency
   record, retry an unchanged
   previous-release record through its normal entry point; missing new fields must not break that
   supported retry. A newly required seal field must have a verified recovery path for an older
   run that is adopted after restart, not only for an unchanged retry. If a test edits a checked-in text fixture, run its mutation against both LF
   and CRLF or assert that the replacement actually changed the fixture on every platform.
   Build filesystem fixtures from native absolute paths and serialize them into TOML instead of
   interpolating paths into quoted strings; exercise a Windows drive path containing `@` through
   the public source-registration path. Compare configured and canonical paths by native
   components after normalizing accepted separator forms, including ordinary and verbatim
   Windows spellings of the same absolute path. Apply equivalent spellings to canonical
   allow-list targets too, including a configured directory that resolves through a junction.
   If a new index uses a field that a previous release could encrypt, ensure migration never
   exposes its plaintext and fail closed for unverified legacy rows. An in-place restore must
   refresh any store-derived cached secret or index state before serving reads or writes.
   Re-seed the live journal sequence, audit hash, authorization and derived counters from the
   restored store before replaying legal erasures; replay must use the authorized writer for
   protected records. Test a backup with a different journal head, then write and restart.
   Before a restore replaces durable rows, persist any legal-erasure replay intent outside the
   replaced image and sync it. Interrupt immediately after the swap in a CLI test, restart through
   the real server entry point, and prove no erased record is served. If a separate marker says
   bytes were already purged, invalidate and sync that marker before consuming replay intent;
   interrupt after replay too and prove restored bytes are physically purged on restart.
   Test a valid snapshot from before the first journal event as the empty timeline prefix,
   then restore it after an erasure and verify the restarted server still excludes that record.
   Keep the target's exclusive writer lock from reading its erasure set through durable
   replay-intent staging and row swap; a held restore must refuse a competing opener.
   Compare the exact stored journal event bytes for ancestry while holding that lock;
   an audit hash alone does not bind every event field.
   An archive restore that crashes before writing replay intent must leave a durable external
   lock that server startup checks before opening the target. A fenced standby with pending
   erasures must refuse service until a writable recovery path has consumed them. Sync the lock
   file and parent before materialization, resolve final-component path aliases, and check the
   lock in the shared CLI/server opener. Never delete an error target that another writer may
   have claimed while the restore was in progress.
   A fresh image publisher must reserve an absent destination with a no-replace operation.
   An identity check followed by path deletion is not an exclusive reservation.
   When publication returns an open handle, pause before reopening and move or replace
   the published directory. The operation must refuse a changed image and must not
   initialize a missing directory, root, lock, or WAL during that reopen.
   After validating a writable file handle, verify that its durable pathname still
   names that handle before returning it. Test a byte-identical pathname replacement
   after handle verification and a successful write that survives reopening.
   A live restore needs a server-wide admission barrier and a cold rebuild of every store-derived
   runtime component, including encryption keys, authorization, indexes, jobs and ID generation.
   Until that exists, REST/MCP restore must refuse before any row swap; verify the offline CLI path.
   An index key must not expose the plaintext of a field whose encryption policy permits it.
   Exercise insertion, update, and hard erasure with that encrypted identity.
   Maintenance rotations must not create operator-visible domain revisions when the domain
   writer did not run; retain old decrypt keys where needed and verify the revision after restart.
5. **Bounded before budget.** Is any work, allocation or I/O proportional to data the caller does
   not own, or done before a limit is checked? A named lookup should use a point read; a tenant
   list must walk that tenant's index, not materialize all tenants before filtering. Repeat the
   check inside commit locks, where a global scan also stalls unrelated writes.
   When a storage page limits its maximum size, advance until an empty page. Test a short
   nonempty page, then an inserted key before a frozen recovery cursor. Keep durable cleanup
   obligations when metadata or reverse locators cannot enumerate every affected key family.
   Restart with real engine storage at each new recovery phase and inject a pre-commit
   write failure before retiring its cursor or obligation.
   Before retiring destructive progress, independently check the authoritative inventory
   for work a validly encoded cursor could skip. Limit consecutive invalidations of plans
   made outside a lock and test that a writer finishes while the underlying read is held.
6. **Cross-tenant signals.** Can errors, counts, sizes, budgets, ordering or timing reveal another
   tenant's data or existence, or reveal an unreadable object within the same tenant? Preflight
   a type-wide Read Deny before walking an index, including for an empty result. Authorize the
   lookahead before emitting any page cursor; never turn a denied row into a successful empty page.
   A history cursor must not expose an unreadable revision or its
   timestamp. Test an object with one readable version against one with a hidden older version.
   A UI session change must discard the prior user's DOM results, exports and pending callbacks
   before the next user sees the app; test sign-out and sign-in in the same tab. Consume SSO
   hand-off credentials from the URL before showing the app so a reload cannot replay them.
7. **Consistency.** Is every read in one answer taken at the snapshot or version the docs promise,
   including index walks and metadata reads? If a historical/activated version is selected,
   re-read that exact version for the caller while applying current-head access revocations.
   Apply authorization, decryption, then masking on every scan and history path, including
   streaming scans and the public unpaged history method.
   When an index determines authorization, verify its complete inventory at the same snapshot
   before trusting the entries. Test an omitted pointer and a pointer to a still-valid older
   version, and ensure a later policy write cannot publish a view built from either.
   Every journal writer must reconcile a failed acknowledgement after local durability before
   accepting another write. Inject the failure through ordinary writes, transactions, erasure,
   and audit-only admission, then verify the next event's sequence and predecessor hash.
   When proving a derived generation complete, anchor membership to an independent canonical
   inventory at the exact revision. Test an omitted derived entry and a matching reduction in
   its derived count or capacity in the same fixture. If canonical verification issues a proof,
   reject proof reuse across revisions, scopes, or opened runtimes.
8. **Error classification.** Can a failed lookup or a permission error silently become a different
   action (skip, fallback, retry, default)? When a new guard also matches an older invalid record,
   keep the documented error precedence; run the previous-release record tests. If an operation
   classifies an object before acting, authorize that classification for the action it will take:
   a Read Deny must not block a permitted Delete, and a Delete Deny must not be bypassed.
   For text-based error classification, match explicit codes or phrases, not fragments that can
   occur in another message or its hint. Pin both the intended error and a nearby false match
   through the public tool and REST entry points, including retryability. Structured parser codes
   take precedence over quoted caller words; a directory or index read error must not become an
   empty registry, and an upstream service 401 must not be presented as a local session expiry.
9. **Feature interaction.** When branches merge, do the claims each branch makes still hold in the
   merged code? When one mode of a shared endpoint gains an access guard, test the other mode and
   an empty result under the same policy. When a public tool changes, regenerate its committed
   protocol/SDK registry and check the REST OpenAPI summary and user-facing Studio action for
   the same claim.
10. **No shortcuts on boundaries.** A known limit on a security, tenant, resource or network boundary
    is a blocker. Fix it, or get the owner's explicit yes before handing over.
11. **Post-transition lifecycle.** After a new import, migration or state transition, exercise the
    next normal reviewed edit on the same object. Does its origin and policy state permit the edit
    without allowing a direct caller to claim that origin?
12. **Expansion budget.** Count output and repeated references before cloning or writing. Test an
    input below the request limit whose expanded result exceeds the output limit; both preview and
    persistence must refuse, with no records written. Index repeated lookups and collision checks;
    do not scan the accumulated batch for each candidate, especially under a publication lock.
    Include repeated namespace, source/container, evidence and transaction copies in the budget;
    a count of references alone cannot bound their bytes. Charge each loss-report entry before
    retaining it, including the full escaped descendant path; a final serialization check is too late.
    Once a budget is exhausted, stop sibling loops before formatting paths or comparing values.
    Build a per-list index for duplicate counts instead of rescanning every prefix. A bounded
    index walk must not fall through to an unbounded history scan; use a pinned point read.
13. **Many-to-one mapping.** Can distinct input names resolve to one physical key, slot or target
    and overwrite each other? Test both input orders and any dependent reference through the public
    entry point; refuse ambiguity or report every affected loss. For additive batches, check names
    against the stored head before decoding into maps so an `insert` cannot replace an old entry.
    When building run or retry identity, preserve each input-to-target association; a sorted set
    of targets cannot distinguish assignments swapped between two input names. Check collisions
    against the exact registry lookup key, even when a candidate has a different class. For
    precedence-sensitive lists, seal the original order and test permutations after adoption and
    restart; set equality cannot prove that the published answer matches the preview. Validate the
    registry key on the preview candidate before proposal persistence, as well as at adoption.
14. **Nested loss inventory.** For every accepted schema field, including children of a mapped
    construct, prove a target mapping or record a path-specific loss before strict-mode acceptance.
    Walk unknown object and array descendants to their leaves with escaped path segments;
    a parent-only loss can hide which nested claim was discarded.
15. **Preview-to-commit parity.** Compare every candidate section with the state read after approval,
    adoption and restart, accounting only for explicitly reported, kernel-derived changes. Try an
    approved partial batch: it must not silently publish a different candidate. Bind an immutable
    run manifest to the exact candidate IDs; a matching count does not prove batch membership.
    On an idempotent retry, compare the planned manifest with the stored run and verify its records
    exist before reporting success when that run promises exact import membership. Preserve the
    existing first-run-wins retry contract for model-assisted discovery, whose output may vary
    under the same run identity. For exact retries, compare reviewer-facing record contents,
    not only content-derived IDs; account explicitly for kernel stamps and observation times.
    Approval must pin the current version of every mutable record it relies on, including evidence
    referenced by a proposal even when the caller's review request leaves its evidence list empty.
    The adoption seal must reject missing pins as well as changed pinned versions. A new run that
    reuses a content-derived evidence ID must compare the existing reviewer-facing record before
    recording anything; apply the same comparison on its immediate retry.
16. **Interactive context and attribution.** For every asynchronous UI action, does changing
    tenant, run, selection, or query invalidate pending work and clear the previous detail before
    a failed or successful new load? Typing a new run/query or toggling a mode must invalidate
    immediately on input/change, before the next Load/Run click; release a held old response
    after the edit in the browser test. Programmatic selector or run changes need the same
    invalidation as user events, including during startup on every panel with a tenant-attributed
    read; check both the active panel's loaded content and its selector. Version each request when a user
    selects a different page or revision of the same record; a matching ID alone does not
    identify the current selection. Clear old detail and decision controls before loading
    another page of the same run, even if that load fails. Test both response orders with held browser requests.
    If an action submits a version-pinned set from paged data,
    keep every decision unavailable until all pages are loaded and recheck completeness in its
    handler. Bind each editable draft to its own scope and base revision; a delayed validation
    cannot enable publishing after a selection change. Before a reload replaces dirty form
    fields, ask whether to discard them; if the user declines after a newer head arrives,
    keep the text visible and block validation and publication under the changed base.
    Programmatically opening another scope must clear that scope's ontology display before
    a failed or delayed load. Every reload clears the previous ontology details and disables
    its actions before the request, including a failed reload for the same tenant; preserve
    unsaved draft text only as an invalidated, unsaveable form. After an awaited follow-up read, recheck context again before
    reporting success; the read may have discarded its stale response while the caller continues.
    On a scope change, clear every tenant-attributed detail, history, status and action selector,
    then reject late responses from the previous scope. Check pending actions while their panel
    is hidden: a header change can alter that panel's selector without advancing its own request
    epoch. Invalidate every hidden panel when its selector changes programmatically, and bind
    each response to the scope captured when its request started. Give each result
    surface, including Query exports, Graph nodes/tooltips and Ask answers, a clear-on-change
    path and a post-await generation check. Test direct panel selectors and header propagation
    with a held response; re-enable controls whose previous request was invalidated. Two requests
    for the same tenant, run, or source can finish in reverse order. A changed checkbox,
    declaration, or editor field invalidates a
    preview and its publish pins immediately; a successful write invalidates the old loaded
    revision even when the owner declines to discard another form's unsaved draft. Treat a
    confirmed server write separately from stale UI rendering: a newer input or request may
    suppress an old success message, but must never suppress revision invalidation. Successful
    query writes also need an origin-labelled acknowledgement if their result panel
    was invalidated. Check every action sharing a write-capable route, including alternate
    result views, for both immediate and delayed write acknowledgements. A same-tenant ontology
    reload invalidates semantic playground answers. Refreshing a catalog invalidates every
    dependent selection, detail, preview and held query before replacing its entries.
    After a confirmed ontology write, clear every display derived from the prior revision even
    when a dirty draft makes the user decline the refresh; preserve the draft text but disable
    its publish action. A history control must enumerate persisted records independently of
    truncated live summaries, including deleted heads, with bounded pages. Index such pages by
    every selection key (tenant and source here), and prove their provenance before indexing:
    historical reads must remain available after the live registration is removed, with read
    failures kept distinct from a genuinely absent historical record. Keep a direct UI history
    lookup reachable after the source leaves the active list. Caller-created records must not hide
    another source's history. Clear preview and Publish pins when a source list reload removes
    their source. A refresh
    triggered by a successful Discover/Profile action must preserve that action's result while
    still invalidating an older preview. A held Discover or Import that commits after a list reload
    must acknowledge its original source and tenant; Discover must refresh the list again after
    the commit, even if a later profile read fails. Clean old index keys on upgrade in bounded pages and
    fail closed on a standby until its marker arrives. Background writers
    must skip records whose version is an operator-visible schema revision. A successful decision,
    proposal recording or publication remains acknowledged with its original scope and ID when
    the selected item changes, and any old summary row is refreshed or cleared. After a decision
    refresh awaits a detail read, recheck the selected page before replacing its rows.
    A write completion shown inside a selected detail must also match that exact item; preserve
    an origin-labelled notice elsewhere if the selection changed while the write was pending.
    After a committed decision, invalidate any in-flight list read started before that commit;
    otherwise an older pending row can return after the list was cleared.
    Graph document pickers and document views must honor the selected tenant, including entry
    from another panel. When setting a select before its options load, ensure the selected value
    can actually be represented before deriving a request filter from the control. Rebuilding
    tenant selectors after an asynchronous list response must
    preserve local choices made while that response was pending. Serialize repeat Publish and Save
    clicks while a write is in flight, including after validation and while a panel reloads.
    Scope the flight guard to the write's tenant: a held write must not block another tenant's
    editor, and an old completion must not unlock that tenant's pending write. Capture
    input values just before replacing their controls after an awaited preview. Include the
    selected tenant explicitly in every write or discovery body, including previews.
    Label results with the version in the
    response that produced them, never a cached panel version. Exercise these cases through the
    real browser; the Studio Chrome suite runs in `scripts/prepush.sh` for every feature.
17. **Build-stage isolation.** Does a test or local build load publishing-only extensions or
    plugins while reading its project model? Keep packaging and signing tools in an explicit
    release profile, and pin both the ordinary build and release activation in a local gate.
    Isolate process-wide resource measurements in a dedicated test executable. Before sampling
    after asynchronous shutdown, check the worker-exit condition with a deadline.
    Fuzz target assertions must use the public decoder's contract for malformed field types;
    add each minimized crash input as a deterministic seed so a short smoke catches it.

18. **Public names and retries.** Does every externally promised tool name appear in `tools/list`
    and reach the same authorized dispatcher path? For register or create calls that clients may
    retry, send the exact request twice through that path and assert stable identity and version;
    change one field and require an explicit update or conflict. Check audit and external effects
    as well as the response, and repeat after restart when the registration is durable.

19. **Cross-service identity and response state.** Before relaying a request, bind the asserted
    tenant and roles to live server-side grants; refuse deleted users, failed grant reads, URL
    credentials and upstream redirects. A browser panel must invalidate held responses when its
    session, tenant, selection or input changes, refuse malformed success bodies, and cap work
    before building DOM. Test a real relay and held browser responses.
    For cookie writes, exempt a URL credential from CSRF only after parsing an exact credential
    key and proving that credential is the one used. Never use substring matches on raw paths.

Items 11–19 are required review gates for every feature, including adapters, migrations and
governed writes. The reviewer records the public test or concrete counterexample for each item.

Docs, config and release changes use the same list. For example: does the doc claim more than the
code does (1, 7)? Does the new default hold on upgrade (4)? Does the release artifact reach the
production entry point the tests used (3)?

### Learning loop

Every blocker a reviewer still finds after hand-over counts as a miss of this policy. In the same
fix round:
1. add the missed class to the checklist;
2. add a generic test or gate that catches the class in every feature, not only this one;
3. log the miss in `docs/REVIEW-MISSES.md` with its date, change, class and the item or gate added.
   Record the process miss only, not design detail.

The measure is blockers found after hand-over per change; the target is zero. A blocker is never
closed by narrowing a doc or by writing a known limit into the code without the owner's yes.

## Layout

| path | what |
|---|---|
| `crates/kernel/` | types + storage + security + transactions — every other crate depends on it |
| `crates/storage/aikoql-v2/` | **the storage engine** (LSM: memtable/WAL/segments/compaction/snapshot) |
| `crates/engines/` | graph, vector, scheduler, semantic, reasoning |
| `crates/compiler/`, `crates/runtime/` | aikoql language → KIR → planner → runtime |
| `crates/services/api/mcp/` | the MCP server (stdio/TCP, auth, tenancy) |
| `crates/services/api/mcp/assets/studio/` + `src/studio.rs` | **Studio** (the web console). `studio.rs` = HTML shell + headers; `app.js` = the app script; `editor.js` / `vis-network.js` = vendored libs built from pinned versions (`scripts/build-studio-assets.sh`, committed, embedded in the binary — no CDN at runtime; this is the repo's only npm build step, needed only to bump a lib). Rules the tests enforce: every value concatenated into markup goes through `esc()` (exhaustive lint over `app.js`); **no inline `on*=` handlers or inline scripts** — markup names an action (`data-click`/`data-change`/`data-input`) resolved by one delegated listener against the closed `ACTIONS` table (CSP is `script-src 'self'`; a missed handler silently does nothing); the token travels in an `Authorization` header, never a URL; assertions read `page_for_tests()` (shell + scripts), not `STUDIO_HTML` alone. `tests/e2e/studio/` is a real-Chrome click-through run by `scripts/prepush.sh` (not CI) |
| `crates/protocol/native/` | the D-15 framed binary protocol codec — zero-dep, §6 wire format, spec in `docs/NATIVE-PROTOCOL.md` |
| `crates/sdk/fault-proxy/` | the D-16 §18 fault proxy — one instance = one fault mode, two blocking pump threads + a shared Mutex; the matrix test is `crates/sdk/rust/tests/fault.rs` |
| `crates/sdk/{python,go,rust,typescript,java}/` | the first-party SDKs — Python, Go, the Rust reference (D-12), TypeScript `@aikoql/client` (D-13), and Java `com.aikoql:aikoql-client` (D-14); all five run the shared conformance runner (`scripts/sdk-conformance.sh`) |
| `crates/ingestion/`, `crates/providers/` | document ingestion; postgres/sqlite/mongo/neo4j import providers |
| `crates/certification/`, `benchmarks/` | certification suites; benchmark harness |
| `scripts/` | every CI gate + the dogfood loop + benchmark tooling |
| `kb/` | the dogfood knowledge base — the repo's own aikoql plugin serves it over MCP (P1-8); `kb.artifacts` is untracked local state |
| `.github/workflows/` | ci.yml (correctness + gates + the CI-03 perf-smoke/coverage-floor jobs), benchmark.yml (the one benchmark owner, CI-02), release.yml — consolidated from baseline-guard/benchmark-nightly/perf-smoke/coverage-floor by the launch plan's phase CI |

## Historical (cite, don't edit)

`docs/archive/`, `docs/red-archive/` (captured RED evidence), the
`AIKOQL_*_TDD.md` certification docs, `docs/certification/`, `docs/qa/`,
and the phase plans `IMPLEMENTATION-PLAN{,-PHASE3,-V2}.md` record shipped
history. Phase S of the launch plan will archive further v1-era artifacts;
check its status before trusting any v1-era doc.

## CI map (current)

- `ci.yml` — fmt, clippy, tests (Linux+Windows), dependency-dag gates,
  SDK contract, docker/plugin/e2e/connector smokes, and the CI-03
  `perf-smoke` + `coverage-floor` jobs (always-run with a fast exit on
  non-matching paths — required checks never pend, the review's §16 trap)
- `benchmark.yml` — the one benchmark owner (CI-02): weekly shuffle/benchmark/competitor-scale; guard job = 1M gate-5 self-regression vs the committed v2 baseline (fresh-twin upload, S-03); self-regression-main = 100K gate-5 on push to main
- `release.yml` — tag-driven version gate + builds + npm/ghcr/pypi
