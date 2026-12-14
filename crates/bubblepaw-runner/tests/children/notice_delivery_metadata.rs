//! Runner producers and restart recovery preserve exact identities without text markers.
use crate::common::{SyncProvider, ro_profile, text_resp};
use anyhow::Result;
use bubblepaw_core::{ContextState, Harness, ModelRequest, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::{
    agents::AgentTools,
    tools::{ProcessTools, WorkspaceTools},
};
use serde_json::json;
use std::sync::Arc;

#[test]
fn restored_process_delivery_uses_handle_metadata_when_text_has_no_handle() -> Result<()> {
    let (temp, store) = (tempfile::tempdir()?, Store::in_memory()?);
    let owner = store.create_session("process metadata")?.id;
    let handle = "process:synthetic-completed";
    store.store_attachment(
        &owner,
        &format!("bubblepaw-process-notice-v1:{handle}"),
        &json!({"handle":handle,"notice":"Known terminal outcome."}).to_string(),
        b"",
    )?;
    let processes = ProcessTools::new(WorkspaceTools::new(temp.path())?);
    processes.set_store(store.clone());
    let mut reminders = processes.take_reminders(&owner);
    assert!(
        reminders.len() == 1
            && reminders[0].deliveries[0].kind == "process_completion"
            && reminders[0].deliveries[0].id == handle
            && !reminders[0].text.contains(handle)
    );
    let state = ContextState::default();
    state.remind_with_metadata(&owner, "root", reminders.remove(0));
    state.build_persisted(ModelRequest::default(), &owner, "root", &[], &store, |_| {
        Ok(())
    })?;
    let restored = ProcessTools::new(WorkspaceTools::new(temp.path())?);
    restored.set_store(store.clone());
    assert!(restored.take_reminders(&owner).is_empty() && store.messages(&owner)?.len() == 1);
    Ok(())
}

#[tokio::test]
async fn restored_child_delivery_uses_exact_session_and_run_metadata() -> Result<()> {
    let store = Store::in_memory()?;
    let owner = store.create_session("child metadata")?.id;
    let child = store
        .create_session_with_parent("visible child", Default::default(), Some(&owner))?
        .id;
    let harness = Arc::new(Harness::new(
        store.clone(),
        Arc::new(SyncProvider(|_| Ok(text_resp("done")))),
        ToolRegistry::new(),
        Default::default(),
    ));
    let run = harness
        .prompt(&child, "synthetic task", RunOptions::default())
        .await?;
    let profs = vec![ro_profile("fixture", harness.clone(), None, None)];
    let agents = AgentTools::from_profiles(store.clone(), profs.clone())?;
    let mut reminders = agents.take_reminders(&owner);
    assert!(
        reminders.len() == 1
            && reminders[0].deliveries[0].kind == "child_completion"
            && reminders[0].deliveries[0].id
                == serde_json::to_string(&[child.as_str(), run.id.as_str()])?
    );
    reminders[0].text = "Known child completion; no marker.".into();
    let state = ContextState::default();
    state.remind_with_metadata(&owner, "root", reminders.remove(0));
    state.build_persisted(ModelRequest::default(), &owner, "root", &[], &store, |_| {
        Ok(())
    })?;
    let restored = AgentTools::from_profiles(store.clone(), profs)?;
    assert!(restored.take_reminders(&owner).is_empty() && store.messages(&owner)?.len() == 1);
    harness.shutdown(std::time::Duration::from_secs(2)).await
}
