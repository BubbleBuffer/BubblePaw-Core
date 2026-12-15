use super::*;

async fn wait_log(log: &std::path::Path, needle: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(log)
            .unwrap_or_default()
            .contains(needle)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn extension_cancel_crash_respawn_and_concurrent_steps() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("steps.jsonl");
    let prov = Arc::new(fake_with_env(
        "fake",
        &[("BP_FAKE_STEP_LOG", log.to_str().unwrap())],
    ));
    prov.start().await.unwrap();
    let token = CancellationToken::new();
    let (p, t) = (prov.clone(), token.clone());
    let task = tokio::spawn(async move {
        p.generate(
            ext_step("direct-model", "hang", "e1", None),
            Arc::new(|_| {}),
            t,
        )
        .await
    });
    wait_log(&log, "\"hang\"").await;
    token.cancel();
    let err = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(ProviderError::of(&err).unwrap().message, "cancelled");

    let before = call(&prov, ext_step("direct-model", "x", "e1", None))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    let p = prov.clone();
    let slow =
        tokio::spawn(
            async move { call(&p, ext_step("direct-model", "sleep 2000", "e1", None)).await },
        );
    wait_log(&log, "\"sleep 2000\"").await;
    let e1 = call(&prov, ext_step("direct-model", "exit", "e1", None))
        .await
        .unwrap_err();
    let e2 = slow.await.unwrap().unwrap_err();
    assert_eq!(
        ProviderError::of(&e1).unwrap().kind,
        ProviderErrorKind::Transient
    );
    assert_eq!(
        ProviderError::of(&e2).unwrap().kind,
        ProviderErrorKind::Transient
    );
    let after = call(&prov, ext_step("direct-model", "x", "e1", Some("m3")))
        .await
        .unwrap()
        .provider_state
        .unwrap();
    assert!(
        after["pid"] != before["pid"]
            && after["history"]["epoch"] != "e1"
            && after["history"]["rewritten_from"] == Value::Null
    );
}
