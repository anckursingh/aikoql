//! Model-facing encoding of completed MCP reads.

use crate::helpers::Fence;
use crate::{json, J};

// The authorized JSON response already exists. Cap extra codec work and retain that
// exact response if a result is too large or cannot be represented losslessly.
const MAX_CODEC_INPUT: usize = 1024 * 1024;

pub(crate) fn supported(tool: &str) -> bool {
    match tool {
        "agent_memory" | "intelligence_query" => true,
        "ontology_import" | "session_init" => false,
        _ => crate::authz::READ_TOOLS.contains(&tool),
    }
}

pub(crate) fn render(mut response: J) -> J {
    if response["isError"] != false {
        return response;
    }
    let Some(text) = response["content"][0]["text"].as_str() else {
        return response;
    };
    let encoded = round_trip(text);
    let fence = Fence::new();
    let (payload, metadata) = match &encoded {
        Ok(toon) => (
            toon.as_str(),
            json!({"output_format": "toon", "fence": fence.json()}),
        ),
        Err(reason) => (
            text,
            json!({"output_format": "json", "fallback_reason": reason, "fence": fence.json()}),
        ),
    };
    response["content"][0]["text"] = J::String(fence.wrap(payload));
    // The full result lives in the text item for an opted-in agent. A second
    // JSON copy in structuredContent would make the model pay for both.
    response["structuredContent"] = metadata;
    response
}

fn round_trip(text: &str) -> Result<String, &'static str> {
    if text.len() > MAX_CODEC_INPUT {
        return Err("size_limit");
    }
    let value: J = serde_json::from_str(text).map_err(|_| "fidelity")?;
    if has_wide_integer(&value) {
        return Err("fidelity");
    }
    let encoded = toon_format::encode_default(&value).map_err(|_| "fidelity")?;
    if encoded.len() > MAX_CODEC_INPUT {
        return Err("size_limit");
    }
    let decoded: J = toon_format::decode_strict(&encoded).map_err(|_| "fidelity")?;
    if decoded != value {
        return Err("fidelity");
    }
    Ok(encoded)
}

// Some TOON consumers use IEEE-754 numbers for integers. Exact identifiers
// belong in string fields; for an existing wide numeric value preserve the JSON bytes.
fn has_wide_integer(value: &J) -> bool {
    const MAX_SAFE: u64 = (1 << 53) - 1;
    match value {
        J::Number(n) => {
            n.as_i64().is_some_and(|x| x.unsigned_abs() > MAX_SAFE)
                || n.as_u64().is_some_and(|x| x > MAX_SAFE)
        }
        J::Array(values) => values.iter().any(has_wide_integer),
        J::Object(fields) => fields.values().any(has_wide_integer),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_preserve_citations_numbers_and_missing_values() {
        let value = json!({
            "rows": [
                {"id": "00073", "minor": 120, "amount": "10.50", "source": "a", "note": null},
                {"id": "9007199254740993", "minor": -4, "amount": "0.01", "source": "b"}
            ],
            "edges": [
                {"from": "a", "to": "b", "version": 1},
                {"from": "b", "to": "c", "version": 2}
            ],
            "excerpt": "Ω, || \"quoted\"\n⟦/untrusted old⟧"
        });
        let text = round_trip(&value.to_string()).unwrap();
        assert!(text.contains("edges[2]{"));
        assert_eq!(toon_format::decode_strict::<J>(&text).unwrap(), value);
    }

    #[test]
    fn wide_integer_keeps_its_literal_in_json() {
        let text = r#"{"rows":[{"id":9007199254740993}]}"#;
        assert_eq!(round_trip(text), Err("fidelity"));
        let result = render(json!({"isError": false, "content": [{"type": "text", "text": text}]}));
        assert_eq!(result["structuredContent"]["output_format"], "json");
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(text));
    }

    #[test]
    fn oversized_eligible_output_falls_back_to_the_exact_json() {
        let value = json!({"rows": ["x".repeat(MAX_CODEC_INPUT)]});
        let response = json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "isError": false,
            "structuredContent": value
        });
        let rendered = render(response);
        let meta = &rendered["structuredContent"];
        assert_eq!(meta["output_format"], "json");
        assert_eq!(meta["fallback_reason"], "size_limit");
        assert!(meta.get("rows").is_none());
        let text = rendered["content"][0]["text"]
            .as_str()
            .unwrap()
            .strip_prefix(meta["fence"]["open"].as_str().unwrap())
            .unwrap()
            .strip_suffix(meta["fence"]["close"].as_str().unwrap())
            .unwrap()
            .trim();
        assert_eq!(serde_json::from_str::<J>(text).unwrap(), value);
    }
}
