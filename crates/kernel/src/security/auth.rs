//! Authorization Manager — RBAC + ACL policy evaluation.
//!
//! Owns the in-memory role-inheritance graph and per-type policy rules loaded
//! from persisted `aikoql:role` and `aikoql:policy` objects. The kernel
//! calls `AuthManager::authorize` before reads, writes, evolves, and deletes.

use crate::knowledge::kom::*;
use crate::storage::repository::KnowledgeRepository;
use crate::storage::store::WriteBatch;
use crate::transaction::kernel::Subject;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const ROLE_TYPE: &str = "aikoql:role";
pub const POLICY_TYPE: &str = "aikoql:policy";

pub(crate) fn is_auth_type(ty: &str) -> bool {
    matches!(ty, ROLE_TYPE | POLICY_TYPE)
}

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

/// A read Deny that names `properties` or `except_properties`: it hides
/// properties of the type and never the object. A binary without this rule
/// reads it as a Deny of the whole type, so it fails closed there.
#[derive(Clone, Debug)]
struct PropertyRule {
    tenant: Option<String>,
    principal: Option<String>,
    resource_type: Option<String>,
    hide: PropertyHide,
}

#[derive(Clone, Debug)]
enum PropertyHide {
    Named(BTreeSet<String>),
    AllExcept(BTreeSet<String>),
}

/// What a subject may not see of one type in one tenant: the policy's names,
/// the same for every object of the type, so the mask itself says nothing
/// about what any object holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PropertyMask {
    /// Properties hidden by name.
    pub hidden: BTreeSet<String>,
    /// When set, every property outside this set is hidden too.
    pub only: Option<BTreeSet<String>>,
}

impl PropertyMask {
    pub fn is_empty(&self) -> bool {
        self.hidden.is_empty() && self.only.is_none()
    }

    pub fn hides(&self, name: &str) -> bool {
        self.hidden.contains(name) || self.only.as_ref().is_some_and(|o| !o.contains(name))
    }
}

/// How many objects this thread was served with something removed, since
/// it started: a caller compares two readings around one request.
pub fn masked_on_this_thread() -> u64 {
    MASKED_HERE.with(|c| c.get())
}

thread_local! {
    static MASKED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Applies the property rules to the objects one read call returns.
pub(crate) struct Masker {
    served: Arc<AtomicU64>,
    rules: Arc<Vec<PropertyRule>>,
    principals: HashSet<String>,
    memo: HashMap<(Option<String>, String), PropertyMask>,
}

impl Masker {
    pub(crate) fn mask_of(&mut self, tenant: Option<&str>, type_name: &str) -> &PropertyMask {
        static NONE: PropertyMask = PropertyMask {
            hidden: BTreeSet::new(),
            only: None,
        };
        if self.rules.is_empty() {
            return &NONE;
        }
        let key = (tenant.map(String::from), type_name.to_string());
        let (rules, principals) = (&self.rules, &self.principals);
        self.memo
            .entry(key)
            .or_insert_with(|| compute_mask(rules, principals, Some(tenant), type_name))
    }

    /// The mask in every tenant at once: what a subject with no tenant of its
    /// own may not name in a query that can reach any tenant's objects.
    pub(crate) fn mask_in_any_tenant(&self, type_name: &str) -> PropertyMask {
        compute_mask(&self.rules, &self.principals, None, type_name)
    }

    /// Whether any rule names this subject at all (whatever its type and
    /// tenant): such a subject's searches score only what it may see.
    pub(crate) fn binds(&self) -> bool {
        self.rules.iter().any(|r| {
            r.principal
                .as_ref()
                .is_none_or(|p| self.principals.contains(p))
        })
    }

    /// The mask a query by a subject scoped to `tenant` is held to: that
    /// tenant's, or every tenant's when the subject has none. `type_name`
    /// `None` (a query over every type) is held to every type's rules.
    pub(crate) fn query_hides(
        &mut self,
        tenant: Option<&str>,
        type_name: Option<&str>,
        name: &str,
    ) -> bool {
        match (tenant, type_name) {
            (Some(t), Some(ty)) => self.mask_of(Some(t), ty).hides(name),
            (None, Some(ty)) => self.mask_in_any_tenant(ty).hides(name),
            (_, None) => self.rules.iter().any(|r| {
                tenant.is_none_or(|t| r.tenant.as_deref().is_none_or(|rt| rt == t))
                    && r.principal
                        .as_ref()
                        .is_none_or(|p| self.principals.contains(p))
                    && match &r.hide {
                        PropertyHide::Named(set) => set.contains(name),
                        PropertyHide::AllExcept(set) => !set.contains(name),
                    }
            }),
        }
    }

    /// Whether any rule hides something of this object's type and tenant.
    pub(crate) fn masks(&mut self, ko: &KnowledgeObject) -> bool {
        !self.rules.is_empty()
            && !self
                .mask_of(ko.metadata.tenant.as_deref(), &ko.metadata.type_name)
                .is_empty()
    }

    /// Remove what the subject may not read. The derived block (summary and
    /// embedding, built from every property) goes whenever the type has a
    /// rule for the subject, whether or not this object holds the property.
    pub(crate) fn apply(&mut self, ko: &mut KnowledgeObject) {
        if !self.masks(ko) {
            return;
        }
        let mask = self.mask_of(ko.metadata.tenant.as_deref(), &ko.metadata.type_name);
        ko.properties.retain(|k, _| !mask.hides(k));
        // an edge is a property that names another object: hidden alike
        ko.relationships.retain(|r| !mask.hides(&r.rel_type));
        ko.semantic = None;
        // the kernel's own extensions keep their ids, links and times; free text goes
        ko.extensions
            .retain(|k, _| SHOWN_EXTENSIONS.contains(&k.as_str()));
        ko.extensions.values_mut().for_each(drop_free_text);
        self.served.fetch_add(1, Ordering::Relaxed);
        MASKED_HERE.with(|c| c.set(c.get() + 1));
    }
}

/// Extensions a bound reader still sees: only keys the kernel writes. A caller's own extension
/// is opaque text, so it is withheld whole.
const SHOWN_EXTENSIONS: &[&str] = &[
    KnowledgeObject::EXT_AUTHORITY,
    KnowledgeObject::EXT_SCOPE,
    KnowledgeObject::EXT_CONTENT_TRUST,
    KnowledgeObject::EXT_TRUST,
    KnowledgeObject::EXT_EPISTEMIC_STATUS,
    KnowledgeObject::EXT_EPISTEMIC_HISTORY,
    KnowledgeObject::EXT_EVIDENCE,
    KnowledgeObject::EXT_LIFECYCLE_HISTORY,
    KnowledgeObject::EXT_VALID_FROM,
    KnowledgeObject::EXT_VALID_TO,
    KnowledgeObject::EXT_VALID_TO_ASSERTED,
    KnowledgeObject::EXT_VERIFIED_EVENT,
    KnowledgeObject::EXT_DERIVATION,
    KnowledgeObject::EXT_CONFIDENCE,
    KnowledgeObject::EXT_SALIENCE,
    KnowledgeObject::EXT_INVALIDATION,
    "claim_holder",
    "claim_until",
    "resolution",
    "replacement",
    "resolution_split_at",
];

/// The written-out text inside the kernel's extensions: reasons, evidence locations and a
/// derivation's caller-named operation and model. Each reads `withheld`, so the record still
/// parses (an invalidation needs its reason) and never looks absent.
const FREE_TEXT: &[&str] = &["reason", "location", "operation", "model"];

fn drop_free_text(v: &mut Value) {
    match v {
        Value::Map(m) => {
            for (k, x) in m.iter_mut() {
                if FREE_TEXT.contains(&k.as_str()) {
                    *x = Value::Text("withheld".into());
                } else {
                    drop_free_text(x);
                }
            }
        }
        Value::List(xs) => xs.iter_mut().for_each(drop_free_text),
        _ => {}
    }
}

/// `tenant`: `Some(t)` matches rules of no tenant or of `t`; `None` matches
/// every rule, whatever its tenant.
fn compute_mask(
    rules: &[PropertyRule],
    principals: &HashSet<String>,
    tenant: Option<Option<&str>>,
    type_name: &str,
) -> PropertyMask {
    let mut mask = PropertyMask::default();
    if type_name == POLICY_TYPE || type_name == ROLE_TYPE {
        return mask;
    }
    for r in rules {
        let applies = tenant.is_none_or(|t| r.tenant.as_deref().is_none_or(|rt| Some(rt) == t))
            && r.principal.as_ref().is_none_or(|p| principals.contains(p))
            && r.resource_type.as_deref().is_none_or(|t| t == type_name);
        if !applies {
            continue;
        }
        match &r.hide {
            PropertyHide::Named(set) => mask.hidden.extend(set.iter().cloned()),
            PropertyHide::AllExcept(set) => {
                mask.only = Some(match mask.only.take() {
                    None => set.clone(),
                    Some(o) => o.intersection(set).cloned().collect(),
                })
            }
        }
    }
    mask
}

fn wild(s: String) -> Option<String> {
    (s != "*").then_some(s)
}

const PROPERTY_KEYS: [&str; 2] = ["properties", "except_properties"];

/// A non-empty list of non-empty names, or `None`.
fn name_set(v: &Value) -> Option<BTreeSet<String>> {
    let Value::List(xs) = v else { return None };
    let set = xs
        .iter()
        .map(|x| value_text(x).filter(|s| !s.is_empty()).map(String::from))
        .collect::<Option<BTreeSet<String>>>()?;
    (!set.is_empty()).then_some(set)
}

/// A policy naming `properties` or `except_properties` is a property rule.
/// One that cannot be read as one (not a Deny on read, both keys, a bad
/// list) hides every property of its type from the principals it names: a
/// missing principal or type names them all.
fn property_rule(ko: &KnowledgeObject) -> Option<PropertyRule> {
    let p = &ko.properties;
    let present: Vec<(&str, &Value)> = PROPERTY_KEYS
        .iter()
        .filter_map(|k| p.get(*k).map(|v| (*k, v)))
        .collect();
    if present.is_empty() {
        return None;
    }
    let is_deny = text_prop(p, "effect").is_some_and(|e| e.eq_ignore_ascii_case("deny"));
    let reads = text_prop(p, "action").is_some_and(|a| a == "*" || a.eq_ignore_ascii_case("read"));
    let parsed = match present.as_slice() {
        [(key, v)] if is_deny && reads => name_set(v).map(|set| {
            if *key == "properties" {
                PropertyHide::Named(set)
            } else {
                PropertyHide::AllExcept(set)
            }
        }),
        _ => None,
    };
    Some(PropertyRule {
        tenant: ko.metadata.tenant.clone(),
        principal: text_prop(p, "principal").and_then(wild),
        resource_type: text_prop(p, "resource_type").and_then(wild),
        hide: parsed.unwrap_or_else(|| PropertyHide::AllExcept(BTreeSet::new())),
    })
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
    property_rules: Arc<Vec<PropertyRule>>,
    /// Objects served masked; kept across reloads (see `refresh`).
    masked_served: Arc<AtomicU64>,
    unavailable: bool,
}

/// A stored authorization head references a version that could not be read.
pub(crate) const MISSING_HEAD_VERSION: &str = "head points at missing version";

impl AuthManager {
    /// Load role and policy objects from one repository view.
    pub fn load(repo: &KnowledgeRepository) -> KResult<Self> {
        Ok(Self::from_objects(repo.authorization_objects()?.iter()))
    }

    pub(crate) fn load_replacing(
        repo: &KnowledgeRepository,
        changes: &BTreeMap<KOID, Option<KnowledgeObject>>,
        batch: &mut WriteBatch,
    ) -> KResult<Self> {
        let objects = repo.authorization_objects()?;
        let mut heads: BTreeMap<_, _> = objects.iter().map(|ko| (ko.koid, ko)).collect();
        for (id, object) in changes {
            if let Some(ko) = object {
                heads.insert(*id, ko);
            } else {
                heads.remove(id);
            }
        }
        repo.put_auth_manifest(batch, heads.values().copied());
        Ok(Self::from_objects(heads.into_values()))
    }

    fn from_objects<'a>(objects: impl IntoIterator<Item = &'a KnowledgeObject>) -> Self {
        let mut auth = AuthManager::default();
        let mut property_rules = Vec::new();
        for ko in objects {
            if ko.metadata.type_name == ROLE_TYPE {
                if let Some(name) = text_prop(&ko.properties, "name") {
                    auth.role_parents
                        .insert(name, text_list(&ko.properties, "parents"));
                }
            } else if ko.metadata.type_name == POLICY_TYPE {
                if let Some(target) = text_prop(&ko.properties, "target_type") {
                    auth.policies
                        .insert(target, parse_acl_rules(&ko.properties, "rules"));
                } else if let Some(rule) = property_rule(ko) {
                    property_rules.push(rule);
                } else if let Some(rule) = deny_rule(ko) {
                    auth.denies.push(rule);
                }
            }
        }
        auth.property_rules = Arc::new(property_rules);
        auth
    }

    /// Reload from the repository, replacing the cached graph.
    pub fn refresh(&mut self, repo: &KnowledgeRepository) -> KResult<()> {
        self.install_loaded(Self::load(repo)?);
        Ok(())
    }

    pub(crate) fn install_loaded(&mut self, mut loaded: Self) {
        loaded.masked_served = Arc::clone(&self.masked_served);
        *self = loaded;
    }

    /// Decide whether `subject` may perform `action` on `ko`.
    pub(crate) fn mark_unavailable(&mut self) {
        self.unavailable = true;
        self.property_rules = Arc::new(vec![PropertyRule {
            tenant: None,
            principal: None,
            resource_type: None,
            hide: PropertyHide::AllExcept(BTreeSet::new()),
        }]);
    }

    pub(crate) fn require_available(&self) -> KResult<()> {
        if self.unavailable {
            return Err(KError::Store("journal commit outcome is unknown".into()));
        }
        Ok(())
    }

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
        // Out of the caller's scope, an object reads like an id nothing was stored under. Ids can
        // be computed by others (discovery records are named by their content, imported rows by
        // their source, container and key), so "exists, but not yours" would say which exist.
        let out_of_scope = || KError::NotFound(koid);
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
        let principals = self.effective_principals(subject);
        // admin is a role, held directly or inherited, never a name: a subject called "admin"
        // without the role is no admin (principals hold the name too)
        let is_admin = self.holds_admin(subject);
        // POLICY-ENF: an explicit deployed Deny overrides ownership and admin.
        self.check_denies(subject, &principals, tenant, koid, type_name, action)?;
        // T-55 (POC-3 P3-009 MEDIUM): a tenant-less READ is confined to
        // shared (untenanted) rows — scoped data fails closed instead of
        // leaking every tenant's head. Only an explicit admin role (direct
        // or inherited) is the global channel; ownership alone does not
        // bypass — the tenant pin is the door for an unscoped principal.
        if action == Action::Read && subject.tenant.is_none() && tenant.is_some() && !is_admin {
            return Err(out_of_scope());
        }
        if subject.name == security.owner || is_admin {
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

    /// The properties of `type_name` in `tenant` that `subject` may not read.
    /// Roles and policies are never masked: an admin must see what binds them.
    pub fn property_mask(
        &self,
        subject: &Subject,
        tenant: Option<&str>,
        type_name: &str,
    ) -> PropertyMask {
        self.masker(subject).mask_of(tenant, type_name).clone()
    }

    /// One read call's view of the property rules: the rules and the
    /// subject's principals are taken once, so a policy change during a scan
    /// never masks half of it.
    /// Changes whenever a mask could: the property rules, and (when there are
    /// any) the role graph they reach principals through. A job's identity
    /// carries it, so a policy change never answers from an older job.
    pub(crate) fn rules_digest(&self) -> [u8; 32] {
        let mut parts: Vec<String> = self
            .property_rules
            .iter()
            .map(|r| format!("{r:?}"))
            .collect();
        if !parts.is_empty() {
            let mut roles: Vec<_> = self.role_parents.iter().collect();
            roles.sort();
            parts.push(format!("{roles:?}"));
        }
        parts.sort();
        crate::knowledge::kom::sha256(parts.join("\n").as_bytes())
    }

    pub(crate) fn masked_objects_served(&self) -> u64 {
        self.masked_served.load(Ordering::Relaxed)
    }

    /// The process's own services (`Subject::internal`) are held to no rule.
    pub(crate) fn masker(&self, subject: &Subject) -> Masker {
        let rules = if subject.is_internal() {
            Arc::default()
        } else {
            Arc::clone(&self.property_rules)
        };
        let principals = if rules.is_empty() {
            HashSet::new()
        } else {
            self.effective_principals(subject)
        };
        Masker {
            served: Arc::clone(&self.masked_served),
            rules,
            principals,
            memo: HashMap::new(),
        }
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
        self.require_available()?;
        if self.denies.is_empty() {
            return Ok(());
        }
        let principals = self.effective_principals(subject);
        self.check_denies(subject, &principals, tenant, koid, type_name, Action::Write)
    }

    pub(crate) fn check_type_read(
        &self,
        subject: &Subject,
        tenant: &Option<String>,
        type_name: &str,
    ) -> KResult<()> {
        self.check_denies(
            subject,
            &self.effective_principals(subject),
            tenant,
            KOID::ZERO,
            type_name,
            Action::Read,
        )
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
        self.require_available()?;
        // the process's own services are held to no deployed policy, as the masker holds
        // them to no property rule: a tenant deny cannot reach the operator's migration
        if subject.is_internal() {
            return Ok(());
        }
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

    /// Whether `subject` holds the admin role, directly or inherited (a role, never a name).
    pub fn holds_admin(&self, subject: &Subject) -> bool {
        !self.unavailable && (subject.is_admin() || self.effective_roles(subject).contains("admin"))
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
