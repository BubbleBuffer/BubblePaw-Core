use super::*;
use bubblepaw_runner::cli::run_prompt;
use bubblepaw_runner::config::{EffectiveConfig, LoadOptions};
use bubblepaw_runner::provider::LiveProviderConfig;

#[test]
fn login_provider_does_not_collide_with_global_provider() {
    for verb in ["login", "logout"] {
        let cli =
            Cli::try_parse_from(["bubblepaw", verb, "opencode", "--provider", "codex"]).unwrap();
        match cli.command {
            Command::Login { provider, .. } | Command::Logout { provider, .. } => {
                assert!(matches!(provider, LoginProvider::Opencode));
            }
            _ => panic!("expected {verb}"),
        }
    }
}

#[test]
fn run_selects_exactly_one_prompt_source_and_reads_utf8_verbatim() {
    let positional = Cli::try_parse_from(["bubblepaw", "run", "original syntax"]).unwrap();
    let Command::Run {
        prompt,
        prompt_file,
        ..
    } = positional.command
    else {
        panic!("expected run");
    };
    assert_eq!(
        run_prompt(prompt.as_deref(), prompt_file.as_deref()).unwrap(),
        "original syntax"
    );
    assert!(Cli::try_parse_from(["bubblepaw", "run"]).is_err());
    assert!(
        Cli::try_parse_from(["bubblepaw", "run", "task", "--prompt-file", "task.txt"]).is_err()
    );

    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("worker task.txt");
    let contents = "Inspect the \"quoted\" path.\nPreserve literal $value and `code` — 猫.\n";
    std::fs::write(&file, contents).unwrap();
    let cli = Cli::try_parse_from([
        std::ffi::OsStr::new("bubblepaw"),
        std::ffi::OsStr::new("run"),
        std::ffi::OsStr::new("--prompt-file"),
        file.as_os_str(),
    ])
    .unwrap();
    let Command::Run {
        prompt,
        prompt_file,
        ..
    } = cli.command
    else {
        panic!("expected run");
    };
    assert_eq!(
        run_prompt(prompt.as_deref(), prompt_file.as_deref()).unwrap(),
        contents
    );
    std::fs::write(&file, [0xff, 0xfe]).unwrap();
    assert!(
        run_prompt(None, Some(&file))
            .unwrap_err()
            .to_string()
            .contains("UTF-8 prompt file")
    );
    assert!(run_prompt(None, Some(&root.path().join("missing.txt"))).is_err());
}

#[test]
fn live_controls_keep_ordered_cli_overrides_after_disk_reload() -> Result<()> {
    for flags_last in [false, true] {
        let root = tempfile::tempdir()?;
        let file = root.path().join("config.toml");
        std::fs::write(&file, "[model]\nmain='demo/disk'\n")?;
        let flags = [
            "--model",
            "demo/flag",
            "--read-only",
            "--context-window-tokens",
            "120000",
            "--compact-threshold-tokens",
            "110000",
            "--no-auto-summarize",
        ];
        let sets = [
            "--set",
            "model.main=demo/pinned",
            "--set",
            "approvals.read_only=false",
            "--set",
            "context.window_tokens=140000",
            "--set",
            "context.compact_threshold_tokens=125000",
            "--set",
            "context.auto_summarize=true",
        ];
        let mut arguments = vec!["bubblepaw"];
        if flags_last {
            arguments.extend(sets);
            arguments.extend(flags);
        } else {
            arguments.extend(flags);
            arguments.extend(sets);
        }
        arguments.extend(["run", "hello"]);
        let cli = Cli::try_parse_from(&arguments)?;
        let arguments: Vec<_> = arguments.into_iter().map(str::to_owned).collect();
        let effective = EffectiveConfig::load(LoadOptions {
            workspace: root.path().into(),
            home: None,
            custom_file: Some(file.clone()),
            env: vec![],
            cli: config_overrides(&cli, &arguments, "demo")?,
        })?;
        let live = LiveProviderConfig::new(effective)?;
        let expected = if flags_last {
            ("demo/flag", true, 120000, 110000, false)
        } else {
            ("demo/pinned", false, 140000, 125000, true)
        };
        for reloaded in [false, true] {
            if reloaded {
                std::fs::write(
                    &file,
                    "[model]\nmain='demo/changed-on-disk'\n[approvals]\nread_only=false\n[context]\nwindow_tokens=180000\ncompact_threshold_tokens=170000\nauto_summarize=false\n",
                )?;
                live.reload()?;
            }
            let generation = live.snapshot();
            let settings = &generation.settings;
            assert_eq!(settings.main_model, expected.0);
            assert_eq!(settings.approvals.read_only, expected.1);
            assert_eq!(settings.context_window_tokens, Some(expected.2));
            assert_eq!(settings.compact_threshold_tokens, expected.3);
            assert_eq!(settings.auto_summarize, expected.4);
        }
    }
    Ok(())
}
