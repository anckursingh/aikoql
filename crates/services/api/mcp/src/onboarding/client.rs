use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{read_config, write_config, Options, CLOUD_MCP};
use crate::{json, J};

pub(super) fn connect(client: &str, options: &Options<'_>) -> Result<J, String> {
    let endpoint = options.get("--endpoint").copied().unwrap_or(CLOUD_MCP);
    let url = crate::mcp_diagnostic::endpoint_url(endpoint)?;
    let directory = std::env::current_dir().map_err(|error| error.to_string())?;
    configure(client, url.as_str(), options, &directory, true)
}

pub(super) fn configuration(
    client: &str,
    endpoint: &str,
    options: &Options<'_>,
    directory: &Path,
) -> Result<J, String> {
    configure(client, endpoint, options, directory, false)
}

fn configure(
    client: &str,
    endpoint: &str,
    options: &Options<'_>,
    directory: &Path,
    install: bool,
) -> Result<J, String> {
    let name = options.get("--name").copied().unwrap_or("aikoql");
    if name.is_empty()
        || name.len() > 64
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("server name must be 1–64 letters, digits, hyphens or underscores, starting with a letter or digit".into());
    }
    if client != "antigravity" && options.contains_key("--config") {
        return Err("--config applies only to Antigravity".into());
    }
    let (state, path, authenticate) = match client {
        "codex" => (
            codex(name, endpoint, directory, install)?,
            None,
            format!("Run codex mcp login {name} if sign-in is required. Check /mcp in Codex."),
        ),
        "claude-code" => (
            claude(name, endpoint, directory, install)?,
            None,
            format!("Open /mcp in Claude Code and authenticate {name}."),
        ),
        "antigravity" => {
            let path = antigravity_path(options)?;
            (
                antigravity(&path, name, endpoint, install)?,
                Some(path),
                format!(
                    "Open MCP Servers in Antigravity, refresh the list and authenticate {name}."
                ),
            )
        }
        _ => return Err("client must be codex, claude-code, or antigravity".into()),
    };
    Ok(json!({
        "client": client, "name": name, "endpoint": endpoint, "state": state,
        "config_path": path, "authenticate": authenticate,
    }))
}

struct ClientOutput {
    success: bool,
    stdout: Vec<u8>,
}

fn call(program: &str, args: &[&str], directory: &Path) -> Result<ClientOutput, String> {
    const MAX_OUTPUT: u64 = 1024 * 1024;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(directory)
        .env_remove("AIKOQL_MCP_BEARER_TOKEN")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                format!("install {program} and make it available on PATH")
            } else {
                format!("could not run {program}: {error}")
            }
        })?;
    let stdout = child.stdout.take().expect("piped client output");
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = send.send(read);
    });
    let deadline = Instant::now() + Duration::from_secs(12);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} did not complete its MCP configuration request"
                ));
            }
        }
    };
    let stdout = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| format!("{program} did not close its output"))?
        .map_err(|_| format!("could not read {program} output"))?;
    if stdout.len() as u64 > MAX_OUTPUT {
        return Err(format!("{program} output exceeded 1 MiB"));
    }
    Ok(ClientOutput {
        success: status.success(),
        stdout,
    })
}

fn codex(
    name: &str,
    endpoint: &str,
    directory: &Path,
    install: bool,
) -> Result<&'static str, String> {
    if std::env::var_os("CODEX_HOME")
        .filter(|p| !p.is_empty())
        .is_some_and(|p| !std::path::Path::new(&p).is_dir())
    {
        return Err(
            "CODEX_HOME must point to an existing directory; create that profile directory first"
                .into(),
        );
    }
    let _lock = if install {
        let home = std::env::var_os("CODEX_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
            .ok_or("cannot locate Codex profile")?;
        Some(lock_configuration(&home.join("config.toml"))?)
    } else {
        None
    };
    let output = call("codex", &["mcp", "list", "--json"], directory)?;
    if !output.success {
        return Err("codex mcp list failed; check the Codex installation and configuration".into());
    }
    let servers: Vec<J> = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Codex returned an unrecognized MCP server list")?;
    if let Some(server) = servers.iter().find(|server| server["name"] == name) {
        if server["transport"]["url"] == endpoint {
            return Ok(if server["enabled"] == true {
                "configured"
            } else {
                "disabled"
            });
        }
        return if install {
            Err(conflict(name))
        } else {
            Ok("different_endpoint")
        };
    }
    if !install {
        return Ok("missing");
    }
    if !call("codex", &["mcp", "add", name, "--url", endpoint], directory)?.success {
        return Err("codex mcp add failed; check the Codex configuration and endpoint".into());
    }
    Ok("added")
}

fn claude(
    name: &str,
    endpoint: &str,
    checkout: &Path,
    install: bool,
) -> Result<&'static str, String> {
    let directory = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .ok_or("cannot locate Claude Code configuration")?;
    let read = |path: &std::path::Path| -> Result<J, String> {
        read_config(path)?.map_or(Ok(json!({})), |bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|_| "invalid Claude Code JSON configuration".into())
        })
    };
    let config_path = directory.join(".claude.json");
    let _lock = if install {
        Some(lock_configuration(&config_path)?)
    } else {
        None
    };
    let config = read(&config_path)?;
    let project = read(&checkout.join(".mcp.json"))?;
    let local = &config["projects"][checkout.to_string_lossy().as_ref()]["mcpServers"][name];
    let project_entry = &project["mcpServers"][name];
    let user = &config["mcpServers"][name];
    for server in [local, project_entry, user]
        .into_iter()
        .filter(|server| !server.is_null())
    {
        if server["url"] != endpoint || server["type"] != "http" {
            return if install {
                Err(conflict(name))
            } else {
                Ok("different_endpoint")
            };
        }
    }
    if !user.is_null() || (!install && (!local.is_null() || !project_entry.is_null())) {
        return Ok("configured");
    }
    if !install {
        return Ok("missing");
    }
    // Claude rejects an already occupied name in the requested user scope.
    if !call(
        "claude",
        &[
            "mcp",
            "add",
            "--transport",
            "http",
            "--scope",
            "user",
            name,
            endpoint,
        ],
        checkout,
    )?
    .success
    {
        return Err("claude mcp add failed; check the Claude Code configuration".into());
    }
    Ok("added")
}

fn antigravity_path(options: &Options<'_>) -> Result<PathBuf, String> {
    if let Some(path) = options.get("--config") {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::home_dir().ok_or("cannot locate user directory; supply --config")?;
    let current = home.join(".gemini/config/mcp_config.json");
    let older = home.join(".gemini/antigravity/mcp_config.json");
    match (current.exists(), older.exists()) {
        (true, true) => Err(
            "two Antigravity configurations exist; use --config with the path shown in MCP Servers"
                .into(),
        ),
        (false, true) => Ok(older),
        _ => Ok(current),
    }
}

fn antigravity(
    path: &std::path::Path,
    name: &str,
    endpoint: &str,
    install: bool,
) -> Result<&'static str, String> {
    let _lock = if install {
        Some(lock_configuration(path)?)
    } else {
        None
    };
    let bytes = read_config(path)?;
    let mut config = match &bytes {
        Some(bytes) => serde_json::from_slice::<J>(bytes)
            .map_err(|_| "invalid Antigravity MCP configuration JSON")?,
        None => json!({}),
    };
    let servers = config
        .as_object_mut()
        .ok_or("Antigravity configuration must be a JSON object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Antigravity mcpServers must be a JSON object")?;
    if let Some(server) = servers.get(name) {
        if server
            .get("serverUrl")
            .or_else(|| server.get("url"))
            .and_then(J::as_str)
            == Some(endpoint)
        {
            return Ok(if server["disabled"] == true {
                "disabled"
            } else {
                "configured"
            });
        }
        return if install {
            Err(conflict(name))
        } else {
            Ok("different_endpoint")
        };
    }
    if !install {
        return Ok("missing");
    }
    servers.insert(name.into(), json!({"serverUrl": endpoint}));
    write_config(path, &config, bytes.as_deref())?;
    Ok("added")
}

fn lock_configuration(path: &std::path::Path) -> Result<File, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create client configuration directory: {error}"))?;
    let mut name = path
        .file_name()
        .ok_or("configuration requires a file name")?
        .to_os_string();
    name.push(".aikoql.lock");
    let lock = parent.join(name);
    if std::fs::symlink_metadata(&lock).is_ok_and(|meta| !meta.is_file()) {
        return Err("client configuration lock must be a regular file".into());
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock)
        .map_err(|error| format!("cannot open client configuration lock: {error}"))?;
    file.try_lock().map_err(|error| {
        format!("cannot lock client configuration; retry after other setup finishes: {error}")
    })?;
    Ok(file)
}

fn conflict(name: &str) -> String {
    format!("server {name} already points elsewhere; choose a different --name")
}
