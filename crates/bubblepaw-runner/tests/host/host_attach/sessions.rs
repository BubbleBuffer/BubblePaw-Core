use super::*;
use crate::common::unix_proc::WAIT;
use bubblepaw_runner::{
    host_client::{ClientError, HostClient},
    host_transport::connect,
    rpc_session::read_record_async,
};
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn endpoint_serves_host_api_sessions_and_gates_profiles() {
    let lab = Lab::new();
    let (data, a) = (lab.0.path().join("data"), lab.dir("a"));
    let mut host = lab.start_host(&data, &a, "sleep 2000", &[]).await;
    assert_eq!(host_json(&data).unwrap()["protocol_version"], 9);

    let (first, second) = (
        HostClient::attach(&data, WAIT).await.unwrap(),
        HostClient::attach(&data, WAIT).await.unwrap(),
    );
    let len = |v: Value| v.as_array().unwrap().len();
    let before = len(first.call("session.list", json!({})).await.unwrap());
    let opened = first
        .call("session.open", json!({"title":"over the endpoint"}))
        .await
        .unwrap();
    let listed = second.call("session.list", json!({})).await.unwrap();
    assert!(
        before >= 1
            && len(listed.clone()) == before + 1
            && listed.to_string().contains(opened["id"].as_str().unwrap())
    );

    assert_eq!(
        first.call("shutdown", json!({})).await.unwrap(),
        json!({"stopped":true})
    );
    assert_eq!(
        first.call("session.list", json!({})).await,
        Err(ClientError::Disconnected)
    );
    second.call("session.list", json!({})).await.unwrap();
    first.close().await;
    second.close().await;

    let data_ref = &data;
    let raw = move |profile: &'static str| async move {
        let (r, mut w) = tokio::io::split(connect(data_ref, WAIT).await.unwrap());
        let mut lines = tokio::io::BufReader::new(r);
        let msg =
            json!({"jsonrpc":"2.0","id":0,"method":"attach.session","params":{"profile":profile}});
        w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
        let reply: Value =
            serde_json::from_slice(&read_record_async(&mut lines).await.unwrap().unwrap()).unwrap();
        (reply, lines, w)
    };
    assert_eq!(raw("owner").await.0["error"]["code"], -32602);
    let (reply, mut lines, mut w) = raw("read").await;
    assert_eq!(reply["result"]["protocol_version"], 9);
    w.write_all(format!("{}\n", json!({"jsonrpc":"2.0","id":1,"method":"config.set","params":{"key":"agents.wake_debounce_ms","value":77}})).as_bytes()).await.unwrap();
    let refused = loop {
        let rec: Value =
            serde_json::from_slice(&read_record_async(&mut lines).await.unwrap().unwrap()).unwrap();
        if rec["id"] == 1 {
            break rec;
        }
    };
    assert_eq!(refused["error"]["code"], -32003);
    drop(w);
    host.signal(libc::SIGKILL);
    host.finish().await;
    wait_until(WAIT, || lab.0.path().join("extension-exited").exists()).await;
}

#[tokio::test]
async fn stdio_shutdown_keeps_an_attached_run_alive() {
    let lab = Lab::new();
    let (data, ws) = (lab.0.path().join("data"), lab.dir("workspace"));
    let mut cmd = lab.cmd(&data, &ws, "fake/code-model", &["stdio"]);
    cmd.stdin(Stdio::piped());
    let mut host = Proc::spawn(lab.0.path(), "stdio-host", cmd);
    host.until("host.json", || host_json(&data).is_some()).await;
    let mut client = lab.spawn(
        &data,
        &ws,
        "client",
        "fake/code-model",
        &["run", "sleep 4000"],
    );
    client
        .until("attached model step", || {
            !lab.steps("sleep 4000").is_empty()
        })
        .await;
    host.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown\",\"params\":{}}\n")
        .await
        .unwrap();
    let out = host.out.clone();
    host.until("stdio shutdown response", || {
        std::fs::read_to_string(&out)
            .unwrap_or_default()
            .contains("\"stopped\":true")
    })
    .await;
    assert!(
        client.running()
            && host.running()
            && client.finish().await.success()
            && host.finish().await.success()
    );
    assert!(
        result_record(&client.stdout())["run"]["status"] == "completed"
            && !data.join("host.json").exists()
    );
}
