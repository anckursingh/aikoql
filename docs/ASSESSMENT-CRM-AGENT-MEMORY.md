# Assessment: agent memory for a multi-tenant CRM

26 November 2026. Version 0.5.2, pull request #56 at `6e9c96f`.

## The use case

- One CRM serves many companies (tenants). Its agents keep what they learn from conversations,
  with provenance, in AIKOQL. CRM records stay in the CRM's own database.
- It needs: tenants kept apart on every path; tenants added and removed while running; lookups
  inside an interactive agent's time budget; recovery from S3; surviving the loss of one node;
  and removal of a tenant's memory, backups included.

## Verdict

Fit for a trial with test data. Not ready as one shared server holding several customers' real
data: [`SUPPORTED_DEPLOYMENT_MODES.md`](SUPPORTED_DEPLOYMENT_MODES.md) section 6 says a shared
multi-tenant service tier is not a supported mode, and that a dedicated instance per customer is
the only isolation model it supports.

Tenant-isolation test results are not part of this document.

## How each point is known

**CI log:** read from the pull request's or `main`'s workflow runs. **Run:** reproduced on a
Windows developer machine. **Code:** read, not run. **Docs:** this repository's own documents.

## Failing checks on this pull request

### AK-1. Windows test `the_skill_is_part_b_of_the_guide` fails

- **Known by:** CI log; `git ls-files --eol` shows `skills/aikoql/SKILL.md` as LF in the index
  and CRLF in a Windows checkout.
- **Cause:** `.gitattributes` has `* text=auto`; the assertion expects `---\nname: aikoql`.
- **Fix:** in `crates/services/api/mcp/tests/agent_kb.rs`, have `repo()` return
  `.replace("\r\n", "\n")`.
- **Done when:** the test passes on a CRLF checkout.

### AK-2. CodeQL: exponential backtracking in `benchmarks/scripts/code_kb_bench.py:21`

- **Known by:** CI result; Run. With 22 attributes on one line and no `fn`, one search took
  1.4 s, about four times longer for every two more.
- **Fix:**

  ```python
  DOC = re.compile(r"((?:[ \t]*///[^\n]*\n)+)[ \t]*(?:#\[[^\n]*\][ \t]*\n\s*)*(?:#\[[^\n]*\][ \t]*)?(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)")
  ```

- **Checked:** the same 2,990 matches as today's pattern over this repository's `.rs` files, and
  under 5 ms on 2,000 attributes. Excluding `]` inside an attribute is not a fix: it misses
  `#[cfg_attr(x, doc = "a[0]")]`.
- **Done when:** CodeQL passes (needs a CI run).

### AK-3. 1M gate-5 ratio over its bound

- **Known by:** CI log. On this pull request KO get was 1.49x and head get 1.53x; the bound is
  1.5x.
- **`main` fails it too:** the scheduled run of 16 November (`da2df65`) measured 2.03x and 1.73x.
- This pull request changes nothing under `crates/storage` or `crates/kernel`, so it very likely
  did not cause this. Two commits to those folders have reached `main` since that run.
- **Not established:** whether the runner or the code is slower. The gate compares a fresh run
  with a committed baseline.
- **Next:** measure the baseline and the fresh build in one job on one runner.
- **Done when:** the gate passes, or the baseline is changed for a stated reason.
- **Outcome (2026-12-03):** the baseline was changed for a stated reason: a per-OS baseline from six CI runs. See the status table below.

## Issues for the CRM use case

### AK-4. No supported shared multi-tenant mode

- **Known by:** Docs (section 6 above).
- **Effect:** one instance per customer, so memory and operations grow with the customer count.
- **Done when:** isolation is audited across every data path and the mode is listed as supported.

### AK-5. Adding or revoking a static token needs a restart

- **Known by:** Code. The TCP token table is built at start (`TcpAuthTable::parse` in `main.rs`);
  `AIKOQL_TCP_TOKEN_FILE` is read when the configuration loads.
- **Not examined:** whether OAuth grants over MCP-HTTP avoid this.
- **Done when:** a tenant's token can be added and revoked on a running server.

### AK-6. The S3 client accepts only credentials from environment variables

- **Known by:** Code. `S3::from_env` in `s3.rs` required `AWS_ACCESS_KEY_ID` and
  `AWS_SECRET_ACCESS_KEY` (session token optional); no instance or task role.
- **Now:** fixed keys still win; otherwise web identity, the container endpoint, then the EC2 instance profile (IMDSv2). Role credentials are fetched at start and again five minutes before expiry; a failed refresh keeps the credentials in hand until they really expire. Credential endpoints from the environment must be HTTPS, or HTTP to loopback or an AWS link-local address. The container token file is read at every refresh.
- **Done when:** role credentials work and refresh.

### AK-7. No per-tenant removal from the archive

- **Known by:** Code and `MRFC-0080-Replication.md`. The archive holds the whole database;
  older snapshots keep erased data until `archive-prune` removes them.
- **Not checked:** whether destroying one tenant's data key removes it from the archive.
- **Done when:** there is a documented, tested procedure with a stated period.

### AK-8. Failover is partly untested and unmeasured

- **Known by:** Docs. [`HA_FAILURE_MATRIX.md`](HA_FAILURE_MATRIX.md) has no test for a standby
  crashing during bootstrap (row 9) or for clock skew (row 15), partial cover for rows 2, 5, 8,
  10, 14 and 17, and no measured data-loss or recovery time. There is no quorum replication. MCP
  sessions do not survive a promotion: clients reconnect and initialise again.
- Key rotation and a KMS outage have not been examined with replication.
- **Done:** rows 9 and 15 are tested, and loss and interruption are measured for one local setup (see the table at the end).

### AK-9. No memory or latency figure for a serving node

- **Known by:** Docs. Peak memory while bulk loading: 470 MiB at 100k objects with 5 versions
  (`scale-certification.md`), 4.02 GiB at 1M with 10 (`rss-root-cause.md`, SE2-M16). I found no
  steady-state figure. A leader and a standby need it twice.
- `scale-certification.md` still shows the 16.21 GiB peak from before that fix.
- This pull request reports a `compile_context` median of 334 ms with embeddings and 265 ms
  without, on 13k entities (not measured again here).
- **Done when:** steady-state memory and p95 lookup time are published for a stated workload.

## Constraints to design around (not defects)

| Constraint | Effect |
|---|---|
| Live data is on the node's disk; S3 holds the continuous archive and, optionally, the failover lease | S3 is for recovery, not serving |
| Archive-only recovery can lose up to `--archive-log-ms` (default 5 s) | Use synchronous replication where that matters |
| Each node needs the encryption key or KMS access | Keep the key recoverable outside the node and the archive bucket |

## Trial acceptance tests

1. Cross-tenant probes through every interface find and change nothing.
2. A tenant is added and removed on a running server.
3. Web screens and REST sessions cannot be reached by tenants.
4. Killing the leader promotes the standby with every acknowledged write (synchronous mode), and
   clients reconnect.
5. `restore-drill` from S3 passes on a fresh machine with only the bucket, key and credentials.
6. Context lookup stays inside the agent's time budget and memory inside its limit.
7. Agent answers are better with this memory than without it on a fixed test set.
8. Deleting a record or a tenant removes it from memory, and from the archive within a stated time.

## Not covered

Failover, replication and S3 behaviour were read from code and documents, not run. MCP over
HTTP, the native protocol, OIDC and multi-user sign-in were not exercised.

## Status, 29 November 2026 (engine branch `fix/agent-ready-kb`)

| Item | State |
|---|---|
| AK-1 Windows CRLF test | **Done.** Fixed earlier (`3b84f1bc`); `Check + Test (Windows)` passes on `main` (checked 2026-12-03). |
| AK-2 CodeQL regex | **Done.** Fixed (`a4a4f9e1`), with a test; same 3,066 matches over the repo, linear time. No regex-backtracking alert remains in code scanning (checked 2026-12-03). |
| AK-3 1M gate ratio | **Fixed in PR #58; done once its Windows CI run is green.** Fixed by re-baselining each runner OS with a stated reason. The CI Windows image drifted: six fresh 1M runs measured KO get 37.6–45.9 µs and head get 31.7–39.4 µs, against a laptop baseline of 29.5 and 24.1. The 1M gate now uses `result-1m-aikoql-v2-windows.json`, the medians of those six runs. The 1.5x bound is unchanged, and past runs score 0.91–1.13x against it. Perf smoke has one baseline per OS: Windows `write_per_sync` 2.3 (measured 2.00–2.36), and a new Linux job with its own `perf-smoke-baseline-linux.json`. The Linux job is advisory until its values are pinned from its first CI run. `SYNC_BOUND` went from 1.5 to 1.35, so one extra sync per commit still fails. The Linux values are provisional. |
| AK-4 shared multi-tenant mode | Not declared supported. Isolation probed and hardened (`tests/tenant_probe.rs`): memory-file read via `memory_dir`, shared same-name files, server-wide tools open to tenant tokens, shared schema and index registries, trigger identity, `health` object count. Cloud decision (one instance per project) parked in aikoql-cloud. See `CRM-MULTI-TENANT.md`. |
| AK-5 token add and revoke | Done in the engine: token file re-read while running; revocation ends open sessions, listeners, event streams and replication streams. Not covered: `--tcp-token` flags, the standby's own token, OAuth grants. Secret mount and rotation parked for aikoql-cloud. |
| AK-6 S3 role credentials | **Built** (`s3.rs`): fixed keys first, else web identity (IRSA), the container endpoint, then the EC2 instance profile through IMDSv2; role credentials refresh five minutes before expiry. Unit-tested against fake endpoints, and **run on a real EC2 instance profile** (2026-12-01, t4g.small, Ubuntu 24.04 arm64, IMDSv2 required, no static keys in the environment, eu-north-1): `a_role_signs_a_real_put_get_delete` (`AIKOQL_TEST_S3_ROLE_BUCKET`) passed. Web identity and the container endpoint were tested against fakes only. |
| AK-7 per-record removal from the archive | **Done** (PR #58; design and status in `AK7-PHYSICAL-ERASURE-DESIGN.md`). An erase is unreachable at once; a background purge (every 15 min by default) removes the bytes from the server's storage files, standbys, the retained replication log, search indexes and their checkpoint, memory files, uploaded documents, records derived from it alone, and the notes of its earlier writes. The archive snapshots after a purge; an erasure ledger next to the archive makes every restore (pitr, restore-drill, a local backup) erase it again. Older snapshots keep the bytes until retention removes them (`--archive-retention-days`). Supported statement: removed from live systems within 1 hour and from all backups within 30 days (with 30-day retention). A whole tenant: destroy its instance and its archive. |
| AK-8 failover rows 9 and 15, measured loss | Rows 9 and 15 **tested** (row 9 found and fixed a start that failed after a crash between the swap and clearing the record). **Measured** (`benchmarks/results/ha-failover-measured.txt`, one machine, lease TTL 3 s, 5 trials, leader SIGKILLed right after 200 acked writes): async replication (default) lost 1 to 3 of the acked writes, `--replicate-sync-ms` lost none; no leader for about 6 s (async) and 5.6 s (sync). A sync leader refuses writes after a failover until a standby rejoins. Not measured: other hosts, network partitions with load, a real cluster. HA tier decision parked in aikoql-cloud. |
| AK-9 steady-state memory and latency | Measured for one workload (10 tenants x 1,000 memories, CPU, default tier): 446 MiB at start, 744 MiB steady, 892 MiB after searches; `memory_search` p50 571 ms and p95 814 ms idle (667 ms with a writer). One store size only; growth not established. `benchmarks/results/serving-node-profile-10x1000.txt`. |

## Current state, 3 December 2026 (PR #58)

**Done**

- AK-1 Windows CRLF test.
- AK-2 CodeQL regex.
- AK-3: the Windows baselines are re-set from six CI runs. The fix is done once PR #58's Windows CI run is green.
- AK-5 token reload and revoke, in the engine.
- AK-6 S3 role credentials, run on a real EC2 instance profile.
- AK-7 physical erasure: purge, ledger, and restore re-erase.
- AK-8 failover rows 9 and 15, with loss measured.
- Acceptance tests 1 to 5 and 8 pass:
  - 1: tenant probes.
  - 2: a tenant is added and removed on a running server, through the token file.
  - 3: Studio and REST refuse tenant tokens.
  - 4: leader kill with every acked write kept, and the client reconnects.
  - 5: `restore-drill` from S3 on a fresh EC2 machine, 2026-12-03.
  - 8: erase, then purge, then the archive within the retention period.

**Left (engine)**

- AK-5 remainder: `--tcp-token` flags, the standby's own token, and OAuth grants are not re-read while the server runs. Today a restart applies them.
- AK-9: memory and latency at larger stores. Only one store size has been measured.
- Acceptance test 6 is measured for one workload: 10 tenants of 1,000 memories, with a p95 search time of 814 ms. The CRM agent's real time budget and memory limit are still to be set and checked.
- Acceptance test 7: answer quality with and without this memory on a fixed test set. It waits on read access to the CRM's Neon Postgres and ClickHouse events data, which the owner will provide.
- AK-3 remainder: the Linux write and read cells are pinned from three CI runs (write_per_sync 1.88–2.13, pinned at 2.0). The hot-head and compaction cells were never measured on Linux, because every run stopped at the write cell; the checker now measures every cell before failing. Pin those three from the next run, then make the job blocking.
- Release 0.6.0 after PR #58 merges.

**Parked for aikoql-cloud** (decisions are made in the aikoql-cloud project, not in this engine)

- AK-4 shared multi-tenant mode. The cloud runs one instance per project instead.
- The HA tier: synchronous replication by default, and the standby placement.
- Tenant deletion means destroying the project's instance and its archive.
- Cloud archive retention set to 30 days, matching the deletion statement.
- Secret mounting and token rotation.
