use serde_json::{Value, json};

/// A bounded explanation shared by exec/poll/wait. Raw stdout stays in its
/// existing capture fields; only exceptional outcomes need this extra context.
/// `with_stderr` quotes stderr for a result that does not carry the field
/// itself (wait); the others already return it, and it must appear once.
pub(super) fn process_diagnostic(value: &Value, with_stderr: bool) -> Option<String> {
    let status = value["status"].as_str().unwrap_or("exited");
    let exit = value["exitCode"].as_i64();
    let failed = matches!(status, "timed_out" | "cancelled" | "timeout")
        || (status == "exited" && exit != Some(0));
    let mut capture_notes = Vec::new();
    let mut decoding_notes = Vec::new();
    let complete_spill = value.get("fullOutput").is_some();
    for stream in ["stdout", "stderr"] {
        let capture = &value["capture"][stream];
        let omitted = omitted_bytes(capture);
        if capture["lossyUtf8"] == true {
            decoding_notes.push(format!("{stream}: decoding is lossy (invalid UTF-8)"));
        }
        if (omitted > 0 && !complete_spill) || capture["captureError"] == true {
            capture_notes.push(format!(
                "{stream}: {} total bytes, {omitted} omitted bytes{}",
                capture["totalBytes"].as_u64().unwrap_or(0),
                if capture["captureError"] == true {
                    "; pipe capture error"
                } else {
                    ""
                }
            ));
        }
    }
    if !failed && capture_notes.is_empty() && decoding_notes.is_empty() && !complete_spill {
        return None;
    }
    let mut explanation = match status {
        "exited" if exit == Some(0) => "Command succeeded (exit code 0).".to_owned(),
        "exited" => match exit {
            Some(code) => format!("Command exited with code {code}. Check the command and its arguments; nonzero exits can also mean no matches."),
            None => "Command terminated without an exit code.".to_owned(),
        },
        "timed_out" => "Command timed out and was terminated; increase timeoutMs only if appropriate.".to_owned(),
        "cancelled" => "Command was cancelled and terminated.".to_owned(),
        "timeout" => "Wait timed out; the command is still running. Poll or wait again using the same handle.".to_owned(),
        _ => "Command is still running.".to_owned(),
    };
    if complete_spill {
        explanation.push_str(" Displayed output is a head/tail preview; complete decoded output is saved at fullOutput.path. Use read with line ranges.");
    }
    if !capture_notes.is_empty() {
        explanation.push_str(&format!(" Capture is incomplete ({}). Omitted output does not indicate command failure. Request smaller output or batches, or redirect full output to a file and use file({{path}}).", capture_notes.join("; ")));
    }
    if !decoding_notes.is_empty() {
        explanation.push_str(&format!(" {}. The decoded text is altered; do not treat it as exact output or complete JSON. Redirect raw output to a file to preserve the bytes.", decoding_notes.join("; ")));
    }
    if failed && with_stderr {
        let stderr = value["stderr"].as_str().unwrap_or("");
        if !stderr.trim().is_empty() {
            let preview: String = stderr.chars().take(768).collect();
            explanation.push_str(&format!(" stderr: {preview}"));
            if stderr.chars().count() > 768 {
                explanation.push_str(" [stderr preview shortened]");
            }
        }
    }
    Some(explanation)
}

fn omitted_bytes(capture: &Value) -> u64 {
    capture["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|gap| {
            gap["to"]
                .as_u64()
                .unwrap_or(0)
                .saturating_sub(gap["from"].as_u64().unwrap_or(0))
        })
        .sum()
}

/// What the model reads for a finished command: the output as printed, then one
/// bracketed line for each fact the output itself does not show.
pub(super) fn finished_text(value: &Value) -> String {
    let mut text = value["stdout"].as_str().unwrap_or("").to_owned();
    let stderr = value["stderr"].as_str().unwrap_or("");
    if !stderr.is_empty() {
        push_line(&mut text, "[stderr]\n");
        text.push_str(stderr);
    }
    if text.is_empty() && !failed_exit(value) {
        text.push_str("[no output]");
    }
    match (value["status"].as_str(), value["exitCode"].as_i64()) {
        (Some("timed_out"), _) => push_line(
            &mut text,
            "[timed out and was terminated; increase timeoutMs only if appropriate]",
        ),
        (Some("cancelled"), _) => push_line(&mut text, "[cancelled and terminated]"),
        (_, Some(0)) => {}
        (_, Some(code)) => push_line(&mut text, &format!("[exit code {code}]")),
        (_, None) => push_line(&mut text, "[terminated by a signal, no exit code]"),
    }
    let mut cut = Vec::new();
    for stream in ["stdout", "stderr"] {
        let capture = &value["capture"][stream];
        let omitted = omitted_bytes(capture);
        if omitted > 0 {
            let total = capture["totalBytes"].as_u64().unwrap_or(0);
            cut.push(format!("{omitted} of {total} {stream} bytes omitted"));
        }
        if capture["captureError"] == true {
            push_line(
                &mut text,
                &format!("[{stream} capture failed; output may be missing]"),
            );
        }
        if capture["lossyUtf8"] == true {
            push_line(
                &mut text,
                &format!(
                    "[{stream} decoding is lossy (invalid UTF-8); redirect it to a file for the exact bytes]"
                ),
            );
        }
    }
    if !cut.is_empty() {
        let rest = match value["fullOutput"]["path"].as_str() {
            Some(path) => format!("full output: {path} (use read with line ranges)"),
            None => format!(
                "{}redirect the output to a file to read all of it",
                value["fullOutputError"]
                    .as_str()
                    .map_or_else(String::new, |error| format!("{error}; "))
            ),
        };
        push_line(
            &mut text,
            &format!("[output truncated, {}; {rest}]", cut.join(", ")),
        );
    }
    if let Some(note) = value["note"].as_str() {
        push_line(&mut text, &format!("[{note}]"));
    }
    text
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}

pub(super) fn with_process_diagnostic(mut value: Value) -> Value {
    if let Some(diagnostic) = process_diagnostic(&value, false) {
        value["diagnostic"] = json!(diagnostic);
    }
    value
}

/// A finished command that did not succeed: a non-zero (or missing) exit code,
/// or a deadline that killed it.
pub(super) fn failed_exit(value: &Value) -> bool {
    match value["status"].as_str() {
        Some("exited") => value["exitCode"].as_i64() != Some(0),
        Some("timed_out") => true,
        _ => false,
    }
}
