//! Real on-disk Storage V2 durable restart integration test for P1·6B
//! (`crates/kernel/src/knowledge/event_history_v2.rs`).
//!
//! Lives in `aikoql-runtime` because `aikoql-kernel` does not depend on
//! `aikoql-storage-v2` (acyclic DAG). Exercises real `AikoqlStorageEngineV2`
//! drop + reopen from disk across:
//! - R7-01 durable generation-scoped `hb/` base checkpoint survival after discarding
//!   intermediate rollback vectors,
//! - R7-02 persistent `hg/` generation high-water monotonicity across restart,
//! - R8-01 single effective-base resolution for fresh-context appends after restart,
//! - R8-02 suppression of unchanged `hb/` rewrites on ordinary appends.

use aikoql_kernel::knowledge::event_history_v2::{
    encode_eh2_base_checkpoint_key, reconstruct_event_refs_dual_reader, HistoryMutationContext,
};
use aikoql_kernel::knowledge::kom::{EventKind, EventRef, KOID};
use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aikoql-eh2-v2-restart-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_v2(path: &Path) -> AikoqlStorageEngineV2 {
    AikoqlStorageEngineV2::open_with_config(Config::new(path.to_path_buf())).unwrap()
}

fn ev(seq: u64) -> EventRef {
    EventRef {
        seq,
        kind: EventKind::Updated,
        commit_ts: seq * 10,
    }
}

#[test]
fn event_history_v2_checkpoint_and_high_water_survive_storage_v2_restart() {
    let dir = TempDb::new("lifecycle");
    let k = KOID::from_bytes([0x99; 16]);
    let canonical_base = vec![ev(1)];

    // 1. Open on-disk Storage V2: gen 1 [2, 3] -> rollback -> gen 2 [4], discard rolled1.
    {
        let engine = open_v2(dir.path());
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 1, &canonical_base, vec![ev(2), ev(3)])
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        let rolled1 = {
            let mut ctx = HistoryMutationContext::new();
            let r = ctx
                .rollback_lossless(&engine, &k, 1, &canonical_base)
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
            r
        };
        {
            let mut ctx = HistoryMutationContext::new();
            ctx.append(&engine, &k, 2, &rolled1, vec![ev(4)]).unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
        }
        drop(rolled1);
    } // AikoqlStorageEngineV2 dropped completely.

    // 2. Reopen from disk: reconstruct with original [1], then fresh append [5, 6] without rewriting hb/.
    {
        let engine = open_v2(dir.path());
        let rec = reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap();
        assert_eq!(rec, vec![ev(1), ev(2), ev(3), ev(4)]);

        let mut ctx = HistoryMutationContext::new();
        ctx.append(&engine, &k, 2, &canonical_base, vec![ev(5)])
            .unwrap();
        ctx.append(&engine, &k, 2, &canonical_base, vec![ev(6)])
            .unwrap();
        let mut b = WriteBatch::default();
        let metrics = ctx.finalize_with_retention(&mut b, false).unwrap();
        assert!(
            !b.puts
                .iter()
                .any(|(key, _)| *key == encode_eh2_base_checkpoint_key(&k, 2)),
            "ordinary append after restart must not rewrite unchanged hb/ checkpoint"
        );
        assert_eq!(metrics.checkpoint_bytes, 0);
        assert!(metrics.delta_bytes > 0);
        engine.write_batch(&b).unwrap();
    }

    // 3. Reopen from disk: verify [1..6], rollback gen 2, verify hg/ blocks gen reuse.
    {
        let engine = open_v2(dir.path());
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap(),
            vec![ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)]
        );
        let rolled2 = {
            let mut ctx = HistoryMutationContext::new();
            let r = ctx
                .rollback_lossless(&engine, &k, 2, &canonical_base)
                .unwrap();
            let mut b = WriteBatch::default();
            ctx.finalize(&mut b).unwrap();
            engine.write_batch(&b).unwrap();
            r
        };
        assert_eq!(rolled2, vec![ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)]);

        let mut reuse = HistoryMutationContext::new();
        assert!(reuse.append(&engine, &k, 2, &rolled2, vec![ev(7)]).is_err());
    }

    // 4. Final reopen: rolled-back history still intact and gen reuse still blocked.
    {
        let engine = open_v2(dir.path());
        assert_eq!(
            reconstruct_event_refs_dual_reader(&engine, &k, &canonical_base, 2).unwrap(),
            vec![ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)]
        );
        let mut stale = HistoryMutationContext::new();
        assert!(stale
            .append(
                &engine,
                &k,
                1,
                &[ev(1), ev(2), ev(3), ev(4), ev(5), ev(6)],
                vec![ev(7)],
            )
            .is_err());
    }
}
