use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

use crate::{json, J};

pub(crate) fn endpoint_url(endpoint: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(endpoint).map_err(|_| "invalid MCP endpoint")?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("use a plain HTTPS endpoint URL, or HTTP on loopback".into());
    }
    Ok(url)
}

pub(crate) fn check(endpoint: &str, bearer: Option<&str>) -> Result<J, String> {
    inspect(endpoint, bearer, false, None)
}

pub(crate) struct EvidenceProbe<'a> {
    pub query: &'a str,
    pub workstream: &'a str,
    pub koid: &'a str,
}

pub(crate) fn memory_check(
    endpoint: &str,
    bearer: Option<&str>,
    evidence: Option<EvidenceProbe<'_>>,
) -> Result<J, String> {
    inspect(endpoint, bearer, true, evidence)
}

fn inspect(
    endpoint: &str,
    bearer: Option<&str>,
    health: bool,
    evidence: Option<EvidenceProbe<'_>>,
) -> Result<J, String> {
    let url = endpoint_url(endpoint)?;
    if bearer.is_some_and(|token| !token.bytes().all(|c| c.is_ascii_graphic())) {
        return Err("MCP bearer token contains invalid characters".into());
    }
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(8))
        .build();
    let post = |body: J, session: Option<&str>, protocol: Option<&str>| {
        let mut request = agent
            .post(url.as_str())
            .set("Accept", "application/json, text/event-stream");
        if let Some(token) = bearer {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        if let Some(value) = session {
            request = request.set("Mcp-Session-Id", value);
        }
        if let Some(value) = protocol {
            request = request.set("MCP-Protocol-Version", value);
        }
        let response = request.send_json(body).map_err(|error| match error {
            ureq::Error::Status(401, _) => {
                "HTTP 401: MCP authentication required or rejected".to_string()
            }
            ureq::Error::Status(403, _) => "HTTP 403: MCP access denied".into(),
            ureq::Error::Status(code, _) => format!("MCP endpoint returned HTTP {code}"),
            ureq::Error::Transport(_) => "MCP endpoint could not be reached over HTTP".into(),
        })?;
        if !(200..300).contains(&response.status()) {
            return Err(format!("MCP endpoint returned HTTP {}", response.status()));
        }
        Ok(response)
    };

    let response = post(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":crate::PROTOCOL_VERSION,"capabilities":{},
            "clientInfo":{"name":"aikoql-mcp-check","version":env!("CARGO_PKG_VERSION")}
        }}),
        None,
        None,
    )?;
    let session = response.header("Mcp-Session-Id").map(str::to_owned);
    let initialization = rpc_result(response, 1)?;
    let protocol = initialization["protocolVersion"]
        .as_str()
        .filter(|value| crate::SUPPORTED_PROTOCOL_VERSIONS.contains(value))
        .ok_or("unsupported MCP protocol version")?;
    post(
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        session.as_deref(),
        Some(protocol),
    )?;
    let tools = rpc_result(
        post(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            session.as_deref(),
            Some(protocol),
        )?,
        2,
    )?;
    let first_page = tools["tools"].as_array().ok_or("invalid MCP tool list")?;
    let advertised = |name| first_page.iter().any(|tool| tool["name"] == name);
    let mut report = json!({
        "connected":true,
        "protocol_version":protocol,
        "advertised_on_first_page":{
            "recall":advertised("recall"),
            "agent_memory":advertised("agent_memory"),
            "memory_store":advertised("memory_store"),
            "handoff_task":advertised("handoff_task")
        },
        "more_tools": tools["nextCursor"].is_string()
    });
    if health {
        report["workstream_support"] = json!(["recall", "memory_store"].iter().all(|name| {
            first_page.iter().any(|tool| {
                tool["name"] == *name && tool["inputSchema"]["properties"]["workstream"].is_object()
            })
        }));
        if evidence.is_some() && report["workstream_support"] != true {
            return Err("server does not advertise workstream-scoped memory; update the project engine before checking evidence".into());
        }
    }
    let tool = |id, name, args| {
        let response = post(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}),
            session.as_deref(),
            Some(protocol),
        )?;
        let result = rpc_result(response, id)?;
        if result["isError"] == true {
            return Err(format!("MCP server denied or could not complete {name}"));
        }
        result["content"][0]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str::<J>(text).ok())
            .ok_or_else(|| format!("invalid {name} result"))
    };
    if health && advertised("health") {
        if let Ok(status) = tool(3, "health", json!({})) {
            report["health"] = json!({
                "ready": status["ready"].as_bool(),
                "semantic_state": status["semantic"]["state"].as_str()
                    .filter(|value| matches!(*value, "ready" | "initializing" | "unavailable" | "disabled")),
                "embedding_provider": status["semantic"]["embedding_provider"].as_str()
                    .filter(|value| matches!(*value, "candle" | "http")),
                "embedding_model": status["semantic"]["embedding_model"].as_str()
                    .and_then(crate::helpers::diagnostic_model_label),
            });
        }
    }
    if let Some(probe) = evidence {
        if !advertised("recall") {
            return Err("recall is missing from the first tools page".into());
        }
        let started = Instant::now();
        let response = tool(
            4,
            "recall",
            json!({
                "query": probe.query, "workstream": probe.workstream, "format": "references",
                "fusion": "text", "max_tokens": 512, "k": 10
            }),
        )?;
        let items = response["items"]
            .as_array()
            .ok_or("recall response returned no evidence items")?;
        if !items.iter().any(|item| item["koid"] == probe.koid) {
            return Err(
                "the expected evidence was not returned in the configured workstream".into(),
            );
        }
        report["evidence"] = json!({
            "found": true,
            "retrieval_latency_ms": started.elapsed().as_secs_f64() * 1_000.0,
            "estimated_response_tokens": response["tokens_used"].as_u64(),
        });
    }
    Ok(report)
}

fn rpc_result(response: ureq::Response, id: u64) -> Result<J, String> {
    let sse = response
        .header("Content-Type")
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    read_result(response.into_reader(), sse, id)
}

fn read_result(reader: impl Read, sse: bool, id: u64) -> Result<J, String> {
    const MAX_BODY: usize = 256 * 1024;
    let mut reader = reader.take(MAX_BODY as u64 + 1);
    let matching_result = |body: &str| {
        let message: J = serde_json::from_str(body).ok()?;
        if message["id"].as_u64() == Some(id) && message["jsonrpc"] == "2.0" {
            return Some(
                message
                    .get("result")
                    .cloned()
                    .ok_or("MCP server rejected the diagnostic request"),
            );
        }
        None
    };
    if sse {
        let mut reader = BufReader::new(&mut reader);
        let mut event = String::new();
        let mut line = String::new();
        let mut consumed = 0;
        loop {
            line.clear();
            let bytes = reader
                .read_line(&mut line)
                .map_err(|_| "could not read MCP response")?;
            consumed += bytes;
            if consumed > MAX_BODY {
                return Err("MCP response exceeded the diagnostic size limit".into());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if let Some(result) = matching_result(&event) {
                    return result.map_err(str::to_owned);
                }
                event.clear();
                if bytes == 0 {
                    break;
                }
            } else if let Some(payload) = line.strip_prefix("data:") {
                event.push_str(payload.strip_prefix(' ').unwrap_or(payload));
                event.push('\n');
            }
        }
    } else {
        let mut body = String::new();
        reader
            .read_to_string(&mut body)
            .map_err(|_| "could not read MCP response")?;
        if body.len() > MAX_BODY {
            return Err("MCP response exceeded the diagnostic size limit".into());
        }
        if let Some(result) = matching_result(&body) {
            return result.map_err(str::to_owned);
        }
    }
    Err("no matching MCP response".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn matching_stream_event_completes_without_eof() {
        let event = concat!(
            ": keepalive\r\n\r\ndata: ",
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#,
            "\r\n\r\n",
        )
        .as_bytes();
        let live_tail = io::repeat(b' ').take((256 * 1024) as u64);
        assert_eq!(
            read_result(event.chain(live_tail), true, 2).unwrap(),
            json!({"tools":[]})
        );
    }

    #[test]
    fn redirect_at_initialization_is_rejected() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            let mut content_length = 0;
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                line.clear();
            }
            std::io::copy(&mut reader.take(content_length), &mut std::io::sink()).unwrap();
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let result = check(&format!("http://{addr}/mcp"), None);
        server.join().unwrap();
        assert_eq!(result.unwrap_err(), "MCP endpoint returned HTTP 302");
    }
}
