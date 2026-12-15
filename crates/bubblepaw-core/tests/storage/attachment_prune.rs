use anyhow::Result;
use bubblepaw_core::{CHECKPOINT_PREFIX, CheckpointRecord, Store};
use rusqlite::Connection;

fn checkpoint_id(name: &str) -> String {
    format!("{CHECKPOINT_PREFIX}{name}")
}

fn record(id: &str, patch_index: u64, boundary_seq: i64) -> CheckpointRecord<'_> {
    CheckpointRecord {
        id,
        patch_index,
        boundary_seq,
        metadata: "{}",
    }
}

fn count(store: &Store, session: &str, sql: &str) -> Result<i64> {
    let conn = Connection::open(store.chat_path(session)?.unwrap())?;
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

#[test]
fn plain_blobs_and_checkpoint_preimages_are_isolated() -> Result<()> {
    let bytes: &[u8] = b"shared bytes";
    let tagged = [b"bubblepaw-checkpoint-v1\0".as_slice(), bytes].concat();
    for plain_first in [true, false] {
        let directory = tempfile::tempdir()?;
        let store = Store::open_data_dir(directory.path())?;
        let session = store.create_session("independent")?.id;
        assert!(
            store
                .store_attachment(&session, &checkpoint_id("x"), "{}", b"x")
                .is_err()
        );
        let (plain_hash, checkpoint_hash) = if plain_first {
            let p = store.store_attachment(&session, "plain", "{}", bytes)?;
            let c =
                store.write_checkpoint(&session, record(&checkpoint_id("c"), 1, 0), bytes, &[])?;
            (p, c)
        } else {
            let c =
                store.write_checkpoint(&session, record(&checkpoint_id("c"), 1, 0), bytes, &[])?;
            let p = store.store_attachment(&session, "plain", "{}", bytes)?;
            (p, c)
        };
        store.store_attachment(&session, "tagged", "{}", &tagged)?;
        assert_eq!(plain_hash, checkpoint_hash);
        store.write_checkpoint(
            &session,
            record(&checkpoint_id("next"), 2, 2),
            b"next",
            &[(session.clone(), i64::MAX)],
        )?;
        assert_eq!(
            count(&store, &session, "SELECT COUNT(*) FROM checkpoint_blobs")?,
            1
        );
        assert_eq!(count(&store, &session, "SELECT COUNT(*) FROM blobs")?, 2);
        assert_eq!(store.attachment(&session, "plain")?.unwrap().1, bytes);
        assert_eq!(store.attachment(&session, "tagged")?.unwrap().1, tagged);
    }
    Ok(())
}

#[test]
fn checkpoint_prune_respects_bounds_shared_preimages_delayed_prune_and_high_water() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open_data_dir(directory.path())?;
    let root = store.create_session("root")?.id;
    let peer = store
        .create_session_with_parent("peer", Default::default(), Some(&root))?
        .id;
    let shared =
        store.write_checkpoint(&root, record(&checkpoint_id("a"), 1, 1), b"shared", &[])?;
    store.write_checkpoint(&root, record(&checkpoint_id("b"), 2, 3), b"shared", &[])?;
    let gone = store.write_checkpoint(&root, record(&checkpoint_id("c"), 3, 1), b"orphan", &[])?;
    store.write_checkpoint(&peer, record(&checkpoint_id("p/1"), 1, 1), b"peer", &[])?;

    // Delayed bound computed before `root` prunes `peer` and `peer` advances past it.
    let stale_plan = [(peer.clone(), 5)];
    let before = store.revision();
    let new = store.write_checkpoint(
        &root,
        record(&checkpoint_id("d"), 4, 4),
        b"new bytes",
        &[(root.clone(), 2), (peer.clone(), 5)],
    )?;
    assert_eq!(store.revision(), before + 1);
    assert_eq!(store.checkpoint_preimage(&root, &checkpoint_id("a"))?, None);
    assert_eq!(store.checkpoint_preimage(&root, &checkpoint_id("c"))?, None);
    assert_eq!(
        store.checkpoint_preimage(&peer, &checkpoint_id("p/1"))?,
        None
    );
    assert_eq!(
        store
            .checkpoint_preimage(&root, &checkpoint_id("b"))?
            .unwrap(),
        b"shared"
    );
    assert_eq!(
        count(
            &store,
            &root,
            &format!("SELECT COUNT(*) FROM checkpoint_blobs WHERE hash IN ('{shared}','{new}')")
        )?,
        2
    );
    assert_eq!(
        count(
            &store,
            &root,
            &format!("SELECT COUNT(*) FROM checkpoint_blobs WHERE hash='{gone}'")
        )?,
        0
    );

    assert_eq!(store.checkpoint_high_water(&peer)?, 1);
    store.write_checkpoint(&peer, record(&checkpoint_id("p/2"), 2, 6), b"fresh", &[])?;
    assert!(
        store
            .write_checkpoint(&peer, record(&checkpoint_id("p/reuse"), 1, 6), b"x", &[])
            .is_err()
    );
    store.write_checkpoint(&root, record(&checkpoint_id("e"), 5, 7), b"e", &stale_plan)?;
    assert_eq!(
        store
            .checkpoint_preimage(&peer, &checkpoint_id("p/2"))?
            .unwrap(),
        b"fresh"
    );
    Ok(())
}
