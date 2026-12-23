//! MRFC-0080 R3a — the replication stream: a leader serves its storage
//! log over TCP to standbys that apply it with `apply_replicated`.
//!
//! Wire (`aikoql-repl/1`): the standby sends one JSON line
//! `{"proto","token","after"}`; the leader answers `{"ok":true}` or
//! `{"error":..}` and closes. Then leader → standby is a stream of tagged
//! messages — `1` + a raw WAL frame (self-delimiting, checksummed), `2` +
//! u64 LE leader seq (heartbeat), `3` + u32 LE len + reason (the log no
//! longer holds what the standby needs: re-bootstrap), `4` + an index
//! checkpoint (R3b: u64 water, u32 file count, per file u32 path len +
//! relative path + u64 size + bytes). Standby → leader is
//! a stream of u64 LE acked seqs; the leader releases its archive to the
//! slowest connected standby's ack.
//!
//! R4 — terms: each node keeps `{dir}/REPL-TERM` ("<term> <role>"). The
//! hello carries the standby's term, the `ok` the leader's. A standby
//! never takes frames from an older term; a leader that meets a newer one
//! was deposed — it persists `fenced` and refuses every client write.
//!
//! R4b — `sync_gate`: a client write returns only once a standby has
//! acked (applied + fsynced) its seq, or fails after the timeout.
//!
//! R4c — term history (`{dir}/REPL-HISTORY`, Postgres-timeline style:
//! one "<term> <first seq>" line per promotion). Hello and `ok` carry it;
//! a standby whose last frame the leader's history does not hold
//! (`diverged`), or whose position the log no longer holds, gets `5` + a
//! storage snapshot (checkpoint format) and re-bootstraps from it.

use crate::session::TcpAuthTable;
use aikoql_storage_v2::db::{CommitGate, Config, Db};
use aikoql_storage_v2::engine::StorageAdminApi;
use aikoql_storage_v2::wal::{decode_frame, encode_frame, FRAME_HEADER_LEN};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;

const PROTO: &str = "aikoql-repl/2";
const TAG_FRAME: u8 = 1;
const TAG_HEARTBEAT: u8 = 2;
const TAG_CHECKPOINT: u8 = 4;
const TAG_SNAPSHOT: u8 = 5;
/// How often a caught-up sender looks for a newer index checkpoint.
const CHECKPOINT_POLL: Duration = Duration::from_secs(1);
const MAX_CHECKPOINT_FILES: usize = 1 << 20;
const HEARTBEAT: Duration = Duration::from_secs(1);
/// A standby that hears nothing — not even a heartbeat — this long
/// reconnects: the leader is gone or the link is dead.
const LEADER_SILENCE: Duration = Duration::from_secs(5);
/// Trust-boundary bounds on lengths read off the wire.
const MAX_FRAME_PAYLOAD: usize = 256 << 20;
const MAX_LINE: usize = 4096;
/// Frames per log read.
const BATCH: usize = 256;
/// R3c — how long the leader waits for acks between sends while catching
/// a standby up, and while idle (the idle wait is the head poll).
const BUSY_ACK_WAIT: Duration = Duration::from_millis(1);
const IDLE_ACK_WAIT: Duration = Duration::from_millis(10);

/// R3c — one replication connection, plaintext or TLS (rustls). One
/// owner: a TLS connection cannot be split between a reader thread and a
/// writer thread, so each side reads and writes on one thread.
pub(crate) enum Link {
    Plain(TcpStream),
    Leader(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
    Standby(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Link {
    fn tcp(&self) -> &TcpStream {
        match self {
            Link::Plain(s) => s,
            Link::Leader(t) => &t.sock,
            Link::Standby(t) => &t.sock,
        }
    }
}

impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Link::Plain(s) => s.read(buf),
            Link::Leader(t) => t.read(buf),
            Link::Standby(t) => t.read(buf),
        }
    }
}

impl Write for Link {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Link::Plain(s) => s.write(buf),
            Link::Leader(t) => t.write(buf),
            Link::Standby(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Link::Plain(s) => s.flush(),
            Link::Leader(t) => t.flush(),
            Link::Standby(t) => t.flush(),
        }
    }
}

/// What a standby applies the stream to: a closed directory's `Db`
/// (`follow`) or a serving read replica's engine.
pub(crate) trait Replica {
    fn last_seq(&self) -> u64;
    fn apply(&self, seq: u64, ops: &[aikoql_storage_v2::wal::Op]) -> Result<(), String>;
    fn note_leader(&self, _addr: &str) {}
}

impl Replica for Db {
    fn last_seq(&self) -> u64 {
        Db::last_seq(self)
    }
    fn apply(&self, seq: u64, ops: &[aikoql_storage_v2::wal::Op]) -> Result<(), String> {
        self.apply_replicated(seq, ops)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl Replica for dyn StorageAdminApi {
    fn note_leader(&self, addr: &str) {
        // Publish the hint before applying frames so a reader that sees
        // replicated data immediately receives the same leader on a write.
        if let Some(reason) = self.fence_reason() {
            let role = reason.split(" (leader=").next().unwrap_or(&reason);
            if matches!(
                role,
                "this node is a standby"
                    | "this node is a read replica"
                    | "this node is an HA standby"
            ) {
                self.fence(format!("{role} (leader={addr})"));
            }
        }
    }

    fn last_seq(&self) -> u64 {
        StorageAdminApi::last_seq(self)
    }
    fn apply(&self, seq: u64, ops: &[aikoql_storage_v2::wal::Op]) -> Result<(), String> {
        self.apply_replicated(seq, ops)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl<T: Replica + ?Sized> Replica for Arc<T> {
    fn note_leader(&self, addr: &str) {
        (**self).note_leader(addr);
    }

    fn last_seq(&self) -> u64 {
        (**self).last_seq()
    }
    fn apply(&self, seq: u64, ops: &[aikoql_storage_v2::wal::Op]) -> Result<(), String> {
        (**self).apply(seq, ops)
    }
}

/// R4 — the term file inside the database directory.
pub(crate) const TERM_FILE: &str = "REPL-TERM";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Leader,
    Standby,
    /// Deposed by a newer term: reads only, until it rejoins as a standby.
    Fenced,
}

/// The node's (term, role); no file is term 0, leader — a node that
/// never replicated.
pub(crate) fn load_term(dir: &Path) -> std::io::Result<(u64, Role)> {
    let s = match std::fs::read_to_string(dir.join(TERM_FILE)) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((0, Role::Leader)),
        Err(e) => return Err(e),
    };
    let bad = || {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("unreadable {TERM_FILE}: {s:?}"),
        )
    };
    let (term, role) = s.trim().split_once(' ').ok_or_else(bad)?;
    let role = match role {
        "leader" => Role::Leader,
        "standby" => Role::Standby,
        "fenced" => Role::Fenced,
        _ => return Err(bad()),
    };
    Ok((term.parse().map_err(|_| bad())?, role))
}

/// Durable on return (tmp → fsync → rename → dir fsync): a lost or torn
/// write must never unfence a node or forget a term.
pub(crate) fn store_term(dir: &Path, term: u64, role: Role) -> std::io::Result<()> {
    let role = match role {
        Role::Leader => "leader",
        Role::Standby => "standby",
        Role::Fenced => "fenced",
    };
    write_durable(dir, TERM_FILE, &format!("{term} {role}\n"))
}

fn write_durable(dir: &Path, name: &str, contents: &str) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// R4c — the term history file inside the database directory.
pub(crate) const HISTORY_FILE: &str = "REPL-HISTORY";

/// (term, first seq written under it), oldest first. No file is one
/// timeline: term 0 from seq 1.
pub(crate) type History = Vec<(u64, u64)>;

pub(crate) fn load_history(dir: &Path) -> std::io::Result<History> {
    let s = match std::fs::read_to_string(dir.join(HISTORY_FILE)) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![(0, 1)]),
        Err(e) => return Err(e),
    };
    s.lines()
        .map(|l| {
            l.split_once(' ')
                .and_then(|(t, q)| Some((t.parse().ok()?, q.parse().ok()?)))
                .ok_or_else(|| {
                    std::io::Error::new(
                        ErrorKind::InvalidData,
                        format!("unreadable {HISTORY_FILE}: {l:?}"),
                    )
                })
        })
        .collect()
}

fn store_history(dir: &Path, history: &[(u64, u64)]) -> std::io::Result<()> {
    let body: String = history.iter().map(|(t, q)| format!("{t} {q}\n")).collect();
    write_durable(dir, HISTORY_FILE, &body)
}

/// R4c — is a standby whose history is `theirs` and whose last frame is
/// `after` off our timeline? Its last frame's term must be one we had,
/// and we must not have moved past that term before `after`.
pub(crate) fn diverged(ours: &[(u64, u64)], theirs: &[(u64, u64)], after: u64) -> bool {
    let term = theirs
        .iter()
        .rev()
        .find(|(_, first)| *first <= after)
        .map_or(0, |(t, _)| *t);
    match ours.iter().position(|(t, _)| *t == term) {
        None => true,
        Some(i) => ours.get(i + 1).is_some_and(|(_, next)| after >= *next),
    }
}

/// R4d — the client address of the newest leader this node knows: its
/// own `--advertise` on a leader, its leader's on a standby, the deposing
/// leader's on a fenced node (the NOT_LEADER hint).
pub(crate) const LEADER_FILE: &str = "REPL-LEADER";

pub(crate) fn load_leader(dir: &Path) -> Option<String> {
    let addr = std::fs::read_to_string(dir.join(LEADER_FILE)).ok()?;
    Some(addr.trim().to_string()).filter(|a| valid_addr(a))
}

pub(crate) fn store_leader(dir: &Path, addr: &str) -> std::io::Result<()> {
    write_durable(dir, LEADER_FILE, &format!("{addr}\n"))
}

/// Trust boundary: the hint arrives off the wire and is echoed to
/// clients — a bounded host:port-ish token, nothing else.
pub(crate) fn valid_addr(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= 255
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c))
}

/// " (leader=ADDR)" for a fence reason, when the address is known.
pub(crate) fn leader_hint(dir: &Path) -> String {
    load_leader(dir)
        .map(|a| format!(" (leader={a})"))
        .unwrap_or_default()
}

/// `serve` on a standby is its promotion: it takes the next term, which
/// starts right after the last frame it holds (recorded before the kernel
/// opens and writes under the new term).
pub(crate) fn claim_leadership(dir: &Path) -> std::io::Result<(u64, Role)> {
    match load_term(dir)? {
        (term, Role::Standby) => {
            claim_term(dir, term + 1)?;
            Ok((term + 1, Role::Leader))
        }
        other => Ok(other),
    }
}

/// Make `dir` the leader at `term` (R5a: the lease's term), starting the
/// term right after the last frame it holds. The directory must be closed.
pub(crate) fn claim_term(dir: &Path, term: u64) -> std::io::Result<()> {
    let last = Db::open(Config::new(dir.to_path_buf()))
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .last_seq();
    let mut history = load_history(dir)?;
    history.retain(|(t, _)| *t < term); // a crash-retried claim
    history.push((term, last + 1));
    store_history(dir, &history)?;
    // the old leader's address must never be served as ours
    match std::fs::remove_file(dir.join(LEADER_FILE)) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    store_term(dir, term, Role::Leader)
}

/// The standby loop shared by the `follow` subcommand and the HA agent:
/// open the db, follow `leader`, re-bootstrap when told (R4c), until
/// `stop` (Ok) or a fatal end (Err). Shipped index checkpoints land in
/// `ckpt`.
pub(crate) fn follow_loop(
    dir: &Path,
    leader: &str,
    token: &str,
    ckpt: &Path,
    stop: &AtomicBool,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> Result<(), String> {
    loop {
        let standby = Db::open(Config::new(dir.to_path_buf()))
            .map_err(|e| format!("open standby {}: {e}", dir.display()))?;
        eprintln!(
            "following {leader} into {} from seq {}",
            dir.display(),
            standby.last_seq()
        );
        match follow(leader, token, &standby, dir, Some(ckpt), stop, tls)? {
            Followed::Stopped => return Ok(()),
            // a diverged tail or a released position — swap in the
            // leader's snapshot and follow on from it
            Followed::Rebootstrap { term, history } => {
                drop(standby);
                rebootstrap(dir, term, &history)?;
                eprintln!("standby re-bootstrapped from the leader's snapshot");
            }
        }
    }
}

/// R4b — the highest seq any standby has acked.
#[derive(Default)]
pub(crate) struct Acked {
    seq: Mutex<u64>,
    cv: Condvar,
    /// R3c-2 — each connected standby: (peer address, acked seq). The
    /// slowest one bounds log release; all of them feed the lag series.
    standbys: Mutex<HashMap<u64, (String, u64)>>,
}

/// R3c-2 — the serving leader's acks, for the /metrics scrape (set once
/// by `serve`; each test leader keeps its own).
pub(crate) static LEADER: std::sync::OnceLock<Arc<Acked>> = std::sync::OnceLock::new();

/// PROD-5 — the connected standbys (and the archive, which holds the log
/// like one) as `/status` reports them: peer, acked seq, frames behind.
pub(crate) fn standbys_json(acked: &Acked, head: u64) -> serde_json::Value {
    // justified: Mutex poison is unrecoverable
    let standbys = acked.standbys.lock().unwrap();
    let mut rows: Vec<_> = standbys.iter().collect();
    rows.sort_by_key(|(id, _)| **id);
    rows.into_iter()
        .map(|(_, (peer, seq))| {
            serde_json::json!({"peer": peer, "acked_seq": seq,
                               "lag_frames": head.saturating_sub(*seq)})
        })
        .collect()
}

/// R3c-2 — the replication series in Prometheus text format: the head,
/// the connected standbys, and per standby the frames it has not acked.
pub(crate) fn metrics(acked: &Acked, head: u64) -> String {
    // justified: Mutex poison is unrecoverable
    let standbys = acked.standbys.lock().unwrap();
    let mut out = format!(
        "# HELP aikoql_replication_head_seq The newest committed log seq on this leader.\n\
         # TYPE aikoql_replication_head_seq gauge\n\
         aikoql_replication_head_seq {head}\n\
         # HELP aikoql_replication_standbys Standbys connected to this leader.\n\
         # TYPE aikoql_replication_standbys gauge\n\
         aikoql_replication_standbys {}\n\
         # HELP aikoql_replication_standby_lag_frames Frames a standby has not acked.\n\
         # TYPE aikoql_replication_standby_lag_frames gauge\n",
        standbys.len()
    );
    let mut rows: Vec<_> = standbys.iter().collect();
    rows.sort_by_key(|(id, _)| **id);
    for (id, (peer, seq)) in rows {
        out.push_str(&format!(
            "aikoql_replication_standby_lag_frames{{standby=\"{id}\",peer=\"{peer}\"}} {}\n",
            head.saturating_sub(*seq)
        ));
    }
    out
}

impl Acked {
    /// R6 — hold log release at `seq` for a non-connection consumer (the
    /// archiver), shown as `label` in the lag series.
    /// AK-7: true when no standby (and no archive) holds the log: nothing would ever release it.
    pub(crate) fn has_no_consumer(&self) -> bool {
        // justified: Mutex poison is unrecoverable
        self.standbys.lock().unwrap().is_empty()
    }

    pub(crate) fn hold(&self, id: u64, label: &str, seq: u64) {
        // justified: Mutex poison is unrecoverable
        self.standbys
            .lock()
            .unwrap()
            .insert(id, (label.to_string(), seq));
    }

    /// The slowest consumer's seq — what the log may be released to.
    pub(crate) fn slowest(&self) -> u64 {
        // justified: Mutex poison is unrecoverable
        let standbys = self.standbys.lock().unwrap();
        standbys.values().map(|(_, seq)| *seq).min().unwrap_or(0)
    }

    /// PROD-3 — wait until a standby acked `seq`, at most `timeout`;
    /// true = it did. Seq 0 (an empty store) is held by everyone.
    pub(crate) fn wait(&self, seq: u64, timeout: Duration) -> bool {
        // justified: Mutex poison is unrecoverable
        let guard = self.seq.lock().unwrap();
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |a| *a < seq)
            .unwrap();
        *guard >= seq
    }

    fn record(&self, seq: u64) {
        // justified: Mutex poison is unrecoverable
        let mut acked = self.seq.lock().unwrap();
        if seq > *acked {
            *acked = seq;
            self.cv.notify_all();
        }
    }
}

/// R4b — the commit gate: wait until a standby acked `seq`, at most
/// `timeout`.
pub(crate) fn sync_gate(acked: Arc<Acked>, timeout: Duration) -> CommitGate {
    Box::new(move |seq| {
        if acked.wait(seq, timeout) {
            Ok(())
        } else {
            Err(format!(
                "no standby acked seq {seq} within {} ms",
                timeout.as_millis()
            ))
        }
    })
}

/// MRFC-0080 R3b — the leader's index checkpoint directory, shipped to
/// standbys whenever its water moves. `lock` is held by every checkpoint
/// writer: the sender never reads a directory mid-swap.
#[derive(Clone)]
pub(crate) struct ShippedCheckpoint {
    pub(crate) dir: PathBuf,
    pub(crate) lock: Arc<Mutex<()>>,
}

/// Serve the replication stream until `stop`. Every standby must present
/// a `--tcp-token` carrying the `admin` role: the stream is the whole
/// database, across tenants.
pub(crate) fn serve_replication(
    listener: TcpListener,
    source: Arc<dyn StorageAdminApi>,
    auth: Arc<TcpAuthTable>,
    stop: Arc<AtomicBool>,
    checkpoint: Option<ShippedCheckpoint>,
    dir: PathBuf,
    acked: Arc<Acked>,
    tls: Option<Arc<rustls::ServerConfig>>,
) {
    if let Err(e) = listener.set_nonblocking(true) {
        warn!("replication listener: {e}");
        return;
    }
    let next_id = AtomicU64::new(0);
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let (source, auth, stop, ckpt, dir, acked, tls) = (
                    source.clone(),
                    auth.clone(),
                    stop.clone(),
                    checkpoint.clone(),
                    dir.clone(),
                    acked.clone(),
                    tls.clone(),
                );
                std::thread::spawn(move || {
                    let served = serve_standby(
                        stream,
                        id,
                        &*source,
                        &auth,
                        peer.to_string(),
                        &stop,
                        ckpt.as_ref(),
                        &dir,
                        &acked,
                        tls,
                    );
                    if let Err(e) = served {
                        warn!("replication standby {id}: {e}");
                    }
                    // justified: Mutex poison is unrecoverable
                    acked.standbys.lock().unwrap().remove(&id);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => warn!("replication accept: {e}"),
        }
    }
}

fn serve_standby(
    stream: TcpStream,
    id: u64,
    source: &dyn StorageAdminApi,
    auth: &TcpAuthTable,
    peer: String,
    stop: &AtomicBool,
    checkpoint: Option<&ShippedCheckpoint>,
    dir: &Path,
    acked: &Acked,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(LEADER_SILENCE))?;
    let mut w = match tls {
        // R3c: the handshake runs on the first read (the hello line)
        Some(cfg) => Link::Leader(Box::new(rustls::StreamOwned::new(
            rustls::ServerConnection::new(cfg).map_err(std::io::Error::other)?,
            stream,
        ))),
        None => Link::Plain(stream),
    };
    let hello: serde_json::Value = serde_json::from_slice(&read_line(&mut w)?)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    let token = hello["token"].as_str().unwrap_or_default();
    let admitted_as = auth.lookup(token);
    let admin = admitted_as
        .as_ref()
        .is_some_and(|i| i.roles.iter().any(|r| r == "admin"));
    let after = hello["after"].as_u64();
    let their_term = hello["term"].as_u64().unwrap_or(0);
    let theirs: History = serde_json::from_value(hello["history"].clone()).unwrap_or_default();
    let (term, role) = load_term(dir)?;
    let refusal = if hello["proto"] != PROTO {
        Some(format!(
            "replication refused: protocol {} (this leader: {PROTO})",
            hello["proto"]
        ))
    } else if !admin {
        Some("replication refused: the token is unknown or lacks the admin role".to_string())
    } else if after.is_none() {
        Some("replication refused: no resume seq".to_string())
    } else if role == Role::Fenced {
        Some(format!(
            "replication refused: this node is fenced at term {term}"
        ))
    } else if their_term > term {
        // the standby has followed a newer leader: this one was deposed
        if let Some(addr) = hello["leader"].as_str().filter(|a| valid_addr(a)) {
            store_leader(dir, addr)?;
        }
        store_term(dir, their_term, Role::Fenced)?;
        source.fence(format!(
            "deposed by replication term {their_term}{}",
            leader_hint(dir)
        ));
        warn!(
            term,
            their_term, "a standby carries a newer term: this node is fenced"
        );
        Some(format!(
            "replication refused: this leader's term {term} is older than the standby's {their_term} — it is now fenced"
        ))
    } else {
        None
    };
    if let Some(reason) = refusal {
        w.write_all(format!("{}\n", serde_json::json!({ "error": reason })).as_bytes())?;
        return Ok(());
    }
    let mut sent = after.unwrap_or(0);
    let ours = load_history(dir)?;
    // a standby ahead of our head holds frames we never wrote
    let rebootstrap = diverged(&ours, &theirs, sent) || sent > source.last_seq();
    let advertised_leader = load_leader(dir);
    let ok = serde_json::json!({
        "ok": true,
        "term": term,
        "history": ours,
        "rebootstrap": rebootstrap,
        "leader": advertised_leader,
    });
    w.write_all(format!("{ok}\n").as_bytes())?;
    if rebootstrap {
        warn!(
            standby = id,
            after = sent,
            "the standby's tail diverged from this history: shipping a snapshot"
        );
        return send_snapshot(&mut w, source, dir, id);
    }
    // justified: Mutex poison is unrecoverable
    acked.standbys.lock().unwrap().insert(id, (peer, sent));

    // R3c: acks are read on this thread, between sends — a TLS connection
    // has one owner — and the ack wait doubles as the idle poll.
    let mut ack_buf = Vec::new();
    let mut released = 0;
    let mut last_send = Instant::now();
    let mut shipped_water = None;
    let mut last_ckpt_look = Instant::now() - CHECKPOINT_POLL;
    while !stop.load(Ordering::Relaxed) {
        // AK-5: the stream is the whole database; a token the operator removed (or re-issued with other roles) ends it, it does not outlive its token
        if let Some(i) = &admitted_as {
            if !auth.still_holds(token, i) {
                warn!(
                    standby = id,
                    "replication stream ended: the standby's token was revoked or changed"
                );
                return Ok(());
            }
        }
        // justified: Mutex poison is unrecoverable
        let slowest = acked.slowest();
        if slowest > released {
            if let Err(e) = source.release_log(slowest) {
                warn!("release replication log to {slowest}: {e}");
            }
            released = slowest;
        }
        let head = source.last_seq();
        if head > sent {
            let frames = match source.log_since(sent, BATCH) {
                Ok(f) => f,
                Err(e) => {
                    warn!(
                        standby = id,
                        "replication log gap ({e}): shipping a snapshot"
                    );
                    return send_snapshot(&mut w, source, dir, id);
                }
            };
            // A cascading replica may learn the real leader after a
            // downstream handshake. Restart that handshake before sending
            // any frames collected with the updated leader.
            if load_leader(dir) != advertised_leader {
                return Ok(());
            }
            let mut buf = Vec::new();
            for f in frames {
                buf.push(TAG_FRAME);
                buf.extend_from_slice(
                    &encode_frame(f.seq, &f.ops)
                        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?,
                );
                sent = f.seq;
            }
            w.write_all(&buf)?;
            last_send = Instant::now();
            if !poll_acks(&mut w, &mut ack_buf, BUSY_ACK_WAIT, id, acked)? {
                return Ok(());
            }
        } else {
            // R3b: only when caught up — every frame up to the head precedes
            // the checkpoint on the wire, so its water is already applied.
            if let Some(c) = checkpoint {
                if last_ckpt_look.elapsed() >= CHECKPOINT_POLL {
                    last_ckpt_look = Instant::now();
                    if let Some(water) = send_checkpoint(&mut w, c, shipped_water)? {
                        shipped_water = Some(water);
                        last_send = Instant::now();
                    }
                }
            }
            if last_send.elapsed() >= HEARTBEAT {
                if load_leader(dir) != advertised_leader {
                    return Ok(());
                }
                let mut msg = vec![TAG_HEARTBEAT];
                msg.extend_from_slice(&head.to_le_bytes());
                w.write_all(&msg)?;
                last_send = Instant::now();
            }
            // shortcut: polls the log head every 10 ms (here, waiting for
            // acks); a commit notify from the Db replaces it when replication
            // lag must drop below.
            if !poll_acks(&mut w, &mut ack_buf, IDLE_ACK_WAIT, id, acked)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Wait up to `wait` for acks (u64 LE each, possibly split across
/// reads) and record the newest. False once the standby closed the link.
fn poll_acks(
    link: &mut Link,
    buf: &mut Vec<u8>,
    wait: Duration,
    id: u64,
    acked: &Acked,
) -> std::io::Result<bool> {
    link.tcp().set_read_timeout(Some(wait))?;
    let mut chunk = [0u8; 4096];
    match link.read(&mut chunk) {
        Ok(0) => return Ok(false),
        Ok(n) => buf.extend_from_slice(&chunk[..n]),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            ) =>
        {
            return Ok(true)
        }
        Err(e) => return Err(e),
    }
    let whole = buf.len() / 8 * 8;
    let newest = buf[..whole]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .max();
    buf.drain(..whole);
    if let Some(seq) = newest {
        // justified: Mutex poison is unrecoverable
        if let Some(entry) = acked.standbys.lock().unwrap().get_mut(&id) {
            entry.1 = seq;
        }
        acked.record(seq);
    }
    Ok(true)
}

/// Send the checkpoint when it is complete and its water differs from
/// `shipped`; returns the water sent.
fn send_checkpoint(
    w: &mut Link,
    c: &ShippedCheckpoint,
    shipped: Option<u64>,
) -> std::io::Result<Option<u64>> {
    // justified: Mutex poison is unrecoverable
    let _g = c.lock.lock().unwrap();
    if !c.dir.join("COMPLETE").exists() {
        return Ok(None);
    }
    let water: u64 = match std::fs::read_to_string(c.dir.join("water.txt"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
    {
        Some(w) if Some(w) != shipped => w,
        _ => return Ok(None),
    };
    send_dir(w, TAG_CHECKPOINT, water, &c.dir)?;
    Ok(Some(water))
}

/// R4c — snapshot the storage into `{dir}.ship-{id}` and send it as a
/// tagged directory; the standby re-bootstraps from it.
fn send_snapshot(
    w: &mut Link,
    source: &dyn StorageAdminApi,
    dir: &Path,
    id: u64,
) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!("{}.ship-{id}", dir.display()));
    let _ = std::fs::remove_dir_all(&tmp);
    let sent = source
        .snapshot_to(&tmp)
        .map_err(|e| std::io::Error::other(e.to_string()))
        .and_then(|_| send_dir(w, TAG_SNAPSHOT, 0, &tmp));
    let _ = std::fs::remove_dir_all(&tmp);
    sent
}

/// `tag` + u64 `water` + u32 file count + per file (u32 path len, path,
/// u64 size, bytes).
fn send_dir(w: &mut Link, tag: u8, water: u64, dir: &Path) -> std::io::Result<()> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    let mut head = vec![tag];
    head.extend_from_slice(&water.to_le_bytes());
    head.extend_from_slice(&(files.len() as u32).to_le_bytes());
    w.write_all(&head)?;
    for (rel, path) in files {
        let mut f = std::fs::File::open(&path)?;
        let size = f.metadata()?.len();
        let mut entry = (rel.len() as u32).to_le_bytes().to_vec();
        entry.extend_from_slice(rel.as_bytes());
        entry.extend_from_slice(&size.to_le_bytes());
        w.write_all(&entry)?;
        // shortcut: ships the whole checkpoint each time its water moves;
        // send only changed files (by name + size) once indexes get large.
        let copied = std::io::copy(&mut (&mut f).take(size), w)?;
        if copied != size {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "file shrank while shipping",
            ));
        }
    }
    Ok(())
}

/// Every file under `dir`, as ('/'-joined path relative to `root`, path).
pub(crate) fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let path = e?.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let parts: Vec<String> = rel
                .iter()
                .map(|c| c.to_string_lossy().into_owned())
                .collect();
            out.push((parts.join("/"), path));
        }
    }
    Ok(())
}

/// Receive a shipped directory into `{dir}.recv`, then swap it in as
/// `dir` — a crash mid-swap leaves none, never a torn one. `None`: read
/// and discard. `marker`: a file the directory must hold to be complete.
fn receive_dir(r: &mut Reader, dir: Option<&Path>, marker: Option<&str>) -> Result<u64, End> {
    let mut b8 = [0u8; 8];
    let mut b4 = [0u8; 4];
    r.fill(&mut b8)?;
    let water = u64::from_le_bytes(b8);
    r.fill(&mut b4)?;
    let count = u32::from_le_bytes(b4) as usize;
    if count > MAX_CHECKPOINT_FILES {
        return Err(End::Fatal(format!(
            "checkpoint of {count} files exceeds the bound"
        )));
    }
    let fatal = |e: std::io::Error| End::Fatal(format!("store checkpoint: {e}"));
    let tmp = dir.map(|d| PathBuf::from(format!("{}.recv", d.display())));
    if let Some(t) = &tmp {
        let _ = std::fs::remove_dir_all(t);
        std::fs::create_dir_all(t).map_err(fatal)?;
    }
    let mut chunk = vec![0u8; 64 << 10];
    for _ in 0..count {
        r.fill(&mut b4)?;
        let len = u32::from_le_bytes(b4) as usize;
        if len > MAX_LINE {
            return Err(End::Fatal("checkpoint path too long".into()));
        }
        let mut rel = vec![0u8; len];
        r.fill(&mut rel)?;
        let rel = String::from_utf8(rel)
            .map_err(|_| End::Fatal("checkpoint path is not UTF-8".into()))?;
        // trust boundary: plain relative components only — never `..`, a
        // root or a drive prefix that would write outside the directory
        let rel_path = Path::new(&rel);
        if rel.is_empty()
            || !rel_path
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(End::Fatal(format!(
                "checkpoint path {rel:?} is not a plain relative path"
            )));
        }
        r.fill(&mut b8)?;
        let mut left = u64::from_le_bytes(b8);
        let mut out = match &tmp {
            Some(t) => {
                let p = t.join(rel_path);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).map_err(fatal)?;
                }
                Some(std::fs::File::create(p).map_err(fatal)?)
            }
            None => None,
        };
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            r.fill(&mut chunk[..n])?;
            if let Some(f) = out.as_mut() {
                f.write_all(&chunk[..n]).map_err(fatal)?;
            }
            left -= n as u64;
        }
        if let Some(f) = out {
            f.sync_all().map_err(fatal)?;
        }
    }
    if let (Some(dir), Some(tmp)) = (dir, tmp) {
        if let Some(m) = marker.filter(|m| !tmp.join(m).exists()) {
            return Err(End::Fatal(format!(
                "{} arrived without its {m} marker",
                dir.display()
            )));
        }
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(fatal)?;
        }
        std::fs::rename(&tmp, dir).map_err(fatal)?;
    }
    Ok(water)
}

/// How one connection ended, from the standby's side.
enum End {
    /// `stop` was raised.
    Stopped,
    /// The link failed — reconnect.
    Retry(String),
    /// The leader refused us, cannot serve our position, or sent a frame
    /// we cannot apply — reconnecting would only repeat it.
    Fatal(String),
    /// R4c — a snapshot landed in `{dir}.rejoin`.
    Rebootstrap { term: u64, history: History },
}

/// How `follow` ended without an error.
#[derive(Debug)]
pub(crate) enum Followed {
    /// `stop` was raised.
    Stopped,
    /// R4c — the leader shipped a snapshot (our tail diverged, or the log
    /// no longer holds our position): close the db, `rebootstrap`, follow
    /// again.
    Rebootstrap { term: u64, history: History },
}

fn sibling(dir: &Path, ext: &str) -> PathBuf {
    PathBuf::from(format!("{}.{ext}", dir.display()))
}

/// MRFC-0080 standby reads — `serve --follow`: apply the leader's stream
/// into this read replica's open engine (fenced: writes answer
/// NOT_LEADER) and catch the kernel up every 100 ms, so reads — and the
/// index maintainer, through the broadcast events — follow the leader.
/// A shipped snapshot cannot be swapped under a live kernel: it is
/// recorded in `{dir}.rejoin.json` and the replica exits 75 for its
/// supervisor; the restart finishes the re-bootstrap.
pub(crate) fn serve_replica(
    kernel: Arc<aikoql_kernel::Kernel>,
    admin: Arc<dyn StorageAdminApi>,
    leader: String,
    token: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    dir: PathBuf,
) {
    let (a, d) = (admin.clone(), dir.clone());
    std::thread::spawn(move || {
        let stop = AtomicBool::new(false);
        if let Err(e) = follow_into(&leader, &token, &a, &d, None, &stop, tls.as_ref()) {
            eprintln!("follow stopped: {e}");
            std::process::exit(1);
        }
    });
    catch_up_loop(kernel, admin, dir, "this node is a read replica");
}

/// A serving standby's stream into its open engine, until `stop`. A
/// shipped snapshot cannot be swapped under a live kernel: it is recorded
/// in `{dir}.rejoin.json` and the process exits 75 for its supervisor —
/// the restart finishes the re-bootstrap (`finish_rebootstrap`).
pub(crate) fn follow_into(
    leader: &str,
    token: &str,
    replica: &Arc<dyn StorageAdminApi>,
    dir: &Path,
    checkpoint: Option<&Path>,
    stop: &AtomicBool,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> Result<(), String> {
    match follow(leader, token, replica, dir, checkpoint, stop, tls)? {
        Followed::Rebootstrap { term, history } => {
            let pending = serde_json::json!({ "term": term, "history": history });
            let parent = dir.parent().unwrap_or(Path::new("."));
            let name = format!(
                "{}.rejoin.json",
                dir.file_name().unwrap_or_default().to_string_lossy()
            );
            write_durable(parent, &name, &pending.to_string())
                .map_err(|e| format!("record the re-bootstrap: {e}"))?;
            eprintln!(
                "standby: the leader shipped a snapshot — exiting to re-bootstrap on restart"
            );
            std::process::exit(75);
        }
        Followed::Stopped => Ok(()),
    }
}

/// A serving standby's kernel follows its store: `catch_up` every 100 ms,
/// and the NOT_LEADER hint (`role` + the leader's address) refreshed
/// whenever the leader changes.
pub(crate) fn catch_up_loop(
    kernel: Arc<aikoql_kernel::Kernel>,
    admin: Arc<dyn StorageAdminApi>,
    dir: PathBuf,
    role: &'static str,
) {
    std::thread::spawn(move || {
        let mut hint = None;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let now = load_leader(&dir);
            if now != hint {
                if let Some(addr) = &now {
                    admin.note_leader(addr);
                }
                hint = now;
            }
            if let Err(e) = kernel.catch_up() {
                warn!("standby: catch up ({role}): {e}");
            }
        }
    });
}

/// Finish a re-bootstrap a read replica recorded before exiting (see
/// `serve_replica`).
pub(crate) fn finish_rebootstrap(dir: &Path) -> Result<(), String> {
    let pending = sibling(dir, "rejoin.json");
    let Ok(body) = std::fs::read_to_string(&pending) else {
        return Ok(());
    };
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("{}: {e}", pending.display()))?;
    // the shipped snapshot is removed last, after the swap: with it gone the swap already happened (a crash before the record was cleared), so only the record is left to remove
    if !sibling(dir, "rejoin").exists() {
        return std::fs::remove_file(&pending).map_err(|e| format!("{}: {e}", pending.display()));
    }
    let term = v["term"].as_u64().unwrap_or(0);
    let history: History = serde_json::from_value(v["history"].clone()).unwrap_or_default();
    rebootstrap(dir, term, &history)?;
    std::fs::remove_file(&pending).map_err(|e| format!("{}: {e}", pending.display()))?;
    eprintln!("read replica: re-bootstrapped from the leader's snapshot");
    Ok(())
}

/// R4c — replace the standby at `dir` (closed) with the snapshot in
/// `{dir}.rejoin`, carrying the leader's term and history. A crash
/// between the two renames leaves no `dir`: the next `follow` starts
/// empty and is re-bootstrapped again — never a mixed history.
pub(crate) fn rebootstrap(dir: &Path, term: u64, history: &[(u64, u64)]) -> Result<(), String> {
    let (snap, new, old) = (
        sibling(dir, "rejoin"),
        sibling(dir, "new"),
        sibling(dir, "old"),
    );
    let _ = std::fs::remove_dir_all(&new);
    drop(
        aikoql_storage_v2::snapshot::restore_from(&snap, new.clone())
            .map_err(|e| format!("restore the leader's snapshot: {e}"))?,
    );
    let io = |e: std::io::Error| format!("re-bootstrap {}: {e}", dir.display());
    store_history(&new, history).map_err(io)?;
    store_term(&new, term, Role::Standby).map_err(io)?;
    if let Some(addr) = load_leader(dir) {
        store_leader(&new, &addr).map_err(io)?;
    }
    let _ = std::fs::remove_dir_all(&old);
    if dir.exists() {
        std::fs::rename(dir, &old).map_err(io)?;
    }
    std::fs::rename(&new, dir).map_err(io)?;
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&snap);
    // the index checkpoint described the replaced history
    let _ = std::fs::remove_dir_all(sibling(dir, "ckpt"));
    Ok(())
}

/// Follow the leader at `addr` into `standby` until `stop` (Ok) or a fatal
/// end (Err): a refusal, a gap that needs a re-bootstrap, a bad frame.
/// Link failures reconnect with backoff, resuming from `last_seq`.
/// `checkpoint`: where shipped index checkpoints land (R3b) — the
/// standby's `{dir}.ckpt`, which `serve` resumes from at promotion.
pub(crate) fn follow(
    addr: &str,
    token: &str,
    standby: &dyn Replica,
    dir: &Path,
    checkpoint: Option<&Path>,
    stop: &AtomicBool,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> Result<Followed, String> {
    let mut backoff = Duration::from_millis(100);
    while !stop.load(Ordering::Relaxed) {
        match follow_once(addr, token, standby, dir, checkpoint, stop, tls) {
            End::Stopped => return Ok(Followed::Stopped),
            End::Rebootstrap { term, history } => {
                return Ok(Followed::Rebootstrap { term, history })
            }
            End::Fatal(e) => return Err(e),
            End::Retry(e) => {
                warn!("replication link to {addr}: {e} — reconnecting");
                let until = Instant::now() + backoff;
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                backoff = (backoff * 2).min(LEADER_SILENCE);
            }
        }
    }
    Ok(Followed::Stopped)
}

fn follow_once(
    addr: &str,
    token: &str,
    standby: &dyn Replica,
    dir: &Path,
    checkpoint: Option<&Path>,
    stop: &AtomicBool,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> End {
    let (own_term, role) = match load_term(dir) {
        Ok(t) => t,
        Err(e) => return End::Fatal(format!("read {TERM_FILE}: {e}")),
    };
    let s = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => return End::Retry(format!("connect: {e}")),
    };
    // the TLS handshake completes inside the hello write: give it the
    // full silence budget, then drop to short reads for `stop`
    if let Err(e) = s.set_read_timeout(Some(LEADER_SILENCE)) {
        return End::Retry(e.to_string());
    }
    let mut s = match tls {
        Some(cfg) => {
            let conn = crate::tls::server_name(addr).and_then(|name| {
                rustls::ClientConnection::new(cfg.clone(), name).map_err(|e| e.to_string())
            });
            match conn {
                Ok(c) => Link::Standby(Box::new(rustls::StreamOwned::new(c, s))),
                Err(e) => return End::Fatal(format!("TLS: {e}")),
            }
        }
        None => Link::Plain(s),
    };
    let hello = serde_json::json!({
        "proto": PROTO,
        "token": token,
        "after": standby.last_seq(),
        "term": own_term,
        "leader": load_leader(dir),
        "history": match load_history(dir) {
            Ok(h) => h,
            Err(e) => return End::Fatal(format!("read {HISTORY_FILE}: {e}")),
        },
    });
    if let Err(e) = s.write_all(format!("{hello}\n").as_bytes()) {
        return link_end(e, "handshake");
    }
    // short reads so `stop` is seen promptly; silence is judged separately
    if let Err(e) = s.tcp().set_read_timeout(Some(Duration::from_millis(100))) {
        return End::Retry(e.to_string());
    }
    let mut reported = 0;
    let mut r = Reader {
        s,
        stop,
        heard: Instant::now(),
    };
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        if let Err(end) = r.fill(&mut b) {
            return end;
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > MAX_LINE {
            return End::Fatal("leader handshake line too long".into());
        }
    }
    let reply: serde_json::Value = match serde_json::from_slice(&line) {
        Ok(v) => v,
        Err(e) => return End::Fatal(format!("leader handshake unreadable: {e}")),
    };
    if let Some(e) = reply["error"].as_str() {
        return End::Fatal(e.to_string());
    }
    let term = reply["term"].as_u64().unwrap_or(0);
    if term < own_term {
        return End::Fatal(format!(
            "refused a stale leader: its term {term} is older than this node's {own_term}"
        ));
    }
    let history: History = serde_json::from_value(reply["history"].clone()).unwrap_or_default();
    // a hint, not data: kept across a re-bootstrap (`rebootstrap` copies it)
    if let Some(addr) = reply["leader"].as_str().filter(|a| valid_addr(a)) {
        if load_leader(dir).as_deref() != Some(addr) {
            if let Err(e) = store_leader(dir, addr) {
                return End::Fatal(format!("store {LEADER_FILE}: {e}"));
            }
        }
        standby.note_leader(addr);
    }
    // a re-bootstrap writes term + history only with the new data: until
    // then this node keeps the history its (diverged) frames belong to
    if reply["rebootstrap"] != true {
        if let Err(e) = store_history(dir, &history) {
            return End::Fatal(format!("store {HISTORY_FILE}: {e}"));
        }
        if (term, role) != (own_term, Role::Standby) {
            if let Err(e) = store_term(dir, term, Role::Standby) {
                return End::Fatal(format!("store {TERM_FILE}: {e}"));
            }
        }
    }
    loop {
        let mut tag = [0u8; 1];
        if let Err(end) = r.fill(&mut tag) {
            return end;
        }
        match tag[0] {
            TAG_FRAME => {
                let mut frame = vec![0u8; FRAME_HEADER_LEN];
                if let Err(end) = r.fill(&mut frame) {
                    return end;
                }
                // payload_len sits after magic 4 + version 2 + type 1 + seq 8
                let len = u32::from_le_bytes([frame[15], frame[16], frame[17], frame[18]]) as usize;
                if len > MAX_FRAME_PAYLOAD {
                    return End::Fatal(format!("frame payload {len} bytes exceeds the bound"));
                }
                frame.resize(FRAME_HEADER_LEN + len + 8, 0);
                if let Err(end) = r.fill(&mut frame[FRAME_HEADER_LEN..]) {
                    return end;
                }
                let f = match decode_frame(&frame) {
                    Ok((f, _)) => f,
                    Err(e) => return End::Fatal(format!("bad frame from the leader: {e}")),
                };
                if let Err(e) = standby.apply(f.seq, &f.ops) {
                    return End::Fatal(format!("apply frame {}: {e}", f.seq));
                }
                if let Err(e) = r.s.write_all(&f.seq.to_le_bytes()) {
                    return End::Retry(format!("ack: {e}"));
                }
            }
            TAG_HEARTBEAT => {
                let mut b = [0u8; 8];
                if let Err(end) = r.fill(&mut b) {
                    return end;
                }
                // the operator's convergence signal: once per catch-up
                let head = u64::from_le_bytes(b);
                if head == standby.last_seq() && head != reported {
                    eprintln!("standby caught up at seq {head}");
                    reported = head;
                }
            }
            TAG_SNAPSHOT => {
                return match receive_dir(&mut r, Some(&sibling(dir, "rejoin")), None) {
                    Ok(_) => End::Rebootstrap { term, history },
                    Err(end) => end,
                }
            }
            TAG_CHECKPOINT => match receive_dir(&mut r, checkpoint, Some("COMPLETE")) {
                Ok(water) => {
                    if checkpoint.is_some() {
                        eprintln!("standby index checkpoint at water {water}");
                    }
                }
                Err(end) => return end,
            },
            t => return End::Fatal(format!("unknown replication message tag {t}")),
        }
    }
}

/// How a link error ends a connection: a TLS failure (rustls reports
/// InvalidData — an untrusted certificate, a protocol violation) repeats
/// on every reconnect, so it is fatal; anything else retries.
fn link_end(e: std::io::Error, what: &str) -> End {
    if e.kind() == ErrorKind::InvalidData {
        End::Fatal(format!("TLS {what}: {e}"))
    } else {
        End::Retry(format!("{what}: {e}"))
    }
}

/// Exact-length reads over a short-timeout socket: keeps partial progress
/// across timeouts, honors `stop`, and judges leader silence by wall time.
struct Reader<'a> {
    s: Link,
    stop: &'a AtomicBool,
    heard: Instant,
}

impl Reader<'_> {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), End> {
        let mut n = 0;
        while n < buf.len() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(End::Stopped);
            }
            match self.s.read(&mut buf[n..]) {
                Ok(0) => return Err(End::Retry("leader closed the link".into())),
                Ok(k) => {
                    n += k;
                    self.heard = Instant::now();
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.heard.elapsed() > LEADER_SILENCE {
                        return Err(End::Retry("leader silent".into()));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(link_end(e, "read")),
            }
        }
        Ok(())
    }
}

/// One `\n`-terminated line, bounded (the leader's view of the handshake).
fn read_line(s: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        s.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(line);
        }
        line.push(b[0]);
        if line.len() > MAX_LINE {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "handshake line too long",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::TcpAuthTable;
    use aikoql_storage_v2::db::{Config, Db};
    use aikoql_storage_v2::engine::StorageAdminApi;
    use aikoql_storage_v2::AikoqlStorageEngineV2;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A db at `dir`, once whoever held it (a stopped leader's threads)
    /// has let go.
    fn open_when_free(dir: &Path) -> Db {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match Db::open(Config::new(dir.to_path_buf())) {
                Ok(db) => return db,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("open {}: {e}", dir.display()),
            }
        }
    }

    /// The `follow` subcommand's loop: re-bootstrap when the leader says
    /// so, then follow until the standby holds `head`. True when a
    /// re-bootstrap happened.
    fn follow_to(addr: &str, token: &str, sdir: &Path, head: u64) -> bool {
        let mut rebootstrapped = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let db = Arc::new(open_when_free(sdir));
            let stop = Arc::new(AtomicBool::new(false));
            let h = {
                let (addr, token, db, d, st) = (
                    addr.to_string(),
                    token.to_string(),
                    db.clone(),
                    sdir.to_path_buf(),
                    stop.clone(),
                );
                std::thread::spawn(move || follow(&addr, &token, &db, &d, None, &st, None))
            };
            while !h.is_finished() && db.last_seq() != head {
                assert!(
                    Instant::now() < deadline,
                    "the standby never reached {head}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            stop.store(true, Ordering::SeqCst);
            match h.join().unwrap().unwrap() {
                Followed::Stopped => return rebootstrapped,
                Followed::Rebootstrap { term, history } => {
                    drop(db);
                    rebootstrap(sdir, term, &history).unwrap();
                    rebootstrapped = true;
                }
            }
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "repl-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    struct Leader {
        engine: Arc<AikoqlStorageEngineV2>,
        addr: String,
        dir: PathBuf,
        stop: Arc<AtomicBool>,
        acked: Arc<Acked>,
    }

    fn leader(tag: &str) -> Leader {
        leader_at(tmp(tag))
    }

    fn leader_at(dir: PathBuf) -> Leader {
        leader_with(dir, None)
    }

    fn leader_with(dir: PathBuf, tls: Option<Arc<rustls::ServerConfig>>) -> Leader {
        let mut cfg = Config::new(dir.clone());
        cfg.retain_log = true;
        cfg.memtable_bytes = 1024; // the stream crosses flush truncations
        let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let auth = Arc::new(
            TcpAuthTable::parse(&["leader-tok::admin".into(), "user-tok::viewer".into()]).unwrap(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let source: Arc<dyn StorageAdminApi> = engine.clone();
        let s = stop.clone();
        let d = dir.clone();
        let acked = Arc::new(Acked::default());
        let a = acked.clone();
        std::thread::spawn(move || serve_replication(listener, source, auth, s, None, d, a, tls));
        Leader {
            engine,
            addr,
            dir,
            stop,
            acked,
        }
    }

    fn write(l: &Leader, from: u32, to: u32) {
        for i in from..to {
            l.engine
                .db()
                .put(format!("k{i:04}").as_bytes(), &[i as u8; 64])
                .unwrap();
        }
    }

    fn wait_for(cond: impl Fn() -> bool) {
        // a convergence budget, not a behavior pin: a TLS handshake on a loaded Windows
        // runner has taken past the old 20s once (the known replication flake)
        let deadline = Instant::now() + Duration::from_secs(60);
        while !cond() {
            assert!(Instant::now() < deadline, "replication did not converge");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn downstream_reconnects_when_the_upstream_learns_its_leader() {
        let l = leader("late-hint");
        let sdir = tmp("late-hint-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let (addr, sb, dir, st) = (l.addr.clone(), standby.clone(), sdir.clone(), stop.clone());
        let h = std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &dir, None, &st, None));
        wait_for(|| !l.acked.standbys.lock().unwrap().is_empty());
        assert_eq!(load_leader(&sdir), None);
        store_leader(&l.dir, "db1.internal:7070").unwrap();
        write(&l, 0, 1);
        wait_for(|| standby.last_seq() == l.engine.db().last_seq());
        assert_eq!(load_leader(&sdir).as_deref(), Some("db1.internal:7070"));
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        l.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn standby_streams_catches_up_and_resumes_after_disconnect() {
        let l = leader("stream");
        write(&l, 0, 100);
        let sdir = tmp("stream-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let run = |stop: Arc<AtomicBool>| {
            let (addr, sb, d) = (l.addr.clone(), standby.clone(), sdir.clone());
            std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &d, None, &stop, None))
        };
        let h = run(stop.clone());
        write(&l, 100, 200); // live writes while streaming
        wait_for(|| standby.last_seq() == l.engine.db().last_seq());
        assert_eq!(standby.scan(b"").unwrap(), l.engine.db().scan(b"").unwrap());

        // the leader released what the standby acked — on its next loop pass
        // after the ack lands, which can trail the standby's apply
        wait_for(|| std::fs::read_dir(l.dir.join("rlog")).unwrap().count() <= 1);

        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        write(&l, 200, 300); // written while the standby is away
        let stop2 = Arc::new(AtomicBool::new(false));
        let h2 = run(stop2.clone());
        wait_for(|| standby.last_seq() == l.engine.db().last_seq());
        assert_eq!(standby.scan(b"").unwrap(), l.engine.db().scan(b"").unwrap());
        stop2.store(true, Ordering::SeqCst);
        h2.join().unwrap().unwrap();
        l.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn non_admin_and_unknown_tokens_are_refused() {
        let l = leader("auth");
        write(&l, 0, 10);
        let sdir = tmp("auth-standby");
        let standby = Db::open(Config::new(sdir.clone())).unwrap();
        let stop = AtomicBool::new(false);
        for tok in ["user-tok", "nope"] {
            let err = follow(&l.addr, tok, &standby, &sdir, None, &stop, None).unwrap_err();
            assert!(err.contains("refused"), "{tok}: {err}");
        }
        assert_eq!(
            standby.last_seq(),
            0,
            "nothing streamed to a refused standby"
        );
        l.stop.store(true, Ordering::SeqCst);
    }

    /// HA_FAILURE_MATRIX row 9 — a standby that dies at each step of a snapshot bootstrap recovers at its next start, and never serves a mix of two histories.
    #[test]
    fn a_crash_at_any_step_of_a_bootstrap_is_finished_or_discarded_at_the_next_start() {
        let leader_dir = tmp("r9-leader");
        let leader = Db::open(Config::new(leader_dir.clone())).unwrap();
        leader.put(b"fresh", b"from-the-leader").unwrap();
        let rows = |d: &Path| {
            Db::open(Config::new(d.to_path_buf()))
                .unwrap()
                .scan(b"")
                .unwrap()
        };
        let want = leader.scan(b"").unwrap();
        let history = [(1u64, 0u64)];
        // each case: which directories a crash leaves behind (the standby's own, a half-built `.new`, the old copy, the pending record, the shipped snapshot)
        for (case, keep_dir, keep_new, keep_old, keep_snap) in [
            ("before the swap", true, true, false, true),
            ("between the two renames", false, true, true, true),
            (
                "after the swap, before the snapshot is removed",
                true,
                false,
                false,
                true,
            ),
        ] {
            let dir = tmp(&format!("r9-{}", case.len()));
            let snap = sibling(&dir, "rejoin");
            leader.snapshot_to(&snap).unwrap();
            if keep_dir {
                let stale = Db::open(Config::new(dir.clone())).unwrap();
                stale.put(b"stale", b"old-history").unwrap();
            }
            if keep_new {
                std::fs::create_dir_all(sibling(&dir, "new")).unwrap();
                std::fs::write(sibling(&dir, "new").join("partial"), b"half written").unwrap();
            }
            if keep_old {
                let old = Db::open(Config::new(sibling(&dir, "old"))).unwrap();
                old.put(b"stale", b"old-history").unwrap();
            }
            if !keep_snap {
                std::fs::remove_dir_all(&snap).unwrap();
            }
            std::fs::write(
                sibling(&dir, "rejoin.json"),
                serde_json::json!({"term": 1, "history": history}).to_string(),
            )
            .unwrap();
            finish_rebootstrap(&dir).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(
                rows(&dir),
                want,
                "{case}: the standby must hold exactly the leader's snapshot"
            );
            for leftover in ["new", "old", "rejoin", "rejoin.json"] {
                assert!(
                    !sibling(&dir, leftover).exists(),
                    "{case}: {leftover} was left behind"
                );
            }
        }
        // the last window of the swap: the standby already holds the new history and the shipped snapshot is gone; the pending record alone must not wedge the next start
        let dir = tmp("r9-done");
        leader.snapshot_to(&sibling(&dir, "rejoin")).unwrap();
        rebootstrap(&dir, 1, &history).unwrap();
        std::fs::write(
            sibling(&dir, "rejoin.json"),
            serde_json::json!({"term": 1, "history": history}).to_string(),
        )
        .unwrap();
        finish_rebootstrap(&dir).expect("a bootstrap that finished before the record was cleared");
        assert_eq!(rows(&dir), want);
        assert!(!sibling(&dir, "rejoin.json").exists());
    }

    #[test]
    fn a_standby_behind_the_retained_log_is_rebootstrapped_automatically() {
        let gap_dir = tmp("gap");
        let mut cfg = Config::new(gap_dir.clone());
        cfg.memtable_bytes = 1024; // no retain_log: flushed history is gone
        let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
        for i in 0..100u32 {
            engine
                .db()
                .put(format!("k{i}").as_bytes(), &[0u8; 64])
                .unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let auth = Arc::new(TcpAuthTable::parse(&["t::admin".into()]).unwrap());
        let source: Arc<dyn StorageAdminApi> = engine.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            serve_replication(
                listener,
                source,
                auth,
                s,
                None,
                gap_dir,
                Arc::new(Acked::default()),
                None,
            )
        });

        // R4c: the leader ships a snapshot; the standby swaps it in and
        // follows on from it — no operator step
        let sdir = tmp("gap-standby");
        assert!(follow_to(&addr, "t", &sdir, engine.db().last_seq()));
        let standby = Db::open(Config::new(sdir)).unwrap();
        assert_eq!(standby.scan(b"").unwrap(), engine.db().scan(b"").unwrap());
        stop.store(true, Ordering::SeqCst);
    }

    /// R4 — a standby that has followed a term-2 leader refuses a term-0
    /// one; the stale leader learns the newer term and fences itself.
    #[test]
    fn a_standby_refuses_an_older_term_leader_which_then_fences_itself() {
        let l = leader("fence");
        write(&l, 0, 10);
        let sdir = tmp("fence-standby");
        let standby = Db::open(Config::new(sdir.clone())).unwrap();
        store_term(&sdir, 2, Role::Standby).unwrap();
        store_leader(&sdir, "10.0.0.9:7070").unwrap(); // its term-2 leader
        let err = follow(
            &l.addr,
            "leader-tok",
            &standby,
            &sdir,
            None,
            &AtomicBool::new(false),
            None,
        )
        .unwrap_err();
        assert!(err.contains("term"), "{err}");
        assert_eq!(
            standby.last_seq(),
            0,
            "a frame from a stale leader was applied"
        );
        assert_eq!(load_term(&l.dir).unwrap(), (2, Role::Fenced));
        assert_eq!(load_leader(&l.dir).as_deref(), Some("10.0.0.9:7070"));
        let e = l.engine.db().put(b"late", b"x").unwrap_err();
        assert!(e.to_string().contains("not leader"), "{e}");
        assert!(e.to_string().contains("leader=10.0.0.9:7070"), "{e}");
        // a fenced node serves no stream either
        let fresh = tmp("fence-fresh");
        let db = Db::open(Config::new(fresh.clone())).unwrap();
        let err = follow(
            &l.addr,
            "leader-tok",
            &db,
            &fresh,
            None,
            &AtomicBool::new(false),
            None,
        )
        .unwrap_err();
        assert!(err.contains("fenced"), "{err}");
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R4 — a standby adopts (and persists) a newer leader's term.
    #[test]
    fn a_standby_adopts_a_newer_leader_term() {
        let l = leader("adopt");
        store_term(&l.dir, 3, Role::Leader).unwrap();
        store_leader(&l.dir, "10.0.0.1:7070").unwrap(); // its --advertise
        write(&l, 0, 10);
        let sdir = tmp("adopt-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let h = {
            let (addr, sb, d, st) = (l.addr.clone(), standby.clone(), sdir.clone(), stop.clone());
            std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &d, None, &st, None))
        };
        wait_for(|| standby.last_seq() == l.engine.db().last_seq());
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        assert_eq!(load_term(&sdir).unwrap(), (3, Role::Standby));
        assert_eq!(load_leader(&sdir).as_deref(), Some("10.0.0.1:7070"));
        assert_eq!(load_term(&tmp("no-term")).unwrap(), (0, Role::Leader));
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R4b — under the sync gate a client write returns only once a
    /// standby holds it: a failover right after the ack loses nothing.
    #[test]
    fn a_sync_write_returns_only_after_a_standby_holds_it() {
        let l = leader("sync");
        l.engine
            .db()
            .set_commit_gate(sync_gate(l.acked.clone(), Duration::from_secs(10)));
        let sdir = tmp("sync-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let h = {
            let (addr, sb, d, st) = (l.addr.clone(), standby.clone(), sdir.clone(), stop.clone());
            std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &d, None, &st, None))
        };
        for i in 0..50u32 {
            let seq = l.engine.db().put(format!("s{i}").as_bytes(), b"v").unwrap();
            assert!(
                standby.last_seq() >= seq,
                "write {seq} was acked before any standby held it"
            );
        }
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R4b — no standby acks within the timeout: the write fails rather
    /// than ack a write a failover would lose.
    #[test]
    fn a_sync_write_with_no_standby_fails_after_the_timeout() {
        let l = leader("sync-alone");
        l.engine
            .db()
            .set_commit_gate(sync_gate(l.acked.clone(), Duration::from_millis(200)));
        let e = l.engine.db().put(b"k", b"v").unwrap_err();
        assert!(e.to_string().contains("not replicated"), "{e}");
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R4c — a frame is consistent with our history iff the term it was
    /// written under is one we had and we had not yet moved past it.
    #[test]
    fn divergence_is_judged_by_term_history() {
        let ours = [(0, 1), (1, 51)];
        assert!(!diverged(&ours, &[(0, 1)], 50), "a prefix of term 0");
        assert!(diverged(&ours, &[(0, 1)], 60), "term-0 frames past 50");
        assert!(!diverged(&ours, &[(0, 1), (1, 51)], 60), "our own timeline");
        assert!(
            diverged(&ours, &[(0, 1), (2, 40)], 45),
            "a term we never had"
        );
        assert!(!diverged(&[(0, 1)], &[], 0), "an empty standby");
    }

    /// The R4c drill: A leads, B follows, A takes writes B never sees and
    /// dies; B is promoted and writes; A follows B — its diverged tail is
    /// detected and replaced by B's history, no operator step.
    fn old_leader_rejoins(tag: &str, tail: u32) -> (bool, Db, Leader) {
        let a = leader(&format!("{tag}-a"));
        write(&a, 0, 50);
        store_leader(&a.dir, "10.0.0.1:7070").unwrap();
        let bdir = tmp(&format!("{tag}-b"));
        assert!(!follow_to(
            &a.addr,
            "leader-tok",
            &bdir,
            a.engine.db().last_seq()
        ));
        for i in 0..tail {
            a.engine
                .db()
                .put(format!("lost{i}").as_bytes(), b"x")
                .unwrap();
        }
        a.stop.store(true, Ordering::SeqCst);
        let adir = a.dir.clone();
        drop(a);
        assert_eq!(load_leader(&bdir).as_deref(), Some("10.0.0.1:7070"));
        assert_eq!(claim_leadership(&bdir).unwrap(), (1, Role::Leader));
        assert_eq!(
            load_leader(&bdir),
            None,
            "a promoted node kept its old leader's address"
        );
        let b = leader_at(bdir);
        for i in 0..5u32 {
            b.engine
                .db()
                .put(format!("new{i}").as_bytes(), b"y")
                .unwrap();
        }
        let rebootstrapped = follow_to(&b.addr, "leader-tok", &adir, b.engine.db().last_seq());
        assert_eq!(load_term(&adir).unwrap(), (1, Role::Standby));
        (rebootstrapped, open_when_free(&adir), b)
    }

    #[test]
    fn a_diverged_old_leader_is_rebootstrapped_and_rejoins() {
        let (rebootstrapped, a, b) = old_leader_rejoins("div", 10);
        assert!(rebootstrapped, "the diverged tail was not detected");
        assert_eq!(a.scan(b"").unwrap(), b.engine.db().scan(b"").unwrap());
        assert_eq!(a.get(b"lost0").unwrap(), None, "the diverged tail survived");
        b.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_caught_up_old_leader_rejoins_without_a_snapshot() {
        let (rebootstrapped, a, b) = old_leader_rejoins("nodiv", 0);
        assert!(!rebootstrapped, "a consistent standby was re-bootstrapped");
        assert_eq!(a.scan(b"").unwrap(), b.engine.db().scan(b"").unwrap());
        b.stop.store(true, Ordering::SeqCst);
    }

    const CA: &[u8] = include_bytes!("../tests/fixtures/tls/ca.pem");
    const OTHER_CA: &[u8] = include_bytes!("../tests/fixtures/tls/other-ca.pem");
    const CERT: &[u8] = include_bytes!("../tests/fixtures/tls/server.pem");
    const KEY: &[u8] = include_bytes!("../tests/fixtures/tls/server.key");

    /// R3c — the stream over TLS: a standby that trusts the leader's CA
    /// streams, converges and resumes, exactly as in plaintext.
    #[test]
    fn a_tls_standby_streams_from_a_tls_leader() {
        let l = leader_with(
            tmp("tls"),
            Some(crate::tls::server_config(CERT, KEY).unwrap()),
        );
        write(&l, 0, 100);
        let client = crate::tls::client_config(CA).unwrap();
        let sdir = tmp("tls-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let h = {
            let (addr, sb, d, st, c) = (
                l.addr.clone(),
                standby.clone(),
                sdir.clone(),
                stop.clone(),
                client.clone(),
            );
            std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &d, None, &st, Some(&c)))
        };
        write(&l, 100, 200); // live while streaming, across flushes
        wait_for(|| standby.last_seq() == l.engine.db().last_seq());
        assert_eq!(standby.scan(b"").unwrap(), l.engine.db().scan(b"").unwrap());
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R3c — a standby that does not trust the leader's certificate is
    /// refused at the handshake (fatal, not retried), and a plaintext
    /// standby gets nothing from a TLS leader.
    #[test]
    fn a_standby_that_does_not_trust_the_leader_is_refused() {
        let l = leader_with(
            tmp("tls-untrusted"),
            Some(crate::tls::server_config(CERT, KEY).unwrap()),
        );
        write(&l, 0, 10);
        let sdir = tmp("tls-untrusted-standby");
        let standby = Db::open(Config::new(sdir.clone())).unwrap();
        let other = crate::tls::client_config(OTHER_CA).unwrap();
        let err = follow(
            &l.addr,
            "leader-tok",
            &standby,
            &sdir,
            None,
            &AtomicBool::new(false),
            Some(&other),
        )
        .unwrap_err();
        assert!(err.to_lowercase().contains("certificate"), "{err}");
        assert_eq!(standby.last_seq(), 0);
        l.stop.store(true, Ordering::SeqCst);
    }

    /// R3c-2 — the leader's lag series: head, connected standbys, and
    /// per standby the frames it has not acked (0 once caught up).
    #[test]
    fn the_leader_exports_per_standby_lag() {
        let l = leader("lag");
        write(&l, 0, 50);
        let idle = metrics(&l.acked, l.engine.db().last_seq());
        assert!(idle.contains("aikoql_replication_standbys 0"), "{idle}");
        let sdir = tmp("lag-standby");
        let standby = Arc::new(Db::open(Config::new(sdir.clone())).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let h = {
            let (addr, sb, d, st) = (l.addr.clone(), standby.clone(), sdir.clone(), stop.clone());
            std::thread::spawn(move || follow(&addr, "leader-tok", &sb, &d, None, &st, None))
        };
        let head = l.engine.db().last_seq();
        wait_for(|| metrics(&l.acked, head).contains("_lag_frames{standby=\"0\""));
        wait_for(|| metrics(&l.acked, head).contains("\"} 0\n"));
        let m = metrics(&l.acked, head);
        assert!(
            m.contains(&format!("aikoql_replication_head_seq {head}")),
            "{m}"
        );
        assert!(m.contains("aikoql_replication_standbys 1"), "{m}");
        assert!(m.contains("peer=\"127.0.0.1:"), "{m}");
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap().unwrap();
        wait_for(|| metrics(&l.acked, head).contains("aikoql_replication_standbys 0"));
        l.stop.store(true, Ordering::SeqCst);
    }
}
