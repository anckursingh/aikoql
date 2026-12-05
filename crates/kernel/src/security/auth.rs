//! Authorization Manager — RBAC + ACL policy evaluation.
//!
//! Owns the in-memory role-inheritance graph and per-type policy rules loaded
//! from persisted `aikoql:role` and `aikoql:policy` objects. The kernel
//! calls `AuthManager::authorize` before reads, writes, evolves, and deletes.

use crate::knowledge::kom::*;
use crate::storage::repository::KnowledgeRepository;
use crate::transaction::kernel::Subject;
use std::collections::{HashMap, HashSet};

pub const ROLE_TYPE: &str = "aikoql:role";
pub const POLICY_TYPE: &str = "aikoql:policy";

fn value_text(v: &Value) -> Option<&str> {
    match v {
        Value::Text(s) => Some(s),
        _ => None,
    }
}

fn text_prop(props: &PropertyMap, key: &str) -> Option<String> {
    props.get(key).and_then(value_text).map(String::from)
}

fn text_list(props: &PropertyMap, key: &str) -> Vec<String> {
    match props.get(key) {
        Some(Value::List(xs)) => xs.iter().filter_map(value_text).map(String::from).collect(),
        _ => Vec::new(),
    }
}

fn parse_acl_rules(props: &PropertyMap, key: &str) -> Vec<AclEntry> {
    let mut out = Vec::new();
    let Some(Value::List(xs)) = props.get(key) else {
        return out;
    };
    for x in xs {
        let Value::Map(m) = x else { continue };
        let principal = m.get("principal").and_then(value_text).map(String::from);
        let action = m
            .get("action")
            .and_then(value_text)
            .and_then(Action::from_name);
        let effect = m
            .get("effect")
            .and_then(value_text)
            .and_then(Effect::from_name);
        if let (Some(p), Some(a), Some(e)) = (principal, action, effect) {
            out.push(AclEntry {
                principal: p,
                action: a,
                effect: e,
            });
        }
    }
    out
}

fn access_denied(subject: &Subject, action: Action, koid: KOID) -> KError {
    KError::AccessDenied {
        subject: subject.name.clone(),
        action,
        koid,
    }
}

/// POLICY-ENF: a `deploy_policy` Deny (`effect`/`principal`/`action`/
/// `resource_type`). `None` fields are the `*` wildcard. Only Deny is
/// enforced: a deployed Allow never grants (it stays advisory), and
/// `condition` is not evaluated, so a conditional Deny binds always.
#[derive(Clone, Debug)]
struct DenyRule {
    tenant: Option<String>,
    principal: Option<String>,
    action: Option<Action>,
    resource_type: Option<String>,
}

fn wild(s: String) -> Option<String> {
    (s != "*").then_some(s)
}

/// A deploy-shape policy that is a Deny, or `None`. An unknown action name
/// is skipped rather than widened to `*`.
fn deny_rule(ko: &KnowledgeObject) -> Option<DenyRule> {
    let p = &ko.properties;
    if !text_prop(p, "effect")?.eq_ignore_ascii_case("deny") {
        return None;
    }
    let action = text_prop(p, "action")?.to_ascii_lowercase();
    let action = match action.as_str() {
        "*" => None,
        a => Some(Action::from_name(a)?),
    };
    Some(DenyRule {
        tenant: ko.metadata.tenant.clone(),
        principal: wild(text_prop(p, "principal")?),
        action,
        resource_type: wild(text_prop(p, "resource_type")?),
    })
}

/// In-memory authorization cache.
#[derive(Clone, Debug, Default)]
pub struct AuthManager {
    role_parents: HashMap<String, Vec<String>>,
    policies: HashMap<String, Vec<AclEntry>>,
    denies: Vec<DenyRule>,
}

impl AuthManager {
    /// Load role and policy objects from the repository.
    pub fn load(repo: &KnowledgeRepository) -> KResult<Self> {
        let mut auth = AuthManager::default();
        for (koid, _version, ts, state) in repo.scan_heads()? {
            // a forgotten role or policy no longer binds anyone
            if state == LifecycleState::Deleted {
                continue;
            }
            let Some(ko) = repo.get_object_version(&koid, ts)? else {
                return Err(KError::Store("head points at missing version".into()));
            };
            if ko.metadata.type_name == ROLE_TYPE {
                if let Some(name) = text_prop(&ko.properties, "name") {
                    auth.role_parents
                        .insert(name, text_list(&ko.properties, "parents"));
                }
            } else if ko.metadata.type_name == POLICY_TYPE {
                if let Some(target) = text_prop(&ko.properties, "target_type") {
                    auth.policies
                        .insert(target, parse_acl_rules(&ko.properties, "rules"));
                } else if let Some(rule) = deny_rule(&ko) {
                    auth.denies.push(rule);
                }
            }
        }
        Ok(auth)
    }

    /// Reload from the repository, replacing the cached graph.
    pub fn refresh(&mut self, repo: &KnowledgeRepository) -> KResult<()> {
        *self = Self::load(repo)?;
        Ok(())
    }

    /// Decide whether `subject` may perform `action` on `ko`.
    pub fn authorize(
        &self,
        subject: &Subject,
        ko: &KnowledgeObject,
        action: Action,
    ) -> KResult<()> {
        self.authorize_parts(
            subject,
            &ko.metadata.tenant,
            ko.koid,
            &ko.security,
            &ko.metadata.type_name,
            action,
        )
    }

    /// The same decision on the KO's parts — P5-M16's slim read carries
    /// exactly these fields (tenant, koid, security, type_name) without the
    /// full object. The full-KO re-check on the materialized top-k keeps the
    /// committed-bytes authority.
    pub(crate) fn authorize_parts(
        &self,
        subject: &Subject,
        tenant: &Option<String>,
        koid: KOID,
        security: &SecurityDescriptor,
        type_name: &str,
        action: Action,
    ) -> KResult<()> {
        // Discovery records are named by their content, so another scope could guess an id: out
        // of scope, one must look like an id nothing was stored under.
        let out_of_scope = || {
            if crate::knowledge::proposal::is_record_type(type_name) {
                KError::NotFound(koid)
            } else {
                access_denied(subject, action, koid)
            }
        };
        // R9: tenant scope confinement. A tenant-scoped subject may only touch
        // objects in that tenant. Checked first so not even ownership or
        // admin bypasses it — an unscoped subject (tenant None) keeps the
        // pre-R9 behavior.
        if let (Some(st), Some(kt)) = (&subject.tenant, tenant) {
            if st != kt {
                return Err(out_of_scope());
            }
        }
        // T-66 (POC-3 post-fix re-run Issue 2): strict isolation — a
        // tenant-scoped subject reads ONLY its own tenant's rows. An
        // untenanted row is not confined to that tenant, so a scoped READ
        // of one fails closed with the same strength as the cross-tenant
        // deny above (not even ownership or admin bypasses it — the
        // corpus's scoped sessions are both). Writes are untouched.
        if action == Action::Read && subject.tenant.is_some() && tenant.is_none() {
            return Err(out_of_scope());
        }
        let is_admin = subject.is_admin();
        let principals = self.effective_principals(subject);
        // POLICY-ENF: an explicit deployed Deny overrides ownership and admin.
        self.check_denies(subject, &principals, tenant, koid, type_name, action)?;
        // T-55 (POC-3 P3-009 MEDIUM): a tenant-less READ is confined to
        // shared (untenanted) rows — scoped data fails closed instead of
        // leaking every tenant's head. Only an explicit admin role (direct
        // or inherited) is the global channel; ownership alone does not
        // bypass — the tenant pin is the door for an unscoped principal.
        if action == Action::Read
            && subject.tenant.is_none()
            && tenant.is_some()
            && !is_admin
            && !principals.contains("admin")
        {
            return Err(out_of_scope());
        }
        if subject.name == security.owner || is_admin {
            return Ok(());
        }
        if principals.contains("admin") {
            return Ok(());
        }
        if let Some(allowed) = Self::eval_acl(&security.acl, &principals, action) {
            return if allowed {
                Ok(())
            } else {
                Err(access_denied(subject, action, koid))
            };
        }
        if let Some(rules) = self.policies.get(type_name) {
            if let Some(allowed) = Self::eval_acl(rules, &principals, action) {
                return if allowed {
                    Ok(())
                } else {
                    Err(access_denied(subject, action, koid))
                };
            }
        }
        Err(access_denied(subject, action, koid))
    }

    /// POLICY-ENF: a create has no head to authorize, so `remember` asks
    /// this before minting an object of `type_name`.
    pub(crate) fn check_create(
        &self,
        subject: &Subject,
        tenant: &Option<String>,
        koid: KOID,
        type_name: &str,
    ) -> KResult<()> {
        if self.denies.is_empty() {
            return Ok(());
        }
        let principals = self.effective_principals(subject);
        self.check_denies(subject, &principals, tenant, koid, type_name, Action::Write)
    }

    fn check_denies(
        &self,
        subject: &Subject,
        principals: &HashSet<String>,
        tenant: &Option<String>,
        koid: KOID,
        type_name: &str,
        action: Action,
    ) -> KResult<()> {
        // roles and policies themselves are exempt: a `* * *` deny must not
        // lock the admin out of forgetting it
        if type_name == POLICY_TYPE || type_name == ROLE_TYPE {
            return Ok(());
        }
        let hit = self.denies.iter().any(|r| {
            (r.tenant.is_none() || r.tenant == *tenant)
                && r.principal.as_ref().is_none_or(|p| principals.contains(p))
                && r.action.is_none_or(|a| a == action)
                && r.resource_type.as_deref().is_none_or(|t| t == type_name)
        });
        if hit {
            return Err(access_denied(subject, action, koid));
        }
        Ok(())
    }

    fn effective_principals(&self, subject: &Subject) -> HashSet<String> {
        let mut principals = HashSet::new();
        principals.insert(subject.name.clone());
        principals.extend(self.effective_roles(subject));
        principals
    }

    fn effective_roles(&self, subject: &Subject) -> HashSet<String> {
        let mut roles = HashSet::new();
        let mut stack: Vec<String> = Vec::new();
        for r in &subject.roles {
            if roles.insert(r.clone()) {
                stack.push(r.clone());
            }
        }
        while let Some(r) = stack.pop() {
            if let Some(parents) = self.role_parents.get(&r) {
                for p in parents {
                    if roles.insert(p.clone()) {
                        stack.push(p.clone());
                    }
                }
            }
        }
        roles
    }

    fn eval_acl(
        entries: &[AclEntry],
        principals: &HashSet<String>,
        action: Action,
    ) -> Option<bool> {
        let mut allowed = false;
        for e in entries {
            // "*" names every principal — tenant confinement has already run
            // (authorize_parts), so it never reaches across tenants
            if e.principal != "*" && !principals.contains(&e.principal) {
                continue;
            }
            if e.action != action && e.action != Action::Admin {
                continue;
            }
            match e.effect {
                Effect::Deny => return Some(false),
                Effect::Allow => allowed = true,
            }
        }
        if allowed {
            Some(true)
        } else {
            None
        }
    }
}
