use super::*;

#[test]
fn overload_is_nonblocking_counted_and_flush_has_a_deadline() -> Result<()> {
    // Hold the receiver without consuming, making overload deterministic.
    let (sender, _receiver) = mpsc::sync_channel(1);
    let (_done_sender, done) = mpsc::sync_channel(1);
    let trace = JsonlTrace(Arc::new(Inner {
        config: TraceConfig::default(),
        sender: Mutex::new(Some(sender)),
        counters: Arc::new(Counters::default()),
        done: Mutex::new(done),
        writer: Mutex::new(None),
    }));
    for _ in 0..5 {
        trace.runtime_info(json!({"test":true}));
    }
    assert_eq!(trace.status().accepted, 1);
    assert_eq!(trace.status().dropped, 4);
    let started = Instant::now();
    assert!(trace.flush(Duration::from_millis(10)).is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    Ok(())
}

#[test]
fn oversized_metadata_never_enters_the_bounded_queue() {
    let (sender, receiver) = mpsc::sync_channel(1);
    let (_done_sender, done) = mpsc::sync_channel(1);
    let trace = JsonlTrace(Arc::new(Inner {
        config: TraceConfig {
            max_record_bytes: 1024,
            ..Default::default()
        },
        sender: Mutex::new(Some(sender)),
        counters: Arc::new(Counters::default()),
        done: Mutex::new(done),
        writer: Mutex::new(None),
    }));
    trace.runtime_info(json!({"large":"x".repeat(4096)}));
    assert_eq!(trace.status().dropped, 1);
    assert!(receiver.try_recv().is_err());
}
