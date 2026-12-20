//! SCALE-09 — per-shard replica group with leader-epoch fencing and quorum ack.
//!
//! Provides a real, deterministic in-process replication layer on top of `Db`
//! replicas so shard failover, stale-leader fencing, quorum acknowledgment, and
//! follower catch-up can be tested and exercised directly.
//!
//! Scope: in-process replica transport. Networked Raft RPC, TLS framing, and
//! cross-host membership reconfiguration remain separate deployment phases.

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

/// Error returned when a write is rejected by leader fencing or lacks quorum.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicaError {
    StaleLeaderEpoch { offered: u64, current: u64 },
    NoQuorum { acks: usize, required: usize },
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
        assert!(replica_count >= 1, "replica_count must be >= 1");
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

    pub fn quorum_size(&self) -> usize {
        (self.replicas.len() / 2) + 1
    }

    /// Take a replica offline (simulating partition or crash).
    pub fn set_online(&mut self, replica_idx: usize, is_online: bool) -> Result<(), ReplicaError> {
        let slot = self
            .online
            .get_mut(replica_idx)
            .ok_or(ReplicaError::InvalidReplica(replica_idx))?;
        *slot = is_online;
        Ok(())
    }

    /// Promote a new online leader and bump the fencing epoch.
    pub fn failover_to(&mut self, new_leader: usize) -> Result<u64, ReplicaError> {
        if new_leader >= self.replicas.len() || !self.online[new_leader] {
            return Err(ReplicaError::InvalidReplica(new_leader));
        }
        self.epoch += 1;
        self.leader_idx = new_leader;
        self.catch_up(new_leader)?;
        Ok(self.epoch)
    }

    /// Apply a fenced write requiring majority quorum across online replicas.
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
        let online_count = self.online.iter().filter(|&&o| o).count();
        let quorum = self.quorum_size();
        if online_count < quorum {
            return Err(ReplicaError::NoQuorum {
                acks: online_count,
                required: quorum,
            });
        }
        let seq = (self.log.len() as u64) + 1;
        let entry = ReplicatedEntry {
            epoch: self.epoch,
            seq,
            op,
        };
        let mut acks = 0usize;
        for (idx, replica) in self.replicas.iter().enumerate() {
            if !self.online[idx] {
                continue;
            }
            apply_op(replica, &entry.op)?;
            self.applied_seq[idx] = seq;
            acks += 1;
        }
        self.log.push(entry);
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
        let start = self.applied_seq[replica_idx] as usize;
        for entry in &self.log[start..] {
            apply_op(&self.replicas[replica_idx], &entry.op)?;
            self.applied_seq[replica_idx] = entry.seq;
            replayed += 1;
        }
        Ok(replayed)
    }

    /// Read a key from a specific replica (or the current leader via `read_leader`).
    pub fn read_replica(
        &self,
        replica_idx: usize,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, ReplicaError> {
        let r = self
            .replicas
            .get(replica_idx)
            .ok_or(ReplicaError::InvalidReplica(replica_idx))?;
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
