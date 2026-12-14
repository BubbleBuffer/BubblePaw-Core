use anyhow::Result;
use bubblepaw_core::{ContextStrategy, ExecutionMode, HarnessConfig, Store};
use bubblepaw_runner::{
    execution_mode::configure_prompts,
    plain_path::plain_path,
    root_prompt::{configure_scratchpads, root_system_prompt},
    scratchpads::ScratchpadStore,
    tools::WorkspaceTools,
};
use std::fs;

#[test]
fn root_chat_and_descendants_share_files_until_root_deletion() -> Result<()> {
    let (data, ws) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let store = Store::open_data_dir(data.path())?;
    let root = store.create_session("root")?;
    let child =
        store.create_session_with_parent("child", ContextStrategy::default(), Some(&root.id))?;
    let grand = store.create_session_with_parent(
        "grandchild",
        ContextStrategy::default(),
        Some(&child.id),
    )?;
    let svc = ScratchpadStore::new(data.path())?;
    let roots = svc.for_session(&store, &root.id, ws.path())?;
    let nested = svc.for_session(&store, &grand.id, ws.path())?;
    assert_eq!(
        (&roots.chat, &roots.workspace),
        (&nested.chat, &nested.workspace)
    );
    fs::write(roots.chat.join("script.txt"), "shared")?;
    store.delete_session_preserving_effects(&child.id)?;
    assert_eq!(fs::read_to_string(roots.chat.join("script.txt"))?, "shared");
    store.delete_session(&root.id)?;
    assert!(!roots.chat.exists() && roots.workspace.exists());
    Ok(())
}

#[test]
fn identity_reopen_cleanup_traversal_and_prompts() -> Result<()> {
    let (data, ws, other) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let store = Store::in_memory()?;
    let (one, two) = (store.create_session("one")?, store.create_session("two")?);
    let svc = ScratchpadStore::new(data.path())?;
    let first = svc.for_session(&store, &one.id, ws.path())?;
    let second = svc.for_session(&store, &two.id, ws.path().join("."))?;
    assert!(first.workspace == second.workspace && first.chat != second.chat);
    assert!(first.resolve(&second.chat.join("p.txt"), true).is_err());

    let (rid, rpath) = {
        let st = Store::open_data_dir(data.path())?;
        let s = st.create_session("reopen")?;
        let p = svc.for_session(&st, &s.id, ws.path())?;
        fs::write(p.chat.join("file"), "survives")?;
        (s.id, p.chat)
    };
    let svc2 = ScratchpadStore::new(data.path())?;
    let st2 = Store::open_data_dir(data.path())?;
    svc2.register_cleanup(&st2);
    st2.delete_session(&rid)?;
    assert!(!rpath.exists());

    assert!(first.resolve(&first.chat.join("../file"), true).is_err());
    assert_eq!(first.resolve(&ws.path().join("ordinary"), true)?, None);

    let wt = WorkspaceTools::new(ws.path())?;
    wt.prepare_scratchpads(data.path())?;
    assert!(
        wt.scratchpads(&store, &one.id)?
            .chat
            .starts_with(data.path().canonicalize()?)
    );
    let canonical = fs::canonicalize(ws.path())?;
    let child =
        store.create_session_with_parent("child", ContextStrategy::default(), Some(&one.id))?;
    let ppaths = wt.scratchpads(&store, &one.id)?;
    for mode in [ExecutionMode::Native, ExecutionMode::Js] {
        let mut cfg = HarnessConfig {
            execution_mode: mode,
            ..Default::default()
        };
        configure_prompts(
            &mut cfg,
            store.clone(),
            root_system_prompt(&canonical, None, ExecutionMode::Native),
            root_system_prompt(&canonical, None, ExecutionMode::Js),
        );
        configure_scratchpads(&mut cfg, store.clone(), wt.clone());
        let p = cfg.system_prompt_resolver.as_ref().unwrap()(&one.id, &cfg.system_prompt)?;
        assert!(
            p.contains(&plain_path(&ppaths.chat))
                && p.contains(&plain_path(&ppaths.workspace))
                && !p.contains(r"\\?\")
        );
        assert!(p.contains("file tool paths are relative to it") && !p.contains("python -c"));
        if mode == ExecutionMode::Native {
            assert!(p.contains("exec({command:\"python script.py\"})"));
        }
        let cp = cfg.system_prompt_resolver.as_ref().unwrap()(&child.id, "Custom child.")?;
        assert!(
            cp.contains("Custom child.") && cp.contains(&plain_path(&ppaths.chat.join(&child.id)))
        );
        let cws = WorkspaceTools::new(other.path())?;
        cws.prepare_scratchpads(data.path())?;
        let cpaths = cws.scratchpads(&store, &child.id)?;
        configure_scratchpads(&mut cfg, store.clone(), cws);
        let cwp = cfg.system_prompt_resolver.as_ref().unwrap()(&child.id, "Child.")?;
        assert!(
            cwp.matches("<scratchpads>").count() == 1
                && cwp.contains(&plain_path(&cpaths.workspace))
                && !cwp.contains(&plain_path(&ppaths.workspace))
        );
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn ordinary_windows_absolute_paths_and_verbatim_paths_share_the_same_grant() -> Result<()> {
    let (data, ws) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let store = Store::in_memory()?;
    let session = store.create_session("Windows paths")?;
    let paths = ScratchpadStore::new(data.path())?.for_session(&store, &session.id, ws.path())?;
    let target = paths.chat.join("file.txt");
    fs::write(&target, "windows")?;
    let ord = target
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    assert_eq!(
        paths.resolve_from(ws.path(), &ord, false)?,
        Some(target.clone())
    );
    assert_eq!(
        paths.resolve_from(ws.path(), &ord.to_ascii_uppercase(), false)?,
        Some(target)
    );
    let trav = format!(
        r"{}\..\{}\file.txt",
        paths.chat.display(),
        paths.chat.file_name().unwrap().to_string_lossy()
    );
    assert!(paths.resolve_from(ws.path(), &trav, false).is_err());
    Ok(())
}
