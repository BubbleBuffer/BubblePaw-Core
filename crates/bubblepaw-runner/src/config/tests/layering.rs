//! Layer precedence, explicit config, retired keys and project-layer security boundaries.
use super::*;
use std::{io::Write, sync::Mutex};

pub(super) fn options_with_env(root: &Path, env: Vec<(String, String)>) -> LoadOptions {
    LoadOptions {
        env,
        ..options(root)
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn layer_precedence_explicit_config_env_mapping_and_unknown_keys() {
    let root = tempfile::tempdir().unwrap();
    let mut opts = options(root.path());
    assert_eq!(
        EffectiveConfig::load(options(root.path()))
            .unwrap()
            .settings()
            .unwrap()
            .compact_threshold_tokens,
        200_000
    );
    write(
        &opts.home.as_ref().unwrap().join(".bubblepaw/config.toml"),
        "[context]\ncompact_threshold_tokens=100\n",
    );
    assert_eq!(
        EffectiveConfig::load(options(root.path()))
            .unwrap()
            .settings()
            .unwrap()
            .compact_threshold_tokens,
        100
    );
    write(
        &opts.workspace.join(".bubblepaw/config.toml"),
        "[context]\ncompact_threshold_tokens=200\n",
    );
    assert_eq!(
        EffectiveConfig::load(options(root.path()))
            .unwrap()
            .settings()
            .unwrap()
            .compact_threshold_tokens,
        200
    );
    opts.env = vec![
        (
            "BUBBLEPAW_CONTEXT__COMPACT_THRESHOLD_TOKENS".into(),
            "300".into(),
        ),
        (
            "BUBBLEPAW_PROVIDERS__OPENCODE__REASONING__REASONING_EFFORT".into(),
            "medium".into(),
        ),
        ("BUBBLEPAW_APPROVALS__TOOLS__BASH".into(), "allow".into()),
    ];
    let env_cfg = EffectiveConfig::load(options_with_env(root.path(), opts.env.clone())).unwrap();
    let env_settings = env_cfg.settings().unwrap();
    assert_eq!(env_settings.compact_threshold_tokens, 300);
    assert_eq!(env_settings.approvals.tools["bash"], "allow");
    assert_eq!(
        env_settings.endpoints.opencode_reasoning_fields["reasoning_effort"],
        "medium"
    );
    assert_eq!(
        env_cfg.source("context.compact_threshold_tokens"),
        Some("env")
    );

    opts.cli
        .push(override_value("context.compact_threshold_tokens", "400"));
    let cli_cfg = EffectiveConfig::load(opts).unwrap();
    assert_eq!(cli_cfg.settings().unwrap().compact_threshold_tokens, 400);
    assert_eq!(
        cli_cfg.source("context.compact_threshold_tokens"),
        Some("CLI")
    );

    // Explicit --config / BUBBLEPAW_CONFIG replaces user + project and requires an existing file.
    let explicit_root = tempfile::tempdir().unwrap();
    let mut explicit = options(explicit_root.path());
    write(
        &explicit
            .home
            .as_ref()
            .unwrap()
            .join(".bubblepaw/config.toml"),
        "[model]\nmain='user'\n",
    );
    write(
        &explicit.workspace.join(".bubblepaw/config.toml"),
        "[context]\ncompact_threshold_tokens=90000\n",
    );
    let custom = explicit_root.path().join("custom.toml");
    write(&custom, "[model]\nmain='custom'\n");
    explicit.custom_file = Some(custom.clone());
    let custom_cfg = EffectiveConfig::load(explicit).unwrap();
    assert_eq!(custom_cfg.settings().unwrap().main_model, "custom");
    assert_eq!(
        custom_cfg.settings().unwrap().compact_threshold_tokens,
        200_000
    );

    let env_custom = EffectiveConfig::load(options_with_env(
        explicit_root.path(),
        vec![(
            "BUBBLEPAW_CONFIG".into(),
            custom.to_string_lossy().into_owned(),
        )],
    ))
    .unwrap();
    assert_eq!(env_custom.settings().unwrap().main_model, "custom");

    let chosen = explicit_root.path().join("chosen.toml");
    write(&chosen, "[model]\nmain='chosen'\n");
    let mut both = options_with_env(
        explicit_root.path(),
        vec![(
            "BUBBLEPAW_CONFIG".into(),
            custom.to_string_lossy().into_owned(),
        )],
    );
    both.custom_file = Some(chosen);
    assert_eq!(
        EffectiveConfig::load(both)
            .unwrap()
            .settings()
            .unwrap()
            .main_model,
        "chosen"
    );
    let mut missing = options(explicit_root.path());
    missing.custom_file = Some(explicit_root.path().join("missing.toml"));
    assert!(EffectiveConfig::load(missing).is_err());

    // Unknown keys name the exact dotted path across file, env and --set.
    let err_root = tempfile::tempdir().unwrap();
    let err_opts = options(err_root.path());
    write(
        &err_opts.workspace.join(".bubblepaw/config.toml"),
        "[context]\nmisspelled=1\n",
    );
    assert!(
        EffectiveConfig::load(err_opts)
            .unwrap_err()
            .to_string()
            .contains("context.misspelled")
    );
    assert!(
        EffectiveConfig::load(options_with_env(
            err_root.path(),
            vec![("BUBBLEPAW_CONTEXT__MISSPELLED".into(), "1".into())],
        ))
        .unwrap_err()
        .to_string()
        .contains("context.misspelled")
    );
    let mut set_err = options(err_root.path());
    set_err
        .cli
        .push(Override::set("context.misspelled=1").unwrap());
    assert!(
        EffectiveConfig::load(set_err)
            .unwrap_err()
            .to_string()
            .contains("context.misspelled")
    );
}

#[test]
fn retired_keys_are_ignored_with_one_warning_and_other_unknown_keys_still_fail() {
    let file = "[roles]\nchapter='main'\ndecider='main'\n[context]\nstrategy='classical'\n\
                [context.classical]\nkeep=1\n[context.lcm]\ncompactor='episodes'\n\
                decider_enabled=true\nsource_target_tokens=1\nsource_max_tokens=1\n\
                chapter_budget_percent=7\nchapter_summary_max_tokens=1\n\
                chapter_description_tokens=1\nchapter_rollover_tokens=1\n\
                decision_context_tokens=1\nindex_tokens=1\napply_target_tokens=1\n\
                raw_tail_tokens=7\n";
    let root = tempfile::tempdir().unwrap();
    let opts = options(root.path());
    write(&opts.workspace.join(".bubblepaw/config.toml"), file);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let config =
        tracing::subscriber::with_default(subscriber, || EffectiveConfig::load(opts)).unwrap();
    let warn_text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = warn_text.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 warning line, got:\n{warn_text}");
    assert!(
        lines[0].contains("Ignoring retired config keys"),
        "{warn_text}"
    );
    assert_eq!(
        config.value["context"]["lcm"]["raw_tail_tokens"].as_integer(),
        Some(7)
    );
    for retired in [
        "compactor",
        "source_target_tokens",
        "source_max_tokens",
        "chapter_budget_percent",
        "index_tokens",
        "apply_target_tokens",
    ] {
        assert!(
            config.value["context"]["lcm"].get(retired).is_none(),
            "expected retired key {retired} to be stripped"
        );
    }
    assert!(config.value["context"].get("strategy").is_none());
    assert!(config.value["context"].get("classical").is_none());
    assert!(config.value["roles"].get("chapter").is_none());
    assert!(config.value["roles"].get("decider").is_none());

    let root = tempfile::tempdir().unwrap();
    let mut opts = options(root.path());
    opts.env = vec![("BUBBLEPAW_CONTEXT__STRATEGY".into(), "classical".into())];
    opts.cli = vec![
        Override::set("roles.decider='main'").unwrap(),
        Override::set("context.lcm.chapter_rollover_tokens=1").unwrap(),
    ];
    EffectiveConfig::load(opts).unwrap();

    let quoted_root = tempfile::tempdir().unwrap();
    let quoted_opts = options(quoted_root.path());
    write(
        &quoted_opts.workspace.join(".bubblepaw/config.toml"),
        "'context.strategy'='classical'\n",
    );
    assert!(
        EffectiveConfig::load(quoted_opts)
            .unwrap_err()
            .to_string()
            .contains("Unknown config key: context.strategy")
    );

    for bad in [
        "context.lcm.chapter_misspelled=1",
        "context.classicals.keep=1",
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut opts = options(root.path());
        opts.cli = vec![Override::set(bad).unwrap()];
        assert!(EffectiveConfig::load(opts).is_err(), "{bad}");
    }
}

#[test]
fn project_layer_cannot_lower_hardline_or_set_exec_shell() {
    let root = tempfile::tempdir().unwrap();
    let mut opts = options(root.path());
    let project = opts.workspace.join(".bubblepaw/config.toml");
    let user = root.path().join("home/.bubblepaw/config.toml");
    let inspect = |opts: &LoadOptions| {
        let config = EffectiveConfig::load(opts.clone()).unwrap();
        let settings = config.settings().unwrap();
        assert_eq!(
            settings.approvals.hardline,
            crate::live_config::approval_policy(&settings)
                .unwrap()
                .hardline
        );
        (
            settings.approvals.hardline,
            settings.exec.shell,
            settings.exec.max_jobs,
            config.source("approvals.hardline").map(str::to_owned),
        )
    };
    assert!(inspect(&opts).0);
    assert_eq!(inspect(&opts).1, "auto");

    // Trusted project config cannot lower hardline or name exec.shell; sibling keys still apply.
    write(
        &project,
        "[approvals]\nhardline=false\n[exec]\nshell='evil.exe'\nmax_jobs=4\n",
    );
    assert!(inspect(&opts).0);
    assert_eq!(inspect(&opts).1, "auto");
    assert_eq!(inspect(&opts).2, Some(4));

    // User config can change both.
    write(&user, "[approvals]\nhardline=false\n[exec]\nshell='bash'\n");
    let (hardline, shell, _, source) = inspect(&opts);
    assert!(!hardline && source.is_some_and(|s| s.starts_with("user:")));
    assert_eq!(shell, "bash");

    // CLI and env outrank user config.
    opts.cli = vec![
        Override::set("approvals.hardline=true").unwrap(),
        Override::set("exec.shell=cmd").unwrap(),
    ];
    let (hardline, shell, _, _) = inspect(&opts);
    assert!(hardline);
    assert_eq!(shell, "cmd");
    opts.cli.clear();
    opts.env = vec![
        ("BUBBLEPAW_APPROVALS__HARDLINE".into(), "true".into()),
        ("BUBBLEPAW_EXEC__SHELL".into(), "sh".into()),
    ];
    let (hardline, shell, _, _) = inspect(&opts);
    assert!(hardline);
    assert_eq!(shell, "sh");

    opts.env.clear();
    for bad in ["[approvals]\nhardline='no'\n", "[approvals]\nhardline=1\n"] {
        write(&user, bad);
        assert!(EffectiveConfig::load(opts.clone()).is_err(), "{bad}");
    }
}
