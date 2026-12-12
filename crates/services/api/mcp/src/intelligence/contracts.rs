use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const SCHEMA_VERSION: &str = "2.0.0";
pub(crate) const MAX_QUESTION_CHARS: usize = 8_000;
pub(crate) const MAX_ROWS: u32 = 1_000;

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueryMode {
    Preview,
    Execute,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResponseFormat {
    NaturalLanguage,
    Structured,
    Both,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntelligenceRequest {
    pub(crate) schema_version: String,
    pub(crate) question: String,
    pub(crate) mode: QueryMode,
    #[serde(default)]
    pub(crate) conversation_ref: Option<String>,
    #[serde(default)]
    pub(crate) clarification_token: Option<String>,
    #[serde(default)]
    pub(crate) clarification_answers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) locale: Option<String>,
    #[serde(default)]
    pub(crate) time_zone: Option<String>,
    #[serde(default)]
    pub(crate) max_rows: Option<u32>,
    #[serde(default = "default_true")]
    pub(crate) include_query: bool,
    #[serde(default = "default_true")]
    pub(crate) include_explain: bool,
    #[serde(default)]
    pub(crate) response_format: Option<ResponseFormat>,
    #[serde(default)]
    pub(crate) client_request_id: Option<String>,
}

impl IntelligenceRequest {
    fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(format!("schema_version must be {SCHEMA_VERSION:?}"));
        }
        let question_len = self.question.chars().count();
        if question_len == 0 || question_len > MAX_QUESTION_CHARS || self.question.trim().is_empty()
        {
            return Err(format!(
                "question must contain 1 to {MAX_QUESTION_CHARS} non-whitespace characters"
            ));
        }
        if self.max_rows.is_some_and(|n| n == 0 || n > MAX_ROWS) {
            return Err(format!("max_rows must be between 1 and {MAX_ROWS}"));
        }
        validate_optional_len("conversation_ref", self.conversation_ref.as_deref(), 256)?;
        validate_optional_len(
            "clarification_token",
            self.clarification_token.as_deref(),
            512,
        )?;
        validate_optional_len("locale", self.locale.as_deref(), 35)?;
        validate_optional_len("time_zone", self.time_zone.as_deref(), 64)?;
        validate_optional_len("client_request_id", self.client_request_id.as_deref(), 128)?;
        if let Some(answers) = &self.clarification_answers {
            let token = self
                .clarification_token
                .as_deref()
                .filter(|token| !token.trim().is_empty())
                .ok_or("clarification_answers require clarification_token")?;
            if token.len() > 512 || answers.is_empty() || answers.len() > 16 {
                return Err("clarification token or answers exceed bounds".into());
            }
            if answers
                .iter()
                .any(|(key, value)| key.trim().is_empty() || key.len() > 128 || value.len() > 1_000)
            {
                return Err("clarification answer is outside the permitted bounds".into());
            }
        } else if self.clarification_token.is_some() {
            return Err("clarification_token requires clarification_answers".into());
        }
        Ok(())
    }
}

fn validate_optional_len(name: &str, value: Option<&str>, max: usize) -> Result<(), String> {
    if value.is_some_and(|v| v.trim().is_empty() || v.chars().count() > max) {
        return Err(format!(
            "{name} must be non-empty and at most {max} characters"
        ));
    }
    Ok(())
}

pub(crate) fn parse_request(source: &str) -> Result<IntelligenceRequest, String> {
    if source.contains('\u{FFFD}') {
        return Err("invalid UTF-8 replacement character in intelligence request".into());
    }
    let request: IntelligenceRequest = serde_json::from_str(source)
        .map_err(|error| format!("invalid intelligence request: {error}"))?;
    request.validate()?;
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::{parse_request, IntelligenceRequest, QueryMode, SCHEMA_VERSION};

    fn decode(value: serde_json::Value) -> Result<IntelligenceRequest, String> {
        parse_request(&serde_json::to_string(&value).expect("JSON value serializes"))
    }

    #[test]
    fn ac010_v2_request_fixture_is_accepted() {
        let request: IntelligenceRequest = serde_json::from_str(include_str!(
            "../../../../../../docs/intelligence-query/examples/request-v2.json"
        ))
        .expect("updated v2 fixture must match the strict request contract");
        assert_eq!(request.schema_version, SCHEMA_VERSION);
        assert_eq!(request.question, "Which customers are based in Amsterdam?");
        assert_eq!(request.mode, QueryMode::Preview);
    }

    #[test]
    fn ac012_identity_and_secret_fields_are_rejected() {
        for field in [
            "principal",
            "subject",
            "tenant",
            "roles",
            "purpose",
            "policy",
            "approval",
            "source_credentials",
            "auth_context",
            "system_prompt",
            "model_override",
        ] {
            let mut request = serde_json::json!({
                "schema_version": "2.0.0",
                "question": "Who is Alice?",
                "mode": "preview"
            });
            request[field] = serde_json::json!("forged");
            assert!(decode(request).is_err(), "must reject field {field}");
        }
    }

    #[test]
    fn ac011_and_ac016_invalid_values_and_unknown_fields_fail_closed() {
        let cases = [
            serde_json::json!({"schema_version":"2.0.0","question":"  ","mode":"preview"}),
            serde_json::json!({"schema_version":"2.0.0","question":"x","mode":"mutate"}),
            serde_json::json!({"schema_version":"1.0.0","question":"x","mode":"preview"}),
            serde_json::json!({"schema_version":"2.0.0","question":"x","mode":"preview","max_rows":0}),
            serde_json::json!({"schema_version":"2.0.0","question":"x","mode":"preview","max_rows":1001}),
            serde_json::json!({"schema_version":"2.0.0","question":"x","mode":"preview","unrecognized":true}),
            serde_json::json!({"schema_version":"2.0.0","question":"bad replacement \u{FFFD}","mode":"preview"}),
        ];
        for case in cases {
            assert!(decode(case).is_err(), "must reject invalid request");
        }
    }

    #[test]
    fn ac016_clarification_answers_require_a_bound_token() {
        let request = serde_json::json!({
            "schema_version":"2.0.0",
            "question":"Which customer?",
            "mode":"preview",
            "clarification_answers":{"customer":"Acme"}
        });
        assert!(decode(request).is_err());
    }
}
