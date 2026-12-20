//! SCALE-09 — per-shard replica group with leader-epoch fencing and quorum ack.
//!
//! Provides a real, deterministic in-process replication layer on top of `Db`
//! replicas so shard failover, stale-leader fencing, quorum acknowledgment, and
//! follower catch-up can be tested and exercised directly.
//!
//! Red-team hardened invariants:
//! - `write()` never advances `applied_seq[idx]` across a gap (lagging replicas
//!   are caught up from the committed log before accepting new writes).
//! - `write()` tolerates minority replica failures when majority quorum is met
//!   and commits the entry to `self.log` before returning `QuorumAck`.
//! - `failover_to()` catches up the candidate *before* bumping `epoch` /
//!   changing `leader_idx`.
//! - `read_replica()` / `read_leader()` reject offline replicas fail-closed.
//! - `open()` returns `Err(FormatError::Invalid(...))` when `replica_count == 0`.
//!
//! Scope: in-process replica transport. Networked Raft RPC, TLS framing, and
//! persistent epoch/log storage across restarts remain separate deployment phases.

use std::path::Path;

use crate::db::{Config, Db};
use crate::format::FormatError;

/// One committed entry in a shard replica group's write log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicatedOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

/// A replicated write record carrying its monotonic leader epoch and sequence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicatedEntry {
    pub epoch: u64,
    pub seq: u64,
    pub op: ReplicatedOp,
}

/// Outcome of proposing a write through a [`ShardReplicaGroup`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuorumAck {
    pub epoch: u64,
    pub seq: u64,
    pub acks: usize,
    pub quorum: usize,
}

/// Error returned when a write or read violates replication safety invariants.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicaError {
    StaleLeaderEpoch { offered: u64, current: u64 },
    NoQuorum { acks: usize, required: usize },
    ReplicaOffline(usize),
    InvalidReplica(usize),
    Storage(String),
}

impl From<FormatError> for ReplicaError {
    fn from(e: FormatError) -> Self {
        Self::Storage(format!("{e:?}"))
    }
}

/// One shard replicated across `R` independent `Db` directories.
pub struct ShardReplicaGroup {
    replicas: Vec<Db>,
    online: Vec<bool>,
    applied_seq: Vec<u64>,
    leader_idx: usize,
    epoch: u64,
    log: Vec<ReplicatedEntry>,
}

impl ShardReplicaGroup {
    /// Open or create a replica group of `replica_count` replicas under `root`.
    pub fn open(
        root: impl AsRef<Path>,
        replica_count: usize,
        base_config: &Config,
    ) -> Result<Self, FormatError> {
        if replica_count == 0 {
            return Err(FormatError::Invalid(
                "replica_count must be at least 1".into(),
            ));
        }
        let root = root.as_ref();
        std::fs::create_dir_all(root).map_err(|e| FormatError::Io(e.to_string()))?;
        let mut replicas = Vec::with_capacity(replica_count);
        for idx in 0..replica_count {
            let mut cfg = base_config.clone();
            cfg.dir = root.join(format!("replica-{idx:02}"));
            replicas.push(Db::open(cfg)?);
        }
        Ok(Self {
            replicas,
            online: vec![true; replica_count],
            applied_seq: vec![0; replica_count],
            leader_idx: 0,
            epoch: 1,
            log: Vec::new(),
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn leader(&self) -> usize {
        self.leader_idx
    }

    pub fn applied_seq(&self, replica_idx: usize) -> Option<u64> {
        self.applied_seq.get(replica_idx).copied()
    }

    pub fn quorum_size(&self) -> usize {
        (self.replicas.len() / 2) + 1
    }

    /// Take a replica offline or bring it back online.
    /// Does not advance `applied_seq`; lagging replicas must replay via `catch_up`
    /// (and `write()` refuses to skip missed entries).
    pub fn set_online(&mut self, replica_idx: usize, is_online: bool) -> Result<(), ReplicaError> {
        let slot = self
            .online
            .get_mut(replica_idx)
            .ok_or(ReplicaError::InvalidReplica(replica_idx))?;
        *slot = is_online;
        Ok(())
    }

    /// Promote a new online leader after catching it up, then bump the epoch.
    pub fn failover_to(&mut self, new_leader: usize) -> Result<u64, ReplicaError> {
        if new_leader >= self.replicas.len() {
            return Err(ReplicaError::InvalidReplica(new_leader));
        }
        if !self.online[new_leader] {
            return Err(ReplicaError::ReplicaOffline(new_leader));
        }
        let online_count = self.online.iter().filter(|&&o| o).count();
        let quorum = self.quorum_size();
        if online_count < quorum {
            return Err(ReplicaError::NoQuorum {
                acks: online_count,
                required: quorum,
            });
        }
        // Catch up BEFORE mutating epoch or leader_idx so a failed catch-up leaves
        // group leadership unchanged.
        self.catch_up(new_leader)?;
        self.epoch += 1;
        self.leader_idx = new_leader;
        Ok(self.epoch)
    }

    /// Apply a fenced write requiring majority quorum across online, up-to-date replicas.
    pub fn write(
        &mut self,
        offered_epoch: u64,
        op: ReplicatedOp,
    ) -> Result<QuorumAck, ReplicaError> {
        if offered_epoch != self.epoch {
            return Err(ReplicaError::StaleLeaderEpoch {
                offered: offered_epoch,
                current: self.epoch,
            });
        }
        let expected_prev = self.log.len() as u64;
        let online_caught_up = (0..self.replicas.len())
            .filter(|&i| self.online[i] && self.applied_seq[i] == expected_prev)
            .count();
        let quorum = self.quorum_size();
        if online_caught_up < quorum {
            return Err(ReplicaError::NoQuorum {
                acks: online_caught_up,
                required: quorum,
            });
        }
        let seq = expected_prev + 1;
        let entry = ReplicatedEntry {
            epoch: self.epoch,
            seq,
            op,
        };
        let mut acks = 0usize;
        let mut last_err: Option<FormatError> = None;
        for idx in 0..self.replicas.len() {
            // Skip offline replicas AND lagging replicas so we never create a causal gap.
            if !self.online[idx] || self.applied_seq[idx] != expected_prev {
                continue;
            }
            match apply_op(&self.replicas[idx], &entry.op) {
                Ok(()) => {
                    self.applied_seq[idx] = seq;
                    acks += 1;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        // Commit to the log if any replica applied so `applied_seq[idx] <= log.len()`
        // always holds and subsequent catch_up never panics.
        if acks > 0 {
            self.log.push(entry);
        }
        if acks < quorum {
            return Err(match last_err {
                Some(e) if acks == 0 => ReplicaError::from(e),
                _ => ReplicaError::NoQuorum {
                    acks,
                    required: quorum,
                },
            });
        }
        Ok(QuorumAck {
            epoch: self.epoch,
            seq,
            acks,
            quorum,
        })
    }

    /// Replay any missed committed entries onto a recovered replica.
    pub fn catch_up(&mut self, replica_idx: usize) -> Result<u64, ReplicaError> {
        if replica_idx >= self.replicas.len() {
            return Err(ReplicaError::InvalidReplica(replica_idx));
        }
        let mut replayed = 0u64;
        let start = (self.applied_seq[replica_idx] as usize).min(self.log.len());
        for entry in &self.log[start..] {
            apply_op(&self.replicas[replica_idx], &entry.op)?;
            self.applied_seq[replica_idx] = entry.seq;
            replayed += 1;
        }
        Ok(replayed)
    }

    /// Read a key from an online replica. Fails closed when marked offline.
    pub fn read_replica(
        &self,
        replica_idx: usize,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, ReplicaError> {
        let r = self
            .replicas
            .get(replica_idx)
            .ok_or(ReplicaError::InvalidReplica(replica_idx))?;
        if !self.online[replica_idx] {
            return Err(ReplicaError::ReplicaOffline(replica_idx));
        }
        Ok(r.get(key)?)
    }

    pub fn read_leader(&self, key: &[u8]) -> Result<Option<Vec<u8>>, ReplicaError> {
        self.read_replica(self.leader_idx, key)
    }
}

fn apply_op(db: &Db, op: &ReplicatedOp) -> Result<(), FormatError> {
    match op {
        ReplicatedOp::Put { key, value } => {
            db.put(key, value)?;
        }
        ReplicatedOp::Delete { key } => {
            db.delete(key)?;
        }
    }
    Ok(())
}
