//! Live upstream permission sync planner (addresses competitive gap #8).
//!
//! Compares an authoritative upstream ACL snapshot (from Postgres, Snowflake,
//! Databricks Unity Catalog, etc.) against derived AIKOQL knowledge grants and
//! produces a deterministic, fail-closed revocation/grant plan.
//!
//! Security invariants:
//! - **Fail-closed anti-rollback:** if an incoming snapshot's `snapshot_epoch`
//!   is older than the highest epoch already applied for that resource, the
//!   sync is **refused** so stale snapshots can never resurrect revoked access.
//! - **Idempotent:** re-applying the exact same snapshot produces zero grants
//!   and zero revocations.
//! - **Tenant-scoped:** revocations and grants never cross tenant boundaries.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
    /// True when the snapshot was refused because it is older than applied state.
    pub stale_snapshot_refused: bool,
    pub to_revoke: Vec<GrantDelta>,
    pub to_grant: Vec<GrantDelta>,
    pub unchanged_count: usize,
}

/// Compute the minimal, fail-closed revocation and grant plan for all derived
/// knowledge objects backed by `snapshot.(source, resource, tenant)`.
pub fn plan_acl_sync(
    snapshot: &UpstreamAclSnapshot,
    existing_grants: &[DerivedGrant],
) -> AclSyncPlan {
    let matching: Vec<&DerivedGrant> = existing_grants
        .iter()
        .filter(|g| {
            g.source == snapshot.source
                && g.resource == snapshot.resource
                && g.tenant == snapshot.tenant
        })
        .collect();

    let max_applied_epoch = matching.iter().map(|g| g.applied_epoch).max().unwrap_or(0);

    // Fail-closed anti-rollback: refuse stale snapshots that could resurrect revoked access.
    if snapshot.snapshot_epoch < max_applied_epoch {
        return AclSyncPlan {
            source: snapshot.source.clone(),
            resource: snapshot.resource.clone(),
            tenant: snapshot.tenant.clone(),
            snapshot_epoch: snapshot.snapshot_epoch,
            stale_snapshot_refused: true,
            to_revoke: Vec::new(),
            to_grant: Vec::new(),
            unchanged_count: matching.len(),
        };
    }

    let mut to_revoke = BTreeSet::new();
    let mut to_grant = BTreeSet::new();
    let mut unchanged_count = 0usize;
    let mut known_koids = BTreeSet::new();
    let mut current_pairs = BTreeSet::new();

    for g in &matching {
        known_koids.insert(g.koid.clone());
        current_pairs.insert((g.koid.clone(), g.principal.clone()));
        if snapshot.allowed_principals.contains(&g.principal) {
            unchanged_count += 1;
        } else {
            to_revoke.insert(GrantDelta {
                koid: g.koid.clone(),
                principal: g.principal.clone(),
                source: snapshot.source.clone(),
                resource: snapshot.resource.clone(),
                tenant: snapshot.tenant.clone(),
            });
        }
    }

    for koid in known_koids {
        for principal in &snapshot.allowed_principals {
            if !current_pairs.contains(&(koid.clone(), principal.clone())) {
                to_grant.insert(GrantDelta {
                    koid: koid.clone(),
                    principal: principal.clone(),
                    source: snapshot.source.clone(),
                    resource: snapshot.resource.clone(),
                    tenant: snapshot.tenant.clone(),
                });
            }
        }
    }

    AclSyncPlan {
        source: snapshot.source.clone(),
        resource: snapshot.resource.clone(),
        tenant: snapshot.tenant.clone(),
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

        let plan = plan_acl_sync(&snap, &grants);
        assert!(!plan.stale_snapshot_refused);
        assert_eq!(plan.unchanged_count, 1);
        assert_eq!(plan.to_revoke.len(), 1);
        assert_eq!(plan.to_revoke[0].principal, "bob");
        assert_eq!(plan.to_revoke[0].koid, "k1");
        assert_eq!(plan.to_grant.len(), 1);
        assert_eq!(plan.to_grant[0].principal, "carol");
    }

    #[test]
    fn refuses_stale_snapshot_to_prevent_permission_rollback() {
        let grants = vec![grant("k1", "alice", Some("t1"), 5)];
        let stale = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 4,
            allowed_principals: ["alice".into(), "bob_revoked".into()].into_iter().collect(),
        };

        let plan = plan_acl_sync(&stale, &grants);
        assert!(plan.stale_snapshot_refused);
        assert!(plan.to_revoke.is_empty());
        assert!(plan.to_grant.is_empty());
    }

    #[test]
    fn identical_snapshot_is_idempotent() {
        let grants = vec![grant("k1", "alice", Some("t1"), 3)];
        let snap = UpstreamAclSnapshot {
            source: "pg".into(),
            resource: "sales.customers".into(),
            tenant: Some("t1".into()),
            snapshot_epoch: 3,
            allowed_principals: ["alice".into()].into_iter().collect(),
        };
        let plan = plan_acl_sync(&snap, &grants);
        assert!(!plan.stale_snapshot_refused);
        assert_eq!(plan.unchanged_count, 1);
        assert!(plan.to_revoke.is_empty());
        assert!(plan.to_grant.is_empty());
    }
}
