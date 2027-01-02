//! CLI subcommands: backup/restore/audit/report/ingest-dir/import/keygen.
//! Extracted from main.rs (R7 modularization). No behavior changes.

use crate::admin::*;
use crate::imports::*;
use crate::ingest::*;
use crate::model::*;
// P5-M12 (ND-12): the contract verbs reuse the tool implementations in-process.
use crate::config::DEFAULT_DB_PATH;
use crate::{json, Kernel, J};
pub(crate) fn print_usage() {
    println!(concat!(
        "aikoql — Knowledge Database Suite\n",
        "\n",
        "Usage: aikoql <COMMAND> [OPTIONS]\n",
        "\n",
        "Commands:\n",
        "  shell [DB]             Interactive aikoql shell (REPL)\n",
        "  serve [OPTIONS] [DB]   Start MCP server (default: stdio mode)\n",
        "  backup [DB]            Create a verified backup\n",
        "  restore BACKUP [DB]    Restore from a backup\n",
        "  audit [--export-jsonl PATH] [DB]  Compliance report; --export-jsonl streams the audit log (licensed)\n",
        "  keygen [PATH]          Generate an encryption master key\n",
        "  init [--repository PATH]  Set up a repository memory workspace\n",
        "  connect CLIENT          Configure Aikoql Cloud in codex, claude-code, or antigravity\n",
        "  memory init|doctor|evaluate --help  Set up, diagnose, or evaluate agent memory\n",
        "  mcp-check URL          Check MCP authentication and advertised tools (AIKOQL_MCP_BEARER_TOKEN)\n",
        "  status [DB]            Health, metrics, and ABI version of a knowledge base\n",
        "  query [--tenant NAME] [--shared] <AIKOQL> [DB]    Run one aikoql statement (MATCH/CREATE/UPDATE/DELETE), e.g. CREATE Vacancy title == \"Analyst\", openings == 2\n",
        "  explain <KOID> [DB]    Explain an object (provenance + evidence)\n",
        "  index [DB]             Storage/index statistics\n",
        "  schema [DB]            List types in the knowledge base\n",
        "  import <SOURCE> [ARGS]  Import from DB (postgres, pgvector, sqlite, mongodb, neo4j)\n",
        "  ingest-dir [PATH] [DB] [--parallel] [--incremental] [--model-dir DIR] Ingest directory into knowledge base\n",
        "  report [PATH]          Print knowledge report for directory\n",
        "  model install [MODEL]  Install models into the local store for offline use: with no MODEL the embedder, the reranker and the entity tagger; with one, only that model\n",
        "  key rotate [DB]        Rotate the master key of an encrypted database (offline; rewraps, no re-encryption)\n",
        "  key change-passphrase NEW [DB]  Re-wrap the master key under a new passphrase (offline; the key itself does not change)\n",
        "  key roll-deks [DB]    Mint fresh tenant data keys and re-encrypt every encrypted field (offline)\n",
        "  key migrate-governed [DB]  Republish legacy encrypted ontologies as plaintext (offline; before roll-deks)\n",
        "  key install [DB]      Wrap the master key under a new AWS KMS CMK (offline; IAM gates later opens)\n",
        "  hash-password PASSWORD Print an argon2id hash for [auth].users (aikoql.toml)\n",
        "  pitr --archive URL --to DIR [--until-seq N | --until-ms MS]  Restore from the archive\n",
        "  restore-drill --archive URL [--until-seq N | --until-ms MS] [--expect-min-seq N] [--report FILE]\n",
        "                         Restore the archive into a scratch dir, verify it, report (exit 0 = restorable)\n",
        "  archive-prune --archive URL --keep N  Keep the newest N archived snapshots\n",
        "  follow DIR --leader ADDR [--token T] [--tls-ca CA.pem]  Stream a leader's log into a standby DIR\n",
        "                         (token: an admin --tcp-token of the leader, or AIKOQL_REPLICATION_TOKEN)\n",
        "\n",
        "Server options (serve mode):\n",
        "  --listen ADDR          TCP listen address (e.g., 127.0.0.1:9090; empty host = loopback)\n",
        "  --native-port ADDR     D-15 framed native protocol listener (loopback-only; requires --tcp-token)\n",
        "  --tcp-token SPEC       TCP auth: TOKEN[:TENANT[:ROLE1,ROLE2[,agent=NAME]]] (repeatable, required with --listen)\n",
        "                         (dev-only: tokens hit the process list — set AIKOQL_TCP_TOKEN or\n",
        "                         AIKOQL_TCP_TOKEN_FILE in production instead; env replaces flags.\n",
        "                         The file holds one token spec per line and is re-read while the\n",
        "                         server runs: add or remove a line to add or revoke a token, no\n",
        "                         restart; a malformed or empty file changes nothing)\n",
        "  --metrics-addr ADDR    HTTP metrics + health endpoint (e.g., 127.0.0.1:9091)\n",
        "  --trusted-proxy IP     Trust X-Forwarded-For from this proxy IP (per-IP login layer, AG-52)\n",
        "  --replicate-listen ADDR  Replication stream for standbys (admin --tcp-token; loopback-only without TLS)\n",
        "  --replicate-tls-cert PEM --replicate-tls-key PEM  TLS for the replication stream (any interface)\n",
        "  --replicate-tls-ca PEM   Trust for the leader's replication cert (HA standbys)\n",
        "  --replicate-advertise HOST:PORT  The replication address recorded in the HA lease\n",
        "  --replicate-sync-ms MS   Ack a write only once a standby holds it; fail after MS\n",
        "  --advertise HOST:PORT    This node's client address, the NOT_LEADER hint standbys pass on\n",
        "  --follow HOST:PORT       Serve as a read replica of that leader (writes answer NOT_LEADER)\n",
        "  --archive DIR|s3://BUCKET[/PREFIX] [--archive-log-ms MS] [--archive-snapshot-secs S] [--archive-keep N]  Continuous archive (PITR)\n",
        "  --ha-lease PATH|s3://BUCKET/KEY|k8s://NS/NAME --ha-node ID [--ha-ttl-ms MS]  Automatic failover on a shared lease\n",
        "  --tool-profile P        Tools listed to agents: \"full\" (default, all tools), \"core\" (13), \"code\" (4), \"code-memory\" (7) or \"handoff\" (11)\n",
        "  --embedding-provider P  Embedding provider: \"candle\" (default), \"http\", or \"ollama\"\n",
        "  --embedding-base-url U  OpenAI-compatible base URL (default: http://localhost:11434)\n",
        "  --embedding-model M     Model id: a local model installed with `model install` (default: sentence-transformers/all-MiniLM-L6-v2), or with the http provider an endpoint model (default: nomic-embed-text)\n",
        "  --rerank-model M        Cross-encoder that re-scores memory_search and recall candidates: an installed local model id, \"none\" to turn it off (default: cross-encoder/ms-marco-MiniLM-L-6-v2 when installed, as `model install` does)\n",
        "  --device D              Where the local models run: auto (a GPU when this build has one and the machine has one, else the CPU), cpu, cuda or metal; a GPU needs a build with --features cuda or --features metal (default: auto)\n",
        "  --text-weight W         How much the keyword list counts when a memory search fuses it with the vector list: 1.0 is the plain fusion (default), 0 uses the vector list alone (best with a strong embedder such as bge-large)\n",
        "  --entity-model M        Entity-tagging model that links memories by the entities they mention, so a search can follow a shared entity to a second memory: an installed local model id, \"none\" to turn it off (default: anckursingh/aikoql when installed, as `model install` does)\n",
        "  --embedding-api-key K   API key for remote endpoints (omit for Ollama)\n",
        "  --model-dir DIR         Local embedding model store (default: ~/.aikoql/models)\n",
        "  --config PATH           TOML config file (auto: ./aikoql.toml, then /etc/aikoql/aikoql.toml)\n",
        "\n",
        "Precedence: defaults < aikoql.toml < env (AIKOQL_*) < CLI flags.\n",
        "HTTP auth: [auth] users/session_ttl_seconds in aikoql.toml (argon2id hashes);\n",
        "  AIKOQL_ADMIN_PASSWORD bootstraps an admin when no users are configured.\n",
        "  The HTTP/metrics surface is loopback-only unless allow_remote_http = true\n",
        "  (arming it requires configured credentials).\n",
        "\n",
        "Limits:\n",
        "  MCP tool calls are rate-limited per principal (subject or session\n",
        "  identity): 300 calls per 60s window by default. Tune with [rate_limit]\n",
        "  in aikoql.toml (enabled = true|false, max_calls_per_minute = N).\n",
        "  For large bulk loads use `import <SOURCE>` or `ingest-dir` rather\n",
        "  than paced MCP writes.\n",
        "\n",
        "Examples:\n",
        "  aikoql shell                           # Interactive shell\n",
        "  aikoql shell :memory:                  # In-memory shell\n",
        "  aikoql serve                           # Stdio MCP server\n",
        "  aikoql serve --listen :9090 --tcp-token s3cret:acme:admin ./kb\n",
        "  aikoql serve --listen :9090 --tcp-token s3cret:acme:admin --metrics-addr :9091 ./kb\n",
        "  aikoql backup ./kb                # Create backup\n",
        "  aikoql restore kb.backup.12345    # Restore backup\n",
        "  aikoql audit                           # Compliance report\n",
        "  aikoql keygen ./master.key             # Generate key\n",
        "  aikoql import 'host=localhost db=mydb'   # Import from PostgreSQL\n",
        "  aikoql ingest-dir                        # Ingest CWD (sequential)\n",
        "  aikoql ingest-dir ~/my-project            # Ingest specific path\n",
        "  aikoql ingest-dir . --parallel            # Parallel ingestion\n",
        "  aikoql ingest-dir . --incremental         # Incremental (git-tracked)\n",
        "  aikoql report                            # Report on CWD\n",
        "  aikoql report ~/my-project                # Report on specific path\n",
    ));
}

// ---------------------------------------------------------------------------

/// CLI subcommand dispatch (R7: moved verbatim from main()). Returns true
/// when a subcommand ran; false falls through to server mode.
pub(crate) fn dispatch(args: &[String], subcmd: Option<&str>, subcmd_idx: Option<usize>) -> bool {
    let arg_after = subcmd_idx.and_then(|i| args.get(i + 2)).map(String::as_str);
    let arg_after2 = subcmd_idx.and_then(|i| args.get(i + 3)).map(String::as_str);
    let arg_after3 = subcmd_idx.and_then(|i| args.get(i + 4)).map(String::as_str);

    match subcmd {
        Some(command @ ("init" | "connect" | "memory")) => {
            let tail = &args[subcmd_idx.expect("subcommand index") + 2..];
            match crate::onboarding::run(command, tail) {
                Ok(report) => println!("{report}"),
                Err(error) => {
                    eprintln!("aikoql {command}: {error}");
                    std::process::exit(1);
                }
            }
            true
        }
        Some("shell") => {
            // Accept: aikoql shell [--tenant NAME] [DB_PATH]
            let Some(idx) = subcmd_idx else {
                eprintln!("Usage: aikoql shell [--tenant NAME] [DB_PATH]");
                std::process::exit(2);
            };
            let mut db = DEFAULT_DB_PATH;
            let mut tenant: Option<&str> = None;
            let tail_args: Vec<&str> = args.iter().skip(idx + 2).map(String::as_str).collect();
            let mut ti = 0;
            while ti < tail_args.len() {
                match tail_args[ti] {
                    "--tenant" => {
                        if ti + 1 < tail_args.len() {
                            tenant = Some(tail_args[ti + 1]);
                            ti += 2;
                        } else {
                            ti += 1;
                        }
                    }
                    _ => {
                        db = tail_args[ti];
                        ti += 1;
                    }
                }
            }
            crate::shell::run_shell(db, tenant);
            true
        }
        Some("follow") => {
            // MRFC-0080 R3a: aikoql follow <STANDBY_DIR> --leader ADDR
            // [--token TOKEN] — the token falls back to
            // AIKOQL_REPLICATION_TOKEN (keeps it out of the process list).
            let tail: Vec<&str> = subcmd_idx
                .map(|i| args.iter().skip(i + 2).map(String::as_str).collect())
                .unwrap_or_default();
            let (mut dir, mut leader, mut token, mut ca) = (None, None, None, None);
            let mut it = tail.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--leader" => leader = it.next().map(|s| s.to_string()),
                    "--token" => token = it.next().map(|s| s.to_string()),
                    // R3c: the CA that signed the leader's replication cert
                    "--tls-ca" => ca = it.next().map(|s| s.to_string()),
                    _ => dir = Some(a.to_string()),
                }
            }
            let token = token.or_else(|| std::env::var("AIKOQL_REPLICATION_TOKEN").ok());
            let (Some(dir), Some(leader), Some(token)) = (dir, leader, token) else {
                eprintln!(
                    "Usage: aikoql follow <STANDBY_DIR> --leader HOST:PORT [--token TOKEN] [--tls-ca CA.pem]\n  (or set AIKOQL_REPLICATION_TOKEN)"
                );
                std::process::exit(2);
            };
            let stop = std::sync::atomic::AtomicBool::new(false);
            // R3b: shipped index checkpoints land where `serve` resumes them
            let ckpt = std::path::PathBuf::from(format!("{dir}.ckpt"));
            let path = std::path::Path::new(&dir);
            let trust = match ca
                .as_deref()
                .map(|p| crate::tls::read(p).and_then(|b| crate::tls::client_config(&b)))
            {
                Some(Ok(t)) => Some(t),
                Some(Err(e)) => {
                    eprintln!("--tls-ca: {e}");
                    std::process::exit(2);
                }
                None => None,
            };
            if let Err(e) =
                crate::replication::follow_loop(path, &leader, &token, &ckpt, &stop, trust.as_ref())
            {
                eprintln!("follow stopped: {e}");
                std::process::exit(1);
            }
            true
        }
        Some("archive-prune") => {
            // MRFC-0080 R6 retention: aikoql archive-prune --archive URL --keep N
            let tail: Vec<&str> = subcmd_idx
                .map(|i| args.iter().skip(i + 2).map(String::as_str).collect())
                .unwrap_or_default();
            let (mut url, mut keep, mut days) = (None, None, None);
            let mut it = tail.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--archive" => url = it.next().map(|s| s.to_string()),
                    "--keep" => keep = it.next().and_then(|v| v.parse::<usize>().ok()),
                    "--older-than-days" => {
                        days = it
                            .next()
                            .and_then(|v| v.parse::<u64>().ok())
                            .filter(|d| *d > 0)
                    }
                    _ => keep = None,
                }
            }
            let keep = keep.filter(|k| *k > 0);
            let (Some(url), true) = (url, keep.is_some() || days.is_some()) else {
                eprintln!(
                    "Usage: aikoql archive-prune --archive DIR|s3://BUCKET[/PREFIX] (--keep N | --older-than-days D)"
                );
                std::process::exit(2);
            };
            let pruned = crate::archive::open_store(&url, std::time::Duration::from_secs(60))
                .and_then(|store| {
                    // the stricter of the two limits
                    let by_days = days
                        .map(|d| crate::archive::keep_for_days(&*store, d))
                        .transpose()?;
                    let keep = match (keep, by_days) {
                        (Some(a), Some(b)) => a.min(b),
                        (a, b) => a.or(b).unwrap_or(1),
                    };
                    crate::archive::prune(&*store, keep).map(|n| (n, keep))
                });
            match pruned {
                Ok((n, keep)) => {
                    eprintln!("pruned {n} objects (keeping the newest {keep} snapshots)")
                }
                Err(e) => {
                    eprintln!("archive-prune: {e}");
                    std::process::exit(1);
                }
            }
            true
        }
        Some("restore-drill") => {
            // PROD-7: restore the archive into a scratch directory, check
            // it, report, clean up — exit 0 only if every check passed
            let tail: Vec<&str> = subcmd_idx
                .map(|i| args.iter().skip(i + 2).map(String::as_str).collect())
                .unwrap_or_default();
            std::process::exit(crate::drill::run(&tail));
        }
        Some("pitr") => {
            // MRFC-0080 R6: aikoql pitr --archive URL --to DIR
            // [--until-seq N | --until-ms UNIX_MS]
            let tail: Vec<&str> = subcmd_idx
                .map(|i| args.iter().skip(i + 2).map(String::as_str).collect())
                .unwrap_or_default();
            let (mut url, mut to, mut until) = (None, None, crate::archive::Until::Latest);
            let mut it = tail.iter();
            fn usage() -> ! {
                eprintln!("Usage: aikoql pitr --archive DIR|s3://BUCKET[/PREFIX] --to DIR [--until-seq N | --until-ms UNIX_MS]");
                std::process::exit(2);
            }
            while let Some(a) = it.next() {
                let mut num = || {
                    it.next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or_else(|| usage())
                };
                match *a {
                    "--archive" => url = it.next().map(|s| s.to_string()),
                    "--to" => to = it.next().map(|s| s.to_string()),
                    "--until-seq" => until = crate::archive::Until::Seq(num()),
                    "--until-ms" => until = crate::archive::Until::Ms(num()),
                    _ => usage(),
                }
            }
            let (Some(url), Some(to)) = (url, to) else {
                usage()
            };
            let restored = crate::archive::open_store(&url, std::time::Duration::from_secs(60))
                .and_then(|store| {
                    let scratch = std::path::PathBuf::from(format!("{to}.pitr-tmp"));
                    let r = crate::archive::restore(
                        &*store,
                        std::path::Path::new(&to),
                        until,
                        &scratch,
                    );
                    let _ = std::fs::remove_dir_all(&scratch);
                    r
                });
            match restored {
                Ok((seq, term)) => eprintln!("restored {to} to seq {seq} (term {term})"),
                Err(e) => {
                    eprintln!("pitr: {e}");
                    std::process::exit(1);
                }
            }
            true
        }
        Some("backup") => {
            run_backup(arg_after.unwrap_or(DEFAULT_DB_PATH));
            true
        }
        Some("key") => match arg_after {
            Some("rotate") => {
                let db = arg_after2.unwrap_or(DEFAULT_DB_PATH);
                let cfg = crate::config::load(&[], None, None).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1);
                });
                if let Err(e) = crate::engine::rotate_keys(db, &cfg.encryption) {
                    eprintln!("key rotate: {e}");
                    std::process::exit(1);
                }
                println!("{}", serde_json::json!({"rotated": true, "db": db}));
                true
            }
            Some("change-passphrase") => {
                let Some(new) = arg_after2 else {
                    eprintln!("Usage: aikoql key change-passphrase NEW_PASSPHRASE [DB_PATH]");
                    std::process::exit(2);
                };
                let db = arg_after3.unwrap_or(DEFAULT_DB_PATH);
                let cfg = crate::config::load(&[], None, None).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1);
                });
                if let Err(e) = crate::engine::change_passphrase(db, &cfg.encryption, new) {
                    eprintln!("key change-passphrase: {e}");
                    std::process::exit(1);
                }
                println!("{}", serde_json::json!({"changed": true, "db": db}));
                true
            }
            Some("roll-deks") => {
                let db = arg_after2.unwrap_or(DEFAULT_DB_PATH);
                let cfg = crate::config::load(&[], None, None).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1);
                });
                match crate::engine::roll_deks(db, &cfg.encryption)
                    .and_then(|n| Ok((n, crate::engine::key_report(db, &cfg.encryption)?)))
                {
                    Ok((n, report)) => println!(
                        "{}",
                        serde_json::json!({"rolled": true, "objects": n, "db": db,
                            "generations_kept": report["generations_kept"],
                            "legacy_kept": report["legacy_kept"],
                            "unopened": report["unopened"]})
                    ),
                    Err(e) => {
                        eprintln!("key roll-deks: {e}");
                        std::process::exit(1);
                    }
                }
                true
            }
            Some("migrate-governed") => {
                let db = arg_after2.unwrap_or(DEFAULT_DB_PATH);
                let cfg = crate::config::load(&[], None, None).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1);
                });
                match crate::engine::migrate_governed(db, &cfg.encryption)
                    .and_then(|n| Ok((n, crate::engine::key_report(db, &cfg.encryption)?)))
                {
                    Ok((n, report)) => println!(
                        "{}",
                        serde_json::json!({"migrated": true, "ontologies": n, "db": db,
                            "legacy_kept": report["legacy_kept"],
                            "unopened": report["unopened"]})
                    ),
                    Err(e) => {
                        eprintln!("key migrate-governed: {e}");
                        std::process::exit(1);
                    }
                }
                true
            }
            Some("install") => {
                // AG-31 cloud KMS: aikoql key install [DB] [--kms-region R]
                // (i+3: past "key install" — arg_after2's slot, like rotate)
                let tail: Vec<&str> = subcmd_idx
                    .map(|i| args.iter().skip(i + 3).map(String::as_str).collect())
                    .unwrap_or_default();
                let (mut db, mut region) = (None, None);
                let mut it = tail.iter();
                while let Some(a) = it.next() {
                    match *a {
                        "--kms-region" => region = it.next().map(|s| s.to_string()),
                        other => db = Some(other.to_string()),
                    }
                }
                let db = db.unwrap_or_else(|| DEFAULT_DB_PATH.to_string());
                let cfg = crate::config::load(&[], None, None).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(1);
                });
                if let Err(e) = crate::engine::install_to_kms(&cfg.encryption, region.as_deref()) {
                    eprintln!("key install: {e}");
                    std::process::exit(1);
                }
                println!("{}", serde_json::json!({"installed": true, "db": db}));
                true
            }
            _ => {
                eprintln!("Usage: aikoql key rotate [DB_PATH]");
                eprintln!("       aikoql key change-passphrase NEW_PASSPHRASE [DB_PATH]");
                eprintln!("       aikoql key roll-deks [DB_PATH]");
                eprintln!("       aikoql key migrate-governed [DB_PATH]");
                eprintln!("       aikoql key install [DB_PATH] [--kms-region REGION]");
                eprintln!("rotate rewraps every data key under a new master key — no data is");
                eprintln!("re-encrypted — and the old key file no longer opens the database.");
                eprintln!("change-passphrase re-wraps the master key file under a new passphrase");
                eprintln!("(the master key itself does not change).");
                eprintln!("roll-deks mints fresh tenant data keys and re-encrypts every encrypted");
                eprintln!(
                    "field under them (one committed version per object). Stop the server first."
                );
                eprintln!(
                    "Every run is a new rotation; a run after one that stopped part-way resumes"
                );
                eprintln!(
                    "it. No key generation is ever retired: history keeps every version, so it"
                );
                eprintln!("may need any of them (the report counts them as generations_kept).");
                eprintln!(
                    "migrate-governed republishes, through publication, the ontologies saved"
                );
                eprintln!(
                    "with field encryption before governed writes, as plaintext; it reads them"
                );
                eprintln!("with [encryption.legacy_decrypt]. roll-deks refuses until it has run.");
                eprintln!("install wraps the master key under a new AWS KMS CMK (aikoql/<db>) —");
                eprintln!("AWS IAM gates every later open, the passphrase stops gating.");
                std::process::exit(2);
            }
        },
        Some("restore") => {
            let backup = arg_after.unwrap_or_else(|| {
                eprintln!("Usage: aikoql restore <BACKUP_DIR> [DB_PATH]");
                std::process::exit(1);
            });
            let target = arg_after2.unwrap_or(DEFAULT_DB_PATH);
            run_restore(backup, target);
            true
        }
        Some("audit") => {
            // Task 7: audit [--export-jsonl PATH] [DB] — the export is
            // license-gated inside run_audit (enterprise audit-export flag).
            let tail: Vec<&str> = subcmd_idx
                .map(|i| args.iter().skip(i + 2).map(String::as_str).collect())
                .unwrap_or_default();
            let (mut db, mut export) = (None, None);
            let mut it = tail.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--export-jsonl" => match it.next() {
                        Some(p) => export = Some(p.to_string()),
                        None => {
                            eprintln!("--export-jsonl requires a path");
                            std::process::exit(2);
                        }
                    },
                    _ => db = Some(a.to_string()),
                }
            }
            run_audit(db.as_deref().unwrap_or(DEFAULT_DB_PATH), export.as_deref());
            true
        }
        Some("ingest-dir") => {
            let Some(idx) = subcmd_idx else {
                eprintln!(
                    "Usage: aikoql ingest-dir [PATH] [DB] [--parallel] [--incremental] [--model-dir DIR] [--device auto|cpu|cuda|metal]\n         [--embedding-model ID] [--embedding-provider candle|http|ollama] [--embedding-base-url URL]"
                );
                std::process::exit(2);
            };
            let path = arg_after.unwrap_or(".");
            let db = arg_after2.unwrap_or(DEFAULT_DB_PATH);
            let mut parallel = false;
            let mut incremental = false;
            let mut model_dir: Option<String> = None;
            let mut device: Option<String> = None;
            let (mut emb_provider, mut emb_url, mut emb_model): (
                Option<String>,
                Option<String>,
                Option<String>,
            ) = (None, None, None);
            let tail_args: Vec<&str> = args.iter().skip(idx + 2).map(String::as_str).collect();
            let mut ti = 0;
            while ti < tail_args.len() {
                match tail_args[ti] {
                    "--parallel" => {
                        parallel = true;
                        ti += 1;
                    }
                    "--incremental" => {
                        incremental = true;
                        ti += 1;
                    }
                    "--model-dir" => {
                        model_dir = tail_args.get(ti + 1).map(|s| s.to_string());
                        if model_dir.is_none() {
                            eprintln!("--model-dir requires a value");
                            std::process::exit(2);
                        }
                        ti += 2;
                    }
                    "--device" => {
                        let Some(v) = tail_args.get(ti + 1).map(|s| s.to_string()) else {
                            eprintln!("--device requires a value");
                            std::process::exit(2);
                        };
                        device = Some(v);
                        ti += 2;
                    }
                    flag @ ("--embedding-provider"
                    | "--embedding-base-url"
                    | "--embedding-model") => {
                        let Some(v) = tail_args.get(ti + 1).map(|s| s.to_string()) else {
                            eprintln!("{flag} requires a value");
                            std::process::exit(2);
                        };
                        match flag {
                            "--embedding-provider" => emb_provider = Some(v),
                            "--embedding-base-url" => emb_url = Some(v),
                            _ => emb_model = Some(v),
                        }
                        ti += 2;
                    }
                    _ => ti += 1,
                }
            }
            let wanted = device
                .or_else(|| std::env::var("AIKOQL_DEVICE").ok())
                .unwrap_or_else(|| "auto".into());
            let device_name = crate::init_device(&wanted);
            if device_name != "cpu" {
                eprintln!("models run on {device_name}");
            }
            let choice = match crate::ingest::EmbedChoice::resolve(emb_provider, emb_url, emb_model)
            {
                Ok(c) => c,
                Err(msg) => {
                    eprintln!("Error: {msg}");
                    std::process::exit(2);
                }
            };
            run_ingest_dir(
                path,
                db,
                parallel,
                incremental,
                model_dir.as_deref(),
                &choice,
            );
            true
        }
        Some("model") => {
            let Some(idx) = subcmd_idx else {
                eprintln!("Usage: aikoql model install [MODEL_ID] [--model-dir DIR]");
                std::process::exit(2);
            };
            let tail_args: Vec<&str> = args.iter().skip(idx + 2).map(String::as_str).collect();
            match tail_args.first().copied() {
                Some("install") => {
                    let (models, model_dir) = match model_install_args(&tail_args) {
                        Ok(a) => a,
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(2);
                        }
                    };
                    run_model_install(&models, model_dir);
                }
                Some("bench") => {
                    let (mut device, mut model_dir, mut runs) = ("auto".to_string(), None, 5usize);
                    let mut it = tail_args.iter().skip(1);
                    while let Some(a) = it.next() {
                        let mut value = || {
                            it.next().map(|s| s.to_string()).unwrap_or_else(|| {
                                eprintln!("{a} requires a value");
                                std::process::exit(2);
                            })
                        };
                        match *a {
                            "--device" => device = value(),
                            "--model-dir" => model_dir = Some(value()),
                            "--runs" => runs = value().parse().unwrap_or(5),
                            other => {
                                eprintln!("unknown option {other}");
                                std::process::exit(2);
                            }
                        }
                    }
                    crate::model::run_model_bench(&device, model_dir.as_deref(), runs);
                }
                _ => {
                    eprintln!("Usage: aikoql model install [MODEL_ID] [--model-dir DIR]");
                    eprintln!("       aikoql model bench [--device auto|cpu|cuda|metal] [--model-dir DIR] [--runs N]");
                    eprintln!(
                        "Installs an embedding model into the local store for offline use. The"
                    );
                    eprintln!(
                        "server and ingest-dir never download — they load installed models only."
                    );
                    std::process::exit(2);
                }
            }
            true
        }
        Some("report") => {
            let path = arg_after.unwrap_or(".");
            run_report(path);
            true
        }
        Some("hash-password") => {
            // P3-M1 (§53): argon2id hash for the [auth].users table.
            let Some(pw) = arg_after else {
                eprintln!("Usage: aikoql hash-password <PASSWORD>");
                eprintln!("Prints an argon2id hash for the [auth].users table in aikoql.toml.");
                std::process::exit(2);
            };
            match argon2_hash_password(pw) {
                Ok(h) => println!("{h}"),
                Err(e) => {
                    eprintln!("hash-password: {e}");
                    std::process::exit(1);
                }
            }
            true
        }
        Some("import") => {
            // import <source> <source-args...>
            //   import postgres <conn_str> [--tenant NAME] [--table TABLE] [DB_PATH]
            //   import sqlite <file.db> [--tenant NAME] [--table TABLE] [DB_PATH]
            let Some(idx) = subcmd_idx else {
                eprintln!("Usage: aikoql import <SOURCE> [ARGS...]");
                std::process::exit(2);
            };
            let ti_args: Vec<&str> = args.iter().skip(idx + 2).map(String::as_str).collect();
            if ti_args.is_empty() {
                eprintln!("Usage: aikoql import <SOURCE> [ARGS...]");
                eprintln!("Sources: postgres, pgvector, sqlite, mongodb, neo4j");
                eprintln!(
                    "  import postgres <CONN_STR> [--tenant NAME] [--table TABLE] [--run-id ID] [--timeout-ms MS] [DB_PATH]"
                );
                eprintln!(
                    "  import pgvector <CONN_STR> [--tenant NAME] [--table TABLE] [--run-id ID] [--timeout-ms MS] [DB_PATH]"
                );
                eprintln!("  import sqlite <FILE.db> [--tenant NAME] [--table TABLE] [DB_PATH]");
                eprintln!(
                    "  import mongodb <URI> --db <NAME> [--collection C] [--tenant T] [--run-id ID] [--timeout-ms MS] [DB_PATH]"
                );
                eprintln!(
                    "  import neo4j <URI> [--user U] [--password P] [--label L] [--tenant T] [--run-id ID] [--timeout-ms MS] [DB_PATH]"
                );
                std::process::exit(1);
            }
            match ti_args[0] {
                // pgvector: same wire protocol and flow as postgres — the
                // provider parses vector columns to Value::List via ::text.
                "postgres" | "pgvector" => {
                    let mut conn_str: Option<&str> = None;
                    let mut target_db = DEFAULT_DB_PATH;
                    let mut tenant: Option<&str> = None;
                    let mut table_filter: Option<&str> = None;
                    let mut run_id = fresh_run_id();
                    let mut timeout_ms: Option<u64> = None;
                    let mut ti = 1;
                    while ti < ti_args.len() {
                        match ti_args[ti] {
                            "--tenant" => {
                                if ti + 1 < ti_args.len() {
                                    tenant = Some(ti_args[ti + 1]);
                                    ti += 2;
                                } else {
                                    ti += 1;
                                }
                            }
                            "--table" => {
                                if ti + 1 < ti_args.len() {
                                    table_filter = Some(ti_args[ti + 1]);
                                    ti += 2;
                                } else {
                                    ti += 1;
                                }
                            }
                            "--run-id" => {
                                if ti + 1 < ti_args.len() {
                                    run_id = ti_args[ti + 1].to_string();
                                    ti += 2;
                                } else {
                                    ti += 1;
                                }
                            }
                            "--timeout-ms" => {
                                if ti + 1 < ti_args.len() {
                                    timeout_ms = ti_args[ti + 1].parse().ok();
                                    ti += 2;
                                } else {
                                    ti += 1;
                                }
                            }
                            _ if !ti_args[ti].starts_with("--") => {
                                if conn_str.is_none() {
                                    conn_str = Some(ti_args[ti]);
                                    ti += 1;
                                } else {
                                    target_db = ti_args[ti];
                                    ti += 1;
                                }
                            }
                            _ => {
                                ti += 1;
                            }
                        }
                    }
                    let cs = conn_str.unwrap_or_else(|| {
                        eprintln!("Usage: aikoql import postgres <CONN_STR> [--tenant NAME] [--table TABLE] [--run-id ID] [DB_PATH]");
                        std::process::exit(1);
                    });
                    run_pg_import(cs, target_db, tenant, table_filter, &run_id, timeout_ms);
                }
                "neo4j" => {
                    let mut uri: Option<&str> = None;
                    let mut user = "neo4j";
                    let mut password = "password";
                    let mut target_db = DEFAULT_DB_PATH;
                    let mut tenant: Option<&str> = None;
                    let mut label_filter: Option<&str> = None;
                    let mut run_id = fresh_run_id();
                    let mut timeout_ms: Option<u64> = None;
                    let mut ni = 1;
                    while ni < ti_args.len() {
                        match ti_args[ni] {
                            "--user" => {
                                if ni + 1 < ti_args.len() {
                                    user = ti_args[ni + 1];
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            "--password" => {
                                if ni + 1 < ti_args.len() {
                                    password = ti_args[ni + 1];
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            "--tenant" => {
                                if ni + 1 < ti_args.len() {
                                    tenant = Some(ti_args[ni + 1]);
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            "--label" => {
                                if ni + 1 < ti_args.len() {
                                    label_filter = Some(ti_args[ni + 1]);
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            "--run-id" => {
                                if ni + 1 < ti_args.len() {
                                    run_id = ti_args[ni + 1].to_string();
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            "--timeout-ms" => {
                                if ni + 1 < ti_args.len() {
                                    timeout_ms = ti_args[ni + 1].parse().ok();
                                    ni += 2;
                                } else {
                                    ni += 1;
                                }
                            }
                            _ if !ti_args[ni].starts_with("--") => {
                                if uri.is_none() {
                                    uri = Some(ti_args[ni]);
                                    ni += 1;
                                } else {
                                    target_db = ti_args[ni];
                                    ni += 1;
                                }
                            }
                            _ => {
                                ni += 1;
                            }
                        }
                    }
                    let u = uri.unwrap_or_else(|| {
                        eprintln!("Usage: aikoql import neo4j <URI> [--user U] [--password P] [--label L] [--tenant T] [--run-id ID] [DB_PATH]");
                        std::process::exit(1);
                    });
                    run_neo4j_import(
                        u,
                        user,
                        password,
                        target_db,
                        tenant,
                        label_filter,
                        &run_id,
                        timeout_ms,
                    );
                }
                "mongodb" => {
                    let mut uri: Option<&str> = None;
                    let mut database: Option<&str> = None;
                    let mut target_db = DEFAULT_DB_PATH;
                    let mut tenant: Option<&str> = None;
                    let mut coll_filter: Option<&str> = None;
                    let mut run_id = fresh_run_id();
                    let mut timeout_ms: Option<u64> = None;
                    let mut mi = 1;
                    while mi < ti_args.len() {
                        match ti_args[mi] {
                            "--db" | "--database" => {
                                if mi + 1 < ti_args.len() {
                                    database = Some(ti_args[mi + 1]);
                                    mi += 2;
                                } else {
                                    mi += 1;
                                }
                            }
                            "--tenant" => {
                                if mi + 1 < ti_args.len() {
                                    tenant = Some(ti_args[mi + 1]);
                                    mi += 2;
                                } else {
                                    mi += 1;
                                }
                            }
                            "--collection" => {
                                if mi + 1 < ti_args.len() {
                                    coll_filter = Some(ti_args[mi + 1]);
                                    mi += 2;
                                } else {
                                    mi += 1;
                                }
                            }
                            "--run-id" => {
                                if mi + 1 < ti_args.len() {
                                    run_id = ti_args[mi + 1].to_string();
                                    mi += 2;
                                } else {
                                    mi += 1;
                                }
                            }
                            "--timeout-ms" => {
                                if mi + 1 < ti_args.len() {
                                    timeout_ms = ti_args[mi + 1].parse().ok();
                                    mi += 2;
                                } else {
                                    mi += 1;
                                }
                            }
                            _ if !ti_args[mi].starts_with("--") => {
                                if uri.is_none() {
                                    uri = Some(ti_args[mi]);
                                    mi += 1;
                                } else if database.is_none() {
                                    database = Some(ti_args[mi]);
                                    mi += 1;
                                } else {
                                    target_db = ti_args[mi];
                                    mi += 1;
                                }
                            }
                            _ => {
                                mi += 1;
                            }
                        }
                    }
                    let u = uri.unwrap_or_else(|| {
                        eprintln!("Usage: aikoql import mongodb <URI> --db <NAME> [--collection C] [--tenant T] [--run-id ID] [DB_PATH]");
                        std::process::exit(1);
                    });
                    let db = database.unwrap_or_else(|| {
                        eprintln!("Missing --db <DATABASE_NAME>");
                        std::process::exit(1);
                    });
                    run_mongo_import(u, db, target_db, tenant, coll_filter, &run_id, timeout_ms);
                }
                "sqlite" => {
                    let mut source_file: Option<&str> = None;
                    let mut target_db = DEFAULT_DB_PATH;
                    let mut tenant: Option<&str> = None;
                    let mut table_filter: Option<&str> = None;
                    let mut si = 1;
                    while si < ti_args.len() {
                        match ti_args[si] {
                            "--tenant" => {
                                if si + 1 < ti_args.len() {
                                    tenant = Some(ti_args[si + 1]);
                                    si += 2;
                                } else {
                                    si += 1;
                                }
                            }
                            "--table" => {
                                if si + 1 < ti_args.len() {
                                    table_filter = Some(ti_args[si + 1]);
                                    si += 2;
                                } else {
                                    si += 1;
                                }
                            }
                            _ if !ti_args[si].starts_with("--") => {
                                if source_file.is_none() {
                                    source_file = Some(ti_args[si]);
                                    si += 1;
                                } else {
                                    target_db = ti_args[si];
                                    si += 1;
                                }
                            }
                            _ => {
                                si += 1;
                            }
                        }
                    }
                    let sf = source_file.unwrap_or_else(|| {
                        eprintln!("Usage: aikoql import sqlite <FILE.db> [--tenant NAME] [--table TABLE] [DB_PATH]");
                        std::process::exit(1);
                    });
                    run_sqlite_import(sf, target_db, tenant, table_filter);
                }
                other => {
                    eprintln!(
                        "Unknown import source: {}. Supported: postgres, pgvector, sqlite, mongodb, neo4j",
                        other
                    );
                    std::process::exit(1);
                }
            }
            true
        }
        Some("keygen") => {
            run_keygen(arg_after.unwrap_or("./aikoql.key"));
            true
        }
        // P5-M12 (ND-12): the five contract verbs are thin wrappers over the
        // tool implementations the MCP surface already runs (cl03 dogfoods
        // them through the repo-built binary).
        Some("mcp-check") => {
            let Some(endpoint) = arg_after.filter(|_| arg_after2.is_none()) else {
                eprintln!("Usage: aikoql mcp-check URL");
                std::process::exit(2);
            };
            let token = std::env::var("AIKOQL_MCP_BEARER_TOKEN").ok();
            match crate::mcp_diagnostic::check(endpoint, token.as_deref()) {
                Ok(result) => println!("{result}"),
                Err(error) => {
                    eprintln!("mcp-check: {error}");
                    std::process::exit(1);
                }
            }
            true
        }
        Some("status") => {
            let db = arg_after.unwrap_or(DEFAULT_DB_PATH);
            run_verb(db, |k, _admin| {
                let health = crate::tools::admin::tool_health(k)?;
                let metrics = crate::tools::admin::tool_metrics(k, &json!({}))?;
                let abi = crate::tools::admin::tool_abi_version(k, &J::Null)?;
                Ok(json!({"health": health, "metrics": metrics, "abi_version": abi}))
            });
            true
        }
        Some("query") => {
            let mut query_args = args[subcmd_idx.expect("query command index") + 2..]
                .iter()
                .map(String::as_str)
                .peekable();
            let usage = || -> ! {
                eprintln!("Usage: aikoql query [--tenant NAME] [--shared] <AIKOQL> [DB]");
                std::process::exit(2)
            };
            let mut tenant = None;
            let mut shared = false;
            while let Some(flag) = query_args.next_if(|arg| arg.starts_with("--")) {
                match flag {
                    "--tenant" if tenant.is_none() => {
                        tenant =
                            query_args.next_if(|arg| !arg.is_empty() && !arg.starts_with("--"));
                        if tenant.is_none() {
                            usage();
                        }
                    }
                    "--shared" if !shared => shared = true,
                    _ => usage(),
                }
            }
            let Some(query) = query_args.next() else {
                usage();
            };
            let db = query_args.next().unwrap_or(DEFAULT_DB_PATH);
            if query_args.next().is_some() || (shared && tenant.is_none()) {
                usage();
            }
            run_verb(db, |k, _admin| {
                crate::tools::query::execute_statement(
                    k,
                    &json!({"query": query, "subject": "cli", "tenant": tenant}),
                    shared,
                )
            });
            true
        }
        Some("explain") => {
            let Some(koid) = arg_after else {
                eprintln!("Usage: aikoql explain <KOID> [DB]");
                std::process::exit(2);
            };
            let db = arg_after2.unwrap_or(DEFAULT_DB_PATH);
            run_verb(db, |k, _admin| {
                crate::tools::query::tool_explain(k, &json!({"koid": koid, "subject": "cli"}))
            });
            true
        }
        Some("index") => {
            let db = arg_after.unwrap_or(DEFAULT_DB_PATH);
            run_verb(db, |_k, admin| {
                crate::tools::admin::tool_storage_stats(admin)
            });
            true
        }
        Some("schema") => {
            let db = arg_after.unwrap_or(DEFAULT_DB_PATH);
            run_verb(db, |k, _admin| {
                crate::tools::agent_knowledge::tool_discover_schema(k, &serde_json::json!({}))
            });
            true
        }
        Some("help") => {
            print_usage();
            true
        }
        _ => false,
    }
}

/// P5-M12 (ND-12) verb runner: open the db like shell/backup do, run one
/// tool implementation in-process, print pretty JSON. Runtime errors go to
/// stderr with exit 1 (cl03f pins the kernel tag rides along).
fn run_verb(
    db: &str,
    f: impl FnOnce(
        &Kernel,
        Option<&dyn aikoql_storage_v2::engine::StorageAdminApi>,
    ) -> Result<J, String>,
) {
    let (kernel, admin) = crate::engine::open_kernel_auto(db).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    match f(&kernel, admin.as_deref()) {
        Ok(v) => println!(
            "{}",
            serde_json::to_string_pretty(&v).unwrap_or_else(|e| {
                eprintln!("serialize: {e}");
                std::process::exit(1);
            })
        ),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// P3-M1: argon2id hash for the [auth].users table (argon2 defaults —
/// m=19 MiB, t=2, p=1 — the same parameters the kernel envelope KDF uses).
fn argon2_hash_password(password: &str) -> Result<String, String> {
    use argon2::password_hash::PasswordHasher;
    let salt =
        argon2::password_hash::SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    argon2::Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

/// `model install [MODEL_ID] [--model-dir DIR]`, from the args after `model`: the models to install and the store. With
/// no MODEL_ID that is the default set; with one, only that model.
pub(crate) fn model_install_args<'a>(
    tail_args: &[&'a str],
) -> Result<(Vec<&'a str>, Option<&'a str>), String> {
    let models = match tail_args.get(1).copied().filter(|s| !s.starts_with("--")) {
        Some(id) => vec![id],
        None => aikoql_semantic::provider::DEFAULT_MODEL_SET.to_vec(),
    };
    let mut model_dir = None;
    // from 1: MODEL_ID is optional, so a flag may sit in its slot
    let mut ti = 1;
    while ti < tail_args.len() {
        if tail_args[ti] == "--model-dir" {
            model_dir = Some(
                *tail_args
                    .get(ti + 1)
                    .ok_or("--model-dir requires a value")?,
            );
            ti += 2;
        } else {
            ti += 1;
        }
    }
    Ok((models, model_dir))
}
