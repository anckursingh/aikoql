//! SCALE-09: per-shard replica group with leader-epoch fencing and quorum ack.
mod common;

use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::shard_cluster::{ReplicaError, ReplicatedOp, ShardReplicaGroup};
use common::dir;

#[test]
fn replica_group_enforces_quorum_fences_stale_leader_and_catches_up_follower() {
    let root = dir("scale09-replica-group");
    let mut cfg = Config::new(root.clone());
    cfg.l0_compact_trigger = 0;

    let mut group = ShardReplicaGroup::open(&root, 3, &cfg).unwrap();
    assert_eq!(group.quorum_size(), 2);
    assert_eq!(group.epoch(), 1);

    // Normal write reaches all 3 replicas.
    let ack = group
        .write(
            1,
            ReplicatedOp::Put {
                key: b"k1".to_vec(),
                value: b"v1".to_vec(),
            },
        )
        .unwrap();
    assert_eq!(ack.acks, 3);
    assert_eq!(ack.quorum, 2);

    // Take replica 2 offline; quorum (2/3) still holds.
    group.set_online(2, false).unwrap();
    group
        .write(
            1,
            ReplicatedOp::Put {
                key: b"k2".to_vec(),
                value: b"v2".to_vec(),
            },
        )
        .unwrap();
    assert_eq!(group.read_replica(2, b"k2").unwrap(), None);

    // Take replica 1 offline too; losing quorum rejects writes fail-closed.
    group.set_online(1, false).unwrap();
    assert_eq!(
        group.write(
            1,
            ReplicatedOp::Put {
                key: b"k3".to_vec(),
                value: b"v3".to_vec(),
            },
        ),
        Err(ReplicaError::NoQuorum {
            acks: 1,
            required: 2
        })
    );

    // Recover replica 1, fail over to it (epoch 1 -> 2), and confirm old epoch is fenced.
    group.set_online(1, true).unwrap();
    let new_epoch = group.failover_to(1).unwrap();
    assert_eq!(new_epoch, 2);
    assert_eq!(
        group.write(
            1,
            ReplicatedOp::Put {
                key: b"stale".to_vec(),
                value: b"nope".to_vec(),
            },
        ),
        Err(ReplicaError::StaleLeaderEpoch {
            offered: 1,
            current: 2
        })
    );

    // Bring replica 2 back online and catch it up (only k2 was committed while it was offline).
    group.set_online(2, true).unwrap();
    let replayed = group.catch_up(2).unwrap();
    assert_eq!(replayed, 1);
    assert_eq!(group.read_replica(2, b"k2").unwrap(), Some(b"v2".to_vec()));
}
