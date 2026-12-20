//! MRFC-0080 R3a — the manual failover drill through the real binary: a
//! leader serves with `--replicate-listen`, `follow` streams its log into a
//! standby directory, the leader dies, and `serve` on the standby answers
//! every object the leader committed.

mod common;

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aikoql"))
}

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("repl-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    common::register_temp_path(&p);
    p
}

/// A port for a server to bind, below every OS ephemeral range (Linux
/// 32768+, macOS/Windows 49152+). An ephemeral one (bind :0, release)
/// can be taken as the local end of any client connection before the
/// server binds it — "Address already in use" under the parallel suite.
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // a per-run slot of 100 ports: back-to-back runs (whose last sockets
    // may still be closing) start apart
    let base = 20_000 + (std::process::id() % 120) as u16 * 100;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 20_000 + (base - 20_000 + n) % 12_000;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// the server's log (stderr) lines, when started with `start_logged`
    log: Option<mpsc::Receiver<String>>,
    /// where an unlogged server's stderr goes
    stderr: PathBuf,
}

fn stderr_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}.stderr", db.display()))
}

impl Mcp {
    fn start(db: &Path, extra: &[&str]) -> Self {
        Self::spawn(db, extra, false)
    }

    fn start_logged(db: &Path, extra: &[&str]) -> Self {
        Self::spawn(db, extra, true)
    }

    fn spawn(db: &Path, extra: &[&str], logged: bool) -> Self {
        Self::start_env(db, extra, logged, &[])
    }

    /// Started and initialized. A server that exits before answering
    /// because its listener bind found the port taken — a holder that
    /// exists only for a moment, between free_port's probe and the bind,
    /// and is gone by the time anyone looks — is restarted on the same
    /// port after a pause (≤ 5 tries); any other early exit panics with the
    /// server's stderr.
    fn start_env(db: &Path, extra: &[&str], logged: bool, env: &[(String, String)]) -> Self {
        for attempt in 1.. {
            let mut m = Self::spawn_env(db, extra, logged, env);
            if m.try_init() {
                return m;
            }
            let said = m.stderr_text();
            if said.contains("Address already in use") && attempt < 5 {
                eprintln!("harness: a listener port was taken at startup — restarting (attempt {attempt})");
                drop(m);
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            panic!("server exited before initialize (attempt {attempt}); stderr:\n{said}");
        }
        unreachable!()
    }

    /// What the server wrote to stderr: its log channel, or its file.
    fn stderr_text(&mut self) -> String {
        match &self.log {
            Some(rx) => {
                let mut out = Vec::new();
                while let Ok(line) = rx.recv_timeout(Duration::from_millis(500)) {
                    out.push(line);
                }
                out.join("\n")
            }
            None => std::fs::read_to_string(&self.stderr)
                .unwrap_or_default()
                .lines()
                .map(strip_ansi)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// `initialize`; false when the server exited instead of answering.
    fn try_init(&mut self) -> bool {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "repl", "version": "0"}}});
        if writeln!(self.stdin, "{req}")
            .and_then(|_| self.stdin.flush())
            .is_err()
        {
            return false;
        }
        loop {
            let mut line = String::new();
            match self.stdout.read_line(&mut line) {
                Ok(0) | Err(_) => return false,
                Ok(_) => {}
            }
            let frame: J = match serde_json::from_str(line.trim()) {
                Ok(f) => f,
                Err(_) => continue,
            };
            if frame["id"].as_u64() == Some(id) {
                return true;
            }
        }
    }

    /// Started, not yet initialized — an HA standby answers nothing until
    /// it is promoted.
    fn spawn_raw(db: &Path, extra: &[&str], logged: bool) -> Self {
        Self::spawn_env(db, extra, logged, &[])
    }

    fn spawn_env(db: &Path, extra: &[&str], logged: bool, env: &[(String, String)]) -> Self {
        let models = db.with_extension("test-models");
        let mut child = Command::new(bin())
            // the purge runs every 15 min by default; the tests wait for it
            .env("AIKOQL_PURGE_MS", "200")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env("AIKOQL_MODEL_AUTO_INSTALL", "0")
            .arg("--model-dir")
            .arg(&models)
            .args(extra)
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if logged {
                Stdio::piped()
            } else {
                // kept for the "server exited" panic
                Stdio::from(std::fs::File::create(stderr_path(db)).unwrap())
            })
            .spawn()
            .expect("spawn aikoql");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let log = child.stderr.take().map(lines);
        Mcp {
            child,
            stdin,
            stdout,
            next_id: 0,
            log,
            stderr: stderr_path(db),
        }
    }

    fn init(&mut self) {
        self.request(
            "initialize",
            json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "repl", "version": "0"}}),
        );
    }

    fn request(&mut self, method: &str, params: J) -> J {
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line).unwrap() == 0 {
                let err = std::fs::read_to_string(&self.stderr).unwrap_or_default();
                let tail: Vec<&str> = err.lines().rev().take(8).collect();
                panic!(
                    "server exited; stderr tail:\n{}",
                    tail.into_iter()
                        .rev()
                        .map(strip_ansi)
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            let frame: J = serde_json::from_str(line.trim()).expect("json-rpc frame");
            if frame["id"].as_u64() == Some(id) {
                assert!(frame.get("error").is_none(), "json-rpc error: {frame}");
                return frame["result"].clone();
            }
        }
    }

    /// One remember that may fail: Some(koid) when acked, None when
    /// refused or when the server is gone (a write it never acked).
    fn try_remember(&mut self, i: usize) -> Option<String> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "remember",
            "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": i}}}});
        writeln!(self.stdin, "{req}").ok()?;
        self.stdin.flush().ok()?;
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let frame: J = serde_json::from_str(line.trim()).ok()?;
            if frame["id"].as_u64() == Some(id) {
                if frame["result"]["isError"] != json!(false) {
                    return None;
                }
                let text = frame["result"]["content"][0]["text"].as_str()?;
                let body: J = serde_json::from_str(text).ok()?;
                return body["koid"].as_str().map(str::to_string);
            }
        }
    }

    fn tool(&mut self, name: &str, args: J) -> J {
        let res = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert_eq!(res["isError"], json!(false), "tool error: {res}");
        serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn remember(&mut self, i: usize) -> String {
        self.tool(
            "remember",
            json!({"subject": "admin", "type_name": "note", "properties": {"n": i}}),
        )["koid"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill(); // a crash, not a clean shutdown
        let _ = self.child.wait();
    }
}

/// A child's stderr, line by line, on a channel.
fn lines(err: std::process::ChildStderr) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(strip_ansi(&line));
        }
    });
    rx
}

/// The log colors fields on unix (`use_ansi`); tests read plain text.
fn strip_ansi(line: &str) -> String {
    let mut out = String::new();
    let mut esc = false;
    for c in line.chars() {
        match (esc, c) {
            (false, '\x1b') => esc = true,
            (false, c) => out.push(c),
            (true, 'm') => esc = false,
            (true, _) => {}
        }
    }
    out
}

/// B, having won the lease, serving as the leader. Unix re-execs in place
/// (same pid, same pipes); elsewhere B exits FENCED_EXIT (75) for its
/// supervisor (ha::reexec) — `restart` is that supervisor.
fn promoted(b: &mut Mcp, log: &mut mpsc::Receiver<String>, restart: impl FnOnce() -> Mcp) {
    if cfg!(unix) {
        let _ = restart;
    } else {
        assert_eq!(b.child.wait().unwrap().code(), Some(75), "promotion exit");
        *b = restart();
        *log = b.log.take().unwrap();
    }
    wait_line(log, "aikoql-mcp ready");
}

/// The first line containing `needle`, or a panic after 30 s.
fn wait_line(rx: &mpsc::Receiver<String>, needle: &str) -> String {
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("no log line containing {needle:?}"));
        assert!(!line.contains("follow stopped"), "follow failed: {line}");
        if line.contains(needle) {
            return line;
        }
    }
}

/// A child killed when dropped — a failing test must not leak it.
struct Proc(Child);

impl std::ops::Deref for Proc {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Proc {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `follow` as a child; its stderr lines arrive on the channel.
fn follow(standby: &Path, addr: &str) -> (Proc, mpsc::Receiver<String>) {
    let mut child = Command::new(bin())
        .arg("follow")
        .arg(standby)
        .args(["--leader", addr])
        .env("AIKOQL_REPLICATION_TOKEN", "repl-secret")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn follow");
    let rx = lines(child.stderr.take().unwrap());
    (Proc(child), rx)
}

fn wait_caught_up(rx: &mpsc::Receiver<String>) {
    wait_line(rx, "standby caught up");
}

/// `replayed=N` from the promoted node's maintainer start line.
fn replayed(line: &str) -> u64 {
    let at = line.find("replayed=").expect("replayed= field") + "replayed=".len();
    line[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn leader_dies_standby_is_promoted_with_every_object() {
    let (ldir, sdir) = (tmp("leader"), tmp("standby"));
    let addr = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &addr,
            "--tcp-token",
            "repl-secret::admin",
        ],
    );
    let mut koids: Vec<String> = (0..20).map(|i| leader.remember(i)).collect();

    let (mut f, rx) = follow(&sdir, &addr);
    wait_caught_up(&rx);
    koids.extend((20..40).map(|i| leader.remember(i))); // live while streaming
    wait_caught_up(&rx);

    drop(leader); // the leader dies
    let _ = f.kill(); // the operator stops following before promoting
    let _ = f.wait();

    let mut promoted = Mcp::start(&sdir, &[]);
    // R4: promotion takes the next term
    assert_eq!(
        std::fs::read_to_string(sdir.join("REPL-TERM")).unwrap(),
        "1 leader\n"
    );
    for (i, koid) in koids.iter().enumerate() {
        let got = promoted.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    let fresh = promoted.remember(99);
    assert!(
        !koids.contains(&fresh),
        "the promoted node re-issued a KOID"
    );
}

/// AK-5: revoking a standby's token ends the stream the leader is already sending it (the whole database, in plaintext, must not keep flowing to a
/// token the operator removed). The leader re-reads its token file while it runs.
#[test]
fn a_revoked_standby_token_stops_the_stream() {
    let (ldir, sdir) = (tmp("revoke-leader"), tmp("revoke-standby"));
    let home = std::env::temp_dir().join(format!("repl-e2e-revoke-tokens-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let file = home.join("tokens");
    std::fs::write(&file, "repl-secret::admin\n").unwrap();
    let addr = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start_env(
        &ldir,
        &["--replicate-listen", &addr],
        false,
        &[(
            "AIKOQL_TCP_TOKEN_FILE".to_string(),
            file.to_str().unwrap().to_string(),
        )],
    );
    let mut koids: Vec<String> = (0..5).map(|i| leader.remember(i)).collect();
    let (_f, rx) = follow(&sdir, &addr);
    wait_caught_up(&rx);
    koids.push(leader.remember(5));
    wait_caught_up(&rx); // the stream is live and flowing

    // the operator removes the standby's token
    std::fs::write(&file, "someone-else::admin\n").unwrap();
    std::thread::sleep(Duration::from_millis(4500)); // two polls of the token file
    for i in 6..9 {
        leader.remember(i);
    }
    // the standby must not report catching up with the writes made after the revocation
    let mut refused = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(line) => {
                refused |= line.contains("replication refused");
                assert!(
                    !line.contains("standby caught up"),
                    "a standby whose token was revoked still received the leader's writes: {line}"
                );
            }
            Err(_) => break,
        }
    }
    assert!(
        refused,
        "the leader never told the standby its token was refused"
    );
    let _ = koids;
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn replicate_listen_without_a_token_refuses_to_serve() {
    let out = Command::new(bin())
        .args(["--replicate-listen", "127.0.0.1:0"])
        .arg(tmp("no-token"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--tcp-token"));
}

#[test]
fn replicate_listen_rejects_a_non_loopback_bind() {
    let out = Command::new(bin())
        .args([
            "--replicate-listen",
            "0.0.0.0:7071",
            "--tcp-token",
            "t::admin",
        ])
        .arg(tmp("public"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// R3b — fast failover: the leader checkpoints its indexes on a timer and
/// ships each checkpoint down the stream, so the promoted node resumes
/// them and replays only the journal tail — not the whole history.
#[test]
fn promotion_resumes_indexes_from_the_shipped_checkpoint() {
    let (ldir, sdir) = (tmp("ckpt-leader"), tmp("ckpt-standby"));
    let addr = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &addr,
            "--tcp-token",
            "repl-secret::admin",
            "--index-checkpoint-secs",
            "1",
        ],
    );
    let history = 150;
    let mut koids: Vec<String> = (0..history).map(|i| leader.remember(i)).collect();
    let (mut f, rx) = follow(&sdir, &addr);
    // a shipped checkpoint that covers the history (an early periodic one
    // may predate the writes; the next one, with a moved water, ships too)
    loop {
        let line = wait_line(&rx, "standby index checkpoint at water");
        let water: u64 = line.rsplit(' ').next().unwrap().parse().unwrap();
        if water >= history as u64 {
            break;
        }
    }
    // the tail, written while the standby is away: a live follower may still
    // print a "caught up" from before it (once per catch-up, and the heartbeat
    // can trail), but a fresh follower's first one covers it
    let _ = f.kill();
    let _ = f.wait();
    koids.extend((history..history + 5).map(|i| leader.remember(i)));
    let (mut f, rx) = follow(&sdir, &addr);
    wait_caught_up(&rx);
    drop(leader);
    let _ = f.kill();
    let _ = f.wait();

    let mut promoted = Mcp::start_logged(&sdir, &[]);
    let log = promoted.log.take().unwrap();
    let line = wait_line(&log, "index maintainer");
    assert!(
        line.contains("resumed from checkpoint"),
        "the promoted node rebuilt its indexes from scratch: {line}"
    );
    let n = replayed(&line);
    eprintln!("R3b metric: promotion replayed {n} journal events (history {history} + tail 5)");
    assert!(
        n < history as u64 / 2,
        "replayed {n} events at promotion — the whole history, not the tail"
    );
    for (i, koid) in koids.iter().enumerate() {
        let got = promoted.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
}

/// R4 — a node fenced by a newer term stays fenced across a restart: it
/// serves reads but refuses every write until it rejoins as a follower.
#[test]
fn a_fenced_node_refuses_writes_after_a_restart() {
    let dir = tmp("fenced");
    let mut m = Mcp::start(&dir, &[]);
    let koid = m.remember(1);
    drop(m);
    std::fs::write(dir.join("REPL-TERM"), "4 fenced\n").unwrap();
    std::fs::write(dir.join("REPL-LEADER"), "10.0.0.9:7070\n").unwrap();
    let mut m = Mcp::start(&dir, &[]);
    assert_eq!(
        m.tool("get", json!({"subject": "admin", "koid": koid}))["properties"]["n"],
        json!(1)
    );
    let res = m.request(
        "tools/call",
        json!({"name": "remember", "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 2}}}),
    );
    assert_eq!(
        res["isError"],
        json!(true),
        "a fenced node took a write: {res}"
    );
    // R4d: machine-readable, with the newer leader's client address
    let err: J = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], json!("NOT_LEADER"), "{err}");
    // every SDK reads a failure as typed only inside the {ok:false,error} envelope (SDK-03)
    assert_eq!(err["ok"], json!(false), "{err}");
    assert_eq!(err["error"]["leader"], json!("10.0.0.9:7070"), "{err}");
}

/// R4d — `--advertise` is the client address a leader hands its standbys
/// (and they hand a deposed leader, for its NOT_LEADER hint).
#[test]
fn a_leader_records_its_advertised_address() {
    let dir = tmp("advertise");
    let addr = format!("127.0.0.1:{}", free_port());
    let _m = Mcp::start(
        &dir,
        &[
            "--replicate-listen",
            &addr,
            "--tcp-token",
            "repl-secret::admin",
            "--advertise",
            "db1.internal:7070",
        ],
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("REPL-LEADER")).unwrap(),
        "db1.internal:7070\n"
    );
}

/// R4b — `--replicate-sync-ms`: a client write is acked only once a
/// standby holds it; with none connected it fails after the timeout.
#[test]
fn a_sync_leader_acks_writes_only_once_a_standby_holds_them() {
    let (ldir, sdir) = (tmp("sync-leader"), tmp("sync-standby"));
    let addr = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &addr,
            "--tcp-token",
            "repl-secret::admin",
            "--replicate-sync-ms",
            "300",
        ],
    );
    let res = leader.request(
        "tools/call",
        json!({"name": "remember", "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 0}}}),
    );
    assert_eq!(res["isError"], json!(true), "acked with no standby: {res}");
    assert!(res.to_string().contains("not replicated"), "{res}");

    let (mut f, rx) = follow(&sdir, &addr);
    wait_caught_up(&rx);
    leader.remember(1);
    let _ = f.kill(); // a bound `_f` would leak the child past the test
    let _ = f.wait();
}

/// R4c — the old leader comes back and simply follows the promoted
/// standby: its unreplicated tail is detected and replaced by the new
/// leader's history (snapshot over the stream), no operator step.
#[test]
fn a_diverged_old_leader_rejoins_the_promoted_standby_by_itself() {
    let (adir, bdir) = (tmp("rejoin-a"), tmp("rejoin-b"));
    let (addr_a, addr_b) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let tok = ["--tcp-token", "repl-secret::admin"];
    let mut a = Mcp::start(
        &adir,
        &[&["--replicate-listen", &addr_a][..], &tok].concat(),
    );
    let mut kept: Vec<String> = (0..10).map(|i| a.remember(i)).collect();
    let (mut f, rx) = follow(&bdir, &addr_a);
    wait_caught_up(&rx);
    let _ = f.kill();
    let _ = f.wait();
    let lost = a.remember(100); // B never sees it
    drop(a);

    let mut b = Mcp::start(
        &bdir,
        &[&["--replicate-listen", &addr_b][..], &tok].concat(),
    );
    kept.push(b.remember(10));
    let (mut f, rx) = follow(&adir, &addr_b);
    wait_line(&rx, "re-bootstrapped");
    wait_caught_up(&rx);
    let _ = f.kill();
    let _ = f.wait();
    drop(b);

    let mut a = Mcp::start(&adir, &[]);
    for (i, koid) in kept.iter().enumerate() {
        let got = a.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    let res = a.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": lost}}),
    );
    assert_eq!(
        res["isError"],
        json!(true),
        "the diverged write survived: {res}"
    );
}

fn ha_args(lease: &Path, node: &str, repl: &str) -> Vec<String> {
    [
        "--ha-lease",
        lease.to_str().unwrap(),
        "--ha-node",
        node,
        "--ha-ttl-ms",
        // headroom: under the parallel suite a starved renewal must not
        // look like a dead leader (1.5 s flaked once in six runs)
        "3000",
        "--replicate-listen",
        repl,
        "--tcp-token",
        "repl-secret::admin",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// R5a — automatic failover: A wins the lease and leads, B follows it
/// in-process; A crashes, B sees the lease go stale for a TTL, wins it
/// with the next term and promotes itself — no operator. Standby reads:
/// before the failover B already answers reads and refuses writes with
/// A's address; it promotes by re-executing itself (a fresh MCP session).
#[test]
fn ha_standby_takes_over_when_the_leader_dies() {
    let (adir, bdir) = (tmp("ha-a"), tmp("ha-b"));
    let lease = tmp("ha-lease").join("lease.json");
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let a_args = [
        ha_args(&lease, "a", &ra),
        vec!["--advertise".into(), "a.internal:7070".into()],
    ]
    .concat();
    let mut a = Mcp::start(&adir, &strs(&a_args));
    let koids: Vec<String> = (0..10).map(|i| a.remember(i)).collect();
    let b_args = ha_args(&lease, "b", &rb);
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let mut log = b.log.take().unwrap();
    wait_line(&log, "standby caught up");

    // standby reads: B serves before any failover...
    b.init();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let res = b.request(
            "tools/call",
            json!({"name": "get", "arguments": {"subject": "admin", "koid": koids[9]}}),
        );
        if res["isError"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the HA standby never served a read: {res}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // ...and refuses writes, naming the leader
    let res = b.request(
        "tools/call",
        json!({"name": "remember", "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 0}}}),
    );
    let err: J = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], json!("NOT_LEADER"), "{err}");
    // every SDK reads a failure as typed only inside the {ok:false,error} envelope (SDK-03)
    assert_eq!(err["ok"], json!(false), "{err}");
    assert_eq!(err["error"]["leader"], json!("a.internal:7070"), "{err}");

    let t = std::time::Instant::now();
    drop(a); // a crash
             // B wins and re-executes itself as the leader: a fresh MCP session
    wait_line(&log, "won the lease");
    promoted(&mut b, &mut log, || {
        Mcp::spawn_raw(&bdir, &strs(&b_args), true)
    });
    b.init();
    eprintln!("R5a metric: failover took {:?} (ttl 3000 ms)", t.elapsed());
    for (i, koid) in koids.iter().enumerate() {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    b.remember(99);
    assert_eq!(
        std::fs::read_to_string(bdir.join("REPL-TERM")).unwrap(),
        "2 leader\n"
    );
}

/// R5a — self-fencing: a leader that finds its lease taken stops
/// writing on its own (fenced, with the new holder's address as the
/// hint) and exits for its supervisor to restart it as a standby.
#[test]
fn ha_leader_fences_itself_when_its_lease_is_taken() {
    let dir = tmp("ha-fence");
    let lease = tmp("ha-fence-lease").join("lease.json");
    let repl = format!("127.0.0.1:{}", free_port());
    let mut a = Mcp::start(&dir, &strs(&ha_args(&lease, "a", &repl)));
    a.remember(1);
    std::fs::write(
        &lease,
        r#"{"holder":"intruder","term":7,"repl":"127.0.0.1:1","client":"10.0.0.7:7070","seq":0,"beat":0}"#,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = a.child.try_wait().unwrap() {
            break st;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the leader kept its lost lease"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(75), "self-fence exit code");
    assert_eq!(
        std::fs::read_to_string(dir.join("REPL-TERM")).unwrap(),
        "1 fenced\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("REPL-LEADER")).unwrap(),
        "10.0.0.7:7070\n"
    );
}

// ---------------------------------------------------------------- R5c
// Split-brain certs. A fake S3 (conditional PUT) holds the lease; a Gate
// in front of one node's S3 endpoint cuts that node off (blackhole: the
// connection hangs, like a partition) or rejects it (403: what AWS sends a
// request signed with a skewed clock). The ordering proof uses the two
// nodes' log timestamps — one machine, one clock: the old leader logs
// "fenced" after its fence took effect, the standby logs "taking over"
// before its CAS, so fenced < taking-over proves the writers never overlap.

#[derive(Default)]
struct S3Object {
    body: Option<(Vec<u8>, u64)>,
    next: u64,
}

/// One HTTP/1.1 request off a connection: (method, headers, body).
fn read_http(
    conn: &std::net::TcpStream,
) -> Option<(String, std::collections::HashMap<String, String>, Vec<u8>)> {
    use std::io::Read;
    let mut r = BufReader::new(conn);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let method = line.split_whitespace().next()?.to_string();
    let mut headers = std::collections::HashMap::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    Some((method, headers, body))
}

fn http_reply(mut conn: &std::net::TcpStream, status: &str, etag: Option<String>, body: &[u8]) {
    let etag = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status}\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(head.as_bytes());
    let _ = conn.write_all(body);
}

/// A fake S3 with conditional PUT (If-None-Match: * / If-Match → 412).
fn fake_s3() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let state = std::sync::Arc::new(std::sync::Mutex::new(S3Object::default()));
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let state = state.clone();
            std::thread::spawn(move || {
                let Some((method, headers, body)) = read_http(&conn) else {
                    return;
                };
                let mut s = state.lock().unwrap();
                let etag = |n: u64| format!("\"v{n}\"");
                if method == "GET" {
                    match &s.body {
                        Some((b, n)) => http_reply(&conn, "200 OK", Some(etag(*n)), b),
                        None => http_reply(&conn, "404 Not Found", None, b"<Error/>"),
                    }
                    return;
                }
                let current = s.body.as_ref().map(|(_, n)| etag(*n));
                let ok = match (headers.get("if-none-match"), headers.get("if-match")) {
                    (Some(_), _) => current.is_none(),
                    (_, Some(m)) => current.as_deref() == Some(m.as_str()),
                    _ => true,
                };
                if ok {
                    s.next += 1;
                    let n = s.next;
                    s.body = Some((body, n));
                    http_reply(&conn, "200 OK", Some(etag(n)), b"");
                } else {
                    http_reply(&conn, "412 Precondition Failed", None, b"<Error/>");
                }
            });
        }
    });
    endpoint
}

const GATE_OPEN: u8 = 0;
const GATE_BLACKHOLE: u8 = 1;
const GATE_REJECT: u8 = 2;

/// A switchable forwarder in front of one node's S3 endpoint.
struct Gate {
    endpoint: String,
    mode: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl Gate {
    fn start(target: &str) -> Self {
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(GATE_OPEN));
        let (m, target) = (
            mode.clone(),
            target.trim_start_matches("http://").to_string(),
        );
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let (m, target) = (m.clone(), target.clone());
                std::thread::spawn(move || match m.load(Ordering::SeqCst) {
                    GATE_OPEN => {
                        let Ok(up) = std::net::TcpStream::connect(&target) else {
                            return;
                        };
                        let (mut c1, mut u1) = (conn.try_clone().unwrap(), up.try_clone().unwrap());
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut c1, &mut u1);
                        });
                        let (mut u2, mut c2) = (up, conn);
                        let _ = std::io::copy(&mut u2, &mut c2);
                        let _ = c2.shutdown(std::net::Shutdown::Both);
                    }
                    GATE_BLACKHOLE => {
                        // hold the connection, answer nothing, until reopened
                        while m.load(Ordering::SeqCst) == GATE_BLACKHOLE {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    _ => {
                        let _ = read_http(&conn);
                        http_reply(
                            &conn,
                            "403 Forbidden",
                            None,
                            b"<Error><Code>RequestTimeTooSkewed</Code></Error>",
                        );
                    }
                });
            }
        });
        Gate { endpoint, mode }
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, std::sync::atomic::Ordering::SeqCst);
    }
}

fn s3_env(endpoint: &str) -> Vec<(String, String)> {
    [
        ("AWS_ACCESS_KEY_ID", "AKIDTEST"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
        ("AWS_REGION", "us-east-1"),
        ("AIKOQL_S3_ENDPOINT", endpoint),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// A node's HA args on the S3 lease, with synchronous acks (R4b) so every
/// acked write is on the standby.
fn s3_node(node: &str, repl: &str) -> Vec<String> {
    let mut args = ha_args(Path::new("s3://ha-bucket/lease.json"), node, repl);
    args.extend(["--replicate-sync-ms".to_string(), "3000".to_string()]);
    args
}

/// The first log line containing `needle`, and its timestamp (the
/// line's first token, RFC 3339 UTC — comparable as text).
fn stamped(rx: &mpsc::Receiver<String>, needle: &str) -> String {
    let line = wait_line(rx, needle);
    line.split_whitespace().next().unwrap().to_string()
}

/// R5c — partition the leader from the lease store. It must fence
/// itself before the standby takes over (one writer per term), and
/// every write it acked — before or during the partition — must be on
/// the new leader.
#[test]
fn split_brain_a_leader_cut_off_from_its_lease_fences_before_the_standby_takes_over() {
    let s3 = fake_s3();
    let gate = Gate::start(&s3);
    let (adir, bdir) = (tmp("sb-a"), tmp("sb-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let mut a = Mcp::start_env(
        &adir,
        &strs(&s3_node("a", &ra)),
        true,
        &s3_env(&gate.endpoint),
    );
    let alog = a.log.take().unwrap();
    let mut b = Mcp::spawn_env(&bdir, &strs(&s3_node("b", &rb)), true, &s3_env(&s3));
    let mut blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    let mut acked: Vec<(usize, String)> = (0..5).map(|i| (i, a.remember(i))).collect();

    gate.set(GATE_BLACKHOLE); // the partition
    let cut = std::time::Instant::now();
    let mut i = 100;
    while a.child.try_wait().unwrap().is_none() {
        assert!(
            cut.elapsed() < Duration::from_secs(20),
            "the cut-off leader never fenced"
        );
        if let Some(k) = a.try_remember(i) {
            acked.push((i, k));
        }
        i += 1;
    }
    assert_eq!(
        a.child.wait().unwrap().code(),
        Some(75),
        "self-fence exit code"
    );
    let fenced = stamped(&alog, "fenced; exiting");
    let taking_over = stamped(&blog, "taking over");
    promoted(&mut b, &mut blog, || {
        Mcp::spawn_env(&bdir, &strs(&s3_node("b", &rb)), true, &s3_env(&s3))
    });
    assert!(
        fenced < taking_over,
        "two writers: the standby began taking over at {taking_over}, the old leader fenced at {fenced}"
    );
    eprintln!(
        "R5c metric: fenced at {fenced}, standby took over at {taking_over} ({} writes acked)",
        acked.len()
    );
    b.init();
    for (n, koid) in &acked {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(n), "acked write {koid} lost");
    }
    assert_eq!(
        std::fs::read_to_string(adir.join("REPL-TERM")).unwrap(),
        "1 fenced\n"
    );
    assert_eq!(
        std::fs::read_to_string(bdir.join("REPL-TERM")).unwrap(),
        "2 leader\n"
    );
}

/// R5c — kill the leader mid-write (a request in flight, SIGKILL): every
/// write it acked is on the promoted standby.
#[test]
fn split_brain_a_leader_killed_mid_write_loses_no_acked_write() {
    let lease = tmp("sb-kill-lease").join("lease.json");
    let (adir, bdir) = (tmp("sb-kill-a"), tmp("sb-kill-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let sync = ["--replicate-sync-ms".to_string(), "3000".to_string()];
    let mut a = Mcp::start(
        &adir,
        &strs(&[ha_args(&lease, "a", &ra), sync.to_vec()].concat()),
    );
    let b_args = [ha_args(&lease, "b", &rb), sync.to_vec()].concat();
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let mut blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    let acked: Vec<String> = (0..30).map(|i| a.remember(i)).collect();
    // one more write in flight, then the crash
    writeln!(
        a.stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 9999, "method": "tools/call", "params": {"name": "remember",
            "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 9999}}}})
    )
    .unwrap();
    a.stdin.flush().unwrap();
    let _ = a.child.kill();
    let _ = a.child.wait();
    wait_line(&blog, "won the lease");
    promoted(&mut b, &mut blog, || {
        Mcp::spawn_raw(&bdir, &strs(&b_args), true)
    });
    b.init();
    for (i, koid) in acked.iter().enumerate() {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "acked write {koid} lost");
    }
    assert_eq!(
        std::fs::read_to_string(bdir.join("REPL-TERM")).unwrap(),
        "2 leader\n"
    );
}

/// A network client that knows both nodes: it sends to one, and on a refused connection or an error it moves to the
/// other node (opening a new MCP session there) and retries, until a deadline. What a client of an HA pair does.
struct HaClient {
    ports: [u16; 2],
    at: usize,
    sid: Option<String>,
    n: u64,
}

impl HaClient {
    fn post(port: u16, sid: Option<&str>, body: &J) -> Option<(J, Option<String>)> {
        let body = body.to_string();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
        let mut req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json, text/event-stream\r\n\
             Content-Type: application/json\r\nAuthorization: Bearer repl-secret\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(sid) = sid {
            req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).ok()?;
        s.write_all(body.as_bytes()).ok()?;
        let mut raw = String::new();
        let _ = std::io::Read::read_to_string(&mut s, &mut raw);
        let (head, payload) = raw.split_once("\r\n\r\n")?;
        let sid = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("mcp-session-id"))
            .map(|(_, v)| v.trim().to_string());
        Some((serde_json::from_str(payload).ok()?, sid))
    }

    /// A tool call that succeeds on whichever node serves it, moving between the two until `deadline`.
    fn call(&mut self, tool: &str, args: J, deadline: std::time::Instant) -> J {
        loop {
            let port = self.ports[self.at];
            if self.sid.is_none() {
                let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
                    "capabilities": {}, "clientInfo": {"name": "ha-client", "version": "0"}}});
                self.sid = Self::post(port, None, &init).and_then(|(_, sid)| sid);
            }
            self.n += 1;
            let req = json!({"jsonrpc": "2.0", "id": self.n, "method": "tools/call", "params": {"name": tool, "arguments": args}});
            let answer = self
                .sid
                .clone()
                .and_then(|sid| Self::post(port, Some(&sid), &req));
            if let Some((r, _)) = answer {
                if r["result"]["isError"] == json!(false) {
                    let text = r["result"]["content"][0]["text"].as_str().unwrap_or("{}");
                    return serde_json::from_str(text).unwrap_or(json!({}));
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no node served {tool}"
            );
            // refused, down, or not the leader: the other node, a new session
            self.at = 1 - self.at;
            self.sid = None;
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Acceptance test 4 (CRM-MULTI-TENANT.md): killing the leader promotes the standby with every acknowledged write
/// (synchronous replication), and a network client reconnects: it reads every write back from the new leader, and once
/// the old leader has rejoined as a standby it writes again.
#[test]
fn killing_the_leader_keeps_every_acked_write_and_the_client_reconnects() {
    let lease = tmp("acc4-lease").join("lease.json");
    let (adir, bdir) = (tmp("acc4-a"), tmp("acc4-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (pa, pb) = (free_port(), free_port());
    let sync = ["--replicate-sync-ms".to_string(), "3000".to_string()];
    let a_args = [
        ha_args(&lease, "a", &ra),
        sync.to_vec(),
        vec!["--metrics-addr".into(), format!("127.0.0.1:{pa}")],
    ]
    .concat();
    let b_args = [
        ha_args(&lease, "b", &rb),
        sync.to_vec(),
        vec!["--metrics-addr".into(), format!("127.0.0.1:{pb}")],
    ]
    .concat();
    // HTTP only: with --metrics-addr the node serves MCP over HTTP, not on stdin
    let mut a = Mcp::spawn_raw(&adir, &strs(&a_args), true);
    let alog = a.log.take().unwrap();
    wait_line(&alog, "metrics HTTP server listening");
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");

    let mut client = HaClient {
        ports: [pa, pb],
        at: 0,
        sid: None,
        n: 0,
    };
    let soon = || std::time::Instant::now() + Duration::from_secs(60);
    let acked: Vec<String> = (0..30)
        .map(|i| {
            client.call(
                "remember",
                json!({"subject": "admin", "type_name": "note", "properties": {"n": i}}),
                soon(),
            )["koid"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let _ = a.child.kill();
    let _ = a.child.wait();
    wait_line(&blog, "won the lease");
    // elsewhere promotion exits for a restart (unix re-executes in place); kept alive to the end of the test
    let _restarted = (!cfg!(unix)).then(|| {
        assert_eq!(b.child.wait().unwrap().code(), Some(75), "promotion exit");
        Mcp::spawn_raw(&bdir, &strs(&b_args), true)
    });
    // every acked write, read through the client after it reconnected
    for (i, koid) in acked.iter().enumerate() {
        let got = client.call("get", json!({"subject": "admin", "koid": koid}), soon());
        assert_eq!(
            got["properties"]["n"],
            json!(i),
            "acked write {koid} lost in the failover"
        );
    }
    assert_eq!(
        client.ports[client.at], pb,
        "the client is on the promoted node"
    );

    // a sync leader takes writes once a standby is back: the old leader rejoins as one
    let _old = Mcp::spawn_raw(&adir, &strs(&a_args), true);
    let after = client.call(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 99}}),
        soon(),
    );
    let koid = after["koid"]
        .as_str()
        .expect("a write after the failover")
        .to_string();
    assert_eq!(
        client.call("get", json!({"subject": "admin", "koid": koid}), soon())["properties"]["n"],
        json!(99)
    );
}

/// AK-8 — one trial: a leader acks `burst` writes, is killed, and the standby takes over. Returns how many acked writes the new leader lacks and how long
/// the cluster was unavailable (the kill until the new leader answered `initialize`; a sync leader then refuses writes until a standby rejoins).
fn failover_trial(tag: &str, sync: bool, burst: usize) -> (usize, u128) {
    let lease = tmp(&format!("m-{tag}-lease")).join("lease.json");
    let (adir, bdir) = (tmp(&format!("m-{tag}-a")), tmp(&format!("m-{tag}-b")));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let extra: Vec<String> = if sync {
        vec!["--replicate-sync-ms".into(), "3000".into()]
    } else {
        vec![]
    };
    let mut a = Mcp::start(
        &adir,
        &strs(&[ha_args(&lease, "a", &ra), extra.clone()].concat()),
    );
    let b_args = [ha_args(&lease, "b", &rb), extra].concat();
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let mut blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    let acked: Vec<String> = (0..burst).map(|i| a.remember(i)).collect();
    let t0 = std::time::Instant::now();
    let _ = a.child.kill();
    let _ = a.child.wait();
    wait_line(&blog, "won the lease");
    promoted(&mut b, &mut blog, || {
        Mcp::spawn_raw(&bdir, &strs(&b_args), true)
    });
    b.init();
    let interruption = t0.elapsed().as_millis();
    let lost = acked
        .iter()
        .filter(|k| {
            b.request(
                "tools/call",
                json!({"name": "get", "arguments": {"subject": "admin", "koid": k}}),
            )["isError"]
                != json!(false)
        })
        .count();
    (lost, interruption)
}

/// AK-8 measurement, not a regression test: `cargo test --test replication_failover measure_failover -- --ignored --nocapture`. Writes the table to `$AIKOQL_FAILOVER_OUT` when set.
#[test]
#[ignore]
fn measure_failover_loss_and_interruption() {
    let (trials, burst) = (5, 200);
    let mut out = format!("failover on one machine, lease TTL 3 s, {trials} trials each, leader killed (SIGKILL) right after {burst} acked writes\n");
    for (name, sync) in [
        ("async (default)", false),
        ("sync (--replicate-sync-ms 3000)", true),
    ] {
        let runs: Vec<(usize, u128)> = (0..trials)
            .map(|i| failover_trial(&format!("{}{i}", sync as u8), sync, burst))
            .collect();
        let lost: Vec<usize> = runs.iter().map(|r| r.0).collect();
        let mut ms: Vec<u128> = runs.iter().map(|r| r.1).collect();
        ms.sort();
        out += &format!("{name:34} acked writes missing per trial {lost:?}; no leader for {} ms (median), {} ms (max)\n", ms[trials / 2], ms[trials - 1]);
        if sync {
            assert!(
                lost.iter().all(|l| *l == 0),
                "a sync leader lost an acked write: {lost:?}"
            );
        }
    }
    out += "after the failover a sync leader has no standby, so its writes fail (\"no standby acked seq N within 3000 ms\") until one rejoins; an async leader accepts writes at once\n";
    eprintln!("{out}");
    if let Ok(path) = std::env::var("AIKOQL_FAILOVER_OUT") {
        std::fs::write(path, out).unwrap();
    }
}

/// R5c — a skewed clock: AWS rejects a request whose SigV4 date is too
/// far off (403 RequestTimeTooSkewed). The agent never compares wall
/// clocks, so skew can only surface as a store that refuses the leader —
/// and a refused leader fences itself, fail-safe.
#[test]
fn split_brain_a_leader_whose_store_rejects_it_fences_itself() {
    let s3 = fake_s3();
    let gate = Gate::start(&s3);
    let dir = tmp("sb-skew");
    let repl = format!("127.0.0.1:{}", free_port());
    // no standby here, so no synchronous acks
    let args = ha_args(Path::new("s3://ha-bucket/lease.json"), "a", &repl);
    let mut a = Mcp::start_env(&dir, &strs(&args), false, &s3_env(&gate.endpoint));
    a.remember(1);
    gate.set(GATE_REJECT);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = a.child.try_wait().unwrap() {
            break st;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a rejected leader kept writing"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(75));
    assert_eq!(
        std::fs::read_to_string(dir.join("REPL-TERM")).unwrap(),
        "1 fenced\n"
    );
}

/// R3c — with TLS a leader may bind a non-loopback address (the stream
/// is encrypted and the standby verifies the leader's certificate); a
/// standby trusting the CA follows it.
#[test]
fn replicate_listen_over_tls_accepts_a_non_loopback_bind() {
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
    let (ldir, sdir) = (tmp("tls-leader"), tmp("tls-standby"));
    let port = free_port();
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &format!("0.0.0.0:{port}"),
            "--replicate-tls-cert",
            fx.join("server.pem").to_str().unwrap(),
            "--replicate-tls-key",
            fx.join("server.key").to_str().unwrap(),
            "--tcp-token",
            "repl-secret::admin",
        ],
    );
    let koids: Vec<String> = (0..10).map(|i| leader.remember(i)).collect();
    let mut child = Command::new(bin())
        .arg("follow")
        .arg(&sdir)
        .args(["--leader", &format!("127.0.0.1:{port}")])
        .args(["--tls-ca", fx.join("ca.pem").to_str().unwrap()])
        .env("AIKOQL_REPLICATION_TOKEN", "repl-secret")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let rx = lines(child.stderr.take().unwrap());
    wait_caught_up(&rx);
    let _ = child.kill();
    let _ = child.wait();
    drop(leader);
    let mut promoted = Mcp::start(&sdir, &[]);
    for (i, koid) in koids.iter().enumerate() {
        let got = promoted.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
}

/// R3c-2 — the leader's /metrics scrape carries the replication series:
/// a following standby shows up with its lag, which drains to 0.
#[test]
fn the_leader_scrape_carries_replication_lag() {
    let (ldir, sdir) = (tmp("lag-leader"), tmp("lag-standby"));
    let (repl, metrics) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    // metrics-only serve reads no stdin (S-12): no client writes — the
    // kernel's open-time records are the history the standby follows
    let _leader = Mcp::spawn_raw(
        &ldir,
        &[
            "--replicate-listen",
            &repl,
            "--metrics-addr",
            &metrics,
            "--tcp-token",
            "repl-secret::admin",
        ],
        false,
    );
    let (mut f, rx) = follow(&sdir, &repl);
    wait_caught_up(&rx);
    let scrape = || {
        let mut s = std::net::TcpStream::connect(&metrics).unwrap();
        write!(
            s,
            "GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        // the server may keep the connection open: read until it pauses
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = std::io::Read::read(&mut s, &mut chunk) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&out);
            if let Some(at) = text.find("\r\n\r\n") {
                let len = text[..at]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse::<usize>().ok());
                if len.is_some_and(|len| out.len() >= at + 4 + len) {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let m = scrape();
        if m.contains("aikoql_replication_standbys 1")
            && m.contains("_lag_frames{")
            && m.contains("\"} 0\n")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no replication lag series:\n{m}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = f.kill();
    let _ = f.wait();
}

/// R6 — the continuous archive and point-in-time restore through the
/// binary: a leader archives (base snapshot + log batches) while it
/// writes; it dies; `pitr` restores the latest state, and a restore until
/// an instant between two write bursts holds the first and not the second.
#[test]
fn pitr_restores_the_archive_to_the_latest_and_to_a_point_in_time() {
    let (ldir, store) = (tmp("pitr-leader"), tmp("pitr-archive"));
    let mut leader = Mcp::start_logged(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
        ],
    );
    let log = leader.log.take().unwrap();
    let first: Vec<String> = (0..10).map(|i| leader.remember(i)).collect();
    // wait for the archive to cover the first burst
    // a burst is archived once the archiver goes quiet: it passes every
    // 200 ms and logs whenever it uploads, so a second with no new
    // "log up to seq" line means everything committed is up. (A seq is a
    // storage frame number, not an object count — never compare the two.)
    let covered = |log: &mpsc::Receiver<String>, _burst: usize| {
        wait_line(log, "archive: log up to seq");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut quiet_since = std::time::Instant::now();
        while quiet_since.elapsed() < Duration::from_secs(1) {
            assert!(
                std::time::Instant::now() < deadline,
                "the archive never settled"
            );
            if let Ok(line) = log.recv_timeout(Duration::from_millis(100)) {
                if line.contains("archive: log up to seq") {
                    quiet_since = std::time::Instant::now();
                }
            }
        }
    };
    covered(&log, 10);
    std::thread::sleep(Duration::from_millis(300));
    let boundary = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .to_string();
    std::thread::sleep(Duration::from_millis(300));
    let second: Vec<String> = (10..20).map(|i| leader.remember(i)).collect();
    covered(&log, 20);
    drop(leader);

    let pitr = |to: &Path, until: &[&str]| {
        let out = Command::new(bin())
            .arg("pitr")
            .args([
                "--archive",
                store.to_str().unwrap(),
                "--to",
                to.to_str().unwrap(),
            ])
            .args(until)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "pitr failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let latest = tmp("pitr-latest");
    pitr(&latest, &[]);
    let mut m = Mcp::start(&latest, &[]);
    for (i, koid) in first.iter().chain(&second).enumerate() {
        let got = m.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    drop(m);

    let earlier = tmp("pitr-earlier");
    pitr(&earlier, &["--until-ms", &boundary]);
    let mut m = Mcp::start(&earlier, &[]);
    for (i, koid) in first.iter().enumerate() {
        let got = m.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    let res = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": second[0]}}),
    );
    assert_eq!(
        res["isError"],
        json!(true),
        "a write after the instant survived: {res}"
    );
}

/// Standby reads — `serve --follow LEADER` is a read replica: it applies
/// the leader's log into its own directory while serving reads (which
/// converge on the leader's writes), and refuses writes with NOT_LEADER
/// and the leader's client address.
#[test]
fn a_read_replica_serves_converging_reads_and_refuses_writes() {
    let (ldir, sdir) = (tmp("replica-leader"), tmp("replica"));
    let repl = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &repl,
            "--tcp-token",
            "repl-secret::admin",
            "--advertise",
            "db1.internal:7070",
        ],
    );
    let first = leader.remember(1);
    let env = [(
        "AIKOQL_REPLICATION_TOKEN".to_string(),
        "repl-secret".to_string(),
    )];
    let mut replica = Mcp::start_env(&sdir, &["--follow", &repl], false, &env);
    let mut read = |m: &mut Mcp, koid: &str| -> Option<J> {
        let res = m.request(
            "tools/call",
            json!({"name": "get", "arguments": {"subject": "admin", "koid": koid}}),
        );
        if res["isError"] == json!(false) {
            serde_json::from_str(res["content"][0]["text"].as_str()?).ok()
        } else {
            None
        }
    };
    let converge = |m: &mut Mcp, koid: &str, read: &mut dyn FnMut(&mut Mcp, &str) -> Option<J>| {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(ko) = read(m, koid) {
                return ko;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the replica never served {koid}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    assert_eq!(
        converge(&mut replica, &first, &mut read)["properties"]["n"],
        json!(1)
    );
    let second = leader.remember(2); // written while the replica serves
    assert_eq!(
        converge(&mut replica, &second, &mut read)["properties"]["n"],
        json!(2)
    );

    // queries and text search follow too: the type index (storage) and the
    // text index, which the replica's maintainer feeds from caught-up events
    let zebra = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"text": "a zebra crossing"}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let q = replica.request("tools/call", json!({"name": "aikoql", "arguments": {"subject": "admin", "query": "MATCH note RETURN *"}}));
        let s = replica.request("tools/call", json!({"name": "find_similar", "arguments": {"subject": "admin", "text": "zebra", "k": 5}}));
        let (q, s) = (q.to_string(), s.to_string());
        if q.contains(&zebra) && s.contains(&zebra) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let l = leader.request(
                "tools/call",
                json!({"name": "find_similar", "arguments": {"subject": "admin", "text": "zebra", "k": 5}}),
            );
            panic!("replica query/search never saw it:\n{q}\n{s}\nleader search: {l}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let res = replica.request(
        "tools/call",
        json!({"name": "remember", "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 3}}}),
    );
    assert_eq!(res["isError"], json!(true), "a replica took a write: {res}");
    let err: J = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], json!("NOT_LEADER"), "{err}");
    // every SDK reads a failure as typed only inside the {ok:false,error} envelope (SDK-03)
    assert_eq!(err["ok"], json!(false), "{err}");
    assert_eq!(err["error"]["leader"], json!("db1.internal:7070"), "{err}");
}

/// Cascading replicas — a read replica that also serves the stream:
/// leader → R1 (`--follow` + `--replicate-listen`) → R2. A write on the
/// leader reaches R2 through R1, and R2's NOT_LEADER names the real
/// leader (the hint passes down the chain), not R1.
#[test]
fn a_replica_can_feed_another_replica() {
    let (ldir, r1dir, r2dir) = (tmp("cascade-leader"), tmp("cascade-r1"), tmp("cascade-r2"));
    let (lrepl, r1repl) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &lrepl,
            "--tcp-token",
            "repl-secret::admin",
            "--advertise",
            "db1.internal:7070",
        ],
    );
    let first = leader.remember(1);
    let env = [(
        "AIKOQL_REPLICATION_TOKEN".to_string(),
        "repl-secret".to_string(),
    )];
    let r1 = Mcp::start_env(
        &r1dir,
        &[
            "--follow",
            &lrepl,
            "--replicate-listen",
            &r1repl,
            "--tcp-token",
            "repl-secret::admin",
        ],
        false,
        &env,
    );
    let mut r2 = Mcp::start_env(&r2dir, &["--follow", &r1repl], false, &env);
    let serves = |m: &mut Mcp, koid: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let res = m.request(
                "tools/call",
                json!({"name": "get", "arguments": {"subject": "admin", "koid": koid}}),
            );
            if res["isError"] == json!(false) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{koid} never reached the replica: {res}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    serves(&mut r2, &first);
    let second = leader.remember(2); // written while the chain streams
    serves(&mut r2, &second);
    let res = r2.request(
        "tools/call",
        json!({"name": "remember", "arguments": {"subject": "admin", "type_name": "note", "properties": {"n": 3}}}),
    );
    let err: J = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], json!("NOT_LEADER"), "{err}");
    // every SDK reads a failure as typed only inside the {ok:false,error} envelope (SDK-03)
    assert_eq!(err["ok"], json!(false), "{err}");
    assert_eq!(err["error"]["leader"], json!("db1.internal:7070"), "{err}");
    drop(r1);
}

/// A real S3-compatible store (MinIO in dev/CI, `scripts/s3-it.sh`):
/// the server env for it and the bucket; None (skip) when unset.
fn real_s3_env() -> Option<(Vec<(String, String)>, String)> {
    // an S3-compatible endpoint, or AWS itself (AIKOQL_TEST_S3_AWS=1: no
    // endpoint — the servers use virtual-hosted URLs)
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let endpoint = match (env("AIKOQL_TEST_S3_AWS"), env("AIKOQL_TEST_S3_ENDPOINT")) {
        (Some(_), _) => None,
        (None, Some(e)) => Some(e),
        (None, None) => return None,
    };
    let bucket = env("AIKOQL_TEST_S3_BUCKET")?;
    let region = env("AWS_REGION")
        .or_else(|| env("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|| "us-east-1".into());
    let mut vars = vec![
        ("AWS_ACCESS_KEY_ID".to_string(), env("AWS_ACCESS_KEY_ID")?),
        (
            "AWS_SECRET_ACCESS_KEY".to_string(),
            env("AWS_SECRET_ACCESS_KEY")?,
        ),
        ("AWS_REGION".to_string(), region),
    ];
    vars.extend(endpoint.map(|e| ("AIKOQL_S3_ENDPOINT".to_string(), e)));
    vars.extend(env("AWS_SESSION_TOKEN").map(|t| ("AWS_SESSION_TOKEN".to_string(), t)));
    Some((vars, bucket))
}

/// The enterprise S3 leg end to end on a real store: the HA lease and the
/// continuous archive both live in the bucket; the leader dies, the
/// standby takes the lease over and archives its own timeline, and `pitr`
/// restores the newest state from the bucket.
#[test]
fn real_s3_ha_failover_then_pitr_from_the_bucket() {
    let Some((env, bucket)) = real_s3_env() else {
        eprintln!("skipped: no AIKOQL_TEST_S3_ENDPOINT / AIKOQL_TEST_S3_AWS");
        return;
    };
    let prefix = format!(
        "it-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (lease, archive) = (
        format!("s3://{bucket}/{prefix}/lease.json"),
        format!("s3://{bucket}/{prefix}/archive"),
    );
    let (adir, bdir) = (tmp("s3e2e-a"), tmp("s3e2e-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    // Real AWS: the production default lease (10 s → 3.3 s per S3 request).
    // ha_args' 3 s (1 s per request) is tuned for a loopback MinIO/Moto; a
    // WAN round trip to a distant region renews late and the leader
    // self-fences — safe, but not what this test certifies.
    let aws = std::env::var_os("AIKOQL_TEST_S3_AWS").is_some();
    let node = |n: &str, repl: &str| {
        let mut args = ha_args(Path::new(&lease), n, repl);
        if aws {
            let ttl = args.iter().position(|a| a == "--ha-ttl-ms").unwrap() + 1;
            args[ttl] = "10000".into();
        }
        args.extend(["--archive", &archive, "--archive-log-ms", "200"].map(String::from));
        args
    };
    let mut a = Mcp::start_env(&adir, &strs(&node("a", &ra)), false, &env);
    let mut koids: Vec<String> = (0..10).map(|i| a.remember(i)).collect();
    let mut b = Mcp::spawn_env(&bdir, &strs(&node("b", &rb)), true, &env);
    let blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    drop(a); // a crash
    wait_line(&blog, "won the lease");
    wait_line(&blog, "aikoql-mcp ready");
    b.init();
    koids.push(b.remember(10));
    for (i, koid) in koids.iter().enumerate() {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    // B archives its own timeline (term 2); wait until its last write is up
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut quiet_since = std::time::Instant::now();
    let mut uploaded = false;
    while !(uploaded && quiet_since.elapsed() >= Duration::from_secs(1)) {
        assert!(
            std::time::Instant::now() < deadline,
            "B's archive never settled"
        );
        if let Ok(line) = blog.recv_timeout(Duration::from_millis(100)) {
            if line.contains("archive: log up to seq") {
                (uploaded, quiet_since) = (true, std::time::Instant::now());
            }
        }
    }
    drop(b);

    let out = tmp("s3e2e-restored");
    let restored = Command::new(bin())
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .arg("pitr")
        .args(["--archive", &archive, "--to", out.to_str().unwrap()])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&restored.stderr);
    assert!(restored.status.success(), "pitr failed: {said}");
    assert!(
        said.contains("(term 2)"),
        "restored from the wrong timeline: {said}"
    );
    let mut m = Mcp::start(&out, &[]);
    for (i, koid) in koids.iter().enumerate() {
        let got = m.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
}

/// Archive retention end to end: `serve --archive-keep 2` prunes after
/// each snapshot (so at most 2 complete snapshots stay), and
/// `archive-prune --keep 1` trims further — the newest state still
/// restores.
#[test]
fn archive_retention_keeps_the_newest_snapshots() {
    let (ldir, store) = (tmp("keep-leader"), tmp("keep-archive"));
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
            "--archive-snapshot-secs",
            "1",
            "--archive-keep",
            "2",
        ],
    );
    let koids: Vec<String> = (0..5).map(|i| leader.remember(i)).collect();
    std::thread::sleep(Duration::from_secs(5)); // ≥ 4 snapshot periods
    drop(leader);
    let complete = || {
        let mut n = 0;
        let mut stack = vec![store.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().is_some_and(|n| n == "COMPLETE") {
                    n += 1;
                }
            }
        }
        n
    };
    let kept = complete();
    assert!(
        (1..=2).contains(&kept),
        "{kept} complete snapshots kept with --archive-keep 2"
    );
    let pruned = Command::new(bin())
        .args([
            "archive-prune",
            "--archive",
            store.to_str().unwrap(),
            "--keep",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        pruned.status.success(),
        "{}",
        String::from_utf8_lossy(&pruned.stderr)
    );
    assert_eq!(complete(), 1);
    let out = tmp("keep-restored");
    let restored = Command::new(bin())
        .args([
            "pitr",
            "--archive",
            store.to_str().unwrap(),
            "--to",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    let mut m = Mcp::start(&out, &[]);
    for (i, koid) in koids.iter().enumerate() {
        let got = m.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
}

/// Every file under `dir` that contains `needle` (bytes), as paths relative to it.
fn files_containing(dir: &Path, needle: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            {
                hits.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    hits
}

/// Wait until the server has physically purged every erase it holds (AK-7 step 2).
fn wait_purged(m: &mut Mcp) -> J {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let st = m.tool("purge_status", json!({"subject": "admin"}));
        if st["pending"] == json!(false) && st["erased"].as_u64().unwrap_or(0) > 0 {
            return st;
        }
        assert!(
            std::time::Instant::now() < until,
            "the purge never finished: {st}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// AK-7 step 2: after an erase, the record's bytes leave every file of the leader's storage directory
/// (write-ahead log and table files written before the erase), and the other records stay.
#[test]
fn an_erased_record_leaves_no_bytes_in_the_leaders_storage_files() {
    const CANARY: &str = "CANARY-purge-5d81e0";
    let ldir = tmp("purge-leader");
    let mut leader = Mcp::start(&ldir, &[]);
    let keep = leader.remember(1);
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 2, "secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    // erase another record first: its purge flushes, so the canary now sits in a table file written before its own erase
    let decoy = leader.remember(3);
    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": decoy, "mode": "erase"}),
    );
    assert!(gone.get("error").is_none(), "{gone}");
    wait_purged(&mut leader);
    let before = files_containing(&ldir, CANARY.as_bytes());
    assert!(
        before.iter().any(|f| f.ends_with(".seg")),
        "the test shows nothing unless a table file holds the canary: {before:?}"
    );

    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": canary, "mode": "erase"}),
    );
    assert!(gone.get("error").is_none(), "{gone}");
    wait_purged(&mut leader);
    let left = files_containing(&ldir, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the erased bytes are still in the leader's storage: {left:?}"
    );
    let kept = leader.tool("get", json!({"subject": "admin", "koid": keep}));
    assert_eq!(
        kept["properties"]["n"],
        json!(1),
        "the other record must survive: {kept}"
    );
}

/// Wait until a node's purge has covered the erase seq `at` (or later).
fn wait_purged_to(m: &mut Mcp, at: u64) {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let st = m.tool("purge_status", json!({"subject": "admin"}));
        if st["purged"].as_u64().unwrap_or(0) >= at && st["pending"] == json!(false) {
            return;
        }
        assert!(
            std::time::Instant::now() < until,
            "the node never purged up to {at}: {st}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// AK-7 step 3: a standby purges its own files when the erase reaches it (the erase seq replicates with the erase), and the
/// leader's retained replication log drops the record's frames once the standby has them.
#[test]
fn a_standby_purges_an_erased_record_from_its_own_files() {
    const CANARY: &str = "CANARY-standby-7a3e19";
    let (ldir, sdir) = (tmp("purge-standby-leader"), tmp("purge-standby"));
    let repl = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &repl,
            "--tcp-token",
            "repl-secret::admin",
        ],
    );
    let env = [(
        "AIKOQL_REPLICATION_TOKEN".to_string(),
        "repl-secret".to_string(),
    )];
    let mut standby = Mcp::start_env(
        &sdir,
        &["--follow", &repl, "--index-checkpoint-secs", "1"],
        false,
        &env,
    );
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let decoy = leader.remember(1);
    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": decoy, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    let first = wait_purged(&mut leader)["erased"].as_u64().unwrap();
    wait_purged_to(&mut standby, first);
    let before = files_containing(&sdir, CANARY.as_bytes());
    assert!(
        before.iter().any(|f| f.ends_with(".seg")),
        "the test shows nothing unless a standby table file holds the canary: {before:?}"
    );

    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": canary, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    let second = wait_purged(&mut leader)["erased"].as_u64().unwrap();
    assert!(second > first, "{first} then {second}");
    wait_purged_to(&mut standby, second);
    let left = files_containing(&sdir, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the erased bytes are still in the standby's files: {left:?}"
    );
    let sckpt = PathBuf::from(format!("{}.ckpt", sdir.display()));
    common::register_temp_path(&sckpt);
    std::thread::sleep(Duration::from_secs(3)); // a timer checkpoint taken after the erase
    assert!(
        sckpt.exists(),
        "the standby wrote no index checkpoint: the check below shows nothing"
    );
    let left = files_containing(&sckpt, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the standby's index checkpoint keeps the erased record: {left:?}"
    );
    leader.remember(2); // the standby acks past the erase, so the leader can release the log
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !files_containing(&ldir, CANARY.as_bytes()).is_empty() {
        assert!(
            std::time::Instant::now() < until,
            "the leader kept the erased bytes: {:?}",
            files_containing(&ldir, CANARY.as_bytes())
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// AK-7 step 4: search does not find an erased record, and the index checkpoint (the timer one) holds none of it.
#[test]
fn an_erased_record_is_not_found_by_search_nor_kept_in_the_index_checkpoint() {
    const CANARY: &str = "canaryzebrafjordsecret";
    let ldir = tmp("purge-index");
    let ckpt = PathBuf::from(format!("{}.ckpt", ldir.display()));
    common::register_temp_path(&ckpt);
    let mut leader = Mcp::start(&ldir, &["--index-checkpoint-secs", "1"]);
    leader.remember(1);
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"text": format!("the {CANARY} lives here")}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let items = |m: &mut Mcp| {
        m.tool("recall", json!({"subject": "admin", "query": CANARY}))["items"].to_string()
    };
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !items(&mut leader).contains(&canary)
        || files_containing(&ckpt, CANARY.as_bytes()).is_empty()
    {
        assert!(
            std::time::Instant::now() < until,
            "search and the index checkpoint never held the record: the test shows nothing"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    leader.tool(
        "forget",
        json!({"subject": "admin", "koid": canary, "mode": "erase"}),
    );
    wait_purged(&mut leader);
    let after = items(&mut leader);
    assert!(
        !after.contains(&canary) && !after.contains(CANARY),
        "search still finds the erased record: {after}"
    );
    std::thread::sleep(Duration::from_secs(3)); // timer checkpoints taken after the erase
    let left = files_containing(&ckpt, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the index checkpoint keeps the erased record: {left:?}"
    );
    // nor its id: a vector node is found by the koid, not by text
    let raw: Vec<u8> = (0..canary.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&canary[i..i + 2], 16).unwrap())
        .collect();
    for id in [canary.as_bytes(), raw.as_slice()] {
        let left = files_containing(&ckpt, id);
        assert!(
            left.is_empty(),
            "the index checkpoint keeps the erased record's id: {left:?}"
        );
    }
}

/// AK-7 step 5: the erasure ledger lives next to the archive, outside its snapshots. A restore to a point before an erase
/// re-applies it (the record is erased again before the restored store serves, and purged), and a restore refuses when
/// the ledger is shorter than the newest snapshot recorded or gone, leaving no directory that looks usable.
#[test]
fn offline_cli_restore_rejects_event_row_with_same_audit_hash() {
    let db = tmp("cli-restore-event-wire-target");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(1);
    drop(m);
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(backup.status.success(), "{backup:?}");
    let output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));
    let image_dir = tmp("cli-restore-event-wire-image");
    let changed_backup = tmp("cli-restore-event-wire-snapshot");
    let image =
        aikoql_storage_v2::snapshot::restore_from(Path::new(backup_dir), image_dir).unwrap();
    let mut max_key = b"ke/".to_vec();
    max_key.extend_from_slice(&u64::MAX.to_be_bytes());
    let (key, old_wire) = image.predecessor(b"ke/", &max_key).unwrap().unwrap();
    let mut changed = aikoql_kernel::codec::decode_ke(&old_wire).unwrap();
    changed.origin = aikoql_kernel::Origin::SemanticEnrichment;
    let new_wire = aikoql_kernel::codec::encode_ke(&changed);
    assert_ne!(new_wire, old_wire);
    image
        .write(&[aikoql_storage_v2::wal::Op::Put(key, new_wire)])
        .unwrap();
    image.snapshot_to(&changed_backup).unwrap();
    drop(image);

    let mut m = Mcp::start(&db, &[]);
    m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    drop(m);
    let restored = Command::new(bin())
        .args([
            "restore",
            changed_backup.to_str().unwrap(),
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!restored.status.success(), "{restored:?}");
    assert!(
        String::from_utf8_lossy(&restored.stderr).contains("different database timeline"),
        "{restored:?}"
    );
}

#[test]
fn offline_cli_restore_keeps_target_locked_after_reading_erasures() {
    let db = tmp("cli-restore-erasure-lock-target");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(1);
    drop(m);
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(backup.status.success(), "{backup:?}");
    let output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));
    let mut m = Mcp::start(&db, &[]);
    m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    drop(m);

    let park = tmp("cli-restore-erasure-lock-park");
    let release = park.with_extension("release");
    let mut restore = Command::new(bin())
        .args(["restore", backup_dir, db.to_str().unwrap()])
        .env("AIKOQL_TEST_RESTORE_PARK_AFTER_ERASURE_READ", &park)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !park.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "restore did not reach erasure read"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let competing_open = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    std::fs::write(&release, b"resume").unwrap();
    assert!(
        !competing_open.status.success(),
        "target unlocked before erasure intent was durable: {competing_open:?}"
    );
    assert!(restore.wait().unwrap().success());
    let mut m = Mcp::start(&db, &[]);
    let missing = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": erased}}),
    );
    assert_eq!(missing["isError"], true, "{missing}");
}

#[test]
fn offline_cli_restore_rejects_nonempty_snapshot_without_journal() {
    let db = tmp("cli-restore-unattested-target");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(1);
    m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    drop(m);

    let donor = tmp("cli-restore-unattested-donor");
    let backup = tmp("cli-restore-unattested-snapshot");
    let raw = aikoql_storage_v2::engine::AikoqlStorageEngineV2::open(&donor).unwrap();
    raw.db()
        .write(&[aikoql_storage_v2::wal::Op::Put(
            b"head/foreign".to_vec(),
            b"unattested".to_vec(),
        )])
        .unwrap();
    raw.db().snapshot_to(&backup).unwrap();
    drop(raw);

    let restored = Command::new(bin())
        .args(["restore", backup.to_str().unwrap(), db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!restored.status.success(), "{restored:?}");
    assert!(
        String::from_utf8_lossy(&restored.stderr).contains("unattested"),
        "{restored:?}"
    );
}

#[test]
fn offline_cli_restore_accepts_prewrite_backup_and_replays_erasures() {
    let db = tmp("cli-restore-prewrite");
    let backup_dir = tmp("cli-restore-prewrite-snapshot");
    let raw = aikoql_storage_v2::engine::AikoqlStorageEngineV2::open(&db).unwrap();
    raw.db().snapshot_to(&backup_dir).unwrap();
    drop(raw);

    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(1);
    assert_eq!(
        m.tool(
            "forget",
            json!({"subject": "admin", "koid": erased, "mode": "erase"}),
        )["koid"],
        erased
    );
    drop(m);

    let restored = Command::new(bin())
        .args([
            "restore",
            backup_dir.to_str().unwrap(),
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(restored.status.success(), "{restored:?}");
    let mut m = Mcp::start(&db, &[]);
    let missing = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": erased}}),
    );
    assert_eq!(missing["isError"], true, "{missing}");
}

#[test]
fn offline_cli_restore_reopens_the_restored_journal_before_replaying_erasures() {
    let db = tmp("cli-restore-erasure");
    let mut m = Mcp::start(&db, &[]);
    let keep = m.remember(1);
    let erased = m.remember(2);
    m.tool(
        "deploy_policy",
        json!({"subject": "admin", "name": "erasure-replay-may-delete-without-read",
            "effect": "Deny", "principal": "aikoql:system", "action": "Read",
            "resource_type": "note"}),
    );
    drop(m);

    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let output = String::from_utf8_lossy(&backup.stdout);
    let journal_seq = |out: &str| -> u64 {
        out.lines()
            .find_map(|line| line.trim().strip_prefix("Journal seq: "))
            .expect("journal sequence")
            .parse()
            .expect("numeric journal sequence")
    };
    let backup_seq = journal_seq(&output);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));
    // A previous-release backup has the same audit history but predates the
    // source-index secret. The restore proof must not depend on that marker.
    let legacy_db = tmp("cli-restore-legacy-image");
    let legacy_backup = tmp("cli-restore-legacy-snapshot");
    let image = aikoql_storage_v2::snapshot::restore_from(Path::new(backup_dir), legacy_db.clone())
        .unwrap();
    image
        .write(&[
            aikoql_storage_v2::wal::Op::Delete(b"meta/source_table_index_secret".to_vec()),
            aikoql_storage_v2::wal::Op::Delete(b"meta/source_table_trusted_index".to_vec()),
        ])
        .unwrap();
    image.snapshot_to(&legacy_backup).unwrap();
    drop(image);

    let mut m = Mcp::start(&db, &[]);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    assert_eq!(gone["koid"], erased);
    m.remember(3); // the replaced journal is ahead of the backup
    drop(m);

    let restored = Command::new(bin())
        .args([
            "restore",
            legacy_backup.to_str().unwrap(),
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    let check = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let check_output = String::from_utf8_lossy(&check.stdout);
    if let Some(path) = check_output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
    {
        assert_ne!(
            path, backup_dir,
            "each CLI backup must retain its own snapshot"
        );
        common::register_temp_path(Path::new(path));
    }
    assert_eq!(
        journal_seq(&check_output),
        backup_seq + 1,
        "erasure replay must continue the restored journal"
    );
    let mut m = Mcp::start(&db, &[]);
    assert_eq!(
        m.tool("get", json!({"subject": "admin", "koid": keep}))["properties"]["n"],
        json!(1)
    );
    let missing = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": erased}}),
    );
    assert_eq!(
        missing["isError"], true,
        "erasure was not replayed: {missing}"
    );
}

#[test]
fn offline_cli_restore_keeps_pending_erasures_when_delete_is_denied() {
    let db = tmp("cli-restore-delete-denied");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(2);
    m.tool(
        "deploy_policy",
        json!({"subject": "admin", "name": "erasure-replay-delete-denied",
            "effect": "Deny", "principal": "aikoql:system", "action": "Delete",
            "resource_type": "note"}),
    );
    drop(m);
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(backup.status.success(), "{backup:?}");
    let output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));

    let mut m = Mcp::start(&db, &[]);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    assert_eq!(gone["koid"], erased);
    drop(m);

    let restored = Command::new(bin())
        .args(["restore", backup_dir, db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !restored.status.success()
            && String::from_utf8_lossy(&restored.stderr).contains("ACCESS_DENIED"),
        "Delete Deny did not stop replay: {restored:?}"
    );
    assert!(
        db.join("ERASURES.pending").exists(),
        "replay intent was lost"
    );
    refused_restore_start(&db, &[], "erasure ledger cannot be applied");
}

#[test]
fn offline_cli_restore_recovers_erasures_after_interruption_between_swap_and_replay() {
    let db = tmp("cli-restore-interrupted-erasure");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(2);
    drop(m);
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));

    let mut m = Mcp::start(&db, &[]);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    assert_eq!(gone["koid"], erased);
    drop(m);

    // The test build exits immediately after the row swap. A normal startup
    // must finish erasure replay before it can answer requests.
    let interrupted = Command::new(bin())
        .args(["restore", backup_dir, db.to_str().unwrap()])
        .env("AIKOQL_TEST_RESTORE_EXIT_AFTER_SWAP", "1")
        .output()
        .unwrap();
    assert_eq!(
        interrupted.status.code(),
        Some(86),
        "restore did not reach the crash window: {}",
        String::from_utf8_lossy(&interrupted.stderr)
    );
    assert!(
        db.join("ERASURES.pending").exists(),
        "erasure intent was lost at the swap"
    );
    let mut resumed = Mcp::start(&db, &[]);
    let missing = resumed.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": erased}}),
    );
    assert_eq!(
        missing["isError"], true,
        "erased record was served: {missing}"
    );
    assert!(
        !db.join("ERASURES.pending").exists(),
        "startup did not finish replay"
    );
}

#[test]
fn offline_cli_restore_invalidates_old_purge_marker_before_completing_replay() {
    const CANARY: &str = "restore-purge-marker-secret-521cc7";
    let db = tmp("cli-restore-stale-purge-marker");
    let env = [("AIKOQL_PURGE_MS".to_string(), "100".to_string())];
    let mut m = Mcp::start_env(&db, &[], false, &env);
    let erased = m.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    drop(m);
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));

    let mut m = Mcp::start_env(&db, &[], false, &env);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    assert_eq!(gone["koid"], erased);
    wait_purged(&mut m);
    assert!(
        db.join("PURGED").exists(),
        "test needs a persisted old purge marker"
    );
    drop(m);

    let interrupted = Command::new(bin())
        .args(["restore", backup_dir, db.to_str().unwrap()])
        .env("AIKOQL_TEST_RESTORE_EXIT_AFTER_REPLAY", "1")
        .output()
        .unwrap();
    assert_eq!(
        interrupted.status.code(),
        Some(87),
        "restore did not reach the post-replay crash window: {}",
        String::from_utf8_lossy(&interrupted.stderr)
    );
    let mut resumed = Mcp::start_env(&db, &[], false, &env);
    let missing = resumed.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": erased}}),
    );
    assert_eq!(
        missing["isError"], true,
        "erased record was served: {missing}"
    );
    wait_purged(&mut resumed);
    assert!(
        files_containing(&db, CANARY.as_bytes()).is_empty(),
        "the stale purge marker skipped physical removal"
    );
}

fn refused_restore_start(db: &Path, extra: &[&str], expected: &str) {
    let mut child = Command::new(bin())
        .env("AIKOQL_REPLICATION_TOKEN", "restore-test-token")
        .args(extra)
        .arg(db)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            assert!(
                !status.success() && stderr.contains(expected),
                "{status}: {stderr}"
            );
            return;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("server kept running with {expected}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn server_refuses_a_partially_restored_archive_until_its_external_lock_is_cleared() {
    let db = tmp("archive-restore-interrupted");
    let mut m = Mcp::start(&db, &[]);
    m.remember(1);
    drop(m);
    let lock = PathBuf::from(format!("{}.restore-lock", db.display()));
    common::register_temp_path(&lock);
    std::fs::write(&lock, b"").unwrap();
    refused_restore_start(&db, &[], "incomplete archive restore");
}

#[test]
fn standby_refuses_a_restored_store_with_pending_erasures() {
    let db = tmp("standby-pending-restore-erasures");
    let mut m = Mcp::start(&db, &[]);
    let erased = m.remember(2);
    drop(m);
    std::fs::write(db.join("ERASURES.pending"), erased).unwrap();
    refused_restore_start(&db, &["--follow", "127.0.0.1:1"], "pending erasures");
}

#[test]
fn backup_cli_refuses_an_incomplete_archive_target() {
    let db = tmp("archive-restore-backup-bypass");
    let mut m = Mcp::start(&db, &[]);
    m.remember(1);
    drop(m);
    let lock = PathBuf::from(format!("{}.restore-lock", db.display()));
    common::register_temp_path(&lock);
    std::fs::write(&lock, b"").unwrap();
    let backup = Command::new(bin())
        .args(["backup", db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !backup.status.success()
            && String::from_utf8_lossy(&backup.stderr).contains("incomplete archive restore"),
        "backup read a partial restore: {backup:?}"
    );
}

#[cfg(unix)]
#[test]
fn server_refuses_an_archive_lock_through_a_symlinked_target() {
    let root = tmp("archive-restore-real-parent");
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("kb");
    let mut m = Mcp::start(&db, &[]);
    m.remember(1);
    drop(m);
    let lock = PathBuf::from(format!("{}.restore-lock", db.display()));
    common::register_temp_path(&lock);
    std::fs::write(&lock, b"").unwrap();
    let alias_root = tmp("archive-restore-aliased-target");
    std::fs::create_dir_all(&alias_root).unwrap();
    let alias_db = alias_root.join("kb");
    std::os::unix::fs::symlink(&db, &alias_db).unwrap();
    refused_restore_start(&alias_db, &[], "incomplete archive restore");
}

#[test]
fn offline_cli_restore_refuses_while_the_server_has_the_store_open() {
    let db = tmp("cli-restore-live-store-lock");
    let mut m = Mcp::start(&db, &[]);
    m.remember(1);
    let backup = m.tool("backup", json!({"subject": "admin"}));
    let backup_dir = backup["backup"].as_str().expect("backup path");
    common::register_temp_path(Path::new(backup_dir));
    let second = m.tool("backup", json!({"subject": "admin"}));
    let second_dir = second["backup"].as_str().expect("second backup path");
    assert_ne!(
        second_dir, backup_dir,
        "each MCP backup needs its own snapshot"
    );
    common::register_temp_path(Path::new(second_dir));
    for path in [backup_dir, second_dir] {
        let verified = m.tool("verify_backup", json!({"subject": "admin", "backup": path}));
        assert_eq!(
            verified["verified"], true,
            "backup marker must verify: {path}"
        );
    }
    let restore = Command::new(bin())
        .args(["restore", backup_dir, db.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !restore.status.success()
            && String::from_utf8_lossy(&restore.stderr).contains("locked: database directory"),
        "CLI restored a live server's store: {restore:?}"
    );
}

#[test]
fn offline_cli_restore_refuses_foreign_backup_when_target_has_erasures() {
    use aikoql_kernel::{Kernel, Metadata, RememberRequest, Subject, SystemClock, Value, KOID};
    use aikoql_storage_v2::engine::AikoqlStorageEngineV2;
    use std::sync::Arc;
    let target = tmp("cli-restore-foreign-target");
    let donor = tmp("cli-restore-foreign-donor");
    let mut m = Mcp::start(&target, &[]);
    let keep = m.remember(1);
    let erased = m.remember(2);
    drop(m);
    // Independent store, same caller-selected KOID. The previous guard trusted
    // the editable metadata path and erased this unrelated donor record.
    let storage = Arc::new(AikoqlStorageEngineV2::open(&donor).unwrap());
    let kernel = Kernel::open(storage, Arc::new(SystemClock), 7).unwrap();
    let mut request = RememberRequest::create(
        Subject::with_roles("admin", &["admin"]),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    request.koid = Some(KOID::from_hex(&erased).unwrap());
    request.expected_version = Some(0);
    request.properties.insert("n".into(), Value::Int(99));
    assert_eq!(kernel.remember(request).unwrap().koid.to_hex(), erased);
    drop(kernel);
    let backup = Command::new(bin())
        .args(["backup", donor.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let backup_output = String::from_utf8_lossy(&backup.stdout);
    let backup_dir = backup_output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .expect("backup path");
    common::register_temp_path(Path::new(backup_dir));
    // The metadata file is outside the verified snapshot. Editing its source
    // must not make a foreign store eligible for target erasure replay.
    let meta_path = Path::new(backup_dir).join("meta.json");
    let mut meta: J = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    meta["source"] = json!(target.to_str().unwrap());
    std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

    let mut m = Mcp::start(&target, &[]);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": erased, "mode": "erase"}),
    );
    assert_eq!(gone["koid"], erased);
    drop(m);

    let restore = Command::new(bin())
        .args(["restore", backup_dir, target.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !restore.status.success(),
        "a foreign KOID collision erased the donor object: {}",
        String::from_utf8_lossy(&restore.stdout)
    );
    assert!(
        String::from_utf8_lossy(&restore.stderr).contains("different database"),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
    let mut m = Mcp::start(&target, &[]);
    assert_eq!(
        m.tool("get", json!({"subject": "admin", "koid": keep}))["properties"]["n"],
        1,
        "a refused restore must not replace the target"
    );
}

#[test]
fn offline_cli_restore_refuses_diverged_fork_with_reused_koid() {
    use aikoql_kernel::{Kernel, Metadata, RememberRequest, Subject, SystemClock, Value, KOID};
    use aikoql_storage_v2::engine::AikoqlStorageEngineV2;
    use std::sync::Arc;
    let target = tmp("cli-restore-fork-target");
    let fork = tmp("cli-restore-fork-donor");
    let mut m = Mcp::start(&target, &[]);
    let id = m.remember(2);
    drop(m);
    let parent_backup = Command::new(bin())
        .args(["backup", target.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(parent_backup.status.success());
    let parent_output = String::from_utf8_lossy(&parent_backup.stdout);
    let parent_dir = parent_output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .unwrap();
    common::register_temp_path(Path::new(parent_dir));
    let cloned = Command::new(bin())
        .args(["restore", parent_dir, fork.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let mut fork_server = Mcp::start(&fork, &[]);
    fork_server.tool(
        "forget",
        json!({"subject": "admin", "koid": id, "mode": "erase"}),
    );
    drop(fork_server);
    let storage = Arc::new(AikoqlStorageEngineV2::open(&fork).unwrap());
    let kernel = Kernel::open(storage, Arc::new(SystemClock), 7).unwrap();
    let mut request = RememberRequest::create(
        Subject::with_roles("admin", &["admin"]),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    request.koid = Some(KOID::from_hex(&id).unwrap());
    request.expected_version = Some(0);
    request.properties.insert("n".into(), Value::Int(99));
    assert_eq!(kernel.remember(request).unwrap().koid.to_hex(), id);
    drop(kernel);
    let fork_backup = Command::new(bin())
        .args(["backup", fork.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(fork_backup.status.success());
    let fork_output = String::from_utf8_lossy(&fork_backup.stdout);
    let fork_dir = fork_output
        .lines()
        .find_map(|line| line.strip_prefix("Backup created: "))
        .unwrap();
    common::register_temp_path(Path::new(fork_dir));

    let mut m = Mcp::start(&target, &[]);
    m.tool(
        "forget",
        json!({"subject": "admin", "koid": id, "mode": "erase"}),
    );
    drop(m);
    let restore = Command::new(bin())
        .args(["restore", fork_dir, target.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !restore.status.success(),
        "diverged fork was accepted: {}",
        String::from_utf8_lossy(&restore.stdout)
    );
    assert!(
        String::from_utf8_lossy(&restore.stderr).contains("different database timeline"),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
}

#[test]
fn a_restore_to_before_an_erase_erases_it_again_and_a_cut_ledger_is_refused() {
    const CANARY: &str = "CANARY-ledger-41c7b2";
    let (ldir, store) = (tmp("ledger-leader"), tmp("ledger-archive"));
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
            "--archive-snapshot-secs",
            "1",
        ],
    );
    let keep = leader.remember(1);
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 2, "secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let decoy = leader.remember(3);
    std::thread::sleep(Duration::from_secs(3)); // a snapshot holds the record
    let before_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::thread::sleep(Duration::from_millis(300));
    for koid in [&decoy, &canary] {
        let gone = leader.tool(
            "forget",
            json!({"subject": "admin", "koid": koid, "mode": "erase"}),
        );
        assert!(
            gone.get("error").is_none() && gone.get("koid").is_some(),
            "{gone}"
        );
    }
    // more history after the erases than a restore to before them replays, then a late erase: the ledger's newest seq
    // ends up above any seq the restored store reaches
    for n in 10..16 {
        leader.remember(n);
    }
    let late = leader.remember(4);
    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": late, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    wait_purged(&mut leader);
    std::thread::sleep(Duration::from_secs(4)); // the ledger, the log and a snapshot after the erases are archived
    drop(leader);
    let ledger: Vec<PathBuf> = std::fs::read_dir(store.join("erasures"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(ledger.len(), 3, "one ledger entry per erase: {ledger:?}");

    let pitr = |to: &Path, until: Option<u64>| {
        let mut c = Command::new(bin());
        c.args([
            "pitr",
            "--archive",
            store.to_str().unwrap(),
            "--to",
            to.to_str().unwrap(),
        ]);
        if let Some(ms) = until {
            c.args(["--until-ms", &ms.to_string()]);
        }
        c.output().unwrap()
    };
    // a point before the erases: the record is erased again before the restored store serves, then purged
    let out = tmp("ledger-restored");
    let r = pitr(&out, Some(before_ms));
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(
        !out.join("PURGED").exists(),
        "a restored store must start without the purge marker, or its purge never runs"
    );
    let mut m = Mcp::start(&out, &[]);
    let got = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": canary}}),
    );
    assert_eq!(
        got["isError"],
        json!(true),
        "a restore to before the erase serves the erased record: {got}"
    );
    assert_eq!(
        m.tool("get", json!({"subject": "admin", "koid": keep}))["properties"]["n"],
        json!(1)
    );
    wait_purged(&mut m);
    let left = files_containing(&out, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the restored store keeps the erased bytes: {left:?}"
    );
    drop(m);

    // served again with the same archive: an erase on the restored store reaches the ledger, though its seq comes from
    // the restored, shorter journal (at or below the ledger's newest)
    let mut m = Mcp::start(
        &out,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
            "--archive-snapshot-secs",
            "3600",
        ],
    );
    let third = m.remember(5);
    let gone = m.tool(
        "forget",
        json!({"subject": "admin", "koid": third, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    std::thread::sleep(Duration::from_secs(2));
    drop(m);
    let names: Vec<String> = std::fs::read_dir(store.join("erasures"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|n| n.ends_with(&third)),
        "the restored store's erase is not in the ledger: {names:?}"
    );

    // the newest ledger entry removed: shorter than the newest snapshot recorded
    let mut sorted = ledger.clone();
    sorted.sort();
    let held = std::fs::read(sorted.last().unwrap()).unwrap();
    std::fs::remove_file(sorted.last().unwrap()).unwrap();
    let cut = tmp("ledger-cut");
    let r = pitr(&cut, Some(before_ms));
    assert!(
        !r.status.success(),
        "a restore over a cut ledger was allowed"
    );
    assert!(!cut.exists(), "a refused restore left a directory behind");
    std::fs::write(sorted.last().unwrap(), held).unwrap();

    // the whole ledger gone
    std::fs::remove_dir_all(store.join("erasures")).unwrap();
    let none = tmp("ledger-none");
    let r = pitr(&none, None);
    assert!(
        !r.status.success(),
        "a restore without its ledger was allowed"
    );
    assert!(!none.exists(), "a refused restore left a directory behind");
}

/// AK-7 step 5: the archive's first snapshot is taken before the ledger is attached; the newest snapshot must still
/// record the ledger, or a ledger cut before the next snapshot would pass a restore. And a restore never goes into,
/// nor removes, a directory that already holds something.
#[test]
fn the_newest_archive_snapshot_records_the_ledger_and_a_restore_leaves_a_used_directory_alone() {
    let (ldir, store) = (tmp("ledger-first-leader"), tmp("ledger-first-archive"));
    let leader = Mcp::start(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-snapshot-secs",
            "3600",
        ],
    );
    drop(leader);
    let mut snaps: Vec<PathBuf> = std::fs::read_dir(store.join("term-0000000000").join("snap"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("COMPLETE").exists())
        .collect();
    snaps.sort();
    let newest = snaps.last().expect("the archive starts with a snapshot");
    assert!(
        newest.join("LEDGER").exists(),
        "the newest snapshot records no ledger: {newest:?}"
    );

    let used = tmp("ledger-used-target");
    std::fs::create_dir_all(&used).unwrap();
    std::fs::write(used.join("keep-me"), b"x").unwrap();
    let r = Command::new(bin())
        .args([
            "pitr",
            "--archive",
            store.to_str().unwrap(),
            "--to",
            used.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !r.status.success(),
        "a restore into a directory that holds something was allowed"
    );
    assert!(
        used.join("keep-me").exists(),
        "a refused restore removed what was already there"
    );
}

/// AK-7: a leader that streams replication with no standby connected (none yet, or all gone) released nothing, so its
/// retained log kept an erased record's frames. After a purge with no consumer the log is released; a standby that
/// connects later re-bootstraps from a snapshot taken after the purge and converges.
#[test]
fn a_leader_with_no_standby_releases_its_log_after_a_purge_and_a_late_standby_still_converges() {
    const CANARY: &str = "CANARY-no-standby-2b6f90";
    let (ldir, sdir) = (tmp("nostandby-leader"), tmp("nostandby-standby"));
    let repl = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &repl,
            "--tcp-token",
            "repl-secret::admin",
        ],
    );
    let keep = leader.remember(1);
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": canary, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    wait_purged(&mut leader);
    let left = files_containing(&ldir, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "a leader with no standby kept the erased bytes: {left:?}"
    );

    let env = [(
        "AIKOQL_REPLICATION_TOKEN".to_string(),
        "repl-secret".to_string(),
    )];
    // the leader no longer holds the early frames: it ships a snapshot, and the serving standby exits to re-bootstrap on
    // its restart (a supervisor restarts it)
    let mut first = Mcp::start_env(&sdir, &["--follow", &repl], false, &env);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.child.try_wait().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < until,
            "the standby never asked for a re-bootstrap"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        first.stderr_text().contains("re-bootstrap"),
        "the standby stopped for another reason"
    );
    drop(first);
    let mut standby = Mcp::start_env(&sdir, &["--follow", &repl], false, &env);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let got = standby.request(
            "tools/call",
            json!({"name": "get", "arguments": {"subject": "admin", "koid": keep}}),
        );
        if got["isError"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "the late standby never converged: {got}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let left = files_containing(&sdir, CANARY.as_bytes());
    assert!(
        left.is_empty(),
        "the late standby received the erased bytes: {left:?}"
    );
}

/// AK-7: the notes on a record's earlier writes (free text a caller gave `remember` and an update) leave every file of the
/// store and its sidecars once the record is erased and purged.
#[test]
fn notes_on_an_erased_records_earlier_writes_leave_every_file() {
    const CANARY: &str = "CANARY-note-on-earlier-write-5e21";
    let ldir = tmp("purge-notes");
    let mut leader = Mcp::start(&ldir, &[]);
    leader.remember(1);
    let koid = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 2}, "note": format!("created: {CANARY}")}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    leader.tool(
        "remember",
        json!({"subject": "admin", "koid": koid, "type_name": "note", "properties": {"n": 3}, "note": format!("updated: {CANARY}")}),
    );
    let gone = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": koid, "mode": "erase"}),
    );
    assert!(
        gone.get("error").is_none() && gone.get("koid").is_some(),
        "{gone}"
    );
    wait_purged(&mut leader);
    drop(leader);
    let name = ldir.file_name().unwrap().to_string_lossy().to_string();
    let mut left = files_containing(&ldir, CANARY.as_bytes());
    for e in std::fs::read_dir(ldir.parent().unwrap()).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        // every sidecar, the server's logs included: no request body may be logged at info (design row 10)
        if n.starts_with(&format!("{name}.")) {
            let p = e.path();
            if p.is_dir() {
                left.extend(
                    files_containing(&p, CANARY.as_bytes())
                        .into_iter()
                        .map(|f| format!("{n}/{f}")),
                );
            } else if std::fs::read(&p)
                .is_ok_and(|b| b.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()))
            {
                left.push(n);
            }
        }
    }
    assert!(
        PathBuf::from(format!("{}.audit.log", ldir.display())).exists(),
        "the audit sidecar was not written: its scan shows nothing"
    );
    assert!(
        left.is_empty(),
        "the notes of the erased record's earlier writes remain: {left:?}"
    );
}

/// AK-7: a restart does not purge again what was already purged (a full compaction per start is minutes on a large
/// store): the purged seq is kept in a file inside the store directory, which no snapshot copies, so a restored or
/// re-created store starts without it and purges once.
#[test]
fn a_restart_does_not_purge_again_what_was_already_purged() {
    let ldir = tmp("purge-restart");
    let segments = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".seg"))
            .collect();
        v.sort();
        v
    };
    {
        let mut m = Mcp::start(&ldir, &[]);
        m.remember(1);
        let x = m.remember(2);
        m.tool(
            "forget",
            json!({"subject": "admin", "koid": x, "mode": "erase"}),
        );
        wait_purged(&mut m);
    }
    let before = segments(&ldir);
    assert!(!before.is_empty());
    let mut m = Mcp::start(&ldir, &[]);
    std::thread::sleep(Duration::from_secs(3));
    let st = m.tool("purge_status", json!({"subject": "admin"}));
    assert_eq!(st["pending"], json!(false), "{st}");
    assert_eq!(
        segments(&ldir),
        before,
        "the restart purged again (a new table file replaced {before:?})"
    );
}

/// Removing one record from the archive (AK-7, acceptance test 8).
///
/// A legally erased record (`forget` mode `erase`) is unreachable at once through every tool, in the live store and in a restore from the archive, and the audit
/// chain records the erasure. After the purge (AK-7 steps 2-3) its bytes are in no file of the leader's directory, of the archive once `archive-prune --keep 1`
/// has removed the snapshots taken before the erase, or of a restore from it: the purge flushes and compacts, the archive takes a fresh snapshot after a purge,
/// and the leader's retained replication log drops a file once every consumer has it.
#[test]
fn an_erased_record_leaves_no_bytes_in_the_leader_the_archive_or_a_restore() {
    const CANARY: &str = "CANARY-erase-9f2c41";
    let (ldir, store, out) = (
        tmp("erase-leader"),
        tmp("erase-archive"),
        tmp("erase-restored"),
    );
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
            "--archive-snapshot-secs",
            "1",
        ],
    );
    let keep = leader.remember(1);
    let canary = leader.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note", "properties": {"n": 2, "secret": CANARY}}),
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    std::thread::sleep(Duration::from_secs(4)); // a snapshot and the log objects now hold the record
    assert!(
        !files_containing(&store, CANARY.as_bytes()).is_empty(),
        "the test shows nothing if the archive never held the record"
    );
    let erased = leader.tool(
        "forget",
        json!({"subject": "admin", "koid": canary, "mode": "erase"}),
    );
    assert!(
        erased.get("error").is_none() && erased.get("ok") != Some(&json!(false)),
        "{erased}"
    );
    leader.remember(3); // a write after the erase
    wait_purged(&mut leader);
    std::thread::sleep(Duration::from_secs(4)); // the archive snapshots after the purge and releases the shipped log
    let in_leader = files_containing(&ldir, CANARY.as_bytes());
    assert!(
        in_leader.is_empty(),
        "the erased bytes are still in the leader's directory: {in_leader:?}"
    );
    drop(leader);

    let pruned = Command::new(bin())
        .args([
            "archive-prune",
            "--archive",
            store.to_str().unwrap(),
            "--keep",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        pruned.status.success(),
        "{}",
        String::from_utf8_lossy(&pruned.stderr)
    );

    // the logical guarantee: a restore from the pruned archive does not return the record, and its neighbour survives
    let restored = Command::new(bin())
        .args([
            "pitr",
            "--archive",
            store.to_str().unwrap(),
            "--to",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    // before any server opens it (its own purge would hide a leftover)
    let in_restore = files_containing(&out, CANARY.as_bytes());
    assert!(
        in_restore.is_empty(),
        "the erased bytes are in a restore from the archive: {in_restore:?}"
    );
    let mut m = Mcp::start(&out, &[]);
    let gone = m.request(
        "tools/call",
        json!({"name": "get", "arguments": {"subject": "admin", "koid": canary}}),
    );
    assert_eq!(
        gone["isError"],
        json!(true),
        "the restored store still answers for the erased record: {gone}"
    );
    assert!(
        !gone.to_string().contains(CANARY),
        "the restored store returns the erased record: {gone}"
    );
    let kept = m.tool("get", json!({"subject": "admin", "koid": keep}));
    assert_eq!(
        kept["properties"]["n"],
        json!(1),
        "the other record must survive: {kept}"
    );

    let in_archive = files_containing(&store, CANARY.as_bytes());
    assert!(
        in_archive.is_empty(),
        "the erased bytes are still in the pruned archive: {in_archive:?}"
    );
}

/// A real kube-apiserver (envtest, `scripts/k8s-it.sh`): the server env
/// for its in-cluster path — a service-account directory (token + CA) and
/// KUBERNETES_SERVICE_HOST/PORT — plus (api, token, ca) for checks.
struct RealK8s {
    /// the server env for its in-cluster path
    env: Vec<(String, String)>,
    api: String,
    token: String,
    ca: String,
}

fn real_k8s_env(sa_dir: &Path) -> Option<RealK8s> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (api, token, ca) = (
        env("AIKOQL_TEST_K8S_API")?,
        env("AIKOQL_TEST_K8S_TOKEN")?,
        env("AIKOQL_TEST_K8S_CA")?,
    );
    let (host, port) = api.trim_start_matches("https://").rsplit_once(':')?;
    std::fs::create_dir_all(sa_dir).ok()?;
    std::fs::write(sa_dir.join("token"), &token).ok()?;
    std::fs::copy(&ca, sa_dir.join("ca.crt")).ok()?;
    let vars = vec![
        ("KUBERNETES_SERVICE_HOST".to_string(), host.to_string()),
        ("KUBERNETES_SERVICE_PORT".to_string(), port.to_string()),
        (
            "AIKOQL_K8S_SA_DIR".to_string(),
            sa_dir.to_str()?.to_string(),
        ),
    ];
    Some(RealK8s {
        env: vars,
        api,
        token,
        ca,
    })
}

/// HA failover on a real Kubernetes Lease, through the binary's in-cluster
/// path (service-account token + CA, KUBERNETES_SERVICE_*): the leader
/// dies, the standby takes the Lease over (term 2), and the Lease object
/// itself names the new holder.
#[test]
fn real_k8s_ha_failover_on_a_lease() {
    let sa = tmp("k8s-sa");
    let Some(RealK8s {
        env,
        api,
        token,
        ca,
    }) = real_k8s_env(&sa)
    else {
        eprintln!("skipped: AIKOQL_TEST_K8S_API unset");
        return;
    };
    let name = format!(
        "it-ha-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let lease = format!("k8s://default/{name}");
    let (adir, bdir) = (tmp("k8s-a"), tmp("k8s-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let mut a = Mcp::start_env(
        &adir,
        &strs(&ha_args(Path::new(&lease), "a", &ra)),
        false,
        &env,
    );
    let mut koids: Vec<String> = (0..5).map(|i| a.remember(i)).collect();
    let mut b = Mcp::spawn_env(
        &bdir,
        &strs(&ha_args(Path::new(&lease), "b", &rb)),
        true,
        &env,
    );
    let blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    drop(a); // a crash
    wait_line(&blog, "won the lease");
    wait_line(&blog, "aikoql-mcp ready");
    b.init();
    koids.push(b.remember(5));
    for (i, koid) in koids.iter().enumerate() {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    assert_eq!(
        std::fs::read_to_string(bdir.join("REPL-TERM")).unwrap(),
        "2 leader\n"
    );
    let obj = Command::new("curl")
        .args([
            "-sf",
            "--cacert",
            &ca,
            "-H",
            &format!("Authorization: Bearer {token}"),
        ])
        .arg(format!(
            "{api}/apis/coordination.k8s.io/v1/namespaces/default/leases/{name}"
        ))
        .output()
        .unwrap();
    let obj: J = serde_json::from_slice(&obj.stdout).expect("the Lease object");
    assert_eq!(obj["spec"]["holderIdentity"], json!("b"), "{obj}");
}

/// One HTTP/1.1 request to `addr`: (status, body). The surface answers and closes.
fn http_req(
    addr: &str,
    method: &str,
    path: &str,
    ctype: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    use std::io::Read as _;
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

fn form_enc(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The OAuth flow against the HTTP surface at `addr`: (client, access, refresh).
/// The whole reply on `s`, which the server closes after answering.
fn read_reply(s: &mut std::net::TcpStream, what: &str) -> String {
    let mut raw = Vec::new();
    if let Err(e) = std::io::Read::read_to_end(s, &mut raw) {
        panic!(
            "{what}: read failed after {} bytes: {e} ({:?}); got: {}",
            raw.len(),
            e.kind(),
            String::from_utf8_lossy(&raw)
        );
    }
    String::from_utf8_lossy(&raw).into_owned()
}

#[test]
fn a_reply_that_never_comes_names_its_cause() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let _held = listener.accept().unwrap(); // accepted, never answered
    s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let msg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_reply(&mut s, "authorize")
    }))
    .map(|raw| format!("returned {raw:?}"))
    .unwrap_or_else(|p| {
        p.downcast_ref::<String>()
            .cloned()
            .unwrap_or_else(|| "non-text panic".into())
    });
    assert!(
        msg.contains("authorize") && msg.contains("after 0 bytes"),
        "a silent server must fail with the read error, got: {msg}"
    );
}

fn oauth_sign_in(addr: &str, password: &str) -> (String, String, String) {
    use base64::Engine as _;
    use sha2::Digest as _;
    let cb = "https://claude.ai/api/mcp/auth_callback";
    let (st, reg) = http_req(
        addr,
        "POST",
        "/oauth/register",
        "application/json",
        &[],
        &json!({"redirect_uris": [cb]}).to_string(),
    );
    assert_eq!(st, 201, "register: {reg}");
    let client = serde_json::from_str::<J>(&reg).unwrap()["client_id"]
        .as_str()
        .unwrap()
        .to_string();
    let verifier = "ha-failover-pkce-verifier-0123456789-abcdefghijklmnopqrstuvwxyz";
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    // argon2id runs unoptimised in test builds; a loaded CI runner needs the headroom
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = form_enc(&[
        ("response_type", "code"),
        ("client_id", &client),
        ("redirect_uri", cb),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("username", "admin"),
        ("password", password),
        ("approve", "1"),
    ]);
    write!(
        s,
        "POST /oauth/authorize HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let raw = read_reply(&mut s, "authorize");
    let location = raw
        .lines()
        .find_map(|l| {
            l.strip_prefix("Location: ")
                .or_else(|| l.strip_prefix("location: "))
        })
        .unwrap_or_else(|| panic!("no redirect for client {client} ({reg}): {raw}"));
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_string();
    let (st, tok) = http_req(
        addr,
        "POST",
        "/oauth/token",
        "application/x-www-form-urlencoded",
        &[],
        &form_enc(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_id", &client),
            ("redirect_uri", cb),
            ("code_verifier", verifier),
        ]),
    );
    assert_eq!(st, 200, "token: {tok}");
    let t: J = serde_json::from_str(&tok).unwrap();
    (
        client,
        t["access_token"].as_str().unwrap().into(),
        t["refresh_token"].as_str().unwrap().into(),
    )
}

/// `addr` accepting connections, or a panic after 60 s under concurrent HA startup.
fn wait_port(addr: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(addr).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "{addr} never listened"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn mcp_init_status(addr: &str, bearer: &str) -> u16 {
    let auth = format!("Bearer {bearer}");
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}}});
    http_req(
        addr,
        "POST",
        "/mcp",
        "application/json",
        &[("Authorization", &auth)],
        &init.to_string(),
    )
    .0
}

/// An OAuth sign-in survives an HA failover: the grants live in the
/// replicated store, so behind one public URL (AIKOQL_PUBLIC_URL — the load
/// balancer's; tokens are bound to it) the promoted standby honours the
/// access token and rotates the refresh token. Semi-sync: the token
/// endpoint answers 200 only once the standby acked the grant (else 503).
/// HTTP only: with --metrics-addr, serve reads no stdin (no stdio MCP, no
/// "ready" line).
#[test]
fn ha_an_oauth_sign_in_survives_a_failover() {
    let lease = tmp("ha-oauth-lease").join("lease.json");
    let (adir, bdir) = (tmp("ha-oauth-a"), tmp("ha-oauth-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (ha, hb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let env = vec![
        (
            "AIKOQL_PUBLIC_URL".to_string(),
            "https://kb.example".to_string(),
        ),
        ("AIKOQL_ADMIN_PASSWORD".to_string(), "ha-pw".to_string()),
    ];
    let sync = ["--replicate-sync-ms".to_string(), "3000".to_string()];
    let a_args = [
        ha_args(&lease, "a", &ra),
        sync.to_vec(),
        vec!["--metrics-addr".into(), ha.clone()],
    ]
    .concat();
    // B without semi-sync: once promoted it has no standby to ack its writes
    let b_args = [
        ha_args(&lease, "b", &rb),
        vec!["--metrics-addr".into(), hb.clone()],
    ]
    .concat();
    let mut a = Mcp::spawn_env(&adir, &strs(&a_args), false, &env);
    wait_port(&ha); // the HTTP surface starts after the lease is won
    assert!(
        a.stderr_text().contains("won the lease"),
        "A leads before B starts"
    );
    let mut b = Mcp::spawn_env(&bdir, &strs(&b_args), true, &env);
    let mut blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    wait_port(&hb);
    let (st, body) = http_req(
        &hb,
        "POST",
        "/oauth/register",
        "application/json",
        &[],
        r#"{"redirect_uris": ["https://claude.ai/api/mcp/auth_callback"]}"#,
    );
    assert_eq!(st, 503, "a standby cannot keep a registration: {body}");

    let (client, access, refresh) = oauth_sign_in(&ha, "ha-pw");
    assert_eq!(
        mcp_init_status(&ha, &access),
        200,
        "the token works on the leader"
    );

    let _ = a.child.kill();
    let _ = a.child.wait();
    wait_line(&blog, "won the lease");
    // as promoted(), minus its stdio "ready" line: the promoted process's
    // HTTP surface (the standby's own went down with the re-exec)
    if !cfg!(unix) {
        assert_eq!(b.child.wait().unwrap().code(), Some(75), "promotion exit");
        b = Mcp::spawn_env(&bdir, &strs(&b_args), true, &env);
        blog = b.log.take().unwrap();
    }
    wait_line(&blog, "metrics HTTP server started");
    wait_port(&hb);
    assert_eq!(
        mcp_init_status(&hb, &access),
        200,
        "the access token survives the failover"
    );
    let (st, body) = http_req(
        &hb,
        "POST",
        "/oauth/token",
        "application/x-www-form-urlencoded",
        &[],
        &form_enc(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", &client),
        ]),
    );
    assert_eq!(
        st, 200,
        "the refresh token rotates on the new leader: {body}"
    );
    let fresh = serde_json::from_str::<J>(&body).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(mcp_init_status(&hb, &fresh), 200);
}

/// POST /api/login as the bootstrap admin; the session token.
fn admin_login(addr: &str, password: &str) -> String {
    let (st, body) = http_req(
        addr,
        "POST",
        "/api/login",
        "application/json",
        &[],
        &json!({"username": "admin", "password": password}).to_string(),
    );
    assert_eq!(st, 200, "the bootstrap admin signs in on {addr}: {body}");
    serde_json::from_str::<J>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// PROD-2 (G2): enterprise users and roles live in the replicated store,
/// so a multi-user licence runs on an HA pair. A user created and a role
/// changed on the leader are what the promoted standby serves; the
/// bootstrap admin is one row, signed in with the same password on both
/// sides of the failover. Semi-sync: the user routes answer 200 only once
/// the standby acked the write.
#[test]
fn ha_users_and_role_changes_survive_a_failover() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let (pk, blob) = common::sign("test", None, &["multi-user"]);
    let lic = tmp("ha-users-lic").join("license.lic");
    std::fs::create_dir_all(lic.parent().unwrap()).unwrap();
    std::fs::write(&lic, &blob).unwrap();
    let lease = tmp("ha-users-lease").join("lease.json");
    let (adir, bdir) = (tmp("ha-users-a"), tmp("ha-users-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (ha, hb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let env = vec![
        ("AIKOQL_ADMIN_PASSWORD".to_string(), "ha-pw".to_string()),
        (
            "AIKOQL_LICENSE".to_string(),
            lic.to_str().unwrap().to_string(),
        ),
        (
            "AIKOQL_LICENSE_PUBLIC_KEY".to_string(),
            URL_SAFE_NO_PAD.encode(&pk),
        ),
    ];
    let sync = ["--replicate-sync-ms".to_string(), "3000".to_string()];
    let a_args = [
        ha_args(&lease, "a", &ra),
        sync.to_vec(),
        vec!["--metrics-addr".into(), ha.clone()],
    ]
    .concat();
    let b_args = [
        ha_args(&lease, "b", &rb),
        vec!["--metrics-addr".into(), hb.clone()],
    ]
    .concat();
    let mut a = Mcp::spawn_env(&adir, &strs(&a_args), false, &env);
    wait_port(&ha);
    let mut b = Mcp::spawn_env(&bdir, &strs(&b_args), true, &env);
    let mut blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    wait_port(&hb);

    let token = admin_login(&ha, "ha-pw");
    let auth = format!("Bearer {token}");
    let hdr = [("Authorization", auth.as_str())];
    let (st, body) = http_req(
        &ha,
        "POST",
        "/api/users",
        "application/json",
        &hdr,
        r#"{"sub": "alice", "name": "Alice", "roles": ["viewer"]}"#,
    );
    assert_eq!(st, 200, "the leader creates the user: {body}");
    let (st, body) = http_req(
        &ha,
        "PUT",
        "/api/users/alice/roles",
        "application/json",
        &hdr,
        r#"{"roles": ["admin"]}"#,
    );
    assert_eq!(st, 200, "the leader changes the role: {body}");

    // the standby signs the same admin in (the row replicated) and refuses
    // the write: the store is the leader's to change
    let standby = format!("Bearer {}", admin_login(&hb, "ha-pw"));
    let (st, body) = http_req(
        &hb,
        "POST",
        "/api/users",
        "application/json",
        &[("Authorization", standby.as_str())],
        r#"{"sub": "mallory", "roles": ["admin"]}"#,
    );
    assert_eq!(st, 503, "a standby cannot keep a user: {body}");

    let _ = a.child.kill();
    let _ = a.child.wait();
    wait_line(&blog, "won the lease");
    if !cfg!(unix) {
        assert_eq!(b.child.wait().unwrap().code(), Some(75), "promotion exit");
        b = Mcp::spawn_env(&bdir, &strs(&b_args), true, &env);
        blog = b.log.take().unwrap();
    }
    wait_line(&blog, "metrics HTTP server started");
    wait_port(&hb);

    // the same break-glass password: the admin row replicated, not re-seeded
    let token = admin_login(&hb, "ha-pw");
    let auth = format!("Bearer {token}");
    let (st, body) = http_req(
        &hb,
        "GET",
        "/api/users",
        "application/json",
        &[("Authorization", auth.as_str())],
        "",
    );
    assert_eq!(st, 200, "the promoted node lists users: {body}");
    let listed: J = serde_json::from_str(&body).unwrap();
    let users = listed["users"].as_array().expect("a users array").clone();
    let alice = users
        .iter()
        .find(|u| u["sub"] == "alice")
        .unwrap_or_else(|| panic!("alice survives the failover: {body}"));
    assert_eq!(
        alice["roles"],
        json!(["admin"]),
        "the role change survives the failover"
    );
    assert_eq!(
        users.iter().filter(|u| u["sub"] == "admin").count(),
        1,
        "one bootstrap admin, not one per node: {body}"
    );
    assert_eq!(users.len(), 2, "no other rows: {body}");
}

/// PROD-3 (G4): a leader that stops on purpose hands its lease over. It
/// fences its writes, marks the lease released at its final seq and exits
/// 0; the standby takes over on its next poll — it does not wait out the
/// TTL as it must for a leader that died. The log line is the evidence
/// (a timing bound would pin runner speed, not behaviour).
#[test]
fn ha_a_stopping_leader_releases_its_lease() {
    let (adir, bdir) = (tmp("ha-rel-a"), tmp("ha-rel-b"));
    let lease = tmp("ha-rel-lease").join("lease.json");
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let a_args = ha_args(&lease, "a", &ra);
    let mut a = Mcp::start(&adir, &strs(&a_args));
    let koids: Vec<String> = (0..5).map(|i| a.remember(i)).collect();
    let b_args = ha_args(&lease, "b", &rb);
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let mut log = b.log.take().unwrap();
    wait_line(&log, "standby caught up");

    let ack = a.request("shutdown", json!({}));
    assert_eq!(ack["shutting_down"], json!(true), "{ack}");
    let status = a.child.wait().unwrap();
    assert!(status.success(), "a requested stop exits 0: {status:?}");
    // (the record itself is pinned by ha.rs's unit tests: reading the
    // file here races the standby, which may already hold the next term)
    wait_line(&log, "the lease was released");
    wait_line(&log, "won the lease");
    promoted(&mut b, &mut log, || {
        Mcp::spawn_raw(&bdir, &strs(&b_args), true)
    });
    b.init();
    for (i, koid) in koids.iter().enumerate() {
        let got = b.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "object {koid}");
    }
    b.remember(99);
}

/// PROD-3 (G4): SIGTERM — what Kubernetes sends a terminating pod — is a
/// stop, not a crash: the leader fences its writes, releases its lease
/// and exits 0. No standby here, so the released record stays on disk to
/// be read. Unix only: the Windows console-control path has no portable
/// way to be raised at a child from a test.
#[cfg(unix)]
#[test]
fn ha_sigterm_releases_the_lease_and_exits_zero() {
    let adir = tmp("ha-term-a");
    let lease = tmp("ha-term-lease").join("lease.json");
    let ra = format!("127.0.0.1:{}", free_port());
    let http = format!("127.0.0.1:{}", free_port());
    let a_args = [
        ha_args(&lease, "a", &ra),
        vec!["--metrics-addr".into(), http.clone()],
    ]
    .concat();
    let mut a = Mcp::spawn_env(&adir, &strs(&a_args), true, &[]);
    let alog = a.log.take().unwrap();
    wait_port(&http);

    let killed = Command::new("kill")
        .args(["-TERM", &a.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success(), "kill -TERM");
    let status = a.child.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM is a clean stop: {status:?}"
    );
    wait_line(&alog, "the lease is released");
    let held: J = serde_json::from_slice(&std::fs::read(&lease).unwrap()).unwrap();
    assert_eq!(held["released"], json!(true), "the lease on disk: {held}");
    assert_eq!(held["holder"], json!("a"), "{held}");
}

/// PROD-4 (G5): liveness, read-readiness and write-readiness are three
/// questions. Both members of an HA pair are alive and read-ready; only
/// the lease holder is write-ready, and each says which role it has — so
/// a probe (or a Service selector) can route by traffic class instead of
/// reading one boolean off /metrics.
#[test]
fn ha_readiness_tells_the_roles_apart() {
    let lease = tmp("ha-ready-lease").join("lease.json");
    let (adir, bdir) = (tmp("ha-ready-a"), tmp("ha-ready-b"));
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (ha, hb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let env = vec![("AIKOQL_ADMIN_PASSWORD".to_string(), "ha-pw".to_string())];
    let a_args = [
        ha_args(&lease, "a", &ra),
        vec!["--metrics-addr".into(), ha.clone()],
    ]
    .concat();
    let b_args = [
        ha_args(&lease, "b", &rb),
        vec!["--metrics-addr".into(), hb.clone()],
    ]
    .concat();
    let _a = Mcp::spawn_env(&adir, &strs(&a_args), false, &env);
    wait_port(&ha);
    let mut b = Mcp::spawn_env(&bdir, &strs(&b_args), true, &env);
    let blog = b.log.take().unwrap();
    wait_line(&blog, "standby caught up");
    wait_port(&hb);

    let probe = |addr: &str, path: &str| -> (u16, J) {
        let (st, body) = http_req(addr, "GET", path, "application/json", &[], "");
        let j = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{path} → {st}: {body}"));
        (st, j)
    };
    for addr in [&ha, &hb] {
        assert_eq!(probe(addr, "/livez").0, 200, "{addr} is alive");
    }
    let (st, leader) = probe(&ha, "/readyz");
    assert_eq!(st, 200, "the leader serves reads: {leader}");
    assert_eq!(leader["role"], json!("leader"), "{leader}");
    assert_eq!(leader["ready"], json!({"read": true, "write": true}));
    assert_eq!(
        probe(&ha, "/readyz/write").0,
        200,
        "the leader serves writes"
    );

    let (st, standby) = probe(&hb, "/readyz");
    assert_eq!(st, 200, "the standby serves reads: {standby}");
    assert_eq!(standby["role"], json!("standby"), "{standby}");
    assert_eq!(standby["ready"], json!({"read": true, "write": false}));
    let (st, refused) = probe(&hb, "/readyz/write");
    assert_eq!(st, 503, "the standby is not write-ready: {refused}");
    assert_eq!(refused["role"], json!("standby"), "{refused}");
}

/// PROD-5 (G6, G7): an operator can ask a running node what it is and how
/// its dependencies are doing — one JSON report (`/status`) and the same
/// facts as Prometheus series. An HA leader with an archive reports its
/// role and term, the lease's last renewal, and the archive's last
/// successful pass, uploaded seq and snapshot.
#[test]
fn the_status_report_and_the_scrape_carry_the_node_the_lease_and_the_archive() {
    let dir = tmp("status-a");
    let lease = tmp("status-lease").join("lease.json");
    let archive = tmp("status-archive");
    let repl = format!("127.0.0.1:{}", free_port());
    let http = format!("127.0.0.1:{}", free_port());
    let args = [
        ha_args(&lease, "a", &repl),
        strs_owned(&[
            "--metrics-addr",
            &http,
            "--archive",
            archive.to_str().unwrap(),
            "--archive-log-ms",
            "200",
            "--archive-snapshot-secs",
            "1",
        ]),
    ]
    .concat();
    let env = vec![("AIKOQL_ADMIN_PASSWORD".to_string(), "st-pw".to_string())];
    let _a = Mcp::spawn_env(&dir, &strs(&args), false, &env);
    wait_port(&http);

    let get = |path: &str| http_req(&http, "GET", path, "application/json", &[], "");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status: J = loop {
        let (st, body) = get("/status");
        assert_eq!(st, 200, "/status: {body}");
        let j: J = serde_json::from_str(&body).unwrap_or_else(|_| panic!("/status: {body}"));
        // the first archive pass and snapshot land within their periods
        if j["archive"]["last_success_unix_ms"].as_u64().unwrap_or(0) > 0
            && j["archive"]["last_snapshot_unix_ms"].as_u64().unwrap_or(0) > 0
        {
            break j;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the archive never reported a pass and a snapshot: {j}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(status["node"]["role"], json!("leader"), "{status}");
    assert_eq!(status["node"]["term"], json!(1), "{status}");
    assert_eq!(status["node"]["ready"]["write"], json!(true), "{status}");
    assert!(status["version"].as_str().is_some_and(|v| !v.is_empty()));
    let head = status["replication"]["head_seq"]
        .as_u64()
        .expect("head_seq");
    assert!(head > 0, "the open-time records: {status}");
    assert!(
        status["lease"]["last_renew_unix_ms"].as_u64().unwrap_or(0) > 0,
        "{status}"
    );
    assert_eq!(status["lease"]["renew_failures"], json!(0), "{status}");
    assert_eq!(status["archive"]["failures"], json!(0), "{status}");
    assert!(
        status["archive"]["uploaded_seq"].as_u64().unwrap_or(0) > 0,
        "{status}"
    );
    assert!(status["storage"].is_object(), "storage stats: {status}");

    let (st, scrape) = get("/metrics");
    assert_eq!(st, 200);
    for series in [
        "aikoql_node_role{role=\"leader\"} 1",
        "aikoql_node_role{role=\"standby\"} 0",
        "aikoql_node_stopping 0",
        "aikoql_replication_term 1",
        "aikoql_ha_lease_last_renew_timestamp_seconds ",
        "aikoql_ha_lease_renew_failures_total 0",
        "aikoql_archive_last_success_timestamp_seconds ",
        "aikoql_archive_last_snapshot_timestamp_seconds ",
        "aikoql_archive_uploaded_seq ",
        "aikoql_archive_failures_total 0",
    ] {
        assert!(
            scrape.contains(series),
            "no {series:?} in the scrape:\n{scrape}"
        );
    }
}

fn strs_owned(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// PROD-6 (failure matrix row 11 — both nodes restart): nothing but the
/// lease and the two directories survives. The previous holder resumes
/// its own lease at the same term — no second term, no second writer —
/// with every acknowledged object; the other node follows again, serves
/// the same objects, and receives a write made after the restart.
#[test]
fn ha_both_nodes_restart_and_the_holder_resumes_with_every_object() {
    let (adir, bdir) = (tmp("ha-cold-a"), tmp("ha-cold-b"));
    let lease = tmp("ha-cold-lease").join("lease.json");
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let (a_args, b_args) = (ha_args(&lease, "a", &ra), ha_args(&lease, "b", &rb));
    let koids: Vec<String> = {
        let mut a = Mcp::start(&adir, &strs(&a_args));
        let koids = (0..6).map(|i| a.remember(i)).collect();
        let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
        let log = b.log.take().unwrap();
        wait_line(&log, "standby caught up");
        // both die at once: the drop is a kill, not a planned stop
        koids
    };

    let mut a = Mcp::start(&adir, &strs(&a_args));
    assert_eq!(
        std::fs::read_to_string(adir.join("REPL-TERM")).unwrap(),
        "1 leader\n",
        "the holder resumes its own term"
    );
    for (i, koid) in koids.iter().enumerate() {
        let got = a.tool("get", json!({"subject": "admin", "koid": koid}));
        assert_eq!(got["properties"]["n"], json!(i), "leader lost {koid}");
    }
    let after = a.remember(100);

    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let log = b.log.take().unwrap();
    wait_line(&log, "standby caught up");
    b.init();
    let read = |b: &mut Mcp, koid: &str| -> J {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let res = b.request(
                "tools/call",
                json!({"name": "get", "arguments": {"subject": "admin", "koid": koid}}),
            );
            if res["isError"] == json!(false) {
                return serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the standby never served {koid}: {res}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    for (i, koid) in koids.iter().enumerate() {
        assert_eq!(read(&mut b, koid)["properties"]["n"], json!(i), "{koid}");
    }
    assert_eq!(read(&mut b, &after)["properties"]["n"], json!(100));
    assert_eq!(
        std::fs::read_to_string(bdir.join("REPL-TERM")).unwrap(),
        "1 standby\n",
        "one term, one writer"
    );
}

/// PROD-6 (failure matrix row 16 — archive outage): the database keeps
/// taking writes, the outage is visible (failures count up, lag grows),
/// and when the archive returns it catches up to the head — the log it
/// could not upload was held, not released.
#[test]
fn an_archive_outage_is_visible_and_heals_without_losing_log() {
    let dir = tmp("arch-out-db");
    let archive = tmp("arch-out-archive");
    let away = tmp("arch-out-away");
    let http = format!("127.0.0.1:{}", free_port());
    let args = [
        "--metrics-addr",
        &http,
        "--archive",
        archive.to_str().unwrap(),
        "--archive-log-ms",
        "200",
    ];
    let env = vec![("AIKOQL_ADMIN_PASSWORD".to_string(), "ar-pw".to_string())];
    let _srv = Mcp::spawn_env(&dir, &args, false, &env);
    wait_port(&http);
    let status = || -> J {
        let (st, body) = http_req(&http, "GET", "/status", "application/json", &[], "");
        assert_eq!(st, 200, "/status: {body}");
        serde_json::from_str(&body).unwrap()
    };
    let until = |what: &str, done: &dyn Fn(&J) -> bool| -> J {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let s = status();
            if done(&s) {
                return s;
            }
            assert!(std::time::Instant::now() < deadline, "never {what}: {s}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let auth = format!("Bearer {}", admin_login(&http, "ar-pw"));
    let remember = |n: u32| {
        let (st, body) = http_req(
            &http,
            "POST",
            "/api/v1/remember",
            "application/json",
            &[("Authorization", auth.as_str())],
            &json!({"type_name": "note", "properties": {"n": n}}).to_string(),
        );
        assert_eq!(st, 200, "a write during the test: {body}");
    };

    remember(1);
    until("archived the first write", &|s| {
        s["archive"]["lag_frames"] == json!(0) && s["archive"]["uploaded_seq"] != json!(0)
    });

    // the outage: the archive root is a file — every upload fails
    std::fs::rename(&archive, &away).unwrap();
    std::fs::write(&archive, b"not a directory").unwrap();
    remember(2); // the database is unaffected
    let down = until("reported the outage", &|s| {
        s["archive"]["failures"].as_u64().unwrap_or(0) > 0
            && s["archive"]["lag_frames"].as_u64().unwrap_or(0) > 0
    });
    let stuck = down["archive"]["uploaded_seq"].as_u64().unwrap();
    remember(3);

    // the archive returns
    std::fs::remove_file(&archive).unwrap();
    std::fs::rename(&away, &archive).unwrap();
    let healed = until("caught up after the outage", &|s| {
        s["archive"]["lag_frames"] == json!(0)
    });
    let (head, uploaded) = (
        healed["replication"]["head_seq"].as_u64().unwrap(),
        healed["archive"]["uploaded_seq"].as_u64().unwrap(),
    );
    assert_eq!(uploaded, head, "{healed}");
    assert!(uploaded > stuck, "the held log was uploaded: {healed}");
}

/// Wait until the archiver goes quiet: it logs whenever it uploads, so a
/// second with no new "log up to seq" line means the log is up.
fn archive_settled(log: &mpsc::Receiver<String>) {
    wait_line(log, "archive: log up to seq");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut quiet_since = std::time::Instant::now();
    while quiet_since.elapsed() < Duration::from_secs(1) {
        assert!(
            std::time::Instant::now() < deadline,
            "the archive never settled"
        );
        if let Ok(line) = log.recv_timeout(Duration::from_millis(100)) {
            if line.contains("archive: log up to seq") {
                quiet_since = std::time::Instant::now();
            }
        }
    }
}

/// PROD-7 (G8): a backup is proven by restoring it. `restore-drill`
/// restores the archive into a scratch directory of its own, opens the
/// database, checks it, writes a machine-readable report and removes the
/// scratch — exit 0 only when every check passed, so a scheduler can
/// alert on the exit code. It never touches a serving database.
#[test]
fn the_restore_drill_restores_verifies_reports_and_cleans_up() {
    let (ldir, store) = (tmp("drill-leader"), tmp("drill-archive"));
    let mut leader = Mcp::start_logged(
        &ldir,
        &[
            "--archive",
            store.to_str().unwrap(),
            "--archive-log-ms",
            "200",
        ],
    );
    let log = leader.log.take().unwrap();
    for i in 0..10 {
        leader.remember(i);
    }
    archive_settled(&log);
    drop(leader);

    let reports = tmp("drill-reports");
    std::fs::create_dir_all(&reports).unwrap();
    let drill = |archive: &Path, name: &str, extra: &[&str]| -> (Option<i32>, J) {
        let report = reports.join(name);
        let out = Command::new(bin())
            .arg("restore-drill")
            .args(["--archive", archive.to_str().unwrap()])
            .args(["--report", report.to_str().unwrap()])
            .args(extra)
            .output()
            .unwrap();
        let body = std::fs::read(&report).unwrap_or_else(|e| {
            panic!(
                "no report at {}: {e}\n{}",
                report.display(),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), serde_json::from_slice(&body).unwrap())
    };

    let (code, ok) = drill(&store, "ok.json", &["--expect-min-seq", "1"]);
    assert_eq!(code, Some(0), "a good archive passes: {ok}");
    assert_eq!(ok["ok"], json!(true), "{ok}");
    assert!(ok["restored_seq"].as_u64().unwrap() > 0, "{ok}");
    assert!(ok["object_count"].as_u64().unwrap() >= 10, "{ok}");
    assert!(ok["bytes_restored"].as_u64().unwrap() > 0, "{ok}");
    assert!(ok["duration_ms"].is_u64(), "{ok}");
    let checks = ok["checks"].as_array().unwrap();
    assert!(
        checks.len() >= 3 && checks.iter().all(|c| c["ok"] == json!(true)),
        "every check passed: {ok}"
    );
    let scratch = ok["scratch"].as_str().unwrap();
    assert!(!Path::new(scratch).exists(), "the scratch copy is removed");

    // the archive does not reach the seq the operator expects: a failure
    let (code, short) = drill(&store, "short.json", &["--expect-min-seq", "99999999"]);
    assert_eq!(code, Some(1), "{short}");
    assert_eq!(short["ok"], json!(false), "{short}");
    assert!(
        short["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["ok"] == json!(false) && c["name"] == json!("expected seq")),
        "{short}"
    );

    // nothing to restore: a failure with the reason, not a crash
    let empty = tmp("drill-empty");
    std::fs::create_dir_all(&empty).unwrap();
    let (code, none) = drill(&empty, "empty.json", &[]);
    assert_eq!(code, Some(1), "{none}");
    assert_eq!(none["ok"], json!(false), "{none}");
    assert!(
        none["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{none}"
    );
}

/// PROD-9: every way `serve` ends on purpose hands the lease over, not
/// only a signal or stdin closing. A leader serving MCP over TCP that is
/// told to `shutdown` releases its lease like any other planned stop, and
/// the standby takes over without waiting out the TTL.
#[test]
fn ha_a_leader_shut_down_over_tcp_releases_its_lease() {
    let (adir, bdir) = (tmp("ha-tcp-a"), tmp("ha-tcp-b"));
    let lease = tmp("ha-tcp-lease").join("lease.json");
    let (ra, rb) = (
        format!("127.0.0.1:{}", free_port()),
        format!("127.0.0.1:{}", free_port()),
    );
    let listen = format!("127.0.0.1:{}", free_port());
    let a_args = [
        ha_args(&lease, "a", &ra),
        vec!["--listen".into(), listen.clone()],
    ]
    .concat();
    let mut a = Mcp::spawn_env(&adir, &strs(&a_args), false, &[]);
    wait_port(&listen);
    let b_args = ha_args(&lease, "b", &rb);
    let mut b = Mcp::spawn_raw(&bdir, &strs(&b_args), true);
    let log = b.log.take().unwrap();
    wait_line(&log, "standby caught up");

    let mut conn = std::net::TcpStream::connect(&listen).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut replies = BufReader::new(conn.try_clone().unwrap());
    let mut call = |id: u32, method: &str, params: J| -> J {
        writeln!(
            conn,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        replies.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("{method}: {line:?}"))
    };
    let init = call(1, "initialize", json!({"token": "repl-secret"}));
    assert!(init.get("result").is_some(), "initialize: {init}");
    let ack = call(2, "shutdown", json!({}));
    assert_eq!(ack["result"]["shutting_down"], json!(true), "{ack}");

    let status = a.child.wait().unwrap();
    assert!(status.success(), "a requested stop exits 0: {status:?}");
    wait_line(&log, "the lease was released");
}

/// Seeds an ontology with three versions and a certification: what the governance reads show.
fn seed_governance(m: &mut Mcp) {
    let who = json!({"subject": "admin", "roles": ["admin"]});
    let with = |extra: J| {
        let mut a = who.clone();
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    for t in ["Customer", "Order"] {
        m.tool(
            "remember",
            with(json!({"type_name": t, "properties": {"name": "x"}})),
        );
    }
    m.tool("discover_ontology", with(json!({})));
    m.tool(
        "certify_element",
        with(
            json!({"section": "classes", "element": "Customer", "kind": "certify",
                    "level": "gold", "valid_for_days": 30}),
        ),
    );
    m.tool(
        "remember",
        with(json!({"type_name": "Invoice", "properties": {"name": "x"}})),
    );
    m.tool("discover_ontology", with(json!({})));
}

/// What a node answers about governance, with the times left out (they are the same records).
fn governance_reads(m: &mut Mcp) -> (J, J) {
    let who = json!({"subject": "admin", "roles": ["admin"]});
    (
        m.tool("ontology_history", who.clone()),
        m.tool("certification_status", who),
    )
}

/// A fenced node reads the ontology's history and certifications and refuses every governance
/// write, writing nothing.
#[test]
fn a_fenced_node_reads_governance_and_refuses_its_writes() {
    let dir = tmp("gov-fenced");
    let mut m = Mcp::start(&dir, &[]);
    seed_governance(&mut m);
    let before = governance_reads(&mut m);
    assert_eq!(
        before.0["versions"].as_array().unwrap().len(),
        2,
        "{}",
        before.0
    );
    assert_eq!(before.1["certifications"][0]["state"], "certified");
    drop(m);
    std::fs::write(dir.join("REPL-TERM"), "4 fenced\n").unwrap();
    std::fs::write(dir.join("REPL-LEADER"), "10.0.0.9:7070\n").unwrap();
    let mut m = Mcp::start(&dir, &[]);
    assert_eq!(governance_reads(&mut m), before);
    let admin = |extra: J| {
        let mut a = json!({"subject": "admin", "roles": ["admin"]});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    for (tool, args) in [
        (
            "certify_element",
            admin(json!({"section": "classes", "element": "Customer", "kind": "revoke"})),
        ),
        (
            "adopt_term",
            admin(json!({"proposal": "00000000000000000000000000000001",
                         "refers_to": {"kind": "class", "class": "Customer"}})),
        ),
        (
            "review_proposal",
            admin(json!({"proposal": "00000000000000000000000000000001", "kind": "approve"})),
        ),
    ] {
        let res = m.request("tools/call", json!({"name": tool, "arguments": args}));
        assert_eq!(
            res["isError"],
            json!(true),
            "a fenced node took {tool}: {res}"
        );
        // a real write is refused by the node, not by its arguments
        if tool == "certify_element" {
            assert!(res.to_string().contains("NOT_LEADER"), "{res}");
        }
    }
    assert_eq!(
        governance_reads(&mut m),
        before,
        "a refused write changed governance"
    );
}

/// A standby that follows the leader and is promoted when it dies holds the same history,
/// impact reports, decisions and certifications.
#[test]
fn a_promoted_standby_has_the_leaders_governance() {
    let (ldir, sdir) = (tmp("gov-leader"), tmp("gov-standby"));
    let addr = format!("127.0.0.1:{}", free_port());
    let mut leader = Mcp::start(
        &ldir,
        &[
            "--replicate-listen",
            &addr,
            "--tcp-token",
            "repl-secret::admin",
        ],
    );
    seed_governance(&mut leader);
    let (mut f, rx) = follow(&sdir, &addr);
    wait_caught_up(&rx);
    let before = governance_reads(&mut leader);
    drop(leader);
    let _ = f.kill();
    let _ = f.wait();
    let mut promoted = Mcp::start(&sdir, &[]);
    assert_eq!(governance_reads(&mut promoted), before);
}
