use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::{json, J};

mod client;
mod smoke;

const CLOUD_MCP: &str = "https://mcp.aikoql.com/mcp";
const GUIDANCE: &str = "aikoql init [--repository PATH] [--endpoint URL] [--workstream NAME]
aikoql connect codex|claude-code|antigravity [--endpoint URL] [--name NAME] [--config FILE]
aikoql memory init [--repository PATH] [--endpoint URL] [--workstream NAME]
aikoql memory doctor [--repository PATH] [--endpoint URL] [--client CLIENT] [--name NAME] [--config FILE] [--query TEXT --expect-koid KOID]
aikoql memory doctor --local
aikoql memory evaluate

Client OAuth uses the client's login flow. Doctor accepts AIKOQL_MCP_BEARER_TOKEN only with an explicit --endpoint.
--config sets the Antigravity MCP config path. Evaluate uses an offline, disposable local database.";

type Options<'a> = BTreeMap<&'a str, &'a str>;

pub(super) fn print_usage() {
    println!("{GUIDANCE}");
}

pub(super) fn run(command: &str, args: &[String]) -> Result<J, String> {
    match (command, args) {
        ("init", tail) => initialize(&options(
            tail,
            &["--repository", "--endpoint", "--workstream"],
        )?),
        ("connect", [client, tail @ ..]) => {
            let options = options(tail, &["--endpoint", "--name", "--config"])?;
            client::connect(client, &options)
        }
        ("memory", [operation, tail @ ..]) => match (operation.as_str(), tail) {
            ("init", tail) => initialize(&options(
                tail,
                &["--repository", "--endpoint", "--workstream"],
            )?),
            ("doctor", [flag]) if flag == "--local" => smoke::run(),
            ("doctor", tail) => doctor(&options(
                tail,
                &[
                    "--repository",
                    "--endpoint",
                    "--client",
                    "--name",
                    "--config",
                    "--query",
                    "--expect-koid",
                ],
            )?),
            ("evaluate", []) => smoke::run(),
            _ => Err("see aikoql memory --help".into()),
        },
        _ => Err(format!("see aikoql {command} --help")),
    }
}

fn options<'a>(args: &'a [String], allowed: &[&str]) -> Result<Options<'a>, String> {
    let mut result = BTreeMap::new();
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("missing option value; use --help".into());
    }
    for [key, value] in pairs {
        let key = key.as_str();
        let value = value.as_str();
        if !allowed.contains(&key) || value.is_empty() || value.starts_with("--") {
            return Err("unsupported option or missing value; use --help".into());
        }
        if result.insert(key, value).is_some() {
            return Err(format!("option {key} was supplied more than once"));
        }
    }
    Ok(result)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    endpoint: String,
    workstream: String,
}

fn workstream(value: &str) -> Result<&str, String> {
    if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err("workstream must have 1–128 bytes and contain no control characters".into());
    }
    Ok(value)
}

fn repository(options: &Options<'_>) -> Result<PathBuf, String> {
    let root = Path::new(options.get("--repository").copied().unwrap_or("."))
        .canonicalize()
        .map_err(|error| format!("cannot open repository: {error}"))?;
    if !root.is_dir() {
        return Err("repository must be a directory".into());
    }
    Ok(root)
}

fn binding_path(root: &Path) -> PathBuf {
    root.join(".aikoql").join("memory.json")
}

fn load_binding(path: &Path) -> Result<Option<Binding>, String> {
    let Some(bytes) = read_config(path)? else {
        return Ok(None);
    };
    let binding: Binding =
        serde_json::from_slice(&bytes).map_err(|_| "invalid .aikoql/memory.json")?;
    crate::mcp_diagnostic::endpoint_url(&binding.endpoint)?;
    workstream(&binding.workstream)?;
    Ok(Some(binding))
}

fn initialize(options: &Options<'_>) -> Result<J, String> {
    let root = repository(options)?;
    let path = binding_path(&root);
    let parent = path.parent().expect("binding parent");
    match fs::symlink_metadata(parent) {
        Ok(meta) if !meta.is_dir() => return Err(".aikoql must be a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect .aikoql: {error}")),
    }
    let requested_endpoint = options
        .get("--endpoint")
        .map(|url| crate::mcp_diagnostic::endpoint_url(url))
        .transpose()?;
    let requested_scope = options
        .get("--workstream")
        .map(|name| workstream(name))
        .transpose()?;
    let (binding, created) = if let Some(binding) = load_binding(&path)? {
        if requested_endpoint
            .as_ref()
            .is_some_and(|url| url.as_str() != binding.endpoint)
            || requested_scope.is_some_and(|scope| scope != binding.workstream)
        {
            return Err("repository already has a different binding in .aikoql/memory.json".into());
        }
        (binding, false)
    } else {
        let scope = match requested_scope {
            Some(scope) => scope.to_owned(),
            None => {
                let name = root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("repository");
                let mut nonce = [0u8; 6];
                getrandom::getrandom(&mut nonce)
                    .map_err(|_| "cannot create workspace identifier")?;
                let prefix: String = name
                    .chars()
                    .take(48)
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect();
                format!(
                    "{prefix}-{}",
                    nonce.map(|byte| format!("{byte:02x}")).join("")
                )
            }
        };
        let binding = Binding {
            endpoint: requested_endpoint
                .as_ref()
                .map_or(CLOUD_MCP, url::Url::as_str)
                .to_owned(),
            workstream: scope,
        };
        write_config(
            &path,
            &serde_json::to_value(&binding).map_err(|_| "cannot encode workspace")?,
            None,
        )?;
        (binding, true)
    };
    Ok(json!({
        "created": created,
        "binding": path,
        "endpoint": binding.endpoint,
        "workstream": binding.workstream,
        "next": format!("Run aikoql connect CLIENT --endpoint {} for your coding client.", binding.endpoint)
    }))
}

fn doctor(options: &Options<'_>) -> Result<J, String> {
    let root = repository(options)?;
    let binding = load_binding(&binding_path(&root))?;
    let explicit = options.get("--endpoint").copied();
    let endpoint = explicit
        .or_else(|| binding.as_ref().map(|b| b.endpoint.as_str()))
        .unwrap_or(CLOUD_MCP);
    let token = std::env::var("AIKOQL_MCP_BEARER_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    if token.is_some() && explicit.is_none() {
        return Err(
            "specify the trusted --endpoint explicitly when using AIKOQL_MCP_BEARER_TOKEN".into(),
        );
    }
    let url = crate::mcp_diagnostic::endpoint_url(endpoint)?;
    let client = options
        .get("--client")
        .map(|name| client::configuration(name, url.as_str(), options, &root))
        .transpose()?;
    if options.get("--client").is_none()
        && (options.contains_key("--name") || options.contains_key("--config"))
    {
        return Err("--name and --config require --client".into());
    }
    let scope = binding.as_ref().and_then(|binding| {
        (binding.endpoint == url.as_str()).then_some(binding.workstream.as_str())
    });
    if options.contains_key("--query") && explicit.is_none() {
        return Err(
            "specify the trusted --endpoint explicitly before sending an evidence query".into(),
        );
    }
    let koid = options
        .get("--expect-koid")
        .map(|value| {
            crate::KOID::from_hex(value)
                .map(|id| id.to_hex())
                .map_err(|_| "invalid --expect-koid")
        })
        .transpose()?;
    let evidence = match (options.get("--query").copied(), koid.as_deref()) {
        (Some(query), Some(koid)) if query.len() <= 4096 => {
            let workstream = scope.ok_or(
                "initialize a repository binding for this endpoint before checking recall",
            )?;
            Some(crate::mcp_diagnostic::EvidenceProbe {
                query,
                workstream,
                koid,
            })
        }
        (None, None) => None,
        _ => return Err("provide --query (up to 4096 bytes) and --expect-koid together".into()),
    };
    if let Some(client) = &client {
        if client["state"] != "configured" {
            return Err(format!(
                "client entry is {}; choose the expected --name or run aikoql connect",
                client["state"]
            ));
        }
    }
    let started = Instant::now();
    let discovery = crate::mcp_diagnostic::memory_check(url.as_str(), token.as_deref(), evidence)
        .map_err(|error| {
            if error.starts_with("HTTP 401") {
                return format!("{error}. Authorize the client through OAuth. For a direct check, supply a project token through AIKOQL_MCP_BEARER_TOKEN together with --endpoint.");
            }
            error
        })?;
    let tools = &discovery["advertised_on_first_page"];
    if ["recall", "agent_memory", "memory_store"]
        .iter()
        .any(|tool| tools[tool] != true)
    {
        return Err("required memory tools are missing from the first tools page; check the server profile and grant".into());
    }
    Ok(json!({
        "endpoint": url.as_str(),
        "workspace_workstream": scope,
        "client_configuration": client,
        "client_tool_execution": "requires an in-client check",
        "discovery": discovery,
        "diagnostic_latency_ms": started.elapsed().as_secs_f64() * 1_000.0,
        "embedding_provider": discovery["health"]["embedding_provider"],
        "embedding_model": discovery["health"]["embedding_model"],
        "agent_model": null,
        "storage_bytes": null,
        "restart_check": "available with --local",
        "next": "Verify a saved decision in your coding client. Run aikoql memory doctor --local for the disposable persistence and recall check."
    }))
}

fn read_config(path: &Path) -> Result<Option<Vec<u8>>, String> {
    const MAX_CONFIG: u64 = 1024 * 1024;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("configuration must be a regular file".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect configuration: {error}")),
    }
    let file =
        fs::File::open(path).map_err(|error| format!("cannot read configuration: {error}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read configuration: {error}"))?;
    if bytes.len() as u64 > MAX_CONFIG {
        return Err("configuration exceeds 1 MiB".into());
    }
    Ok(Some(bytes))
}

fn write_config(path: &Path, value: &J, previous: Option<&[u8]>) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create configuration directory: {error}"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| format!("cannot stage configuration: {error}"))?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), value)
        .map_err(|_| "cannot encode configuration")?;
    temporary
        .write_all(b"\n")
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|error| format!("cannot sync configuration: {error}"))?;
    if let Some(previous) = previous {
        if read_config(path)?.as_deref() != Some(previous) {
            return Err("configuration changed while editing; retry".into());
        }
        let mode = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot read configuration permissions: {error}"))?
            .permissions();
        temporary
            .as_file()
            .set_permissions(mode)
            .map_err(|error| format!("cannot preserve configuration permissions: {error}"))?;
        temporary
            .persist(path)
            .map_err(|error| format!("cannot replace configuration: {}", error.error))?;
    } else {
        temporary
            .persist_noclobber(path)
            .map_err(|error| format!("cannot create configuration: {}", error.error))?;
    }
    Ok(())
}
