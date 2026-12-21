use crate::chat::client::ChatConfig;
use serde::Serialize;

const MANIFEST_VERSION: &str = "1.0.0";
const PLUGIN_ID: &str = "aikoql.intelligence.query";

#[derive(Serialize)]
pub(crate) struct ProviderManifest {
    manifest_version: &'static str,
    plugin_id: &'static str,
    capability: &'static str,
    provider: &'static str,
    model: String,
    schemas: SchemaVersions,
    grammar: GrammarSupport,
    data_handling: &'static str,
    resource_limits: ResourceLimits,
}

#[derive(Serialize)]
struct SchemaVersions {
    request: &'static str,
    response: &'static str,
    generated_query: &'static str,
}

#[derive(Serialize)]
struct GrammarSupport {
    version: String,
    features: Vec<&'static str>,
}

#[derive(Serialize)]
struct ResourceLimits {
    max_question_chars: usize,
    max_context_bytes: usize,
    max_rows: u32,
    timeout_secs: u64,
    max_provider_response_bytes: usize,
    max_concurrent_generations: usize,
}

pub(crate) fn build_manifest(config: &ChatConfig) -> ProviderManifest {
    ProviderManifest {
        manifest_version: MANIFEST_VERSION,
        plugin_id: PLUGIN_ID,
        capability: "query_generation",
        provider: "openai_compatible",
        model: config.model.clone(),
        schemas: SchemaVersions {
            request: "intelligence-query-request/2.0.0",
            response: "intelligence-query-response/2.0.0",
            generated_query: "generated-query/2.0.0",
        },
        grammar: GrammarSupport {
            version: format!("ast-{}", aikoql_compiler::parser::ast::AST_VERSION),
            features: super::context::supported_features(),
        },
        data_handling: "caller-visible ontology metadata, question, locale/time-zone hints and row limit are sent to the configured endpoint; result rows are excluded and credentials never enter the prompt or manifest",
        resource_limits: ResourceLimits {
            max_question_chars: super::contracts::MAX_QUESTION_CHARS,
            max_context_bytes: super::context::MAX_CONTEXT_BYTES,
            max_rows: super::contracts::MAX_ROWS,
            timeout_secs: config.timeout_secs,
            max_provider_response_bytes: crate::chat::client::MAX_BODY,
            max_concurrent_generations: super::MAX_CONCURRENT_GENERATIONS,
        },
    }
}

pub(crate) fn attach_manifest(
    response: &mut serde_json::Value,
    config: &ChatConfig,
) -> Result<(), String> {
    let value = serde_json::to_value(build_manifest(config))
        .map_err(|error| format!("serialize intelligence provider manifest: {error}"))?;
    response
        .as_object_mut()
        .ok_or_else(|| "intelligence response must be an object".to_string())?
        .insert("model".into(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::chat::client::ChatConfig;
    use serde_json::json;

    #[test]
    fn ac035_manifest_is_versioned_complete_and_contains_no_provider_secrets() {
        let config = ChatConfig {
            url: "https://user:MANIFEST_SECRET@example.invalid/v1".into(),
            model: "local-qwen".into(),
            api_key_env: Some("MANIFEST_SECRET_ENV".into()),
            timeout_secs: 45,
        };
        let mut response = json!({"status":"preview_ready"});
        super::attach_manifest(&mut response, &config).unwrap();
        let value = &response["model"];
        assert_eq!(value["manifest_version"], "1.0.0");
        assert_eq!(value["capability"], "query_generation");
        assert_eq!(value["provider"], "openai_compatible");
        assert_eq!(value["model"], "local-qwen");
        assert_eq!(
            value["schemas"]["request"],
            "intelligence-query-request/2.0.0"
        );
        assert_eq!(value["grammar"]["version"], "ast-1");
        assert!(value["grammar"]["features"]
            .as_array()
            .unwrap()
            .contains(&json!("match")));
        assert!(value["data_handling"].is_string());
        assert_eq!(value["resource_limits"]["timeout_secs"], 45);
        assert_eq!(value["resource_limits"]["max_rows"], 1000);
        let encoded = value.to_string();
        assert!(!encoded.contains("MANIFEST_SECRET"), "{encoded}");
        assert!(!encoded.contains("example.invalid"), "{encoded}");
    }
}
