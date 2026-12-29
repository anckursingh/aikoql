//! P1-7A (LLD §4A) — opaque, snapshot-bound, principal-scoped general history pagination.
//!
//! Keeps `Kernel::history` unchanged. Each continuation handle is a 256-bit
//! random token from the platform CSPRNG stored in a bounded, process-local
//! map with a 5-minute absolute TTL carried unchanged across the entire
//! continuation chain. Handles never carry raw timestamps or storage counts;
//! unknown, expired, substituted, or unauthorized handles all return the same
//! generic error.

use super::*;
use rand::RngCore;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

pub const DEFAULT_HISTORY_PAGE_LIMIT: usize = 20;
pub const MAX_HISTORY_PAGE_LIMIT: usize = 100;
const MAX_CURSORS_GLOBAL: usize = 1_024;
const MAX_CURSORS_PER_PRINCIPAL: usize = 64;
const CURSOR_TTL_MS: u64 = 5 * 60 * 1_000;
pub const DEFAULT_HISTORY_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_HISTORY_RAW_BYTES_READ: usize = 16 * 1024 * 1024;
const STORAGE_PAGE_BATCH_CAP: usize = 32;
const INVALID_CURSOR_MSG: &str = "invalid or expired history cursor";

/// Additive request for `Kernel::history_page`.
#[derive(Clone, Debug)]
pub struct HistoryPageRequest {
    pub koid: KOID,
    /// Defaults to `DEFAULT_HISTORY_PAGE_LIMIT` (20); must be in `1..=100`.
    pub limit: Option<usize>,
    /// Opaque handle returned by a prior `history_page` call.
    pub cursor: Option<String>,
}

/// Additive response for `Kernel::history_page`.
#[derive(Clone, Debug)]
pub struct HistoryPage {
    pub versions: Vec<(u64, KnowledgeObject)>,
    /// Present only when at least one additional visible revision exists past
    /// the returned page under the pinned snapshot and policy generation.
    pub next_cursor: Option<String>,
}

#[derive(Clone)]
struct CursorState {
    subject: Subject,
    koid: KOID,
    snap: u64,
    last_ts: u64,
    auth_generation: u64,
    created_at_ms: u64,
    expires_at_ms: u64,
}

#[derive(Default)]
pub(crate) struct HistoryCursorStore {
    entries: HashMap<String, CursorState>,
}

impl HistoryCursorStore {
    fn evict_expired(&mut self, now_ms: u64) {
        self.entries.retain(|_, state| now_ms < state.expires_at_ms);
    }

    fn resolve(
        &mut self,
        handle: &str,
        subject: &Subject,
        koid: &KOID,
        auth_generation: u64,
        now_ms: u64,
    ) -> KResult<CursorState> {
        self.evict_expired(now_ms);
        let Some(state) = self.entries.get(handle) else {
            return Err(KError::InvalidQuery(INVALID_CURSOR_MSG.into()));
        };
        if state.subject != *subject
            || state.koid != *koid
            || state.auth_generation != auth_generation
            || now_ms >= state.expires_at_ms
        {
            return Err(KError::InvalidQuery(INVALID_CURSOR_MSG.into()));
        }
        Ok(state.clone())
    }

    fn insert(&mut self, state: CursorState, now_ms: u64) -> String {
        self.evict_expired(now_ms);
        // Enforce per-principal cap by dropping that principal's earliest-expiring handle.
        let principal_count = self
            .entries
            .values()
            .filter(|s| {
                s.subject.name == state.subject.name && s.subject.tenant == state.subject.tenant
            })
            .count();
        if principal_count >= MAX_CURSORS_PER_PRINCIPAL {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .filter(|(_, s)| {
                    s.subject.name == state.subject.name && s.subject.tenant == state.subject.tenant
                })
                .min_by_key(|(_, s)| s.expires_at_ms)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        // Enforce global cap by dropping the earliest-expiring handle.
        while self.entries.len() >= MAX_CURSORS_GLOBAL {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, s)| s.expires_at_ms)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            } else {
                break;
            }
        }
        let mut raw = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut raw);
        let mut handle = String::with_capacity(64);
        for b in raw {
            use std::fmt::Write;
            let _ = write!(handle, "{b:02x}");
        }
        self.entries.insert(handle.clone(), state);
        handle
    }
}

impl Kernel {
    /// P1-7A: paginated general object history with opaque, snapshot-bound,
    /// principal-scoped continuation cursors. Re-authorizes the **current** head
    /// and every returned revision, decrypts, and masks each entry. Uses bounded
    /// `engine().scan_page()` batches starting strictly past `last_ts`, separates
    /// storage-read byte budget (`MAX_HISTORY_RAW_BYTES_READ`) from post-mask
    /// response byte budget (`DEFAULT_HISTORY_PAGE_BYTES`), rejects oversized
    /// single revisions explicitly, preserves the original absolute TTL across
    /// continuation chains, and only emits `next_cursor` after confirming at
    /// least one more visible revision exists.
    pub fn history_page(
        &self,
        ctx: impl Into<KnowledgeContext>,
        req: HistoryPageRequest,
    ) -> KResult<HistoryPage> {
        let ctx = ctx.into();
        let limit = req.limit.unwrap_or(DEFAULT_HISTORY_PAGE_LIMIT);
        if limit == 0 || limit > MAX_HISTORY_PAGE_LIMIT {
            return Err(KError::InvalidQuery(format!(
                "history page limit must be between 1 and {MAX_HISTORY_PAGE_LIMIT}"
            )));
        }
        let now_ms = self.clock.millis();
        let auth_generation = self.memory_auth_generation.load(Ordering::Acquire);
        let (snap, after_ts, created_at_ms, expires_at_ms) = match req.cursor.as_deref() {
            Some(handle) => {
                let state = self.history_cursors.lock().unwrap().resolve(
                    handle,
                    &ctx.subject,
                    &req.koid,
                    auth_generation,
                    now_ms,
                )?;
                // Preserve the original absolute deadline across the entire continuation chain.
                (
                    state.snap,
                    Some(state.last_ts),
                    state.created_at_ms,
                    state.expires_at_ms,
                )
            }
            None => (
                self.snapshot_now(),
                None,
                now_ms,
                now_ms.saturating_add(CURSOR_TTL_MS),
            ),
        };

        // Re-authorize the CURRENT live head even on cursor replay so ACL revocations,
        // ownership changes, and erasures take effect immediately (115-03).
        let current_snap = self.snapshot_now();
        let current_head = self
            .object_at(&req.koid, current_snap)?
            .ok_or(KError::NotFound(req.koid))?;
        self.auth
            .read()
            .unwrap()
            .authorize(&ctx.subject, &current_head, Action::Read)?;

        let prefix = crate::storage::repository::obj_prefix(&req.koid);
        let mut after_key =
            after_ts.map(|prev| crate::storage::repository::obj_key(&req.koid, prev));

        let auth = self.auth.read().unwrap();
        let mut masker = auth.masker(&ctx.subject);

        enum HistoryScanOutcome {
            Exhausted,
            VisibleContinuation,
            StorageBudgetExceeded,
        }

        let mut page = Vec::with_capacity(limit);
        let mut response_bytes: usize = 0;
        let mut raw_bytes_read: usize = 0;
        let mut outcome = HistoryScanOutcome::Exhausted;
        let mut last_ts: Option<u64> = None;

        'outer: loop {
            // Bounded storage read via scan_page (never unbounded scan_from/merge_from).
            let remaining_needed = limit.saturating_sub(page.len());
            let batch_limit = remaining_needed
                .clamp(1, STORAGE_PAGE_BATCH_CAP)
                .saturating_add(1);
            let raw_rows =
                self.repo
                    .engine()
                    .scan_page(&prefix, after_key.as_deref(), batch_limit)?;
            if raw_rows.is_empty() {
                break;
            }
            let exhausted_prefix = raw_rows.len() < batch_limit;

            for (k, v) in raw_rows {
                raw_bytes_read = raw_bytes_read
                    .saturating_add(k.len())
                    .saturating_add(v.len());
                after_key = Some(k.clone());
                if k.len() < 8 {
                    continue;
                }
                let mut ts_buf = [0u8; 8];
                ts_buf.copy_from_slice(&k[k.len() - 8..]);
                let ts = u64::from_be_bytes(ts_buf);
                if ts > snap {
                    break 'outer;
                }
                if after_ts.is_some_and(|prev| ts <= prev) {
                    continue;
                }
                let mut ko = crate::knowledge::codec::decode_ko_wire(&v)?;
                if ko.metadata.tenant != current_head.metadata.tenant
                    || ko.lifecycle.state == LifecycleState::Deleted
                {
                    continue;
                }
                if auth.authorize(&ctx.subject, &ko, Action::Read).is_err() {
                    continue;
                }
                if page.len() == limit {
                    // Lookahead confirmed another visible revision; leave it unconsumed.
                    outcome = HistoryScanOutcome::VisibleContinuation;
                    break 'outer;
                }
                if let Some(ref fc) = self.field_crypto {
                    self.decrypt_read(fc, ctx.tenant.as_deref(), &mut ko)?;
                }
                masker.apply(&mut ko);
                // Measure post-decrypt, post-mask encoded size for the hard response budget (115-R2-02).
                let encoded_len = crate::knowledge::codec::encode_ko_wire(&ko).len();
                if encoded_len > DEFAULT_HISTORY_PAGE_BYTES {
                    return Err(KError::InvalidQuery(
                        "history revision exceeds page response byte budget".into(),
                    ));
                }
                let next_bytes = response_bytes.saturating_add(encoded_len);
                if !page.is_empty() && next_bytes > DEFAULT_HISTORY_PAGE_BYTES {
                    // Hard byte budget reached with a confirmed visible revision left unconsumed.
                    outcome = HistoryScanOutcome::VisibleContinuation;
                    break 'outer;
                }
                response_bytes = next_bytes;
                last_ts = Some(ts);
                page.push((ts, ko));

                // Never claim a visible continuation solely because the raw storage budget ran out (115-R3-01).
                if raw_bytes_read >= MAX_HISTORY_RAW_BYTES_READ && page.len() < limit {
                    outcome = HistoryScanOutcome::StorageBudgetExceeded;
                    break 'outer;
                }
            }

            if exhausted_prefix {
                break;
            }
            if raw_bytes_read >= MAX_HISTORY_RAW_BYTES_READ {
                outcome = HistoryScanOutcome::StorageBudgetExceeded;
                break;
            }
        }
        drop(auth);

        // Recheck auth generation before releasing the page or minting a cursor.
        if self.memory_auth_generation.load(Ordering::Acquire) != auth_generation {
            return Err(KError::Retryable(
                "authorization policy changed during history page read".into(),
            ));
        }

        if matches!(outcome, HistoryScanOutcome::StorageBudgetExceeded) {
            return Err(KError::InvalidQuery(
                "history scan exceeded storage-read byte budget before confirming continuation"
                    .into(),
            ));
        }

        let next_cursor = match (outcome, last_ts) {
            (HistoryScanOutcome::VisibleContinuation, Some(ts)) => {
                Some(self.history_cursors.lock().unwrap().insert(
                    CursorState {
                        subject: ctx.subject,
                        koid: req.koid,
                        snap,
                        last_ts: ts,
                        auth_generation,
                        created_at_ms,
                        expires_at_ms,
                    },
                    now_ms,
                ))
            }
            _ => None,
        };

        Ok(HistoryPage {
            versions: page,
            next_cursor,
        })
    }
}
