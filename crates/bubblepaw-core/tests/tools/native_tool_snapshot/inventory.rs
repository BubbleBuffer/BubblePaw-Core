use super::*;

#[tokio::test]
async fn compaction_apply_folds_inventory_into_cold_catalog_without_changing_chat_prefix()
-> Result<()> {
    for mode in [ExecutionMode::Native, ExecutionMode::Js] {
        let f = fixture(
            mode,
            true,
            vec![
                routed(mode, "reload", json!({})),
                routed(mode, "new_core", json!({"value":"after reload"})),
                done(),
                done(),
            ],
            true,
            true,
        )?;
        for input in ["apply", "later turn"] {
            let run = f
                .harness
                .prompt(&f.session, input, RunOptions::default())
                .await?;
            assert_eq!(run.status, "completed", "{:?}", run.error);
        }
        let requests = f.provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(frozen(&requests[1])?, frozen(&requests[0])?);
        for request in &requests[2..] {
            assert_eq!(frozen(request)?, frozen(&requests[0])?);
            let (message, encoded) = request
                .messages
                .iter()
                .find_map(|message| {
                    let text = message.text();
                    let (_, tail) = text.split_once("<harness kind=\"tool_catalog\">")?;
                    Some((message, tail.split_once("</harness>")?.0.to_owned()))
                })
                .expect("applied inventory remains in the cold context");
            assert_eq!(message.role, Role::User);
            let catalog: Value = serde_json::from_str(&encoded)?;
            assert_eq!(
                serde_json::to_string(&catalog)?,
                encoded,
                "catalog is compact JSON"
            );
            assert!(catalog["anchors"].as_str().unwrap().contains("late.server"));
            assert!(
                !catalog["anchors"]
                    .as_str()
                    .unwrap()
                    .contains("original.server")
            );
            let added = catalog["added"].as_array().unwrap();
            let core = added
                .iter()
                .find(|tool| tool["name"] == "new_core")
                .unwrap();
            assert_eq!(core, &serde_json::to_value(Echo("new_core").definition())?);
            assert!(added.iter().any(|tool| tool["name"] == "mcp__late__lookup"
                && tool["server"] == "late.server"
                && tool["deferred"] == true));
            assert!(!encoded.contains("DEFERRED_SCHEMA_MUST_NOT_APPEAR_IN_NOTICE"));
            assert!(!encoded.contains("deferred_only_detail"));
            assert!(
                catalog["removed"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("former_core"))
            );
            assert!(
                catalog["removed"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("mcp__old__lookup"))
            );
            assert!(
                !request
                    .messages
                    .iter()
                    .any(|message| message.text().contains("Tool inventory changed")),
                "the applied view can fold the old live notice without losing current tools"
            );
            assert!(request.cache_tiers.unwrap().cold_end.is_some());
        }
    }
    Ok(())
}
