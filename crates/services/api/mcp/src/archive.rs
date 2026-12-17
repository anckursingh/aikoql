//! MRFC-0080 R6 — the continuous archive and point-in-time restore.
//!
//! Layout in an `ObjectStore` (a directory, or `s3://bucket/prefix`), one
//! directory per replication term so timelines never mix:
//!
//! ```text
//! term-{T:010}/snap/{seq:020}-{ms:013}/<snapshot files> + COMPLETE (last)
//! term-{T:010}/log/{first:020}-{last:020}-{ms:013}.frames   encoded WAL frames
//! ```
//!
//! The serving leader's `Archiver` starts its term's directory with a
//! snapshot, then uploads the retained log in batches; it holds log
//! release (an entry in `Acked`, like a standby) until a batch is up.
//! `restore` picks the newest timeline whose snapshot precedes the
//! target, restores it and replays log frames up to the target seq or
//! wall-clock instant (granularity: one log batch).

use crate::replication::{collect_files, Acked};
use aikoql_storage_v2::db::Db;
use aikoql_storage_v2::engine::StorageAdminApi;
use aikoql_storage_v2::wal::{decode_frame, encode_frame};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

pub(crate) trait ObjectStore: Send + Sync {
    fn put(&self, key: &str, body: &[u8]) -> Result<(), String>;
    /// A missing key is an error, never an empty body.
    fn get(&self, key: &str) -> Result<Vec<u8>, String>;
    /// Every key starting with `prefix`, sorted.
    fn list(&self, prefix: &str) -> Result<Vec<String>, String>;
    /// Remove a key; a missing one is not an error.
    fn delete(&self, key: &str) -> Result<(), String>;
}

/// Keys as files under a root — local disks, NFS, tests.
pub(crate) struct DirStore {
    root: PathBuf,
}

impl DirStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Trust boundary: a key is plain relative components — never `..`
    /// or a root that would escape the store.
    fn path(&self, key: &str) -> Result<PathBuf, String> {
        let rel = Path::new(key);
        if key.is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(format!("archive key {key:?} is not a plain relative path"));
        }
        Ok(self.root.join(rel))
    }
}

impl ObjectStore for DirStore {
    fn delete(&self, key: &str) -> Result<(), String> {
        match std::fs::remove_file(self.path(key)?) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(format!("archive delete {key}: {e}")),
            _ => Ok(()),
        }
    }

    fn put(&self, key: &str, body: &[u8]) -> Result<(), String> {
        let path = self.path(key)?;
        let io = |e: std::io::Error| format!("archive put {key}: {e}");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        let mut f = std::fs::File::create(&tmp).map_err(io)?;
        f.write_all(body).and_then(|_| f.sync_all()).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(io)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, String> {
        std::fs::read(self.path(key)?).map_err(|e| format!("archive get {key}: {e}"))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>, String> {
        let mut files = Vec::new();
        match collect_files(&self.root, &self.root, &mut files) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("archive list: {e}")),
        }
        let mut keys: Vec<String> = files
            .into_iter()
            .map(|(k, _)| k)
            .filter(|k| k.starts_with(prefix) && !k.ends_with(".tmp"))
            .collect();
        keys.sort();
        Ok(keys)
    }
}

/// Keys as objects under `prefix` in one S3 bucket.
pub(crate) struct S3Store {
    s3: crate::s3::S3,
    prefix: String,
}

impl S3Store {
    pub(crate) fn new(s3: crate::s3::S3, prefix: String) -> Self {
        Self { s3, prefix }
    }

    fn full(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}/{key}", self.prefix)
        }
    }
}

impl ObjectStore for S3Store {
    fn delete(&self, key: &str) -> Result<(), String> {
        match self.s3.send("DELETE", &self.full(key), &[], b"", None) {
            Ok(_) | Err((Some(404), _)) => Ok(()),
            Err((_, e)) => Err(format!("archive delete {key}: {e}")),
        }
    }

    fn put(&self, key: &str, body: &[u8]) -> Result<(), String> {
        self.s3
            .send("PUT", &self.full(key), &[], body, None)
            .map(|_| ())
            .map_err(|(_, e)| e)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, String> {
        match self.s3.send("GET", &self.full(key), &[], b"", None) {
            Ok(resp) => {
                let mut body = Vec::new();
                resp.into_reader()
                    .read_to_end(&mut body)
                    .map_err(|e| format!("archive get {key}: {e}"))?;
                Ok(body)
            }
            Err((_, e)) => Err(format!("archive get {key}: {e}")),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>, String> {
        let full = self.full(prefix);
        let strip = if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        };
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", full.as_str())];
            if let Some(t) = &token {
                query.push(("continuation-token", t.as_str()));
            }
            let resp = self
                .s3
                .send("GET", "", &query, b"", None)
                .map_err(|(_, e)| format!("archive list: {e}"))?;
            let xml = resp
                .into_string()
                .map_err(|e| format!("archive list: {e}"))?;
            let (page, next) = parse_list(&xml);
            keys.extend(
                page.into_iter()
                    .filter_map(|k| k.strip_prefix(&strip).map(str::to_string)),
            );
            match next {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        keys.sort();
        Ok(keys)
    }
}

/// (keys, continuation token) out of a ListObjectsV2 response.
pub(crate) fn parse_list(xml: &str) -> (Vec<String>, Option<String>) {
    fn unescape(s: &str) -> String {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }
    let between = |s: &str, open: &str, close: &str| -> Vec<String> {
        s.split(open)
            .skip(1)
            .filter_map(|part| part.split_once(close).map(|(v, _)| unescape(v)))
            .collect()
    };
    let keys = between(xml, "<Key>", "</Key>");
    let token = between(xml, "<NextContinuationToken>", "</NextContinuationToken>")
        .into_iter()
        .next();
    (keys, token)
}

/// `s3://bucket[/prefix]`, or a directory (`file://` optional).
pub(crate) fn open_store(url: &str, timeout: Duration) -> Result<Arc<dyn ObjectStore>, String> {
    if let Some(rest) = url.strip_prefix("s3://") {
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty() {
            return Err(format!("{url:?} is not s3://BUCKET[/PREFIX]"));
        }
        let s3 = crate::s3::S3::from_env(bucket.to_string(), timeout)?;
        return Ok(Arc::new(S3Store::new(
            s3,
            prefix.trim_matches('/').to_string(),
        )));
    }
    Ok(Arc::new(DirStore::new(PathBuf::from(
        url.strip_prefix("file://").unwrap_or(url),
    ))))
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn term_dir(term: u64) -> String {
    format!("term-{term:010}")
}

/// AK-7 step 5 — the erasure ledger: one object per legal erase, `erasures/{seq:020}-{koid hex}`, next to the term
/// directories and outside every snapshot (`prune` only removes `term-*` keys). A restore re-applies it, so a point
/// before an erase cannot bring the record back.
const LEDGER: &str = "erasures/";
/// The file a restore leaves in the restored store: koids the next start erases before it serves.
pub(crate) const PENDING_ERASURES: &str = "ERASURES.pending";

fn restore_lock_path(target: &Path) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    // Resolve a symlinked final component as well as symlinked parents. The
    // server and the restore must name the same lock for one physical store.
    let canonical = if target.exists() {
        target.canonicalize()
    } else {
        let name = target
            .file_name()
            .ok_or_else(|| format!("restore target {} has no basename", target.display()))?;
        parent.canonicalize().map(|p| p.join(name))
    }
    .map_err(|e| format!("resolve restore target {}: {e}", target.display()))?;
    let mut lock = canonical.into_os_string();
    lock.push(".restore-lock");
    Ok(PathBuf::from(lock))
}

/// A crashed archive restore may leave usable-looking rows before its erasure
/// sidecar is written. Its external lock remains until the restore completes;
/// neither a server nor another restore may open those rows for service.
pub(crate) fn ensure_no_incomplete_restore(target: &Path) -> Result<(), String> {
    let lock = restore_lock_path(target)?;
    match std::fs::symlink_metadata(&lock) {
        Ok(_) => Err(format!(
            "incomplete archive restore: {} exists; inspect the target before clearing it",
            lock.display()
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "inspect archive restore lock {}: {e}",
            lock.display()
        )),
    }
}

/// A standby is fenced from replay and cannot clear this marker itself.
pub(crate) fn ensure_no_pending_erasures_on_standby(dir: &Path) -> Result<(), String> {
    let pending = dir.join(PENDING_ERASURES);
    match std::fs::symlink_metadata(&pending) {
        Ok(_) => Err(format!(
            "pending erasures in {}; start this store as a writable leader to replay them before standby service",
            pending.display()
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("inspect pending erasures {}: {e}", pending.display())),
    }
}

/// Persist erasure intent before replacing store rows. The sidecar is outside
/// engine snapshots, so it survives a row swap and a process crash. A startup
/// replays it before serving any request.
pub(crate) fn stage_pending_erasures(dir: &Path, koids: &[String]) -> Result<(), String> {
    if koids.is_empty() {
        return Ok(());
    }
    let path = dir.join(PENDING_ERASURES);
    let tmp = dir.join(format!(
        ".{PENDING_ERASURES}.{}.{}.tmp",
        std::process::id(),
        now_ms()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let body = koids.join("\n");
    file.write_all(body.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(())
}

/// Erase every koid a restore left in `{dir}/ERASURES.pending` (one hex koid per line), then drop the file; returns how
/// many were erased (0 when there is no file). A koid the restored point never had, or already erased, is skipped; any
/// other failure leaves the file, so the next start tries again and nothing is served meanwhile.
pub(crate) fn apply_pending_erasures(
    kernel: &aikoql_kernel::Kernel,
    dir: &Path,
) -> Result<usize, String> {
    let path = dir.join(PENDING_ERASURES);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let koids = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|hex| aikoql_kernel::KOID::from_hex(hex).map_err(|e| format!("{hex}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    crate::purge::invalidate_marker_at(dir)?;
    let erased = erase_again(kernel, &koids)?;
    std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(erased)
}

/// Erase each koid again (as the system) after a restore; one the restored point never had, or already erased, is
/// skipped. Returns how many were erased.
pub(crate) fn erase_again(
    kernel: &aikoql_kernel::Kernel,
    koids: &[aikoql_kernel::KOID],
) -> Result<usize, String> {
    let ctx = aikoql_kernel::KnowledgeContext::from(aikoql_kernel::Subject::with_roles(
        "aikoql:system",
        &["admin"],
    ));
    let mut erased = 0;
    for koid in koids {
        let head = match kernel.get(ctx.clone(), koid) {
            Ok(head) => head,
            Err(aikoql_kernel::KError::NotFound(_)) => continue,
            Err(e) => return Err(format!("read {} before erase: {e}", koid.to_hex())),
        };
        let result = if matches!(
            head.metadata.type_name.as_str(),
            "aikoql:source"
                | "aikoql:source-table"
                | "aikoql:schema-run"
                | "aikoql:source-profile"
                | "aikoql:source-links"
        ) {
            kernel.forget_source_schema(
                ctx.clone(),
                koid,
                aikoql_kernel::ForgetMode::Erase,
                None,
                None,
                &aikoql_kernel::SourceSchemaGrant::for_connector(),
            )
        } else {
            kernel.forget(
                ctx.clone(),
                koid,
                aikoql_kernel::ForgetMode::Erase,
                None,
                None,
            )
        };
        match result {
            Ok(_) => erased += 1,
            Err(aikoql_kernel::KError::NotFound(_)) => {}
            Err(e) => return Err(format!("erase {}: {e}", koid.to_hex())),
        }
    }
    Ok(erased)
}

/// The ledger's keys, oldest erase first (zero-padded seqs sort by key).
fn ledger(store: &dyn ObjectStore) -> Result<Vec<String>, String> {
    store
        .list(LEDGER)
        .map_err(|e| format!("the erasure ledger cannot be read: {e}"))
}

/// What a snapshot records of the ledger: its length and a hash of its keys.
fn ledger_record(keys: &[String]) -> String {
    let digest = aikoql_kernel::knowledge::kom::sha256(keys.join("\n").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{} {hex}", keys.len())
}

/// Frames per log object.
const LOG_BATCH: usize = 4096;
/// The archiver's entry in `Acked` (connection ids count up from 0).
const ARCHIVE_ID: u64 = u64::MAX;

/// R6 — the serving leader's continuous archive for one term.
pub(crate) struct Archiver {
    store: Arc<dyn ObjectStore>,
    source: Arc<dyn StorageAdminApi>,
    acked: Arc<Acked>,
    term: u64,
    /// where a snapshot is staged before upload
    scratch: PathBuf,
    /// the newest seq the archive holds for this term
    archived: u64,
    /// retention: prune to this many snapshots after each one (`prune`)
    keep: Option<usize>,
    /// retention: prune the snapshots older than this many days after each one (`keep_for_days`)
    retention_days: Option<u64>,
    /// AK-7: where the erasures come from (the serving kernel), the koids the ledger already lists, and the newest
    /// erase seq at the last sync. By koid, not by seq: a store restored to an earlier point erases again with seqs
    /// from its shorter journal, at or below what the ledger already holds.
    erasures: Option<Arc<aikoql_kernel::Kernel>>,
    ledgered: std::collections::HashSet<String>,
    synced_at: Option<u64>,
}

impl Archiver {
    /// Resume this term's archive (its newest log object or snapshot), or
    /// start it with a snapshot. Log release is held from the first moment.
    pub(crate) fn start(
        store: Arc<dyn ObjectStore>,
        source: Arc<dyn StorageAdminApi>,
        acked: Arc<Acked>,
        term: u64,
        scratch: PathBuf,
    ) -> Result<Self, String> {
        acked.hold(ARCHIVE_ID, "archive", 0);
        let timeline = Timeline::read(&*store, term)?;
        let resume = timeline
            .logs
            .iter()
            .map(|l| l.last)
            .chain(timeline.snaps.iter().map(|s| s.seq))
            .max();
        let mut a = Self {
            store,
            source,
            acked,
            term,
            scratch,
            archived: 0,
            keep: None,
            retention_days: None,
            erasures: None,
            ledgered: Default::default(),
            synced_at: None,
        };
        a.archived = match resume {
            Some(seq) => seq,
            None => a.snapshot()?,
        };
        a.acked.hold(ARCHIVE_ID, "archive", a.archived);
        Ok(a)
    }

    /// Upload every frame past `archived`, then release the log to the
    /// slowest consumer. A log that no longer holds `archived` (released
    /// while the archive was away) restarts the timeline from a snapshot.
    pub(crate) fn pass(&mut self) -> Result<u64, String> {
        // AK-7: the ledger holds every erase committed by `upto` before any frame past the last pass is shipped, so a crash
        // between the two can never leave an archived erase the ledger does not know
        let upto = self.source.last_seq();
        self.sync_ledger()?;
        loop {
            let frames = match self.source.log_since(self.archived, LOG_BATCH) {
                Ok(f) => f,
                Err(e) if e.to_string().contains("gap") => {
                    warn!("archive: {e} — starting from a fresh snapshot");
                    self.archived = self.snapshot()?;
                    self.acked.hold(ARCHIVE_ID, "archive", self.archived);
                    continue;
                }
                Err(e) => return Err(format!("archive: read the log: {e}")),
            };
            let frames: Vec<_> = frames.into_iter().filter(|f| f.seq <= upto).collect();
            let (Some(first), Some(last)) = (frames.first(), frames.last()) else {
                break;
            };
            let key = format!(
                "{}/log/{:020}-{:020}-{:013}.frames",
                term_dir(self.term),
                first.seq,
                last.seq,
                now_ms()
            );
            let mut body = Vec::new();
            for f in &frames {
                body.extend_from_slice(&encode_frame(f.seq, &f.ops).map_err(|e| e.to_string())?);
            }
            self.store.put(&key, &body)?;
            self.archived = last.seq;
            self.acked.hold(ARCHIVE_ID, "archive", self.archived);
        }
        if let Err(e) = self.source.release_log(self.acked.slowest()) {
            warn!("archive: release the log: {e}");
        }
        Ok(self.archived)
    }

    /// Snapshot the storage and upload it (files, then COMPLETE); returns
    /// the seq it holds.
    pub(crate) fn snapshot(&mut self) -> Result<u64, String> {
        self.sync_ledger()?;
        let tmp = self.scratch.join("snap");
        let _ = std::fs::remove_dir_all(&tmp);
        let info = self
            .source
            .snapshot_to(&tmp)
            .map_err(|e| format!("archive snapshot: {e}"))?;
        let key = format!(
            "{}/snap/{:020}-{:013}",
            term_dir(self.term),
            info.last_seq,
            now_ms()
        );
        let mut files = Vec::new();
        collect_files(&tmp, &tmp, &mut files).map_err(|e| format!("archive snapshot: {e}"))?;
        for (rel, path) in files {
            // shortcut: one file in memory at a time; stream multipart
            // uploads once single segments outgrow memory
            let body = std::fs::read(&path).map_err(|e| format!("archive snapshot: {e}"))?;
            self.store.put(&format!("{key}/{rel}"), &body)?;
        }
        if self.erasures.is_some() {
            // the ledger as it stood: a restore refuses a ledger shorter than, or different from, this
            self.store.put(
                &format!("{key}/LEDGER"),
                ledger_record(&ledger(&*self.store)?).as_bytes(),
            )?;
        }
        self.store.put(&format!("{key}/COMPLETE"), b"")?;
        let _ = std::fs::remove_dir_all(&tmp);
        Ok(info.last_seq)
    }

    /// AK-7: keep the erasure ledger from the serving kernel; resumes from what the ledger already holds.
    pub(crate) fn with_ledger(mut self, k: Arc<aikoql_kernel::Kernel>) -> Result<Self, String> {
        self.ledgered = ledger(&*self.store)?
            .iter()
            .filter_map(|key| key.rsplit('-').next().map(String::from))
            .collect();
        self.erasures = Some(k);
        self.sync_ledger()?;
        // the newest snapshot must record the ledger (Archiver::start may have taken one before it was attached), or
        // a ledger cut before the next snapshot would pass a restore's check
        let newest = Timeline::read_all(&*self.store, "")?
            .into_values()
            .flat_map(|tl| tl.snaps)
            .max_by_key(|s| (s.seq, s.ms));
        if newest.is_none_or(|s| self.store.get(&format!("{}/LEDGER", s.key)).is_err()) {
            self.snapshot()?;
        }
        Ok(self)
    }

    /// Put every erase newer than the ledger's newest into it (one object each).
    fn sync_ledger(&mut self) -> Result<(), String> {
        let Some(k) = &self.erasures else {
            return Ok(());
        };
        let at = k.last_erase_seq().map_err(|e| e.to_string())?;
        if self.synced_at == Some(at) {
            return Ok(());
        }
        // shortcut: lists every tombstone whenever the newest erase seq moves; keep a per-erase journal when erases grow large
        for (koid, seq) in k.erasures().map_err(|e| e.to_string())? {
            let hex = koid.to_hex();
            if !self.ledgered.contains(&hex) {
                self.store.put(&format!("{LEDGER}{seq:020}-{hex}"), b"")?;
                self.ledgered.insert(hex);
            }
        }
        self.synced_at = Some(at);
        Ok(())
    }

    /// The archiver thread: a log pass every `log_every`, a snapshot every
    /// `snap_every` (bounding restore replay).
    /// Retention: after each periodic snapshot keep only the newest `keep`.
    pub(crate) fn keeping(mut self, keep: Option<usize>) -> Self {
        self.keep = keep;
        self
    }

    /// Also prune snapshots older than `days` (off when None: it deletes backups, an owner's choice).
    pub(crate) fn retaining_days(mut self, days: Option<u64>) -> Self {
        self.retention_days = days;
        self
    }

    pub(crate) fn run(mut self, log_every: Duration, snap_every: Duration) {
        let (mut last_snap, mut reported) = (Instant::now(), 0);
        // a snapshot of an unchanged db adds nothing: skip it, unless a purge ran since (AK-7: the newest snapshot must
        // not predate the purge, or it still carries the erased bytes)
        let (mut snapped, mut snapped_purge) = (None, crate::purge::purged());
        // PROD-5: every outcome below is also a fact for /status and the
        // scrape — an archive that only logs its failures is invisible
        let deps = &crate::node::DEPS;
        deps.archive_started();
        loop {
            std::thread::sleep(log_every);
            match self.pass() {
                Ok(seq) => {
                    deps.archive_passed(seq);
                    if seq != reported {
                        eprintln!("archive: log up to seq {seq}");
                        reported = seq;
                    }
                }
                Err(e) => {
                    deps.archive_failed();
                    warn!("{e}");
                }
            }
            let purged = crate::purge::purged();
            if last_snap.elapsed() >= snap_every
                && (snapped != Some(self.source.last_seq()) || purged > snapped_purge)
            {
                match self.snapshot() {
                    Ok(seq) => {
                        deps.archive_snapshotted(seq);
                        eprintln!("archive: snapshot at seq {seq}");
                        snapped = Some(seq);
                        snapped_purge = purged;
                    }
                    Err(e) => {
                        deps.archive_failed();
                        warn!("{e}");
                    }
                }
                let by_days = match self.retention_days.map(|d| keep_for_days(&*self.store, d)) {
                    Some(Ok(n)) => Some(n),
                    Some(Err(e)) => {
                        deps.archive_failed();
                        warn!("archive: retention: {e}");
                        None
                    }
                    None => None,
                };
                // the stricter of the two limits
                let keep = match (self.keep, by_days) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if let Some(keep) = keep {
                    match prune(&*self.store, keep) {
                        Ok(0) => {}
                        Ok(n) => {
                            eprintln!("archive: pruned {n} objects (keeping {keep} snapshots)")
                        }
                        Err(e) => {
                            deps.archive_failed();
                            warn!("archive: prune: {e}");
                        }
                    }
                }
                last_snap = Instant::now();
            }
        }
    }
}

struct Snap {
    seq: u64,
    ms: u64,
    key: String,
}

struct Log {
    first: u64,
    last: u64,
    ms: u64,
    key: String,
}

/// One term's archive.
#[derive(Default)]
struct Timeline {
    snaps: Vec<Snap>,
    logs: Vec<Log>,
}

impl Timeline {
    fn read(store: &dyn ObjectStore, term: u64) -> Result<Self, String> {
        let all = Self::read_all(store, &format!("{}/", term_dir(term)))?;
        Ok(all.into_values().next().unwrap_or_default())
    }

    /// Every timeline under `prefix`, by term. Only a snapshot with its
    /// COMPLETE marker counts.
    fn read_all(store: &dyn ObjectStore, prefix: &str) -> Result<BTreeMap<u64, Self>, String> {
        let mut out: BTreeMap<u64, Self> = BTreeMap::new();
        for key in store.list(prefix)? {
            let mut parts = key.splitn(3, '/');
            let (Some(t), Some(kind), Some(rest)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Some(term) = t.strip_prefix("term-").and_then(|n| n.parse().ok()) else {
                continue;
            };
            let num = |s: &str| s.parse::<u64>().ok();
            match kind {
                "snap" => {
                    let Some(name) = rest.strip_suffix("/COMPLETE") else {
                        continue;
                    };
                    if let Some((seq, ms)) = name.split_once('-') {
                        if let (Some(seq), Some(ms)) = (num(seq), num(ms)) {
                            out.entry(term).or_default().snaps.push(Snap {
                                seq,
                                ms,
                                key: format!("{t}/snap/{name}"),
                            });
                        }
                    }
                }
                "log" => {
                    let Some(name) = rest.strip_suffix(".frames") else {
                        continue;
                    };
                    let f: Vec<&str> = name.split('-').collect();
                    if let [first, last, ms] = f[..] {
                        if let (Some(first), Some(last), Some(ms)) =
                            (num(first), num(last), num(ms))
                        {
                            out.entry(term).or_default().logs.push(Log {
                                first,
                                last,
                                ms,
                                key: key.clone(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        for tl in out.values_mut() {
            tl.logs.sort_by_key(|l| l.first);
        }
        Ok(out)
    }
}

/// Retention: keep the newest `keep` complete snapshots (across terms)
/// and every log object after the oldest kept one in its term; delete
/// older snapshots, log objects they cover, and older terms with no kept
/// snapshot. An upload in flight — a snapshot without COMPLETE at or after
/// its term's oldest kept one, or in a newer term — is left alone. Returns
/// the number of objects deleted. A target older than the oldest kept
/// snapshot can no longer be restored: that is the point.
pub(crate) fn prune(store: &dyn ObjectStore, keep: usize) -> Result<usize, String> {
    if keep == 0 {
        return Err("retention must keep at least one snapshot".into());
    }
    let timelines = Timeline::read_all(store, "")?;
    let mut snaps: Vec<(u64, &Snap)> = timelines
        .iter()
        .flat_map(|(term, tl)| tl.snaps.iter().map(move |s| (*term, s)))
        .collect();
    snaps.sort_by_key(|(term, s)| std::cmp::Reverse((*term, s.seq, s.ms)));
    snaps.truncate(keep);
    let Some(&(oldest_term, _)) = snaps.last() else {
        return Ok(0); // nothing complete yet: nothing is safe to drop
    };
    let kept: std::collections::HashSet<&str> = snaps.iter().map(|(_, s)| s.key.as_str()).collect();
    // term → the oldest kept snapshot's (seq, ms): an idle db snapshots
    // the same seq again, so the time breaks the tie
    let mut floor: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for (term, s) in &snaps {
        let at = (s.seq, s.ms);
        floor
            .entry(*term)
            .and_modify(|f| *f = (*f).min(at))
            .or_insert(at);
    }
    let mut doomed = Vec::new();
    for key in store.list("")? {
        let mut parts = key.splitn(3, '/');
        let (Some(t), Some(kind), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Some(term) = t.strip_prefix("term-").and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        let gone = if term < oldest_term {
            true
        } else if let Some(&f) = floor.get(&term) {
            match kind {
                "snap" => {
                    let name = rest.split('/').next().unwrap_or_default();
                    let at = name.split_once('-').and_then(|(q, ms)| {
                        Some((q.parse::<u64>().ok()?, ms.parse::<u64>().ok()?))
                    });
                    !kept.contains(format!("{t}/snap/{name}").as_str())
                        && at.is_some_and(|at| at < f)
                }
                "log" => rest
                    .strip_suffix(".frames")
                    .and_then(|n| n.split('-').nth(1))
                    .and_then(|n| n.parse::<u64>().ok())
                    .is_some_and(|last| last <= f.0),
                _ => false,
            }
        } else {
            false // a newer term with no complete snapshot yet: in flight
        };
        if gone {
            doomed.push(key);
        }
    }
    for key in &doomed {
        store.delete(key)?;
    }
    Ok(doomed.len())
}

/// Time-based retention: how many of the newest complete snapshots were taken within the last `days` (at least 1, so the
/// newest always stays); `prune` with it drops the older ones and the log objects they cover.
pub(crate) fn keep_for_days(store: &dyn ObjectStore, days: u64) -> Result<usize, String> {
    let cutoff = now_ms().saturating_sub(days.saturating_mul(86_400_000));
    let recent = Timeline::read_all(store, "")?
        .values()
        .flat_map(|tl| tl.snaps.iter())
        .filter(|s| s.ms >= cutoff)
        .count();
    Ok(recent.max(1))
}

/// How far a restore replays.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Until {
    Latest,
    Seq(u64),
    /// Unix milliseconds: what the archive held by then.
    Ms(u64),
}

/// Restore the archive into `target` (must not exist or be empty):
/// the newest timeline whose snapshot precedes the target, replayed up
/// to it. Returns (seq, term).
pub(crate) fn restore(
    store: &dyn ObjectStore,
    target: &Path,
    until: Until,
    scratch: &Path,
) -> Result<(u64, u64), String> {
    // one restore per target: a lock beside it (inside, it would make the target non-empty), so a second restore cannot
    // start into the same directory and its cleanup can never remove the first's files
    if std::fs::read_dir(target).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "{} is not empty: a restore goes into a new or empty directory",
            target.display()
        ));
    }
    let lock = restore_lock_path(target)?;
    if let Some(parent) = lock.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let lock_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            return Err(format!(
                "another restore holds {} ({} exists; if no restore is running, it was left by one that stopped: delete it)",
                target.display(),
                lock.display()
            ))
        }
        Err(e) => return Err(format!("{}: {e}", lock.display())),
    };
    lock_file
        .sync_all()
        .map_err(|e| format!("sync archive restore lock {}: {e}", lock.display()))?;
    #[cfg(unix)]
    std::fs::File::open(lock.parent().expect("lock has a parent"))
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("sync archive restore lock directory: {e}"))?;
    let r = restore_locked(store, target, until, scratch);
    // Keep the lock if error cleanup left any rows behind. A later server
    // must not serve a partial image after this process exits.
    let target_clean = !target.exists()
        || std::fs::read_dir(target).is_ok_and(|mut entries| entries.next().is_none());
    if r.is_ok() || target_clean {
        std::fs::remove_file(&lock).map_err(|e| format!("remove restore lock: {e}"))?;
        #[cfg(unix)]
        std::fs::File::open(lock.parent().expect("lock has a parent"))
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("sync restore lock removal: {e}"))?;
    }
    r
}

fn restore_locked(
    store: &dyn ObjectStore,
    target: &Path,
    until: Until,
    scratch: &Path,
) -> Result<(u64, u64), String> {
    if std::fs::read_dir(target).is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "{} is not empty: a restore goes into a new or empty directory",
            target.display()
        ));
    }
    // A concurrent server may have claimed this directory after the first
    // emptiness check. Never clean up files we cannot prove this restore owns.
    // An error with nonempty target retains the external lock and fails closed.
    restore_inner(store, target, until, scratch)
}

/// AK-7: the ledger must be readable and at least what the newest snapshot recorded (a deleted or cut ledger must not
/// look like "no erasures"); returns its koids.
fn checked_ledger(
    store: &dyn ObjectStore,
    timelines: &BTreeMap<u64, Timeline>,
) -> Result<Vec<String>, String> {
    let keys = ledger(store)?;
    let mut snaps: Vec<&Snap> = timelines.values().flat_map(|tl| tl.snaps.iter()).collect();
    snaps.sort_by_key(|s| std::cmp::Reverse((s.seq, s.ms)));
    if let Some(recorded) = snaps
        .iter()
        .find_map(|s| store.get(&format!("{}/LEDGER", s.key)).ok())
    {
        let recorded = String::from_utf8_lossy(&recorded).into_owned();
        let n: usize = recorded
            .split(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or("a snapshot's ledger record is unreadable")?;
        if keys.len() < n || ledger_record(&keys[..n]) != recorded {
            return Err(format!(
                "the erasure ledger holds {} entries where the newest snapshot recorded {recorded:?}: it was cut or changed, so a restore could bring erased records back — refused",
                keys.len()
            ));
        }
    }
    Ok(keys
        .iter()
        .filter_map(|k| k.rsplit('-').next().map(String::from))
        .collect())
}

fn restore_inner(
    store: &dyn ObjectStore,
    target: &Path,
    until: Until,
    scratch: &Path,
) -> Result<(u64, u64), String> {
    let timelines = Timeline::read_all(store, "")?;
    let erased = checked_ledger(store, &timelines)?;
    for (term, tl) in timelines.iter().rev() {
        let fits_snap = |s: &&Snap| match until {
            Until::Latest => true,
            Until::Seq(n) => s.seq <= n,
            Until::Ms(t) => s.ms <= t,
        };
        let Some(snap) = tl.snaps.iter().filter(fits_snap).max_by_key(|s| s.seq) else {
            continue;
        };
        let logs: Vec<&Log> = tl
            .logs
            .iter()
            .filter(|l| l.last > snap.seq && !matches!(until, Until::Ms(t) if l.ms > t))
            .collect();
        let reach = logs.last().map_or(snap.seq, |l| l.last);
        let goal = match until {
            Until::Seq(n) if n > reach => continue, // not in this timeline
            Until::Seq(n) => n,
            _ => reach,
        };
        let staged = scratch.join("snap");
        let _ = std::fs::remove_dir_all(&staged);
        for key in store.list(&format!("{}/", snap.key))? {
            let rel = &key[snap.key.len() + 1..];
            if rel == "COMPLETE" {
                continue;
            }
            let path = staged.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, store.get(&key)?).map_err(|e| e.to_string())?;
        }
        let db = aikoql_storage_v2::snapshot::restore_from(&staged, target.to_path_buf())
            .map_err(|e| format!("restore snapshot {}: {e}", snap.key))?;
        let _ = std::fs::remove_dir_all(&staged);
        replay(store, &db, &logs, goal)?;
        if db.last_seq() != goal {
            return Err(format!(
                "the archive reaches seq {} of {goal}: a log object is missing",
                db.last_seq()
            ));
        }
        if !erased.is_empty() {
            // the next start erases these before it serves (and purges them)
            stage_pending_erasures(target, &erased)?;
        }
        return Ok((goal, *term));
    }
    Err(format!("no archived snapshot covers {until:?}"))
}

/// Apply the frames of `logs` (ascending) to `db` up to `goal`.
fn replay(store: &dyn ObjectStore, db: &Db, logs: &[&Log], goal: u64) -> Result<(), String> {
    for log in logs {
        if db.last_seq() >= goal {
            break;
        }
        if log.first > db.last_seq() + 1 {
            return Err(format!(
                "archive gap: {} follows seq {}",
                log.key,
                db.last_seq()
            ));
        }
        let bytes = store.get(&log.key)?;
        let mut at = 0;
        while at < bytes.len() {
            let (f, used) = decode_frame(&bytes[at..]).map_err(|e| format!("{}: {e}", log.key))?;
            at += used;
            if f.seq > goal {
                break;
            }
            db.apply_replicated(f.seq, &f.ops)
                .map_err(|e| format!("replay frame {}: {e}", f.seq))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replication::Acked;
    use aikoql_storage_v2::db::{Config, Db};
    use aikoql_storage_v2::engine::StorageAdminApi;
    use aikoql_storage_v2::AikoqlStorageEngineV2;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "archive-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn engine(tag: &str) -> Arc<AikoqlStorageEngineV2> {
        engine_at(tmp(tag))
    }

    fn engine_at(dir: PathBuf) -> Arc<AikoqlStorageEngineV2> {
        let mut cfg = Config::new(dir);
        cfg.retain_log = true;
        cfg.memtable_bytes = 1024; // flushes: the archive reads across truncations
        Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap())
    }

    fn put(e: &AikoqlStorageEngineV2, from: u32, to: u32) {
        for i in from..to {
            e.db()
                .put(format!("k{i:04}").as_bytes(), &[i as u8; 64])
                .unwrap();
        }
    }

    fn rows(dir: &std::path::Path) -> Vec<(Vec<u8>, Vec<u8>)> {
        Db::open(Config::new(dir.to_path_buf()))
            .unwrap()
            .scan(b"")
            .unwrap()
    }

    fn store_contract(s: &dyn ObjectStore) {
        s.put("a/1", b"one").unwrap();
        s.put("a/2", b"two").unwrap();
        s.put("b/1", b"other").unwrap();
        assert_eq!(s.list("a/").unwrap(), ["a/1", "a/2"]);
        assert_eq!(s.get("a/2").unwrap(), b"two");
        assert!(
            s.get("a/3").is_err(),
            "a missing key must not read as empty"
        );
        s.put("a/2", b"two again").unwrap();
        assert_eq!(s.get("a/2").unwrap(), b"two again");
    }

    #[test]
    fn a_dir_store_keeps_keys() {
        store_contract(&DirStore::new(tmp("dirstore")));
    }

    #[test]
    fn an_s3_store_keeps_keys_under_its_prefix() {
        let (endpoint, keys) = fake_s3();
        let s3 = crate::s3::S3::new(
            Some(endpoint),
            "bkt".into(),
            "us-east-1".into(),
            crate::s3::Creds {
                akid: "AKIDTEST".into(),
                secret: "secret".into(),
                token: None,
            },
            Duration::from_secs(5),
        );
        store_contract(&S3Store::new(s3, "cluster-1".into()));
        let mut stored: Vec<String> = keys.lock().unwrap().keys().cloned().collect();
        stored.sort();
        assert_eq!(stored, ["cluster-1/a/1", "cluster-1/a/2", "cluster-1/b/1"]);
    }

    #[test]
    fn list_xml_parses_keys_and_the_continuation() {
        let xml = "<ListBucketResult><IsTruncated>true</IsTruncated>\
            <Contents><Key>p/a&amp;b</Key></Contents><Contents><Key>p/c</Key></Contents>\
            <NextContinuationToken>tok/1=</NextContinuationToken></ListBucketResult>";
        assert_eq!(
            parse_list(xml),
            (
                vec!["p/a&b".to_string(), "p/c".to_string()],
                Some("tok/1=".to_string())
            )
        );
        let last = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
        assert_eq!(parse_list(last), (vec![], None));
    }

    /// The round trip: archive a live db (base snapshot, then log passes
    /// across flush truncations), restore to the latest seq and to a seq
    /// in the middle — each byte-equal to the db at that seq.
    #[test]
    fn archive_then_restore_to_the_latest_and_to_a_seq() {
        let e = engine("rt");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("rt-store")));
        let acked = Arc::new(Acked::default());
        put(&e, 0, 50);
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut a =
            Archiver::start(store.clone(), source, acked.clone(), 1, tmp("rt-scratch")).unwrap();
        put(&e, 50, 100);
        assert_eq!(a.pass().unwrap(), e.db().last_seq());
        let (mid, mid_rows) = (e.db().last_seq(), e.db().scan(b"").unwrap());
        put(&e, 100, 150);
        assert_eq!(a.pass().unwrap(), e.db().last_seq());

        let latest = tmp("rt-latest");
        let (seq, term) = restore(&*store, &latest, Until::Latest, &tmp("rt-s1")).unwrap();
        assert_eq!((seq, term), (e.db().last_seq(), 1));
        assert_eq!(rows(&latest), e.db().scan(b"").unwrap());

        let at_mid = tmp("rt-mid");
        let (seq, _) = restore(&*store, &at_mid, Until::Seq(mid), &tmp("rt-s2")).unwrap();
        assert_eq!(seq, mid);
        assert_eq!(rows(&at_mid), mid_rows);
    }

    /// Point in time: a restore until a wall-clock instant gets exactly
    /// what was archived by then.
    #[test]
    fn restore_until_a_time_stops_at_what_was_archived_by_then() {
        let e = engine("ms");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("ms-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut a = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            1,
            tmp("ms-scratch"),
        )
        .unwrap();
        put(&e, 0, 40);
        a.pass().unwrap();
        let (then, then_rows) = (e.db().last_seq(), e.db().scan(b"").unwrap());
        std::thread::sleep(Duration::from_millis(20));
        let boundary = now_ms();
        std::thread::sleep(Duration::from_millis(20));
        put(&e, 40, 80);
        a.pass().unwrap();
        let out = tmp("ms-out");
        let (seq, _) = restore(&*store, &out, Until::Ms(boundary), &tmp("ms-s")).unwrap();
        assert_eq!(seq, then);
        assert_eq!(rows(&out), then_rows);
    }

    /// Timelines never mix: a new term archives into its own directory
    /// from a fresh snapshot; restore picks the newest term that covers
    /// the target, an older one for a target before the newer began.
    #[test]
    fn each_term_archives_its_own_timeline() {
        let e = engine("tl");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("tl-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut t1 = Archiver::start(
            store.clone(),
            source.clone(),
            Arc::new(Acked::default()),
            1,
            tmp("tl-s1"),
        )
        .unwrap();
        put(&e, 0, 30);
        t1.pass().unwrap();
        let (early, early_rows) = (e.db().last_seq(), e.db().scan(b"").unwrap());
        put(&e, 30, 40);
        let mut t2 = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            2,
            tmp("tl-s2"),
        )
        .unwrap();
        put(&e, 40, 60);
        t2.pass().unwrap();
        let keys = store.list("").unwrap();
        assert!(
            keys.iter().any(|k| k.starts_with("term-0000000001/")),
            "{keys:?}"
        );
        assert!(
            keys.iter().any(|k| k.starts_with("term-0000000002/snap/")),
            "{keys:?}"
        );

        let (seq, term) = restore(&*store, &tmp("tl-latest"), Until::Latest, &tmp("tl-x")).unwrap();
        assert_eq!((seq, term), (e.db().last_seq(), 2));
        let out = tmp("tl-early");
        let (seq, term) = restore(&*store, &out, Until::Seq(early), &tmp("tl-y")).unwrap();
        assert_eq!((seq, term), (early, 1));
        assert_eq!(rows(&out), early_rows);
    }

    /// The archive holds log release: frames it has not uploaded are
    /// never dropped, even with no standby connected.
    #[test]
    fn the_archive_holds_log_release_until_it_uploads() {
        let dir = tmp("hold");
        let e = engine_at(dir.clone());
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("hold-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let acked = Arc::new(Acked::default());
        let mut a = Archiver::start(store.clone(), source, acked, 1, tmp("hold-s")).unwrap();
        let base = e.db().last_seq();
        put(&e, 0, 200); // several flushes → several archive files
        assert!(
            e.db().log_since(base, usize::MAX).is_ok(),
            "frames released before upload"
        );
        a.pass().unwrap();
        let files = std::fs::read_dir(dir.join("rlog"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert!(
            files <= 1,
            "uploaded archive files were not released ({files} left)"
        );
    }

    /// Just enough S3 for a key space: PUT, GET, and ListObjectsV2
    /// (list-type=2, prefix) — no pagination.
    type Keys = Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>;

    fn fake_s3() -> (String, Keys) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let keys: Keys = Arc::default();
        let k = keys.clone();
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, target) = (
                    parts.next().unwrap().to_string(),
                    parts.next().unwrap().to_string(),
                );
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let key = path.trim_start_matches("/bkt/").to_string();
                let mut map = k.lock().unwrap();
                let (status, out) = match method.as_str() {
                    "PUT" => {
                        map.insert(key, body);
                        ("200 OK", Vec::new())
                    }
                    "GET" if query.contains("list-type=2") => {
                        let prefix = query
                            .split('&')
                            .find_map(|p| p.strip_prefix("prefix="))
                            .unwrap_or("")
                            .replace("%2F", "/");
                        let mut ks: Vec<&String> =
                            map.keys().filter(|k| k.starts_with(&prefix)).collect();
                        ks.sort();
                        let items: String = ks
                            .iter()
                            .map(|k| format!("<Contents><Key>{k}</Key></Contents>"))
                            .collect();
                        ("200 OK", format!("<ListBucketResult><IsTruncated>false</IsTruncated>{items}</ListBucketResult>").into_bytes())
                    }
                    _ => match map.get(&key) {
                        Some(b) => ("200 OK", b.clone()),
                        None => (
                            "404 Not Found",
                            b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
                        ),
                    },
                };
                drop(map);
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    out.len()
                );
                let _ = conn.write_all(head.as_bytes());
                let _ = conn.write_all(&out);
            }
        });
        (endpoint, keys)
    }

    /// A real S3-compatible store (see ha.rs `real_s3`), under a fresh prefix.
    fn real_s3_store(tag: &str) -> Option<S3Store> {
        let t = crate::s3::real_s3()?;
        let s3 = crate::s3::S3::new(
            t.endpoint,
            t.bucket,
            t.region,
            t.creds,
            Duration::from_secs(30),
        );
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Some(S3Store::new(
            s3,
            format!("it-{tag}-{}-{ns}", std::process::id()),
        ))
    }

    #[test]
    fn real_s3_store_keeps_keys() {
        let Some(s) = real_s3_store("keys") else {
            eprintln!("skipped: no AIKOQL_TEST_S3_ENDPOINT / AIKOQL_TEST_S3_AWS");
            return;
        };
        store_contract(&s);
    }

    /// The archive on a real store: base snapshot + log batches up,
    /// listed back (ListObjectsV2) and restored byte-equal.
    #[test]
    fn real_s3_archive_round_trips() {
        let Some(s) = real_s3_store("archive") else {
            eprintln!("skipped: no AIKOQL_TEST_S3_ENDPOINT / AIKOQL_TEST_S3_AWS");
            return;
        };
        let store: Arc<dyn ObjectStore> = Arc::new(s);
        let e = engine("real-s3");
        put(&e, 0, 50);
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut a = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            1,
            tmp("real-s3-scratch"),
        )
        .unwrap();
        put(&e, 50, 120);
        assert_eq!(a.pass().unwrap(), e.db().last_seq());
        let out = tmp("real-s3-out");
        let (seq, _) = restore(&*store, &out, Until::Latest, &tmp("real-s3-r")).unwrap();
        assert_eq!(seq, e.db().last_seq());
        assert_eq!(rows(&out), e.db().scan(b"").unwrap());
        // retention on the real store: S3 DELETE, then the newest restores
        a.snapshot().unwrap();
        assert!(
            prune(&*store, 1).unwrap() > 0,
            "nothing pruned on the real store"
        );
        let complete = store
            .list("")
            .unwrap()
            .into_iter()
            .filter(|k| k.ends_with("/COMPLETE"))
            .count();
        assert_eq!(complete, 1);
        let out = tmp("real-s3-out2");
        let (seq, _) = restore(&*store, &out, Until::Latest, &tmp("real-s3-r2")).unwrap();
        assert_eq!(seq, e.db().last_seq());
    }

    /// Retention: keep the newest N complete snapshots (across terms) and
    /// every log object after the oldest kept one in its term; the rest
    /// goes — and the newest state still restores, while a target before
    /// the oldest kept snapshot is gone by design.
    #[test]
    fn pruning_keeps_the_newest_snapshots_and_what_they_need() {
        let e = engine("prune");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("prune-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut t1 = Archiver::start(
            store.clone(),
            source.clone(),
            Arc::new(Acked::default()),
            1,
            tmp("prune-s1"),
        )
        .unwrap();
        put(&e, 0, 10);
        t1.pass().unwrap();
        // strictly before term 2's first snapshot (taken at the end of term 1)
        let early = e.db().last_seq();
        put(&e, 10, 20);
        t1.pass().unwrap();
        let mut t2 = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            2,
            tmp("prune-s2"),
        )
        .unwrap();
        put(&e, 20, 40);
        t2.pass().unwrap();
        t2.snapshot().unwrap();
        put(&e, 40, 60);
        t2.pass().unwrap();

        assert!(prune(&*store, 2).unwrap() > 0, "nothing pruned");
        let keys = store.list("").unwrap();
        assert!(
            !keys.iter().any(|k| k.starts_with("term-0000000001/")),
            "{keys:?}"
        );
        let out = tmp("prune-latest");
        let (seq, term) = restore(&*store, &out, Until::Latest, &tmp("prune-r1")).unwrap();
        assert_eq!((seq, term), (e.db().last_seq(), 2));
        assert_eq!(rows(&out), e.db().scan(b"").unwrap());
        assert!(restore(
            &*store,
            &tmp("prune-early"),
            Until::Seq(early),
            &tmp("prune-r2")
        )
        .is_err());

        prune(&*store, 1).unwrap();
        let snaps = store
            .list("")
            .unwrap()
            .into_iter()
            .filter(|k| k.ends_with("/COMPLETE"))
            .count();
        assert_eq!(snaps, 1);
        let out = tmp("prune-latest2");
        let (seq, _) = restore(&*store, &out, Until::Latest, &tmp("prune-r3")).unwrap();
        assert_eq!(seq, e.db().last_seq());
        assert_eq!(prune(&*store, 1).unwrap(), 0, "a second prune found more");
    }

    /// An idle db snapshots the same seq again: the older one of a pair at
    /// one seq is pruned too (the time breaks the tie).
    #[test]
    fn pruning_breaks_a_same_seq_tie_by_time() {
        let e = engine("prune-tie");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("prune-tie-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut a = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            1,
            tmp("prune-tie-s"),
        )
        .unwrap();
        put(&e, 0, 10);
        a.pass().unwrap();
        a.snapshot().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        a.snapshot().unwrap(); // the same seq, a later ms
        prune(&*store, 1).unwrap();
        let complete = store
            .list("")
            .unwrap()
            .into_iter()
            .filter(|k| k.ends_with("/COMPLETE"))
            .count();
        assert_eq!(complete, 1);
        let (seq, _) = restore(
            &*store,
            &tmp("prune-tie-out"),
            Until::Latest,
            &tmp("prune-tie-r"),
        )
        .unwrap();
        assert_eq!(seq, e.db().last_seq());
    }

    /// An upload in flight (a newer snapshot without COMPLETE yet — a new
    /// leader's first one) is never pruned.
    #[test]
    fn pruning_leaves_an_unfinished_upload_alone() {
        let e = engine("prune-wip");
        let store: Arc<dyn ObjectStore> = Arc::new(DirStore::new(tmp("prune-wip-store")));
        let source: Arc<dyn StorageAdminApi> = e.clone();
        let mut a = Archiver::start(
            store.clone(),
            source,
            Arc::new(Acked::default()),
            1,
            tmp("prune-wip-s"),
        )
        .unwrap();
        put(&e, 0, 20);
        a.pass().unwrap();
        let wip = "term-0000000002/snap/00000000000000000020-9999999999999/SEGMENT-000001.seg";
        store.put(wip, b"half an upload").unwrap();
        prune(&*store, 1).unwrap();
        assert!(
            store.list("").unwrap().iter().any(|k| k == wip),
            "an in-flight upload was pruned"
        );
    }

    /// Two restores into the same target: the second is refused at once (a lock beside the target), so its cleanup can
    /// never empty the first's files.
    #[test]
    fn a_second_restore_into_the_same_target_is_refused_while_the_first_holds_it() {
        let store = DirStore::new(tmp("race-store"));
        let target = tmp("race-target");
        let lock = PathBuf::from(format!("{}.restore-lock", target.display()));
        std::fs::write(&lock, b"").unwrap(); // another restore holds the target
        let r = restore(&store, &target, Until::Latest, &tmp("race-scratch"));
        assert!(
            r.as_ref().is_err_and(|e| e.contains("another restore")),
            "{r:?}"
        );
        assert!(
            lock.exists(),
            "the refused restore removed the holder's lock"
        );
        std::fs::remove_file(&lock).unwrap();
        // a failed restore releases its own lock
        let r = restore(&store, &target, Until::Latest, &tmp("race-scratch2"));
        assert!(r.is_err(), "an empty archive restores nothing");
        assert!(!lock.exists(), "a failed restore left its lock behind");
    }

    #[test]
    fn a_failed_restore_does_not_delete_a_directory_claimed_during_the_attempt() {
        struct ClaimedDuringList(PathBuf);
        impl ObjectStore for ClaimedDuringList {
            fn put(&self, _: &str, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn get(&self, _: &str) -> Result<Vec<u8>, String> {
                unreachable!()
            }
            fn list(&self, _: &str) -> Result<Vec<String>, String> {
                std::fs::create_dir_all(&self.0).unwrap();
                std::fs::write(self.0.join("concurrent-owner"), b"keep me").unwrap();
                Ok(vec![])
            }
            fn delete(&self, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }
        let target = tmp("restore-concurrent-owner");
        let store = ClaimedDuringList(target.clone());
        let result = restore(
            &store,
            &target,
            Until::Latest,
            &tmp("restore-concurrent-scratch"),
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(target.join("concurrent-owner")).unwrap(),
            b"keep me"
        );
        assert!(restore_lock_path(&target).unwrap().exists());
    }

    /// Time-based retention (`--archive-retention-days`): snapshots older than N days go, the newest always stays.
    #[test]
    fn retention_by_days_drops_snapshots_older_than_the_window_and_always_keeps_the_newest() {
        let store = DirStore::new(tmp("retention-days"));
        let day = 86_400_000u64;
        let now = now_ms();
        for (seq, ms) in [(1u64, now - 40 * day), (2, now - 10 * day), (3, now)] {
            store
                .put(
                    &format!("term-0000000000/snap/{seq:020}-{ms:013}/COMPLETE"),
                    b"",
                )
                .unwrap();
        }
        assert_eq!(keep_for_days(&store, 30).unwrap(), 2);
        prune(&store, keep_for_days(&store, 30).unwrap()).unwrap();
        let snaps = store.list("term-0000000000/snap/").unwrap();
        assert_eq!(snaps.len(), 2, "{snaps:?}");
        assert!(
            !snaps.iter().any(|k| k.contains("00000000000000000001-")),
            "the 40-day-old snapshot stayed"
        );
        // every snapshot older than the window: the newest still stays
        assert_eq!(keep_for_days(&store, 1).unwrap(), 1);
    }
}
