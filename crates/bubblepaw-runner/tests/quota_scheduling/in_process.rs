use super::*;

#[tokio::test]
async fn in_process_wait_max_wait_spend_cap_and_cancellation() -> Result<()> {
    let (store, sid, p, h) = mem_park(Utc::now() + chrono::Duration::milliseconds(40), false, 10)?;
    let mut events = h.subscribe();
    let started = h.start(
        &sid,
        "go",
        RunOptions {
            max_rounds: Some(1),
            ..Default::default()
        },
    )?;
    let waited = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let EventKind::RunWaitingForQuota { wait } = events.recv().await?.kind {
                break Ok::<_, anyhow::Error>(wait);
            }
        }
    })
    .await??;
    assert!(
        waited.run_id == started.id
            && waited.account == "shared"
            && store.run(&started.id)?.status == "waiting_for_quota"
    );
    let done = h.wait_for_idle(&sid).await?;
    assert!(
        done.id == started.id
            && done.status == "completed"
            && p.load(Ordering::SeqCst) == 2
            && store.pending_quota_waits()?.is_empty()
    );

    for terminal in [false, true] {
        let (store, sid, p, h) =
            mem_park(Utc::now() + chrono::Duration::hours(7), terminal, 21600)?;
        let run = h.prompt(&sid, "go", RunOptions::default()).await?;
        let msg = run.error.unwrap();
        assert!(
            run.status == "failed"
                && p.load(Ordering::SeqCst) == 1
                && store.pending_quota_waits()?.is_empty()
        );
        assert!(if terminal {
            msg.contains("enforced_spend_limit_reached")
        } else {
            msg.contains("quota exhausted until")
                && msg.contains("shared")
                && msg.contains("five_hour")
        });
    }

    let (store, sid, p, h) = mem_park(Utc::now() + chrono::Duration::seconds(30), false, 60)?;
    h.start(&sid, "go", RunOptions::default())?;
    wait_for(2, || Ok(store.quota_wait(&sid)?.is_some())).await?;
    assert!(h.cancel(&sid));
    assert!(
        h.wait_for_idle(&sid).await?.status == "cancelled"
            && store.pending_quota_waits()?.is_empty()
            && p.load(Ordering::SeqCst) == 1
    );
    Ok(())
}
