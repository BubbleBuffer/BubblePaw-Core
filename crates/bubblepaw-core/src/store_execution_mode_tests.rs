use super::*;

#[test]
fn execution_modes_bind_once_keep_legacy_fallback_and_survive_wipe() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (native, js);
    {
        let store = Store::open_data_dir(dir.path())?;
        native = store.create_session("native")?.id;
        js = store.create_session("js")?.id;
        assert_eq!(
            store.resolve_execution_mode(&native, ExecutionMode::Native)?,
            ExecutionMode::Native
        );
        assert_eq!(
            store.resolve_execution_mode(&js, ExecutionMode::Js)?,
            ExecutionMode::Js
        );
        let bound = store.revision();
        assert_eq!(
            store.resolve_execution_mode(&native, ExecutionMode::Js)?,
            ExecutionMode::Native
        );
        assert_eq!(store.revision(), bound);
        let legacy = store.create_session("legacy")?.id;
        store.scoped(&legacy)?.unwrap().write(|tx| {
            tx.execute("DELETE FROM metadata WHERE key=?1", [key(&legacy)])?;
            Ok(())
        })?;
        let before = store.revision();
        assert_eq!(
            store.resolve_execution_mode(&legacy, ExecutionMode::Native)?,
            ExecutionMode::Js
        );
        assert_eq!(store.revision(), before);
        store.serving_wipe()?;
    }
    let store = Store::open_data_dir(dir.path())?;
    for (parent, saved, cfg) in [
        (&native, ExecutionMode::Native, ExecutionMode::Js),
        (&js, ExecutionMode::Js, ExecutionMode::Native),
    ] {
        assert_eq!(store.resolve_execution_mode(parent, cfg)?, saved);
        let child = store.create_session_with_parent("child", Default::default(), Some(parent))?;
        let fork = store.fork(parent, "fork")?;
        assert_eq!(
            (
                store.resolve_execution_mode(&child.id, cfg)?,
                store.resolve_execution_mode(&fork.id, cfg)?
            ),
            (saved, saved)
        );
    }
    Ok(())
}

#[test]
fn deleting_child_subtrees_removes_their_mode_metadata_only() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let root = store.create_session("retained root")?;
    store.resolve_execution_mode(&root.id, ExecutionMode::Native)?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let grandchild =
        store.create_session_with_parent("grandchild", Default::default(), Some(&child.id))?;
    let retained =
        store.create_session_with_parent("retained", Default::default(), Some(&root.id))?;
    store.delete_session_preserving_effects(&child.id)?;
    for deleted in [&child.id, &grandchild.id] {
        assert!(
            store.chat_metadata(&root.id, &key(deleted))?.is_none()
                && store.session(deleted).is_err()
        );
    }
    for kept in [&root.id, &retained.id] {
        assert_eq!(
            store.resolve_execution_mode(kept, ExecutionMode::Js)?,
            ExecutionMode::Native
        );
    }
    Ok(())
}
