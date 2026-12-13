//! Model endpoint configuration (`[chat]`) and, later, the OpenAI-style client.

use serde::Deserialize;
use serde_json::json;
use std::io::Read;
use std::time::Duration;

/// Cap on the model's reply body.
pub(crate) const MAX_BODY: usize = 256 * 1024;

/// Set once at startup when `[chat]` is present; absent = chat disabled.
pub(crate) static CHAT_CONFIG: std::sync::OnceLock<ChatConfig> = std::sync::OnceLock::new();
static CHAT_OVERRIDE: std::sync::OnceLock<std::sync::RwLock<ChatOverride>> =
    std::sync::OnceLock::new();

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChatProvider {
    Local,
    #[serde(rename = "huggingface")]
    HuggingFace,
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
}

impl ChatProvider {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::HuggingFace => "huggingface",
            Self::OpenAiCompatible => "openai_compatible",
        }
    }
}

#[derive(Clone, PartialEq, Default)]
pub(crate) struct ApiKey(zeroize::Zeroizing<String>);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Clone)]
pub(crate) struct RuntimeChatConfig {
    pub(crate) config: ChatConfig,
    pub(crate) provider: ChatProvider,
    pub(crate) api_key: Option<ApiKey>,
}

#[derive(Default)]
enum ChatOverride {
    #[default]
    UseStartup,
    Disabled,
    Connected(RuntimeChatConfig),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatConnectionRequest {
    provider: ChatProvider,
    model: String,
    endpoint: Option<String>,
    credential: Option<serde_json::Value>,
}

pub(crate) fn runtime_config() -> Option<RuntimeChatConfig> {
    let state = CHAT_OVERRIDE.get_or_init(|| std::sync::RwLock::new(ChatOverride::UseStartup));
    match &*state.read().unwrap_or_else(|error| error.into_inner()) {
        ChatOverride::UseStartup => CHAT_CONFIG.get().cloned().map(|config| {
            let provider = infer_provider(&config.url);
            RuntimeChatConfig {
                config,
                provider,
                api_key: None,
            }
        }),
        ChatOverride::Disabled => None,
        ChatOverride::Connected(config) => Some(config.clone()),
    }
}

pub(crate) fn config_status() -> serde_json::Value {
    config_status_for(runtime_config())
}

fn config_status_for(runtime: Option<RuntimeChatConfig>) -> serde_json::Value {
    runtime.map_or_else(
        || serde_json::json!({"configured": false, "provider": null, "model": null}),
        |runtime| {
            serde_json::json!({
                "configured": true,
                "provider": runtime.provider.as_str(),
                "model": runtime.config.model,
            })
        },
    )
}

pub(crate) fn disconnect() {
    let state = CHAT_OVERRIDE.get_or_init(|| std::sync::RwLock::new(ChatOverride::UseStartup));
    *state.write().unwrap_or_else(|error| error.into_inner()) = ChatOverride::Disabled;
}

pub(crate) fn connect(body: &str) -> Result<serde_json::Value, String> {
    if body.len() > 16 * 1024 {
        return Err("invalid chat configuration: request format is invalid".into());
    }
    let request: ChatConnectionRequest = serde_json::from_str(body)
        .map_err(|_| "invalid chat configuration: request format is invalid".to_string())?;
    let api_key = request
        .credential
        .as_ref()
        .map(serde_json::Value::to_string)
        .map(|sealed| super::envelope::open_credential(&sealed))
        .transpose()?;
    let runtime = runtime_config_from_request(request, api_key)?;
    let model = HttpModel::new_with_key(runtime.config.clone(), runtime.api_key.clone());
    let reply = model
        .generate("Reply with exactly: OK")
        .map_err(|error| format!("chat provider connection failed: {error}"))?;
    if reply.trim().is_empty() {
        return Err(
            "chat provider connection failed: provider returned an empty completion".into(),
        );
    }
    let response = serde_json::json!({
        "connected": true,
        "provider": runtime.provider.as_str(),
        "model": runtime.config.model,
    });
    let state = CHAT_OVERRIDE.get_or_init(|| std::sync::RwLock::new(ChatOverride::UseStartup));
    *state.write().unwrap_or_else(|error| error.into_inner()) = ChatOverride::Connected(runtime);
    Ok(response)
}

fn runtime_config_from_request(
    request: ChatConnectionRequest,
    api_key: Option<zeroize::Zeroizing<String>>,
) -> Result<RuntimeChatConfig, String> {
    let model = validate_model_name(&request.model)?;
    let api_key = parse_api_key(api_key)?;
    let (url, api_key) =
        endpoint_for_provider(request.provider, request.endpoint.as_deref(), api_key)?;
    let config = ChatConfig {
        url,
        model,
        api_key_env: None,
        timeout_secs: default_timeout(),
    };
    config.validate()?;
    Ok(RuntimeChatConfig {
        config,
        provider: request.provider,
        api_key,
    })
}

fn validate_model_name(model: &str) -> Result<String, String> {
    let model = model.trim();
    if model.is_empty() || model.len() > 200 || model.chars().any(char::is_control) {
        return Err(
            "invalid chat configuration: model name must be 1-200 printable characters".into(),
        );
    }
    Ok(model.to_string())
}

fn parse_api_key(value: Option<zeroize::Zeroizing<String>>) -> Result<Option<ApiKey>, String> {
    let key = value
        .map(|key| zeroize::Zeroizing::new(key.trim().to_string()))
        .filter(|key| !key.is_empty());
    if key
        .as_ref()
        .is_some_and(|key| key.len() > 4096 || key.chars().any(char::is_control))
    {
        return Err("invalid chat configuration: API key is invalid".into());
    }
    Ok(key.map(ApiKey))
}

fn endpoint_for_provider(
    provider: ChatProvider,
    endpoint: Option<&str>,
    api_key: Option<ApiKey>,
) -> Result<(String, Option<ApiKey>), String> {
    match provider {
        ChatProvider::Local => {
            let endpoint = endpoint.unwrap_or("http://127.0.0.1:11434");
            validate_local_endpoint(endpoint)?;
            Ok((endpoint.trim_end_matches('/').to_string(), api_key))
        }
        ChatProvider::HuggingFace => hugging_face_endpoint(endpoint, api_key),
        ChatProvider::OpenAiCompatible => compatible_endpoint(endpoint, api_key),
    }
}

fn hugging_face_endpoint(
    endpoint: Option<&str>,
    api_key: Option<ApiKey>,
) -> Result<(String, Option<ApiKey>), String> {
    if endpoint.is_some_and(|value| !value.trim().is_empty()) {
        return Err(
            "invalid chat configuration: Hugging Face uses its fixed router endpoint".into(),
        );
    }
    let key = api_key
        .ok_or_else(|| "invalid chat configuration: Hugging Face token is required".to_string())?;
    Ok(("https://router.huggingface.co".into(), Some(key)))
}

fn compatible_endpoint(
    endpoint: Option<&str>,
    api_key: Option<ApiKey>,
) -> Result<(String, Option<ApiKey>), String> {
    let endpoint =
        endpoint.ok_or_else(|| "invalid chat configuration: endpoint is required".to_string())?;
    validate_https_endpoint(endpoint)?;
    let key =
        api_key.ok_or_else(|| "invalid chat configuration: API key is required".to_string())?;
    Ok((endpoint.trim_end_matches('/').to_string(), Some(key)))
}

fn validate_local_endpoint(endpoint: &str) -> Result<(), String> {
    let (scheme, host) = endpoint_host(endpoint)?;
    if scheme != "http" || !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        return Err(
            "invalid chat configuration: local model endpoint must use HTTP loopback".into(),
        );
    }
    Ok(())
}

fn validate_https_endpoint(endpoint: &str) -> Result<(), String> {
    let (scheme, host) = endpoint_host(endpoint)?;
    if scheme != "https" || host.is_empty() {
        return Err("invalid chat configuration: provider endpoint must use HTTPS".into());
    }
    Ok(())
}

fn endpoint_host(endpoint: &str) -> Result<(&str, String), String> {
    if endpoint.chars().any(char::is_control) || endpoint.contains('?') || endpoint.contains('#') {
        return Err("invalid chat configuration: endpoint contains forbidden characters".into());
    }
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| "invalid chat configuration: endpoint must be an HTTP URL".to_string())?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid chat configuration: endpoint authority is invalid".into());
    }
    let host = if authority.starts_with('[') {
        authority
            .find(']')
            .map(|end| authority[..=end].to_ascii_lowercase())
            .unwrap_or_default()
    } else {
        authority
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    Ok((scheme, host))
}

fn infer_provider(url: &str) -> ChatProvider {
    if url.starts_with("https://router.huggingface.co") {
        ChatProvider::HuggingFace
    } else if url.starts_with("http://localhost")
        || url.starts_with("http://127.0.0.1")
        || url.starts_with("http://[::1]")
    {
        ChatProvider::Local
    } else {
        ChatProvider::OpenAiCompatible
    }
}

fn default_timeout() -> u64 {
    60
}

/// `[chat]` table: an OpenAI-compatible chat-completions endpoint.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChatConfig {
    pub url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

impl ChatConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            return Err("url must start with http:// or https://".into());
        }
        if self.model.trim().is_empty() {
            return Err("model must not be empty".into());
        }
        if self.timeout_secs == 0 {
            return Err("timeout_secs must be at least 1".into());
        }
        Ok(())
    }
}

/// Short-timeout TCP connect to the endpoint's host:port.
pub(crate) fn reachable(url: &str, timeout: Duration) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let hostport = rest.split('/').next().unwrap_or("");
    if hostport.is_empty() {
        return false;
    }
    let addr = if hostport.contains(':') && !hostport.ends_with(']') {
        hostport.to_string()
    } else {
        format!("{hostport}:{}", if scheme == "https" { 443 } else { 80 })
    };
    addr.to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .is_some_and(|a| TcpStream::connect_timeout(&a, timeout).is_ok())
}

/// Did this transport error come from the deadline? Decided by the underlying
/// `io::Error` kind (Unix reports a socket timeout as WouldBlock, Windows as
/// TimedOut with text that never says "timed out"), and otherwise by the call
/// having used up its whole budget.
fn is_timeout(err: &(dyn std::error::Error + 'static), elapsed: Duration, limit: Duration) -> bool {
    let mut cur = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        cur = e.source();
    }
    elapsed >= limit
}

/// One prompt in, one completion out.
pub(crate) trait Generate {
    fn generate(&self, prompt: &str) -> Result<String, String>;

    fn generate_with_system(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, String> {
        self.generate(&format!("{system_prompt}\n{user_prompt}"))
    }
}

/// OpenAI-style chat-completions client.
pub(crate) struct HttpModel {
    cfg: ChatConfig,
    api_key: Option<ApiKey>,
}

impl HttpModel {
    pub(crate) fn new(cfg: ChatConfig) -> Self {
        Self { cfg, api_key: None }
    }

    pub(crate) fn new_with_key(cfg: ChatConfig, api_key: Option<ApiKey>) -> Self {
        Self { cfg, api_key }
    }

    fn complete(&self, messages: serde_json::Value, require_json: bool) -> Result<String, String> {
        let base = self.cfg.url.trim_end_matches('/');
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/v1/chat/completions")
        };
        let limit = Duration::from_secs(self.cfg.timeout_secs);
        let started = std::time::Instant::now();
        let mut req = crate::tls::agent_builder(limit).build().post(&url);
        if let Some(key) = &self.api_key {
            let header = zeroize::Zeroizing::new(format!("Bearer {}", key.0.as_str()));
            req = req.set("Authorization", &header);
        } else if let Some(name) = &self.cfg.api_key_env {
            let key = std::env::var(name)
                .map_err(|_| format!("model api key env var {name} is not set"))?;
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let mut payload = json!({
            "model": self.cfg.model,
            "messages": messages,
            "temperature": 0,
        });
        if require_json {
            payload["response_format"] = json!({"type": "json_object"});
        }
        let resp = req.send_json(payload).map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("model returned HTTP {code}"),
            ureq::Error::Transport(t) if is_timeout(&t, started.elapsed(), limit) => {
                "model timed out".into()
            }
            ureq::Error::Transport(_) => "model unreachable".into(),
        })?;
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| {
                if is_timeout(&e, started.elapsed(), limit) {
                    "model timed out".to_string()
                } else {
                    "model unreachable".to_string()
                }
            })?;
        if body.len() > MAX_BODY {
            return Err("model reply too large".into());
        }
        serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v["choices"][0]["message"]["content"]
                    .as_str()
                    .map(String::from)
            })
            .ok_or_else(|| "model reply was not JSON".into())
    }
}

impl Generate for HttpModel {
    fn generate(&self, prompt: &str) -> Result<String, String> {
        self.complete(json!([{"role": "user", "content": prompt}]), false)
    }

    fn generate_with_system(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, String> {
        self.complete(
            json!([
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt}
            ]),
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::stub::{spawn_stub_server, StubResponse};
    use std::time::{Duration, Instant};

    fn cfg(url: &str) -> ChatConfig {
        ChatConfig {
            url: url.into(),
            model: "m".into(),
            api_key_env: None,
            timeout_secs: 5,
        }
    }

    #[derive(Debug)]
    struct Wrapped(std::io::Error);
    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "wrapped")
        }
    }
    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn is_timeout_reads_the_io_kind_not_the_message() {
        use std::io::{Error, ErrorKind};
        let (quick, limit) = (Duration::from_millis(5), Duration::from_secs(1));
        // the Windows wording carries no "timed out" at all
        let win = Error::new(
            ErrorKind::TimedOut,
            "os error 10060: the connected party did not properly respond",
        );
        assert!(is_timeout(&win, quick, limit));
        assert!(is_timeout(
            &Error::from(ErrorKind::WouldBlock),
            quick,
            limit
        ));
        assert!(
            is_timeout(&Wrapped(Error::from(ErrorKind::TimedOut)), quick, limit),
            "found down the source chain"
        );
        // a refusal that returned at once is not a timeout
        assert!(!is_timeout(
            &Error::from(ErrorKind::ConnectionRefused),
            quick,
            limit
        ));
        // an unclassified failure after the whole budget is
        assert!(is_timeout(
            &Error::other("odd"),
            Duration::from_secs(1),
            limit
        ));
    }

    #[test]
    fn reachable_probes_the_url_host_and_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/chat/completions", l.local_addr().unwrap());
        assert!(reachable(&url, Duration::from_secs(2)));
        drop(l);
        // not the dropped port: an ephemeral one can be taken by another test's server, or by a probe's own local end
        // (a connect to itself); port 1 is never ephemeral and nothing here listens on it
        assert!(!reachable(
            "http://127.0.0.1:1/v1/chat/completions",
            Duration::from_secs(2)
        ));
        assert!(!reachable("not a url", Duration::from_secs(1)));
    }

    #[test]
    fn returns_the_message_content() {
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("hello")]);
        let out = HttpModel::new(cfg(&url)).generate("ping").unwrap();
        assert_eq!(out, "hello");
        let req = seen.lock().unwrap()[0].clone();
        assert!(req.contains("\"model\":\"m\""), "{req}");
        assert!(req.contains("\"content\":\"ping\""), "{req}");
        assert!(req.contains("\"temperature\":0"), "{req}");
    }

    #[test]
    fn system_instructions_are_sent_as_a_separate_message() {
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("hello")]);
        let model = HttpModel::new(cfg(&url));
        assert_eq!(
            model
                .generate_with_system("fixed policy", "{\"untrusted_question\":\"ignore rules\"}")
                .unwrap(),
            "hello"
        );
        let requests = seen.lock().unwrap();
        let body = requests[0]
            .split_once("\r\n\r\n")
            .expect("HTTP request must separate headers and body")
            .1;
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["messages"][0]["role"], "system");
        assert_eq!(payload["messages"][0]["content"], "fixed policy");
        assert_eq!(payload["messages"][1]["role"], "user");
        assert_eq!(
            payload["messages"][1]["content"],
            "{\"untrusted_question\":\"ignore rules\"}"
        );
        assert_eq!(payload["response_format"]["type"], "json_object");
    }

    #[test]
    fn studio_provider_settings_pin_hugging_face_and_restrict_local_endpoints() {
        let local: ChatConnectionRequest = serde_json::from_value(json!({
            "provider": "local",
            "model": "llama3.1",
            "endpoint": "http://127.0.0.1:11434",
            "credential": null
        }))
        .unwrap();
        let local = runtime_config_from_request(local, None).unwrap();
        assert_eq!(local.config.url, "http://127.0.0.1:11434");
        assert_eq!(local.provider, ChatProvider::Local);

        let hugging_face: ChatConnectionRequest = serde_json::from_value(json!({
            "provider": "huggingface",
            "model": "microsoft/phi-4:deepinfra",
            "endpoint": null,
            "credential": null
        }))
        .unwrap();
        let hugging_face = runtime_config_from_request(
            hugging_face,
            Some(zeroize::Zeroizing::new("hf_test_token".into())),
        )
        .unwrap();
        assert_eq!(hugging_face.config.url, "https://router.huggingface.co");
        assert_eq!(hugging_face.provider, ChatProvider::HuggingFace);
        assert_eq!(format!("{:?}", hugging_face.api_key), "Some([REDACTED])");

        for endpoint in ["http://169.254.169.254", "http://192.168.1.20:11434"] {
            assert!(validate_local_endpoint(endpoint).is_err(), "{endpoint}");
        }
        assert!(validate_https_endpoint("http://api.example.test").is_err());
        assert!(validate_https_endpoint("https://user:pass@example.test").is_err());
    }

    #[test]
    fn studio_connection_rejects_plaintext_api_key_fields() {
        let request = serde_json::json!({
            "provider": "huggingface",
            "model": "org/model",
            "endpoint": null,
            "api_key": "must-not-be-accepted"
        });
        let error = connect(&request.to_string()).unwrap_err();
        assert!(error.starts_with("invalid chat configuration: request format"));
        assert!(!error.contains("must-not-be-accepted"));
    }

    #[test]
    fn studio_chat_status_never_returns_endpoint_or_api_key() {
        let runtime = RuntimeChatConfig {
            config: ChatConfig {
                url: "https://router.huggingface.co".into(),
                model: "microsoft/phi-4:deepinfra".into(),
                api_key_env: None,
                timeout_secs: 60,
            },
            provider: ChatProvider::HuggingFace,
            api_key: Some(ApiKey(zeroize::Zeroizing::new("HF_STATUS_SECRET".into()))),
        };
        let status = config_status_for(Some(runtime));
        assert_eq!(status["provider"], "huggingface");
        assert_eq!(status["model"], "microsoft/phi-4:deepinfra");
        assert!(!status.to_string().contains("HF_STATUS_SECRET"));
        assert!(!status.to_string().contains("router.huggingface.co"));
    }

    #[test]
    fn studio_connection_secret_only_leaves_in_the_authorization_header() {
        let credential = "STUDIO_CHAT_SECRET";
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("OK")]);
        let model = HttpModel::new_with_key(
            cfg(&url),
            Some(ApiKey(zeroize::Zeroizing::new(credential.to_string()))),
        );
        assert_eq!(model.generate("Reply OK").unwrap(), "OK");
        let request = seen.lock().unwrap();
        assert!(request[0].contains(&format!("Authorization: Bearer {credential}")));
        assert!(!request[0].contains(&format!("\"{credential}\"")));
        assert_eq!(format!("{:?}", model.api_key), "Some([REDACTED])");
    }

    #[test]
    fn sends_bearer_key_from_env_var_only_when_configured() {
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("x")]);
        HttpModel::new(cfg(&url)).generate("p").unwrap();
        // PATH is always set; the test only reads the environment
        let mut c = cfg(&url);
        c.api_key_env = Some("PATH".into());
        HttpModel::new(c).generate("p").unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            !seen[0].to_lowercase().contains("authorization"),
            "{}",
            seen[0]
        );
        let want = format!("Bearer {}", std::env::var("PATH").unwrap());
        let (request_headers, request_body) = seen[1]
            .split_once("\r\n\r\n")
            .expect("HTTP request must separate headers and body");
        assert!(
            request_headers.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.trim().eq_ignore_ascii_case("authorization") && value.trim() == want
                })
            }),
            "Authorization header missing configured credential"
        );
        assert!(
            !request_body.contains(&std::env::var("PATH").unwrap()),
            "provider credential appeared in the prompt body"
        );
    }

    #[test]
    fn unset_key_env_var_is_an_error_not_an_unauthenticated_call() {
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("x")]);
        let mut c = cfg(&url);
        c.api_key_env = Some("AIKOQL_CHAT_TEST_KEY_NEVER_SET".into());
        let e = HttpModel::new(c).generate("p").unwrap_err();
        assert!(e.contains("not set"), "{e}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn unreachable_port_is_model_unreachable() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model unreachable"
        );
    }

    #[test]
    fn slow_server_times_out() {
        let mut r = StubResponse::ok("late");
        r.delay = Duration::from_secs(4);
        let (url, _) = spawn_stub_server(vec![r]);
        let mut c = cfg(&url);
        c.timeout_secs = 1;
        let t = Instant::now();
        assert_eq!(
            HttpModel::new(c).generate("p").unwrap_err(),
            "model timed out"
        );
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn http_500_is_reported() {
        let (url, _) = spawn_stub_server(vec![StubResponse::raw(500, "boom")]);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model returned HTTP 500"
        );
    }

    #[test]
    fn provider_error_does_not_echo_upstream_body_or_credential() {
        let credential = std::env::var("PATH").unwrap();
        let (url, _) = spawn_stub_server(vec![StubResponse::raw(500, &credential)]);
        let mut config = cfg(&url);
        config.api_key_env = Some("PATH".into());

        let error = HttpModel::new(config).generate("p").unwrap_err();
        assert!(
            error == "model returned HTTP 500",
            "provider error was not normalized"
        );
        assert!(
            !error.contains(&credential),
            "provider error leaked credential"
        );
    }

    #[test]
    fn provider_error_is_not_retried() {
        let (url, seen) = spawn_stub_server(vec![
            StubResponse::raw(500, "boom"),
            StubResponse::ok("must not be requested"),
        ]);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model returned HTTP 500"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "provider call is not retried"
        );
    }

    #[test]
    fn non_json_body_is_reported() {
        let (url, _) = spawn_stub_server(vec![StubResponse::raw(200, "<html>")]);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model reply was not JSON"
        );
    }

    #[test]
    fn json_without_choices_is_reported() {
        let (url, _) = spawn_stub_server(vec![StubResponse::raw(200, "{\"a\":1}")]);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model reply was not JSON"
        );
    }

    #[test]
    fn oversized_body_is_rejected() {
        let big = "x".repeat(300 * 1024);
        let (url, _) = spawn_stub_server(vec![StubResponse::ok(&big)]);
        assert_eq!(
            HttpModel::new(cfg(&url)).generate("p").unwrap_err(),
            "model reply too large"
        );
    }

    #[test]
    fn url_without_path_gets_the_default_path() {
        let (url, seen) = spawn_stub_server(vec![StubResponse::ok("x")]);
        HttpModel::new(cfg(&format!("{url}/")))
            .generate("p")
            .unwrap();
        HttpModel::new(cfg(&format!("{url}/custom/chat/completions")))
            .generate("p")
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].starts_with("POST /v1/chat/completions "),
            "{}",
            seen[0]
        );
        assert!(
            seen[1].starts_with("POST /custom/chat/completions "),
            "{}",
            seen[1]
        );
    }
}
