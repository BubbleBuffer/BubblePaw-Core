//! Keep transport adapters from acquiring their own host implementation again.
use std::{fs, path::Path};

fn scan(dir: &Path, failures: &mut Vec<String>) {
    let tests = regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\nmod ").unwrap();
    for path in fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
        if path.is_dir() {
            scan(&path, failures);
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let transport = matches!(name, "main.rs" | "question_stdio.rs")
            || name.starts_with("stdio")
            || name.starts_with("cli");
        if name == "tests.rs"
            || name.ends_with("_tests.rs")
            || path.extension().is_none_or(|e| e != "rs")
            || !transport
        {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let code: String = tests
            .split(&source)
            .next()
            .unwrap_or(&source)
            .lines()
            .map(|l| l.split_once("//").map_or(l, |(c, _)| c))
            .collect::<Vec<_>>()
            .join("\n");
        for id in [
            "SessionControl",
            "Harness::start",
            "decide_from",
            "run_once_with",
            "QuestionTracker",
            "continue_answer",
            ".tracker(",
            ".answer_child_as_user(",
            ".start_resume(",
            ".admit(",
            ".cancel_owner(",
            ".background(",
            ".jobs(",
        ] {
            if code.contains(id) {
                failures.push(format!("{}: {id}", path.display()));
            }
        }
        for pat in [
            r"\bharness\s*\.\s*(start|start_resume|steer_from|followup_from|cancel|cancel_from|decide|decide_from|wait_for_idle|pending_approvals|snapshot_with|events_after|subscribe)\s*\(",
            r"\bquestions\s*\.\s*(answer|pending|cancel|answer_child_as_user)\s*\(",
        ] {
            for m in regex::Regex::new(pat).unwrap().find_iter(&code) {
                failures.push(format!("{}: {}", path.display(), m.as_str()));
            }
        }
    }
}

#[test]
fn transports_only_call_the_host_method_table() {
    let mut failures = Vec::new();
    scan(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut failures,
    );
    assert!(
        failures.is_empty(),
        "transport bypasses host_api::dispatch:\n{}",
        failures.join("\n")
    );
}
