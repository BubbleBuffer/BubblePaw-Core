use super::*;
use std::process::Stdio;

async fn run(
    script: &str,
    start: &Path,
    marker: &Path,
    envs: &[(&str, &str)],
) -> std::process::Output {
    let mut command = shell_command(script, start, Some(marker), &Shell::Cmd);
    configure_environment(&mut command, Some(marker), &Shell::Cmd);
    command.current_dir(start).stdin(Stdio::null());
    for (k, v) in envs {
        command.env(k, v);
    }
    command.output().await.unwrap()
}

#[tokio::test]
async fn cmd_shell_markers_metacharacters_quoting_errorlevel_and_exit() {
    let root = tempfile::tempdir().unwrap();
    let start = fs::canonicalize(root.path()).unwrap();
    let destination = start.join("final space & wow! %literal% 雪");
    let reports = start.join("reports space & wow! %literal% 雪");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&reports).unwrap();
    let dest = windows_path_text(&destination);
    for code in [0, 1, 7, 37, 255] {
        let marker = reports.join(format!("{}.cwd", uuid::Uuid::new_v4()));
        let script = format!(
            concat!(
                r#"set "BP_RC=unexpected" & cd /d "%BUBBLEPAW_TEST_DESTINATION%" && "#,
                r#"<nul set /p="out!"&1>&2 <nul set /p="err!"& "%ComSpec%" /d /c exit {}"#,
            ),
            code
        );
        let output = run(
            &script,
            &start,
            &marker,
            &[("BUBBLEPAW_TEST_DESTINATION", &dest)],
        )
        .await;
        assert!(
            output.status.code() == Some(code)
                && output.stdout == b"out!"
                && output.stderr == b"err!"
        );
        let bytes = fs::read(&marker).unwrap();
        assert_eq!(read_windows_marker(&bytes).as_deref(), Some(dest.as_str()));
        assert_eq!(
            cwd_note(&marker, &start, &Shell::Cmd),
            Some(cwd_reset_note(&start))
        );
    }

    let marker = start.join(format!("{}.cwd", uuid::Uuid::new_v4()));
    let quoted =
        r#""%ComSpec%" /d /c exit 0 && <nul set /p="a && b %BUBBLEPAW_TEST_VALUE% !ComSpec!""#;
    let out = run(
        quoted,
        &start,
        &marker,
        &[("BUBBLEPAW_TEST_VALUE", "percent-value")],
    )
    .await;
    // SET /P with closed stdin returns 1, even though it writes its prompt.
    assert!(
        out.status.code() == Some(1)
            && out.stdout == b"a && b percent-value !ComSpec!"
            && out.stderr.is_empty()
            && read_windows_marker(&fs::read(&marker).unwrap()) == Some(windows_path_text(&start))
            && cwd_note(&marker, &start, &Shell::Cmd).is_none()
    );

    let marker = start.join(format!("{}.cwd", uuid::Uuid::new_v4()));
    let shadowed =
        r#"<nul set /p="%ERRORLEVEL%"&set "ERRORLEVEL=another-shadow"&cmd.exe /d /c exit 37"#;
    let out = run(shadowed, &start, &marker, &[("ERRORLEVEL", "user-visible")]).await;
    assert!(
        out.status.code() == Some(37)
            && out.stdout == b"user-visible"
            && out.stderr.is_empty()
            && read_windows_marker(&fs::read(marker).unwrap()) == Some(windows_path_text(&start))
    );

    let alt = start.join("different");
    fs::create_dir(&alt).unwrap();
    let alt_text = windows_path_text(&alt);
    for (exit, code) in [("exit 19", 19), ("exit /b 23", 23)] {
        let marker = start.join(format!("{}.cwd", uuid::Uuid::new_v4()));
        let script = format!(r#"cd /d "%BUBBLEPAW_TEST_DESTINATION%" && {exit}"#);
        let out = run(
            &script,
            &start,
            &marker,
            &[("BUBBLEPAW_TEST_DESTINATION", &alt_text)],
        )
        .await;
        assert!(
            out.status.code() == Some(code)
                && out.stdout.is_empty()
                && out.stderr.is_empty()
                && !marker.exists()
        );
    }
}

#[test]
fn marker_requires_complete_utf16_crlf_report() {
    for malformed in [
        vec![],
        vec![0],
        vec![b'C', 0],
        vec![13, 0],
        vec![0, 216, 13, 0, 10, 0],
    ] {
        assert_eq!(read_windows_marker(&malformed), None);
    }
    let bytes = "C:\\space & ! %literal% 雪\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    assert_eq!(
        read_windows_marker(&bytes).as_deref(),
        Some("C:\\space & ! %literal% 雪")
    );
}
