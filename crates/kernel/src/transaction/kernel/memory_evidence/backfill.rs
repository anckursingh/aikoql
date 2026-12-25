//! Bounded, resumable lexical-index maintenance. Canonical evidence is never mutated.
use super::*;

const PAGE_LIMIT: usize = 128;
const PAYLOAD_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct MemoryLexicalBackfillQuery {
    /// None selects only the untenanted scope, not every tenant.
    pub target_tenant: Option<String>,
    pub dry_run: bool,
    /// A preview can continue from its returned cursor without updating progress.
    pub after: Option<KOID>,
    /// Explicitly begin a fresh scan. Only applied batches reset durable progress.
    pub restart: bool,
}

impl Default for MemoryLexicalBackfillQuery {
    fn default() -> Self {
        Self {
            target_tenant: None,
            dry_run: true,
            after: None,
            restart: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct MemoryLexicalBackfill {
    pub dry_run: bool,
    pub examined: usize,
    pub existing: usize,
    pub skipped: usize,
    pub oversized: usize,
    pub prepared: usize,
    pub written: usize,
    pub stale: usize,
    pub payload_bytes: usize,
    pub next_cursor: Option<String>,
    pub done: bool,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    after: Option<String>,
    done: bool,
}

struct PreparedRow {
    id: KOID,
    head: (u64, u64, LifecycleState),
    bytes: Vec<u8>,
}

impl Kernel {
    fn check_lexical_backfill(&self, subject: &Subject) -> KResult<AuthManager> {
        let fresh = AuthManager::load(&self.repo)?;
        if subject.tenant.is_some()
            || !self.holds_admin(subject)
            || !fresh.holds_admin(subject)
            || self.reader_bound(subject)
            || fresh.masker(subject).binds()
        {
            return Err(KError::AccessDenied {
                subject: subject.name.clone(),
                action: Action::Write,
                koid: KOID::ZERO,
            });
        }
        if self.events.lock().unwrap().ephemeral {
            return Err(KError::UnsupportedOperation(
                "lexical backfill requires a primary".into(),
            ));
        }
        if self.field_crypto.is_some() {
            return Err(KError::UnsupportedOperation(
                "lexical backfill requires unencrypted canonical fields".into(),
            ));
        }
        Ok(fresh)
    }

    fn prepare_lexical_row(
        &self,
        id: KOID,
        tenant: Option<&str>,
        subject: &Subject,
        fresh: &AuthManager,
        report: &mut MemoryLexicalBackfill,
    ) -> KResult<Option<PreparedRow>> {
        let Some(head) = self.repo.get_head(&id)? else {
            report.skipped += 1;
            return Ok(None);
        };
        let Some(ko) = self.repo.get_object_version(&id, head.1)? else {
            report.skipped += 1;
            return Ok(None);
        };
        if head.2 == LifecycleState::Deleted
            || ko.lifecycle.state == LifecycleState::Deleted
            || ko.koid != id
            || ko.version != head.0
            || ko.metadata.type_name != MEMORY_EVIDENCE_TYPE
            || ko.metadata.tenant.as_deref() != tenant
            || text_value(&ko.properties, "content").is_none()
            || text_value(&ko.properties, "source_id").is_none()
            || ko.properties.get("entities").is_some_and(|value| {
                !matches!(value,
                Value::List(items) if items.iter().all(|item| matches!(item, Value::Text(_))))
            })
            || !self.memory_writer_recorded(&id)?
            || fresh.authorize(subject, &ko, Action::Read).is_err()
            || self
                .auth
                .read()
                .unwrap()
                .authorize(subject, &ko, Action::Read)
                .is_err()
        {
            report.skipped += 1;
            return Ok(None);
        }
        if let Some(bytes) = self.repo.memory_lexical(&id)? {
            if index::valid_memory_lexical(&bytes, head.0) {
                report.existing += 1;
                return Ok(None);
            }
        }
        let Some(bytes) = encode_memory_lexical(&ko)? else {
            report.oversized += 1;
            return Ok(None);
        };
        Ok(Some(PreparedRow { id, head, bytes }))
    }

    /// Execute or preview one primary-only page (128 records, at most 4 MiB lexical payload).
    /// Each applied page commits its derived rows and continuation checkpoint atomically.
    pub fn backfill_memory_lexical(
        &self,
        subject: &Subject,
        query: &MemoryLexicalBackfillQuery,
    ) -> KResult<MemoryLexicalBackfill> {
        if query.after.is_some() && (!query.dry_run || query.restart) {
            return Err(invalid(
                "after is only available for non-restarting dry runs",
            ));
        }
        let fresh = self.check_lexical_backfill(subject)?;
        let tenant = query.target_tenant.as_deref();
        if tenant.is_some_and(|t| !bounded(t, 1024)) {
            return Err(invalid("invalid target tenant"));
        }
        let old = self.repo.memory_lexical_checkpoint(tenant)?;
        let checkpoint = if query.restart {
            Checkpoint::default()
        } else {
            old.as_ref()
                .map(|bytes| {
                    serde_json::from_slice::<Checkpoint>(bytes)
                        .map_err(|e| KError::Codec(e.to_string()))
                })
                .transpose()?
                .unwrap_or_default()
        };
        let mut report = MemoryLexicalBackfill {
            dry_run: query.dry_run,
            ..Default::default()
        };
        if checkpoint.done && query.after.is_none() {
            report.done = true;
            return Ok(report);
        }
        let previous = checkpoint
            .after
            .as_deref()
            .map(KOID::from_hex)
            .transpose()?;
        let cursor = query.after.or(previous);
        let page = self.repo.scan_tenant_type_page_after_koid(
            tenant,
            MEMORY_EVIDENCE_TYPE,
            cursor.as_ref(),
            PAGE_LIMIT,
        )?;
        let mut prepared = Vec::new();
        let mut last = cursor;
        for id in page.koids {
            if let Some(row) = self.prepare_lexical_row(id, tenant, subject, &fresh, &mut report)? {
                if report.payload_bytes.saturating_add(row.bytes.len()) > PAYLOAD_LIMIT {
                    break;
                }
                report.payload_bytes += row.bytes.len();
                prepared.push(row);
            }
            report.examined += 1;
            last = Some(id);
        }
        report.prepared = prepared.len();
        report.done = report.examined == page.examined && page.examined < PAGE_LIMIT;
        report.next_cursor = (!report.done).then(|| last.map(|id| id.to_hex())).flatten();
        if !query.dry_run {
            self.commit_lexical_backfill(subject, tenant, old, prepared, last, &mut report)?;
        }
        Ok(report)
    }

    fn commit_lexical_backfill(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        old: Option<Vec<u8>>,
        rows: Vec<PreparedRow>,
        last: Option<KOID>,
        report: &mut MemoryLexicalBackfill,
    ) -> KResult<()> {
        let _guard = self.pipe.lock().unwrap();
        let fresh = self.check_lexical_backfill(subject)?;
        if self.repo.memory_lexical_checkpoint(tenant)? != old {
            return Err(KError::Retryable(
                "lexical backfill checkpoint changed; retry".into(),
            ));
        }
        let mut batch = WriteBatch::new();
        for row in rows {
            if self.repo.get_head(&row.id)? != Some(row.head)
                || !self.memory_writer_recorded(&row.id)?
            {
                report.stale += 1;
                continue;
            }
            let Some(ko) = self.repo.get_object_version(&row.id, row.head.1)? else {
                report.stale += 1;
                continue;
            };
            if fresh.authorize(subject, &ko, Action::Read).is_err()
                || self
                    .auth
                    .read()
                    .unwrap()
                    .authorize(subject, &ko, Action::Read)
                    .is_err()
            {
                report.stale += 1;
                continue;
            }
            if self
                .repo
                .memory_lexical(&row.id)?
                .is_some_and(|bytes| index::valid_memory_lexical(&bytes, row.head.0))
            {
                report.stale += 1;
                continue;
            }
            self.repo.put_memory_lexical(&mut batch, &row.id, row.bytes);
            report.written += 1;
        }
        let checkpoint = Checkpoint {
            after: last.map(|id| id.to_hex()),
            done: report.done,
        };
        self.repo.put_memory_lexical_checkpoint(
            &mut batch,
            tenant,
            serde_json::to_vec(&checkpoint).map_err(|e| KError::Codec(e.to_string()))?,
        );
        self.repo.write_batch(&batch)?;
        drop(_guard);
        if report.written > 0 {
            *self.memory_index_cache.lock().unwrap() = MemoryIndexCache::default();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erased_prepared_row_is_never_recreated() {
        let store = Arc::new(crate::storage::store::MemoryEngine::new());
        let kernel = Kernel::open(store.clone(), Arc::new(ManualClock::new(10000)), 52).unwrap();
        let owner = Subject::new("alice");
        let admin = Subject::with_roles("root", &["admin"]);
        let record = MemoryEvidenceRecord {
            source_id: "source".into(),
            content: "observed bicycle".into(),
            modality: "text".into(),
            evidence: vec![Evidence::new(
                "source",
                crate::knowledge::evidence::EvidenceMethod::HumanProvided,
            )],
            ..Default::default()
        };
        kernel
            .append_memory_evidence(owner.clone(), "batch", vec![record])
            .unwrap();
        let id = kernel.scan_by_type(&owner, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        let mut batch = WriteBatch::new();
        batch.del([b"memory-lexical-v1/".as_slice(), id.as_bytes()].concat());
        store.write_batch(&batch).unwrap();
        let fresh = kernel.check_lexical_backfill(&admin).unwrap();
        let mut report = MemoryLexicalBackfill::default();
        let prepared = kernel
            .prepare_lexical_row(id, None, &admin, &fresh, &mut report)
            .unwrap()
            .unwrap();
        kernel
            .forget(owner, &id, ForgetMode::Erase, None, None)
            .unwrap();
        kernel
            .commit_lexical_backfill(&admin, None, None, vec![prepared], Some(id), &mut report)
            .unwrap();
        assert_eq!(report.stale, 1);
        assert_eq!(report.written, 0);
        assert!(kernel.repo.memory_lexical(&id).unwrap().is_none());
    }
}
