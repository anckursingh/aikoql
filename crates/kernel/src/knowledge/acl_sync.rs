//! Live upstream permission sync planner (addresses competitive gap #8).
//!
//! Compares an authoritative upstream ACL snapshot (from Postgres, Snowflake,
//! Databricks Unity Catalog, etc.) against derived AIKOQL knowledge grants and
//! produces a deterministic, fail-closed revocation/grant plan.
//!
//! Security invariants:
//! - **Fail-closed anti-rollback:** refuses older snapshots (`epoch < last_applied`)
//!   AND conflicting equal-epoch snapshots (`epoch == last_applied` with non-empty
//!   deltas), so replayed/conflicting snapshots can never resurrect revoked access.
//! - **Epoch survives full revocation:** callers pass `last_applied_epoch: Option<u64>`
//!   tracked independently of active grant rows, plus `target_koids` so newly created
//!   or post-revocation objects can receive grants.
//! - **Idempotent:** re-applying the exact same snapshot produces zero grants
//!   and zero revocations.
//! - **Tenant-scoped & deduplicated:** duplicate grant rows are deduplicated by
//!   `(koid, principal)` and revocations/grants never cross tenant boundaries.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Authoritative principal set reported by an upstream data source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UpstreamAclSnapshot {
    pub source: String,
    pub resource: String,
    pub tenant: Option<String>,
    pub snapshot_epoch: u64,
    pub allowed_principals: BTreeSet<String>,
}

/// One derived knowledge object's current principal grant linked to an upstream table.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct DerivedGrant {
    pub koid: String,
    pub source: String,
    pub resource: String,
    pub tenant: Option<String>,
    pub principal: String,
    pub applied_epoch: u64,
}

/// One concrete revoke or grant instruction produced by [`plan_acl_sync`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct GrantDelta {
    pub koid: String,
    pub principal: String,
    pub source: String,
    pub resource: String,
    pub tenant: Option<String>,
}

/// Deterministic sync plan produced by [`plan_acl_sync`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AclSyncPlan {
    pub source: String,
    pub resource: String,
    pub tenant: Option<String>,
    pub snapshot_epoch: u64,
    /// True when the snapshot was refused because it is older than or conflicts
    /// with the already-applied epoch for this resource.
    pub stale_snapshot_refused: bool,
    pub to_revoke: Vec<GrantDelta>,
    pub to_grant: Vec<GrantDelta>,
    pub unchanged_count: usize,
}

fn norm_tenant(t: &Option<String>) -> Option<&str> {
    t.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Compute the minimal, fail-closed revocation and grant plan for all derived
/// knowledge objects backed by `snapshot.(source, resource, tenant)`.
///
/// - `last_applied_epoch`: persisted high-water epoch for `(source, resource, tenant)`,
///   independent of active rows (prevents epoch reset when the last grant is revoked).
/// - `target_koids`: explicit set of derived KOIDs backed by this resource (allows
///   granting access after full revocation or when new objects are derived).
pub fn plan_acl_sync(
    snapshot: &UpstreamAclSnapshot,
    existing_grants: &[DerivedGrant],
    last_applied_epoch: Option<u64>,
    target_koids: &[String],
) -> AclSyncPlan {
    let snap_source = snapshot.source.trim();
    let snap_resource = snapshot.resource.trim();
    let snap_tenant = norm_tenant(&snapshot.tenant);

    // Deduplicate matching active grants by (koid, principal), keeping max applied_epoch.
    let mut deduped: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut max_row_epoch = 0u64;
    for g in existing_grants {
        let g_source = g.source.trim();
        let g_resource = g.resource.trim();
        let g_tenant = norm_tenant(&g.tenant);
        let koid = g.koid.trim();
        let principal = g.principal.trim();
        if koid.is_empty() || principal.is_empty() {
            continue;
        }
        if g_source == snap_source && g_resource == snap_resource && g_tenant == snap_tenant {
            max_row_epoch = max_row_epoch.max(g.applied_epoch);
            deduped
                .entry((koid.to_string(), principal.to_string()))
                .and_modify(|e| *e = (*e).max(g.applied_epoch))
                .or_insert(g.applied_epoch);
        }
    }

    let effective_epoch = last_applied_epoch.unwrap_or(0).max(max_row_epoch);

    // Strictly older snapshot: always fail closed.
    if snapshot.snapshot_epoch < effective_epoch {
        return AclSyncPlan {
            source: snap_source.to_string(),
            resource: snap_resource.to_string(),
            tenant: snap_tenant.map(str::to_owned),
            snapshot_epoch: snapshot.snapshot_epoch,
            stale_snapshot_refused: true,
            to_revoke: Vec::new(),
            to_grant: Vec::new(),
            unchanged_count: deduped.len(),
        };
    }

    let allowed: BTreeSet<&str> = snapshot
        .allowed_principals
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    let mut to_revoke = BTreeSet::new();
    let mut to_grant = BTreeSet::new();
    let mut unchanged_count = 0usize;
    let mut known_koids: BTreeSet<String> = target_koids
        .iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .collect();

    for (koid, principal) in deduped.keys() {
        known_koids.insert(koid.clone());
        if allowed.contains(principal.as_str()) {
            unchanged_count += 1;
        } else {
            to_revoke.insert(GrantDelta {
                koid: koid.clone(),
                principal: principal.clone(),
                source: snap_source.to_string(),
                resource: snap_resource.to_string(),
                tenant: snap_tenant.map(str::to_owned),
            });
        }
    }

    for koid in known_koids {
        for &principal in &allowed {
            if !deduped.contains_key(&(koid.clone(), principal.to_string())) {
                to_grant.insert(GrantDelta {
                    koid: koid.clone(),
                    principal: principal.to_string(),
                    source: snap_source.to_string(),
                    resource: snap_resource.to_string(),
                    tenant: snap_tenant.map(str::to_owned),
                });
            }
        }
    }

    // Equal-epoch conflict: if the snapshot tries to change grants at the already-applied
    // epoch, fail closed to prevent replayed/conflicting snapshots from resurrecting access.
    if effective_epoch > 0
        && snapshot.snapshot_epoch == effective_epoch
        && (!to_revoke.is_empty() || !to_grant.is_empty())
    {
        return AclSyncPlan {
            source: snap_source.to_string(),
            resource: snap_resource.to_string(),
            tenant: snap_tenant.map(str::to_owned),
            snapshot_epoch: snapshot.snapshot_epoch,
            stale_snapshot_refused: true,
            to_revoke: Vec::new(),
            to_grant: Vec::new(),
            unchanged_count: deduped.len(),
        };
    }

    AclSyncPlan {
        source: snap_source.to_string(),
        resource: snap_resource.to_string(),
        tenant: snap_tenant.map(str::to_owned),
        snapshot_epoch: snapshot.snapshot_epoch,
        stale_snapshot_refused: false,
        to_revoke: to_revoke.into_iter().collect(),
        to_grant: to_grant.into_iter().collect(),
        unchanged_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(koid: &str, principal: &str, tenant: Option<&str>, epoch: u64) -> DerivedGrant {
        DerivedGrant {
            koid: koid.into(),
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: tenant.map(str::to_owned),
            principal: principal.into(),
            applied_epoch: epoch,
        }
    }

    #[test]
    fn revokes_removed_principal_grants_new_and_ignores_other_tenants() {
        let grants = vec![
            grant("k1", "alice", Some("t1"), 1),
            grant("k1", "bob", Some("t1"), 1),
            grant("k9", "bob", Some("t2"), 1), // different tenant must NEVER be touched
        ];
        let snap = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 2,
            allowed_principals: ["alice".into(), "carol".into()].into_iter().collect(),
        };

        let plan = plan_acl_sync(&snap, &grants, Some(1), &[]);
        assert!(!plan.stale_snapshot_refused);
        assert_eq!(plan.unchanged_count, 1);
        assert_eq!(plan.to_revoke.len(), 1);
        assert_eq!(plan.to_revoke[0].principal, "bob");
        assert_eq!(plan.to_revoke[0].koid, "k1");
        assert_eq!(plan.to_grant.len(), 1);
        assert_eq!(plan.to_grant[0].principal, "carol");
    }

    #[test]
    fn refuses_stale_and_conflicting_equal_epoch_snapshots() {
        let grants = vec![grant("k1", "alice", Some("t1"), 5)];
        // Strictly older snapshot refused
        let stale = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 4,
            allowed_principals: ["alice".into(), "bob_revoked".into()].into_iter().collect(),
        };
        let p_stale = plan_acl_sync(&stale, &grants, Some(5), &[]);
        assert!(p_stale.stale_snapshot_refused);
        assert!(p_stale.to_grant.is_empty());

        // Equal-epoch conflicting snapshot attempting to resurrect bob_revoked MUST be refused
        let replay = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 5,
            allowed_principals: ["alice".into(), "bob_revoked".into()].into_iter().collect(),
        };
        let p_replay = plan_acl_sync(&replay, &grants, Some(5), &[]);
        assert!(p_replay.stale_snapshot_refused);
        assert!(p_replay.to_grant.is_empty());
        assert!(p_replay.to_revoke.is_empty());
    }

    #[test]
    fn last_grant_revocation_preserves_epoch_and_allows_future_grants() {
        // All grants were revoked at epoch 10, so existing_grants is empty.
        let stale = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 9,
            allowed_principals: ["alice".into()].into_iter().collect(),
        };
        let p_stale = plan_acl_sync(&stale, &[], Some(10), &["k1".into()]);
        assert!(p_stale.stale_snapshot_refused);
        assert!(p_stale.to_grant.is_empty());

        let newer = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 11,
            allowed_principals: ["alice".into()].into_iter().collect(),
        };
        let p_new = plan_acl_sync(&newer, &[], Some(10), &["k1".into()]);
        assert!(!p_new.stale_snapshot_refused);
        assert_eq!(p_new.to_grant.len(), 1);
        assert_eq!(p_new.to_grant[0].koid, "k1");
        assert_eq!(p_new.to_grant[0].principal, "alice");
    }

    #[test]
    fn identical_snapshot_is_idempotent_and_deduplicates_duplicate_rows() {
        let grants = vec![
            grant("k1", "alice", Some("t1"), 2),
            grant("k1", "alice", Some("t1"), 3), // duplicate row
        ];
        let snap = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 3,
            allowed_principals: ["alice".into()].into_iter().collect(),
        };
        let plan = plan_acl_sync(&snap, &grants, Some(3), &[]);
        assert!(!plan.stale_snapshot_refused);
        assert_eq!(plan.unchanged_count, 1);
        assert!(plan.to_revoke.is_empty());
        assert!(plan.to_grant.is_empty());
    }
}
