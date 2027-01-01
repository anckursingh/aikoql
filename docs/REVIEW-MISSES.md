# Review misses

The learning loop of the review policy in `AGENTS.md`. Each row is a blocker that a reviewer found
after a change was handed over for review: a miss of the policy. It records the class that was missed
and the checklist item or gate added so the class is caught in every change. It records the process
miss only, not design detail.

| Date | Change | What was missed | Class | Checklist item or gate added |
|---|---|---|---|---|
| 2026-12-12 | #76 | A rule was not enforced at the lowest common layer | Enforcement layer | Item 2 |
| 2026-12-12 | #77 | A test did not enter through the production entry point; the upgrade path was not exercised | Production entry point; upgrade | Items 3 and 4 |
| 2026-12-12 | #77 | An error was not classified before acting on it | Error classification | Item 8 |
| 2026-12-12 | #78 | A caller-supplied value was trusted without validation | Forgery | Item 1 |
| 2026-12-12 | #78 | Work was not bounded before a limit applied; a boundary limit was accepted as a known shortcut | Bounded before budget; no shortcuts | Items 5 and 10 |
| 2026-12-12 | #78 (found before hand-over) | Claims were not re-checked after a merge | Consistency; merge interaction | Items 7 and 9 |
| 2026-12-16 | #89 | A reviewed import's next governed edit was not exercised | Post-transition lifecycle | Item 11 |
| 2026-12-16 | #89 | Repeated references expanded beyond the output budget before persistence | Expansion budget | Item 12 |
| 2026-12-16 | #89 | Distinct names resolved to one physical key without a collision check | Many-to-one mapping | Item 13 |
| 2026-12-16 | #89 | Accepted nested metadata was omitted from the strict loss inventory | Nested loss inventory | Item 14 |
| 2026-12-16 | #89 | The reviewed candidate and committed definition were not compared section by section | Preview-to-commit parity | Item 15 |
| 2026-12-16 | #89 | An additive batch could overwrite a stored declaration with the same identifier | Additive identifier collision | Items 13 and 15 |
| 2026-12-16 | #89 | Pairwise collision checks made a bounded batch quadratic under the publication lock | Repeated batch scan | Item 12 |
| 2026-12-16 | #89 | Swapped input-to-source assignments reused one proposal run identity | Association erased by deduplication | Item 13 |
| 2026-12-16 | #89 | Batch adoption checked only proposal count, allowing a later proposal to replace one recorded candidate | Missing immutable membership | Item 15 |
| 2026-12-16 | #89 | A same-ID stored run bypassed planned manifest comparison and falsely reported a new import as recorded | Unverified retry shortcut | Item 15 |
| 2026-12-16 | #89 | An approval remained valid after a proposal's provenance changed | Stale approval version | Item 15 |
| 2026-12-16 | #89 | A new run manifest field broke unchanged retries of previous-release discovery records | Upgrade retry compatibility | Item 4 |
| 2026-12-16 | #89 | Exact import retry checks also rejected generic model-assisted discovery retries with changed outputs | Retry semantics by run type | Item 15 |
| 2026-12-16 | #89 | Exact import retries accepted changed reviewer-facing evidence and proposal metadata under stable content IDs | Incomplete record comparison | Item 15 |
| 2026-12-16 | #89 | An imported proposal's referenced evidence could change after approval because empty caller evidence lists produced no pins | Implicit review evidence unpinned | Item 15 |
| 2026-12-16 | #89 | A collision check used a wider key than the runtime lookup index | Registry key mismatch | Item 13 and kernel extension/restart test |
| 2026-12-16 | #89 | A batch manifest compared candidate membership but discarded precedence-bearing order | Ordered manifest loss | Item 13 and kernel permutation/restart test |
| 2026-12-16 | #89 | A construct count ignored repeated string bytes materialized by proposal records | Repeated byte expansion | Item 12 and public persistence budget test |
| 2026-12-16 | #89 | A new run skipped equality checks for an existing content-derived evidence record | Cross-run evidence reuse | Item 15 and generic run-recording test |
| 2026-12-16 | #89 | A fixture mutation assumed LF line endings and did not insert the invalid field on Windows | Cross-platform test mutation | Item 4 and explicit mutation assertion |
| 2026-12-16 | #89 (red team) | An unsupported nested value was represented only by its parent path in the loss report | Incomplete descendant inventory | Item 14 and public adapter leaf-path test |
| 2026-12-16 | #89 (whole-feature review) | A new ordered seal made an older run unadoptable after restart | Manifest upgrade gap | Item 4 and previous-run REST adoption test |
| 2026-12-16 | #89 (whole-feature review) | Nested loss paths were retained before the report byte limit was checked | Report expansion budget | Item 12 and public dbt/Ossie report-budget tests |
| 2026-12-16 | #89 (whole-feature review) | A preview accepted a duplicate runtime lookup key that adoption later refused | Preview/adoption registry mismatch | Items 13 and 15 and public preview/persistence test |
| 2026-12-16 | #89 (re-review) | Recursive report loops continued copying paths after overflow | Work after budget exhaustion | Item 12 and dbt/Ossie bounded-report tests |
| 2026-12-16 | #89 (re-review) | Extension occurrence counts rescanned list prefixes for each item | Quadratic repeated-value scan | Item 12 and indexed multiset inventory |
| 2026-12-16 | #89 (second review) | A bounded active lookup fell through to an unbounded version-history load | Hidden unbounded fallback | Item 12 and activated-version point-read test |
| 2026-12-16 | #89 (re-review) | Reading the activated version after a newer head could bypass current ACL revocation | Historical/current ACL split | Item 7 and revoked-head REST export test |
| 2026-12-16 | #90 (strict review) | A decision control was usable before all version-pinned pages were loaded | Paged action completeness | Item 16 and Studio Chrome decision-page regression |
| 2026-12-16 | #90 (strict review) | A failed context switch left the previous detail actionable | Async context reset | Item 16 and Studio Chrome run-switch regression |
| 2026-12-16 | #90 (strict review) | A result label used cached state instead of the executing response | Result attribution | Item 16 and Studio Chrome revision regression |
| 2026-12-16 | #90 (owner review) | A changed UI scope could pair an old editable draft with new save pins | Draft/context mismatch | Item 16 and delayed-load Studio Chrome regressions |
| 2026-12-16 | #90 (owner review) | A late validation response re-enabled a draft after selection changed | Async validation invalidation | Item 16 and delayed-validation Studio Chrome regression |
| 2026-12-16 | #90 (owner review) | A conditional evidence-only review could omit its target version | Partial version binding | Item 1 and public REST regression |
| 2026-12-16 | #90 (owner review) | A paged decision could submit before its complete evidence set was loaded | Paged action completeness | Item 16 and Studio Chrome decision-page regression |
| 2026-12-16 | #90 (CI) | A publishing extension loaded during ordinary Java tests | Build-stage dependency isolation | Item 17 and architecture profile gate |
| 2026-12-17 | #90 (whole-feature re-review) | Editing a query or mode left a prior request able to repaint the result | Pre-submit context invalidation | Item 16 and held-response Studio Chrome query/mode tests |
| 2026-12-17 | #90 (whole-feature re-review) | Editing a run ID left prior decisions visible and a held response able to restore them | Pre-submit context invalidation | Item 16 and held-response Studio Chrome run tests |
| 2026-12-17 | #90 (second re-review) | Recording a new run changed its input programmatically but left the prior run actionable | Programmatic context invalidation | Item 16 and held-response Studio Chrome recorded-run tests |
| 2026-12-17 | #90 (second re-review) | Same-table history and revision responses could overwrite a later page or version choice | Same-identity selection race | Item 16 and held-response Studio Chrome history tests |
| 2026-12-17 | #90 (whole-feature re-review) | A stored startup tenant changed the selector without reloading the ontology | Startup context attribution | Item 16 and both-order Studio Chrome startup tests |
| 2026-12-17 | #90 (second re-review) | The startup tenant fix covered Ontology but left Global source cards under a tenant selector | Cross-panel startup attribution | Item 16 and both-order Data Sources startup Chrome tests |
| 2026-12-17 | #90 (strict re-review) | Recording a cross-tenant run preassigned review scope and suppressed ontology display clearing | Programmatic scope sentinel collision | Item 16 and held-load Studio Chrome recorded-run test |
| 2026-12-17 | #90 (strict re-review) | Same-run page navigation left prior proposal decisions usable | Page transition invalidation | Item 16 and held-page Studio Chrome test |
| 2026-12-17 | #90 (strict re-review) | A new scope or revision could silently replace a dirty structured form | Async draft/base mismatch | Item 16 and declined-discard Studio Chrome tests |
| 2026-12-17 | #90 (strict second pass) | A decision refresh discarded stale detail but its caller still reported success under a new run | Post-await context attribution | Item 16 and held-refresh Studio Chrome test |
| 2026-12-17 | #90 (whole-feature re-review) | Ontology tenant changes left history, certification and result controls visible; late reads could repaint them | Cross-surface scope invalidation | Item 16 and held governance/certification/validation Studio Chrome tests |
| 2026-12-17 | #90 (strict third pass) | A hidden Sources panel could accept an old-tenant proposal-recording response after the header changed its selector | Hidden-panel request attribution | Item 16 and held recording Studio Chrome test |
| 2026-12-17 | #90 (whole-feature re-review) | Same-tenant requests could finish out of order and replace newer Studio results, preview pins, and recorded runs | Same-context response race | Item 16 and held-response Studio Chrome suite |
| 2026-12-17 | #90 (whole-feature re-review) | An ontology discovery body omitted its selected tenant | Request scope omission | Item 16 and browser request-body test |
| 2026-12-17 | #90 (whole-feature re-review) | A successful ontology write could leave controls bound to the old revision when a draft reload was declined | Post-write context invalidation | Item 16 and declined-reload browser test |
| 2026-12-17 | #90 (strict re-review) | Historical encrypted kernel reads returned ciphertext through the normal authorized path | Historical read parity | Item 7 and public encrypted history test |
| 2026-12-17 | #90 (second stage-5 review) | A header tenant change could leave hidden Sources requests painting the new tenant's panel | Hidden-panel scope invalidation | Item 16 and held discovery browser test |
| 2026-12-17 | #90 (stage-5 reviews) | A successful write response could be dropped with a stale UI epoch, leaving the old ontology revision actionable | Committed-write acknowledgement | Item 16 and held save browser test |
| 2026-12-17 | #90 (stage-5 review) | Public history bypassed current-head ACL revocation and its cursor signalled an unreadable older revision | Historical access and cursor signal | Items 6–7 and kernel revocation/cursor tests |
| 2026-12-17 | #90 (stage-5 review) | Streaming scan reads returned encrypted fields as ciphertext | Scan decryption parity | Item 7 and encrypted public scan test |
| 2026-12-17 | #90 (stage-5 re-review) | Stopping generic history at a denied or deleted revision hid older readable versions | History completeness versus cursor privacy | Items 6–7 and source-schema-only invariant gate with tombstone/page tests |
| 2026-12-17 | #90 (strict code review) | A failed same-tenant ontology reload left old classes and fields visible | Same-scope failed-load invalidation | Item 16 and browser reload regression |
| 2026-12-17 | #90 (strict re-review) | A header tenant change left a hidden Ontology review response able to populate the new tenant's panel | Hidden-panel ontology invalidation | Item 16 and held review-run browser regression |
| 2026-12-17 | #90 (stage-5 re-review) | A Save continuation could repaint status after a newer same-tenant load completed | Post-refresh result attribution | Item 16 and held-reload browser regression |
| 2026-12-17 | #90 (stage-5 re-review) | Schema history was tested on a persisted server only before restart | Restart read coverage | Item 4 and public HTTP reopen/page/exact regression |
| 2026-12-17 | #90 (stage-5 reviews) | Hidden Query, Graph and Ask panels kept results and accepted delayed replies after a tenant change | Cross-panel result attribution | Item 16 and held-response Chrome panel tests |
| 2026-12-17 | #90 (stage-5 review) | A delayed successful query write lost its acknowledgement after the query context changed | Committed-write acknowledgement | Item 16 and held CREATE Chrome test |
| 2026-12-17 | #90 (stage-5 review) | Editing an Ask question did not invalidate its pending answer | Pre-submit input invalidation | Item 16 and held Ask Chrome test |
| 2026-12-17 | #90 (red team) | A document graph ignored the selected Graph tenant and its picker mixed tenant labels | Document view scope mismatch | Item 16 and public graph filter plus Chrome picker tests |
| 2026-12-17 | #90 (second stage-5 review) | Signing in again reused prior session DOM results and pending work | Session boundary reset | Items 6 and 16 and browser sign-out/sign-in regression |
| 2026-12-17 | #90 (strict re-review) | A same-tenant ontology reload kept a previous playground answer and pending request alive | Same-scope result invalidation | Item 16 and held reload Chrome test |
| 2026-12-17 | #90 (strict re-review) | A delayed tenant-list response overwrote a local Ontology review selection | Startup response ordering | Item 16 and held tenant refresh Chrome test |
| 2026-12-17 | #90 (auth re-review) | An SSO hand-off credential remained in the URL and could replay after sign-out | Session credential replay | Item 6 and browser hand-off URL regression |
| 2026-12-17 | #90 (stage-5 re-review) | A document opened before tenant options arrived lost its tenant filter when assigned to an absent select option | Pre-option scope loss | Item 16 and held startup Graph Chrome test |
| 2026-12-17 | #90 (red-team re-review) | An alternate Query action used the write-capable route but rendered a committed CREATE as zero rows | Alternate action write acknowledgement | Item 16 and immediate/held Chunked CREATE browser tests |
| 2026-12-17 | #90 (browser GREEN) | A tenant-filtered document lookup surfaced an expected access refusal as a server error | Scoped lookup classification | Item 8 and authenticated public Graph status test |
| 2026-12-17 | #90 (strict re-review) | A declined refresh after a successful ontology write left prior-revision details visible | Post-write stale display | Item 16 and declined-refresh browser regression |
| 2026-12-17 | #90 (strict re-review) | Source history controls were derived from the truncated live import list, hiding dropped and later tables | Persisted catalog reachability | Item 16 and paged catalog kernel/browser regressions |
| 2026-12-17 | #90 (second review) | Structured Publish, Rollback and Source Publish could lose confirmation after a committed write and declined, failed or changed-scope refresh | Committed write acknowledgement | Item 16 and visible status/held-write browser regressions |
| 2026-12-17 | #90 (strict review) | A committed review decision left a stale run row or lost confirmation after the selection changed | Decision summary invalidation | Item 16 and refreshed-row/late-decision browser regressions |
| 2026-12-17 | #90 (strict review) | Recording a run after the source selection changed hid its persisted ID | Recorded run attribution | Item 16 and out-of-order recording browser regression |
| 2026-12-17 | #90 (whole-feature review) | A caller-created source-table object could block another source's history, and filtering after a tenant-wide page made small sources hard to reach | Provenance and scoped pagination | Items 1, 5 and 16 and indexed catalog/backfill tests |
| 2026-12-17 | #90 (red team) | Background embedding versioned a source-table record between discovery's read and tombstone compare-and-swap | Background writer boundary | Items 4 and 16 and kernel/worker exclusion tests |
| 2026-12-17 | #90 (stage-5 reviews) | A caller-chosen actor name and generic lifecycle paths could modify a connector table | Writer provenance across paths | Items 1 and 16, source writer gate, kernel and public HTTP tests |
| 2026-12-17 | #90 (stage-5 review) | An encrypted source identity could be absent from an index after upgrade | Encrypted index migration | Item 4 and encrypted restart/rediscovery test |
| 2026-12-17 | #90 (self-review) | A new source index key exposed an identity field that its policy could encrypt | Encrypted field in index key | Item 4 and raw-key confidentiality assertion |
| 2026-12-17 | #90 (self-review) | Hard erasure read an encrypted identity without decrypting before index deletion | Encrypted index cleanup | Item 4 and encrypted erase test |
| 2026-12-17 | #90 (stage-5 review) | A late decision detail refresh could replace a newly selected run page | Post-await page selection | Item 16 and held navigation browser test |
| 2026-12-17 | #90 (second review) | In-place restore retained a derived index secret from the prior store | Restore invalidates derived caches | Item 4 and cross-store restore/restart test |
| 2026-12-17 | #90 (stage-5 review) | Legacy actor and owner fields were treated as proof of connector provenance | Historical provenance is untrusted | Item 4 and legacy rediscovery test |
| 2026-12-17 | #90 (stage-5 review) | A semantic composite wrote a successor before rejecting a protected source row | Composite preflight before write | Item 2 and semantic composite no-write test |
| 2026-12-17 | #90 (stage-5 review) | Field-key rotation created a source schema version outside discovery | Maintenance cannot change domain revision | Item 4 and encrypted rotation/restart test |
| 2026-12-17 | #90 (second review) | A completed decision reported success beside another proposal in the same run | Async selection attribution | Item 16 and held POST browser test |
| 2026-12-17 | #90 (stage-5 reviews) | A restored source record bypassed legal-erasure replay, and a different backup retained the live journal head | Restore state and protected erasure | Item 4 and divergent-head/erasure restore tests |
| 2026-12-17 | #90 (stage-5 review) | A committed decision could leave or restore an older pending run row | Async list generation | Item 16 and held POST/list browser tests |
| 2026-12-17 | #90 (second review) | An interrupted offline restore could lose in-memory legal-erasure replay intent | Crash-safe restore intent | Item 4 and interrupted CLI/server startup regression |
| 2026-12-17 | #90 (second re-review) | An old purge marker could outlive replay intent after a restore crash and skip physical deletion | Restore invalidates purge progress | Item 4 and post-replay CLI/server restart regression |
| 2026-12-17 | #90 (second re-review) | Archive restore could crash before writing its erasure sidecar and leave a usable target | Incomplete restore admission | Item 4 and real server lock refusal test |
| 2026-12-17 | #90 (whole-feature re-review) | A standby skipped erasure replay yet served a restored store with pending erasures | Fenced recovery admission | Item 4 and real standby startup refusal test |
| 2026-12-17 | #90 (second re-review) | Archive restore's crash lock was unsynced, bypassable through a final symlink, and skipped by CLI backup | Restore lock durability and coverage | Item 4 and real CLI/alias refusal tests |
| 2026-12-17 | #90 (whole-feature re-review) | Restore error cleanup could delete a database claimed by a concurrent server | Unowned cleanup after race | Item 4 and fail-closed retained-lock behavior |
| 2026-12-17 | #90 (whole-feature review) | In-place network restore kept stale runtime state and had no durable erasure replay window | Live restore admission and cold reopen | Item 4 and MCP refusal plus offline CLI round-trip tests |
| 2026-12-17 | #90 (second re-review) | Restore tool behavior changed while generated protocol registry and OpenAPI still advertised live restore | Generated public contract drift | Item 9, SDK compatibility gate and OpenAPI summary check |
| 2026-12-17 | #90 (owner migration choice) | A trust migration removed older rows from the source history view | Historical access after trust migration | Item 4 and the legacy restart/read-only regression plus real-browser flow |
| 2026-12-17 | #90 (whole-feature review) | A legacy page cursor encoded table IDs hidden by a deployed Read Deny | Hidden-row cursor and empty-page signals | Item 6 and the REST Deny regression over populated and empty sources |
| 2026-12-17 | #90 (second re-review) | The trusted catalog still exposed table existence under a Read Deny when the legacy path was fixed | Guard parity across sibling read modes | Item 6 and the REST Deny regression over both trusted and legacy catalogs |
| 2026-12-17 | #90 (strict reviewer) | Rapid Advanced Save clicks submitted the same revision pin twice | Concurrent UI writes with misleading feedback | Item 16 and held-request Chrome double-click regression |
| 2026-12-17 | #90 (strict reviewer) | The semantic playground rendered a successful CREATE as an empty read or dropped its acknowledgement after an edit | Write acknowledgement in alternate query views | Item 16 and immediate/held playground CREATE browser regressions |
| 2026-12-17 | #90 (stage-5 whole-feature review) | A new public type-only snapshot read exposed a record type after current-head Read revocation | Current-head revocation on metadata access | Item 7 and public ACL-revocation conformance test |
| 2026-12-17 | #90 (strict reviewer) | Erasure replay required Read to classify a target before a permitted Delete | Action authorization for pre-action classification | Item 8 and offline CLI Read-Deny/ Delete-Deny replay regressions |
| 2026-12-17 | #90 (CI fix review) | A timestamp backup fix covered CLI but left REST/MCP and shell able to share the snapshot directory | Shared resource reservation across entry points | Item 2, concurrent reservation regression, and real CLI/MCP backup tests |
| 2026-12-17 | #90 (strict re-review) | A legacy catalog treated a stale type-index entry from a pre-upgrade retype as a fatal page error | Stale index entries in upgrade reads | Item 4 and restart/pagination regression |
| 2026-12-17 | #90 (strict re-review) | Check draft could re-enable Publish while a structured write was still pending | Validation reopening an in-flight write | Item 16 and held-request Chrome single-flight regression |
| 2026-12-17 | #90 (red-team re-review) | A global write flight guard blocked another tenant's editor until an unrelated request finished | Context-scoped UI liveness | Item 16 and two-tenant held-publish Chrome regression |
| 2026-12-17 | #90 (Fabric probe after handover) | A parser hint containing “separate” turned a compile error into a retryable rate limit; an unsupported KO kind became INTERNAL | Explicit error taxonomy and false-positive phrases | Item 8, public MCP and REST error tests, and a genuine rate-limit control |
| 2026-12-17 | #90 (Fabric probe after handover) | A compatible source registration existed under a different MCP name, so the advertised `register_source` call was absent | Exact public name and dispatcher parity | Item 18 and `tools/list` plus dispatcher alias test |
| 2026-12-17 | #90 (Fabric probe after handover) | An identical source registration retry failed instead of returning the existing version | Idempotent public create retry | Item 18 and source registry lifecycle test |
| 2026-12-17 | #90 (PR80 Fabric patch review) | The relay signed a deployment default for every Studio user, accepted URL credentials and lacked live grant failure handling | Cross-service identity binding | Item 19, tenant/token tests and redirect loopback test |
| 2026-12-17 | #90 (PR80 Fabric patch review) | Held or malformed Fabric responses could overwrite a newer browser context or appear executed | Asynchronous response attribution | Item 19 and held-response Chrome regressions |
| 2026-12-17 | #90 (Fabric red team) | A raw `not_token=` query key bypassed cookie CSRF protection by matching `token=` as a substring | Parsed credential precedence for CSRF | Item 19 and real-server Fabric cookie write regression |
| 2026-12-17 | #90 (whole-feature review) | A named source lookup and remove walked every tenant's registrations or ontologies, and registry read failures became empty lists | Tenant-scoped indexed reads and error propagation | Items 5 and 8, tenant-page/point lookup and source registration integration tests |
| 2026-12-17 | #90 (whole-feature review) | Parser diagnostics quoting caller words could become retryable version conflicts; a Fabric upstream 401 looked like Studio logout | Error origin and structured precedence | Item 8, public parser-word test and upstream-401 browser test |
| 2026-12-17 | #90 (source registry re-review) | A predictable registry ID could already hold another tenant's or an unrelated same-tenant object | Occupied generated IDs and retype guards | Items 1 and 13, public registration collision and kernel writer tests |
| 2026-12-17 | #90 (source registry re-review) | A new name index wrote plaintext identity into its key, and a guarded legacy read compared ciphertext | Opaque index keys and upgrade decryption | Item 4, raw-key assertion and markerless reclaim regression |
| 2026-12-17 | #90 (strict reviewer) | Catalog refresh left a held Fabric query and prior dataset detail attributed to the replacement catalog | Dependent UI result invalidation | Item 16 and held-query catalog-refresh Chrome regression |
| 2026-12-17 | #90 (strict reviewer) | A read-only schema catalog depended on an active source registration and translated registry faults into not-found | Historical read independence and error classification | Items 4 and 8, removed-source catalog/history regression |
| 2026-12-17 | #90 (whole-feature re-review) | A bounded upstream refusal still rendered an unbounded number of Fabric reason nodes | Output expansion before DOM construction | Items 5 and 19, large-refusal Chrome regression and per-field display caps |
| 2026-12-17 | #90 (second re-review) | A failed or overlapping catalog reload left stale or lost dataset selection, and a malformed catalog item survived in cache | In-flight selector state and full success-shape validation | Items 16 and 19, held double-refresh and malformed-catalog Chrome regressions |
| 2026-12-17 | #90 (whole-feature re-review) | A preview split all allowed response bytes into lines before applying its row cap | Parse budget before input expansion | Items 12 and 19, newline-heavy preview Chrome regression |
| 2026-12-17 | #90 (strict reviewer rerun) | A public kernel registry writer could mark a caller-built literal connection as trusted | Complete validation at shared writer boundary | Item 1, direct-kernel literal and config-mismatch regression |
| 2026-12-17 | #90 (strict reviewer rerun) | A valid prewrite snapshot was rejected during offline restore after an erasure | Empty journal prefix in restore ancestry | Item 4 and prewrite snapshot CLI restore/restart regression |
| 2026-12-17 | #90 (whole-feature re-review) | Offline restore released the target writer lock after reading erasures and before staging replay intent | Continuous restore admission | Item 4 and held restore/competing CLI regression |
| 2026-12-17 | #90 (second re-review) | Restore ancestry compared an audit hash that omitted event fields | Exact stored event ancestry | Item 4 and same-hash changed-event CLI regression |
| 2026-12-17 | #90 (strict reviewer) | Studio hid retained source history when the source left the active list | Direct historical entry point | Item 16 and removed-source Chrome lookup regression |
| 2026-12-17 | #90 (second re-review) | A source-list refresh cleared the successful Discover result | Internal refresh result attribution | Item 16 and real Chrome discovery-result regression |
| 2026-12-17 | #90 (whole-feature re-review) | Source removal left an older ontology preview and Publish control visible | Dependent preview invalidation | Item 16 and removed-source Chrome publish-pin regression |
| 2026-12-17 | #90 (stage-5 reviews) | A source-list reload suppressed the acknowledgement and refresh after a held Discover or Import completed | Confirmed source-write attribution | Item 16 and held Discover/Import Chrome regressions |
| 2026-12-17 | #90 (CI) | A source-registration test record no longer matched the accepted writer format | Stale test fixture | Item 3 and kernel writer acceptance test |
| 2026-12-17 | #90 (CI and red team) | Native file paths were interpolated into TOML and a Windows path with `@` matched a credential shape | Cross-platform path handling | Item 4 and public registration plus path-shape tests |
| 2026-12-17 | #90 (CI) | Mixed separators in a verbatim Windows allow-list path rejected an otherwise allowed secret file | Windows path component normalization | Item 4 and public runtime-registration tests on Windows |
| 2026-12-17 | #90 (red team) | A canonical verbatim Windows allow-list path rejected the same file named by an ordinary drive path | Equivalent absolute path spellings | Item 4 and public Windows ordinary-path registration test |
| 2026-12-17 | #90 (red team re-review) | An ordinary path under a junction's canonical target was refused by the lexical allow-list check | Canonical target path spellings | Item 4 and Windows written-form coverage |
| 2026-12-17 | #90 (CI) | A Java fuzz property coerced a malformed message value unlike the public decoder | Fuzz oracle drift | Item 17 and minimized malformed-message seed |
| 2026-12-30 | #127 (strict architecture review) | Ordinary journal writers could return a lost acknowledgement without advancing the live journal state | Commit outcome consistency | Item 7 and public journal-writer acknowledgement matrix |
| 2026-12-30 | #127 (strict architecture review) | Authorization validated individual index entries without verifying the inventory | Completeness of indexed authorization | Item 7 and missing and historical pointer regressions |
| 2026-12-30 | #128 (strict architecture review) | Recovery treated a short nonempty page as exhaustion | Pagination completeness | Item 5 and short-page adapter with an inserted pending key |
| 2026-12-30 | #128 (strict architecture review) | Cleanup work depended on an incomplete derived inventory | Durable obligation coverage | Item 5 and configured erase with missing locator or registry |
| 2026-12-30 | #128 (strict architecture review) | The disk restart test did not enter the newly added recovery phases | Durable restart and failure coverage | Item 5 and Storage V2 restart with a failed intermediate WAL append |
| 2026-12-31 | #129 (strict architecture review) | Structurally valid progress could hide unprocessed records at finalization | Independent completeness proof | Item 5 and valid-cursor recovery regressions |
| 2026-12-31 | #129 (strict architecture review) | Stale plans were counted as progress and retried without a limit | Bounded retry and writer concurrency | Item 5 and build-churn and held-scan regressions |
| 2026-12-31 | #129 (CI) | Process-wide resource checks raced sibling fixtures and asynchronous worker shutdown | Resource-test isolation and teardown | Item 17 and a dedicated embedded index resource test |
| 2026-12-31 | #131 (strict architecture review) | Opening a store classified unavailable root metadata as fresh initialization | Fail-closed root recovery | Item 4 and storage reopen tests with missing and unreadable CURRENT |
| 2026-12-31 | #131 (strict architecture review) | Generation verification trusted derived membership and capacity that could both omit canonical records | Independent completeness proof | Item 7 and matching inventory/capacity corruption and proof-reuse tests |
| 2026-12-31 | #131 (CI) | An HA restart fixture declared a standby before opening its database | Production lifecycle fidelity | Item 3 and lease-claim test with a persisted standby sequence |
| 2026-12-31 | #131 (CI follow-up) | Reading a missing lease file could create sidecars before the database opened | Fresh-store admission ordering | Item 4 and HA startup with a nested file lease |
| 2026-12-31 | #131 (local suite) | Replay allocation fixtures wrote a WAL before publishing the database root | Production lifecycle fidelity | Item 3 and both allocation probes reopen initialized stores |
| 2027-01-01 | #135 (strict architecture review) | Fresh image publication removed an empty destination after checking its identity | Exclusive destination reservation | Item 4 and existing/late destination regressions |
| 2027-01-01 | #135 (strict architecture review) | Reopening a published image could initialize a missing database or accept a replacement | Published image identity | Item 4 and post-publication reopen matrix |
| 2027-01-01 | #135 (CI) | New snapshot restore paths reduced measured coverage below the existing floor | Coverage of restore failure paths | Existing floor gate and corrupt source and publication regressions |
| 2027-01-01 | #135 (round 2) | Restore could return a writable WAL handle after its pathname was replaced | Durable file handoff | Item 4 and post-verification WAL replacement plus restart regression |
