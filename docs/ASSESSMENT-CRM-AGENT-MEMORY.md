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

- **Known by:** Code. `S3::from_env` in `s3.rs` requires `AWS_ACCESS_KEY_ID` and
  `AWS_SECRET_ACCESS_KEY` (session token optional); no instance or task role. Temporary
  credentials therefore cannot be refreshed without a restart (inferred).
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
- **Done when:** rows 9 and 15 are tested, and loss and interruption are measured.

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
