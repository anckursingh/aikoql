use rig_core::vector_store::request::SearchFilter;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AikoqlRoute {
    #[default]
    Auto,
    Hybrid,
    Graph,
    Vector,
    Exact,
    HybridPlusGraph,
}

/// Supported equality filters. Conjoined tags require all listed tags.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AikoqlFilter {
    pub tenant: Option<String>,
    pub route: Option<AikoqlRoute>,
    pub tags: Vec<String>,
    #[doc(hidden)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
}

impl AikoqlFilter {
    fn unsupported() -> Self {
        Self {
            unsupported: true,
            ..Self::default()
        }
    }
}

impl SearchFilter for AikoqlFilter {
    type Value = Value;

    fn eq(key: impl AsRef<str>, value: Value) -> Self {
        let mut filter = Self::default();
        match (key.as_ref(), value) {
            ("tenant", Value::String(tenant)) => filter.tenant = Some(tenant),
            ("tag", Value::String(tag)) => filter.tags.push(tag),
            ("route", value) => match serde_json::from_value(value) {
                Ok(route) => filter.route = Some(route),
                Err(_) => return Self::unsupported(),
            },
            _ => return Self::unsupported(),
        }
        filter
    }

    fn gt(_: impl AsRef<str>, _: Value) -> Self {
        Self::unsupported()
    }
    fn lt(_: impl AsRef<str>, _: Value) -> Self {
        Self::unsupported()
    }

    fn and(mut self, rhs: Self) -> Self {
        self.unsupported |= rhs.unsupported
            || matches!((&self.tenant, &rhs.tenant), (Some(a), Some(b)) if a != b)
            || matches!((self.route, rhs.route), (Some(a), Some(b)) if a != b);
        self.tenant = self.tenant.or(rhs.tenant);
        self.route = self.route.or(rhs.route);
        self.tags.extend(rhs.tags);
        self
    }

    fn or(self, _: Self) -> Self {
        Self::unsupported()
    }
}
