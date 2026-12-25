use std::env;
use std::fs;
use std::process::ExitCode;

use aikoql_proxy::{serve, ProxyConfig};

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(config_path) = args.next() else {
        eprintln!("usage: aikoql-proxy <config.toml>");
        return ExitCode::from(2);
    };
    let raw = match fs::read_to_string(&config_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("aikoql-proxy: read {config_path}: {e}");
            return ExitCode::from(1);
        }
    };
    let cfg = match ProxyConfig::from_toml(&raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("aikoql-proxy: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = serve(cfg) {
        eprintln!("aikoql-proxy: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
