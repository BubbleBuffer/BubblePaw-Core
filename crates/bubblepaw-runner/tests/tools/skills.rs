//! Scripted skills acceptance. No model or external transport calls.
#[allow(unused_imports)]
use crate::notice_fixture;
use bubblepaw_core::{Harness, HarnessConfig, RunOptions, Store, ToolRegistry};
use bubblepaw_runner::{
    config::{EffectiveConfig, LoadOptions, Override},
    provider::ScriptedProvider,
    skills::{MAX_SKILL_BYTES, Skills},
    tools::WorkspaceTools,
};
use notice_fixture::Notices;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn write(p: impl AsRef<Path>, text: &str) {
    let p = p.as_ref();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}
fn skill(dir: impl AsRef<Path>, name: &str, desc: &str, body: &str) {
    write(
        dir.as_ref().join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {desc}\n---\n{body}\n"),
    );
}

#[test]
fn discovery_precedence_git_boundary_yaml_and_catalog_budget() {
    let root = tempfile::tempdir().unwrap();
    let (repo, ws) = (root.path().join("repo"), root.path().join("repo/nested"));
    std::fs::create_dir_all(&ws).unwrap();
    write(repo.join(".git"), "gitdir: elsewhere");
    let (user, extra) = (root.path().join("user"), root.path().join("extra"));
    for (dir, name, desc, body) in [
        (
            root.path().join(".agents/skills/excluded"),
            "outside",
            "Outside",
            "outside",
        ),
        (
            ws.join(".agents/skills/a"),
            "shared",
            "Leaf agents wins",
            "BODY-NEVER-IN-CATALOG",
        ),
        (ws.join(".claude/skills/a"), "shared", "loses", "body"),
        (ws.join(".claude/skills/b"), "claude", "Leaf Claude", "body"),
        (repo.join(".agents/skills/a"), "root", "Root agents", "body"),
        (user.join("b"), "user", "User skill", "body"),
        (extra.join("a"), "extra", "Extra skill", "body"),
    ] {
        skill(dir, name, desc, body);
    }
    let store = Store::in_memory().unwrap();
    let s1 = store.create_session("order").unwrap().id;
    let skills = Skills::new(store.clone(), ws.clone(), Some(user));
    skills.check(&s1, true, &[extra]).unwrap();
    let p = skills.system_prompt(&s1, "base");
    let ord = [
        "Leaf agents wins",
        "Leaf Claude",
        "Root agents",
        "User skill",
        "Extra skill",
    ];
    let pos: Vec<_> = ord.iter().map(|e| p.find(e).unwrap()).collect();
    let canon = ws
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "\\\\");
    assert!(
        pos.windows(2).all(|w| w[0] < w[1])
            && p.contains(&*canon)
            && skills.take_changes(&s1).is_empty()
    );
    for bad in ["Outside", "loses", "BODY-NEVER-IN-CATALOG"] {
        assert!(!p.contains(bad));
    }

    let r3 = tempfile::tempdir().unwrap();
    let col = r3.path().join(".agents/skills");
    write(
        col.join("a/SKILL.md"),
        "---\nname: 'quoted:name'\ndescription: >-\n  A quoted: description\n  over two lines.\n---\nbody\n",
    );
    write(
        col.join("b/SKILL.md"),
        "---\nname: broken\ndescription: [unclosed\n---\nbody",
    );
    skill(
        col.join("large"),
        "large",
        "Large body",
        &"猫".repeat(40_000),
    );
    for i in 0..40 {
        skill(
            col.join(format!("z{i:02}")),
            &format!("skill-{i}"),
            &"猫".repeat(120),
            "body",
        );
    }
    let s3 = store.create_session("yaml").unwrap().id;
    let sk3 = Skills::new(store, r3.path().to_owned(), None);
    sk3.check(&s3, true, &[]).unwrap();
    let p3 = sk3.system_prompt(&s3, "");
    assert!(
        p3.len() <= MAX_SKILL_BYTES + 2
            && p3.contains("quoted:name")
            && p3.contains("Large body")
            && p3.contains("truncated at 8 KiB")
    );
    let w = sk3.take_changes(&s3);
    assert!(w.len() == 1 && w[0].contains("Skipped skill") && !w[0].contains("[unclosed"));
}

#[test]
fn frozen_catalog_live_diff_restart_and_config_reload() {
    let root = tempfile::tempdir().unwrap();
    let col = root.path().join(".agents/skills");
    skill(col.join("kept"), "kept", "Kept desc", "BODY-V1");
    skill(col.join("removed"), "removed", "Removed desc", "body");
    let data = root.path().join("data");
    let s2 = Store::open_data_dir(&data).unwrap();
    let sid = s2.create_session("freeze").unwrap().id;
    let sk2 = Skills::new(s2.clone(), root.path().to_owned(), None);
    sk2.check(&sid, true, &[]).unwrap();
    let frozen = sk2.system_prompt(&sid, "base");
    skill(col.join("kept"), "kept", "Kept desc", "BODY-V2-LONGER");
    std::fs::remove_dir_all(col.join("removed")).unwrap();
    skill(col.join("added"), "added", "Added desc", "body");
    sk2.check(&sid, true, &[]).unwrap();
    let notices = sk2.take_changes(&sid);
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(Notices::new("skill_notices", notices.clone())))
        .unwrap();
    let h = Harness::new(
        s2.clone(),
        Arc::new(ScriptedProvider::new("done")),
        tools,
        HarnessConfig::default(),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let res = rt
        .block_on(h.prompt(&sid, "persist", RunOptions::default()))
        .unwrap();
    assert_eq!(res.status, "completed");
    let delta: Value = serde_json::from_str(notices[0].split_once('\n').unwrap().1).unwrap();
    assert!(notices.len() == 1 && delta["added"] == json!(["added"]));
    assert!(delta["removed"] == json!(["removed"]) && delta["changed"] == json!(["kept"]));
    assert!(!notices[0].contains("BODY-V2") && sk2.system_prompt(&sid, "base") == frozen);
    drop((h, sk2, s2));

    let s2 = Store::open_data_dir(&data).unwrap();
    let reopened = Skills::new(s2.clone(), root.path().to_owned(), None);
    reopened.check(&sid, true, &[]).unwrap();
    assert!(
        reopened.system_prompt(&sid, "base") == frozen && reopened.take_changes(&sid).is_empty()
    );
    let roots = reopened.read_roots(&sid);
    let canon = root.path().canonicalize().unwrap();
    assert!(roots.contains(&col.join("added").canonicalize().unwrap()));
    assert!(roots.contains(&canon.join(".agents/skills/removed")));

    let cfg = root.path().join("config/config.toml");
    write(&cfg, "[skills]\ndirs=['relative']\n");
    let opts = LoadOptions {
        workspace: root.path().to_owned(),
        home: None,
        custom_file: Some(cfg),
        env: vec![],
        cli: vec![],
    };
    let orig = EffectiveConfig::load(opts.clone()).unwrap();
    let mut ch = opts;
    ch.cli
        .push(Override::set("skills={enabled=false,dirs=['cli-skills']}").unwrap());
    let loaded = EffectiveConfig::load(ch).unwrap();
    let live = orig.with_live_from(&loaded).settings().unwrap();
    assert!(!loaded.restart_needed(&orig) && !live.skills.enabled);
    assert_eq!(live.skills.dirs, [root.path().join("cli-skills")]);
}

#[tokio::test]
async fn external_listed_folders_allow_only_canonical_reads_and_only_for_the_session() {
    let root = tempfile::tempdir().unwrap();
    let (ws, ext) = (root.path().join("workspace"), root.path().join("external"));
    std::fs::create_dir_all(&ws).unwrap();
    skill(
        ext.join("listed"),
        "listed",
        "Listed external",
        "EXTERNAL-SKILL-BODY",
    );
    write(ext.join("listed/helpers/example.txt"), "HELPER");
    write(ext.join("unlisted/private.txt"), "SIBLING");
    let store = Store::in_memory().unwrap();
    let (session, other) = (
        store.create_session("allowed").unwrap().id,
        store.create_session("other").unwrap().id,
    );
    let skills = Skills::new(store.clone(), ws.clone(), Some(ext.clone()));
    skills.check(&session, true, &[]).unwrap();
    let files = WorkspaceTools::new(&ws).unwrap();
    files
        .set_skill_read_roots(&session, skills.read_roots(&session))
        .unwrap();
    let mut tools = ToolRegistry::new();
    files.register(&mut tools, false, &store).unwrap();
    let read = tools.get_host("read").unwrap();
    for (rel, needle) in [
        ("listed/SKILL.md", "EXTERNAL-SKILL-BODY"),
        ("listed/helpers/example.txt", "HELPER"),
    ] {
        assert!(
            read.invoke(
                crate::test_support::ctx(&session),
                json!({"path":ext.join(rel)})
            )
            .await
            .unwrap()
            .text_has(needle)
        );
    }
    let deny = |name: &'static str, sess: &str, path: PathBuf| {
        let (tool, sess) = (tools.get_host(name).unwrap(), sess.to_owned());
        async move {
            let input = match name {
                "search" => json!({"path":path,"query":"HELPER"}),
                "write" => json!({"path":path,"content":"blocked"}),
                _ => json!({"path":path}),
            };
            let r = tool.invoke(crate::test_support::ctx(&sess), input).await;
            assert!(r.is_err() || r.unwrap().is_error);
        }
    };
    deny("read", &other, ext.join("listed/SKILL.md")).await;
    deny("read", &session, ext.join("unlisted/private.txt")).await;
    deny("search", &session, ext.join("listed")).await;
    deny("write", &session, ext.join("listed/SKILL.md")).await;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(ext.join("unlisted"), ext.join("listed/escape")).unwrap();
        deny("read", &session, ext.join("listed/escape/private.txt")).await;
        let repl = root.path().join("replacement");
        write(repl.join("listed/secret.txt"), "REPLACEMENT-SECRET");
        std::fs::rename(&ext, root.path().join("old-external")).unwrap();
        std::os::unix::fs::symlink(&repl, &ext).unwrap();
        files
            .set_skill_read_roots(&session, skills.read_roots(&session))
            .unwrap();
        deny("read", &session, ext.join("listed/secret.txt")).await;
    }
}
