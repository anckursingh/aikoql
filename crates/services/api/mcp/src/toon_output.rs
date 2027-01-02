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

pub(crate) fn render(value: &J) -> J {
    render_with_limit(value, MAX_CODEC_INPUT)
}

pub(crate) fn render_with_limit(value: &J, max_bytes: usize) -> J {
    let json_text = value.to_string();
    let encoded = round_trip(value, json_text.len(), max_bytes);
    let fence = Fence::new();
    let (text, metadata) = match &encoded {
        Ok(toon) => (
            toon.as_str(),
            json!({"output_format": "toon", "fence": fence.json()}),
        ),
        Err(reason) => (
            json_text.as_str(),
            json!({"output_format": "json", "fallback_reason": reason, "fence": fence.json()}),
        ),
    };
    json!({
        "content": [{"type": "text", "text": fence.wrap(text)}],
        "isError": false,
        "structuredContent": metadata,
    })
}

fn round_trip(value: &J, json_len: usize, max_bytes: usize) -> Result<String, &'static str> {
    if json_len > max_bytes {
        return Err("size_limit");
    }
    check_value(value, 0)?;
    let encoded = toon_format::encode_default(value).map_err(|_| "fidelity")?;
    if encoded.len() > max_bytes {
        return Err("size_limit");
    }
    let decoded: J = toon_format::decode_strict(&encoded).map_err(|_| "fidelity")?;
    if &decoded != value {
        return Err("fidelity");
    }
    Ok(encoded)
}

// Preserve the depth bound of the previous JSON parser before recursing in the codec.
// Some TOON consumers use IEEE-754 for their integers, including integral floats.
fn check_value(value: &J, depth: usize) -> Result<(), &'static str> {
    const MAX_SAFE: u64 = (1 << 53) - 1;
    if depth >= 128 && (value.is_array() || value.is_object()) {
        return Err("fidelity");
    }
    match value {
        J::Number(n)
            if n.as_i64().is_some_and(|x| x.unsigned_abs() > MAX_SAFE)
                || n.as_u64().is_some_and(|x| x > MAX_SAFE)
                || (n.is_f64()
                    && n.as_f64().is_some_and(|x| {
                        (x.fract() == 0.0 && x.abs() > MAX_SAFE as f64)
                            || (x == 0.0 && x.is_sign_negative())
                    })) =>
        {
            Err("fidelity")
        }
        J::Array(values) => values.iter().try_for_each(|v| check_value(v, depth + 1)),
        J::Object(fields) => fields.values().try_for_each(|v| check_value(v, depth + 1)),
        _ => Ok(()),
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
        let text = round_trip(&value, value.to_string().len(), MAX_CODEC_INPUT).unwrap();
        assert!(text.contains("edges[2]{"));
        assert_eq!(toon_format::decode_strict::<J>(&text).unwrap(), value);
    }

    #[test]
    fn integer_interoperability_tracks_numeric_kind_and_range() {
        for literal in [
            "9007199254740992",
            "-9007199254740992",
            "9007199254740992.0",
            "-9007199254740992.0",
            "1e20",
            "-1e20",
            "18446744073709551615",
            "-0.0",
        ] {
            let value: J =
                serde_json::from_str(&format!(r#"{{"rows":[[{{"amount":{literal}}}]]}}"#)).unwrap();
            assert_eq!(check_value(&value, 0), Err("fidelity"), "{literal}");
        }
        for literal in [
            "9007199254740991",
            "-9007199254740991",
            "9007199254740991.0",
            "-9007199254740991.0",
            "0",
            "0.0",
            "1.25",
            r#""0009007199254740992""#,
        ] {
            let value: J = serde_json::from_str(literal).unwrap();
            assert_eq!(check_value(&value, 0), Ok(()), "{literal}");
        }
    }

    #[test]
    fn wide_integer_keeps_its_literal_in_json() {
        let text = r#"{"rows":[{"id":9007199254740993}]}"#;
        let value: J = serde_json::from_str(text).unwrap();
        assert_eq!(
            round_trip(&value, text.len(), MAX_CODEC_INPUT),
            Err("fidelity")
        );
        let result = render(&value);
        assert_eq!(result["structuredContent"]["output_format"], "json");
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(text));
    }

    #[test]
    fn nested_values_keep_the_preexisting_codec_depth_limit() {
        let too_deep = (0..129).fold(J::Null, |v, _| json!([v]));
        assert_eq!(
            round_trip(&too_deep, too_deep.to_string().len(), MAX_CODEC_INPUT),
            Err("fidelity")
        );
    }

    #[test]
    fn oversized_eligible_output_falls_back_to_the_exact_json() {
        let value = json!({"rows": ["x".repeat(MAX_CODEC_INPUT)]});
        let rendered = render(&value);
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
